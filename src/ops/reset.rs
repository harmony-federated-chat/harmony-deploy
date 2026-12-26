// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Full reset: the server stops and everything it has goes to a dated folder, so that a new one
//! can take its place. Nothing is deleted.

use std::fs;
use std::path::{Path, PathBuf};

use super::{Context, Stack, backup, stamp};
use crate::answers::{Answers, Storage};
use crate::ops::engine::Engine;
use crate::{Error, Result, apply, io_error, memory, net, plan, render};

/// The beginning of the name of a folder that a reset or a restore puts aside.
pub const ASIDE: &str = "before-";

pub struct Reset {
    /// Where everything is now.
    pub aside: PathBuf,
    /// The named volumes that stay as they are.
    pub volumes: Vec<String>,
    pub backup: Option<PathBuf>,
    /// How to go back.
    pub how_to_go_back: PathBuf,
    /// The answers of before, for the next server.
    pub answers: Answers,
}

/// What is lost, to be read before anything is done.
pub fn losses(stack: &Stack) -> String {
    format!(
        "A full reset ends the server {domain}. The new one starts empty, without:\n\
         - all accounts, passkeys and sign-ins\n\
         - all messages, files and pictures\n\
         - all communities and their settings\n\
         - the server's keys and secrets\n\
         Other servers may still know the old {domain} with its old keys. If the new one has the \
         same name, they may refuse it, and old conversations do not come back.\n\
         Nothing is deleted: {place} So it takes no less space than before.",
        domain = stack.domain,
        place = match stack.storage {
            Storage::Bind => "the data and the settings are moved to a folder with today's date.",
            Storage::Volumes =>
                "the settings are moved to a folder with today's date, and the volumes with the \
                 data stay. The new server gets another stack name, so it does not touch them.",
        }
    )
}

/// `typed` must be the server's domain.
pub fn run(cx: &Context, dir: &Path, typed: &str, with_backup: bool) -> Result<Reset> {
    let stack = Stack::open(dir)?;
    if typed.trim() != stack.domain {
        return Err(Error(format!(
            "That is not {}. Nothing was changed.",
            stack.domain
        )));
    }
    let on_disk = render::SERVER_DATA.iter().chain(&["data"]);
    if let Some(disk) = on_disk.map(|d| dir.join(d)).find(|d| net::is_mount(d)) {
        return Err(Error(format!(
            "{} is a disk of its own, so it cannot be moved aside. Nothing was changed.\n\
             For a new server, use another folder (--dir).",
            disk.display()
        )));
    }
    let mut answers = plan::saved_answers(dir)?.unwrap_or_default();
    let (engine, containers) = stack.engine(cx)?;
    let prefix = format!("{}_", stack.project);
    let volumes = engine.ask(&["volume", "ls", "-q"])?;
    let volumes: Vec<_> = volumes
        .lines()
        .filter(|v| stack.storage == Storage::Volumes && v.starts_with(&prefix))
        .map(str::to_owned)
        .collect();
    let backup = if with_backup {
        let options = backup::Options::default();
        let made = backup::make(cx, dir, &options)
            .map_err(|e| Error(format!("{e}\nThe server was not reset.")))?;
        Some(made.path)
    } else {
        None
    };

    let _lock = apply::lock_folder(dir)?;
    cx.check_cancel()?;
    cx.step("Stopping the server");
    let engine = engine.to_the_end();
    super::restore::down(&engine, dir, &containers)?;
    if !engine.containers(&stack.project)?.is_empty() {
        return Err(Error(
            "The server could not be stopped, so nothing was moved.".into(),
        ));
    }

    cx.step("Moving everything aside");
    let aside = dir.join(format!("{ASIDE}reset-{}", stamp()));
    fs::create_dir(&aside).map_err(|e| io_error("make", &aside, &e))?;
    if let Err(e) = move_all(dir, &aside) {
        // Back to where it was; whatever cannot go back stays where the message says.
        let back = move_all(&aside, dir)
            .and_then(|()| fs::remove_dir(&aside).map_err(|e| io_error("remove", &aside, &e)));
        let state = match back {
            Ok(()) => "Everything is where it was, but the server is stopped. To start it:",
            Err(_) => "A part is still in the folder named before-reset. Move it back, then:",
        };
        return Err(Error(format!(
            "{e}\n{state}\n{}",
            stack.how_to_start(&engine)
        )));
    }
    if !volumes.is_empty() {
        answers.project = free_project(&engine, &stack.project)?;
    } else if stack.storage == Storage::Bind {
        answers.project = stack.project.clone();
    }
    let how_to_go_back = aside.join("HOW-TO-GO-BACK.txt");
    let text = go_back(&stack, &engine, &aside);
    fs::write(&how_to_go_back, text).map_err(|e| io_error("write", &how_to_go_back, &e))?;
    let owner = fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?;
    if apply::is_root() {
        use std::os::unix::fs::MetadataExt;
        for path in [&aside, &how_to_go_back] {
            apply::give(path, Some((owner.uid(), owner.gid())))?;
        }
    }
    // The next wizard starts with them.
    memory::Memory::load().remember(dir, &answers);
    Ok(Reset {
        aside,
        volumes,
        backup,
        how_to_go_back,
        answers,
    })
}

/// Everything but the backups and what was put aside earlier.
fn move_all(from: &Path, to: &Path) -> Result<()> {
    let entries = fs::read_dir(from).map_err(|e| io_error("read", from, &e))?;
    for entry in entries.flatten() {
        if is_kept(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        fs::rename(&path, to.join(entry.file_name())).map_err(|e| io_error("move", &path, &e))?;
    }
    Ok(())
}

/// What a folder may have in it and still be free for a new server.
pub(crate) fn is_kept(name: &str) -> bool {
    name == backup::FOLDER || name.starts_with(ASIDE)
}

/// `harmony-2`: no container or volume has it.
fn free_project(engine: &Engine, project: &str) -> Result<String> {
    let base = match project.rsplit_once('-') {
        Some((base, n)) if n.parse::<u32>().is_ok() && !base.is_empty() => base,
        _ => project,
    };
    let volumes = engine.ask(&["volume", "ls", "-q"])?;
    for n in 2..1000 {
        let name = format!("{base}-{n}");
        let prefix = format!("{name}_");
        if name != project
            && !volumes.lines().any(|v| v.starts_with(&prefix))
            && engine.containers(&name)?.is_empty()
        {
            return Ok(name);
        }
    }
    Err(Error("There is no free name for the new stack.".into()))
}

fn go_back(stack: &Stack, engine: &Engine, aside: &Path) -> String {
    let (dir, e) = (stack.dir.display(), engine.name());
    format!(
        "The server {domain} as it was before the full reset. Whoever has these files has its\n\
         secrets.\n\n\
         To go back to it (as the user who ran harmony-deploy):\n\n\
         1. If there is a new server in {dir}, stop it and move its files to another folder:\n   \
            cd {dir} && {e} compose down\n   \
            mkdir ../new-server && mv .env *.yaml *.toml config proxy data ../new-server/\n   \
            (what is not there gives a message; that is fine)\n\
         2. Move the old files back and start:\n   \
            mv {aside}/.env {aside}/* {dir}/\n   \
            cd {dir} && {e} compose up -d\n\n\
         When you are sure that you do not need it any more, delete this folder{volumes}.\n",
        domain = stack.domain,
        aside = aside.display(),
        volumes = if stack.storage == Storage::Volumes {
            format!(" and the volumes that begin with {}_", stack.project)
        } else {
            String::new()
        }
    )
}
