//! oxymesh on the ThinkNode M5: companion over Bluetooth and USB, with its own interface (MC4,
//! MC5, U6).
//!
//! `mc-node` (`Device`) drives the SX1262 and speaks the MeshCore companion protocol over
//! Bluetooth LE (Nordic UART service, PIN pairing, `oxymesh_esp32s3::ble`) and on UART0 (CH340
//! bridge, 115,200 baud, `<`/`>` framing); every frame goes out on both. Storage in flash, in
//! the `mcdata` partition.
//! The screen runs `mc-ui` (Ratatui through mousefood, ADR-0008) on a 64 KB heap: two-button
//! gestures, refresh policy, backlight auto-off, unread LED, hibernation with wake-up on the top
//! button. Logging is off by default: UART0 carries the protocol (`debug-log` feature).
#![no_std]
#![no_main]
#![deny(clippy::mem_forget)]

extern crate alloc;

use core::cell::RefCell;

use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_futures::select::{Either4, select, select4};
use embassy_time::{Duration, Instant, Timer};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::mono_font::iso_8859_1::{FONT_6X13, FONT_10X20};
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::Text;
use esp_backtrace as _;
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation};
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{
    Event as PinEvent, Input, InputConfig, Level, Output, OutputConfig, Pull, WakeupConfig,
};
use esp_hal::i2c::master::{Config as I2cConfig, I2c};
use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, Uart};
use esp_radio::ble::controller::BleConnector;
use esp_storage::FlashStorage;
use log::info;
use mc_node::clock::Source;
use mc_node::device::{Action, FrontEnd, Info, UiEvent};
use mc_node::{Device, Prefs};
use mc_spiffs::cpp;
use mc_ui::input::{Button, Gestures};
use mc_ui::overlay::{self, Overlay, PixelRect};
use mc_ui::panel::{self, COMPACT, Grid, LARGE};
use mc_ui::refresh::{self, Kind, Policy};
use mc_ui::{App, Ble, Ctx, Health, Intent, Outcome, RxSeen, perform};
use oxymesh_esp32s3::battery::{Smoother, percent};
use oxymesh_esp32s3::ble::{Control, Shared};
use oxymesh_esp32s3::buzzer;
use oxymesh_esp32s3::gps;
use oxymesh_esp32s3::m5;
use oxymesh_esp32s3::pca9557::{Pca9557, pin};
use oxymesh_esp32s3::pcf8563::Pcf8563;
use oxymesh_esp32s3::run::link::AppLink;
use oxymesh_esp32s3::run::radio::{Chip, Companion, NoFrontEnd, Radio, Tx};
use oxymesh_esp32s3::run::sleep::{self, Saver};
use oxymesh_esp32s3::run::{self, BOOT_EPOCH, Deadline, boot, crash, mc_now};
use oxymesh_esp32s3::ssd1681::{Frame, Ssd1681};
use oxymesh_esp32s3::sx126x::Sx126x;
use oxymesh_esp32s3::tsens::ChipTemp;
use rand_chacha::ChaCha20Rng;
use rand_core::SeedableRng;
use ratatui_core::terminal::Terminal;
use static_cell::{ConstStaticCell, StaticCell};

esp_bootloader_esp_idf::esp_app_desc!();

const INFO: Info = Info {
    manufacturer: "Elecrow ThinkNode M5",
    version: "v1.18.0-oxymesh",
    build_date: run::BUILD_DATE,
    max_tx_power: m5::TX_POWER_MAX,
    has_gps: true,
    front_end: FrontEnd::None,
};

/// Heap in main DRAM, which it shares with the stack. With the second region: 98 KB for the
/// interface (≈ 43 KB at worst, compose on the compact grid) and Bluetooth (≈ 31 KB idle), and
/// ≈ 68 KB of stack (29 KB used idle). Measured with `debug-log` (`docs/measurements.md`).
const HEAP_SIZE: usize = 24 * 1024;
/// Second heap region, in the RAM the bootloader gives back (`dram2`, 73,744 bytes).
const HEAP_RECLAIMED: usize = 72 * 1024;
/// How often screens get their tick (range test pings, toasts).
const UI_TICK_MS: u64 = 250;
/// A tune asked of the buzzer plays for at most this long: no light sleep until it is over.
const TUNE_MS: u64 = 5_000;
/// Test builds only (`OXYMESH_SLEEP_ON_USB=1`): sleep on USB power too, to watch the sleep with
/// `mc log`. The first bytes from the computer after a sleep are then lost.
const SLEEP_ON_USB: bool = option_env!("OXYMESH_SLEEP_ON_USB").is_some();
/// The unread LED blinks this often, this long.
const BLINK_EVERY_MS: u64 = 5_000;
const BLINK_MS: u64 = 80;

/// The device (≈ 150 KB) lives here from compile time: the stack has no room for it.
static DEVICE: ConstStaticCell<Device> = ConstStaticCell::new(Device::empty(INFO));
/// What was sent to the panel: current and previous (the partial refresh needs both).
static FRAMES: StaticCell<[Frame; 2]> = StaticCell::new();
/// What Ratatui draws into.
static PANEL: StaticCell<Frame> = StaticCell::new();

fn grid_of(p: &Prefs) -> Grid {
    if p.ui.compact { COMPACT } else { LARGE }
}

/// What the panel receives: the drawn image, inverted and/or turned half a turn.
fn to_panel(src: &Frame, dst: &mut Frame, invert: bool, rotate: bool) {
    for (i, d) in dst.bits.iter_mut().enumerate() {
        let b = if rotate {
            src.bits
                .get(panel::BUF - 1 - i)
                .copied()
                .unwrap_or(0xFF)
                .reverse_bits()
        } else {
            src.bits.get(i).copied().unwrap_or(0xFF)
        };
        *d = if invert { !b } else { b };
    }
}

/// RAM high-water marks, logged with `debug-log`: the main stack is painted at boot and the
/// untouched part measured later; the heap counts its own peak.
#[cfg(feature = "debug-log")]
mod diag {
    unsafe extern "C" {
        static _stack_start_cpu0: u32;
        static _stack_end_cpu0: u32;
    }
    const PAINT: u32 = 0xA5A5_A5A5;
    /// Past the stack guard word (`stack-guard-offset`, 60 bytes).
    const SKIP: usize = 128;

    fn bounds() -> (usize, usize) {
        let start = &raw const _stack_start_cpu0 as usize;
        let end = &raw const _stack_end_cpu0 as usize;
        (end + SKIP, start)
    }

    /// Paints the free stack below the current frame, keeping 1 KB of margin.
    pub fn paint() {
        let (low, _) = bounds();
        let here = 0u32;
        let sp = (&raw const here as usize).saturating_sub(1024) & !3;
        let mut a = low;
        while a < sp {
            // SAFETY: below the live stack frame and above the guard word: nothing lives there.
            unsafe { (a as *mut u32).write_volatile(PAINT) };
            a += 4;
        }
    }

    /// (peak stack use, stack size) in bytes.
    pub fn stack() -> (usize, usize) {
        let (low, high) = bounds();
        let mut a = low;
        // SAFETY: reading the stack region word by word.
        while a < high && unsafe { (a as *const u32).read_volatile() } == PAINT {
            a += 4;
        }
        (high - a, high - low + SKIP)
    }

    /// What the power work is judged on (`docs/measurements.md`): how often the main loop
    /// runs and how long it is busy, and the battery voltage every 5 minutes, kept in RAM so a
    /// run on battery is read back once USB is plugged in again.
    pub struct Power {
        passes: u32,
        busy_us: u64,
        window: embassy_time::Instant,
        reads: u32,
        /// (minutes since boot, battery mV, USB power, noise floor dBm), every minute.
        history: heapless::Deque<(u32, u16, bool, i16), 96>,
    }

    impl Power {
        pub fn new() -> Self {
            Self {
                passes: 0,
                busy_us: 0,
                window: embassy_time::Instant::now(),
                reads: 0,
                history: heapless::Deque::new(),
            }
        }

        pub fn pass(&mut self, start: embassy_time::Instant) {
            self.passes += 1;
            self.busy_us += start.elapsed().as_micros();
        }

        pub fn every_10_s(&mut self, battery_mv: u16, usb: bool, noise: i16) {
            let span = self.window.elapsed().as_micros().max(1);
            log::info!(
                "power: {} passes in {} ms, busy {} us ({}.{:02} %)",
                self.passes,
                span / 1000,
                self.busy_us,
                self.busy_us * 100 / span,
                self.busy_us * 10_000 / span % 100
            );
            self.passes = 0;
            self.busy_us = 0;
            self.window = embassy_time::Instant::now();
            if self.reads.is_multiple_of(6) {
                if self.history.is_full() {
                    self.history.pop_front();
                }
                let min = (embassy_time::Instant::now().as_secs() / 60) as u32;
                let _ = self.history.push_back((min, battery_mv, usb, noise));
            }
            if self.reads.is_multiple_of(6) {
                let mut line: heapless::String<1800> = heapless::String::new();
                for (m, mv, usb, nf) in &self.history {
                    let _ = core::fmt::write(
                        &mut line,
                        format_args!("{m}:{mv}{}:{nf} ", if *usb { "u" } else { "" }),
                    );
                }
                log::info!("battery: {line}");
            }
            self.reads += 1;
        }
    }

    pub fn log() {
        let (peak, size) = stack();
        let h = esp_alloc::HEAP.stats();
        let regions: heapless::Vec<(usize, usize), 3> = h
            .region_stats
            .iter()
            .flatten()
            .map(|r| (r.used, r.size))
            .collect();
        log::info!(
            "ram: stack peak {peak} of {size}; heap {} now, {} peak, of {}; regions {:?}",
            h.current_usage,
            h.max_usage,
            h.size,
            regions
        );
    }
}

/// Bluetooth as the screen shows it.
fn ble_of(sh: &Shared) -> Ble {
    Ble {
        state: sh.state.get(),
        pin: sh.pin.get(),
        paired: sh.paired.get(),
    }
}

/// What only the runner knows, for the screens: the device's health (ADR-0013), the satellites
/// a searching GPS uses, and what the radio chip received.
struct Seen<'a> {
    health: Health<'a>,
    gps_searching: Option<u8>,
    rx: RxSeen,
}

fn seen<'a>(
    panic: &'a Option<crash::Panic>,
    radio: &Radio<'_, NoFrontEnd>,
    store_errors: u32,
    gps: Option<&gps::Gps<'_>>,
) -> Seen<'a> {
    let r = radio.health();
    let rc = radio.rx_counts;
    Seen {
        health: Health {
            restart: crash::restart(),
            panics: panic.as_ref().map_or(0, |p| p.count),
            panic_at: panic.as_ref().map(|p| (p.file(), p.line)),
            radio_recoveries: r.recoveries,
            radio_down: r.down,
            store_errors,
        },
        gps_searching: gps.filter(|g| g.is_on()).map(|g| g.satellites()),
        rx: RxSeen {
            ok: rc.done,
            damaged: rc.crc.saturating_add(rc.header),
        },
    }
}

/// What the screen sees for one draw or one input.
fn ui_ctx<'a>(dev: &'a Device, ble: Ble, charging: bool, light: bool, seen: Seen<'a>) -> Ctx<'a> {
    Ctx {
        dev,
        now_ms: Instant::now().as_millis(),
        unix: dev.node.rtc.now(mc_now()),
        tz_offset_min: dev.node.prefs.ui.tz_offset_min,
        battery_percent: (dev.battery_mv > 0).then(|| percent(dev.battery_mv)),
        charging,
        light,
        gps: dev.gps().map(|f| mc_ui::app::GpsFix {
            lat: f.lat,
            lon: f.lon,
            satellites: f.satellites,
        }),
        // No count once there is a fix: the fix carries its own.
        gps_searching: seen.gps_searching.filter(|_| dev.gps().is_none()),
        ble,
        health: seen.health,
        rx: Some(seen.rx),
    }
}

/// The hibernation badge: who this is, our card as a QR, how to wake it.
fn draw_badge(f: &mut Frame, dev: &Device) {
    f.clear();
    let big = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let small = MonoTextStyle::new(&FONT_6X13, BinaryColor::On);
    let name_b = mc_node::contacts::name_str(&dev.node.prefs.name);
    let name = core::str::from_utf8(name_b).unwrap_or("?");
    let _ = Text::new(name, Point::new(4, 20), big).draw(f);
    let link = mc_ui::screens::info_link(name, dev.node.id.pub_key());
    let _ = overlay::draw(
        &Overlay::Qr {
            at: PixelRect {
                x: 0,
                y: 28,
                w: 200,
                h: 146,
            },
            text: link,
        },
        f,
    );
    let _ = Text::new("Off. Press the top button.", Point::new(4, 192), small).draw(f);
}

#[esp_rtos::main]
async fn main(_spawner: Spawner) -> ! {
    esp_alloc::heap_allocator!(size: HEAP_SIZE);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    #[cfg(feature = "debug-log")]
    esp_println::logger::init_logger_from_env();
    #[cfg(feature = "debug-log")]
    diag::paint();
    crash::note();
    let mut p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // From here on a loop that stops turning restarts the chip (ADR-0013).
    let mut watchdog = crash::Watchdog::start(p.RTC_TIMER);
    let last_panic = crash::last_panic();
    let mut low = LowPower::new(p.LPWR);
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    info!("oxymesh mc-m5: companion over Bluetooth and USB, with its interface");
    // Bluetooth radio first: it also feeds the hardware RNG with entropy.
    // One phone at a time and no scanning: smaller controller pools (4.4 KB of heap). Not
    // `max_connections(1)`: advertising then fails with "Memory Capacity Exceeded".
    let ble_config = esp_radio::ble::Config::default()
        .with_max_connections(2)
        .with_scan_duplicate_list_count(10);

    let out = OutputConfig::default();
    let _lora_en = Output::new(p.GPIO46, Level::High, out);
    let i2c = I2c::new(
        p.I2C1,
        I2cConfig::default().with_frequency(Rate::from_khz(100)),
    )
    .expect("I2C")
    .with_sda(p.GPIO48)
    .with_scl(p.GPIO47);
    let mut io = Pca9557::new(i2c).ok();
    // The clock chip, on the main I2C bus.
    let mut rtc_chip = I2c::new(
        p.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(100)),
    )
    .ok()
    .map(|i2c| Pcf8563::new(i2c.with_sda(p.GPIO2).with_scl(p.GPIO1)));
    // The peripherals' rail (e-ink, GPS, LoRa) on before any of them is set up: a panel set up
    // on a rail not fully up gave grey, ghosting refreshes on one M5 (`docs/measurements.md`
    // 2026-11-17).
    if let Some(io) = io.as_mut() {
        let _ = io.set(pin::LED_ENABLE, true);
        let _ = io.set(pin::PERIPH_POWER, true);
    }
    Timer::after(Duration::from_millis(20)).await;

    // GPS: the board revision from the expander's IO7, read 10 times (high = v2.0, AG3352).
    let highs = (0..10)
        .filter(|_| {
            io.as_mut()
                .and_then(|io| io.read(pin::GPS_VERSION).ok())
                .unwrap_or(false)
        })
        .count();
    let revision = if highs > 5 {
        gps::Revision::V2
    } else {
        gps::Revision::V1
    };
    info!("gps: board {revision:?} ({highs}/10 high)");
    // The GPS, wired by board revision (`docs/spec/m5.md` §2). The switch is only read, like
    // the C++: GPIO10 on v1.0, GPIO18 on v2.0 (where GPIO10 is the receiver's rail).
    let uart = Uart::new(p.UART1, UartConfig::default().with_baudrate(9600)).ok();
    let (gps_switch, mut gps_rx) = match revision {
        gps::Revision::V1 => (
            Input::new(p.GPIO10, InputConfig::default()),
            uart.map(|u| {
                gps::Gps::new(
                    u.with_rx(p.GPIO19).with_tx(p.GPIO20),
                    revision.receiver(),
                    gps::Pins {
                        enable: Some(Output::new(p.GPIO11, Level::Low, OutputConfig::default())),
                        reset: Some(Output::new(p.GPIO13, Level::Low, OutputConfig::default())),
                        rail: None,
                    },
                )
            }),
        ),
        gps::Revision::V2 => (
            Input::new(p.GPIO18, InputConfig::default()),
            uart.map(|u| {
                gps::Gps::new(
                    u.with_rx(p.GPIO20).with_tx(p.GPIO19),
                    revision.receiver(),
                    gps::Pins {
                        enable: None,
                        reset: None,
                        rail: Some(Output::new(p.GPIO10, Level::Low, OutputConfig::default())),
                    },
                )
            }),
        ),
    };
    #[cfg(not(feature = "debug-log"))]
    let _ = &gps_switch;

    // Storage: `mcdata` partition, and the C++ firmware's SPIFFS, read only (ADR-0006).
    let flash = RefCell::new(FlashStorage::new(p.FLASH).multicore_auto_park());
    let (data_part, cpp_part) = boot::partitions(&flash);
    let mut store = boot::open_store(&flash, data_part);
    let cpp_fs = || boot::cpp_fs(&flash, cpp_part);

    // Bluetooth, unless the settings turn it off (ADR-0014). Its radio also feeds the hardware
    // RNG with entropy; without it the ADC does, until the identity and the seed are drawn.
    let bluetooth_off = store.bluetooth_off();
    let connector = if bluetooth_off {
        info!("bluetooth: off (settings)");
        None
    } else {
        BleConnector::new(p.BT, ble_config).ok()
    };
    let trng =
        bluetooth_off.then(|| esp_hal::rng::TrngSource::new(p.RNG.reborrow(), p.ADC1.reborrow()));
    let hw = esp_hal::rng::Rng::new();
    let mut rng =
        ChaCha20Rng::seed_from_u64((u64::from(hw.random()) << 32) | u64::from(hw.random()));
    // Storage at boot has no fixed bound (a first boot imports the C++ firmware's data): the
    // watchdog waits for the main loop (ADR-0013).
    watchdog.stop();
    let id = boot::identity(&mut store, cpp_fs, &hw);
    let prefs = boot::fresh_prefs(id.pub_key());
    let dev = DEVICE.take();
    dev.node.reset(id, prefs, BOOT_EPOCH, mc_now());
    store.load(dev);
    watchdog.resume();
    // The clock chip kept the time across the reboot or power-off, unless it lost power.
    match rtc_chip.as_mut().and_then(Pcf8563::read) {
        Some(t) if t >= BOOT_EPOCH => {
            dev.node.rtc.set_from(mc_now(), t, Source::Chip);
            info!("clock: {t} from the PCF8563");
        }
        other => info!("clock: not set ({other:?}), until a phone, the GPS or the mesh sets it"),
    }
    dev.connected = true; // USB: always connected.

    // Bluetooth: name and PIN fixed at boot, like the C++ (`main.cpp:188-209`).
    let mac = boot::mac();
    let ble_name = boot::ble_name(&dev.node.prefs, mac);
    let ble_sh = Shared::new();
    ble_sh.pin.set(boot::pin_of(dev.node.prefs.ble_pin, &hw));
    // The ADC goes back to the battery.
    drop(trng);
    let bonds = store.bonds();
    ble_sh.paired.set(bonds.len() as u8);

    // Radio.
    let spi = Spi::new(
        p.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(8))
            .with_mode(Mode::_0),
    )
    .expect("SPI")
    .with_sck(p.GPIO16)
    .with_mosi(p.GPIO15)
    .with_miso(p.GPIO7);
    let tx_dbm = dev.radio_tx_dbm();
    let mut radio = Radio::new(
        Sx126x::new(
            spi,
            Output::new(p.GPIO17, Level::High, out),
            Output::new(p.GPIO6, Level::High, out),
            Input::new(p.GPIO5, InputConfig::default()),
            Input::new(p.GPIO4, InputConfig::default()),
        ),
        NoFrontEnd,
        Chip {
            tcxo_millivolts: m5::TCXO_MILLIVOLTS,
            dcdc: true,
            ocp_ma: m5::OCP_MA,
            rx_patch: false,
        },
        &dev.node.prefs,
        tx_dbm,
    );

    // Display, buttons, battery.
    let espi = Spi::new(
        p.SPI3,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(4))
            .with_mode(Mode::_0),
    )
    .expect("display SPI")
    .with_sck(p.GPIO38)
    .with_mosi(p.GPIO45);
    let mut epd = Ssd1681::new(
        espi,
        Output::new(p.GPIO39, Level::High, out),
        Output::new(p.GPIO40, Level::High, out),
        Output::new(p.GPIO41, Level::High, out),
        Input::new(p.GPIO42, InputConfig::default()),
    );
    let _ = epd.init();
    let frames = FRAMES.init([Frame::new(), Frame::new()]);
    let pull_up = InputConfig::default().with_pull(Pull::Up);
    let mut btn_a = Input::new(p.GPIO21, pull_up);
    let mut btn_b = Input::new(p.GPIO14, pull_up);
    let usb_in = Input::new(p.GPIO12, InputConfig::default());
    let mut adc_cfg = AdcConfig::new();
    let mut bat_pin = adc_cfg.enable_pin_with_cal::<_, AdcCalCurve<esp_hal::peripherals::ADC1>>(
        p.GPIO8,
        Attenuation::_11dB,
    );
    let mut adc = Adc::new(p.ADC1, adc_cfg);
    let mut bat = Smoother::new();

    // Companion protocol on UART0 (CH340 bridge).
    let mut link = AppLink::new(
        Uart::new(p.UART0, UartConfig::default())
            .expect("UART0")
            .with_tx(p.GPIO43)
            .with_rx(p.GPIO44)
            .into_async(),
    );

    // Heap for the interface only (ADR-0008): the protocol core never allocates.
    let mut light = false;
    // The light went off on its own: the next press only turns it back on.
    let mut dimmed = false;
    let mut light_until = 0u64;
    let mut next_battery = Instant::now();
    let chip_temp = ChipTemp::new();
    Timer::after(Duration::from_millis(1)).await;
    info!("chip temperature: {:?} (0.1 °C)", chip_temp.read());

    // Interface.
    let panel_frame = PANEL.init(Frame::new());
    let mut app = App::new(grid_of(&dev.node.prefs), true);
    {
        let seen = seen(&last_panic, &radio, store.errors, gps_rx.as_ref());
        let c = ui_ctx(dev, ble_of(&ble_sh), usb_in.is_high(), light, seen);
        app.start(&c);
    }
    let mut gestures = Gestures::new();
    let mut policy = Policy::new();
    let mut want_draw = true;
    let mut last_minute = u32::MAX;
    let mut last_percent = 0u8;
    let mut next_ui_tick = 0u64;
    let mut next_blink = 0u64;
    let mut blink_off: Option<u64> = None;
    let mut last_ble = ble_of(&ble_sh);
    // Until then, the buttons are sampled every 10 ms after an edge (debounce).
    let mut buttons_settle = 0u64;
    // Light sleep with Bluetooth off (ADR-0014): when the device was last used, and until when
    // a tune plays.
    let mut saver = Saver::new();
    let mut tune_until = 0u64;
    // The loop owns the device and its peripherals; the Bluetooth side only shares `ble_sh`,
    // the buzzer only its requests.
    let ble_sh = &ble_sh;
    let buzz = buzzer::Request::new();
    let buzz = &buzz;
    let player = buzzer::run(p.LEDC, p.GPIO9, buzz);
    let main_loop = async move {
        let mut term = Terminal::new(panel::backend(panel_frame, app.grid())).expect("terminal");
        #[cfg(feature = "debug-log")]
        let mut power = diag::Power::new();
        #[cfg(feature = "debug-log")]
        let mut crash_test: Option<u64> = None;
        // A refresh sent to the panel: its kind and when, until BUSY drops.
        #[cfg(feature = "debug-log")]
        let mut refreshing: Option<(Kind, Instant)> = None;
        // Light sleeps (ADR-0014): how many, ms asleep, woken by a person, woken by a packet.
        #[cfg(feature = "debug-log")]
        let mut sleeps = (0u32, 0u64, 0u32, 0u32);
        loop {
            watchdog.feed();
            #[cfg(feature = "debug-log")]
            let pass_start = Instant::now();
            let now = mc_now();

            // Frames from the app, and the device's to it.
            link.poll(dev, ble_sh, now, &mut rng, &mut store);

            // Radio; the notification LED lights while transmitting.
            if let Some(t) = radio.poll(
                &mut Companion {
                    dev,
                    st: &mut store,
                },
                now,
                &mut rng,
            ) && let Some(io) = io.as_mut()
            {
                let _ = io.set(pin::LED_NOTIFY, t == Tx::Started);
            }
            // GPS: on as the setting says; its fix for the node, its time for the clock.
            if let Some(g) = gps_rx.as_mut() {
                let want = dev.gps_active();
                if want != g.is_on() {
                    g.power(want).await;
                    info!("gps: {}", if want { "on" } else { "off" });
                    want_draw = true;
                }
                let (fix, t) = g.poll();
                if fix.is_some() != dev.gps().is_some() {
                    want_draw = true;
                }
                dev.report_gps(fix);
                if let Some(t) = t {
                    dev.set_time_from(now, t, Source::Gps);
                    info!("gps: clock set to {t}");
                }
            }

            dev.tick(now, &mut rng, &mut store);

            // Actions requested by the app.
            let mut power_off = false;
            while let Some(a) = dev.poll_action() {
                match a {
                    Action::Reboot => {
                        dev.flush_contacts(&mut store);
                        Timer::after(Duration::from_millis(200)).await;
                        esp_hal::system::software_reset();
                    }
                    Action::FactoryReset => {
                        watchdog.stop();
                        store.erase_all();
                        Timer::after(Duration::from_millis(1000)).await;
                        esp_hal::system::software_reset();
                    }
                    Action::RadioChanged => {
                        let tx = dev.radio_tx_dbm();
                        radio.reconfigure(&dev.node.prefs, tx);
                        want_draw = true;
                    }
                    Action::ClockSet => {
                        let t = dev.node.rtc.now(now);
                        if let Some(c) = rtc_chip.as_mut() {
                            let r = c.write(t);
                            info!("clock: {t} to the PCF8563 ({r:?})");
                        }
                        want_draw = true;
                    }
                    Action::PinChanged => {
                        let pin = boot::pin_of(dev.node.prefs.ble_pin, &hw);
                        ble_sh.pin.set(pin);
                        let _ = ble_sh.control.try_send(Control::Pin(pin));
                        want_draw = true;
                    }
                    // `poweroff` from the console: hibernate, as from the menu.
                    Action::PowerOff => power_off = true,
                }
            }

            // A phone just paired: keep its bond.
            loop {
                let b = ble_sh.new_bonds.borrow_mut().pop_front();
                let Some(b) = b else { break };
                store.add_bond(&b);
                ble_sh.paired.set(store.bonds().len() as u8);
            }
            let ble = ble_of(ble_sh);
            if ble != last_ble {
                last_ble = ble;
                want_draw = true;
            }

            // Battery: smoothed every 10 s.
            if Instant::now() >= next_battery {
                next_battery = Instant::now() + Duration::from_secs(10);
                dev.mcu_temp_deci = chip_temp.read();
                #[cfg(feature = "debug-log")]
                {
                    diag::log();
                    // Boot lines can be lost on the CH340 (FIFO overrun); the state again here.
                    info!(
                        "status: up {} s; boots {:x?}; gps board {revision:?} ({highs}/10 high) {} (switch {}, {} B, {} sentences, {} errors, {} sats, fix {}); noise {} dBm; chip {:?} (0.1 °C); clock {} from {:?}; mesh time {:?} (samples, agreeing); clock chip {:?} (lost power, time); rx {} flood {} direct",
                        Instant::now().as_secs(),
                        crash::boots(),
                        if gps_rx.as_ref().is_some_and(|g| g.is_on()) {
                            "on"
                        } else {
                            "off"
                        },
                        if gps_switch.is_high() { "on" } else { "off" },
                        gps_rx.as_ref().map_or(0, |g| g.bytes),
                        gps_rx.as_ref().map_or(0, |g| g.sentences),
                        gps_rx.as_ref().map_or(0, |g| g.errors),
                        gps_rx.as_ref().map_or(0, |g| g.satellites()),
                        dev.gps().is_some(),
                        dev.noise_floor,
                        dev.mcu_temp_deci,
                        dev.node.rtc.now(mc_now()),
                        dev.node.rtc.source(),
                        dev.mesh_time(mc_now()),
                        rtc_chip.as_mut().map(Pcf8563::inspect),
                        dev.node.disp.stats.recv_flood,
                        dev.node.disp.stats.recv_direct,
                    );
                    // The receive funnel, radio to node (why a packet never shows).
                    let (mode, errs, gain, sync) = radio.chip_state();
                    let rc = radio.rx_counts;
                    let st = &dev.node.disp.stats;
                    info!(
                        "radio: mode {mode} errors {errs:#06x} gain {gain:#04x} sync {:02x}{:02x}; rx ok {} crc {} header {}; last {} dBm {} dB/4; node undecodable {} refused {} flood {} direct {}",
                        sync[0],
                        sync[1],
                        rc.done,
                        rc.crc,
                        rc.header,
                        rc.last_rssi,
                        rc.last_snr4,
                        st.recv_errors,
                        st.recv_refused,
                        st.recv_flood,
                        st.recv_direct
                    );
                    let h = radio.health();
                    info!(
                        "health: started {}; panics {:?}; radio recoveries {} failures {} down {}; store errors {}; bluetooth {}; sleeps {} ({} ms, {} by a button, {} by a packet)",
                        crash::restart(),
                        last_panic.as_ref().map(|p| (p.count, p.file(), p.line)),
                        h.recoveries,
                        h.failures,
                        h.down,
                        store.errors,
                        if bluetooth_off { "off" } else { "on" },
                        sleeps.0,
                        sleeps.1,
                        sleeps.2,
                        sleeps.3
                    );
                }
                let raw_mv = adc.read_blocking(&mut bat_pin);
                dev.battery_mv =
                    bat.push((u32::from(raw_mv) * m5::BATTERY_DIVIDER_MILLI / 1000) as u16);
                #[cfg(feature = "debug-log")]
                power.every_10_s(dev.battery_mv, usb_in.is_high(), dev.noise_floor);
            }

            // Interface: notifications, buttons, timers.
            let now_ms = Instant::now().as_millis();
            let charging = usb_in.is_high();
            // While text is typed, B deletes at each press: no double click to wait for.
            gestures.set_immediate_b(app.typing());
            gestures.edge(Button::A, btn_a.is_low(), now_ms);
            gestures.edge(Button::B, btn_b.is_low(), now_ms);
            // `debug-log` only, to prove the restarts on the device (ADR-0013): B held 15 s
            // panics; A and B held 15 s stop the loop, for the watchdog to find.
            #[cfg(feature = "debug-log")]
            if btn_b.is_low() {
                let since = *crash_test.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= 15_000 {
                    if btn_a.is_low() {
                        info!("test: the loop stops here, the watchdog restarts the chip");
                        loop {
                            core::hint::spin_loop();
                        }
                    }
                    panic!("test: B held 15 s");
                }
            } else {
                crash_test = None;
            }
            // The same with no hand on the buttons: built with OXYMESH_CRASH_TEST=panic (or
            // =hang), a boot after power-on does it once, 20 s in.
            #[cfg(feature = "debug-log")]
            if let Some(kind) = option_env!("OXYMESH_CRASH_TEST")
                && crash::restart() == "power on"
                && now_ms >= 20_000
            {
                if kind == "hang" {
                    info!("test: the loop stops here, the watchdog restarts the chip");
                    loop {
                        core::hint::spin_loop();
                    }
                }
                panic!("test: OXYMESH_CRASH_TEST");
            }
            let mut events: heapless::Vec<UiEvent, 32> = heapless::Vec::new();
            while let Some(e) = dev.poll_ui() {
                let _ = events.push(e);
            }
            {
                let c = ui_ctx(
                    dev,
                    ble_of(ble_sh),
                    charging,
                    light,
                    seen(&last_panic, &radio, store.errors, gps_rx.as_ref()),
                );
                let phone = ble_sh.state.get() == mc_ui::BleState::Connected;
                for e in &events {
                    app.event(e, &c);
                    if let Some(a) = mc_ui::tune::alert(e, dev, phone) {
                        buzz.signal(a);
                        tune_until = now_ms + TUNE_MS;
                    }
                }
                while let Some(g) = gestures.poll(now_ms) {
                    saver.used(now_ms);
                    policy.input(now_ms);
                    let timeout = u64::from(dev.node.prefs.ui.light_timeout_s) * 1000;
                    if dimmed {
                        // The first press after the light went off only turns it back on.
                        dimmed = false;
                        light = true;
                        if let Some(io) = io.as_mut() {
                            let _ = io.set(pin::BACKLIGHT, true);
                        }
                        light_until = now_ms + timeout;
                        want_draw = true;
                        continue;
                    }
                    if light && timeout > 0 {
                        light_until = now_ms + timeout;
                    }
                    #[cfg(feature = "debug-log")]
                    let t0 = Instant::now();
                    app.gesture(g, &c);
                    #[cfg(feature = "debug-log")]
                    info!("ui: {g:?} {} us", t0.elapsed().as_micros());
                }
                if now_ms >= next_ui_tick {
                    next_ui_tick = now_ms + UI_TICK_MS;
                    app.tick(&c);
                }
            }
            let console = power_off.then_some(Intent::Hibernate);
            for i in app.take_intents().into_iter().chain(console) {
                let mut o = perform(&i, dev, mc_now(), &mut rng, &mut store);
                // Something went out: the next screen change cleans the panel (`ui.md` §10).
                if matches!(
                    i,
                    Intent::SendText { .. }
                        | Intent::SendChannel { .. }
                        | Intent::SendAdvert { .. }
                ) && !matches!(o, Outcome::Failed(_))
                {
                    policy.sent();
                }
                if o == Outcome::CppFind {
                    o = Outcome::Cpp(match cpp_fs() {
                        Some(mut fs) => cpp::summary(&mut fs),
                        None => Err(cpp::ImportError::Spiffs(mc_spiffs::Error::NotSpiffs)),
                    });
                }
                match o {
                    Outcome::CppImport => {
                        if let Some(mut fs) = cpp_fs() {
                            watchdog.feed();
                            let r = cpp::import(
                                &mut fs,
                                dev.node.prefs.ui,
                                boot::fresh_radio(),
                                &mut store,
                            );
                            info!("import: {r:?}");
                            if r.is_ok() {
                                Timer::after(Duration::from_millis(500)).await;
                                esp_hal::system::software_reset();
                            }
                        }
                    }
                    Outcome::Light => {
                        light = !light;
                        dimmed = false;
                        light_until = now_ms + u64::from(dev.node.prefs.ui.light_timeout_s) * 1000;
                        if let Some(io) = io.as_mut() {
                            let _ = io.set(pin::BACKLIGHT, light);
                        }
                    }
                    Outcome::Reboot => {
                        Timer::after(Duration::from_millis(200)).await;
                        esp_hal::system::software_reset();
                    }
                    Outcome::ForgetPaired => {
                        store.clear_bonds();
                        ble_sh.paired.set(0);
                        let _ = ble_sh.control.try_send(Control::ForgetAll);
                    }
                    Outcome::FactoryReset => {
                        watchdog.stop();
                        store.erase_all();
                        Timer::after(Duration::from_millis(1000)).await;
                        esp_hal::system::software_reset();
                    }
                    Outcome::Hibernate => {
                        watchdog.stop();
                        dev.flush_contacts(&mut store);
                        let [cur, _] = &mut *frames;
                        let badge = term.backend_mut().display_mut();
                        draw_badge(badge, dev);
                        let u = dev.node.prefs.ui;
                        to_panel(badge, cur, u.invert, u.rotate);
                        let _ = epd.show_full(cur);
                        while epd.busy() {
                            Timer::after(Duration::from_millis(20)).await;
                        }
                        let _ = epd.continue_full(cur);
                        while epd.busy() {
                            Timer::after(Duration::from_millis(20)).await;
                        }
                        let _ = epd.sleep();
                        radio.sleep();
                        if let Some(g) = gps_rx.as_mut() {
                            g.power(false).await;
                        }
                        if let Some(io) = io.as_mut() {
                            let _ = io.set(pin::BACKLIGHT, false);
                            let _ = io.set(pin::LED_NOTIFY, false);
                            let _ = io.set(pin::PERIPH_POWER, false);
                        }
                        // Wait for the button to be released, then sleep until it is pressed.
                        while btn_b.is_low() {
                            Timer::after(Duration::from_millis(20)).await;
                        }
                        btn_b.listen(PinEvent::LowLevel);
                        let _ = btn_b.apply_wakeup_config(
                            &WakeupConfig::default().with_low_power_path(true),
                        );
                        low.sleep_deep(RtcSleepConfig::deep());
                    }
                    _ => {}
                }
                let c = ui_ctx(
                    dev,
                    ble_of(ble_sh),
                    charging,
                    light,
                    seen(&last_panic, &radio, store.errors, gps_rx.as_ref()),
                );
                app.done(&i, &o, &c);
                if app.sync(&c) {
                    drop(term);
                    panel_frame.clear();
                    term =
                        Terminal::new(panel::backend(panel_frame, app.grid())).expect("terminal");
                }
                want_draw = true;
            }

            // Backlight auto-off.
            let timeout = u64::from(dev.node.prefs.ui.light_timeout_s) * 1000;
            if light && timeout > 0 && now_ms >= light_until {
                light = false;
                dimmed = true;
                if let Some(io) = io.as_mut() {
                    let _ = io.set(pin::BACKLIGHT, false);
                }
                want_draw = true;
            }

            // Unread: a short blink every 5 s.
            if dev.node.prefs.ui.led_unread && dev.unread_alerting() > 0 && now_ms >= next_blink {
                next_blink = now_ms + BLINK_EVERY_MS;
                blink_off = Some(now_ms + BLINK_MS);
                if let Some(io) = io.as_mut() {
                    let _ = io.set(pin::LED_NOTIFY, true);
                }
            }
            if blink_off.is_some_and(|t| now_ms >= t) {
                blink_off = None;
                if !radio.transmitting()
                    && let Some(io) = io.as_mut()
                {
                    let _ = io.set(pin::LED_NOTIFY, false);
                }
            }

            // Drawing: on changes, the minute, a battery step of 5 %; never while BUSY.
            let minute = dev.node.rtc.now(mc_now()) / 60;
            let pct = if dev.battery_mv > 0 {
                percent(dev.battery_mv)
            } else {
                0
            };
            if minute != last_minute || pct.abs_diff(last_percent) >= 5 {
                last_minute = minute;
                last_percent = pct;
                want_draw = true;
            }
            want_draw |= app.take_dirty();
            if !epd.busy() {
                let [cur, prev] = &mut *frames;
                // A full refresh cleared the panel to white: now the image (unless a newer one
                // is drawn below, which then starts from white).
                if epd.full_pending() && !want_draw {
                    let _ = epd.continue_full(cur);
                    #[cfg(feature = "debug-log")]
                    {
                        refreshing = Some((Kind::Partial, Instant::now()));
                    }
                } else if want_draw {
                    want_draw = false;
                    let c = ui_ctx(
                        dev,
                        ble_of(ble_sh),
                        charging,
                        light,
                        seen(&last_panic, &radio, store.errors, gps_rx.as_ref()),
                    );
                    #[cfg(feature = "debug-log")]
                    let t0 = Instant::now();
                    let _ = term.draw(|f| app.draw(f, &c));
                    #[cfg(feature = "debug-log")]
                    let t1 = Instant::now();
                    for o in app.overlays() {
                        let _ = overlay::draw(o, term.backend_mut().display_mut());
                    }
                    #[cfg(feature = "debug-log")]
                    {
                        let h = esp_alloc::HEAP.stats();
                        info!(
                            "ui: draw {} us, overlays {} us ({}); heap {} now, {} peak",
                            (t1 - t0).as_micros(),
                            t1.elapsed().as_micros(),
                            app.overlays().len(),
                            h.current_usage,
                            h.max_usage
                        );
                    }
                    prev.bits = cur.bits;
                    let u = dev.node.prefs.ui;
                    to_panel(term.backend().display(), cur, u.invert, u.rotate);
                    let kind = policy.frame(refresh::hash(&cur.bits), app.take_screen_changed());
                    match kind {
                        Some(Kind::Full) => {
                            let _ = epd.show_full(cur);
                        }
                        Some(Kind::Partial) => {
                            let _ = epd.show_partial(cur, prev);
                        }
                        None => {}
                    }
                    #[cfg(feature = "debug-log")]
                    if let Some(k) = kind {
                        refreshing = Some((k, Instant::now()));
                    }
                } else if policy.idle(now_ms) == Some(Kind::Full) {
                    let _ = epd.show_full(cur);
                    #[cfg(feature = "debug-log")]
                    {
                        refreshing = Some((Kind::Full, Instant::now()));
                    }
                }
            }
            // How long the panel stays busy for each refresh, and what kind it was.
            #[cfg(feature = "debug-log")]
            if let Some((k, t)) = refreshing
                && !epd.busy()
            {
                info!(
                    "epd: {k:?} {} ms (debt {})",
                    t.elapsed().as_millis(),
                    policy.debt()
                );
                refreshing = None;
            }
            #[cfg(feature = "debug-log")]
            power.pass(pass_start);

            // Sleep until something is due or happens (P1): the radio's interrupt, a button,
            // bytes from the computer, Bluetooth, or the earliest deadline.
            let now_ms = Instant::now().as_millis();
            let mut due = Deadline::within(Duration::from_millis(UI_TICK_MS));
            due.at_mc(dev.next_wakeup());
            due.at(radio.next_deadline());
            due.at(next_battery);
            due.at_ms(next_ui_tick);
            if let Some(t) = gestures.next_deadline() {
                due.at_ms(t);
            }
            if now_ms < buttons_settle
                || btn_a.is_low() != gestures.down(Button::A)
                || btn_b.is_low() != gestures.down(Button::B)
            {
                due.at_ms(now_ms + 10);
            }
            let timeout = u64::from(dev.node.prefs.ui.light_timeout_s) * 1000;
            if light && timeout > 0 {
                due.at_ms(light_until);
            }
            if dev.node.prefs.ui.led_unread && dev.unread_alerting() > 0 {
                due.at_ms(next_blink);
            }
            if let Some(t) = blink_off {
                due.at_ms(t);
            }
            if want_draw || epd.full_pending() {
                // The panel is busy refreshing: look again soon.
                due.at_ms(now_ms + 20);
            }
            #[cfg(feature = "debug-log")]
            if refreshing.is_some() {
                due.at_ms(now_ms + 10);
            }
            if gps_rx.as_ref().is_some_and(|g| g.is_on()) {
                // UART1 at 9600 baud: its 128-byte FIFO fills in about 130 ms.
                due.at_ms(now_ms + 50);
            }
            // Bluetooth off and on battery: light sleep between events, as a repeater with
            // `powersaving on` (ADR-0014). Awake with the light on, while something is drawn,
            // sent, played, blinked or ticking, with the GPS on, and a minute after a button.
            let at_rest = bluetooth_off
                && (usb_in.is_low() || SLEEP_ON_USB)
                && !light
                && !want_draw
                && !epd.busy()
                && !epd.full_pending()
                && !radio.transmitting()
                && dev.node.next_wakeup().is_none()
                && !gps_rx.as_ref().is_some_and(|g| g.is_on())
                && now_ms >= tune_until
                && blink_off.is_none()
                && app.at_rest()
                && now_ms >= buttons_settle
                && gestures.next_deadline().is_none()
                && btn_a.is_high()
                && btn_b.is_high();
            if at_rest && saver.may_sleep(true, false, now_ms) {
                let mut until = Deadline::within(sleep::SLEEP_MAX);
                until.at_mc(dev.next_wakeup());
                until.at(next_battery);
                // Home's clock: its next minute.
                let unix = dev.node.rtc.now(mc_now());
                until.at_ms(now_ms + u64::from(60 - unix % 60) * 1000);
                if dev.node.prefs.ui.led_unread && dev.unread_alerting() > 0 {
                    until.at_ms(next_blink);
                }
                #[cfg(feature = "debug-log")]
                let slept_from = Instant::now();
                let person = saver.sleep(
                    &mut low,
                    until.get(),
                    radio.irq_pin(),
                    &mut [
                        (&mut btn_a, PinEvent::LowLevel),
                        (&mut btn_b, PinEvent::LowLevel),
                    ],
                );
                #[cfg(feature = "debug-log")]
                {
                    sleeps.0 += 1;
                    sleeps.1 += slept_from.elapsed().as_millis();
                    if person {
                        sleeps.2 += 1;
                    } else if radio.irq_pin().is_high() {
                        sleeps.3 += 1;
                    }
                }
                if person {
                    let t = Instant::now().as_millis();
                    saver.used(t);
                    buttons_settle = t + 60;
                }
                continue;
            }
            let deadline = due.get();
            if deadline <= Instant::now() {
                embassy_futures::yield_now().await;
            } else {
                let woke = select4(
                    Timer::at(deadline),
                    radio.wait_irq(),
                    select(btn_a.wait_for_any_edge(), btn_b.wait_for_any_edge()),
                    select(link.wait_input(), ble_sh.wake.wait()),
                )
                .await;
                if matches!(woke, Either4::Third(_)) {
                    buttons_settle = Instant::now().as_millis() + 60;
                }
            }
        }
    };

    run::bt::serve(
        connector,
        mac,
        bonds,
        &ble_name,
        ble_sh,
        join(main_loop, player),
    )
    .await;
    loop {
        Timer::after(Duration::from_secs(60)).await;
    }
}
