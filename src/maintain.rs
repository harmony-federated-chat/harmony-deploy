// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command lines of `backup`, `restore` and `upgrade`.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Args;
use harmony_deploy::administrator::Said;
use harmony_deploy::ops::start;
use harmony_deploy::ops::unfinished::{self, Unfinished, Way};
use harmony_deploy::ops::{
    Context, Progress, Stack, Unclear, backup, is_podman, reset, restore, size, upgrade,
};
use harmony_deploy::plan::{Firewall, Plan};
use harmony_deploy::{Error, Result, report, stop};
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
    /// For a proxy on another machine: the firewall rules are in place, so start without asking
    #[arg(long)]
    firewall_ready: bool,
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
    /// For a proxy on another machine: the new firewall rules are in place, so do not ask
    #[arg(long)]
    firewall_ready: bool,
    #[command(flatten)]
    patience: Patience,
}

/// Finishes a restore or an upgrade that was cut off, for example by a power cut, or goes back to
/// what was there before. Without one of the two it says what each would do, and asks.
#[derive(Args)]
pub struct Recover {
    #[command(flatten)]
    common: Common,
    /// Bring it to its end
    #[arg(long, conflicts_with = "back")]
    finish: bool,
    /// Go back to what was there before
    #[arg(long)]
    back: bool,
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

pub use harmony_deploy::stop::STOP as CANCEL;

/// From here on Ctrl-C, a stop from cron or systemd and a terminal that goes away only set
/// [`CANCEL`]: whoever does the work stops where nothing is half done.
pub fn listen() -> Result<()> {
    stop::listen()?;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| {
            while !CANCEL.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !ASKING.load(Ordering::Relaxed) {
                let text = "Stopping. Wait until everything is in order again.";
                let _ = writeln!(std::io::stderr(), "\n{text}");
            }
        });
    });
    Ok(())
}

/// While a question is open, nothing has been changed and there is nothing to wait for.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Asks, and waits for a line or for Ctrl-C.
pub fn read_answer(question: &str) -> Result<String> {
    let mut out = std::io::stdout();
    let _ = out
        .write_all(question.as_bytes())
        .and_then(|()| out.flush());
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

pub fn recover(args: Recover) -> Result<()> {
    with(&args.common, args.patience.get(), |cx, dir| {
        let way = match (args.finish, args.back) {
            (true, _) => Way::Finish,
            (_, true) => Way::Back,
            _ => match unfinished::find(cx, dir)? {
                Some(u) => ask_way(&u, dir)?,
                None => {
                    say!("Nothing is cut off in {}.", dir.display());
                    return Ok(());
                }
            },
        };
        say!("{}", unfinished::recover(cx, dir, way)?);
        Ok(())
    })
}

fn ask_way(u: &Unfinished, dir: &Path) -> Result<Way> {
    if !std::io::stdin().is_terminal() {
        return Err(u.error(dir));
    }
    let c = u.choice();
    say!("In {}, {}.", dir.display(), c.what);
    let mut words = Vec::new();
    for (word, does) in [("finish", c.finish), ("back", c.back)] {
        if let Some(does) = does {
            say!("  {word}: {does}.");
            words.push(word);
        }
    }
    let typed = read_answer(&format!("Type {} [nothing]: ", words.join(" or ")))?;
    match typed.trim() {
        "finish" if words.contains(&"finish") => Ok(Way::Finish),
        "back" if words.contains(&"back") => Ok(Way::Back),
        _ => Err(Error("Nothing was changed.".into())),
    }
}

/// Before anything else in a folder where a run was cut off: finish that or go back, and then
/// run again. `may_start`: only a start is missing, and that is what the caller does.
fn settle(cx: &Context, dir: &Path, may_start: bool) -> Result<()> {
    let Some(u) = unfinished::find(cx, dir)? else {
        return Ok(());
    };
    if may_start && u.only_start() {
        return Ok(());
    }
    let way = ask_way(&u, dir)?;
    say!("{}", unfinished::recover(cx, dir, way)?);
    Err(Error(
        "That is settled now. Run your command again if you still want it.".into(),
    ))
}

/// For `init`, see [`settle`].
pub fn settle_for_init(dir: &Path, engine: Option<&str>) -> Result<()> {
    let cx = Context {
        engine,
        cancel: &CANCEL,
        progress: &|p| {
            if let Progress::Step(text) = p {
                say!("{text}");
            }
        },
        patience: Duration::from_secs(900),
    };
    settle(&cx, dir, true)
}

/// The program for `init`, and why it cannot be told, if it cannot.
pub fn engine_for(
    dir: &Path,
    project: &str,
    given: Option<&str>,
    quick: bool,
) -> (String, Option<Unclear>) {
    let cx = Context {
        engine: given,
        cancel: &CANCEL,
        progress: &|_| {},
        patience: Duration::ZERO,
    };
    harmony_deploy::ops::engine_for(&cx, dir, project, quick)
}

/// After `init` has started the server: that was the last step. It says where the copies are.
pub fn started(dir: &Path, engine: &str) {
    let cx = Context {
        engine: Some(engine),
        cancel: &CANCEL,
        progress: &|p| {
            if let Progress::Step(text) = p {
                say!("{text}");
            }
        },
        patience: Duration::ZERO,
    };
    let _ = unfinished::find(&cx, dir);
}

/// Waits for the server to say how it went with the administrator.
pub fn administrator(plan: &Plan, engine: &str, fresh: bool) -> Result<Said> {
    let cx = Context {
        engine: Some(engine),
        cancel: &CANCEL,
        progress: &|p| {
            if let Progress::Step(text) = p {
                say!("{text}");
            }
        },
        patience: Duration::ZERO,
    };
    start::administrator_after(&cx, plan, fresh)
}

pub fn backup(args: Backup) -> Result<()> {
    let options = backup::Options {
        to: args.to,
        keep: args.keep.map(|k| k as usize),
    };
    let made = with(&args.common, Duration::ZERO, |cx, dir| {
        settle(cx, dir, false)?;
        backup::make(cx, dir, &options)
    })?;
    say!(
        "Backup made: {} ({})\n\
         It holds all secrets of the server: whoever has the file has the server. Keep a copy on \
         another machine.",
        made.path.display(),
        size(made.size)
    );
    for note in &made.notes {
        say!("Note: {note}");
    }
    for old in &made.removed {
        say!("Removed the older {}", old.display());
    }
    Ok(())
}

pub fn restore(args: Restore) -> Result<()> {
    let mut options = restore::Options {
        up: args.up,
        firewall_ready: args.firewall_ready,
        image: args.image,
    };
    let done = with(&args.common, args.patience.get(), |cx, dir| {
        settle(cx, dir, false)?;
        let prepared = restore::prepare(cx, &args.file, dir)?;
        say!(
            "The backup is complete: {}, made {}.",
            prepared.manifest.domain,
            prepared.manifest.made
        );
        if let Some(reset) = prepared.reset_of_its_volumes() {
            say!(
                "\nThe volumes that the backup goes into are the ones a full reset left. After this, \
                 the way back that {0}/HOW-TO-GO-BACK.txt describes brings the restored data, not \
                 what was there before the reset. That stays in the copies this restore names.",
                reset.display()
            );
        }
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
        let will_start = options.up || prepared.present.as_ref().is_some_and(|p| p.running);
        if let Some(f) = &prepared.firewall {
            let podman = is_podman(cx, dir, &prepared.manifest.project);
            if !will_start {
                say!("\n{}", report::firewall(f, podman));
            } else if !options.firewall_ready {
                options.firewall_ready = rules_are_there(f, podman)?;
            }
        }
        if let Some(ip) = prepared.listen_missing.filter(|_| !will_start) {
            say!(
                "This machine does not have the address {ip} that the server listens on. Before the \
                 start, give another one:\n  harmony-deploy init --dir {} --listen <address>",
                dir.display()
            );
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
         address with\n  harmony-deploy init --dir {} --public-ips <address> --up{}",
        dir.display(),
        done.engine_flag
    );
    Ok(())
}

/// Shows the rules for a proxy on another machine, and asks.
fn rules_are_there(f: &Firewall, podman: bool) -> Result<bool> {
    say!("\n{}", report::firewall(f, podman));
    let typed = ask(
        "Are these rules in place? [y/N] ",
        "When these rules are in place, run again with --firewall-ready.",
    )?;
    if matches!(typed.trim().to_lowercase().as_str(), "y" | "yes") {
        return Ok(true);
    }
    Err(Error(
        "Nothing was changed. When the rules are in place, run again with --firewall-ready.".into(),
    ))
}

fn ask(question: &str, without: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        return Err(Error(format!("Nothing was changed. {without}")));
    }
    read_answer(question)
}

pub fn reset(args: Reset) -> Result<()> {
    with(&args.common, Duration::ZERO, |cx, dir| {
        settle(cx, dir, false)?;
        let stack = Stack::open(dir)?;
        say!("{}\n", reset::losses(&stack));
        say!(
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
        say!("{}", report::reset(&done));
        if let Some(token) = done.token.filter(|_| std::io::stdin().is_terminal()) {
            // The reset is done: whatever does not say yes keeps it.
            let answer = read_answer("Delete it now? [y/N] ").unwrap_or_default();
            if matches!(&*answer.trim().to_lowercase(), "y" | "yes") {
                std::fs::remove_file(&token)
                    .map_err(|e| Error(format!("Could not delete {}: {e}", token.display())))?;
                say!("The token is deleted.");
            }
        }
        say!("Run harmony-deploy to set up the new one. The old answers are filled in.");
        Ok(())
    })
}

pub fn upgrade(args: Upgrade) -> Result<()> {
    with(&args.common, args.patience.get(), |cx, dir| {
        settle(cx, dir, false)?;
        let mut offer = upgrade::check(cx, dir, args.image.as_deref())?;
        say!(
            "From {} ({})\nto   {} ({})",
            offer.from.image,
            offer.from.about,
            offer.to.image,
            offer.to.about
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
        if let Some(f) = offer.plan.firewall.as_ref().filter(|f| f.changed) {
            offer.firewall_ready = args.firewall_ready
                || rules_are_there(f, is_podman(cx, &offer.stack.dir, &offer.stack.project))?;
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
