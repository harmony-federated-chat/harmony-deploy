// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The backup file: a plain tar with the database, the data, the files of the folder and, at the
//! end, a manifest with a checksum of each. Without that end it is no backup.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, EntryType, Header};

use super::{Context, Progress};
use crate::answers::Storage;
use crate::{Error, Result, apply, io_error};

pub const DATABASE: &str = "database.dump";
pub const HARMONY: &str = "harmony.tar";
pub const POCKET_ID: &str = "pocket-id.tar";
const MANIFEST: &str = "manifest.toml";
/// The folder in the tar with the files of the stack's folder.
pub(crate) const FILES: &str = "files/";
const FORMAT: u32 = 1;
const PREFIX: &str = "harmony-backup-";
const UNFINISHED: &str = ".unfinished";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The version of harmony-deploy that made it.
    pub tool: String,
    /// UTC.
    pub made: String,
    pub domain: String,
    pub project: String,
    pub storage: Storage,
    /// The number of the last change to the database's layout that this server had made.
    pub schema: u64,
    /// The bytes the database takes on the disk.
    pub database_size: u64,
    pub harmony: Image,
    pub postgres: Image,
    pub pocket_id: Image,
    pub parts: Vec<Part>,
}

/// What a container ran.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Image {
    /// As in the compose file.
    pub name: String,
    /// The same with its digest, so that it is this very one; or its id, when it is from no
    /// registry.
    pub exact: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    /// The rights of a file of the stack's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

impl Manifest {
    pub(crate) fn part(&self, name: &str) -> u64 {
        self.parts
            .iter()
            .find(|p| p.name == name)
            .map_or(0, |p| p.size)
    }
}

/// Counts and hashes what goes through, and tells how far it is.
struct Meter<'a, T> {
    inner: T,
    hash: Sha256,
    size: u64,
    told: u64,
    about: u64,
    cx: &'a Context<'a>,
}

impl<'a, T> Meter<'a, T> {
    fn new(inner: T, about: u64, cx: &'a Context<'a>) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            size: 0,
            told: 0,
            about,
            cx,
        }
    }
    fn count(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        if self.size - self.told >= 8 * 1024 * 1024 {
            self.told = self.size;
            (self.cx.progress)(Progress::Bytes {
                done: self.size,
                about: self.about.max(self.size),
            });
            self.cx.check_cancel().map_err(|e| io::Error::other(e.0))?;
        }
        Ok(())
    }
    fn part(self, name: &str, mode: Option<u32>) -> Part {
        Part {
            mode,
            name: name.to_owned(),
            size: self.size,
            sha256: self
                .hash
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        }
    }
}

impl<T: Write> Write for Meter<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.count(&bytes[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Read> Read for Meter<'_, T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        self.count(&buffer[..n])?;
        Ok(n)
    }
}

/// A backup that is being written, under a name that says so. Dropping it removes it.
pub(crate) struct Writer {
    tar: Builder<File>,
    unfinished: PathBuf,
    path: PathBuf,
    owner: apply::Owner,
    parts: Vec<Part>,
    done: bool,
}

impl Writer {
    pub fn create(folder: &Path, stamp: &str, owner: apply::Owner) -> Result<Self> {
        let path = folder.join(format!("{PREFIX}{stamp}.tar"));
        let mut name = path.clone().into_os_string();
        name.push(UNFINISHED);
        let unfinished = PathBuf::from(name);
        if path.exists() {
            return Err(Error(format!(
                "{} is there already. Run again.",
                path.display()
            )));
        }
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(&unfinished)
            .map_err(|e| io_error("write", &unfinished, &e))?;
        // As long as it is locked, nobody takes it for a left-over.
        let _ = file.try_lock();
        Ok(Self {
            tar: Builder::new(file),
            unfinished,
            path,
            owner,
            parts: Vec::new(),
            done: false,
        })
    }

    fn header(size: u64) -> Header {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_mode(0o600);
        header.set_size(size);
        header
    }

    /// Something of unknown length: `fill` writes it.
    pub fn stream(
        &mut self,
        cx: &Context,
        name: &str,
        about: u64,
        fill: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        let failed = |e: io::Error| write_error(&self.path, &e);
        let mut header = Self::header(0);
        let entry = self.tar.append_writer(&mut header, name).map_err(failed)?;
        let mut meter = Meter::new(entry, about, cx);
        // Its error may be that of the disk.
        fill(&mut meter).map_err(|e| explain(&self.path, e))?;
        let Meter {
            inner,
            hash,
            size,
            told,
            about,
            cx,
        } = meter;
        inner.finish().map_err(failed)?;
        let meter = Meter {
            inner: (),
            hash,
            size,
            told,
            about,
            cx,
        };
        self.parts.push(meter.part(name, None));
        Ok(())
    }

    pub fn file(&mut self, cx: &Context, name: &str, text: &[u8], mode: u32) -> Result<()> {
        let mut header = Self::header(text.len() as u64);
        header.set_mode(mode);
        let mut meter = Meter::new(text, 0, cx);
        self.tar
            .append_data(&mut header, name, &mut meter)
            .map_err(|e| write_error(&self.path, &e))?;
        self.parts.push(meter.part(name, Some(mode)));
        Ok(())
    }

    /// Writes the manifest, reads everything back, and only then gives the file its name.
    pub fn finish(mut self, cx: &Context, mut manifest: Manifest) -> Result<Finished> {
        manifest.parts = std::mem::take(&mut self.parts);
        let text = toml::to_string(&manifest).map_err(|e| Error(e.to_string()))?;
        let failed = |e: &io::Error| write_error(&self.path, e);
        self.tar
            .append_data(
                &mut Self::header(text.len() as u64),
                MANIFEST,
                text.as_bytes(),
            )
            .and_then(|()| self.tar.finish())
            .and_then(|()| self.tar.get_ref().sync_all())
            .map_err(|e| failed(&e))?;
        check(cx, &self.unfinished)?;
        // A disk without owners, or of another machine, keeps it as it is: it is complete.
        let given = apply::give(&self.unfinished, self.owner);
        fs::rename(&self.unfinished, &self.path).map_err(|e| failed(&e))?;
        self.done = true;
        if let Some(folder) = self.path.parent() {
            let _ = File::open(folder).and_then(|f| f.sync_all());
        }
        Ok((self.path.clone(), manifest, given.err()))
    }
}

/// The path, the manifest, and why the file could not be given to its owner.
pub(crate) type Finished = (PathBuf, Manifest, Option<Error>);

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.unfinished);
        }
    }
}

fn write_error(path: &Path, e: &io::Error) -> Error {
    explain(
        path,
        Error(format!("Could not write {}: {e}", path.display())),
    )
}

fn explain(path: &Path, e: Error) -> Error {
    if e.0.contains("os error 28") {
        return Error(format!(
            "The disk with {} is full. No backup was made, and what was written is removed.\n\
             Make room, or choose another folder with --to.",
            path.parent().unwrap_or(path).display()
        ));
    }
    e
}

fn broken(path: &Path, why: &str) -> Error {
    Error(format!(
        "{} is not a complete backup: {why}. Nothing was changed.\nUse another one.",
        path.display()
    ))
}

fn open(path: &Path) -> Result<Archive<BufReader<File>>> {
    let file = File::open(path).map_err(|e| io_error("open", path, &e))?;
    Ok(Archive::new(BufReader::with_capacity(256 * 1024, file)))
}

/// Reads all of it and compares every checksum.
pub fn check(cx: &Context, path: &Path) -> Result<Manifest> {
    let about = fs::metadata(path).map_or(0, |m| m.len());
    let mut archive = open(path)?;
    let bad = |e: &io::Error| match cx.check_cancel() {
        Err(stopped) => stopped,
        Ok(()) => broken(path, &format!("it cannot be read to its end ({e})")),
    };
    let mut parts = Vec::new();
    let mut manifest = None;
    for entry in archive.entries().map_err(|e| bad(&e))? {
        let mut entry = entry.map_err(|e| bad(&e))?;
        let name = entry
            .path()
            .map_err(|e| bad(&e))?
            .to_string_lossy()
            .into_owned();
        if name == MANIFEST {
            manifest = Some(parse(path, entry)?);
            continue;
        }
        let mode = match name.starts_with(FILES) {
            true => Some(entry.header().mode().map_err(|e| bad(&e))?),
            false => None,
        };
        let mut meter = Meter::new(&mut entry, about, cx);
        io::copy(&mut meter, &mut io::sink()).map_err(|e| bad(&e))?;
        parts.push(meter.part(&name, mode));
    }
    let manifest = manifest.ok_or_else(|| broken(path, "its end is missing"))?;
    if let Some(p) = parts
        .iter()
        .chain(&manifest.parts)
        .find(|p| !parts.contains(p) || !manifest.parts.contains(p) || !is_known(&p.name))
    {
        return Err(broken(path, &format!("{} is damaged", p.name)));
    }
    if [DATABASE, HARMONY, POCKET_ID]
        .iter()
        .any(|n| manifest.part(n) == 0)
    {
        return Err(broken(path, "a part is missing"));
    }
    for (part, file, what) in NEEDED {
        if !holds(path, part, file)? {
            return Err(broken(path, &format!("{what} ({file}) is not in it")));
        }
    }
    Ok(manifest)
}

/// Without these a server would start, but as another one: Harmony makes a new key when there is
/// none, and Pocket ID an empty database.
const NEEDED: [(&str, &str, &str); 2] = [
    (HARMONY, "server-key.pem", "the server's key"),
    (POCKET_ID, "pocket-id.db", "Pocket ID's database"),
];

/// Whether the tar `part` in the backup has `file`, with something in it.
fn holds(path: &Path, part: &str, file: &str) -> Result<bool> {
    let bad = |e: io::Error| broken(path, &e.to_string());
    let mut archive = open(path)?;
    for entry in archive.entries_with_seek().map_err(bad)? {
        let entry = entry.map_err(bad)?;
        if entry.path().is_ok_and(|p| p == Path::new(part)) {
            let start = entry.raw_file_position();
            let window = Window {
                file: File::open(path).map_err(bad)?,
                start,
                at: 0,
                size: entry.size(),
            };
            for inner in Archive::new(window).entries_with_seek().map_err(bad)? {
                let inner = inner.map_err(bad)?;
                let name = inner.path().map_err(bad)?;
                if name.strip_prefix(".").unwrap_or(&name) == Path::new(file) && inner.size() > 0 {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// A part of a file as if it were one of its own.
struct Window {
    file: File,
    start: u64,
    at: u64,
    size: u64,
}

impl Read for Window {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        io::Seek::seek(&mut self.file, io::SeekFrom::Start(self.start + self.at))?;
        let left = self.size.saturating_sub(self.at);
        let n = (&mut self.file).take(left).read(buffer)?;
        self.at += n as u64;
        Ok(n)
    }
}

impl io::Seek for Window {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let to = match to {
            io::SeekFrom::Start(n) => Some(n),
            io::SeekFrom::Current(n) => self.at.checked_add_signed(n),
            io::SeekFrom::End(n) => self.size.checked_add_signed(n),
        };
        self.at = to.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.at)
    }
}

/// Whether we write such a name, and it stays inside the folder.
fn is_known(name: &str) -> bool {
    match name.strip_prefix(FILES) {
        Some(file) => {
            !file.is_empty()
                && Path::new(file)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
        }
        None => [DATABASE, HARMONY, POCKET_ID].contains(&name),
    }
}

fn parse(path: &Path, entry: impl Read) -> Result<Manifest> {
    #[derive(Deserialize)]
    struct Any {
        format: u32,
    }
    let mut text = String::new();
    entry
        .take(16 * 1024 * 1024)
        .read_to_string(&mut text)
        .map_err(|e| broken(path, &e.to_string()))?;
    let any: Any = toml::from_str(&text).map_err(|_| broken(path, "its manifest is damaged"))?;
    if any.format != FORMAT {
        return Err(Error(format!(
            "{} was made by a newer harmony-deploy. Nothing was changed.\n\
             Get the newest harmony-deploy and run again.",
            path.display()
        )));
    }
    toml::from_str(&text).map_err(|_| broken(path, "its manifest is damaged"))
}

/// Only the manifest, without reading the rest.
pub fn manifest(path: &Path) -> Result<Manifest> {
    let mut archive = open(path)?;
    let bad = |e: io::Error| broken(path, &e.to_string());
    for entry in archive.entries_with_seek().map_err(bad)? {
        let entry = entry.map_err(bad)?;
        if entry.path().is_ok_and(|p| p == Path::new(MANIFEST)) {
            return parse(path, entry);
        }
    }
    Err(broken(path, "its end is missing"))
}

/// Gives the reader of one part to `use_it`.
pub(crate) fn read_part(
    cx: &Context,
    path: &Path,
    name: &str,
    use_it: impl FnOnce(&mut (dyn Read + Send)) -> Result<()>,
) -> Result<()> {
    // The entry of a tar cannot go to another thread, so its place in the file is used.
    let mut archive = open(path)?;
    let bad = |e: io::Error| broken(path, &e.to_string());
    for entry in archive.entries_with_seek().map_err(bad)? {
        let entry = entry.map_err(bad)?;
        if entry.path().is_ok_and(|p| p == Path::new(name)) {
            let (at, size) = (entry.raw_file_position(), entry.size());
            let mut file = File::open(path).map_err(bad)?;
            io::Seek::seek(&mut file, io::SeekFrom::Start(at)).map_err(bad)?;
            let mut told = Telling {
                inner: file.take(size),
                done: 0,
                size,
                cx: *cx,
            };
            return use_it(&mut told);
        }
    }
    Err(broken(path, &format!("{name} is missing")))
}

/// One of the files of the stack's folder, if it is in the backup.
pub(crate) fn text(cx: &Context, path: &Path, file: &str) -> Result<Option<String>> {
    let name = format!("{FILES}{file}");
    if manifest(path)?.part(&name) == 0 {
        return Ok(None);
    }
    let mut text = String::new();
    read_part(cx, path, &name, |from| {
        from.read_to_string(&mut text)
            .map(drop)
            .map_err(|e| Error(e.to_string()))
    })?;
    Ok(Some(text))
}

struct Telling<'a> {
    inner: io::Take<File>,
    done: u64,
    size: u64,
    cx: Context<'a>,
}

impl Read for Telling<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        let step = 8 * 1024 * 1024;
        if (self.done + n as u64) / step > self.done / step {
            (self.cx.progress)(Progress::Bytes {
                done: self.done + n as u64,
                about: self.size,
            });
        }
        self.done += n as u64;
        Ok(n)
    }
}

/// Backups in `folder`, the newest first. The names say when, and only that.
fn named(folder: &Path, end: &str) -> Vec<PathBuf> {
    let mut all: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            let name = e.file_name();
            name.to_str()
                .and_then(|n| n.strip_prefix(PREFIX)?.strip_suffix(end))
                .is_some_and(|s| {
                    s.len() == 20 && s.ends_with('Z') && s.starts_with(|c: char| c.is_ascii_digit())
                })
        })
        .map(|e| e.path())
        .collect();
    all.sort();
    all.reverse();
    all
}

/// Removes this server's backups except `new` and the newest before it, `keep` in all. What we
/// cannot read or do not know stays. The second answer: what has a later date than `new`, because
/// the clock was wrong once. How old those are nobody knows, so they stay and do not count.
pub(crate) fn thin_out(
    new: &Path,
    of: &Manifest,
    keep: usize,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let ours = named(new.parent().unwrap_or(new), ".tar");
    let ours = ours.into_iter().filter(|p| {
        manifest(p).is_ok_and(|m| (&m.domain, &m.project) == (&of.domain, &of.project))
    });
    let is_later = |p: &PathBuf| p.file_name() > new.file_name();
    let (later, ours): (Vec<_>, Vec<_>) = ours.partition(is_later);
    let before = ours
        .into_iter()
        .filter(|p| p.file_name() != new.file_name());
    let mut removed = Vec::new();
    for path in before.skip(keep.saturating_sub(1)) {
        fs::remove_file(&path).map_err(|e| io_error("remove", &path, &e))?;
        removed.push(path);
    }
    Ok((removed, later))
}

/// Removes what a backup left that was killed. One that is still being written is locked.
pub(crate) fn remove_unfinished(folder: &Path) {
    for path in named(folder, &format!(".tar{UNFINISHED}")) {
        if File::open(&path).is_ok_and(|f| f.try_lock().is_ok()) {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_says_what_to_do() {
        let full = io::Error::from_raw_os_error(28);
        let text = write_error(Path::new("/backups/x.tar"), &full).0;
        assert!(
            text.contains("/backups is full") && text.contains("--to"),
            "{text}"
        );
    }

    #[test]
    fn names_stay_inside() {
        for good in ["files/.env", "files/config/caddy/run.sh", DATABASE] {
            assert!(is_known(good), "{good}");
        }
        for bad in [
            "files/",
            "files/../x",
            "files//etc/x",
            "x",
            "/etc/x",
            "files/a/../../x",
        ] {
            assert!(!is_known(bad), "{bad}");
        }
    }
}
