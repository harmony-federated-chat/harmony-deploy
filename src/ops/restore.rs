// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Brings a server back from a backup. Everything is unpacked next to what is there and tried
//! out first; only then the two change places. What was there is moved aside, never deleted.

use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::archive::{self, Image, Manifest};
use super::engine::{Container, Engine, Temporary, mount};
use super::{Context, STACK_DIRS, Service, Stack, backup, size, stack_files, stamp};
use crate::answers::{self, Storage};
use crate::{Error, Result, apply, env_file, io_error, managed, net, render};

/// The data, with the part of the backup it is in (the database is loaded).
const STORES: [(&str, Option<&str>); 3] = [
    ("postgres", None),
    ("harmony", Some(archive::HARMONY)),
    ("pocket-id", Some(archive::POCKET_ID)),
];

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Start the server afterwards. One that was running is started in any case.
    pub up: bool,
    /// Another image for Harmony than the backup's.
    pub image: Option<String>,
}

/// A checked backup and the place it goes to. Nothing has been changed yet.
pub struct Prepared {
    pub file: PathBuf,
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// What is there now. Ask before [`run`].
    pub present: Option<Present>,
}

pub struct Present {
    /// The server that would be replaced.
    pub domain: String,
    pub running: bool,
}

pub struct Restored {
    /// Where the data and files are that were there before.
    pub aside: Vec<String>,
    /// The file that says how to go back to them.
    pub how_to_go_back: Option<PathBuf>,
    /// The commands that remove them for good.
    pub remove: Vec<String>,
    pub started: bool,
    /// The commands that start the server.
    pub start: String,
    pub notes: Vec<String>,
}

/// Checks the backup and the folder. Changes nothing.
pub fn prepare(cx: &Context, file: &Path, dir: &Path) -> Result<Prepared> {
    cx.step("Checking the backup");
    let manifest = archive::check(cx, file)?;
    let stack = Stack::find(dir)?;
    if stack.is_none() {
        let taken = [render::ENV, render::COMPOSE, answers::FILE, "data"]
            .iter()
            .chain(&STACK_DIRS)
            .find(|n| dir.join(n).symlink_metadata().is_ok());
        if let Some(taken) = taken {
            return Err(Error(format!(
                "{} already has something called {taken}, and is no complete Harmony server. \
                 Nothing was changed.\n\
                 Choose an empty folder with --dir, or move what is there to another place.",
                dir.display()
            )));
        }
    }
    let engine = Engine::with_project(cx, &manifest.project)?;
    let containers = containers(&engine, &manifest, stack.as_ref())?;
    if let Some(other) = containers.iter().find(|c| !c.is_from(dir)) {
        return Err(Error(format!(
            "There is already a stack called {0}, from {1}. Nothing was changed.\n\
             If that is the server you want to replace, restore into its folder (--dir). If you \
             moved the folder, remove the old containers first: {2} compose -p {0} down",
            manifest.project,
            other.folder,
            engine.name()
        )));
    }
    let mut has_data = false;
    for (store, _) in STORES {
        let place = place(&manifest, dir, store);
        has_data |= exists(&engine, &place)?;
        if manifest.storage == Storage::Bind && net::is_mount(Path::new(&place)) {
            return Err(Error(format!(
                "{place} is a disk of its own, so its data cannot be moved aside. Nothing was \
                 changed.\nRestore into an empty folder with --dir."
            )));
        }
    }
    let present = (stack.is_some() || has_data).then(|| Present {
        domain: stack.map_or_else(|| manifest.domain.clone(), |s| s.domain),
        running: containers.iter().any(|c| c.running),
    });
    Ok(Prepared {
        file: file.to_owned(),
        dir: dir.to_owned(),
        manifest,
        present,
    })
}

/// The containers of the backup's project, and of the one that is in the folder now.
fn containers(engine: &Engine, m: &Manifest, there: Option<&Stack>) -> Result<Vec<Container>> {
    let mut all = engine.containers(&m.project)?;
    if let Some(stack) = there.filter(|s| s.project != m.project) {
        all.extend(engine.containers(&stack.project)?);
    }
    Ok(all)
}

/// The folder or the volume of `store`.
fn place(m: &Manifest, dir: &Path, store: &str) -> String {
    match m.storage {
        Storage::Bind => {
            let path = dir.join("data").join(store);
            // Behind a link, it is the folder itself that is moved, on its own disk.
            fs::canonicalize(&path)
                .unwrap_or(path)
                .display()
                .to_string()
        }
        Storage::Volumes => format!("{}_{store}-data", m.project),
    }
}

fn exists(engine: &Engine, place: &str) -> Result<bool> {
    if place.starts_with('/') {
        Ok(Path::new(place).symlink_metadata().is_ok())
    } else {
        engine.has_volume(place)
    }
}

/// Puts the backup in place. When this fails, what was there is as it was, and runs if it ran.
pub fn run(cx: &Context, prepared: &Prepared, options: &Options) -> Result<Restored> {
    let dir = &prepared.dir;
    fs::create_dir_all(dir).map_err(|e| {
        Error(format!(
            "Could not make {0}: {e}\nMake it once with sudo, then run again:\n  \
             sudo install -d -o \"$(id -un)\" -g \"$(id -gn)\" {0}",
            dir.display()
        ))
    })?;
    let _lock = apply::lock_folder(dir)?;
    run_held(cx, prepared, options)
}

/// For whoever holds the folder's lock.
pub(crate) fn run_held(cx: &Context, prepared: &Prepared, options: &Options) -> Result<Restored> {
    let mut job = Job::new(cx, prepared)?;
    let staged = job.stage(options);
    let result = staged
        .and_then(|()| cx.check_cancel())
        .and_then(|()| job.swap());
    if let Err(e) = result {
        job.clean_up();
        // Only when it is empty.
        let _ = fs::remove_dir(prepared.dir.join("data"));
        let there = if prepared.present.is_some() {
            "The server that was here is as it was."
        } else {
            "Nothing was restored."
        };
        return Err(Error(format!("{e}\n{there}")));
    }
    job.clean_up();
    job.finish(options)
}

struct Job<'a> {
    cx: &'a Context<'a>,
    engine: Engine<'a>,
    p: &'a Prepared,
    stamp: String,
    owner: apply::Owner,
    /// The new files, until they are in place.
    files: PathBuf,
    /// Folders or volumes we made for the new data.
    stages: Vec<String>,
    /// PostgreSQL's image, which also has the tools for our scripts.
    tools: String,
    domain: String,
    password: String,
    aside: Vec<String>,
    notes: Vec<String>,
}

impl<'a> Job<'a> {
    fn new(cx: &'a Context<'a>, p: &'a Prepared) -> Result<Self> {
        let folder = fs::metadata(&p.dir).map_err(|e| io_error("open", &p.dir, &e))?;
        let stamp = stamp();
        Ok(Self {
            cx,
            engine: Engine::with_project(cx, &p.manifest.project)?,
            p,
            owner: apply::is_root().then(|| (folder.uid(), folder.gid())),
            files: p.dir.join(format!(".harmony-restore-{stamp}")),
            stamp,
            stages: Vec::new(),
            tools: String::new(),
            domain: String::new(),
            password: String::new(),
            aside: Vec::new(),
            notes: Vec::new(),
        })
    }

    fn real(&self, store: &str) -> String {
        place(&self.p.manifest, &self.p.dir, store)
    }

    fn stage_of(&self, store: &str) -> String {
        format!("{}.new-{}", self.real(store), self.stamp)
    }

    /// Unpacks everything next to what is there, and starts it once without a network.
    fn stage(&mut self, options: &Options) -> Result<()> {
        let m = &self.p.manifest;
        self.cx.step("Getting the images");
        self.tools = self.image(&m.postgres)?;
        let harmony = match &options.image {
            Some(name) => {
                fetch(&self.engine, name)?;
                super::upgrade::pinned(&self.engine, name)?
            }
            None => self.image(&m.harmony)?,
        };
        let pocket_id = self.image(&m.pocket_id)?;
        self.unpack_files(&harmony)?;

        self.cx.step("Unpacking the data");
        for (store, _) in STORES {
            let stage = self.stage_of(store);
            self.make(&stage, store)?;
            self.stages.push(stage);
        }
        self.check_space()?;
        for (store, part) in STORES {
            let Some(part) = part else { continue };
            let to = [mount(&self.stage_of(store), "/to", false)];
            let script = "exec tar -C \"$1\" --numeric-owner -xf -";
            archive::read_part(self.cx, &self.p.file, part, |tar| {
                self.engine
                    .script(&self.tools, &to, script, &["/to"])
                    .on(&self.engine)
                    .run(tar, &mut std::io::sink())
                    .map(drop)
            })?;
        }
        self.cx.step("Loading the database");
        let postgres = self.start_postgres()?;
        archive::read_part(self.cx, &self.p.file, archive::DATABASE, |dump| {
            self.engine
                .call(&[
                    "exec",
                    "-i",
                    &postgres.name,
                    "pg_restore",
                    "-U",
                    "harmony",
                    "-d",
                    "harmony",
                    "--exit-on-error",
                    "--single-transaction",
                ])
                .no_limit()
                .run(dump, &mut std::io::sink())
                .map(drop)
        })?;
        self.cx.step("Trying it out, without a network");
        self.try_harmony(&harmony, &postgres)?;
        // A copy of a running Pocket ID says for half a minute that another one is running.
        let begin = Instant::now();
        while let Err(e) = self.try_pocket_id(&pocket_id) {
            let lock = e.0.contains("one instance of Pocket ID running");
            if !lock || begin.elapsed() > Duration::from_secs(120) {
                return Err(e);
            }
            std::thread::sleep(Duration::from_secs(3));
            self.cx.check_cancel()?;
        }
        // It writes everything down before it ends.
        self.engine.ask(&["stop", "-t", "120", &postgres.name])?;
        Ok(())
    }

    /// The very image of the backup, or as close as it gets.
    fn image(&mut self, image: &Image) -> Result<String> {
        if self.engine.has_image(&image.exact) {
            return Ok(if image.exact.starts_with("sha256:") {
                // The name reads better, as long as it is the same.
                let id = |name: &str| {
                    self.engine
                        .ask(&["image", "inspect", "-f", "{{.Id}}", name])
                };
                match (id(&image.name), id(&image.exact)) {
                    (Ok(a), Ok(b)) if a == b => image.name.clone(),
                    _ => image.exact.clone(),
                }
            } else {
                image.exact.clone()
            });
        }
        if image.exact.starts_with("sha256:") {
            fetch(&self.engine, &image.name)?;
            self.notes.push(format!(
                "The backup is from an image that is on no registry. {} is used, which may be \
                 another version.",
                image.name
            ));
            return Ok(image.name.clone());
        }
        self.engine.pull(&image.exact)?;
        Ok(image.exact.clone())
    }

    fn unpack_files(&mut self, harmony: &str) -> Result<()> {
        apply::make_dirs(
            &self.p.dir,
            Path::new(self.files.file_name().unwrap_or_default()),
            0o700,
            self.owner,
        )?;
        for part in &self.p.manifest.parts {
            let Some(name) = part.name.strip_prefix(archive::FILES) else {
                continue;
            };
            let mut text = Vec::new();
            archive::read_part(self.cx, &self.p.file, &part.name, |from| {
                from.read_to_end(&mut text)
                    .map(drop)
                    .map_err(|e| Error(e.to_string()))
            })?;
            if name == render::ENV {
                text = self
                    .read_env(&String::from_utf8_lossy(&text), harmony)
                    .into_bytes();
            } else if name == answers::FILE {
                text = set_answer(&String::from_utf8_lossy(&text), "image", harmony).into_bytes();
            }
            let path = self.files.join(name);
            if let Some(folder) = Path::new(name).parent() {
                apply::make_dirs(&self.files, folder, 0o755, self.owner)?;
            }
            // Any .env file may hold secrets.
            let mode = if name.ends_with(".env") { 0o600 } else { 0o644 };
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&path)
                .and_then(|mut f| f.write_all(&text).and_then(|()| f.sync_all()))
                .map_err(|e| io_error("write", &path, &e))?;
            apply::give(&path, self.owner)?;
        }
        Ok(())
    }

    /// Takes what we need from `.env`, and fits it to this place.
    fn read_env(&mut self, text: &str, harmony: &str) -> String {
        let env = env_file::parse(text);
        let get = |key: &str| env.get(key).cloned().unwrap_or_default();
        self.password = get("POSTGRES_PASSWORD");
        self.domain = get("HARMONY_DOMAIN");
        self.engine.hide(
            [
                "POSTGRES_PASSWORD",
                "POCKET_ID_ENCRYPTION_KEY",
                "POCKET_ID_API_KEY",
                "TURN_SECRET",
            ]
            .map(get)
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect(),
        );
        let mut text = set_env(text, "HARMONY_IMAGE", harmony);
        let here = self.p.dir.display().to_string();
        if env.get(render::STACK_DIR).is_some_and(|d| *d != here) {
            text = set_env(&text, render::STACK_DIR, &here);
            self.notes.push(format!("STACK_DIR in .env is now {here}."));
        }
        text
    }

    /// Makes a folder or a volume for data.
    fn make(&self, place: &str, store: &str) -> Result<()> {
        if place.starts_with('/') {
            let path = Path::new(place);
            let missing = path.parent().is_some_and(|p| !p.exists());
            if missing {
                apply::make_dirs(&self.p.dir, Path::new("data"), 0o700, self.owner)?;
            }
            let folder = path.parent().unwrap_or(path);
            let name = Path::new(path.file_name().unwrap_or_default());
            return apply::make_dirs(folder, name, 0o700, self.owner);
        }
        let mut args = vec!["volume".to_owned(), "create".to_owned()];
        if place == self.real(store) {
            // As compose would have made it.
            for (key, value) in [
                ("project", self.p.manifest.project.clone()),
                ("volume", format!("{store}-data")),
            ] {
                args.push(format!("--label=com.docker.compose.{key}={value}"));
            }
        }
        args.push(place.to_owned());
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        self.engine.ask(&args).map(drop)
    }

    fn check_space(&self) -> Result<()> {
        let m = &self.p.manifest;
        let at = [mount(&self.stage_of("postgres"), "/to", true)];
        let script = "df --output=avail -B1 \"$1\" | tail -1";
        let answer = self
            .engine
            .script(&self.tools, &at, script, &["/to"])
            .on(&self.engine)
            .output()?;
        // PostgreSQL's log of changes comes on top while it is loaded.
        let log = (m.database_size / 2).clamp(100_000_000, 1_500_000_000);
        let once = m.database_size + m.part(archive::HARMONY) + m.part(archive::POCKET_ID);
        let times = match m.storage {
            Storage::Bind => 1,
            // Volumes cannot be renamed, only copied: the new one, and the old one aside.
            Storage::Volumes => 3,
        };
        let needed = once * times + log;
        match answer.trim().parse::<u64>() {
            Ok(free) if free < needed => Err(Error(format!(
                "Restoring needs about {} of space, and there is {}. Make room first.",
                size(needed),
                size(free)
            ))),
            _ => Ok(()),
        }
    }

    fn start_postgres(&self) -> Result<Temporary> {
        let postgres = self.engine.temporary();
        let data = mount(
            &self.stage_of("postgres"),
            "/var/lib/postgresql/data",
            false,
        );
        self.engine
            .call(&[
                "run",
                "-d",
                "--log-driver",
                self.engine.log_driver(),
                "--name",
                &postgres.name,
                "--network",
                "none",
                "--security-opt",
                "label=disable",
                &data,
                "-e",
                "POSTGRES_USER=harmony",
                "-e",
                "POSTGRES_DB=harmony",
                "-e",
                "POSTGRES_PASSWORD",
                &self.tools,
            ])
            .env("POSTGRES_PASSWORD", &self.password)
            .output()?;
        // Over TCP: while it makes the database, it only listens on its socket.
        let ready = [
            "pg_isready",
            "-h",
            "127.0.0.1",
            "-U",
            "harmony",
            "-d",
            "harmony",
        ];
        self.wait(&postgres.name, &ready, "The database did not start.")?;
        Ok(postgres)
    }

    /// Harmony with the restored key and database. It makes its changes to the database, if it
    /// is newer; an older one refuses.
    fn try_harmony(&self, image: &str, postgres: &Temporary) -> Result<()> {
        let trial = self.engine.temporary();
        let data = mount(&self.stage_of("harmony"), backup::HARMONY_DATA, false);
        let run = "chown -R harmony:harmony /var/lib/harmony && exec setpriv --reuid=harmony \
                   --regid=harmony --init-groups --no-new-privs harmony-server";
        self.engine
            .call(&[
                "run",
                "-d",
                "--log-driver",
                self.engine.log_driver(),
                "--name",
                &trial.name,
                "--network",
                &format!("container:{}", postgres.name),
                "--user",
                "0:0",
                "--security-opt",
                "label=disable",
                &data,
                "-e",
                "HARMONY_DOMAIN",
                "-e",
                "HARMONY_PUBLIC_URL",
                "-e",
                "HARMONY_DATABASE_URL",
                "-e",
                "HARMONY_VOICE=false",
                "-e",
                "HARMONY_LISTEN=127.0.0.1:8080",
                "--entrypoint",
                "sh",
                image,
                "-c",
                run,
            ])
            .env("HARMONY_DOMAIN", &self.domain)
            .env("HARMONY_PUBLIC_URL", &format!("https://{}", self.domain))
            .env(
                "HARMONY_DATABASE_URL",
                &format!(
                    "postgres://harmony:{}@127.0.0.1:5432/harmony",
                    self.password
                ),
            )
            .output()?;
        self.wait(
            &trial.name,
            &READY,
            "Harmony did not start with the restored data.",
        )
        .map_err(|e| {
            if !is_newer_database(&e.0) {
                return e;
            }
            Error(format!(
                "The backup is from a newer version of Harmony than {image}, which cannot read \
                     its database.\nGive that version, or a later one, with --image."
            ))
        })
    }

    fn try_pocket_id(&self, image: &str) -> Result<()> {
        let env = env_file::parse(
            &fs::read_to_string(self.files.join(render::ENV))
                .map_err(|e| io_error("read", &self.files, &e))?,
        );
        let trial = self.engine.temporary();
        let data = mount(&self.stage_of("pocket-id"), backup::POCKET_ID_DATA, false);
        let get = |key: &str| env.get(key).map_or("", String::as_str);
        self.engine
            .call(&[
                "run",
                "-d",
                "--log-driver",
                self.engine.log_driver(),
                "--name",
                &trial.name,
                "--network",
                "none",
                "--security-opt",
                "label=disable",
                &data,
                "-e",
                "APP_URL",
                "-e",
                "ENCRYPTION_KEY",
                "-e",
                "ANALYTICS_DISABLED=true",
                image,
            ])
            .env("APP_URL", &format!("https://{}", get("AUTH_HOST")))
            .env("ENCRYPTION_KEY", get("POCKET_ID_ENCRYPTION_KEY"))
            .output()?;
        self.wait(
            &trial.name,
            &["/app/pocket-id", "healthcheck"],
            "Pocket ID did not start with the restored data.",
        )?;
        self.engine
            .ask(&["stop", "-t", "30", &trial.name])
            .map(drop)
    }

    fn wait(&self, container: &str, question: &[&str], failed: &str) -> Result<()> {
        wait(self.cx, &self.engine, container, question, failed)
    }

    /// Puts the new in the place of the old. From here on Ctrl-C does not count: it ends well,
    /// or everything goes back.
    fn swap(&mut self) -> Result<()> {
        let engine = self.engine.to_the_end();
        let there = Stack::find(&self.p.dir)?;
        let was_running = self.p.present.as_ref().is_some_and(|p| p.running);
        let containers = containers(&engine, &self.p.manifest, there.as_ref())?;
        if !containers.is_empty() {
            self.cx.step("Stopping the server");
        }
        let mut moved = Vec::new();
        let result = down(&engine, &self.p.dir, &containers).and_then(|()| {
            self.cx.step("Putting the restored data in place");
            self.move_all(&engine, &mut moved)
        });
        let Err(e) = result else { return Ok(()) };
        self.cx.step("That failed. Putting everything back");
        let mut left = Vec::new();
        for (from, to) in moved.iter().rev() {
            if from.starts_with('/') {
                if let Err(e) = fs::rename(to, from) {
                    left.push(format!("  mv {to} {from}   ({e})"));
                }
            } else if let Err(e) = self.copy_volume(&engine, to, from) {
                left.push(format!(
                    "  the volume {to} has what belongs into {from}   ({e})"
                ));
            }
        }
        if !left.is_empty() {
            return Err(Error(format!(
                "{e}\nNot everything could be put back. Do this yourself, then start the server:\n{}",
                left.join("\n")
            )));
        }
        // Empty again, or it stays.
        let _ = fs::remove_dir(self.p.dir.join(format!("before-restore-{}", self.stamp)));
        self.aside.clear();
        if was_running {
            start(&engine, &self.p.dir)?;
        }
        Err(e)
    }

    /// Notes in `moved` what has to go back after an error, as (where it was, where it is).
    fn move_all(&mut self, engine: &Engine, moved: &mut Vec<(String, String)>) -> Result<()> {
        let dir = &self.p.dir;
        let old = format!("before-restore-{}", self.stamp);
        let mut rename = |from: &Path, to: &Path| {
            fs::rename(from, to).map_err(|e| {
                Error(format!(
                    "Could not move {} to {}: {e}\nRun harmony-deploy as the owner of the folder, \
                     or with sudo.",
                    from.display(),
                    to.display()
                ))
            })?;
            moved.push((from.display().to_string(), to.display().to_string()));
            Ok::<_, Error>(())
        };
        // The files, whole folders at once.
        let mut names: Vec<PathBuf> = Vec::new();
        for file in stack_files(dir)? {
            let top = PathBuf::from(
                file.components()
                    .next()
                    .map_or(file.as_os_str(), |c| c.as_os_str()),
            );
            if !names.contains(&top) {
                names.push(top);
            }
        }
        if !names.is_empty() {
            apply::make_dirs(dir, Path::new(&old), 0o700, self.owner)?;
            self.aside.push(dir.join(&old).display().to_string());
        }
        for name in &names {
            rename(&dir.join(name), &dir.join(&old).join(name))?;
        }
        for entry in fs::read_dir(&self.files).map_err(|e| io_error("read", &self.files, &e))? {
            let entry = entry.map_err(|e| io_error("read", &self.files, &e))?;
            rename(&entry.path(), &dir.join(entry.file_name()))?;
        }
        let bind = self.p.manifest.storage == Storage::Bind;
        if bind {
            for (store, _) in STORES {
                let (real, stage) = (self.real(store), self.stage_of(store));
                let aside = format!("{real}.before-{}", self.stamp);
                if Path::new(&real).exists() {
                    rename(Path::new(&real), Path::new(&aside))?;
                    self.aside.push(aside);
                }
                rename(Path::new(&stage), Path::new(&real))?;
            }
            let compose = fs::read_to_string(dir.join(render::COMPOSE)).unwrap_or_default();
            for store in ["data/caddy", "data/coturn"] {
                if compose.contains(&format!("/{store}\n")) {
                    apply::make_dirs(dir, Path::new(store), 0o700, self.owner)?;
                }
            }
            return Ok(());
        }
        let mut copies = Vec::new();
        for (store, _) in STORES {
            let real = self.real(store);
            if engine.has_volume(&real)? {
                let aside = format!("{real}-before-{}", self.stamp);
                self.make(&aside, store)?;
                self.aside.push(aside.clone());
                self.copy_volume(engine, &real, &aside)?;
                copies.push((real, aside));
            } else {
                self.make(&real, store)?;
            }
        }
        // All of the old is safe: now the new.
        moved.extend(copies);
        for (store, _) in STORES {
            self.copy_volume(engine, &self.stage_of(store), &self.real(store))?;
        }
        Ok(())
    }

    /// Makes `to` the same as `from`.
    fn copy_volume(&self, engine: &Engine, from: &str, to: &str) -> Result<()> {
        let mounts = [mount(from, "/from", true), mount(to, "/to", false)];
        let script = "set -e; find \"$2\" -mindepth 1 -delete; cp -a \"$1/.\" \"$2/\"; sync";
        engine
            .script(&self.tools, &mounts, script, &["/from", "/to"])
            .on(engine)
            .output()
            .map(drop)
    }

    /// Removes what only we made and nobody needs.
    fn clean_up(&mut self) {
        let engine = self.engine.to_the_end();
        for stage in std::mem::take(&mut self.stages) {
            if !stage.starts_with('/') {
                let _ = engine.ask(&["volume", "rm", &stage]);
            } else if Path::new(&stage).exists() {
                // The files belong to the users of the containers.
                let at = [mount(&stage, "/stage", false)];
                let _ = engine
                    .script(
                        &self.tools,
                        &at,
                        "find \"$1\" -mindepth 1 -delete",
                        &["/stage"],
                    )
                    .on(&engine)
                    .output();
                let _ = fs::remove_dir(&stage);
            }
        }
        let _ = fs::remove_dir_all(&self.files);
    }

    fn finish(self, options: &Options) -> Result<Restored> {
        let dir = &self.p.dir;
        let engine = self.engine.to_the_end();
        let was_running = self.p.present.as_ref().is_some_and(|p| p.running);
        let how_to_go_back = (!self.aside.is_empty())
            .then(|| self.how_to_go_back(&engine))
            .transpose()?;
        let mut restored = Restored {
            remove: self
                .aside
                .iter()
                .map(
                    |a| match (a.starts_with('/'), engine.is_podman() && !apply::is_root()) {
                        (false, _) => format!("{} volume rm {a}", engine.name()),
                        (true, true) => format!("podman unshare rm -rf {a}"),
                        (true, false) => format!("sudo rm -rf {a}"),
                    },
                )
                .collect(),
            aside: self.aside,
            how_to_go_back,
            started: false,
            start: format!("  cd {}\n  {} compose up -d", dir.display(), engine.name()),
            notes: self.notes,
        };
        if options.up || was_running {
            self.cx.step("Starting the server");
            let cx = self.cx.to_the_end();
            let up = start(&engine, dir).and_then(|()| wait_until_ready(&cx, &engine, dir));
            up.map_err(|e| {
                let back = restored.how_to_go_back.as_ref().map_or(String::new(), |f| {
                    format!(
                        "\nTo go back to what was there before, see {}.",
                        f.display()
                    )
                });
                Error(format!(
                    "The backup is restored in {}, but the server did not start.\n{e}\n\
                     When that is solved, start it with:\n{}{back}",
                    dir.display(),
                    restored.start
                ))
            })?;
            restored.started = true;
        }
        Ok(restored)
    }

    /// Writes down what was moved where.
    fn how_to_go_back(&self, engine: &Engine) -> Result<PathBuf> {
        let (dir, e) = (self.p.dir.display(), engine.name());
        let mut text = format!(
            "What was in {dir} before a backup was restored over it. Nothing was deleted.\n\
             To go back to it:\n\n  cd {dir}\n  {e} compose down\n"
        );
        let mut put = |line: String| {
            let _ = writeln!(text, "  {line}");
        };
        let sudo = if !engine.is_podman() && !apply::is_root() {
            "sudo "
        } else {
            ""
        };
        let mut folder = self.p.dir.join(format!("before-restore-{}", self.stamp));
        for aside in &self.aside {
            if let Some(real) = aside.strip_suffix(&format!(".before-{}", self.stamp)) {
                put(format!("{sudo}mv {real} {real}.restored-{}", self.stamp));
                put(format!("{sudo}mv {aside} {real}"));
            } else if let Some(real) = aside.strip_suffix(&format!("-before-{}", self.stamp)) {
                put(format!(
                    "{e} run --rm -v {aside}:/from:ro -v {real}:/to --entrypoint sh {} -c \
                     'find /to -mindepth 1 -delete; cp -a /from/. /to/'",
                    self.tools
                ));
            } else {
                put(format!(
                    "mkdir restored-{0} && mv .env *.yaml *.toml config restored-{0}/",
                    self.stamp
                ));
                put(format!("cp -a {aside}/. ."));
                folder = PathBuf::from(aside);
            }
        }
        put(format!("{e} compose up -d"));
        apply::make_dirs(
            &self.p.dir,
            Path::new(folder.file_name().unwrap_or_default()),
            0o700,
            self.owner,
        )?;
        let path = folder.join("HOW-TO-GO-BACK.txt");
        fs::write(&path, text).map_err(|e| io_error("write", &path, &e))?;
        apply::give(&path, self.owner)?;
        Ok(path)
    }
}

/// Makes sure an image is on this machine.
pub(crate) fn fetch(engine: &Engine, image: &str) -> Result<()> {
    if engine.has_image(image) {
        return Ok(());
    }
    engine.pull(image)
}

/// `/readyz` answers when the changes to the database are made and it can be read.
pub(crate) const READY: [&str; 3] = [
    "bash",
    "-c",
    r#"exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n' >&3 && read -r a b c <&3 && [ "$b" = 200 ]"#,
];

/// What sqlx says when the database has changes this version does not know.
pub(crate) fn is_newer_database(text: &str) -> bool {
    text.contains("previously applied but is missing")
}

/// Waits until a question asked inside a container is answered.
pub(crate) fn wait(
    cx: &Context,
    engine: &Engine,
    container: &str,
    question: &[&str],
    failed: &str,
) -> Result<()> {
    let begin = Instant::now();
    let mut ask = vec!["exec", container];
    ask.extend(question);
    loop {
        if engine.ask(&ask).is_ok() {
            return Ok(());
        }
        cx.check_cancel()?;
        let format = "{{.State.Status}} {{.RestartCount}}";
        let state = engine.ask(&["container", "inspect", "-f", format, container])?;
        let mut state = state.split_whitespace();
        let ended = matches!(state.next(), Some("exited" | "dead" | "stopped"));
        let restarts = state.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if ended || restarts > 2 || begin.elapsed() > cx.patience {
            return Err(Error(format!(
                "{failed} It says:\n{}",
                engine.log(container)
            )));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(crate) fn wait_until_ready(cx: &Context, engine: &Engine, dir: &Path) -> Result<()> {
    let stack = Stack::open(dir)?;
    let containers = engine.containers(&stack.project)?;
    let harmony = stack
        .container(&containers, Service::Harmony)
        .ok_or_else(|| Error("Harmony has no container.".into()))?;
    wait(
        cx,
        engine,
        &harmony.id,
        &READY,
        "Harmony does not get ready.",
    )
}

/// Removes the containers and networks. The data stays.
pub(crate) fn down(engine: &Engine, dir: &Path, containers: &[Container]) -> Result<()> {
    if containers.is_empty() {
        return Ok(());
    }
    let down = engine.compose(dir, &["down", "--remove-orphans"]).output();
    if down.is_err() {
        // The compose files may be what is broken.
        let mut args = vec!["rm", "-f"];
        args.extend(containers.iter().map(|c| c.id.as_str()));
        engine.ask(&["stop", &containers[0].id]).ok();
        engine.ask(&args)?;
    }
    Ok(())
}

/// `compose up`. It waits for the database and Pocket ID, but not for Harmony.
pub(crate) fn start(engine: &Engine, dir: &Path) -> Result<()> {
    let args: &[&str] = if engine.is_podman() {
        &["up", "-d"]
    } else {
        &["up", "-d", "--remove-orphans"]
    };
    engine.compose(dir, args).output().map(drop)
}

/// Another value for a variable. The header still says that nobody edited the file, if so.
fn set_env(text: &str, key: &str, value: &str) -> String {
    // Without the lines that the administrator added.
    let ours = |text: &str| {
        let (written, body) = managed::split(text)?;
        let is_whole = |t: &str| managed::hash(t) == written;
        let parts = env_file::Parts::of(body, is_whole, crate::plan::is_ours, body);
        Some(managed::hash(&parts.ours))
    };
    let new = replace_line(text, &format!("{key}="), &format!("{key}={value}"));
    match (managed::split(text), ours(text), ours(&new)) {
        (Some((written, _)), Some(old), Some(now)) if written == old => new.replacen(&old, &now, 1),
        _ => new,
    }
}

fn set_answer(text: &str, key: &str, value: &str) -> String {
    let line = format!("{key} = \"{value}\"");
    let new = replace_line(text, &format!("{key} = "), &line);
    if new.lines().any(|l| l == line) {
        return new;
    }
    // Answers at the top come before the first [part].
    format!("{line}\n{text}")
}

fn replace_line(text: &str, start: &str, line: &str) -> String {
    text.lines()
        .map(|l| if l.starts_with(start) { line } else { l })
        .fold(String::new(), |s, l| s + l + "\n")
}
