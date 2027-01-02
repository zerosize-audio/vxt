//! Standalone host for testing the emulator without a DAW.
//!
//! `cargo run --release -p vxt-plugin --bin vxt-standalone -- --help`

use nice_plug::prelude::*;
use vxt_plugin::VxtEmulator;

fn main() {
    nice_export_standalone::<VxtEmulator>();
}
