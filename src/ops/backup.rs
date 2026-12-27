// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One file with everything that brings the server back on another machine. The server keeps
//! running meanwhile.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::archive::{self, Image, Manifest, Writer};
use super::engine::{Container, Engine};
use super::{Context, STACK_DIRS, Service, Stack, exchange, size, stack_files, stamp, unfinished};
use crate::{Error, Result, apply, io_error};

/// Where backups go in the stack's folder.
pub const FOLDER: &str = "backups";
pub(crate) const HARMONY_DATA: &str = "/var/lib/harmony";
pub(crate) const POCKET_ID_DATA: &str = "/app/data";

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Another folder than `backups/`. It has to exist.
    pub to: Option<PathBuf>,
    /// Remove this server's older backups in the same folder, except the newest ones.
    pub keep: Option<usize>,
}

pub struct Backup {
    pub path: PathBuf,
    pub size: u64,
    pub manifest: Manifest,
    /// Older backups that `keep` removed.
    pub removed: Vec<PathBuf>,
    /// What to know about it, for example what is not in it.
    pub notes: Vec<String>,
}

/// A copy of a folder in which somebody may be writing. Pocket ID's database (SQLite) is right
/// when all its files are copied without a write in between: that is as if the machine had
/// stopped at that moment. So: note sizes and times, copy, and look whether they are the same.
const COPY: &str = r#"
set -eu
look() { find "$1" ! -name '*-shm' -printf '%p %s %T@ %i\n' | sort; }
n=0
while :; do
    before=$(look "$1")
    # The clock of a file system is coarse: a later write must get another time.
    sleep 0.1
    rm -rf /tmp/copy
    if cp -a "$1" /tmp/copy && [ "$(look "$1")" = "$before" ]; then break; fi
    n=$((n + 1))
    [ "$n" -lt 40 ] || { echo "$1 never stood still. Try again later." >&2; exit 1; }
done
exec tar -C /tmp/copy --numeric-owner --exclude='*-shm' -cf - .
"#;

/// Harmony's folder: the key, and uploads, of which there may be very many. An upload is written
/// under `tmp` and then never changed. The database is copied before, so every upload it knows is
/// here; one that somebody deletes meanwhile (exit code 1) is no loss.
const STREAM: &str = r#"
code=0
tar -C "$1" --numeric-owner --exclude='*/attachments/tmp/*' -cf - . || code=$?
[ "$code" -le 1 ]
"#;

/// Makes the backup.
pub fn make(cx: &Context, dir: &Path, options: &Options) -> Result<Backup> {
    let stack = Stack::open(dir)?;
    if options.keep == Some(0) {
        return Err(Error("--keep has to leave at least one backup.".into()));
    }
    let _lock = apply::lock_folder(dir)?;
    unfinished::refuse(cx, dir)?;
    let made = make_held(cx, &stack, options).map(|mut made| {
        if let Ok((engine, _)) = stack.engine(cx) {
            let left = exchange::left_overs(&engine, dir, &stack.project);
            if !left.is_empty() {
                made.notes.push(format!(
                    "A restore that was cut off left copies that nobody needs. To remove them:\n  {}",
                    left.join("\n  ")
                ));
            }
        }
        made
    });
    made.map_err(|e| match cx.check_cancel() {
        Err(_) => Error("Stopped. No backup was made.".into()),
        Ok(()) => e,
    })
}

/// For whoever holds the folder's lock.
pub(crate) fn make_held(cx: &Context, stack: &Stack, options: &Options) -> Result<Backup> {
    cx.step("Looking at the server");
    let (engine, containers) = stack.engine(cx)?;
    let find = |what, name: &str| {
        stack.container(&containers, what).ok_or_else(|| {
            Error(format!(
                "{name} has no container: this server is not started, or it runs as another user \
                 (then use sudo) or with another engine (--engine). No backup was made.\n\
                 To start it:\n{}",
                stack.how_to_start(&engine)
            ))
        })
    };
    let postgres = find(Service::Postgres, "The database")?;
    let harmony = find(Service::Harmony, "Harmony")?;
    let pocket_id = find(Service::PocketId, "Pocket ID")?;
    if !postgres.running {
        return Err(Error(format!(
            "The database is not running, so it cannot be copied. No backup was made.\n\
             Start the server, then run again:\n{}",
            stack.how_to_start(&engine)
        )));
    }
    let mut notes = check_places(&engine, stack, harmony, pocket_id)?;
    let image = |c: &Container| image_of(&engine, stack, c);
    let mut manifest = Manifest {
        format: 1,
        tool: env!("CARGO_PKG_VERSION").to_owned(),
        made: stamp(),
        domain: stack.domain.clone(),
        project: stack.project.clone(),
        storage: stack.storage,
        schema: number(&engine, postgres, SCHEMA)?,
        database_size: number(&engine, postgres, "SELECT pg_database_size('harmony')")?,
        harmony: image(harmony)?,
        postgres: image(postgres)?,
        pocket_id: image(pocket_id)?,
        parts: Vec::new(),
    };

    let owner = fs::metadata(&stack.dir)
        .ok()
        .filter(|_| apply::is_root())
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            (m.uid(), m.gid())
        });
    let folder = target(stack, options, owner)?;
    archive::remove_unfinished(&folder);
    let data = [
        (harmony, HARMONY_DATA, archive::HARMONY, STREAM),
        (pocket_id, POCKET_ID_DATA, archive::POCKET_ID, COPY),
    ];
    let sizes = data
        .iter()
        .map(|(c, path, ..)| data_size(&engine, &manifest.postgres.exact, c, path))
        .collect::<Result<Vec<_>>>()?;
    let needed = manifest.database_size + sizes.iter().sum::<u64>();
    let free = rustix::fs::statvfs(&folder)
        .map(|s| s.f_bavail * s.f_frsize)
        .map_err(|e| io_error("look at", &folder, &e.into()))?;
    if free < needed + 32_000_000 {
        return Err(Error(format!(
            "The backup needs up to {}, and {} has {} free. No backup was made.\n\
             Make room, or choose another folder with --to.",
            size(needed),
            folder.display(),
            size(free)
        )));
    }

    let mut writer = Writer::create(&folder, &manifest.made, owner)?;
    cx.step("Copying the files of the folder");
    for file in stack_files(&stack.dir)? {
        let path = stack.dir.join(&file);
        let text = fs::read(&path).map_err(|e| {
            Error(format!(
                "Could not read {}: {e}\nRun harmony-deploy as the owner of that file, or with sudo.",
                path.display()
            ))
        })?;
        let mode = fs::metadata(&path)
            .map_err(|e| io_error("look at", &path, &e))?
            .permissions()
            .mode();
        let name = format!("{}{}", archive::FILES, file.display());
        writer.file(cx, &name, &text, mode & 0o777)?;
    }
    let others = other_files(&stack.dir)?;
    if !others.is_empty() {
        notes.push(format!(
            "Not in the backup, because harmony-deploy does not know them: {}.",
            others.join(", ")
        ));
    }
    cx.step("Copying the database");
    writer.stream(cx, archive::DATABASE, manifest.database_size, |out| {
        engine
            .call(&[
                "exec",
                &postgres.id,
                "pg_dump",
                "-U",
                "harmony",
                "-Fc",
                "harmony",
            ])
            .no_limit()
            .run(&mut std::io::empty(), out)
            .map(drop)
    })?;
    cx.step("Copying the server's key, the uploads and the data of Pocket ID");
    for ((container, path, part, script), about) in data.into_iter().zip(sizes) {
        let from = ["--volumes-from".to_owned(), format!("{}:ro", container.id)];
        writer.stream(cx, part, about, |out| {
            engine
                .script(&manifest.postgres.exact, &from, script, &[path])
                .on(&engine)
                .run(&mut std::io::empty(), out)
                .map(drop)
        })?;
    }
    cx.step("Reading the backup back");
    let schema = number(&engine, postgres, SCHEMA)?;
    if schema != manifest.schema {
        manifest.schema = manifest.schema.max(schema);
    }
    if manifest.schema == 0 {
        return Err(Error(
            "The database is empty: Harmony has not made anything in it yet. No backup was made."
                .into(),
        ));
    }
    let (path, manifest, not_given) = writer.finish(cx, manifest)?;
    notes.extend(not_given.map(|e| format!("The backup belongs to root: {e}")));
    // The checksums say it is what pg_dump wrote; this, that all of it can be read.
    let readable = archive::read_part(cx, &path, archive::DATABASE, |dump| {
        engine
            .call(&["exec", "-i", &postgres.id, "pg_restore", "-f", "/dev/null"])
            .no_limit()
            .run(dump, &mut std::io::sink())
            .map(drop)
    });
    if let Err(e) = readable {
        let _ = fs::remove_file(&path);
        return Err(Error(format!(
            "The copy of the database cannot be read back, so it was removed. No backup was made.\n{e}"
        )));
    }
    let removed = match options.keep {
        Some(keep) => {
            let (removed, later) = archive::thin_out(&path, &manifest, keep)?;
            notes.extend(later.iter().map(|p| {
                format!(
                    "{} has a later date than this backup, so --keep does not count or remove it. \
                     Was the clock wrong?",
                    p.display()
                )
            }));
            removed
        }
        None => Vec::new(),
    };
    Ok(Backup {
        size: fs::metadata(&path).map_or(0, |m| m.len()),
        path,
        manifest,
        removed,
        notes,
    })
}

/// Settings of the administrator can put the data somewhere else than where it is copied from.
/// What a server cannot be without is an error, and the rest comes back as notes.
fn check_places(
    engine: &Engine,
    stack: &Stack,
    harmony: &Container,
    pocket_id: &Container,
) -> Result<Vec<String>> {
    let missing = |what: &str, setting: &str| {
        Error(format!(
            "{what} is not where harmony-deploy looks, because of {setting}. It would not be in the \
             backup, so none was made.\nTake that setting out of your compose file, or make backups \
             yourself."
        ))
    };
    let mut notes = Vec::new();
    // On a network shared with a proxy it has the project in its name.
    let databases = ["postgres".to_owned(), format!("{}-postgres", stack.project)]
        .map(|host| format!("@{host}:5432/harmony"));
    for variable in engine.variables(&harmony.id)? {
        let Some((key, value)) = variable.split_once('=') else {
            continue;
        };
        match key {
            "HARMONY_DATA_DIR" if value.trim_end_matches('/') != HARMONY_DATA => {
                return Err(missing("Harmony's data", key));
            }
            "HARMONY_SERVER_KEY_FILE" if value != format!("{HARMONY_DATA}/server-key.pem") => {
                return Err(missing("The server's key", key));
            }
            "HARMONY_DATABASE_URL" if !databases.iter().any(|d| value.contains(d)) => {
                return Err(missing("The database", key));
            }
            "HARMONY_CHAT_STORAGE_DIR" if !Path::new(value).starts_with(HARMONY_DATA) => {
                notes.push(format!(
                    "The uploads are NOT in the backup: {key} puts them in {value}. Copy them \
                     yourself."
                ));
            }
            _ => {}
        }
    }
    for variable in engine.variables(&pocket_id.id)? {
        let Some((key, value)) = variable.split_once('=') else {
            continue;
        };
        let place = value.trim_start_matches("file:");
        let place = place.split('?').next().unwrap_or(place);
        let usual = ["data/pocket-id.db", "/app/data/pocket-id.db"];
        let elsewhere = match key {
            "DB_PROVIDER" => value != "sqlite",
            "DB_CONNECTION_STRING" | "SQLITE_DB_PATH" | "POSTGRES_CONNECTION_STRING" => {
                !usual.contains(&place)
            }
            _ => false,
        };
        if elsewhere && !value.is_empty() {
            return Err(missing("Pocket ID's database", key));
        }
    }
    Ok(notes)
}

/// Files and folders next to the stack's that a backup leaves out.
fn other_files(dir: &Path) -> Result<Vec<String>> {
    let ours = stack_files(dir)?;
    let known = |name: &str| {
        ["data", FOLDER, unfinished::FILE].contains(&name)
            || ours.iter().any(|f| f.starts_with(name))
            || [".new", ".log", apply::UNFINISHED]
                .iter()
                .any(|e| name.ends_with(e))
            || ["before-restore-", "restored-", ".harmony-"]
                .iter()
                .any(|s| name.starts_with(s))
            || STACK_DIRS.contains(&name)
    };
    let mut others: Vec<_> = fs::read_dir(dir)
        .map_err(|e| io_error("read", dir, &e))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !known(name))
        .collect();
    others.sort();
    Ok(others)
}

fn data_size(engine: &Engine, tools: &str, container: &Container, path: &str) -> Result<u64> {
    let from = ["--volumes-from".to_owned(), format!("{}:ro", container.id)];
    let script = "du -sb \"$1\" | cut -f1";
    let size = engine
        .script(tools, &from, script, &[path])
        .on(engine)
        .output()?;
    Ok(size.trim().parse().unwrap_or(0))
}

/// For an upgrade: room for the backup, and then for the way back.
pub(crate) fn check_room(
    cx: &Context,
    stack: &Stack,
    containers: &[Container],
    engine: &Engine,
) -> Result<()> {
    cx.step("Looking for room for the backup and the way back");
    let missing = || Error("The server is not running. Nothing was changed.".into());
    let find = |what| stack.container(containers, what).ok_or_else(missing);
    let postgres = find(Service::Postgres)?;
    let tools = image_of(engine, stack, postgres)?.exact;
    let database = number(engine, postgres, "SELECT pg_database_size('harmony')")?;
    let uploads = data_size(engine, &tools, find(Service::Harmony)?, HARMONY_DATA)?;
    let pocket_id = data_size(engine, &tools, find(Service::PocketId)?, POCKET_ID_DATA)?;
    let from = ["--volumes-from".to_owned(), format!("{}:ro", postgres.id)];
    let df = "df --output=size,avail -B1 \"$1\" | tail -1";
    let at = "/var/lib/postgresql/data";
    let answer = engine
        .script(&tools, &from, df, &[at])
        .on(engine)
        .output()?;
    let data: Vec<u64> = answer
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    let [data_all, data_free] = data[..] else {
        return Err(Error(format!(
            "Could not find out how much room there is for the data. Nothing was changed.\n{answer}"
        )));
    };
    let folder = &stack.dir;
    let disk = rustix::fs::statvfs(folder).map_err(|e| io_error("look at", folder, &e.into()))?;
    let (all, free) = (disk.f_blocks * disk.f_frsize, disk.f_bavail * disk.f_frsize);
    let backup = database + uploads + pocket_id + 32_000_000;
    let back = super::restore::room(stack.storage, database, database + pocket_id);
    // The same size and nearly the same room: that is one disk.
    let one = all == data_all && free.abs_diff(data_free) < all / 100;
    let checks = if one {
        vec![(backup + back, free.min(data_free), "")]
    } else {
        vec![
            (backup, free, " where the backup goes"),
            (back, data_free, " where the data is"),
        ]
    };
    for (needed, free, place) in checks {
        if free < needed {
            return Err(Error(format!(
                "An upgrade needs up to {} of space{place}, for the backup and for the way back if the \
                 new version does not start. There is {}. Nothing was changed.\nMake room first.",
                size(needed),
                size(free)
            )));
        }
    }
    Ok(())
}

const SCHEMA: &str = "SELECT COALESCE(max(version), 0) FROM _sqlx_migrations";

fn number(engine: &Engine, postgres: &Container, question: &str) -> Result<u64> {
    let answer = engine
        .ask(&[
            "exec",
            &postgres.id,
            "psql",
            "-U",
            "harmony",
            "-d",
            "harmony",
            "-Atc",
            question,
        ])
        .map_err(|e| {
            Error(format!(
                "The database does not answer. No backup was made. If the server has just been \
                 started, wait a minute and run again.\n{e}"
            ))
        })?;
    answer.trim().parse().map_err(|_| {
        Error(format!(
            "The database gave a strange answer: {}",
            answer.trim()
        ))
    })
}

fn target(stack: &Stack, options: &Options, owner: apply::Owner) -> Result<PathBuf> {
    let Some(to) = &options.to else {
        apply::make_dirs(&stack.dir, Path::new(FOLDER), 0o700, owner)?;
        return Ok(stack.dir.join(FOLDER));
    };
    if !to.is_dir() {
        return Err(Error(format!(
            "{} is not there. No backup was made. Is its disk not mounted? If it is a new folder, \
             make it first.",
            to.display()
        )));
    }
    std::path::absolute(to).map_err(|e| io_error("find", to, &e))
}

/// The image of a container.
pub(crate) fn image_of(engine: &Engine, stack: &Stack, container: &Container) -> Result<Image> {
    let answer = engine.ask(&[
        "container",
        "inspect",
        "-f",
        "{{.Config.Image}}|{{.Image}}",
        &container.id,
    ])?;
    let (name, id) = answer.trim().split_once('|').unwrap_or((answer.trim(), ""));
    let same =
        |a: &str, b: &str| a.trim_start_matches("sha256:") == b.trim_start_matches("sha256:");
    // podman gives any name that the image has here.
    let name = stack
        .image(&container.service)
        .filter(|written| {
            let there = engine.ask(&["image", "inspect", "-f", "{{.Id}}", written]);
            there.is_ok_and(|there| same(there.trim(), id))
        })
        .unwrap_or_else(|| name.to_owned());
    Ok(Image {
        exact: exact(engine, &name, id)?,
        name,
    })
}

/// A name for this very image. `name` may get another image later, for example `main`.
pub(crate) fn exact(engine: &Engine, name: &str, id: &str) -> Result<String> {
    if name.contains('@') {
        return Ok(name.to_owned());
    }
    let id = if id.starts_with("sha256:") {
        id.to_owned()
    } else {
        format!("sha256:{id}")
    };
    // A running image can be gone from the list, when its tag got another one.
    if !engine.has_image(&id) {
        return Ok(id);
    }
    let digests = engine.ask(&[
        "image",
        "inspect",
        "-f",
        "{{range .RepoDigests}}{{.}} {{end}}",
        &id,
    ])?;
    let (repository, _) = split_tag(name);
    let digest = digests
        .split_whitespace()
        .filter_map(|d| d.split_once('@'))
        .find(|(of, _)| full(of) == full(repository));
    Ok(match digest {
        // Only a registry can be asked for a digest later.
        Some((_, digest)) if !name.starts_with("localhost/") => format!("{name}@{digest}"),
        _ => id,
    })
}

/// `("ghcr.io/a/b", Some("main"))`, without a digest
pub(crate) fn split_tag(image: &str) -> (&str, Option<&str>) {
    let image = image.split('@').next().unwrap_or(image);
    match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => (name, Some(tag)),
        _ => (image, None),
    }
}

/// docker leaves the name of its own registry out.
fn full(repository: &str) -> &str {
    repository
        .trim_start_matches("docker.io/")
        .trim_start_matches("library/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(split_tag("a.b:5000/c"), ("a.b:5000/c", None));
        assert_eq!(
            split_tag("a.b:5000/c:d@sha256:1"),
            ("a.b:5000/c", Some("d"))
        );
        assert_eq!(full("docker.io/library/caddy"), full("caddy"));
    }
}
