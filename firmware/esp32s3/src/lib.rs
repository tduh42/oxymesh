//! MeshCore-compatible firmware for the ESP32-S3: drivers and boards.
#![no_std]

extern crate alloc;

pub mod battery;
pub mod ble;
pub mod buzzer;
pub mod flashstore;
pub mod gps;
pub mod heltec_v4;
pub mod partition;
pub mod pca9557;
pub mod pcf8563;
pub mod run;
pub mod ssd1306;
pub mod ssd1681;
pub mod sx126x;
pub mod tsens;

/// ThinkNode M5 (`docs/spec/m5.md`).
pub mod m5 {
    /// Radio TCXO, on DIO3.
    pub const TCXO_MILLIVOLTS: u16 = 3300;
    /// PA current limit (`SX126X_CURRENT_LIMIT`).
    pub const OCP_MA: u16 = 140;
    pub const TX_POWER_MAX: i8 = 22;
    /// Battery measurement divider (2.0 in Meshtastic, 2.11 in MeshCore): not calibrated
    /// against a voltmeter yet (`docs/spec/m5.md` §3).
    pub const BATTERY_DIVIDER_MILLI: u32 = 2000;
}

/// ThinkNode M2 (`docs/spec/m2.md`): an SX1262 with DIO2 as the RF switch and no front-end module.
pub mod m2 {
    /// Radio TCXO, on DIO3 (`SX126X_DIO3_TCXO_VOLTAGE`).
    pub const TCXO_MILLIVOLTS: u16 = 3300;
    /// PA current limit (`SX126X_CURRENT_LIMIT`).
    pub const OCP_MA: u16 = 140;
}
