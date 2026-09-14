#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app;
pub mod catalog;
pub mod coach;
mod error;
mod initial;
pub mod memory;
mod model;
mod profile;
mod reader;
mod restrictions;
mod ui;
pub mod windows;

pub use error::{Error, Result};
pub use model::*;
pub use profile::VerifiedProfile;
pub use reader::{DuelReader, ReaderOptions};

pub(crate) fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn main() {
    app::run_application();
}
