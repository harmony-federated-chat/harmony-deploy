// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Brings a server back from a backup. Everything is unpacked next to what is there and tried
//! out first; only then the two change places. What was there is moved aside, never deleted.

use std::fs;
use std::io::Write;
use std::net::{IpAddr, UdpSocket};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::archive::{self, Image, Manifest};
use super::engine::{Container, Engine, Temporary, mount};
use super::exchange::{self, Exchange, Phase};
use super::unfinished::{self, Unfinished};
use super::{Context, STACK_DIRS, Service, Stack, backup, images, size, stack_files};
use crate::answers::{self, Answers, Storage};
use crate::plan::{Firewall, OVERRIDES, project_of, read, saved_answers};
use crate::proxy::Kind;
use crate::render::DataCopy;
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
    /// The rules of [`Prepared::firewall`] are in place.
    pub firewall_ready: bool,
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
    /// For a proxy on another machine: rules that have to be there before the server starts here.
    /// `None` when the server that runs here has the same.
    pub firewall: Option<Firewall>,
    /// The address the server listens on, if this machine does not have it.
    pub listen_missing: Option<IpAddr>,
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
    /// For commands of harmony-deploy that are printed, see [`super::engine_flag`].
    pub engine_flag: String,
    pub notes: Vec<String>,
}

/// Checks the backup and the folder. Changes nothing.
pub fn prepare(cx: &Context, file: &Path, dir: &Path) -> Result<Prepared> {
    if let Some(u) = unfinished::find(cx, dir)? {
        return Err(u.error(dir));
    }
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
    let engine = Engine::with_project(cx, dir, &manifest.project)?;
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
    let answers = archive::text(cx, file, answers::FILE)?;
    let answers = answers.and_then(|t| Answers::parse(&t).ok());
    let firewall = answers
        .as_ref()
        .and_then(firewall_of)
        .filter(|new| !(present.as_ref().is_some_and(|p| p.running) && same_rules(dir, new)));
    Ok(Prepared {
        file: file.to_owned(),
        dir: dir.to_owned(),
        manifest,
        present,
        firewall,
        listen_missing: answers
            .and_then(|a| a.proxy.listen)
            .filter(|ip| UdpSocket::bind((*ip, 0)).is_err()),
    })
}

fn firewall_of(a: &Answers) -> Option<Firewall> {
    let at = a.proxy.publish().filter(|_| a.proxy.kind == Kind::Remote)?;
    Some(Firewall {
        changed: true,
        allowed: a.proxy.trusted_proxies.clone(),
        at,
    })
}

/// Whether the server in `dir` needs the same rules.
fn same_rules(dir: &Path, new: &Firewall) -> bool {
    let old = saved_answers(dir).ok().flatten();
    let old = old.as_ref().and_then(firewall_of);
    old.is_some_and(|old| old.at == new.at && old.allowed == new.allowed)
}

impl Prepared {
    /// The folder of a full reset that left the volumes which this restore writes into. Its way
    /// back counts on what is in them.
    pub fn reset_of_its_volumes(&self) -> Option<PathBuf> {
        if self.manifest.storage != Storage::Volumes {
            return None;
        }
        let entries = fs::read_dir(&self.dir).ok()?.flatten().map(|e| e.path());
        let mut resets: Vec<_> = entries
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let compose = read(&path.join(render::COMPOSE)).ok().flatten();
                name.starts_with(&format!("{}reset-", super::reset::ASIDE))
                    && compose.as_deref().and_then(project_of) == Some(&self.manifest.project)
            })
            .collect();
        resets.sort();
        resets.pop()
    }

    /// Why the server cannot be started here now. Nothing has been changed yet.
    fn check_start(&self, options: &Options, engine_flag: &str) -> Result<()> {
        if !options.up && !self.present.as_ref().is_some_and(|p| p.running) {
            return Ok(());
        }
        if let Some(ip) = self.listen_missing {
            return Err(Error(format!(
                "The server of the backup listens on {ip}, and this machine does not have that \
                 address. Nothing was changed.\nIf it is a VPN's, start that first. For another \
                 address, restore into an empty folder without --up, and then run:\n  \
                 harmony-deploy init --dir {} --listen <address> --up{engine_flag}",
                apply::quoted(&self.dir)
            )));
        }
        if self.firewall.is_some() && !options.firewall_ready {
            return Err(Error(
                "Nothing was changed. The proxy is on another machine, so the firewall rules have to \
                 be in place before the server starts here. When they are, run again with \
                 --firewall-ready."
                    .into(),
            ));
        }
        Ok(())
    }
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

pub(crate) fn exists(engine: &Engine, place: &str) -> Result<bool> {
    if place.starts_with('/') {
        Ok(Path::new(place).symlink_metadata().is_ok())
    } else {
        engine.has_volume(place)
    }
}

/// Puts the backup in place. When this fails, what was there is as it was, and runs if it ran.
pub fn run(cx: &Context, prepared: &Prepared, options: &Options) -> Result<Restored> {
    let dir = &prepared.dir;
    let flag = prepared.listen_missing.map(|_| {
        let used = super::engine_for(cx, dir, &prepared.manifest.project, false).0;
        super::engine_flag(cx.engine, &used)
    });
    prepared.check_start(options, flag.as_deref().unwrap_or_default())?;
    fs::create_dir_all(dir).map_err(|e| {
        Error(format!(
            "Could not make {0}: {e}\nMake it once with sudo, then run again:\n  \
             sudo install -d -o \"$(id -un)\" -g \"$(id -gn)\" {0}",
            dir.display()
        ))
    })?;
    let _lock = apply::lock_folder(dir)?;
    unfinished::refuse(cx, dir)?;
    run_held(cx, prepared, options)
}

/// For whoever holds the folder's lock.
fn run_held(cx: &Context, prepared: &Prepared, options: &Options) -> Result<Restored> {
    let mut job = Job::new(cx, prepared, &STORES)?;
    let there = if prepared.present.is_some() {
        "The server that was here is as it was."
    } else {
        "Nothing was restored."
    };
    let staged = job.stage(options).and_then(|()| cx.check_cancel());
    if let Err(e) = staged {
        job.discard();
        return Err(Error(format!("{e}\n{there}")));
    }
    let running = prepared.present.as_ref().is_some_and(|p| p.running);
    job.swap(None, options.up || running, running)?;
    job.finish()
}

/// The way back of an upgrade: the old files, and the database and Pocket ID's data of the backup
/// from just before. The uploads and the server's key stay where they are: the closed new version
/// gets no uploads, and a copy of them would need as much room again.
pub(crate) fn take_back(
    cx: &Context,
    prepared: &Prepared,
    unfinished: Unfinished,
) -> Result<Restored> {
    let stores: Vec<_> = STORES
        .into_iter()
        .filter(|(store, _)| *store != "harmony")
        .collect();
    let mut job = Job::new(cx, prepared, &stores)?;
    if let Err(e) = job.stage(&Options::default()) {
        job.discard();
        return Err(e);
    }
    job.swap(Some(unfinished), true, false)?;
    job.finish()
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
    notes: Vec<String>,
    /// What is restored.
    stores: Vec<(&'static str, Option<&'static str>)>,
    exchange: Option<Exchange>,
}

impl<'a> Job<'a> {
    fn new(
        cx: &'a Context<'a>,
        p: &'a Prepared,
        stores: &[(&'static str, Option<&'static str>)],
    ) -> Result<Self> {
        let folder = fs::metadata(&p.dir).map_err(|e| io_error("open", &p.dir, &e))?;
        let engine = Engine::with_project(cx, &p.dir, &p.manifest.project)?;
        let real = stores.iter();
        let real = real.map(|(store, _)| place(&p.manifest, &p.dir, store));
        let stamp = exchange::free_stamp(&engine, &p.dir, &real.collect::<Vec<_>>())?;
        Ok(Self {
            cx,
            engine,
            p,
            owner: apply::owner_of(&folder),
            files: p.dir.join(format!(".harmony-restore-{stamp}")),
            stamp,
            stages: Vec::new(),
            tools: String::new(),
            domain: String::new(),
            password: String::new(),
            notes: Vec::new(),
            stores: stores.to_vec(),
            exchange: None,
        })
    }

    fn real(&self, store: &str) -> String {
        place(&self.p.manifest, &self.p.dir, store)
    }

    fn stage_of(&self, store: &str) -> String {
        let volume = self.p.manifest.storage == Storage::Volumes;
        render::copy_name(&self.real(store), volume, DataCopy::New, &self.stamp)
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
        self.fetch_all()?;

        self.cx.step("Unpacking the data");
        for (store, _) in self.stores.clone() {
            let stage = self.stage_of(store);
            self.make(&stage)?;
            self.stages.push(stage);
        }
        self.check_space()?;
        for (store, part) in self.stores.clone() {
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
        if self.stores.iter().any(|(store, _)| *store == "harmony") {
            self.try_harmony(&harmony, &postgres)?;
        }
        // A copy of a running Pocket ID, or of one that was killed, says that another one is
        // running until its lock expires: half a minute, and 82 seconds with version 3.
        let begin = Instant::now();
        let mut is_told = false;
        while let Err(e) = self.try_pocket_id(&pocket_id) {
            let lock = e.0.contains("one instance of Pocket ID running");
            if !lock || begin.elapsed() > Duration::from_secs(120) {
                return Err(e);
            }
            if !is_told {
                self.cx.step(
                    "Waiting for Pocket ID: the copy of its data is still marked as in use. That \
                     takes up to two minutes",
                );
                is_told = true;
            }
            std::thread::sleep(Duration::from_secs(3));
            self.cx.check_cancel()?;
        }
        // It writes everything down before it ends.
        self.engine.ask(&["stop", "-t", "120", &postgres.name])?;
        // From the next step on, this has to survive a power cut.
        for stage in &self.stages {
            let at = [mount(stage, "/stage", true)];
            self.engine
                .script(&self.tools, &at, "sync -f \"$1\"", &["/stage"])
                .on(&self.engine)
                .output()?;
        }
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
            // As it was, but nobody else may write. Any .env file may hold secrets.
            let mode = match part.mode {
                Some(mode) if !name.ends_with(".env") => mode & 0o755 | 0o600,
                _ => 0o600,
            };
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&path)
                .and_then(|mut f| {
                    f.set_permissions(fs::Permissions::from_mode(mode))?;
                    f.write_all(&text)?;
                    f.sync_all()
                })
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

    /// The images of the other services too: what cannot be fetched has to show before the server
    /// that is there stops.
    fn fetch_all(&mut self) -> Result<()> {
        let read = |name: &str| fs::read_to_string(self.files.join(name)).unwrap_or_default();
        let env = env_file::parse(&read(render::ENV));
        for image in images(&read(render::COMPOSE), &env) {
            fetch(&self.engine, &image)?;
        }
        let own: String = OVERRIDES.map(read).concat();
        for image in images(&own, &env) {
            // It may be one that is built here.
            if let Err(e) = fetch(&self.engine, &image) {
                self.cx.check_cancel()?;
                self.notes.push(format!(
                    "{image} from your own compose file is not here: {e}"
                ));
            }
        }
        Ok(())
    }

    /// Makes a folder or a volume for new data.
    fn make(&self, place: &str) -> Result<()> {
        if !place.starts_with('/') {
            return exchange::make_volume(&self.engine, place, None);
        }
        let path = Path::new(place);
        if path.parent().is_some_and(|p| !p.exists()) {
            apply::make_dirs(&self.p.dir, Path::new("data"), 0o700, self.owner)?;
        }
        let folder = path.parent().unwrap_or(path);
        let name = Path::new(path.file_name().unwrap_or_default());
        apply::make_dirs(folder, name, 0o700, self.owner)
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
        let parts = self.stores.iter().filter_map(|(_, part)| *part);
        let once = m.database_size + parts.map(|p| m.part(p)).sum::<u64>();
        let needed = room(m.storage, m.database_size, once);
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

    /// What goes where. Nothing is changed yet.
    fn exchange_to_make(
        &self,
        engine: &Engine,
        start_it: bool,
        was_running: bool,
    ) -> Result<Exchange> {
        let dir = &self.p.dir;
        let bind = self.p.manifest.storage == Storage::Bind;
        let mut stores = Vec::new();
        for (store, _) in &self.stores {
            let real = self.real(store);
            stores.push(exchange::Store {
                name: (*store).to_owned(),
                stage: self.stage_of(store),
                aside: render::copy_name(&real, !bind, DataCopy::Before, &self.stamp),
                had: exists(engine, &real)?,
                real,
            });
        }
        // Whole folders at once.
        let mut old_files: Vec<String> = Vec::new();
        for file in stack_files(dir)? {
            let top = file.components().next().map(|c| c.as_os_str().to_owned());
            let top = top.unwrap_or_default().to_string_lossy().into_owned();
            if !old_files.contains(&top) {
                old_files.push(top);
            }
        }
        let new_files = fs::read_dir(&self.files)
            .map_err(|e| io_error("read", &self.files, &e))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let files = self.files.file_name().unwrap_or_default();
        Ok(Exchange {
            phase: Phase::Saving,
            projects: exchange::projects(&self.p.manifest.project, dir)?,
            volumes: !bind,
            tools: self.tools.clone(),
            files: files.to_string_lossy().into_owned(),
            old: format!("before-restore-{}", self.stamp),
            stamp: self.stamp.clone(),
            old_files,
            new_files,
            start: start_it,
            was_running,
            touched: false,
            used: false,
            stores,
        })
    }

    /// Puts the new in the place of the old. From here on Ctrl-C does not count: it ends well,
    /// or everything goes back.
    fn swap(
        &mut self,
        unfinished: Option<Unfinished>,
        start_it: bool,
        was_running: bool,
    ) -> Result<()> {
        let engine = self.engine.to_the_end();
        let cx = self.cx.to_the_end();
        let dir = &self.p.dir;
        let upgrade = unfinished.as_ref().and_then(|u| u.upgrade.clone());
        let there = if self.p.present.is_some() {
            "\nThe server that was here is as it was."
        } else {
            "\nNothing was restored."
        };
        let place = unfinished.map_or_else(|| engine.place(), |u| Ok(u.place));
        let mut u = Unfinished {
            engine: engine.name().to_owned(),
            place: String::new(),
            upgrade: upgrade.clone(),
            exchange: None,
        };
        let begun = place
            .and_then(|place| {
                u.place = place;
                self.exchange_to_make(&engine, start_it, was_running)
            })
            .and_then(|mut x| {
                x.begin(dir, &mut u)?;
                Ok(x)
            });
        let mut x = match begun {
            Ok(x) => x,
            Err(e) => {
                // Nothing is touched. The note may be there all the same.
                let is_noted = fs::read_to_string(dir.join(unfinished::FILE))
                    .is_ok_and(|t| t.contains("[exchange]"));
                if is_noted {
                    let undone = if upgrade.is_some() {
                        u.exchange = None;
                        u.save(dir)
                    } else {
                        Unfinished::clear(dir)
                    };
                    if undone.is_err() {
                        return Err(e);
                    }
                }
                self.discard();
                return Err(Error(if upgrade.is_some() {
                    e.0
                } else {
                    format!("{e}{there}")
                }));
            }
        };
        let Err(e) = x.forward(&cx, &engine, dir, &mut u) else {
            x.clean_up(&engine, dir);
            self.exchange = Some(x);
            return Ok(());
        };
        cx.step("That failed");
        if let Err(back) = x.backward(&cx, &engine, dir, &mut u) {
            let way = if upgrade.is_some() {
                "--finish"
            } else {
                "--back"
            };
            return Err(Error(format!(
                "{e}\nNot everything could be put back: {back}\nNothing is lost, but the server is \
                 not running. When that is solved, run:\n  harmony-deploy recover {way} --dir {}",
                apply::quoted(dir)
            )));
        }
        x.clean_up(&engine, dir);
        let mut text = e.0;
        text += &x.left_behind(&engine, dir);
        if upgrade.is_some() {
            u.exchange = None;
            u.save(dir)?;
            return Err(Error(text));
        }
        if was_running {
            start(&engine, dir).map_err(|again| {
                Error(format!(
                    "{text}\nEverything is as it was, but the server did not start again: {again}\n\
                     When that is solved, run:\n  harmony-deploy recover --back --dir {}",
                    apply::quoted(dir)
                ))
            })?;
        }
        Unfinished::clear(dir)?;
        Err(Error(format!("{text}{there}")))
    }

    /// Before the exchange: removes what was unpacked.
    fn discard(&mut self) {
        let engine = self.engine.to_the_end();
        for stage in std::mem::take(&mut self.stages) {
            exchange::remove(&engine, &self.tools, &stage);
        }
        let _ = fs::remove_dir_all(&self.files);
        // Only when it is empty.
        let _ = fs::remove_dir(self.p.dir.join("data"));
    }

    fn finish(self) -> Result<Restored> {
        let dir = &self.p.dir;
        let engine = self.engine.to_the_end();
        let x = self.exchange.ok_or_else(|| Error("?".into()))?;
        let aside = x.aside(dir);
        let mut restored = Restored {
            remove: aside
                .iter()
                .map(|a| exchange::remove_command(&engine, a))
                .collect(),
            aside,
            how_to_go_back: x.how_to(dir),
            started: false,
            start: format!(
                "  cd {}\n  {} compose up -d",
                apply::quoted(dir),
                engine.name()
            ),
            engine_flag: super::engine_flag(self.cx.engine, engine.name()),
            notes: self.notes,
        };
        if x.start {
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
        Unfinished::clear(dir)?;
        if restored.started {
            // The server runs: that is no reason to fail.
            let _ = super::mark_started(dir);
        }
        Ok(restored)
    }
}

/// What a restore needs on the disk with the data: `all` is the data with the database.
pub(crate) fn room(storage: Storage, database: u64, all: u64) -> u64 {
    // PostgreSQL's log of changes comes on top while it is loaded.
    let log = (database / 2).clamp(100_000_000, 1_500_000_000);
    let times = match storage {
        Storage::Bind => 1,
        // Volumes cannot be renamed, only copied: the new one, and the old one aside.
        Storage::Volumes => 3,
    };
    all * times + log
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
        let all: Vec<_> = args[2..].to_vec();
        engine.ask(&[&["stop"], &all[..]].concat()).ok();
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
