// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writes a [`Plan`]. Every file appears whole or not at all, and nothing is ever deleted.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use crate::plan::Plan;
use crate::{Error, Result, io_error};

/// The end of the name of a file that is being written.
pub(crate) const UNFINISHED: &str = ".harmony-deploy-tmp";

/// A user and group id.
type Owner = Option<(u32, u32)>;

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
    // Run with sudo, the files still belong to the person who owns the folder.
    let folder = fs::metadata(&plan.dir).map_err(|e| io_error("open", &plan.dir, &e))?;
    let _lock = lock(plan)?;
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

/// Keeps other runs out until the returned file is closed, and refuses when something is not as
/// it was when the plan was made.
fn lock(plan: &Plan) -> Result<File> {
    let folder = File::open(&plan.dir).map_err(|e| io_error("open", &plan.dir, &e))?;
    match folder.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(Error(format!(
                "Another harmony-deploy is writing to {}. Nothing was written. Run again when it \
                 is done.",
                plan.dir.display()
            )));
        }
        Err(TryLockError::Error(e)) => return Err(io_error("lock", &plan.dir, &e)),
    }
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
    Ok(folder)
}

/// Whether this process is root.
pub fn is_root() -> bool {
    fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

fn make_dirs(base: &Path, relative: &Path, mode: u32, owner: Owner) -> Result<()> {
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

fn give(path: &Path, owner: Owner) -> Result<()> {
    match owner {
        Some((uid, gid)) => {
            chown(path, Some(uid), Some(gid)).map_err(|e| io_error("set the owner of", path, &e))
        }
        None => Ok(()),
    }
}

/// Writes next to the file, then renames, so that a full disk or a crash leaves the old one.
fn write(path: &Path, text: &str, mode: u32, owner: Owner) -> Result<()> {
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
