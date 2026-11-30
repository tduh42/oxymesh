//! The interface as a state machine: a stack of screens, a modal popup, a toast, the new
//! message banner. Fed with gestures and device notifications, it draws into a Ratatui frame
//! and queues `Intent`s; the runner applies them with [`crate::act::perform`] and reports the
//! outcome back. The App never touches the radio, the storage or the backlight itself.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use mc_node::Device;
use mc_node::device::UiEvent;
use mc_node::history::Peer;
use ratatui_core::buffer::CellDiffOption;
use ratatui_core::layout::{Alignment, Rect};
use ratatui_core::terminal::Frame;
use ratatui_core::text::Line;
use ratatui_widgets::block::Block;
use ratatui_widgets::clear::Clear;
use ratatui_widgets::paragraph::{Paragraph, Wrap};

use crate::act::{Intent, Outcome};
use crate::chrome::{self, Footer};
use crate::input::{Button, Gesture};
use crate::keyboard::Keyboard;
use crate::overlay::{Overlay, PixelRect};
use crate::panel::{COMPACT, Grid};
use crate::scene::Scene;
use crate::screens::{self, Home};
use crate::theme::{self, Symbols};

/// What the runner provides for one draw or one input.
#[derive(Debug, Clone, Copy)]
pub struct Ctx<'a> {
    pub dev: &'a Device,
    /// Monotonic time.
    pub now_ms: u64,
    /// Device clock, Unix seconds (below 2020: not set).
    pub unix: u32,
    pub tz_offset_min: i16,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub light: bool,
    /// The GPS, when it has a fix.
    pub gps: Option<GpsFix>,
    /// Satellites the GPS uses while it has no fix yet (`None`: off, or the runner cannot
    /// tell).
    pub gps_searching: Option<u8>,
    pub ble: Ble,
    pub health: Health<'a>,
    /// What the radio chip received since boot (`None` where the runner does not count).
    pub rx: Option<RxSeen>,
}

/// Packets the radio chip received since boot, before the node looked at them: the Signal
/// tool shows them, to tell "nothing on the air" from "nothing readable".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RxSeen {
    /// With a good checksum.
    pub ok: u32,
    /// Checksum or header errors: something was there, too weak or too noisy to read.
    pub damaged: u32,
}

impl Ctx<'_> {
    /// The local time, or `None` while nothing has set the clock since boot: the node then
    /// counts from its floor, which is no time to show (`mc_node::clock::Rtc::is_set`).
    pub fn time(&self) -> Option<crate::clock::DateTime> {
        if !self.dev.node.rtc.is_set() {
            return None;
        }
        crate::clock::local(self.unix, self.tz_offset_min)
    }
}

/// What the runner knows about the device's own health, shown in About (ADR-0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Health<'a> {
    /// Why the device last started, in words ("power on", "watchdog"); empty when unknown.
    pub restart: &'a str,
    /// Panics since the power came on.
    pub panics: u32,
    /// The last one's source file and line.
    pub panic_at: Option<(&'a str, u32)>,
    /// Times the radio chip was reset and set up again.
    pub radio_recoveries: u32,
    /// The radio chip does not answer.
    pub radio_down: bool,
    /// Storage writes that failed.
    pub store_errors: u32,
}

/// Bluetooth, as the runner reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ble {
    pub state: BleState,
    /// The PIN pairing asks for: the fixed one, or the one drawn at boot.
    pub pin: u32,
    /// Devices paired with this one.
    pub paired: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BleState {
    /// No Bluetooth here (the emulator before it simulates a phone).
    #[default]
    Off,
    /// Waiting for a phone.
    Advertising,
    /// A phone is pairing and asks for the PIN.
    Pairing,
    /// A phone is connected, paired or bonded.
    Connected,
}

/// A GPS position fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpsFix {
    /// Degrees × 1e6.
    pub lat: i32,
    pub lon: i32,
    pub satellites: u8,
}

/// Context handed to screens.
#[derive(Debug, Clone, Copy)]
pub struct Ui<'a> {
    pub ctx: &'a Ctx<'a>,
    pub sym: &'static Symbols,
    pub grid: Grid,
}

/// A-button input as screens see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Down by this many rows (more while A is held).
    Next(u16),
    Prev,
    Open,
}

/// A screen's answer to an input.
#[derive(Debug)]
pub enum Nav {
    Stay,
    Push(Box<dyn Screen>),
    /// Open a screen and run an intent (open a conversation and mark it read).
    PushWith(Box<dyn Screen>, Intent),
    /// Replace the current screen (steps of a flow).
    Replace(Box<dyn Screen>),
    Pop,
    /// Run the intent, show the toast if any, and go back.
    PopWith(Intent, Option<&'static str>),
    /// Run the intent and go back to Home.
    HomeWith(Intent),
    Intent(Intent),
    /// Run the intent and show the toast.
    IntentToast(Intent, &'static str),
    Confirm(Confirm),
    Toast(String),
}

/// A part of the screen drawn in pixels (`overlay`), in cells of the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Paint {
    Clock(Option<(u8, u8)>),
    Qr(String),
    /// Map points: label and position in thousandths of the half-width (east, north); we are
    /// at the center.
    Map(Vec<(String, i16, i16)>),
}

pub trait Screen: core::fmt::Debug {
    fn title(&self, ui: &Ui<'_>) -> String;
    fn draw(&mut self, f: &mut Frame<'_>, body: Rect, ui: &Ui<'_>);
    fn input(&mut self, _input: Input, _ui: &Ui<'_>) -> Nav {
        Nav::Stay
    }
    /// B click: `None` goes back (the default); a screen may use B itself (deleting text).
    fn back(&mut self, _ui: &Ui<'_>) -> Option<Nav> {
        None
    }
    fn footer(&self, _ui: &Ui<'_>) -> Footer {
        Footer::LIST
    }
    /// Whether the header shows the time (Home has its big clock instead).
    fn header_time(&self) -> bool {
        true
    }
    /// Pixel parts of the screen, as cell rectangles inside `body`.
    fn paints(&self, _body: Rect, _ui: &Ui<'_>) -> Vec<(Rect, Paint)> {
        Vec::new()
    }
    /// The whole body drawn in pixels on the panel (ADR-0011), `w`×`h`; `draw` stays the
    /// text version (terminal, snapshots). `None`: the cells and `paints` show.
    fn scene(&mut self, _w: u16, _h: u16, _ui: &Ui<'_>) -> Option<Scene> {
        None
    }
    /// The conversation shown, if any (no banner for it; new messages are read at once).
    fn peer(&self) -> Option<Peer> {
        None
    }
    /// The outcome of an intent this screen asked for.
    fn result(&mut self, _intent: &Intent, _outcome: &Outcome, _ui: &Ui<'_>) -> Nav {
        Nav::Stay
    }
    /// The text entry, for tests and scripts.
    fn keyboard(&self) -> Option<&Keyboard> {
        None
    }
    /// Text is being typed here: B deletes, one character per press (`App::typing`).
    fn typing(&self) -> bool {
        false
    }
    /// Needs its ticks to go on (a running range test): the device must not sleep through them.
    fn ticking(&self) -> bool {
        false
    }
    /// Called regularly while the screen is shown (the range test sends its pings here).
    fn tick(&mut self, _ui: &Ui<'_>) -> Nav {
        Nav::Stay
    }
}

/// Hold-to-confirm popup (`docs/spec/ui.md` §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub title: String,
    pub text: String,
    pub intent: Intent,
    pub toast: Option<&'static str>,
    held_ms: u32,
}

impl Confirm {
    pub fn new(title: &str, text: &str, intent: Intent) -> Self {
        Self {
            title: String::from(title),
            text: String::from(text),
            intent,
            toast: None,
            held_ms: 0,
        }
    }

    pub fn with_toast(mut self, t: &'static str) -> Self {
        self.toast = Some(t);
        self
    }
}

pub const CONFIRM_MS: u32 = 2_000;
pub const TOAST_MS: u64 = 3_000;

#[derive(Debug)]
pub struct App {
    stack: Vec<Box<dyn Screen>>,
    popup: Option<Confirm>,
    toast: Option<(String, u64)>,
    /// A received message not seen yet: its history entry.
    banner: Option<u32>,
    /// What the current hold of A is for: it acts once, then its other ticks are dropped.
    hold: HoldUse,
    intents: Vec<Intent>,
    grid: Grid,
    /// Drawing for the panel: overlays are painted, their cells skipped by Ratatui.
    panel: bool,
    overlays: Vec<Overlay>,
    dirty: bool,
    screen_changed: bool,
}

impl App {
    pub fn new(grid: Grid, panel: bool) -> Self {
        Self {
            stack: alloc::vec![Box::new(Home::default()) as Box<dyn Screen>],
            popup: None,
            toast: None,
            banner: None,
            hold: HoldUse::Free,
            intents: Vec::new(),
            grid,
            panel,
            overlays: Vec::new(),
            dirty: true,
            screen_changed: true,
        }
    }

    /// At boot: the first-boot setup, unless it was done or skipped.
    pub fn start(&mut self, ctx: &Ctx<'_>) {
        if !ctx.dev.node.prefs.ui.setup_done {
            self.push(Box::new(screens::setup_start()));
        }
    }

    pub fn grid(&self) -> Grid {
        self.grid
    }

    /// Follows the text size setting; true if the grid changed (the runner then rebuilds its
    /// terminal for [`App::grid`]).
    pub fn sync(&mut self, ctx: &Ctx<'_>) -> bool {
        let want = if ctx.dev.node.prefs.ui.compact {
            COMPACT
        } else {
            crate::panel::LARGE
        };
        if want != self.grid {
            self.set_grid(want);
            return true;
        }
        false
    }

    /// The runner rebuilds its terminal for the new grid.
    pub fn set_grid(&mut self, grid: Grid) {
        self.grid = grid;
        self.dirty = true;
        self.screen_changed = true;
    }

    /// The toast showing, if any (tests).
    pub fn toast_text(&self) -> Option<&str> {
        self.toast.as_ref().map(|(t, _)| t.as_str())
    }

    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    pub fn popup(&self) -> Option<&Confirm> {
        self.popup.as_ref()
    }

    pub fn banner(&self) -> Option<u32> {
        self.banner
    }

    /// The text entry on screen, if any.
    pub fn keyboard(&self) -> Option<&Keyboard> {
        self.stack.last().and_then(|s| s.keyboard())
    }

    /// Text is being typed. The runner then makes every short press of B a click at once
    /// (`Gestures::set_immediate_b`): B deletes there, and must neither wait for a double
    /// click nor be taken for one.
    pub fn typing(&self) -> bool {
        self.stack.last().is_some_and(|s| s.typing())
    }

    /// Nothing on screen waits for a tick: no toast to clear, no screen counting time. A device
    /// that may sleep (ADR-0014) can then skip the interface's ticks.
    pub fn at_rest(&self) -> bool {
        self.toast.is_none() && !self.stack.last().is_some_and(|s| s.ticking())
    }

    /// Something changed since the last draw.
    pub fn take_dirty(&mut self) -> bool {
        core::mem::take(&mut self.dirty)
    }

    /// The screen changed since the last call (refresh policy).
    pub fn take_screen_changed(&mut self) -> bool {
        core::mem::take(&mut self.screen_changed)
    }

    /// What the runner must apply now ([`crate::act::perform`]), in order.
    pub fn take_intents(&mut self) -> Vec<Intent> {
        core::mem::take(&mut self.intents)
    }

    /// The runner applied `intent`: the screen that asked may react.
    pub fn done(&mut self, intent: &Intent, outcome: &Outcome, ctx: &Ctx<'_>) {
        self.dirty = true;
        match (intent, outcome) {
            (_, Outcome::Failed(_)) => self.toast("Failed", ctx.now_ms),
            // The message left: "Delivered" or "Failed" follows (`ui.md` §4).
            (Intent::SendText { .. } | Intent::SendChannel { .. }, Outcome::Message(_)) => {
                self.toast("Sent", ctx.now_ms);
            }
            _ => {}
        }
        let ui = make_ui(self.grid, ctx);
        let nav = match self.stack.last_mut() {
            Some(s) => s.result(intent, outcome, &ui),
            None => Nav::Stay,
        };
        self.apply(nav, ctx);
    }

    pub fn toast(&mut self, text: &str, now_ms: u64) {
        self.toast = Some((String::from(text), now_ms + TOAST_MS));
        self.dirty = true;
    }

    /// Timers: toasts expire, the screen on top may act. Call a few times a second.
    pub fn tick(&mut self, ctx: &Ctx<'_>) {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, until)| ctx.now_ms >= *until)
        {
            self.toast = None;
            self.dirty = true;
        }
        let ui = make_ui(self.grid, ctx);
        let nav = match self.stack.last_mut() {
            Some(s) => s.tick(&ui),
            None => Nav::Stay,
        };
        if !matches!(nav, Nav::Stay) {
            self.dirty = true;
            self.apply(nav, ctx);
        }
    }

    /// A notification from the device (`Device::poll_ui`).
    pub fn event(&mut self, e: &UiEvent, ctx: &Ctx<'_>) {
        self.dirty = true;
        // A message sent from the device was acknowledged, or given up.
        if let UiEvent::Status { seq } = *e
            && let Some(m) = ctx.dev.history().get(seq)
            && m.outgoing
        {
            match m.status {
                mc_node::history::Status::Delivered { rtt_ms } => {
                    let t = format!("Delivered {}.{} s", rtt_ms / 1000, rtt_ms % 1000 / 100);
                    self.toast(&t, ctx.now_ms);
                }
                mc_node::history::Status::Failed => self.toast("Failed", ctx.now_ms),
                _ => {}
            }
        }
        if let UiEvent::Message {
            seq,
            peer,
            outgoing: false,
        } = *e
        {
            let shown = self.stack.last().and_then(|s| s.peer());
            if shown == Some(peer) {
                // Already on screen: read.
                self.intents.push(Intent::MarkRead(peer));
            } else if matches!(peer, Peer::Contact(_)) {
                // Banner for direct messages only; channels just count as unread.
                self.banner = Some(seq);
            }
        }
    }

    /// A gesture.
    pub fn gesture(&mut self, g: Gesture, ctx: &Ctx<'_>) {
        self.dirty = true;
        let mut g = g;
        // A held A is a long press, once (holding is how people validate). A hold-to-confirm
        // popup counts only a hold that started on it: the one that opened it never confirms.
        match g {
            Gesture::HeldEnd(Button::A) => self.hold = HoldUse::Free,
            Gesture::Held(Button::A, _) => match (self.hold, self.popup.is_some()) {
                (HoldUse::Free, false) => {
                    self.hold = HoldUse::Screen;
                    g = Gesture::Long(Button::A);
                }
                (HoldUse::Free, true) => self.hold = HoldUse::Popup,
                (HoldUse::Popup, true) => {}
                _ => return,
            },
            _ => {}
        }
        if g == Gesture::Long(Button::B) {
            self.intents.push(Intent::ToggleLight);
            return;
        }
        // A phone is pairing: its PIN covers the screen, and a press must not act on a screen
        // nobody can see.
        if ctx.ble.state == BleState::Pairing {
            return;
        }
        if let Some(seq) = self.banner {
            // The first press acts on the banner and is never lost.
            match g {
                Gesture::Click(Button::A)
                | Gesture::Double(Button::A)
                | Gesture::Long(Button::A) => {
                    self.banner = None;
                    if let Some(m) = ctx.dev.history().get(seq) {
                        let peer = m.peer;
                        self.apply(
                            Nav::PushWith(
                                Box::new(screens::Conversation::new(peer)),
                                Intent::MarkRead(peer),
                            ),
                            ctx,
                        );
                    }
                    return;
                }
                Gesture::Click(Button::B)
                | Gesture::Double(Button::B)
                | Gesture::Triple(Button::B)
                | Gesture::Quad(Button::B) => {
                    self.banner = None;
                    return;
                }
                _ => {}
            }
        }
        // While typing, B only deletes: presses counted as a double click or more are that many
        // deletes, never Home (two quick deletes would throw the text away). They stop with
        // the text entry: the press that cancels it is the last.
        if self.typing() && self.popup.is_none() {
            let presses = match g {
                Gesture::Double(Button::B) => 2,
                Gesture::Triple(Button::B) => 3,
                Gesture::Quad(Button::B) => 4,
                _ => 0,
            };
            if presses > 0 {
                for _ in 0..presses {
                    if !self.typing() {
                        break;
                    }
                    self.gesture(Gesture::Click(Button::B), ctx);
                }
                return;
            }
        }
        match g {
            // Home's shortcuts (`docs/spec/ui.md` §3): B ×3 the buzzer, B ×4 the previews.
            Gesture::Triple(Button::B) | Gesture::Quad(Button::B)
                if self.stack.len() == 1 && self.popup.is_none() =>
            {
                let mut u = ctx.dev.node.prefs.ui;
                let toast = if g == Gesture::Triple(Button::B) {
                    u.buzzer = (u.buzzer.min(2) + 1) % 3;
                    match u.buzzer {
                        0 => "Buzzer: off",
                        1 => "Buzzer: quiet",
                        _ => "Buzzer: on",
                    }
                } else {
                    u.previews = mc_node::Previews::from_u8((u.previews.to_u8() + 1) % 3);
                    match u.previews {
                        mc_node::Previews::Shown => "Previews: shown",
                        mc_node::Previews::Sender => "Previews: sender only",
                        mc_node::Previews::Hidden => "Previews: hidden",
                    }
                };
                self.intents.push(Intent::SetUi(u));
                self.toast(toast, ctx.now_ms);
                return;
            }
            // Elsewhere, more than two presses of B are a double click: Home.
            Gesture::Double(Button::B) | Gesture::Triple(Button::B) | Gesture::Quad(Button::B) => {
                self.popup = None;
                if self.stack.len() > 1 {
                    self.stack.truncate(1);
                    self.screen_changed = true;
                }
                return;
            }
            Gesture::Click(Button::B) => {
                if self.popup.take().is_some() {
                    return;
                }
                let ui = make_ui(self.grid, ctx);
                let own = self.stack.last_mut().and_then(|s| s.back(&ui));
                match own {
                    Some(nav) => self.apply(nav, ctx),
                    None => {
                        if self.stack.len() > 1 {
                            self.stack.pop();
                            self.screen_changed = true;
                        }
                    }
                }
                return;
            }
            _ => {}
        }
        if let Some(p) = self.popup.as_mut() {
            match g {
                Gesture::Held(Button::A, ms) => {
                    p.held_ms = ms;
                    if ms >= CONFIRM_MS {
                        let (intent, toast) = (p.intent.clone(), p.toast);
                        self.popup = None;
                        if let Some(t) = toast {
                            self.toast(t, ctx.now_ms);
                        }
                        self.intents.push(intent);
                    }
                }
                Gesture::HeldEnd(Button::A) => p.held_ms = 0,
                _ => {}
            }
            return;
        }
        let input = match g {
            Gesture::Click(Button::A) => Input::Next(1),
            Gesture::Double(Button::A) => Input::Prev,
            Gesture::Long(Button::A) => Input::Open,
            _ => return,
        };
        let ui = make_ui(self.grid, ctx);
        let nav = match self.stack.last_mut() {
            Some(s) => s.input(input, &ui),
            None => Nav::Stay,
        };
        self.apply(nav, ctx);
    }

    fn apply(&mut self, nav: Nav, ctx: &Ctx<'_>) {
        match nav {
            Nav::Stay => {}
            Nav::Push(s) => self.push(s),
            Nav::PushWith(s, i) => {
                self.push(s);
                self.intents.push(i);
            }
            Nav::Replace(s) => {
                if self.stack.len() > 1 {
                    self.stack.pop();
                }
                self.push(s);
            }
            Nav::Pop => {
                if self.stack.len() > 1 {
                    self.stack.pop();
                    self.screen_changed = true;
                }
            }
            Nav::PopWith(i, toast) => {
                self.intents.push(i);
                if let Some(t) = toast {
                    self.toast(t, ctx.now_ms);
                }
                if self.stack.len() > 1 {
                    self.stack.pop();
                    self.screen_changed = true;
                }
            }
            Nav::HomeWith(i) => {
                self.intents.push(i);
                self.stack.truncate(1);
                self.screen_changed = true;
            }
            Nav::Intent(i) => self.intents.push(i),
            Nav::IntentToast(i, t) => {
                self.toast(t, ctx.now_ms);
                self.intents.push(i);
            }
            Nav::Confirm(c) => self.popup = Some(c),
            Nav::Toast(t) => self.toast(&t, ctx.now_ms),
        }
    }

    /// Draws the whole grid. On the panel, the cells under overlays are marked skipped and the
    /// overlays are kept for [`App::overlays`].
    pub fn draw(&mut self, f: &mut Frame<'_>, ctx: &Ctx<'_>) {
        let area = f.area();
        self.draw_in(f, area, ctx);
    }

    /// Draws into `area` only (the emulator frames the device inside a larger terminal).
    /// Overlay pixels are relative to `area`'s top-left cell.
    pub fn draw_in(&mut self, f: &mut Frame<'_>, area: Rect, ctx: &Ctx<'_>) {
        let ui = make_ui(self.grid, ctx);
        let areas = chrome::areas(area);
        let Some(top) = self.stack.last_mut() else {
            return;
        };
        let title = top.title(&ui);
        let header_time = top.header_time();
        chrome::header(f, areas.header, &title, header_time, &ui);
        self.overlays.clear();
        let covered = self.popup.is_some() || self.banner.is_some();
        let (cw, ch) = cell_px(self.grid);
        let px = |cells: Rect| PixelRect {
            x: i32::from(cells.x - area.x) * cw as i32,
            y: i32::from(cells.y - area.y) * ch as i32,
            w: u32::from(cells.width) * cw,
            h: u32::from(cells.height) * ch,
        };
        // A banner or a popup keeps the screen's own drawing: it fades under the card.
        let body_scene = if self.panel {
            let at = px(areas.body);
            top.scene(at.w as u16, at.h as u16, &ui)
                .map(|scene| (at, scene))
        } else {
            None
        };
        // The text version is for the terminal and the snapshots: the panel only needs one.
        if body_scene.is_none() {
            top.draw(f, areas.body, &ui);
        }
        if let Some((at, scene)) = body_scene {
            skip(f, areas.body);
            self.overlays.push(Overlay::Scene { at, scene });
        } else if self.panel && !covered {
            for (cells, paint) in top.paints(areas.body, &ui) {
                let cells = cells.intersection(areas.body);
                for y in cells.top()..cells.bottom() {
                    for x in cells.left()..cells.right() {
                        f.buffer_mut()[(x, y)].set_diff_option(CellDiffOption::Skip);
                    }
                }
                let at = PixelRect {
                    x: i32::from(cells.x - area.x) * cw as i32,
                    y: i32::from(cells.y - area.y) * ch as i32,
                    w: u32::from(cells.width) * cw,
                    h: u32::from(cells.height) * ch,
                };
                self.overlays.push(match paint {
                    Paint::Clock(time) => Overlay::Clock { at, time },
                    Paint::Qr(text) => Overlay::Qr { at, text },
                    Paint::Map(points) => Overlay::Map { at, points },
                });
            }
        }
        let hints = if self.popup.is_some() {
            Footer {
                a_click: None,
                a_hold: Some("confirm"),
                a_double: None,
                b_click: Some("cancel"),
                b_hold: None,
            }
        } else if self.banner.is_some() {
            Footer {
                a_click: None,
                a_hold: Some("open"),
                a_double: None,
                b_click: Some("later"),
                b_hold: None,
            }
        } else {
            top.footer(&ui)
        };
        let toast = self.toast.as_ref().map(|(t, _)| t.as_str());
        chrome::footer(f, areas.footer, &hints, toast, &ui);
        // The header and footer in pixels; the footer runs to the panel's bottom edge.
        let mut chrome_overlays = Vec::new();
        if self.panel {
            let at = px(areas.header);
            skip(f, areas.header);
            chrome_overlays.push(Overlay::Scene {
                at,
                scene: chrome::header_scene(at.w as u16, at.h as u16, &title, header_time, &ui),
            });
            let mut at = px(areas.footer);
            at.h =
                at.h.max(crate::panel::HEIGHT.saturating_sub(at.y.max(0) as u32));
            skip(f, areas.footer);
            chrome_overlays.push(Overlay::Scene {
                at,
                scene: chrome::footer_scene(at.w as u16, at.h as u16, &hints, toast, &ui),
            });
        }
        if let Some(p) = &self.popup {
            if self.panel {
                // On the panel: a card over the faded screen, pixels or text alike.
                let at = px(areas.body);
                let scene = confirm_scene(at.w as u16, at.h as u16, p);
                self.overlays.push(Overlay::Over { at, scene });
            } else {
                draw_confirm(f, areas.body, p, &ui);
            }
        } else if let Some(seq) = self.banner {
            let rows = draw_banner(f, areas.body, seq, &ui);
            if self.panel {
                let at = px(areas.body);
                // Over a text screen, the text banner's cells are left to the card: they are
                // blanked first.
                let blank = if self
                    .overlays
                    .iter()
                    .any(|o| matches!(o, Overlay::Scene { .. }))
                {
                    0
                } else {
                    skip(f, rows);
                    rows.height as i16 * ch as i16
                };
                if let Some(scene) = banner_scene(at.w as u16, at.h as u16, blank, seq, &ui) {
                    self.overlays.push(Overlay::Over { at, scene });
                }
            }
        }
        // A phone pairing covers everything: its PIN is the one thing to read.
        if ctx.ble.state == BleState::Pairing {
            self.overlays.clear();
            let cells = draw_pairing(f, areas.body, ctx.ble.pin);
            if self.panel && cells.height > 0 {
                let (cw, ch) = cell_px(self.grid);
                for y in cells.top()..cells.bottom() {
                    for x in cells.left()..cells.right() {
                        f.buffer_mut()[(x, y)].set_diff_option(CellDiffOption::Skip);
                    }
                }
                self.overlays.push(Overlay::Pin {
                    at: PixelRect {
                        x: i32::from(cells.x - area.x) * cw as i32,
                        y: i32::from(cells.y - area.y) * ch as i32,
                        w: u32::from(cells.width) * cw,
                        h: u32::from(cells.height) * ch,
                    },
                    pin: ctx.ble.pin,
                });
            }
        }
        self.overlays.extend(chrome_overlays);
    }

    /// Pixel overlays of the last draw, to paint over the panel frame.
    pub fn overlays(&self) -> &[Overlay] {
        &self.overlays
    }

    /// Opens a screen directly (tests, emulator scripts).
    pub fn push(&mut self, s: Box<dyn Screen>) {
        self.stack.push(s);
        self.screen_changed = true;
        self.dirty = true;
    }
}

/// Who the current hold of A belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldUse {
    /// No hold, or none that acted yet.
    Free,
    /// It acted as a long press on the screen; the rest of it is dropped.
    Screen,
    /// It started on a hold-to-confirm popup and counts towards it.
    Popup,
}

/// Cells the panel leaves to an overlay.
fn skip(f: &mut Frame<'_>, cells: Rect) {
    let cells = cells.intersection(f.area());
    for y in cells.top()..cells.bottom() {
        for x in cells.left()..cells.right() {
            f.buffer_mut()[(x, y)].set_diff_option(CellDiffOption::Skip);
        }
    }
}

fn make_ui<'a>(grid: Grid, ctx: &'a Ctx<'a>) -> Ui<'a> {
    Ui {
        ctx,
        sym: theme::symbols(grid),
        grid,
    }
}

/// Size of a cell in pixels.
pub fn cell_px(grid: Grid) -> (u32, u32) {
    if grid == COMPACT { (6, 10) } else { (8, 13) }
}

/// A phone is pairing: the PIN over the whole body. Returns the cells meant for the big
/// digits; they hold the PIN as text too, for the terminal.
fn draw_pairing(f: &mut Frame<'_>, body: Rect, pin: u32) -> Rect {
    f.render_widget(Clear, body);
    let block = Block::bordered().title(Line::from("Bluetooth pairing"));
    let inner = block.inner(body);
    f.render_widget(block, body);
    let w = usize::from(inner.width);
    let text = alloc::vec![
        Line::from(chrome::fit("A phone wants to pair.", w)),
        Line::from(chrome::fit("Type this PIN on it:", w)),
    ];
    f.render_widget(
        Paragraph::new(text),
        Rect {
            height: 2.min(inner.height),
            ..inner
        },
    );
    let top = (inner.y + 3).min(inner.bottom());
    let digits = Rect {
        y: top,
        height: inner.bottom().saturating_sub(top).saturating_sub(1).min(5),
        ..inner
    };
    if digits.height > 0 {
        let s = format!("{:03} {:03}", pin / 1000 % 1000, pin % 1000);
        f.render_widget(
            Paragraph::new(Line::from(s)).alignment(Alignment::Center),
            Rect {
                y: digits.y + digits.height / 2,
                height: 1,
                ..digits
            },
        );
    }
    digits
}

/// The banner on the panel: the body faded, and a card with the sender, when, and the
/// start of the text. `blank` pixels at the top are white first (the text banner's cells).
fn banner_scene(w: u16, h: u16, blank: i16, seq: u32, ui: &Ui<'_>) -> Option<Scene> {
    use crate::scene::{self, Align, Font, Icon, IconSize};
    let m = ui.ctx.dev.history().get(seq)?;
    let mut sc = Scene::new();
    if blank > 0 {
        sc.rect(0, 0, w, blank as u16, 0, Some(false), None);
    }
    sc.dither(0, 0, w, h);
    let (x, y, cw) = (6i16, 8i16, w.saturating_sub(15));
    let text = screens::preview_text(ui, m);
    let lines = scene::wrap(Font::R10, &text, cw as i16 - 16);
    let n = lines.len().clamp(1, 3) as i16;
    let chh = (34 + 13 * n) as u16;
    // A shadow, then the card.
    sc.rect(x + 3, y + 3, cw, chh, 6, Some(true), None);
    sc.rect(x, y, cw, chh, 6, Some(false), Some(true));
    sc.rect(x + 1, y + 1, cw - 2, chh - 2, 5, None, Some(true));
    sc.icon(x + 8, y + 7, Icon::Mail, IconSize::S16, true);
    let when = crate::clock::ago(m.at, ui.ctx.unix);
    let right = x + cw as i16 - 8;
    sc.text(right, y + 19, Font::R8, Align::Right, true, &when);
    let who = screens::notice_sender(ui, m.peer);
    let room = right - (x + 30) - scene::width(Font::R8, &when) - 6;
    sc.text(
        x + 30,
        y + 20,
        Font::B12,
        Align::Left,
        true,
        &scene::ellipsize(Font::B12, &who, room),
    );
    for (i, l) in lines.iter().take(3).enumerate() {
        let l = if i == 2 && lines.len() > 3 {
            scene::ellipsize(Font::R10, &format!("{l} ..."), cw as i16 - 16)
        } else {
            l.clone()
        };
        sc.text(
            x + 8,
            y + 39 + 13 * i as i16,
            Font::R10,
            Align::Left,
            true,
            &l,
        );
    }
    Some(sc)
}

/// The hold-to-confirm popup on the panel: a card in the middle of the faded screen, with
/// what will happen, and a bar that fills while A is held.
fn confirm_scene(w: u16, h: u16, p: &Confirm) -> Scene {
    use crate::scene::{self, Align, Font, Icon, IconSize};
    let mut sc = Scene::new();
    sc.dither(0, 0, w, h);
    let (x, cw) = (6i16, w.saturating_sub(15));
    let inner = cw as i16 - 16;
    let lines = scene::wrap(Font::R10, &p.text, inner);
    let n = lines.len().clamp(1, 4) as i16;
    // The title, the text, then the hint and the bar.
    let text_top = 39i16;
    let chh = (text_top + 13 * n + 28) as u16;
    let y = ((h as i16 - chh as i16) / 2 - 2).max(2);
    // A shadow, then the card.
    sc.rect(x + 3, y + 3, cw, chh, 6, Some(true), None);
    sc.rect(x, y, cw, chh, 6, Some(false), Some(true));
    sc.rect(x + 1, y + 1, cw - 2, chh - 2, 5, None, Some(true));
    sc.icon(x + 8, y + 7, Icon::Warning, IconSize::S16, true);
    sc.text(
        x + 30,
        y + 20,
        Font::B12,
        Align::Left,
        true,
        &scene::ellipsize(Font::B12, &p.title, inner - 22),
    );
    for (i, l) in lines.iter().take(4).enumerate() {
        let l = if i == 3 && lines.len() > 4 {
            scene::ellipsize(Font::R10, &format!("{l} ..."), inner)
        } else {
            l.clone()
        };
        sc.text(
            x + 8,
            y + text_top + 13 * i as i16,
            Font::R10,
            Align::Left,
            true,
            &l,
        );
    }
    let by = y + text_top + 13 * n;
    let left = CONFIRM_MS.saturating_sub(p.held_ms);
    sc.text(
        x + 8,
        by + 6,
        Font::R8,
        Align::Left,
        true,
        "Hold A to confirm",
    );
    sc.text(
        x + cw as i16 - 8,
        by + 6,
        Font::R8,
        Align::Right,
        true,
        &format!("{}.{} s", left / 1000, left % 1000 / 100),
    );
    let bar = cw.saturating_sub(16);
    sc.rect(x + 8, by + 11, bar, 9, 3, None, Some(true));
    let filled = (u32::from(bar) * p.held_ms.min(CONFIRM_MS) / CONFIRM_MS) as u16;
    if filled > 0 {
        sc.rect(x + 8, by + 11, filled.max(4), 9, 3, Some(true), None);
    }
    sc
}

/// New direct message: sender and the start of the text, over the top of the body.
/// Returns the rows it took.
fn draw_banner(f: &mut Frame<'_>, body: Rect, seq: u32, ui: &Ui<'_>) -> Rect {
    let Some(m) = ui.ctx.dev.history().get(seq) else {
        return Rect { height: 0, ..body };
    };
    let w = usize::from(body.width);
    let area = Rect {
        height: 4.min(body.height),
        ..body
    };
    f.render_widget(Clear, area);
    let text = screens::preview_text(ui, m);
    let title = if screens::previews(ui).sender() {
        format!("New message: {}", screens::peer_name(ui, m.peer))
    } else {
        String::from("New message")
    };
    let mut lines = alloc::vec![Line::from(chrome::fit(&title, w))];
    for l in chrome::wrap(&text, w)
        .into_iter()
        .take(usize::from(area.height) - 1)
    {
        lines.push(Line::from(l));
    }
    f.render_widget(Paragraph::new(lines).style(theme::reversed()), area);
    area
}

fn draw_confirm(f: &mut Frame<'_>, body: Rect, p: &Confirm, ui: &Ui<'_>) {
    let inner_w = usize::from(body.width.saturating_sub(2)).max(1);
    // Borders, the wrapped text (one spare row for word wrapping), a blank, two lines.
    let text_rows = p.text.chars().count().div_ceil(inner_w) + 1;
    let h = u16::try_from(2 + text_rows + 3)
        .unwrap_or(u16::MAX)
        .min(body.height);
    let area = Rect {
        y: body.y + (body.height - h) / 2,
        height: h,
        ..body
    };
    f.render_widget(Clear, area);
    let left = CONFIRM_MS.saturating_sub(p.held_ms);
    let bar_len = inner_w.saturating_sub(8);
    let filled = bar_len * p.held_ms.min(CONFIRM_MS) as usize / CONFIRM_MS as usize;
    let progress = format!(
        "{}{} {}.{} s",
        "█".repeat(filled),
        ui.sym.dot.repeat(bar_len - filled),
        left / 1000,
        left % 1000 / 100
    );
    let block = Block::bordered().title(Line::from(chrome::fit(&p.title, inner_w)));
    let text = alloc::vec![
        Line::from(p.text.as_str()),
        Line::from(""),
        Line::from(String::from("Hold A to confirm")).style(theme::label()),
        Line::from(progress),
    ];
    f.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: true }).block(block),
        area,
    );
}
