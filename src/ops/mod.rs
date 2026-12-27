// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What is done with a server that is there: [`backup`], [`restore`] and [`upgrade`]. Like the
//! rest of the library this prints nothing and asks nothing: what happens is told through
//! [`Context::progress`], and [`Context::cancel`] stops it at a safe point.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::answers::Storage;
use crate::plan::{project_of, read};
use crate::{Error, Result, apply, env_file, managed, render, secrets};

pub mod archive;
pub mod backup;
pub mod engine;
mod exchange;
pub mod reset;
pub mod restore;
pub mod start;
pub mod unfinished;
pub mod upgrade;

use engine::{Container, Engine};

/// What somebody at the screen wants to know while it runs.
pub enum Progress<'a> {
    /// What is done now.
    Step(&'a str),
    /// How far a long copy is, of about how much.
    Bytes { done: u64, about: u64 },
}

/// How the work is done, for all of `ops`.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    /// docker, podman or a path. Without it, the one that has the stack is used.
    pub engine: Option<&'a str>,
    /// Set it to stop. What was begun is undone or finished first.
    pub cancel: &'a AtomicBool,
    pub progress: &'a (dyn Fn(Progress<'_>) + Sync),
    /// How long a server may take to come up. Changes to a large database take a while.
    pub patience: Duration,
}

impl Context<'_> {
    pub(crate) fn step(&self, text: &str) {
        (self.progress)(Progress::Step(text));
    }

    /// The same, for what has to be done to its end.
    pub(crate) fn to_the_end(self) -> Self {
        static NEVER: AtomicBool = AtomicBool::new(false);
        Context {
            cancel: &NEVER,
            ..self
        }
    }

    pub(crate) fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error("Stopped.".into()));
        }
        Ok(())
    }
}

fn secrets_in(env: &BTreeMap<String, String>) -> Vec<String> {
    let values = secrets::ALL.iter().filter_map(|k| env.get(k.key));
    values.filter(|v| !v.is_empty()).cloned().collect()
}

/// Whether podman is used for this stack, and not docker.
pub fn is_podman(cx: &Context, dir: &Path, project: &str) -> bool {
    Engine::with_project(cx, dir, project).is_ok_and(|e| e.is_podman())
}

/// Why it cannot be told which engine runs a server.
pub struct Unclear {
    /// For a text that says nothing about what was done.
    pub reason: String,
    pub error: Error,
}

fn unclear(refused: &engine::Refused) -> Unclear {
    Unclear {
        reason: refused.reason(),
        error: refused.advice(),
    }
}

/// The program for the stack in `dir`, called `project` if the folder has none, and why it cannot
/// be told, if it cannot. Then it is the one that did not answer. `quick`: nothing is done with
/// it, so an engine that hangs is not waited for long.
pub fn engine_for(
    cx: &Context,
    dir: &Path,
    project: &str,
    quick: bool,
) -> (String, Option<Unclear>) {
    let limit = if quick { engine::SOON } else { engine::LIMIT };
    match Engine::choose(cx, dir, project, limit) {
        Ok(found) => (found.name().to_owned(), None),
        Err(refused) => (refused.program.clone(), Some(unclear(&refused))),
    }
}

/// The same for the wizard, which has just made the files or is about to. While no server in
/// them was ever started, an engine that does not answer cannot run it: the first that does
/// answer is taken.
pub(crate) fn engine_for_plan(
    cx: &Context,
    dir: &Path,
    project: &str,
) -> (String, Option<Unclear>) {
    match Engine::choose(cx, dir, project, engine::LIMIT) {
        Ok(found) => (found.name().to_owned(), None),
        Err(refused) => match &refused.answering {
            Some(other) if !refused.conflict && !was_started(dir) => (other.clone(), None),
            _ => (refused.program.clone(), Some(unclear(&refused))),
        },
    }
}

/// Whether a server in `dir` may have data, also when that cannot be seen.
fn was_started(dir: &Path) -> bool {
    let database = fs::read_dir(dir.join("data/postgres"));
    dir.join(STARTED).exists()
        || match database {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
}

/// Whether docker or podman is there to be asked.
pub fn has_engine() -> bool {
    !engine::installed().is_empty()
}

/// ` --engine <used>` for a command that is printed: when one was given, or when there are two
/// and the next run could take the other.
pub fn engine_flag(given: Option<&str>, used: &str) -> String {
    if given.is_none() && engine::installed().len() < 2 {
        return String::new();
    }
    format!(" --engine {}", apply::quoted(Path::new(used)))
}

/// A folder with a server of ours.
pub struct Stack {
    pub dir: PathBuf,
    pub project: String,
    pub domain: String,
    pub storage: Storage,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) compose: String,
}

impl Stack {
    pub fn open(dir: &Path) -> Result<Self> {
        if let Some(why) = reset::interrupted(dir) {
            return Err(Error(why));
        }
        Self::find(dir)?.ok_or_else(|| {
            Error(format!(
                "There is no Harmony server in {}. Nothing was changed.\n\
                 Give its folder with --dir.",
                dir.display()
            ))
        })
    }

    /// `None` when there is no server of ours.
    pub fn find(dir: &Path) -> Result<Option<Self>> {
        let (Some(compose), Some(env)) = (
            read(&dir.join(render::COMPOSE))?,
            read(&dir.join(render::ENV))?,
        ) else {
            return Ok(None);
        };
        if !managed::is_ours(&compose) && !managed::is_ours(&env) {
            return Ok(None);
        }
        let env = env_file::parse(&env);
        let project = project_of(&compose).map(str::to_owned);
        let (Some(project), Some(domain)) = (project, env.get("HARMONY_DOMAIN").cloned()) else {
            return Ok(None);
        };
        Ok(Some(Self {
            dir: dir.to_owned(),
            project,
            domain,
            storage: if compose.contains("postgres-data:/var/lib/postgresql/data") {
                Storage::Volumes
            } else {
                Storage::Bind
            },
            env,
            compose,
        }))
    }

    /// The image that the files give a service.
    pub(crate) fn image(&self, service: &str) -> Option<String> {
        let (_, rest) = self.compose.split_once(&format!("\n  {service}:\n"))?;
        let image = rest
            .lines()
            .find_map(|l| l.trim().strip_prefix("image: "))?;
        if image.contains("HARMONY_IMAGE") {
            return self.env.get("HARMONY_IMAGE").cloned();
        }
        Some(image.to_owned())
    }

    /// The values that must never be shown.
    pub(crate) fn hidden(&self) -> Vec<String> {
        secrets_in(&self.env)
    }

    /// The engine that has this stack, and the stack's containers.
    pub(crate) fn engine<'a>(&self, cx: &Context<'a>) -> Result<(Engine<'a>, Vec<Container>)> {
        let mut engine = Engine::with_project(cx, &self.dir, &self.project)?;
        engine.hide(self.hidden());
        let containers = engine.containers(&self.project)?;
        if let Some(other) = containers.iter().find(|c| !c.is_from(&self.dir)) {
            return Err(Error(format!(
                "The stack called {} that {} runs is from {}, and not from {}. Nothing was \
                 changed.\nUse that folder, or stop that stack first: {} compose -p {} down",
                self.project,
                engine.name(),
                other.folder,
                self.dir.display(),
                engine.name(),
                self.project
            )));
        }
        Ok((engine, containers))
    }

    pub(crate) fn how_to_start(&self, engine: &Engine) -> String {
        format!(
            "  cd {}\n  {} compose up -d",
            apply::quoted(&self.dir),
            engine.name()
        )
    }

    /// Whether `service` is Harmony or Pocket ID by the name it has in this stack.
    pub(crate) fn is(&self, service: &str, what: Service) -> bool {
        match what {
            Service::Postgres => service == "postgres",
            Service::Harmony => {
                service == "harmony" || service == format!("{}-server", self.project)
            }
            Service::PocketId => {
                service == "pocket-id" || service == format!("{}-pocket-id", self.project)
            }
        }
    }

    /// The container of a service; one that runs, if there are more.
    pub(crate) fn container<'c>(
        &self,
        all: &'c [Container],
        what: Service,
    ) -> Option<&'c Container> {
        let mut found: Vec<_> = all.iter().filter(|c| self.is(&c.service, what)).collect();
        found.sort_by_key(|c| !c.running);
        found.first().copied()
    }
}

/// Whether the stack in the folder is one with named volumes that were never made: then it has not
/// been started. `false` when no engine can tell.
pub fn no_volumes(cx: &Context, dir: &Path) -> bool {
    let Ok(Some(stack)) = Stack::find(dir) else {
        return false;
    };
    if stack.storage != Storage::Volumes || dir.join(STARTED).exists() {
        return false;
    }
    // Every user can have volumes of their own, and another one may have started it.
    let owner = |path: &Path| fs::metadata(path).map(|m| m.uid()).ok();
    if owner(dir) != owner(Path::new("/proc/self")) {
        return false;
    }
    // The stack may belong to any engine. One that does not answer may have it.
    let engines = Engine::all(cx);
    !engines.is_empty()
        && engines
            .iter()
            .all(|e| e.has_volumes_of(&stack.project).is_ok_and(|has| !has))
}

/// In the folder of a stack with named volumes that has been started. Without it nothing is
/// certain: somebody may have started the stack by hand.
const STARTED: &str = "started.txt";

/// Call it when a start has worked.
pub fn mark_started(dir: &Path) -> Result<()> {
    let is_new = Stack::find(dir)?.is_some_and(|s| s.storage == Storage::Volumes)
        && !dir.join(STARTED).exists();
    if is_new {
        let text = "This server has been started, so it has data in its volumes. harmony-deploy \
                    keeps this file\nto know that, also when the volumes cannot be seen. Leave it \
                    here.\n";
        apply::write_note(dir, STARTED, text)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    Postgres,
    Harmony,
    PocketId,
}

/// The files next to `compose.yaml` that make up the stack, relative to `dir`: the ones we
/// wrote, and the administrator's own compose, env and TOML files.
pub(crate) fn stack_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let list = |at: &Path| -> Result<Vec<PathBuf>> {
        let entries = fs::read_dir(at).map_err(|e| crate::io_error("read", at, &e))?;
        Ok(entries.flatten().map(|e| e.path()).collect())
    };
    let skip = |p: &Path| p.to_string_lossy().ends_with(apply::UNFINISHED);
    for path in list(dir)? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let counts = [".env", ".yaml", ".yml", ".toml"]
            .iter()
            .any(|e| name.ends_with(e))
            || (name.starts_with(".env.") && !name.ends_with(".new"));
        if counts && path.is_file() && !skip(&path) && name != upgrade::TRIAL {
            files.push(path);
        }
    }
    let mut left: Vec<_> = STACK_DIRS.iter().map(|d| dir.join(d)).collect();
    while let Some(path) = left.pop() {
        if path.is_dir() {
            left.extend(list(&path)?);
        } else if path.is_file() && !skip(&path) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files
        .into_iter()
        .filter_map(|p| p.strip_prefix(dir).ok().map(Path::to_owned))
        .collect())
}

/// The images in the text of a compose file, as far as they can be read without compose.
pub fn images(compose: &str, env: &BTreeMap<String, String>) -> Vec<String> {
    compose
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|i| i.trim().trim_matches(['"', '\'']))
        .filter_map(|image| match image {
            "${HARMONY_IMAGE:?}" => env.get("HARMONY_IMAGE").cloned(),
            i if i.contains('$') => None,
            i => Some(i.to_owned()),
        })
        .collect()
}

pub(crate) const STACK_DIRS: [&str; 2] = ["config", "proxy"];

/// The time now, in UTC: `2026-12-26T15-30-12Z`. It sorts by date and is a good file name.
pub(crate) fn stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    stamp_of(now.map_or(0, |d| d.as_secs()))
}

pub(crate) fn stamp_of(seconds: u64) -> String {
    // Days to a date, from March, so that the leap day comes last (Howard Hinnant's algorithm).
    let (days, time) = (seconds / 86400 + 719_468, seconds % 86400);
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}Z",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

/// For compose, a variable of the shell wins over `.env` and over the folder. Only the files count.
pub fn only_the_files_count(command: &mut Command) {
    let ours = secrets::ALL.iter().map(|k| k.key);
    let compose = [
        "COMPOSE_FILE",
        "COMPOSE_PROJECT_NAME",
        "COMPOSE_PROFILES",
        "COMPOSE_ENV_FILES",
        "COMPOSE_PATH_SEPARATOR",
        "COMPOSE_DISABLE_ENV_FILE",
        render::STACK_DIR,
    ];
    for key in render::SETTINGS.into_iter().chain(ours).chain(compose) {
        command.env_remove(key);
    }
}

/// `1.5 GB`
pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["bytes", "kB", "MB", "GB"] {
        if value < 1000.0 {
            return if unit == "bytes" {
                format!("{bytes} bytes")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(stamp_of(0), "1970-01-01T00-00-00Z");
        assert_eq!(stamp_of(951_782_400), "2000-02-29T00-00-00Z");
        assert_eq!(stamp_of(1_798_761_599), "2026-12-31T23-59-59Z");
    }

    #[test]
    fn sizes() {
        assert_eq!(size(999), "999 bytes");
        assert_eq!(size(1_500_000), "1.5 MB");
        assert_eq!(size(2_500_000_000_000), "2.5 TB");
    }
}
