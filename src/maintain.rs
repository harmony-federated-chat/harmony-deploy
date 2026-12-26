// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command lines of `backup`, `restore` and `upgrade`.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Args;
use harmony_deploy::ops::{Context, Progress, backup, size};
use harmony_deploy::{Error, Result};

#[derive(Args)]
pub struct Common {
    /// The folder of the stack [default: /opt/harmony, or /opt/stacks/harmony]
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// docker, podman or a path [default: the one that has the stack]
    #[arg(long, env = "HARMONY_DEPLOY_ENGINE")]
    engine: Option<String>,
}

/// Copies the whole server into one file: database, uploads, keys, sign-in and settings. The
/// server keeps running.
#[derive(Args)]
pub struct Backup {
    #[command(flatten)]
    common: Common,
    /// Put it in this folder instead of `backups` in the stack's folder
    #[arg(long, value_name = "FOLDER")]
    to: Option<PathBuf>,
    /// Afterwards remove this server's older backups there, except the newest N
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    keep: Option<u32>,
}

static CANCEL: AtomicBool = AtomicBool::new(false);

/// Runs `work` in the stack's folder. Ctrl-C and a stop from cron or systemd end it cleanly.
fn with<T>(
    common: &Common,
    patience: Duration,
    work: impl FnOnce(&Context, &Path) -> Result<T>,
) -> Result<T> {
    if std::env::var_os("HARMONY_DEPLOY_CONTAINER").is_some() {
        return Err(Error(
            "In a container harmony-deploy cannot reach docker or podman. Use the program itself \
             for this: https://github.com/harmony-federated-chat/harmony-deploy"
                .into(),
        ));
    }
    let dir = common
        .dir
        .clone()
        .unwrap_or_else(|| crate::default_dir(Path::new("/opt")));
    let dir = std::path::absolute(&dir).map_err(|e| Error(format!("{}: {e}", dir.display())))?;
    let handler = ctrlc::set_handler(|| {
        if !CANCEL.swap(true, Ordering::Relaxed) {
            eprintln!("\nStopping. Wait until everything is in order again.");
        }
    });
    handler.map_err(|e| Error(format!("Could not listen for Ctrl-C: {e}")))?;
    let screen = std::io::stderr().is_terminal();
    let progress = |p: Progress<'_>| match p {
        Progress::Step(text) => println!("{text}"),
        Progress::Bytes { done, about } if screen => {
            eprint!("\r  {} of about {}    \r", size(done), size(about));
        }
        Progress::Bytes { .. } => {}
    };
    let cx = Context {
        engine: common.engine.as_deref(),
        cancel: &CANCEL,
        progress: &progress,
        patience,
    };
    work(&cx, &dir)
}

pub fn backup(args: Backup) -> Result<()> {
    let options = backup::Options {
        to: args.to,
        keep: args.keep.map(|k| k as usize),
    };
    let made = with(&args.common, Duration::ZERO, |cx, dir| {
        backup::make(cx, dir, &options)
    })?;
    println!(
        "Backup made: {} ({})\n\
         It holds all secrets of the server: whoever has the file has the server. Keep a copy on \
         another machine.",
        made.path.display(),
        size(made.size)
    );
    for old in &made.removed {
        println!("Removed the older {}", old.display());
    }
    Ok(())
}
