// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The stack's folder.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use super::{AS_OWNER, Check, Look, Status, text};
use crate::answers::Storage;
use crate::managed::Action;
use crate::ops::{backup, reset, size, unfinished::Unfinished};
use crate::plan::{Allow, plan};
use crate::{Error, render};

const GB: u64 = 1_000_000_000;
/// How the check of the volumes begins when some are not there: another user's engine does not
/// show them either.
pub(super) const NO_VOLUMES: &str = "The engine does not have these volumes";

/// Whether something is not there for us only because of missing rights.
fn denied<T>(result: &std::io::Result<T>) -> bool {
    matches!(result, Err(e) if e.kind() == ErrorKind::PermissionDenied)
}

/// A full reset that was cut off: a part of the server is somewhere else, so there is nothing else
/// to look at.
pub(super) fn half_reset(dir: &Path) -> Option<Check> {
    let how = reset::interrupted(dir)?;
    let message = "A full reset was cut off while it moved the files of this server.";
    Some(Check::problem("folder.unfinished", message, &how))
}

/// A backup, a restore or an upgrade that was cut off. Only its note is read.
pub(super) fn unfinished(dir: &Path) -> Option<Check> {
    let said = match Unfinished::find(dir) {
        Ok(None) => return None,
        Ok(Some(u)) => u.error(dir).to_string(),
        Err(e) => e.to_string(),
    };
    let (message, fix) = said.split_once('\n').unwrap_or((
        &said,
        "Look why the file cannot be read, then run doctor again.",
    ));
    Some(Check::problem("folder.unfinished", message, fix))
}

pub(super) fn checks(look: &Look<'_>) -> Vec<Check> {
    let data = data(look);
    let mut all = Vec::new();
    // With the data gone, planning refuses, and says what `folder.data` says.
    if data.status != Status::Problem || look.a.storage == Storage::Volumes {
        all.push(files(look, data.status == Status::Unknown));
    }
    all.extend([data, disk(look), modes(look), newest_backup(look)]);
    all
}

/// `hidden`: this user may not see the data folders.
fn files(look: &Look<'_>, hidden: bool) -> Check {
    const ID: &str = "folder.files";
    let not_read = |what: &str| {
        let message = format!("You may not read {what}, so the files cannot be compared.");
        Check::unknown(ID, message, AS_OWNER)
    };
    let own = [render::ENV, render::COMPOSE, "config", "proxy"];
    let closed = own.iter().find(|f| {
        let path = look.dir.join(f);
        denied(&fs::File::open(path))
    });
    if let Some(file) = closed {
        return not_read(file);
    }
    if hidden && look.a.storage == Storage::Bind {
        return not_read("the data folders");
    }
    let init = format!(
        "This shows what it would change, and asks before it writes: {}",
        look.command("init", "")
    );
    let plan = match plan(look.dir, &look.a, Allow::default()) {
        Ok(plan) => plan,
        // A file in one of the folders. The text is the one of `plan`.
        Err(Error(e)) if e.starts_with("You may not read") => {
            return Check::unknown(ID, e, AS_OWNER);
        }
        Err(e) => {
            return Check::problem(
                ID,
                format!("The files of this folder do not fit its answers: {e}"),
                init,
            );
        }
    };
    let paths = |actions: &[Action]| -> Vec<&str> {
        plan.files
            .iter()
            .filter(|f| actions.contains(&f.action))
            .map(|f| f.path)
            .collect()
    };
    let missing = paths(&[Action::Create]);
    if !missing.is_empty() {
        return Check::problem(ID, format!("Missing: {}.", missing.join(", ")), init);
    }
    let waiting: Vec<_> = plan
        .files
        .iter()
        .map(|f| format!("{}.new", f.path))
        .filter(|f| look.dir.join(f).exists())
        .collect();
    if !waiting.is_empty() {
        return Check::note(
            ID,
            format!(
                "New versions are waiting next to files you edited: {}.",
                waiting.join(", ")
            ),
            "Take over what you want from each, then delete the .new file.",
        );
    }
    let edited = paths(&[Action::KeepEdited, Action::Conflict]);
    if !edited.is_empty() {
        return Check::note(
            ID,
            format!("Edited by hand: {}.", edited.join(", ")),
            "That is allowed. If something does not work, compare them with what harmony-deploy \
             init --dry-run would write.",
        );
    }
    let old = paths(&[Action::Update]);
    if !old.is_empty() {
        return Check::note(
            ID,
            format!(
                "Not what this version of harmony-deploy writes from the answers: {}.",
                old.join(", ")
            ),
            init,
        );
    }
    Check::ok(
        ID,
        "All files are there and are what harmony-deploy writes.",
    )
}

fn data(look: &Look<'_>) -> Check {
    const ID: &str = "folder.data";
    if look.a.storage == Storage::Volumes {
        return volumes(look);
    }
    let dirs = render::data_dirs(&look.a);
    let at = |d: &&str| fs::metadata(look.dir.join(d));
    if dirs.iter().any(|d| denied(&at(d))) {
        return Check::unknown(ID, "You may not look into the data folder.", AS_OWNER);
    }
    let missing: Vec<_> = dirs
        .iter()
        .filter(|d| !at(d).is_ok_and(|m| m.is_dir()))
        .copied()
        .collect();
    if missing.is_empty() {
        return Check::ok(ID, "The data folders are there.");
    }
    Check::problem(
        ID,
        format!("Data folders are missing: {}.", missing.join(", ")),
        "Is a disk not mounted? If not, restore them from a backup. Do not make empty ones: the \
         server would be a new one.",
    )
}

fn volumes(look: &Look<'_>) -> Check {
    const ID: &str = "folder.data";
    let there = match look.sources.engine.volumes() {
        Ok(there) => there,
        Err(e) => {
            return Check::unknown(
                ID,
                format!("The data is in named volumes, and the engine does not show them: {e}"),
                "Solve the engine's problem first (see Services).",
            );
        }
    };
    let mut missing = render::volumes(&look.a);
    missing.retain(|v| !there.contains(v));
    if missing.is_empty() {
        return Check::ok(
            ID,
            "The data is in named volumes of the engine, and all are there.",
        );
    }
    Check::problem(
        ID,
        format!("{NO_VOLUMES}: {}.", missing.join(", ")),
        "They are made at the first start. If the server ran before, restore it from a backup \
         before you start it again: with new volumes it would be a new server.",
    )
}

/// Free space where the folder is, and where the engine keeps images, logs and volumes.
fn disk(look: &Look<'_>) -> Check {
    const ID: &str = "folder.disk";
    let host = look.sources.host;
    let mut all = Vec::new();
    if let Some(free) = host.free_space(look.dir) {
        all.push((free, "where the folder is".to_owned()));
    }
    let storage = look.sources.engine.storage();
    // Its folder may be closed to us; the one above is on the same disk, or it is only a guess.
    let found = storage.iter().flat_map(|s| s.ancestors());
    let found = found
        .filter_map(|d| host.free_space(d).map(|free| (d, free)))
        .next();
    if let (Some(storage), Some((_, free))) = (&storage, found)
        && all.iter().all(|(f, _)| size(*f) != size(free))
    {
        let place = format!("where the engine keeps its data ({})", storage.display());
        all.push((free, place));
    }
    let Some(least) = all.iter().map(|(free, _)| *free).min() else {
        return Check::unknown(
            ID,
            "The free disk space cannot be read.",
            "Look with df -h.",
        );
    };
    let list: Vec<_> = all
        .iter()
        .map(|(free, place)| format!("{} are free {place}", size(*free)))
        .collect();
    let message = format!("{}.", list.join(", "));
    let fix = "Make room: old backups and unused images are the usual places.";
    if least < GB {
        Check::problem(ID, message, fix)
    } else if least < 5 * GB {
        Check::note(ID, message, fix)
    } else {
        Check::ok(ID, message)
    }
}

fn open_to_others(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

fn modes(look: &Look<'_>) -> Check {
    const ID: &str = "folder.modes";
    let backups = look.dir.join(backup::FOLDER);
    let mut open = Vec::new();
    if open_to_others(&look.dir.join(render::ENV)) {
        open.push(render::ENV.to_owned());
    }
    if open_to_others(&backups) {
        open.push(backup::FOLDER.to_owned());
    }
    for (path, _) in backup_files(&backups) {
        if open_to_others(&path) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            open.push(format!("{}/{name}", backup::FOLDER));
        }
    }
    if open.is_empty() {
        return Check::ok(ID, "Only its owner can read .env and the backups.");
    }
    Check::problem(
        ID,
        format!(
            "Others on this machine can read secrets in: {}.",
            open.join(", ")
        ),
        format!(
            "cd {} && chmod go= {}",
            text::quoted(look.dir),
            open.join(" ")
        ),
    )
}

/// Each backup and when it was written.
fn backup_files(folder: &Path) -> Vec<(std::path::PathBuf, u64)> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|e| e.path().extension().is_some_and(|x| x == "tar"))
        .filter_map(|e| {
            let changed = e.metadata().ok()?.modified().ok()?;
            let seconds = changed.duration_since(UNIX_EPOCH).ok()?.as_secs();
            Some((e.path(), seconds))
        })
        .collect()
}

fn newest_backup(look: &Look<'_>) -> Check {
    const ID: &str = "folder.backup";
    let how = format!(
        "Keep a copy on another machine of what this makes: {}",
        look.command("backup", "")
    );
    if denied(&fs::read_dir(look.dir.join(backup::FOLDER))) {
        return Check::unknown(ID, "You may not look into backups/.", AS_OWNER);
    }
    let newest = backup_files(&look.dir.join(backup::FOLDER))
        .into_iter()
        .map(|(_, at)| at)
        .max();
    let Some(newest) = newest else {
        return Check::note(
            ID,
            "There is no backup in backups/. Backups made with --to elsewhere are not seen here.",
            how,
        );
    };
    let days = look.sources.clock.now().saturating_sub(newest) / 86_400;
    let message = format!(
        "The newest backup in backups/ is {days} day{} old.",
        if days == 1 { "" } else { "s" }
    );
    if days > 7 {
        Check::note(ID, message, how)
    } else {
        Check::ok(ID, message)
    }
}
