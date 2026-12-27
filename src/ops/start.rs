// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Starts a stack whose files have just been written, for a screen that may not be printed on.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, io};

use super::engine::{Container, Engine, is_from};
use super::restore::{down, fetch, start, wait_until_ready};
use super::{Context, Service, Stack, unfinished};
use crate::administrator::{self, Said};
use crate::plan::Plan;
use crate::{Error, Result, apply, render};

pub struct Started {
    /// The link that makes whoever opens it the administrator. `None`: there is none in the log.
    pub link: Option<String>,
    /// It is from an earlier start, so somebody may have used it.
    pub is_old: bool,
    /// Where the copies of a run that was cut off lie. Nothing else says it after this.
    pub left: Option<String>,
    /// The name of Pocket ID's container, for the command that makes a new link.
    pub pocket_id: Option<String>,
    /// What the server said about its administrator.
    pub said: Said,
}

/// Whether the firewall rules must be in place before [`up`].
pub fn needs_firewall(cx: &Context, plan: &Plan) -> Result<bool> {
    let Some(firewall) = &plan.firewall else {
        return Ok(false);
    };
    let engine = Engine::with_project(cx, &plan.dir, &plan.project)?;
    Ok(firewall.changed || engine.containers(&plan.project)?.is_empty())
}

/// Refuses when the stack's name belongs to another folder or to old volumes.
pub fn check(cx: &Context, plan: &Plan) -> Result<()> {
    let engine = Engine::with_project(cx, &plan.dir, &plan.project)?;
    let containers = engine.containers(&plan.project)?;
    let folders = containers.iter().map(|c| c.folder.as_str());
    let volumes = || engine.ask(&["volume", "ls", "-q"]);
    let Some(taken) = taken_by(plan, folders, volumes)? else {
        return Ok(());
    };
    Err(Error(format!(
        "There is already a stack called {0}: {taken}. Starting this one would replace it. For a \
         second server, choose another name for the stack.\n\
         If you moved the folder, remove the old containers first: {1} compose -p {0} down",
        plan.project,
        engine.name()
    )))
}

/// What has the stack's name already: containers from another folder, or volumes that the plan
/// would take for new ones. For this and `init --up`.
pub fn taken_by<'a>(
    plan: &Plan,
    folders: impl IntoIterator<Item = &'a str>,
    volumes: impl FnOnce() -> Result<String>,
) -> Result<Option<String>> {
    if let Some(other) = folders.into_iter().find(|f| !is_from(f, &plan.dir)) {
        return Ok(Some(format!("the containers from {other}")));
    }
    if plan.new_volumes.is_empty() {
        return Ok(None);
    }
    let there = volumes()?;
    let old = |v: &&str| plan.new_volumes.iter().any(|n| n == v);
    Ok(there.lines().find(old).map(|v| format!("the volume {v}")))
}

/// Whether `service` is Harmony by a name that it had with the proxy of before.
pub fn has_other_name(service: &str, plan: &Plan) -> bool {
    let shared = format!("{}-server", plan.project);
    (service == "harmony" || service == shared) && service != plan.harmony_service
}

/// Whether a part of the stack runs.
pub fn runs(cx: &Context, dir: &Path, project: &str) -> bool {
    Engine::with_project(cx, dir, project)
        .and_then(|e| e.containers(project))
        .is_ok_and(|all| all.iter().any(|c| c.running))
}

/// When a file the stack is made from was last changed, in seconds since 1970.
fn newest_change(dir: &Path) -> u64 {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut left: Vec<PathBuf> = [
        render::ENV,
        render::COMPOSE,
        "compose.override.yaml",
        "config",
    ]
    .map(|f| dir.join(f))
    .into();
    while let Some(path) = left.pop() {
        if let Ok(entries) = fs::read_dir(&path) {
            left.extend(entries.flatten().map(|e| e.path()));
        } else if let Ok(changed) = fs::metadata(&path).and_then(|m| m.modified()) {
            newest = newest.max(changed);
        }
    }
    newest.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether one of the containers, made at `created` (a line each, in seconds since 1970), was
/// made before the files were last changed, now or in an earlier run.
pub fn is_made_before(created: &str, dir: &Path) -> bool {
    let oldest = created.lines().filter_map(|l| l.trim().parse().ok()).min();
    oldest.unwrap_or(0) <= newest_change(dir)
}

fn is_older_than_files(engine: &Engine, containers: &[Container], dir: &Path) -> Result<bool> {
    if containers.is_empty() {
        return Ok(false);
    }
    let mut args = vec!["inspect", "-f", "{{.Created.Unix}}"];
    args.extend(containers.iter().map(|c| c.id.as_str()));
    Ok(is_made_before(&engine.ask(&args)?, dir))
}

/// Starts it and waits until it answers.
pub fn up(cx: &Context, plan: &Plan) -> Result<Started> {
    let dir = &plan.dir;
    let _lock = apply::lock_folder(dir)?;
    // As `init --up`: when only the start is missing, this is it.
    let (cut_off, left) = unfinished::settle_quietly(cx, dir)?;
    if let Some(u) = cut_off.filter(|u| !u.only_start()) {
        return Err(u.error(dir));
    }
    // The note that knew it is gone, also when the start fails now.
    match start_and_wait(cx, plan) {
        Ok(mut started) => {
            started.left = left.or(started.left);
            Ok(started)
        }
        Err(e) => Err(match left {
            Some(left) => Error(format!("{e}\n{left}")),
            None => e,
        }),
    }
}

/// [`up`], once nothing is in the way.
fn start_and_wait(cx: &Context, plan: &Plan) -> Result<Started> {
    let dir = &plan.dir;
    check(cx, plan)?;
    let stack = Stack::open(dir)?;
    let (engine, containers) = stack.engine(cx)?;
    cx.step("Checking the files");
    engine.compose(dir, &["config", "-q"]).output()?;
    for image in images(&stack, &engine)? {
        if !engine.has_image(&image) {
            // A question that was stopped looks like an image that is not there.
            cx.check_cancel()?;
            cx.step(&format!("Fetching {image}"));
            fetch(&engine, &image)?;
        }
    }
    cx.check_cancel()?;
    // podman-compose cannot replace the containers of a running stack, and compose cannot change
    // a network that containers with other names are still on.
    let gone = |c: &Container| has_other_name(&c.service, plan);
    let replace = engine.is_podman() && is_older_than_files(&engine, &containers, dir)?;
    let old = |all: &[Container]| Some(stack.container(all, Service::Harmony)?.id.clone());
    let old_id = old(&containers);
    // The log goes with its container, and the link is written only once.
    let old_link = old_id
        .as_ref()
        .and_then(|_| setup_link(&log(&engine, &stack).ok()?));
    cx.check_cancel()?;
    // A server that runs is not left halfway between the old and the new.
    let to_the_end = engine.to_the_end();
    let starter = if containers.is_empty() {
        &engine
    } else {
        &to_the_end
    };
    let stopped = replace || containers.iter().any(gone);
    if stopped {
        cx.step("Stopping the old version");
        down(starter, dir, &containers)?;
    }
    cx.step("Starting the server");
    start(starter, dir)?;
    super::mark_started(dir)?;
    cx.step("Waiting until it answers");
    wait_until_ready(cx, &engine, dir)?;
    // It was the last step of what was cut off, if something was. The server runs either way.
    let left = unfinished::settle_quietly(cx, dir).map_or(None, |s| s.1);
    // A server that has an administrator never writes the link again.
    cx.step("Waiting for the administrator");
    let is_same =
        !stopped && old_id.is_some() && old_id == old(&engine.containers(&stack.project)?);
    let fresh = containers.is_empty();
    let (link, said) = watch(cx, &engine, &stack, plan, fresh, is_same)?;
    Ok(Started {
        is_old: is_same || link.is_none(),
        left,
        pocket_id: pocket_id_name(&engine, &stack).ok().flatten(),
        link: link.or(old_link),
        said,
    })
}

/// What a start by `init` is told about the administrator.
pub fn administrator_after(cx: &Context, plan: &Plan, fresh: bool) -> Result<Said> {
    let stack = Stack::open(&plan.dir)?;
    let (engine, _) = stack.engine(cx)?;
    cx.step("Waiting for the administrator");
    Ok(watch(cx, &engine, &stack, plan, fresh, false)?.1)
}

/// Reads the log until the server has said how it went with the administrator, and marks the
/// folder when there is one.
fn watch(
    cx: &Context,
    engine: &Engine,
    stack: &Stack,
    plan: &Plan,
    fresh: bool,
    is_same: bool,
) -> Result<(Option<String>, Said)> {
    let admin = &plan.admin;
    // It sets up the sign-in service first, which takes a moment on a new server.
    let is_new = fresh || !(is_same || admin.marked || admin.wanted.is_none());
    let patience = Duration::from_secs(match (cfg!(debug_assertions), is_new) {
        (true, _) => 1,
        (false, true) => 60,
        (false, false) => 5,
    });
    // An older server writes the link and nothing about the name.
    let after_link = Duration::from_millis(if cfg!(debug_assertions) { 100 } else { 5000 });
    let pause = Duration::from_millis(if cfg!(debug_assertions) { 50 } else { 1000 });
    let begin = Instant::now();
    let mut linked = None;
    loop {
        // A container that is being made anew has no log for a moment.
        let log = log(engine, stack).unwrap_or_default();
        let (link, said) = (setup_link(&log), administrator::said(&log));
        if link.is_some() {
            linked.get_or_insert_with(Instant::now);
        }
        let is_late =
            begin.elapsed() > patience || linked.is_some_and(|at| at.elapsed() > after_link);
        if said != Said::Nothing || is_late {
            // Never in a folder from before the names: it stays as it is.
            if let (Said::Made(name), Some(_)) = (&said, &admin.wanted) {
                administrator::write_mark(&plan.dir, name, &admin.email)?;
            }
            return Ok((link, said));
        }
        cx.check_cancel()?;
        std::thread::sleep(pause);
    }
}

fn images(stack: &Stack, engine: &Engine) -> Result<Vec<String>> {
    let text = engine.compose(&stack.dir, &["config"]).output()?;
    let mut all: Vec<_> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|i| i.trim().trim_matches(['"', '\'']).to_owned())
        .collect();
    all.sort();
    all.dedup();
    Ok(all)
}

fn log(engine: &Engine, stack: &Stack) -> Result<String> {
    let containers = engine.containers(&stack.project)?;
    let harmony = stack
        .container(&containers, Service::Harmony)
        .ok_or_else(|| Error("Harmony has no container.".into()))?;
    let mut out = Vec::new();
    let call = engine.call(&["logs", &harmony.id]);
    let said = call.run(&mut io::empty(), &mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned() + &said)
}

fn pocket_id_name(engine: &Engine, stack: &Stack) -> Result<Option<String>> {
    let containers = engine.containers(&stack.project)?;
    let Some(pocket_id) = stack.container(&containers, Service::PocketId) else {
        return Ok(None);
    };
    let name = engine.ask(&["container", "inspect", "-f", "{{.Name}}", &pocket_id.id])?;
    let name = name.trim().trim_start_matches('/');
    Ok((!name.is_empty()).then(|| name.to_owned()))
}

/// The newest link in the log.
fn setup_link(log: &str) -> Option<String> {
    let after = log.rsplit_once("ADMIN SETUP: open ")?.1;
    let link = after.split_whitespace().next()?;
    link.starts_with("https://").then(|| link.to_owned())
}

/// The commands that start it by hand.
pub fn by_hand(dir: &Path, engine: &str) -> String {
    format!("cd {}\n{engine} compose up -d", dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_in_the_log() {
        let log = "x\nWARN ADMIN SETUP: open https://auth.example.org/lc/abc once\n\
                   WARN ADMIN SETUP: open https://auth.example.org/lc/def once\n";
        assert_eq!(
            setup_link(log).as_deref(),
            Some("https://auth.example.org/lc/def")
        );
        assert_eq!(setup_link("ADMIN SETUP: open it"), None);
    }
}
