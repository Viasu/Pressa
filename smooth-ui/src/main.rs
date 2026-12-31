#![windows_subsystem = "windows"]
mod app;
#[path = "../../src/bin/pinezip/drag.rs"]
mod drag;
mod engine;
mod forms;
mod host;
mod input;
mod interaction;
mod language;
mod logo;
mod options;
#[path = "../../src/bin/pinezip/prefs.rs"]
mod prefs;
#[path = "../../src/bin/pinezip/telemetry.rs"]
mod telemetry;
mod themes;
#[path = "../../src/bin/pinezip/tree.rs"]
mod tree;
mod uia;
mod view;
#[path = "../../src/bin/pinezip/worker.rs"]
mod worker;

use app::{Action, Page, State};
use input::{copy_text, prompt};
use smooth_shapes::{Rect, rect};
use std::path::PathBuf;

fn main() {
    if let Err(e) = host::run() {
        eprintln!("Pressa: {e}");
        rfd::MessageDialog::new()
            .set_title("Pressa")
            .set_description(e.to_string())
            .set_level(rfd::MessageLevel::Error)
            .show();
        std::process::exit(1);
    }
}
