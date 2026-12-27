// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writes a [`Plan`]. Every file appears whole or not at all, and nothing is ever deleted.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use crate::ops::unfinished::{self, Unfinished};
use crate::plan::Plan;
use crate::{Error, Result, io_error};

/// The end of the name of a file that is being written.
pub(crate) const UNFINISHED: &str = ".harmony-deploy-tmp";

/// A user and group id.
pub(crate) type Owner = Option<(u32, u32)>;

pub fn apply(plan: &Plan) -> Result<()> {
    if plan.new_folder {
        fs::create_dir_all(&plan.dir).map_err(|e| {
            if e.kind() == ErrorKind::PermissionDenied {
                Error(format!(
                    "You may not make {dir}. Make it once with sudo, then run again:\n  \
                     sudo install -d -o \"$(id -un)\" -g \"$(id -gn)\" {dir}",
                    dir = plan.dir.display()
                ))
            } else {
                io_error("make", &plan.dir, &e)
            }
        })?;
    }
    let _lock = lock_folder(&plan.dir)?;
    if let Some(u) = Unfinished::find(&plan.dir)?.filter(|u| !u.only_start()) {
        return Err(u.error(&plan.dir));
    }
    write_files(plan)
}

/// For whoever holds the folder's lock.
pub(crate) fn write_files(plan: &Plan) -> Result<()> {
    check_unchanged(plan)?;
    let folder = fs::metadata(&plan.dir).map_err(|e| io_error("open", &plan.dir, &e))?;
    // Run with sudo, the files still belong to the person who owns the folder.
    let owner = is_root().then(|| (folder.uid(), folder.gid()));

    // `.env` comes first: with it the folder is ours. Then the data folders, so that they are
    // there once there is a compose.yaml.
    let (secret, plain): (Vec<_>, Vec<_>) = plan
        .files
        .iter()
        .filter(|f| plan.is_written(f))
        .partition(|f| f.secret);
    for file in secret {
        write(&plan.dir.join(file.target()), &file.text, 0o600, owner)?;
    }
    for dir in &plan.new_dirs {
        // The containers give their own folder to their own user when they start.
        make_dirs(&plan.dir, Path::new(dir), 0o700, owner)?;
    }
    for file in plain {
        if let Some(parent) = Path::new(file.path).parent() {
            make_dirs(&plan.dir, parent, 0o755, owner)?;
        }
        write(&plan.dir.join(file.target()), &file.text, 0o644, owner)?;
    }
    Ok(())
}

/// Keeps other runs out until the returned file is closed.
pub(crate) fn lock_folder(dir: &Path) -> Result<File> {
    let folder = File::open(dir).map_err(|e| io_error("open", dir, &e))?;
    match folder.try_lock() {
        Ok(()) => Ok(folder),
        Err(TryLockError::WouldBlock) => Err(Error(format!(
            "Another harmony-deploy is writing to {}. Nothing was written. Run again when it is \
             done.",
            dir.display()
        ))),
        Err(TryLockError::Error(e)) => Err(io_error("lock", dir, &e)),
    }
}

/// Refuses when something is not as it was when the plan was made.
fn check_unchanged(plan: &Plan) -> Result<()> {
    for file in &plan.files {
        let path = plan.dir.join(file.path);
        let now = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(io_error("read", &path, &e)),
        };
        if now != file.before {
            return Err(Error(format!(
                "{} was changed in the meantime. Nothing was written. Run again.",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Run with sudo, what is made still belongs to the person who owns the folder.
pub(crate) fn owner_of(folder: &fs::Metadata) -> Owner {
    is_root().then(|| (folder.uid(), folder.gid()))
}

/// For a command line.
pub(crate) fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:@+,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text;
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Whether this process is root.
pub fn is_root() -> bool {
    fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

pub(crate) fn make_dirs(base: &Path, relative: &Path, mode: u32, owner: Owner) -> Result<()> {
    let mut path = base.to_owned();
    for part in relative.components() {
        path.push(part);
        match DirBuilder::new().mode(mode).create(&path) {
            Ok(()) => {
                fs::set_permissions(&path, Permissions::from_mode(mode))
                    .map_err(|e| io_error("set the mode of", &path, &e))?;
                give(&path, owner)?;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_error("make", &path, &e)),
        }
    }
    Ok(())
}

pub(crate) fn give(path: &Path, owner: Owner) -> Result<()> {
    match owner {
        Some((uid, gid)) => {
            chown(path, Some(uid), Some(gid)).map_err(|e| io_error("set the owner of", path, &e))
        }
        None => Ok(()),
    }
}

/// Writes a text for the administrator into the stack's folder.
pub(crate) fn write_note(dir: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let folder = fs::metadata(dir).map_err(|e| io_error("open", dir, &e))?;
    let owner = is_root().then(|| (folder.uid(), folder.gid()));
    let path = dir.join(name);
    write(&path, text, 0o644, owner)?;
    Ok(path)
}

/// Writes next to the file, then renames, so that a full disk or a crash leaves the old one.
pub(crate) fn write(path: &Path, text: &str, mode: u32, owner: Owner) -> Result<()> {
    unfinished::step()?;
    // A link stays a link: the file it points to is the one to replace.
    let real = path.is_symlink().then(|| fs::canonicalize(path));
    let real = real
        .transpose()
        .map_err(|e| io_error("follow the link", path, &e))?;
    let path = real.as_deref().unwrap_or(path);
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(UNFINISHED);
    let tmp: PathBuf = path.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    written.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_error("write", path, &e)
    })?;
    give(&tmp, owner)?;
    fs::rename(&tmp, path).map_err(|e| io_error("write", path, &e))
}
