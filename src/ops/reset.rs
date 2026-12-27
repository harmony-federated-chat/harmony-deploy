// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Full reset: the server stops and everything it has goes to a dated folder, so that a new one
//! can take its place. Nothing is deleted.

use std::fs;
use std::path::{Path, PathBuf};

use super::{Context, Stack, backup, stamp, unfinished};
use crate::answers::{Answers, Storage};
use crate::ops::engine::Engine;
use crate::{Error, Result, apply, io_error, memory, net, plan, render};

/// The beginning of the name of a folder that a reset or a restore puts aside.
pub const ASIDE: &str = "before-";

/// In the stack's folder while its parts are moved, with what to do if it stays there.
const UNFINISHED: &str = "reset-not-finished.txt";

pub struct Reset {
    /// Where everything is now.
    pub aside: PathBuf,
    /// The named volumes that stay as they are.
    pub volumes: Vec<String>,
    pub backup: Option<PathBuf>,
    /// How to go back.
    pub how_to_go_back: PathBuf,
    /// The token of `harmony-deploy dns`, which went with the rest.
    pub token: Option<PathBuf>,
    /// The answers of before, for the next server.
    pub answers: Answers,
    /// Where the copies of a run that was cut off lie. Nothing else says it after this.
    pub left: Option<String>,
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

/// What to do when a reset ended halfway, for example because the power went.
pub(crate) fn interrupted(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(UNFINISHED)).ok()
}

/// `typed` must be the server's domain.
pub fn run(cx: &Context, dir: &Path, typed: &str, with_backup: bool) -> Result<Reset> {
    let (cut_off, left) = unfinished::find_quietly(cx, dir)?;
    if let Some(u) = cut_off {
        return Err(u.error(dir));
    }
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
    let volumes = engine.ask(&["volume", "ls", "-q"])?;
    let volumes: Vec<_> = volumes
        .lines()
        .filter(|v| stack.storage == Storage::Volumes && render::is_volume_of(&stack.project, v))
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
    // One may have begun since.
    unfinished::refuse(cx, dir)?;
    if !volumes.is_empty() {
        answers.project = free_project(&engine, &stack.project)?;
    } else if stack.storage == Storage::Bind {
        answers.project = stack.project.clone();
    }
    cx.check_cancel()
        .map_err(|e| Error(format!("{e} The server was not reset.")))?;
    // From here on it goes to the end, also when somebody stops it.
    cx.step("Stopping the server");
    let engine = engine.to_the_end();
    let how_to_start = stack.how_to_start(&engine);
    let stopped = super::restore::down(&engine, dir, &containers)
        .and_then(|()| engine.containers(&stack.project));
    let why = match stopped {
        Ok(left) if left.is_empty() => None,
        Ok(_) => Some("Some of its containers are still there.".to_owned()),
        Err(e) => Some(e.0),
    };
    if let Some(why) = why {
        return Err(Error(format!(
            "The server could not be stopped completely, so nothing was moved.\n{why}\n\
             To start it again:\n{how_to_start}"
        )));
    }

    cx.step("Moving everything aside");
    let aside = dir.join(format!("{ASIDE}reset-{}", stamp()));
    let text = half_moved(&stack, &aside, &how_to_start);
    // The folder first: the note says to remove it.
    let begun = fs::create_dir(&aside)
        .map_err(|e| io_error("make", &aside, &e))
        .and_then(|()| apply::write_note(dir, UNFINISHED, &text))
        .and_then(|_| move_all(dir, &aside));
    if let Err(e) = begun {
        // Back to where it was. If that fails, the text says what is left to do.
        let mut back = Ok(());
        if aside.exists() {
            back = move_all(&aside, dir)
                .and_then(|()| fs::remove_dir(&aside).map_err(|e| io_error("remove", &aside, &e)));
        }
        if back.is_err() {
            return Err(Error(format!("{e}\n{text}")));
        }
        let _ = fs::remove_file(dir.join(UNFINISHED));
        return Err(Error(format!(
            "{e}\nEverything is where it was, but the server is stopped. To start it:\n\
             {how_to_start}"
        )));
    }
    let how_to_go_back = aside.join("HOW-TO-GO-BACK.txt");
    let text = go_back(&stack, &engine, &aside, &volumes);
    fs::write(&how_to_go_back, &text).map_err(|e| {
        let e = io_error("write", &how_to_go_back, &e);
        Error(format!(
            "{e}\nThe server is stopped and everything of it is in {}. This is what that file \
             was to say:\n\n{text}",
            aside.display()
        ))
    })?;
    let owner = fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?;
    if apply::is_root() {
        use std::os::unix::fs::MetadataExt;
        for path in [&aside, &how_to_go_back] {
            apply::give(path, Some((owner.uid(), owner.gid())))?;
        }
    }
    let unfinished = dir.join(UNFINISHED);
    fs::remove_file(&unfinished).map_err(|e| io_error("remove", &unfinished, &e))?;
    // The next wizard starts with them.
    memory::Memory::load().remember(dir, &answers);
    let token = Some(aside.join(crate::dns::TOKEN_FILE)).filter(|t| t.exists());
    Ok(Reset {
        token,
        aside,
        volumes,
        backup,
        how_to_go_back,
        answers,
        left,
    })
}

/// Everything but the backups and what was put aside earlier.
fn move_all(from: &Path, to: &Path) -> Result<()> {
    let entries = fs::read_dir(from).map_err(|e| io_error("read", from, &e))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if is_kept(&name.to_string_lossy()) || name == UNFINISHED {
            continue;
        }
        let path = entry.path();
        fs::rename(&path, to.join(entry.file_name())).map_err(|e| io_error("move", &path, &e))?;
    }
    Ok(())
}

/// What a folder may have in it and still be free for a new server.
pub(crate) fn is_kept(name: &str) -> bool {
    name == backup::FOLDER || name.starts_with(ASIDE) || name.starts_with(unfinished::OLD_DATA)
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

fn half_moved(stack: &Stack, aside: &Path, how_to_start: &str) -> String {
    format!(
        "A full reset of {domain} was interrupted while it moved the server's files. The server is\n\
         stopped. Nothing is lost: a part is still in {dir},\n\
         and the rest is in {aside}.\n\
         Move that back, and the server is as before:\n  \
           cd {at}\n  \
           mv -n {from}/.[!.]* {from}/* .\n  \
           [ ! -d {from} ] || rmdir {from} && rm {UNFINISHED}\n\
         (a message that .[!.]* is not there is fine)\n\
         Then start it, or do the reset again:\n{how_to_start}\n",
        domain = stack.domain,
        dir = stack.dir.display(),
        aside = aside.display(),
        at = apply::quoted(&stack.dir),
        from = apply::quoted(aside),
    )
}

fn go_back(stack: &Stack, engine: &Engine, aside: &Path, volumes: &[String]) -> String {
    let dir = apply::quoted(&stack.dir);
    let e = apply::quoted(Path::new(engine.name()));
    let from = apply::quoted(aside);
    format!(
        "The server {domain} as it was before the full reset. Whoever has these files has its\n\
         secrets.\n\n\
         To go back to it (as the user who ran harmony-deploy):\n\n\
         1. If there is a new server in {dir}, stop it and put its files aside, in a\n   \
            folder named before-return next to this one:\n   \
            cd {dir} && {e} compose down\n   \
            new=before-return-$(date +%Y-%m-%dT%H-%M-%S)\n   \
            mkdir $new && mv .env *.yaml *.yml *.toml *.txt config proxy data \\\n     \
            cloudflare-token .harmony-deploy-unfinished .harmony-deploy-trial.yaml $new/\n   \
            (what is not there gives a message; that is fine)\n\
         2. Move the old files back and start. This replaces nothing that is still there:\n   \
            mv -n {from}/.[!.]* {from}/* {dir}/\n   \
            ls -A {from}\n   \
            (it must be empty now. If it is not, step 1 left something: move that away first)\n   \
            cd {dir} && {e} compose up -d\n\n\
         When you are sure that you do not need it any more, delete this folder{volumes}.\n",
        domain = stack.domain,
        volumes = if volumes.is_empty() {
            String::new()
        } else {
            format!(", and these volumes:\n  {}", volumes.join("\n  "))
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn a_server(dir: &Path) -> impl Fn() -> Result<plan::Plan> {
        let mut a = Answers {
            domain: "chat.example.org".into(),
            admin_email: "a@example.org".into(),
            ..Answers::default()
        };
        a.voice.public_ips = vec!["203.0.113.10".into()];
        let dir = dir.to_owned();
        let make = move || plan::plan(&dir, &a, plan::Allow::default());
        apply::apply(&make().unwrap()).unwrap();
        make
    }

    /// The lines that are set in are what somebody types.
    fn follow(at: &Path, text: &str) -> bool {
        let commands = text.lines().filter_map(|l| {
            let l = l.strip_prefix("  ")?.trim_start();
            (l != "START" && !l.starts_with('(')).then_some(l)
        });
        let commands: Vec<_> = commands.collect();
        let done = Command::new("sh")
            .args(["-c", &commands.join("\n")])
            // Whatever goes wrong in them stays in here.
            .current_dir(at)
            .status();
        done.unwrap().success()
    }

    /// As after a power cut between two moves. The folder's name has a space.
    #[test]
    fn a_reset_that_was_cut_off_says_where_everything_is() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("my harmony");
        let make = a_server(&dir);
        let aside = dir.join("before-reset-1");
        let text = half_moved(&Stack::open(&dir).unwrap(), &aside, "  START");
        apply::write_note(&dir, UNFINISHED, &text).unwrap();
        fs::create_dir(&aside).unwrap();
        for moved in [render::ENV, "config"] {
            fs::rename(dir.join(moved), aside.join(moved)).unwrap();
        }
        // Whoever comes next is told, and nobody makes a new server over it.
        for e in [make().err(), Stack::open(&dir).err()] {
            let said = e.unwrap().0;
            assert!(said.contains(&*aside.to_string_lossy()), "{said}");
        }
        assert!(follow(tmp.path(), &text), "{text}");
        assert!(Stack::open(&dir).is_ok() && !aside.exists());
        assert!(!make().unwrap().has_changes());
        // Cut off before anything was moved, the folder for it need not be there.
        apply::write_note(&dir, UNFINISHED, &text).unwrap();
        assert!(follow(tmp.path(), &text), "{text}");
        assert!(!dir.join(UNFINISHED).exists());
    }

    #[test]
    fn the_way_back_works_in_a_folder_with_a_space() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("my harmony");
        let _made = a_server(&dir);
        let stack = Stack::open(&dir).unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let cx = Context {
            engine: Some("true"),
            cancel: &cancel,
            progress: &|_| {},
            patience: std::time::Duration::ZERO,
        };
        let aside = dir.join("before-reset-1");
        let text = go_back(&stack, &Engine::named(&cx, "true"), &aside, &[]);
        fs::create_dir(&aside).unwrap();
        move_all(&dir, &aside).unwrap();
        assert!(follow(tmp.path(), &text), "{text}");
        assert!(Stack::open(&dir).is_ok());
    }
}
