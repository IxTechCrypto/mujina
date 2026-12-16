//! Run directly with rustc --test on hosts without Linux input devices.
#![allow(dead_code)]
use std::fs;
#[path = "../src/nano_panel.rs"]
mod nano_panel;
#[path = "../src/panel.rs"]
mod panel;
fn toggle_page() {
    panic!("Unexpected page change")
}
