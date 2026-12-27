// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Puts restored data and files in the place of what is there, and takes that back. Both can be
//! cut off at any point and run again: what is where says what is left to do, and
//! [`Unfinished`] says the rest. `compose.yaml` is the last to come, in both directions. Until
//! then there is one that refuses to start, so nobody gets a server without its data.

use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::engine::{Container, Engine, mount};
use super::restore::{down, exists, start, wait_until_ready};
use super::unfinished::{Unfinished, Way, step, sync};
use super::{Context, Stack, stamp};
use crate::render::DataCopy;
use crate::{Error, Result, apply, io_error, render};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase {
    /// Volumes cannot be renamed: the old data is copied. The volumes are as they were.
    Saving,
    /// The new takes its place.
    Placing,
    /// All of the new is there. The server starts.
    Placed,
    /// On the way back, volumes that may have been used since are copied.
    Keeping,
    /// The old takes its place again.
    Returning,
    /// All of the old is there. The server starts, if it ran.
    Returned,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Exchange {
    pub phase: Phase,
    pub stamp: String,
    /// The projects whose containers have to go first.
    pub projects: Vec<String>,
    pub volumes: bool,
    /// The image with the tools for our scripts.
    pub tools: String,
    /// Folders in the stack's folder: with the new files until they are in place, and for the
    /// old ones.
    pub files: String,
    pub old: String,
    pub old_files: Vec<String>,
    pub new_files: Vec<String>,
    /// Start the server when the new is in place.
    pub start: bool,
    pub was_running: bool,
    /// Whether the old data in the volumes was replaced.
    pub touched: bool,
    /// The new was in place, and people may have used it. It is kept on the way back.
    pub used: bool,
    pub stores: Vec<Store>,
}

/// Folders or volumes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Store {
    pub name: String,
    pub real: String,
    /// The new data until it is in place.
    pub stage: String,
    /// For the old data.
    pub aside: String,
    /// Whether there was old data.
    pub had: bool,
}

const IN_PLACE: &str = "The backup is in its place.";
const REFUSES: &str = "# harmony-deploy is exchanging the data of this server.";

fn there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    step()?;
    fs::rename(from, to).map_err(|e| {
        Error(format!(
            "Could not move {} to {}: {e}\nRun harmony-deploy as the owner of the folder, or with \
             sudo.",
            from.display(),
            to.display()
        ))
    })
}

fn is_refusing(dir: &Path) -> bool {
    fs::read_to_string(dir.join(render::COMPOSE)).is_ok_and(|t| t.starts_with(REFUSES))
}

/// A `compose.yaml` that says what to do instead of starting.
fn refuse(dir: &Path, owner: apply::Owner) -> Result<()> {
    let text = format!(
        "{REFUSES}\n# If it was cut off, run:\n#   harmony-deploy recover --dir {}\nservices:\n  \
         unfinished:\n    image: \"${{HARMONY_DEPLOY_WAS_CUT_OFF:?this server is not complete, run \
         harmony-deploy recover}}\"\n",
        apply::quoted(dir)
    );
    apply::write(&dir.join(render::COMPOSE), &text, 0o644, owner)
}

impl Exchange {
    pub fn is_over_another(&self) -> bool {
        !self.old_files.is_empty() || self.stores.iter().any(|s| s.had)
    }

    /// Writes the note, before the first change and before going on after a cut.
    pub fn begin(&mut self, dir: &Path, u: &mut Unfinished) -> Result<()> {
        self.set(dir, u, self.phase)
    }

    fn set(&mut self, dir: &Path, u: &mut Unfinished, phase: Phase) -> Result<()> {
        let next = Self {
            phase,
            ..self.clone()
        };
        self.change_to(next, dir, u)
    }

    /// Only what the note says counts: when it cannot be written, all stays as it is.
    fn change_to(&mut self, next: Self, dir: &Path, u: &mut Unfinished) -> Result<()> {
        let mut note = u.clone();
        note.exchange = Some(next.clone());
        note.save(dir)?;
        *u = note;
        *self = next;
        Ok(())
    }

    /// `compose.yaml` comes last. So when the right one is there, all of it is there, also when
    /// the note could not say so any more. A server may have been started since.
    pub fn look(&mut self, dir: &Path) {
        let is_there = |folder: &str| there(&dir.join(folder).join(render::COMPOSE));
        if !is_there("") || is_refusing(dir) {
            return;
        }
        let has = |files: &[String]| files.iter().any(|f| f == render::COMPOSE);
        match self.phase {
            Phase::Placing if has(&self.new_files) && !is_there(&self.files) => {
                self.phase = Phase::Placed;
            }
            Phase::Returning if has(&self.old_files) && !is_there(&self.old) => {
                self.phase = Phase::Returned;
            }
            _ => {}
        }
    }

    /// Nothing is in place yet, so data that is there now is from the old server, which somebody
    /// started by hand.
    fn look_for_data(&mut self, engine: &Engine) -> Result<()> {
        if self.phase == Phase::Saving {
            for s in &mut self.stores {
                s.had = s.had || exists(engine, &s.real)?;
            }
        }
        Ok(())
    }

    fn containers(&self, engine: &Engine) -> Result<Vec<Container>> {
        let mut all = Vec::new();
        for project in &self.projects {
            all.extend(engine.containers(project)?);
        }
        Ok(all)
    }

    fn copier(&self) -> String {
        format!("harmony-deploy-copy-{}", self.stamp)
    }

    /// From the first step to the last, or from where it was cut off. After [`Self::begin`].
    pub fn forward(
        &mut self,
        cx: &Context,
        engine: &Engine,
        dir: &Path,
        u: &mut Unfinished,
    ) -> Result<()> {
        let owner = apply::owner_of(&fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?);
        let containers = self.containers(engine)?;
        if !containers.is_empty() {
            cx.step("Stopping the server");
            down(engine, dir, &containers)?;
            for left in self.containers(engine)? {
                engine.ask(&["rm", "-f", &left.id])?;
            }
        }
        self.look_for_data(engine)?;
        cx.step("Putting the restored data in place");
        let (files, old) = (dir.join(&self.files), dir.join(&self.old));
        let compose = Path::new(render::COMPOSE);
        if self.is_over_another() {
            apply::make_dirs(dir, Path::new(&self.old), 0o700, owner)?;
            let text = self.how_to_go_back(engine, dir);
            apply::write(&old.join(HOW_TO), &text, 0o600, owner)?;
        }
        if there(&files.join(compose)) {
            let had = self.old_files.iter().any(|f| Path::new(f) == compose);
            if had && !there(&old.join(compose)) {
                rename(&dir.join(compose), &old.join(compose))?;
            }
            refuse(dir, owner)?;
        }
        if self.phase == Phase::Saving {
            if self.volumes {
                for s in self.stores.iter().filter(|s| s.had) {
                    make_volume(engine, &s.aside, None)?;
                    self.copy(engine, &s.real, &s.aside)?;
                }
            }
            let next = Self {
                phase: Phase::Placing,
                touched: true,
                ..self.clone()
            };
            self.change_to(next, dir, u)?;
        }
        for name in self.old_files.iter().filter(|f| Path::new(f) != compose) {
            if there(&dir.join(name)) && !there(&old.join(name)) {
                rename(&dir.join(name), &old.join(name))?;
            }
        }
        for name in self.new_files.iter().filter(|f| Path::new(f) != compose) {
            if there(&files.join(name)) {
                rename(&files.join(name), &dir.join(name))?;
            }
        }
        for s in &self.stores {
            if self.volumes {
                make_volume(engine, &s.real, Some((&self.projects[0], &s.name)))?;
                self.copy(engine, &s.stage, &s.real)?;
                continue;
            }
            let (real, stage, aside) = s.paths();
            if there(stage) {
                if s.had && there(real) && !there(aside) {
                    rename(real, aside)?;
                }
                rename(stage, real)?;
            }
            if !there(real) || (s.had && !there(aside)) {
                return Err(Error(format!(
                    "The restored data for {} is gone.",
                    real.display()
                )));
            }
        }
        if there(&files.join(compose)) {
            let text = fs::read_to_string(files.join(compose)).unwrap_or_default();
            for store in ["data/caddy", "data/coturn"] {
                if text.contains(&format!("/{store}\n")) {
                    apply::make_dirs(dir, Path::new(store), 0o700, owner)?;
                }
            }
            self.sync(dir)?;
            rename(&files.join(compose), &dir.join(compose))?;
        }
        self.set(dir, u, Phase::Placed)
    }

    /// The old comes back. The new is removed afterwards, unless somebody may have used it.
    pub fn backward(
        &mut self,
        cx: &Context,
        engine: &Engine,
        dir: &Path,
        u: &mut Unfinished,
    ) -> Result<()> {
        self.look(dir);
        if self.phase == Phase::Returned {
            return Ok(());
        }
        let owner = apply::owner_of(&fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?);
        let containers = self.containers(engine)?;
        down(engine, dir, &containers)?;
        self.look_for_data(engine)?;
        cx.step("Putting everything back");
        if self.phase == Phase::Placed {
            // From here on the names are others: what was restored is kept under them.
            let mut next = Self {
                phase: Phase::Keeping,
                used: true,
                files: format!("restored-{}", self.stamp),
                ..self.clone()
            };
            for s in &mut next.stores {
                s.stage = render::copy_name(&s.real, self.volumes, DataCopy::Restored, &self.stamp);
            }
            let mut before = self.clone();
            self.change_to(next, dir, u)?;
            before.clean_up(engine, dir);
        }
        let (files, old) = (dir.join(&self.files), dir.join(&self.old));
        let compose = Path::new(render::COMPOSE);
        apply::make_dirs(dir, Path::new(&self.files), 0o700, owner)?;
        let had = self.old_files.iter().any(|f| Path::new(f) == compose);
        // Otherwise the old one is still there, or there again.
        let is_new = !had || there(&old.join(compose));
        if is_new {
            if !there(&files.join(compose)) && there(&dir.join(compose)) && !is_refusing(dir) {
                rename(&dir.join(compose), &files.join(compose))?;
            }
            refuse(dir, owner)?;
        }
        // Only now that nobody can start it any more: the copies have everything.
        if self.phase == Phase::Keeping && self.volumes {
            for s in &self.stores {
                make_volume(engine, &s.stage, None)?;
                self.copy(engine, &s.real, &s.stage)?;
            }
        }
        if self.phase != Phase::Returning {
            self.set(dir, u, Phase::Returning)?;
        }
        for name in self.new_files.iter().filter(|f| Path::new(f) != compose) {
            if there(&dir.join(name)) && !there(&files.join(name)) {
                rename(&dir.join(name), &files.join(name))?;
            }
        }
        for name in self.old_files.iter().filter(|f| Path::new(f) != compose) {
            if there(&old.join(name)) {
                rename(&old.join(name), &dir.join(name))?;
            }
        }
        for s in &self.stores {
            if self.volumes {
                match (s.had, self.touched) {
                    (true, true) => self.copy(engine, &s.aside, &s.real)?,
                    (true, false) => {}
                    (false, _) => {
                        // A copy that was cut off may still be running, and hold it.
                        let _ = engine.ask(&["rm", "-f", &self.copier()]);
                        remove(engine, &self.tools, &s.real);
                        if engine.has_volume(&s.real)? {
                            return Err(Error(format!(
                                "The volume {0} has a part of the restored data, and cannot be \
                                 removed. Look which container uses it:\n  {1} ps -a --filter \
                                 volume={0}",
                                s.real,
                                engine.name()
                            )));
                        }
                    }
                }
                continue;
            }
            let (real, stage, aside) = s.paths();
            let is_new = if s.had { there(aside) } else { !there(stage) };
            if is_new && there(real) {
                rename(real, stage)?;
            }
            if s.had && there(aside) {
                rename(aside, real)?;
            }
        }
        self.sync(dir)?;
        if had && there(&old.join(compose)) {
            rename(&old.join(compose), &dir.join(compose))?;
        } else if is_refusing(dir) {
            step()?;
            fs::remove_file(dir.join(compose)).map_err(|e| io_error("remove", dir, &e))?;
        }
        self.set(dir, u, Phase::Returned)
    }

    /// Folders may be on other disks. The script that copies volumes does it itself.
    fn sync(&self, dir: &Path) -> Result<()> {
        for s in self.stores.iter().filter(|_| !self.volumes) {
            sync(Path::new(&s.real).parent().unwrap_or(dir))?;
        }
        sync(dir)
    }

    /// Makes `to` the same as `from`.
    fn copy(&self, engine: &Engine, from: &str, to: &str) -> Result<()> {
        // The engine would make an empty one.
        if !engine.has_volume(from)? {
            return Err(Error(format!("The volume {from} is gone.")));
        }
        // One that was cut off may still be running.
        let _ = engine.ask(&["rm", "-f", &self.copier()]);
        let mounts = [mount(from, "/from", true), mount(to, "/to", false)];
        let script =
            "set -e; find \"$2\" -mindepth 1 -delete; cp -a \"$1/.\" \"$2/\"; sync -f \"$2\"";
        engine
            .script_called(
                &self.copier(),
                &self.tools,
                &mounts,
                script,
                &["/from", "/to"],
            )
            .on(engine)
            .output()
            .map(drop)
    }

    /// Removes what only we made and nobody needs, when the new or the old is in place.
    pub fn clean_up(&mut self, engine: &Engine, dir: &Path) {
        if !matches!(self.phase, Phase::Placed | Phase::Returned) || self.used {
            return;
        }
        if self.volumes {
            let _ = engine.ask(&["rm", "-f", &self.copier()]);
        }
        for s in &self.stores {
            remove(engine, &self.tools, &s.stage);
            if self.phase == Phase::Returned && self.volumes && !self.touched && s.had {
                // A copy of what is still in its place.
                remove(engine, &self.tools, &s.aside);
            }
        }
        let _ = fs::remove_dir_all(dir.join(&self.files));
        if self.phase == Phase::Returned {
            let _ = fs::remove_file(dir.join(&self.old).join(HOW_TO));
            // Only when they are empty.
            for name in [&self.old, "data/caddy", "data/coturn", "data"] {
                let _ = fs::remove_dir(dir.join(name));
            }
        }
    }

    /// Copies of the old volumes, which are in their place again.
    pub fn copies(&self) -> Vec<String> {
        let copied = |s: &&Store| s.had && self.volumes && self.touched;
        let copied = self.stores.iter().filter(copied);
        copied.map(|s| s.aside.clone()).collect()
    }

    /// For people: the copies that a way back leaves.
    pub fn left_behind(&self, engine: &Engine, dir: &Path) -> String {
        let commands = |all: &[String]| {
            let all: Vec<_> = all.iter().map(|k| remove_command(engine, k)).collect();
            all.join("\n  ")
        };
        let mut text = String::new();
        if self.used {
            let mut kept = vec![dir.join(&self.files).display().to_string()];
            let stages = self.stores.iter().map(|s| s.stage.clone());
            kept.extend(stages.filter(|s| !s.starts_with('/') || there(Path::new(s))));
            let _ = write!(
                text,
                "\n\nWhat was restored, with everything that people wrote since, is in:\n  {}\n\
                 It is nowhere else. Only if you do not want it any more:\n  {}",
                kept.join("\n  "),
                commands(&kept)
            );
        }
        let copies = self.copies();
        if !copies.is_empty() {
            let _ = write!(
                text,
                "\n\nThese copies are the same as what is in its place, and not needed. To remove \
                 them:\n  {}",
                commands(&copies)
            );
        }
        text
    }

    /// Where the old files and data are.
    pub fn aside(&self, dir: &Path) -> Vec<String> {
        if !self.is_over_another() {
            return Vec::new();
        }
        let old = dir.join(&self.old).display().to_string();
        let data = self.stores.iter().filter(|s| s.had);
        [old]
            .into_iter()
            .chain(data.map(|s| s.aside.clone()))
            .collect()
    }

    pub fn how_to(&self, dir: &Path) -> Option<PathBuf> {
        self.is_over_another()
            .then(|| dir.join(&self.old).join(HOW_TO))
    }

    /// For people: where that is, and how to get it back.
    fn replaced(&self, dir: &Path) -> String {
        self.how_to(dir).map_or_else(String::new, |how| {
            format!(
                "\nWhat was there before, with everything that people wrote until then, is in:\n  \
                 {}\nHow to go back to it is in {}.",
                self.aside(dir).join("\n  "),
                how.display()
            )
        })
    }

    /// For people, when all is in place and the server was started in another way: where the
    /// rest lies. Afterwards nothing knows that any more.
    pub fn settled(&self, engine: &Engine, dir: &Path) -> Option<String> {
        let (is, rest) = match self.phase {
            Phase::Placed => (IN_PLACE, self.replaced(dir)),
            Phase::Returned => ("A restore was taken back.", self.left_behind(engine, dir)),
            _ => return None,
        };
        (!rest.is_empty()).then(|| format!("{is}{rest}\n"))
    }

    pub fn recover(
        cx: &Context,
        engine: &Engine,
        dir: &Path,
        mut u: Unfinished,
        way: Way,
    ) -> Result<String> {
        let mut x = u.exchange.clone().ok_or_else(|| Error("?".into()))?;
        let again = |e: Error| {
            Error(format!(
                "{e}\nNothing is lost. When that is solved, run the same command again."
            ))
        };
        let (to_start, mut text) = match way {
            Way::Finish => {
                // The way back of an upgrade that was itself being undone: forward again.
                if x.phase == Phase::Keeping {
                    // The data is still in its place, only compose.yaml may not be.
                    let compose = dir.join(&x.files).join(render::COMPOSE);
                    if there(&compose) {
                        rename(&compose, &dir.join(render::COMPOSE)).map_err(again)?;
                    }
                    x.phase = Phase::Placed;
                    x.used = false;
                } else if x.phase == Phase::Returning {
                    x.phase = if x.touched {
                        Phase::Placing
                    } else {
                        Phase::Saving
                    };
                    x.used = false;
                }
                x.begin(dir, &mut u).map_err(again)?;
                if x.phase != Phase::Placed {
                    x.forward(cx, engine, dir, &mut u).map_err(again)?;
                }
                let mut text = IN_PLACE.to_owned();
                text += &x.replaced(dir);
                (x.start, text)
            }
            Way::Back => {
                x.begin(dir, &mut u).map_err(again)?;
                x.backward(cx, engine, dir, &mut u).map_err(again)?;
                let mut text = if x.is_over_another() {
                    "Everything is as it was before the restore.".to_owned()
                } else {
                    "The restore is undone.".to_owned()
                };
                text += &x.left_behind(engine, dir);
                (x.was_running, text)
            }
        };
        x.clean_up(engine, dir);
        if to_start {
            cx.step("Starting the server");
            start(engine, dir)
                .and_then(|()| wait_until_ready(cx, engine, dir))
                .map_err(|e| Error(format!("{text}\nBut the server did not start.\n{e}")))?;
            text += "\n\nThe server is running.";
        }
        Unfinished::clear(dir)?;
        Ok(text)
    }

    /// The way back by hand, for when nothing was cut off.
    fn how_to_go_back(&self, engine: &Engine, dir: &Path) -> String {
        let (e, stamp) = (engine.name(), &self.stamp);
        let q = |s: &str| apply::quoted(Path::new(s));
        let mut text = format!(
            "What was in {} before a backup was restored over it. Nothing was deleted.\n\
             If the restore was cut off, use this instead: harmony-deploy recover --dir {}\n\
             To go back to it by hand:\n\n  cd {}\n  {e} compose down\n",
            dir.display(),
            apply::quoted(dir),
            apply::quoted(dir),
        );
        let mut put = |line: String| {
            let _ = writeln!(text, "  {line}");
        };
        let sudo = if engine.is_podman() || apply::is_root() {
            ""
        } else {
            "sudo "
        };
        put(format!("mkdir restored-{stamp}"));
        for name in &self.new_files {
            put(format!("mv {} restored-{stamp}/", q(name)));
        }
        for name in &self.old_files {
            put(format!("cp -a {} .", q(&format!("{}/{name}", self.old))));
        }
        for s in &self.stores {
            let (real, aside) = (q(&s.real), q(&s.aside));
            if !self.volumes {
                put(format!(
                    "{sudo}mv {real} {}",
                    q(&render::copy_name(
                        &s.real,
                        false,
                        DataCopy::Restored,
                        stamp
                    ))
                ));
                if s.had {
                    put(format!("{sudo}mv {aside} {real}"));
                }
            } else if s.had {
                put(format!(
                    "{e} run --rm -v {aside}:/from:ro -v {real}:/to --entrypoint sh {} -c \
                     'find /to -mindepth 1 -delete; cp -a /from/. /to/'",
                    self.tools
                ));
            }
        }
        put(format!("{e} compose up -d"));
        text
    }
}

pub(crate) const HOW_TO: &str = "HOW-TO-GO-BACK.txt";

impl Store {
    fn paths(&self) -> (&Path, &Path, &Path) {
        (
            Path::new(&self.real),
            Path::new(&self.stage),
            Path::new(&self.aside),
        )
    }
}

/// The time, for the names of the copies. When the clock was set back, there may be some with that
/// name: then with a number, so that nothing is written over them. `real`: where the data is.
pub(crate) fn free_stamp(engine: &Engine, dir: &Path, real: &[String]) -> Result<String> {
    let mut names = Vec::new();
    let mut folders = vec![dir];
    for place in real.iter().map(Path::new).filter(|p| p.is_absolute()) {
        folders.extend(place.parent().filter(|p| !folders.contains(p)));
    }
    for folder in folders {
        let entries = match fs::read_dir(folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries.map_err(|e| io_error("read", folder, &e))?,
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_error("read", folder, &e))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    if real.iter().any(|p| !p.starts_with('/')) {
        let volumes = engine.ask(&["volume", "ls", "-q"])?;
        names.extend(volumes.lines().map(str::to_owned));
    }
    let now = stamp();
    let numbered = (2..).map(|n| format!("{now}-{n}"));
    let mut all = std::iter::once(now.clone()).chain(numbered);
    let is_free = |s: &String| !names.iter().any(|n| n.ends_with(&format!("-{s}")));
    all.find(is_free).ok_or_else(|| Error("?".into()))
}

/// `of`: the project and store it belongs to. It is labelled as compose would do it.
pub(crate) fn make_volume(engine: &Engine, name: &str, of: Option<(&str, &str)>) -> Result<()> {
    if engine.has_volume(name)? {
        return Ok(());
    }
    let mut args = vec!["volume".to_owned(), "create".to_owned()];
    if let Some((project, store)) = of {
        args.push(format!("--label=com.docker.compose.project={project}"));
        args.push(format!("--label=com.docker.compose.volume={store}-data"));
    }
    args.push(name.to_owned());
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    engine.ask(&args).map(drop)
}

/// Removes a folder or a volume with data, as far as that goes.
pub(crate) fn remove(engine: &Engine, tools: &str, place: &str) {
    if !place.starts_with('/') {
        let _ = engine.ask(&["volume", "rm", place]);
    } else if there(Path::new(place)) {
        // The files belong to the users of the containers.
        let at = [mount(place, "/stage", false)];
        let script = "find \"$1\" -mindepth 1 -delete";
        let _ = engine
            .script(tools, &at, script, &["/stage"])
            .on(engine)
            .output();
        let _ = fs::remove_dir(place);
    }
}

/// The command that removes a folder or a volume with data.
pub(crate) fn remove_command(engine: &Engine, place: &str) -> String {
    let quoted = apply::quoted(Path::new(place));
    match (
        place.starts_with('/'),
        engine.is_podman() && !apply::is_root(),
    ) {
        (false, _) => format!("{} volume rm {quoted}", engine.name()),
        (true, true) => format!("podman unshare rm -rf {quoted}"),
        (true, false) => format!("sudo rm -rf {quoted}"),
    }
}

/// What a restore left that was killed before it changed anything, as commands that remove it. For
/// whoever holds the folder's lock: then no other restore is at work here.
pub(crate) fn left_overs(engine: &Engine, dir: &Path, project: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, is_ours) in [
        (dir.to_owned(), ".harmony-restore-"),
        (dir.join("data"), ".new-2"),
    ] {
        let entries = fs::read_dir(&at).into_iter().flatten().flatten();
        let names = entries.map(|e| e.file_name().to_string_lossy().into_owned());
        let ours = names.filter(|n| n.contains(is_ours));
        found.extend(ours.map(|n| at.join(n).display().to_string()));
    }
    let volumes = engine.ask(&["volume", "ls", "-q"]).unwrap_or_default();
    let ours = |v: &&str| render::is_volume_of(project, v) && v.contains("-data.new-2");
    found.extend(volumes.lines().filter(ours).map(str::to_owned));
    found.sort();
    found.iter().map(|f| remove_command(engine, f)).collect()
}

/// The projects to stop: the backup's, and the one that is in the folder now.
pub(crate) fn projects(project: &str, dir: &Path) -> Result<Vec<String>> {
    let mut all = vec![project.to_owned()];
    all.extend(
        Stack::find(dir)?
            .map(|s| s.project)
            .filter(|p| p != project),
    );
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::super::unfinished::tests::LEFT;
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    static NEVER: AtomicBool = AtomicBool::new(false);

    fn cx() -> Context<'static> {
        Context {
            engine: Some("true"),
            cancel: &NEVER,
            progress: &|_| {},
            patience: Duration::ZERO,
        }
    }

    fn tree(dir: &Path) -> BTreeMap<String, String> {
        let mut all = BTreeMap::new();
        let mut left = vec![dir.to_owned()];
        while let Some(at) = left.pop() {
            for e in fs::read_dir(at).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    left.push(path);
                } else {
                    let name = path.strip_prefix(dir).unwrap().display().to_string();
                    all.insert(name, fs::read_to_string(&path).unwrap());
                }
            }
        }
        all
    }

    /// A folder in which everything is ready for the exchange.
    fn ready(over: bool) -> (tempfile::TempDir, Exchange, Unfinished) {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        let put = |name: &str, text: &str| {
            fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
            fs::write(dir.join(name), text).unwrap();
        };
        let files = [render::COMPOSE, ".env", "config/a", "data/s/db", "data/t/x"];
        for name in files {
            let new = match name.strip_prefix("data/") {
                Some(rest) => format!("data/{}", rest.replacen('/', ".new-1/", 1)),
                None => format!(".harmony-restore-1/{name}"),
            };
            put(&new, "new");
            // The old server has no second store, and a file the new one does not have.
            if over && name != "data/t/x" {
                put(name, "old");
                put("mine.yaml", "old");
            }
        }
        let names = [render::COMPOSE, ".env", "config"].map(str::to_owned);
        let mut old_files = names.to_vec();
        old_files.push("mine.yaml".into());
        let store = |name: &str| {
            let real = dir.join("data").join(name).display().to_string();
            Store {
                name: name.into(),
                stage: format!("{real}.new-1"),
                aside: format!("{real}.before-1"),
                had: over && name == "s",
                real,
            }
        };
        let x = Exchange {
            phase: Phase::Saving,
            stamp: "1".into(),
            projects: vec!["p".into()],
            volumes: false,
            tools: "x".into(),
            files: ".harmony-restore-1".into(),
            old: "before-restore-1".into(),
            old_files: if over { old_files } else { Vec::new() },
            new_files: names.to_vec(),
            start: false,
            was_running: false,
            touched: false,
            used: false,
            stores: vec![store("s"), store("t")],
        };
        let u = Unfinished {
            engine: "true".into(),
            place: String::new(),
            upgrade: None,
            exchange: None,
        };
        (tmp, x, u)
    }

    fn killed_after(n: usize, work: impl FnOnce() -> Result<()>) -> bool {
        LEFT.with(|l| l.set(n));
        let done = work();
        LEFT.with(|l| l.set(usize::MAX));
        if let Err(e) = &done {
            assert_eq!(e.0, "killed");
        }
        done.is_err()
    }

    fn has_new(dir: &Path, over: bool) {
        let t = tree(dir);
        for name in [render::COMPOSE, ".env", "config/a", "data/s/db", "data/t/x"] {
            assert_eq!(t.get(name).map(String::as_str), Some("new"), "{name} {t:?}");
        }
        assert!(!t.keys().any(|k| k.contains("new-1")), "{t:?}");
        assert_eq!(t.contains_key("data/s.before-1/db"), over);
        assert_eq!(t.contains_key("before-restore-1/mine.yaml"), over);
        assert!(!t.contains_key("mine.yaml"));
    }

    fn has_old(dir: &Path, before: &BTreeMap<String, String>) {
        let mut now = tree(dir);
        now.retain(|k, _| !k.contains("new-1") && !k.starts_with(".harmony-restore-1"));
        assert_eq!(&now, before);
    }

    /// Nothing that starts may be there before the data is.
    fn is_safe(dir: &Path) {
        let t = tree(dir);
        let Some(compose) = t.get(render::COMPOSE).filter(|c| !c.starts_with(REFUSES)) else {
            return;
        };
        assert_eq!(t.get("data/s/db"), Some(compose), "{t:?}");
        assert_eq!(t.get(".env"), Some(compose), "{t:?}");
    }

    #[test]
    fn killed_at_each_step_it_goes_on_or_back() {
        for over in [false, true] {
            for used in [false, true] {
                every_step(over, used);
            }
        }
    }

    fn every_step(over: bool, used: bool) {
        let engine = Engine::named(&cx(), "true");
        let mut steps = 0;
        for n in 0.. {
            let (tmp, mut x, mut u) = ready(over);
            let dir = tmp.path();
            let mut before = tree(dir);
            before.retain(|k, _| !k.contains("new-1") && !k.contains("restore-1"));
            if used {
                x.begin(dir, &mut u).unwrap();
                x.forward(&cx(), &engine, dir, &mut u).unwrap();
            }
            let cut = killed_after(n, || {
                if used {
                    return x.backward(&cx(), &engine, dir, &mut u);
                }
                x.begin(dir, &mut u)?;
                x.forward(&cx(), &engine, dir, &mut u)
            });
            if !cut {
                assert!(n > 8, "{n}");
                steps = n;
                break;
            }
            is_safe(dir);
            let saved = Unfinished::find(dir).unwrap();
            if !used {
                let Some(mut u) = saved else {
                    // Killed before the note: nothing was touched.
                    has_old(dir, &before);
                    continue;
                };
                let mut x = u.exchange.clone().unwrap();
                x.forward(&cx(), &engine, dir, &mut u).unwrap();
                x.clean_up(&engine, dir);
                Unfinished::clear(dir).unwrap();
                has_new(dir, over);
                continue;
            }
            let mut u = saved.unwrap();
            let mut x = u.exchange.clone().unwrap();
            x.backward(&cx(), &engine, dir, &mut u).unwrap();
            x.clean_up(&engine, dir);
            Unfinished::clear(dir).unwrap();
            let t = tree(dir);
            assert_eq!(t["data/s.restored-1/db"], "new", "{t:?}");
            assert_eq!(t["restored-1/.env"], "new", "{t:?}");
            has_old_after_use(dir, &before);
        }
        // Cut off, then back, and that is cut off too.
        for n in (1..if used { 0 } else { steps }).step_by(4) {
            for m in 0.. {
                let (tmp, mut x, mut u) = ready(over);
                let dir = tmp.path();
                let mut before = tree(dir);
                before.retain(|k, _| !k.contains("new-1") && !k.contains("restore-1"));
                assert!(killed_after(n, || {
                    x.begin(dir, &mut u)?;
                    x.forward(&cx(), &engine, dir, &mut u)
                }));
                let again = |m| {
                    let mut u = Unfinished::find(dir).unwrap().unwrap();
                    let mut x = u.exchange.clone().unwrap();
                    killed_after(m, || x.backward(&cx(), &engine, dir, &mut u))
                };
                let cut = again(m);
                is_safe(dir);
                assert!(!again(usize::MAX));
                let mut x = Unfinished::find(dir).unwrap().unwrap().exchange.unwrap();
                x.clean_up(&engine, dir);
                Unfinished::clear(dir).unwrap();
                has_old(dir, &before);
                assert!(!dir.join("before-restore-1").exists());
                if !cut {
                    break;
                }
            }
        }
    }

    fn has_old_after_use(dir: &Path, before: &BTreeMap<String, String>) {
        let mut now = tree(dir);
        now.retain(|k, _| !k.contains("restored-1") && !k.starts_with("before-restore-1"));
        assert_eq!(&now, before);
    }
}
