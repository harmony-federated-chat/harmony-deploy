// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Ctrl-C, a stop from cron or systemd and a terminal that goes away. The program can have only
//! one handler for them, and whoever has to stop looks at [`STOP`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Error, Result};

pub static STOP: AtomicBool = AtomicBool::new(false);

/// From here on they only set [`STOP`].
pub fn listen() -> Result<()> {
    static ONCE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let begun = ONCE.get_or_init(|| {
        ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())
    });
    begun
        .clone()
        .map_err(|e| Error(format!("Could not listen for Ctrl-C: {e}")))
}
