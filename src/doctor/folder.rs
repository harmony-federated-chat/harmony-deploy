// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The stack's folder.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use super::{Check, Look};
use crate::managed::Action;
use crate::ops::{backup, size};
use crate::plan::{Allow, plan};
use crate::render;

const GB: u64 = 1_000_000_000;

pub(super) fn checks(look: &Look<'_>) -> Vec<Check> {
    let data = data(look);
    let missing = data.status == super::Status::Problem;
    let mut all = Vec::new();
    // With the data gone, planning refuses, and says what `folder.data` says.
    if !missing {
        all.push(files(look));
    }
    all.extend([data, disk(look), modes(look), newest_backup(look)]);
    all
}

fn files(look: &Look<'_>) -> Check {
    const ID: &str = "folder.files";
    let init = format!(
        "harmony-deploy init --dir {} shows what it would change, and asks before it writes.",
        look.dir.display()
    );
    let plan = match plan(look.dir, &look.a, Allow::default()) {
        Ok(plan) => plan,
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
    let dirs = render::data_dirs(&look.a);
    let missing: Vec<_> = dirs
        .iter()
        .filter(|d| !look.dir.join(d).is_dir())
        .copied()
        .collect();
    if !missing.is_empty() {
        return Check::problem(
            ID,
            format!("Data folders are missing: {}.", missing.join(", ")),
            "Is a disk not mounted? If not, restore them from a backup. Do not make empty ones: \
             the server would be a new one.",
        );
    }
    if dirs.is_empty() {
        Check::ok(ID, "The data is in named volumes of the engine.")
    } else {
        Check::ok(ID, "The data folders are there.")
    }
}

fn disk(look: &Look<'_>) -> Check {
    const ID: &str = "folder.disk";
    let Some(free) = look.sources.host.free_space(look.dir) else {
        return Check::unknown(
            ID,
            "The free disk space cannot be read.",
            "Look with df -h.",
        );
    };
    let message = format!("{} are free where the folder is.", size(free));
    let fix = "Make room: old backups and unused images are the usual places.";
    if free < GB {
        Check::problem(ID, message, fix)
    } else if free < 5 * GB {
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
        format!("cd {} && chmod go= {}", look.dir.display(), open.join(" ")),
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
        "harmony-deploy backup --dir {}, and keep a copy on another machine.",
        look.dir.display()
    );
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
