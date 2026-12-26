// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command lines of `backup`, `restore` and `upgrade`.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Args;
use harmony_deploy::ops::{Context, Progress, backup, restore, size, upgrade};
use harmony_deploy::{Error, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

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

pub static CANCEL: AtomicBool = AtomicBool::new(false);

/// From here on Ctrl-C, a stop from cron or systemd and a terminal that goes away only set
/// [`CANCEL`]: whoever does the work stops where nothing is half done.
pub fn listen() -> Result<()> {
    static ONCE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let begun = ONCE.get_or_init(|| {
        ctrlc::set_handler(|| CANCEL.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())?;
        std::thread::spawn(|| {
            while !CANCEL.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !ASKING.load(Ordering::Relaxed) {
                let text = "Stopping. Wait until everything is in order again.";
                let _ = writeln!(std::io::stderr(), "\n{text}");
            }
        });
        Ok(())
    });
    begun
        .clone()
        .map_err(|e| Error(format!("Could not listen for Ctrl-C: {e}")))
}

/// While a question is open, nothing has been changed and there is nothing to wait for.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Asks, and waits for a line or for Ctrl-C.
pub fn read_answer(question: &str) -> Result<String> {
    let mut out = std::io::stdout();
    let _ = out.write_all(question.as_bytes()).and_then(|()| out.flush());
    let failed = |e: std::io::Error| Error(format!("Could not read your answer: {e}"));
    ASKING.store(true, Ordering::Relaxed);
    let stdin = std::io::stdin();
    let limit = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    loop {
        if CANCEL.load(Ordering::Relaxed) {
            return Err(Error("\nStopped. Nothing was changed.".into()));
        }
        let ready = poll(&mut [PollFd::new(&stdin, PollFlags::IN)], Some(&limit));
        match ready {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => break,
            Err(e) => return Err(failed(e.into())),
        }
    }
    let mut line = String::new();
    stdin.read_line(&mut line).map_err(failed)?;
    ASKING.store(false, Ordering::Relaxed);
    Ok(line)
}

/// Runs `work` in the stack's folder.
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
    listen()?;
    let screen = std::io::stderr().is_terminal();
    let progress = |p: Progress<'_>| match p {
        Progress::Step(text) => say!("{text}"),
        Progress::Bytes { done, about } if screen => {
            let (done, about) = (size(done), size(about));
            let _ = write!(std::io::stderr(), "\r  {done} of about {about}    \r");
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
    say!(
        "Backup made: {} ({})\n\
         It holds all secrets of the server: whoever has the file has the server. Keep a copy on \
         another machine.",
        made.path.display(),
        size(made.size)
    );
    for old in &made.removed {
        say!("Removed the older {}", old.display());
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
        say!(
            "The backup is complete: {}, made {}.",
            prepared.manifest.domain, prepared.manifest.made
        );
        if let Some(there) = &prepared.present {
            say!(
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
    say!("Restored in {}.", dir.display());
    for note in &done.notes {
        say!("Note: {note}");
    }
    if let Some(file) = &done.how_to_go_back {
        say!("What was there before is in:");
        for place in &done.aside {
            say!("  {place}");
        }
        say!(
            "How to go back to it is in {}. When you do not need it any more, remove it with:",
            file.display()
        );
        for command in &done.remove {
            say!("  {command}");
        }
    }
    if done.started {
        say!("The server is running.");
    } else {
        say!("To start it:\n{}", done.start);
    }
    say!(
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
    read_answer(question)
}

pub fn upgrade(args: Upgrade) -> Result<()> {
    with(&args.common, args.patience.get(), |cx, dir| {
        let offer = upgrade::check(cx, dir, args.image.as_deref())?;
        say!(
            "From {} ({})\nto   {} ({})",
            offer.from.image, offer.from.about, offer.to.image, offer.to.about
        );
        if offer.up_to_date {
            upgrade::run(cx, &offer)?;
            say!("This is the version that is running. There is nothing to upgrade.");
            return Ok(());
        }
        let files = offer.changed_files();
        if !files.is_empty() {
            say!("Files that change: {}", files.join(", "));
        }
        if !args.yes {
            say!(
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
        say!("The new version is running.");
        if let Some(backup) = done.backup {
            say!(
                "The backup from before is {}. Going back to it loses everything written since.",
                backup.display()
            );
        }
        Ok(())
    })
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
