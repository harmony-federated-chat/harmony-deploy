// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine of harmony-deploy: [`answers`] are validated, [`plan`] turns them into the files
//! of a folder and compares those with what is there, [`apply`] writes. Nothing here prints or
//! asks, so a command line and a terminal UI can both drive it. [`report`] has the texts.
//! [`ops`] has what is done with a server that is there: backup, restore, upgrade.

pub mod administrator;
pub mod answers;
pub mod apply;
pub mod cloudflare;
pub mod detect;
pub mod dns;
pub mod doctor;
pub mod env_file;
pub mod local;
pub mod managed;
pub mod memory;
pub mod net;
pub mod npm;
pub mod ops;
pub mod plan;
pub mod proxy;
pub mod render;
pub mod report;
pub mod secrets;
pub mod settings;
pub mod snippets;
pub mod stop;
pub mod tui;
pub mod wizard;
pub mod work;

/// An error for the person at the keyboard: what is wrong and what to do next.
#[derive(Debug)]
pub struct Error(pub String);

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Adds the path to an I/O error.
pub(crate) fn io_error(what: &str, path: &std::path::Path, e: &std::io::Error) -> Error {
    Error(format!("Could not {what} {}: {e}", path.display()))
}
