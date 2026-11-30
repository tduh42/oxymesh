//! The on-device interface of oxymesh (`docs/spec/ui.md`).
//!
//! `no_std` with `alloc` (ADR-0008): Ratatui keeps its cell buffers on the heap. The protocol
//! crates stay allocation-free. The same code renders on the M5's e-paper (through
//! `mousefood`), in a terminal (`mc ui`) and in snapshot tests.

#![no_std]
// The screens run on the device, where a panic restarts it (ADR-0013): no panicking calls,
// like the protocol crates.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod act;
pub mod app;
pub mod chrome;
pub mod clock;
pub mod demo;
pub mod geo;
pub mod input;
pub mod keyboard;
pub mod overlay;
pub mod panel;
pub mod refresh;
pub mod regions;
pub mod scene;
pub mod screens;
pub mod server;
pub mod status;
pub mod theme;
pub mod tour;
pub mod tune;

pub use act::{Intent, Outcome, perform};
pub use app::{App, Ble, BleState, Ctx, Health, RxSeen};
