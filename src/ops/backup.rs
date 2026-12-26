// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One file with everything that brings the server back on another machine. The server keeps
//! running meanwhile.

use std::fs;
use std::path::{Path, PathBuf};

use super::archive::{self, Image, Manifest, Writer};
use super::engine::{Container, Engine};
use super::{Context, Service, Stack, size, stack_files, stamp};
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
    make_held(cx, &stack, options).map_err(|e| match cx.check_cancel() {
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
    let mut sizes = Vec::new();
    for (container, path, _, _) in data {
        let from = ["--volumes-from".to_owned(), format!("{}:ro", container.id)];
        let size = engine
            .script(
                &manifest.postgres.exact,
                &from,
                "du -sb \"$1\" | cut -f1",
                &[path],
            )
            .on(&engine)
            .output()?;
        sizes.push(size.trim().parse::<u64>().unwrap_or(0));
    }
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
        writer.file(cx, &format!("{}{}", archive::FILES, file.display()), &text)?;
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
    let (path, manifest) = writer.finish(cx, manifest)?;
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
        Some(keep) => archive::thin_out(&folder, &manifest, keep)?,
        None => Vec::new(),
    };
    Ok(Backup {
        size: fs::metadata(&path).map_or(0, |m| m.len()),
        path,
        manifest,
        removed,
    })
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
