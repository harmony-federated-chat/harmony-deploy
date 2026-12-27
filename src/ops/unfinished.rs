// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A note in the folder, from before the first step that changes something until after the last.
//! When the program is killed or the power goes, it says what was under way and how far it was, so
//! that the next run can finish it or go back.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::engine::Engine;
use super::exchange::{Exchange, Phase};
use super::restore::READY;
use super::{Context, Service, Stack, reset, upgrade};
use crate::{Error, Result, apply, env_file, io_error, render};

pub(crate) const FILE: &str = ".harmony-deploy-unfinished";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unfinished {
    /// docker, podman or a path.
    pub engine: String,
    /// Which of them: with sudo, or for another user, it may have other containers.
    #[serde(default)]
    pub(crate) place: String,
    pub(crate) upgrade: Option<Upgrade>,
    /// With `upgrade`: that one is being taken back.
    pub(crate) exchange: Option<Exchange>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Upgrade {
    pub stage: Stage,
    pub from: String,
    pub to: String,
    /// From just before. There is none while closing.
    pub backup: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stage {
    /// Harmony and Pocket ID are stopped for the backup. Nothing is changed.
    Closing,
    /// The new files are written and the new version starts, closed to everybody.
    Changing,
    /// It works, and is opened.
    Opening,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Finish,
    Back,
}

/// For people: what was cut off, and what each way does.
pub struct Choice {
    pub what: String,
    pub finish: Option<String>,
    pub back: Option<String>,
}

impl Unfinished {
    pub fn find(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if [ErrorKind::NotFound, ErrorKind::NotADirectory].contains(&e.kind()) => {
                return Ok(None);
            }
            Err(e) => return Err(io_error("read", &path, &e)),
        };
        let found = toml::from_str::<Self>(&text).map(|mut u| {
            if let Some(x) = &mut u.exchange {
                x.look(dir);
            }
            // A way back that was undone completely: the upgrade is as before it.
            if u.upgrade.is_some() {
                u.exchange = u.exchange.filter(|x| x.phase != Phase::Returned);
            }
            Some(u)
        });
        found.map_err(|e| {
            Error(format!(
                "harmony-deploy was cut off here, and this version cannot read its note {}: {e}\n\
                 Nothing was changed. Use the newest harmony-deploy.",
                path.display()
            ))
        })
    }

    pub(crate) fn save(&self, dir: &Path) -> Result<()> {
        // What it says is done has to be on the disk before it.
        sync(dir)?;
        let text = toml::to_string(self).map_err(|e| Error(e.to_string()))?;
        let text = format!(
            "# harmony-deploy is changing this server. If it was cut off, run:\n\
             #   harmony-deploy recover --dir {}\n{text}",
            apply::quoted(dir)
        );
        let folder = fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?;
        apply::write(&dir.join(FILE), &text, 0o600, apply::owner_of(&folder))?;
        sync(dir)
    }

    pub(crate) fn clear(dir: &Path) -> Result<()> {
        step()?;
        sync(dir)?;
        let path = dir.join(FILE);
        let _ = fs::remove_file(dir.join(upgrade::TRIAL));
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(io_error("remove", &path, &e)),
            _ => sync(dir),
        }
    }

    /// Whether files and data are complete, and only the start is missing. A start by hand or
    /// with `init` settles that too.
    pub fn only_start(&self) -> bool {
        match (&self.exchange, &self.upgrade) {
            (Some(x), _) => matches!(x.phase, Phase::Placed | Phase::Returned),
            (None, Some(u)) => u.stage != Stage::Changing,
            (None, None) => true,
        }
    }

    /// Whether this engine is the one that the cut-off run used.
    fn is_here(&self, engine: &Engine) -> Result<bool> {
        // Only a note from before there was a place has none.
        Ok(self.place.is_empty() || self.place == engine.place()?)
    }

    /// The server was started in the meantime, or was not to be.
    fn is_over(&self, engine: &Engine, dir: &Path) -> Result<bool> {
        if !self.only_start() {
            return Ok(false);
        }
        let to_start = self.exchange.as_ref().is_none_or(|x| match x.phase {
            Phase::Returned => x.was_running,
            _ => x.start,
        });
        Ok(!to_start || is_open(engine, dir)?)
    }

    pub fn choice(&self) -> Choice {
        let text = |s: &str| Some(s.to_owned());
        if let Some(x) = &self.exchange {
            let old = if x.is_over_another() {
                "What was here before comes back"
            } else {
                "The restored data and files are removed again, and the folder is as it was"
            };
            if let Some(u) = &self.upgrade {
                return Choice {
                    what: format!(
                        "going back from {} to {} was cut off. The server is not complete",
                        u.to, u.from
                    ),
                    finish: text("The old version starts with the data of the backup"),
                    back: None,
                };
            }
            return match x.phase {
                Phase::Saving | Phase::Placing => Choice {
                    what:
                        "a restore was cut off while it put the data in place. The server is not \
                           complete, and nothing can start it"
                            .into(),
                    finish: text("The backup takes its place, as you wanted"),
                    back: text(old),
                },
                Phase::Placed => Choice {
                    what: "a restore was cut off when its data and files were in place".into(),
                    finish: text(if x.start {
                        "The server starts"
                    } else {
                        "What is not needed any more is removed"
                    }),
                    back: Some(format!(
                        "{old}. What was restored, with everything written since, is moved aside"
                    )),
                },
                Phase::Keeping | Phase::Returning | Phase::Returned => Choice {
                    what: "a restore was being taken back, and that was cut off".into(),
                    finish: None,
                    back: text(old),
                },
            };
        }
        let Some(u) = &self.upgrade else {
            return Choice {
                what: "a run was cut off".into(),
                finish: text("The note about it is removed"),
                back: None,
            };
        };
        match u.stage {
            Stage::Closing => Choice {
                what:
                    "an upgrade was cut off before it changed anything. Harmony and Pocket ID were \
                       stopped for the backup"
                        .into(),
                finish: None,
                back: text("The server starts as it was. Then you can upgrade again"),
            },
            Stage::Changing => Choice {
                what: format!(
                    "the upgrade from {} to {} was cut off while the new version started for the \
                     first time, closed to everybody",
                    u.from, u.to
                ),
                finish: text(
                    "The new version is tried out again, and opened when it works. When it does \
                     not, nothing goes back by itself",
                ),
                back: text(
                    "The old version comes back with the data of the backup from just before. If \
                     somebody started the server by hand since then, what was written is moved \
                     aside",
                ),
            },
            Stage::Opening => Choice {
                what: format!(
                    "the upgrade from {} to {} was cut off when the new version worked and was being \
                     opened",
                    u.from, u.to
                ),
                finish: text("The new version starts for everybody"),
                back: text(
                    "The old version comes back with the data of the backup from just before. \
                     Everything written since is moved aside",
                ),
            },
        }
    }

    /// The same as an error, with the commands.
    pub fn error(&self, dir: &Path) -> Error {
        let c = self.choice();
        let mut text = format!(
            "In {}, {}. Until that is settled, nothing else is done here.",
            dir.display(),
            c.what
        );
        for (way, does) in [("--finish", &c.finish), ("--back", &c.back)] {
            if let Some(does) = does {
                let dir = apply::quoted(dir);
                text += &format!("\n{does}:\n  harmony-deploy recover {way} --dir {dir}");
            }
        }
        Error(text)
    }
}

/// What has to be settled first. A run that turns out to be complete is noted as that.
pub fn find(cx: &Context, dir: &Path) -> Result<Option<Unfinished>> {
    let (unfinished, left) = find_quietly(cx, dir)?;
    if let Some(text) = left {
        cx.step(&text);
    }
    Ok(unfinished)
}

/// The same, for whoever shows where the copies lie on their own.
pub(crate) fn find_quietly(
    cx: &Context,
    dir: &Path,
) -> Result<(Option<Unfinished>, Option<String>)> {
    after_reset(dir)?;
    if Unfinished::find(dir)?.is_none() {
        return Ok((None, None));
    }
    // Not when it is still at work.
    let _lock = apply::lock_folder(dir)?;
    settle_quietly(cx, dir)
}

/// How the files begin that say where the old data lies.
pub(crate) const OLD_DATA: &str = "old-data-";

/// Puts `text` into a file of its own, which nothing writes over. The note that knew it is gone.
fn keep(dir: &Path, text: String) -> String {
    let stamp = super::stamp();
    let mut name = format!("{OLD_DATA}{stamp}.txt");
    let mut n = 1;
    while dir.join(&name).symlink_metadata().is_ok() {
        n += 1;
        name = format!("{OLD_DATA}{stamp}-{n}.txt");
    }
    match apply::write_note(dir, &name, &text) {
        Ok(_) => format!("{text}This is also in {}.\n", dir.join(name).display()),
        // It is still said on the screen.
        Err(_) => text,
    }
}

/// A reset that was cut off comes first: a part of the server is somewhere else.
fn after_reset(dir: &Path) -> Result<()> {
    reset::interrupted(dir).map_or(Ok(()), |why| Err(Error(why)))
}

/// Refuses what only `recover` can go on from: for a screen that would else take the folder for
/// something else. Where only the start is missing, it may go on.
pub(crate) fn before_setup(cx: &Context, dir: &Path) -> Result<()> {
    after_reset(dir)?;
    if Unfinished::find(dir)?.is_none_or(|u| u.only_start()) {
        return Ok(());
    }
    find(cx, dir)?.map_or(Ok(()), |u| Err(u.error(dir)))
}

/// For whoever holds the folder's lock.
pub(crate) fn settle(cx: &Context, dir: &Path) -> Result<Option<Unfinished>> {
    let (unfinished, left) = settle_quietly(cx, dir)?;
    if let Some(text) = left {
        cx.step(&text);
    }
    Ok(unfinished)
}

/// The same, but where the copies lie is given back: the note goes, so it is said only now.
pub(crate) fn settle_quietly(
    cx: &Context,
    dir: &Path,
) -> Result<(Option<Unfinished>, Option<String>)> {
    after_reset(dir)?;
    let Some(mut unfinished) = Unfinished::find(dir)? else {
        return Ok((None, None));
    };
    let engine = Engine::named(cx, &unfinished.engine);
    let is_here = unfinished.is_here(&engine).unwrap_or(false);
    if is_here && unfinished.is_over(&engine, dir).unwrap_or(false) {
        let mut left = None;
        if let Some(x) = &mut unfinished.exchange {
            x.clean_up(&engine, dir);
            left = x.settled(&engine, dir);
        }
        Unfinished::clear(dir)?;
        return Ok((None, left.map(|text| keep(dir, text))));
    }
    Ok((Some(unfinished), None))
}

/// Refuses while something is to be settled. For whoever holds the folder's lock.
pub(crate) fn refuse(cx: &Context, dir: &Path) -> Result<()> {
    settle(cx, dir)?.map_or(Ok(()), |u| Err(u.error(dir)))
}

/// Finishes what was cut off, or goes back. The answer says what is there now. It can be cut off
/// itself, and then run again.
pub fn recover(cx: &Context, dir: &Path, way: Way) -> Result<String> {
    let _lock = apply::lock_folder(dir)?;
    after_reset(dir)?;
    let Some(unfinished) = Unfinished::find(dir)? else {
        return Err(Error(format!(
            "Nothing was cut off in {}. Nothing was changed.",
            dir.display()
        )));
    };
    let c = unfinished.choice();
    let does = match way {
        Way::Finish => c.finish,
        Way::Back => c.back,
    };
    if does.is_none() {
        return Err(unfinished.error(dir));
    }
    let name = cx.engine.unwrap_or(&unfinished.engine).to_owned();
    let cx = Context {
        engine: Some(&name),
        ..cx.to_the_end()
    };
    let mut engine = Engine::named(&cx, &name).to_the_end();
    let is_here = unfinished.is_here(&engine);
    if !is_here.map_err(|e| Error(format!("{e}\nNothing was changed.")))? {
        return Err(Error(format!(
            "The run that was cut off used another engine, or ran as another user: this {name} does \
             not have its containers. Nothing was changed.\nRun it as the same user (with sudo only \
             if you used it then), and with the same --engine."
        )));
    }
    let folders = unfinished.exchange.as_ref().map(|x| [&x.files, &x.old]);
    for folder in folders
        .into_iter()
        .flatten()
        .map(String::as_str)
        .chain([""])
    {
        if let Ok(Some(env)) = crate::plan::read(&dir.join(folder).join(render::ENV)) {
            engine.hide(super::secrets_in(&env_file::parse(&env)));
        }
    }
    if unfinished.exchange.is_some() {
        return Exchange::recover(&cx, &engine, dir, unfinished, way);
    }
    if unfinished.upgrade.is_some() {
        return upgrade::recover(&cx, &engine, dir, unfinished, way);
    }
    Unfinished::clear(dir)?;
    Ok("The note is removed.".into())
}

/// Whether people can use the server: everything runs, not closed for a trial, and Harmony is
/// ready.
pub(crate) fn is_open(engine: &Engine, dir: &Path) -> Result<bool> {
    let Some(stack) = Stack::find(dir)? else {
        return Ok(false);
    };
    let containers = engine.containers(&stack.project)?;
    for what in [Service::Postgres, Service::Harmony, Service::PocketId] {
        let Some(c) = stack.container(&containers, what).filter(|c| c.running) else {
            return Ok(false);
        };
        let closed = |v: &String| [upgrade::CLOSED, upgrade::CLOSED_POCKET_ID].contains(&&**v);
        if engine.variables(&c.id)?.iter().any(closed) {
            return Ok(false);
        }
        let ready = [&["exec", &c.id], &READY[..]].concat();
        if what == Service::Harmony && engine.ask(&ready).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether Harmony runs and is not closed: somebody started it by hand, and people may have used
/// it, ready or not.
pub(crate) fn may_be_used(engine: &Engine, dir: &Path) -> Result<bool> {
    let stack = Stack::open(dir)?;
    let containers = engine.containers(&stack.project)?;
    let harmony = stack.container(&containers, Service::Harmony);
    let Some(harmony) = harmony.filter(|c| c.running) else {
        return Ok(false);
    };
    let variables = engine.variables(&harmony.id)?;
    Ok(!variables.iter().any(|v| v == upgrade::CLOSED))
}

/// Everything written so far on the disk with `at` stays there without power.
pub(crate) fn sync(at: &Path) -> Result<()> {
    let failed = |e: std::io::Error| io_error("write to the disk with", at, &e);
    let file = fs::File::open(at).map_err(failed)?;
    rustix::fs::syncfs(&file).map_err(|e| failed(e.into()))
}

/// In a test, the place where the program is killed, or from which on the disk is full.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn step() -> Result<()> {
    #[cfg(test)]
    if tests::LEFT.with(|left| {
        let n = left.get();
        left.set(n.saturating_sub(1));
        n == 0
    }) {
        return Err(Error("killed".into()));
    }
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEPS: AtomicUsize = AtomicUsize::new(1);
        let n = STEPS.fetch_add(1, Ordering::Relaxed);
        let at = |key: &str| std::env::var(key).ok()?.parse::<usize>().ok();
        if at("HARMONY_DEPLOY_TEST_KILL") == Some(n) {
            let _ = rustix::process::kill_process(
                rustix::process::getpid(),
                rustix::process::Signal::KILL,
            );
        }
        if at("HARMONY_DEPLOY_TEST_FULL").is_some_and(|at| n >= at) {
            return Err(Error("told to fail: the disk is full".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    thread_local! {
        pub static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    }
}
