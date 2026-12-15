//! A server on the ThinkNode M2 (`docs/spec/m2.md`, `docs/spec/server.md` §6): MeshCore's
//! `simple_repeater` or `simple_room_server` (v1.18) in Rust. Shared by the `rpt-m2` and
//! `room-m2` binaries.
//!
//! The radio, the text console on UART0 (CH340K, 115,200 baud), the function button and the
//! LED. Not yet: the OLED, the battery, the buzzer and light sleep (`m2.md` §3).
//! Storage in `mcdata`; at first boot the C++ firmware's SPIFFS is read once. No Bluetooth,
//! like the C++ servers. Long press on the function button = flood advert.
use core::cell::RefCell;

use embassy_futures::select::{Either4, select4};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, Uart};
use esp_storage::FlashStorage;
use log::info;
use mc_node::{Node, Prefs};
use mc_server::neighbours::Neighbours;
use mc_server::server::{Action, default_node_prefs};
use mc_server::{Role, Server};
use mc_ui::input::{Button, Gesture, Gestures};
use oxymesh_esp32s3::m2;
use oxymesh_esp32s3::run::radio::{Chip, NoFrontEnd, Radio, Tx, lora_of};
use oxymesh_esp32s3::run::server::Console;
use oxymesh_esp32s3::run::{BOOT_EPOCH, BUILD_DATE, Deadline, boot, crash, mc_now, server};
use oxymesh_esp32s3::sx126x::Sx126x;
use oxymesh_esp32s3::tsens::ChipTemp;
use rand_chacha::ChaCha20Rng;
use rand_core::SeedableRng;
use static_cell::ConstStaticCell;

const VERSION: &str = "v1.18.0-oxymesh";
const MANUFACTURER: &str = "Elecrow ThinkNode M2";
/// Heap for the console and the server's lists.
const HEAP_SIZE: usize = 24 * 1024;
const HEAP_RECLAIMED: usize = 72 * 1024;

static NODE: ConstStaticCell<Node> = ConstStaticCell::new(Node::empty());

/// `ADVERT_NAME` of the C++ builds, by role.
fn name_of(role: Role) -> &'static [u8] {
    match role {
        Role::Repeater => b"Thinknode M2 Repeater",
        Role::Room => b"Thinknode M2 Room Server",
    }
}

/// The server on this board: a repeater or a room server.
pub async fn run(role: Role) -> ! {
    esp_alloc::heap_allocator!(size: HEAP_SIZE);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    #[cfg(feature = "debug-log")]
    esp_println::logger::init_logger_from_env();
    crash::note();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // From here on a loop that stops turning restarts the chip (ADR-0013).
    let mut watchdog = crash::Watchdog::start(p.RTC_TIMER);
    let lpwr = p.LPWR;
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    info!("oxymesh on the M2: {}", role.name());

    let out = OutputConfig::default();
    // MeshCore's M2 target makes GPIO48 an output and never writes it, so it stays low;
    // Meshtastic drives it high (`SX126X_POWER_EN`). Receive and transmit work low
    // (`docs/spec/m2.md` §2).
    let _radio_en = Output::new(p.GPIO48, Level::Low, out);

    // Storage: `mcdata`, and the C++ firmware's SPIFFS, read only (ADR-0006).
    let flash = RefCell::new(FlashStorage::new(p.FLASH).multicore_auto_park());
    let (data_part, cpp_part) = boot::partitions(&flash);
    let mut store = boot::open_store(&flash, data_part);
    let cpp_fs = || boot::cpp_fs(&flash, cpp_part);
    let hw = esp_hal::rng::Rng::new();
    let mut rng =
        ChaCha20Rng::seed_from_u64((u64::from(hw.random()) << 32) | u64::from(hw.random()));
    // Storage at boot has no fixed bound (a first boot imports the C++ firmware's data): the
    // watchdog waits for the main loop (ADR-0013).
    watchdog.stop();
    let id = server::identity(role, &mut store, cpp_fs, &hw);
    let mut prefs = Prefs::defaults(id.pub_key());
    default_node_prefs(&mut prefs, role);
    prefs.name = [0; 32];
    let name = name_of(role);
    prefs.name[..name.len()].copy_from_slice(name);
    let node = NODE.take();
    node.reset(id, prefs, BOOT_EPOCH, mc_now());
    let mut rpt = Server::new(mc_now(), VERSION, role);
    // `MAX_NEIGHBOURS` of the C++ repeater build; the room's `ROOM_PASSWORD`.
    rpt.neighbours = Neighbours::with_limit(8);
    if role == Role::Room {
        let _ = rpt.prefs.guest_password.push_str("hello");
    }
    store.load_server(node, &mut rpt);
    watchdog.resume();
    rpt.board.manufacturer = MANUFACTURER;
    rpt.board.build_date = BUILD_DATE;
    rpt.board.reset_reason = crash::restart();
    rpt.board.shutdown_reason = "Not available";

    // Radio: DIO2 is the RF switch, DIO3 powers the TCXO, no front-end module.
    let spi = Spi::new(
        p.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(8))
            .with_mode(Mode::_0),
    )
    .expect("SPI")
    .with_sck(p.GPIO12)
    .with_mosi(p.GPIO11)
    .with_miso(p.GPIO13);
    let tx_dbm = node.apply_regulatory(|_| 0);
    let mut radio = Radio::new(
        Sx126x::new(
            spi,
            Output::new(p.GPIO10, Level::High, out),
            Output::new(p.GPIO21, Level::High, out),
            Input::new(p.GPIO14, InputConfig::default()),
            Input::new(p.GPIO3, InputConfig::default()),
        ),
        NoFrontEnd,
        Chip {
            tcxo_millivolts: m2::TCXO_MILLIVOLTS,
            dcdc: true,
            ocp_ma: m2::OCP_MA,
            rx_patch: false,
        },
        &node.prefs,
        tx_dbm,
    );
    // Function button (active low) and LED.
    let mut button = Input::new(p.GPIO47, InputConfig::default().with_pull(Pull::Up));
    let mut led = Output::new(p.GPIO6, Level::Low, out);
    let chip_temp = ChipTemp::new();

    let mut wire = Uart::new(p.UART0, UartConfig::default())
        .expect("UART0")
        .with_tx(p.GPIO43)
        .with_rx(p.GPIO44)
        .into_async();
    let mut console = Console::new(role);
    rpt.start(node, mc_now());
    console.banner(&mut wire, node);

    let mut gestures = Gestures::new();
    let mut next_temp = Instant::now();
    // Until then, the button is sampled every 10 ms after an edge (debounce).
    let mut button_settle = 0u64;
    loop {
        watchdog.feed();
        let now = mc_now();
        console.poll(&mut wire, &mut rpt, node, now, &mut rng);
        match radio.poll(node, now, &mut rng) {
            Some(Tx::Started) => led.set_high(),
            Some(Tx::Done) => led.set_low(),
            None => {}
        }
        while let Some(ev) = node.poll_event() {
            rpt.on_event(node, &ev, now, &mut rng);
        }
        rpt.board.noise_floor = radio.noise_floor();
        rpt.tick(node, now, &mut rng);

        let mut power_off = false;
        while let Some(a) = rpt.poll_action() {
            if rpt.save(node, a, &mut store) {
                continue;
            }
            match a {
                Action::Reboot => {
                    // The access list's lazy save would be lost.
                    if rpt.take_pending_acl_save() {
                        rpt.save(node, Action::SaveAcl, &mut store);
                    }
                    Timer::after(Duration::from_millis(200)).await;
                    esp_hal::system::software_reset();
                }
                Action::Erase => {
                    watchdog.stop();
                    store.erase_all();
                    watchdog.resume();
                }
                Action::RadioChanged | Action::RestoreRadio => {
                    let tx = node.apply_regulatory(|_| 0);
                    radio.reconfigure(&node.prefs, tx);
                }
                Action::TempRadio(params) => {
                    let mut tp = node.prefs.clone();
                    tp.radio = params;
                    radio.retune(lora_of(&tp));
                }
                Action::PowerOff => power_off = true,
                // No GPS on this board; saves are done above.
                _ => {}
            }
        }

        // `poweroff` (console or admin): deep sleep with no wake-up, like the C++
        // (`ESP32Board::powerOff`). GPIO47 is no RTC pin, so the button cannot wake it; the
        // reset button or the power button can.
        if power_off {
            watchdog.stop();
            // The access list's lazy save would be lost.
            if rpt.take_pending_acl_save() {
                rpt.save(node, Action::SaveAcl, &mut store);
            }
            radio.sleep();
            led.set_low();
            LowPower::new(lpwr).sleep_deep(RtcSleepConfig::deep());
        }

        // Chip temperature every 10 s.
        if Instant::now() >= next_temp {
            next_temp = Instant::now() + Duration::from_secs(10);
            rpt.board.mcu_temp_deci = chip_temp.read();
        }

        let now_ms = Instant::now().as_millis();
        gestures.edge(Button::A, button.is_low(), now_ms);
        while let Some(g) = gestures.poll(now_ms) {
            // No screen, so no pages: a long press is the advert on any state of the board.
            if matches!(g, Gesture::Long(Button::A) | Gesture::HeldEnd(Button::A)) {
                rpt.send_advert(node, mc_now(), 0, true);
            }
        }

        // Wait until something is due or happens: the radio, the button, the console, or the
        // earliest deadline (at most a second).
        let mut due = Deadline::within(Duration::from_secs(1));
        due.at_mc(node.next_wakeup());
        due.at_mc(rpt.next_wakeup());
        due.at(radio.next_deadline());
        due.at(next_temp);
        if let Some(t) = gestures.next_deadline() {
            due.at_ms(t);
        }
        if now_ms < button_settle || button.is_low() != gestures.down(Button::A) {
            due.at_ms(now_ms + 10);
        }
        let deadline = due.get();
        if deadline <= Instant::now() {
            embassy_futures::yield_now().await;
        } else {
            let woke = select4(
                Timer::at(deadline),
                radio.wait_irq(),
                button.wait_for_any_edge(),
                console.wait_input(&mut wire),
            )
            .await;
            if let Either4::Third(()) = woke {
                button_settle = Instant::now().as_millis() + 60;
            }
        }
    }
}
