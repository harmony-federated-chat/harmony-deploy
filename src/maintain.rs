// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command lines of `backup`, `restore` and `upgrade`.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Args;
use harmony_deploy::ops::{Context, Progress, Stack, backup, reset, restore, size, upgrade};
use harmony_deploy::{Error, Result, report};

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

/// Brings a server back from a backup: into an empty folder, or in the place of the server that is
/// there. What was there is moved aside, not deleted.
#[derive(Args)]
pub struct Restore {
    /// The file that `backup` made
    file: PathBuf,
    #[command(flatten)]
    common: Common,
    /// Replace the server that is in the folder without a question. Give its domain
    #[arg(long, value_name = "DOMAIN")]
    replace: Option<String>,
    /// Start the server afterwards. One that was running is started again in any case
    #[arg(long)]
    up: bool,
    /// Another image for Harmony than the one in the backup
    #[arg(long)]
    image: Option<String>,
    #[command(flatten)]
    patience: Patience,
}

/// Brings the server to a new version. It makes a backup first, and when the new version does not
/// come up, it puts the old one back.
#[derive(Args)]
pub struct Upgrade {
    #[command(flatten)]
    common: Common,
    /// The new version [default: the newest of the tag in use]
    #[arg(long)]
    image: Option<String>,
    /// Do not ask
    #[arg(long, short)]
    yes: bool,
    #[command(flatten)]
    patience: Patience,
}

/// Ends the server and makes room for a new, empty one. Everything there is, is moved to a folder
/// with the date, not deleted.
#[derive(Args)]
pub struct Reset {
    #[command(flatten)]
    common: Common,
    /// Reset without a question. Give the server's domain
    #[arg(long, value_name = "DOMAIN")]
    confirm: Option<String>,
    /// Do not make a backup file first
    #[arg(long)]
    no_backup: bool,
}

#[derive(Args)]
struct Patience {
    /// How many minutes the server may take to come up. Large databases take a while
    #[arg(long, value_name = "MINUTES", default_value_t = 15)]
    timeout: u32,
}

impl Patience {
    fn get(&self) -> Duration {
        Duration::from_secs(u64::from(self.timeout.max(1)) * 60)
    }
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

pub fn restore(args: Restore) -> Result<()> {
    let options = restore::Options {
        up: args.up,
        image: args.image,
    };
    let done = with(&args.common, args.patience.get(), |cx, dir| {
        let prepared = restore::prepare(cx, &args.file, dir)?;
        println!(
            "The backup is complete: {}, made {}.",
            prepared.manifest.domain, prepared.manifest.made
        );
        if let Some(there) = &prepared.present {
            println!(
                "\nIn {} is already a server: {}. The backup takes its place. What is there now, \
                 also everything written since the backup, is moved aside and not deleted.{}",
                dir.display(),
                there.domain,
                if there.running {
                    " The server is away for a moment."
                } else {
                    ""
                }
            );
            let typed = match &args.replace {
                Some(domain) => domain.clone(),
                None => ask(
                    &format!("Type {} to go on: ", there.domain),
                    &format!(
                        "Add --replace {} to do this without a question.",
                        there.domain
                    ),
                )?,
            };
            if typed.trim() != there.domain {
                return Err(Error(format!(
                    "That is not {}. Nothing was changed.",
                    there.domain
                )));
            }
        }
        restore::run(cx, &prepared, &options).map(|r| (r, dir.to_owned()))
    });
    let (done, dir) = done?;
    println!("Restored in {}.", dir.display());
    for note in &done.notes {
        println!("Note: {note}");
    }
    if let Some(file) = &done.how_to_go_back {
        println!("What was there before is in:");
        for place in &done.aside {
            println!("  {place}");
        }
        println!(
            "How to go back to it is in {}. When you do not need it any more, remove it with:",
            file.display()
        );
        for command in &done.remove {
            println!("  {command}");
        }
    }
    if done.started {
        println!("The server is running.");
    } else {
        println!("To start it:\n{}", done.start);
    }
    println!(
        "On another machine, or with another address: change the DNS records, and tell voice the new \
         address with\n  harmony-deploy init --dir {} --public-ips <address> --up",
        dir.display()
    );
    Ok(())
}

fn ask(question: &str, without: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        return Err(Error(format!("Nothing was changed. {without}")));
    }
    print!("{question}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error(format!("Could not read your answer: {e}")))?;
    Ok(line)
}

pub fn reset(args: Reset) -> Result<()> {
    with(&args.common, Duration::ZERO, |cx, dir| {
        let stack = Stack::open(dir)?;
        println!("{}\n", reset::losses(&stack));
        println!(
            "{}",
            if args.no_backup {
                "No backup file is made (--no-backup)."
            } else {
                "First it makes a backup file. The server must be running for that; --no-backup \
                 leaves it out."
            }
        );
        let typed = match &args.confirm {
            Some(domain) => domain.clone(),
            None => ask(
                &format!("Type {} to go on: ", stack.domain),
                &format!(
                    "Add --confirm {} to do this without a question.",
                    stack.domain
                ),
            )?,
        };
        let done = reset::run(cx, dir, &typed, !args.no_backup)?;
        println!("{}", report::reset(&done));
        println!("Run harmony-deploy to set up the new one. The old answers are filled in.");
        Ok(())
    })
}

pub fn upgrade(args: Upgrade) -> Result<()> {
    with(&args.common, args.patience.get(), |cx, dir| {
        let offer = upgrade::check(cx, dir, args.image.as_deref())?;
        println!(
            "From {} ({})\nto   {} ({})",
            offer.from.image, offer.from.about, offer.to.image, offer.to.about
        );
        if offer.up_to_date {
            upgrade::run(cx, &offer)?;
            println!("This is the version that is running. There is nothing to upgrade.");
            return Ok(());
        }
        let files = offer.changed_files();
        if !files.is_empty() {
            println!("Files that change: {}", files.join(", "));
        }
        if !args.yes {
            println!(
                "\nThe server is away while it makes a backup and starts the new version: usually a \
                 minute or two, longer with much data."
            );
            let typed = ask(
                "Upgrade now? [y/N] ",
                "Add --yes to upgrade without a question.",
            )?;
            if !matches!(typed.trim().to_lowercase().as_str(), "y" | "yes") {
                return Err(Error("Nothing was changed.".into()));
            }
        }
        let done = upgrade::run(cx, &offer)?;
        println!("The new version is running.");
        if let Some(backup) = done.backup {
            println!(
                "The backup from before is {}. Going back to it loses everything written since.",
                backup.display()
            );
        }
        Ok(())
    })
}

/// See [`harmony_deploy::ops::no_volumes`].
pub fn no_volumes(dir: &Path, engine: Option<&str>) -> bool {
    let cx = Context {
        engine,
        cancel: &CANCEL,
        progress: &|_| {},
        patience: Duration::ZERO,
    };
    harmony_deploy::ops::no_volumes(&cx, dir)
}

/// The exact version for `init`, see [`upgrade::pin`].
pub fn pin(dir: &Path, image: &str, start: bool, engine: Option<&str>) -> Result<String> {
    let cx = Context {
        engine,
        cancel: &CANCEL,
        progress: &|_| {},
        patience: Duration::ZERO,
    };
    upgrade::pin(&cx, dir, image, start)
}
