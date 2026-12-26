// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Another version of Harmony, and of what this harmony-deploy brings along. A new version
//! changes the database, and an old one cannot read that any more. So going back needs the
//! backup from just before, and that is only right as long as nobody has written anything new:
//! the new version first starts behind a closed door.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::backup::{self, exact, image_of, split_tag};
use super::engine::Engine;
use super::restore::{self, READY, down, is_newer_database, start, wait, wait_until_ready};
use super::{Context, Service, Stack};
use crate::answers::Answers;
use crate::plan::{Allow, Plan, plan, saved_answers};
use crate::{Error, Result, apply, env_file, io_error, render};

/// Compose settings for the start behind a closed door.
pub(crate) const TRIAL: &str = ".harmony-deploy-trial.yaml";

/// For what has to be done to its end.
static NEVER: AtomicBool = AtomicBool::new(false);

/// What would be done. Nothing has been changed, only the new image was fetched.
pub struct Offer {
    pub stack: Stack,
    pub from: Version,
    pub to: Version,
    /// The files that change.
    pub plan: Plan,
    /// The version is the one that runs, and no file changes what runs.
    pub up_to_date: bool,
    harmony: String,
    pocket_id: String,
}

pub struct Version {
    /// The image, with its digest if it is from a registry.
    pub image: String,
    pub id: String,
    /// When it was built, and its version if it says so.
    pub about: String,
}

pub struct Upgraded {
    /// The backup from just before. `None` when nothing had to be restarted.
    pub backup: Option<PathBuf>,
}

/// Finds and fetches the new version: `image`, or what the tag in use stands for now.
pub fn check(cx: &Context, dir: &Path, image: Option<&str>) -> Result<Offer> {
    let stack = Stack::open(dir)?;
    let (engine, containers) = stack.engine(cx)?;
    let running = |what| stack.container(&containers, what).filter(|c| c.running);
    let (Some(harmony), Some(_), Some(_)) = (
        running(Service::Harmony),
        running(Service::Postgres),
        running(Service::PocketId),
    ) else {
        return Err(Error(format!(
            "The server is not running. An upgrade starts from one that works. Nothing was \
             changed.\nIf it runs as another user, use sudo; with another engine, --engine. To \
             start it:\n{}",
            stack.how_to_start(&engine)
        )));
    };
    let mut answers = saved_answers(dir)?.ok_or_else(|| {
        Error(format!(
            "{} is missing in {}. Run harmony-deploy init first.",
            crate::answers::FILE,
            dir.display()
        ))
    })?;
    let now = image_of(&engine, &stack, harmony)?;
    let wanted = match image {
        Some(image) => image.to_owned(),
        None => match split_tag(&answers.image) {
            (_, None) if answers.image.contains('@') => {
                return Err(Error(
                    "The image in use is given by its digest only, so there is no newer one to look \
                     for. Give the new one with --image."
                        .into(),
                ));
            }
            (name, tag) => format!("{name}:{}", tag.unwrap_or("latest")),
        },
    };
    cx.step(&format!("Getting {wanted}"));
    if let Err(e) = pull(&engine, &wanted) {
        return Err(Error(format!("{e}\nNothing was changed.")));
    }
    let to = version(&engine, &pinned(&engine, &wanted)?)?;
    let from = version(&engine, &now.exact)?;
    answers.image.clone_from(&to.image);
    let plan = plan(dir, &answers, Allow::default())?;
    let conflicts: Vec<_> = plan.conflicts().map(|f| f.path).collect();
    if !conflicts.is_empty() {
        return Err(Error(format!(
            "You edited {}, and there is a new version of it. Nothing was changed.\n\
             Run harmony-deploy init --dir {} first: it shows the difference and how to merge it. \
             Changes in compose.override.yaml do not have this problem.",
            conflicts.join(", "),
            dir.display()
        )));
    }
    check_postgres(&stack.compose, &plan)?;
    let only_names = plan
        .files
        .iter()
        .filter(|f| plan.is_written(f))
        .all(|f| f.path == render::ENV || f.path == crate::answers::FILE);
    Ok(Offer {
        up_to_date: from.id == to.id && only_names,
        harmony: answers.harmony_service(),
        pocket_id: answers.pocket_id_service(),
        stack,
        from,
        to,
        plan,
    })
}

/// A new major version of PostgreSQL cannot open the data of the old one.
fn check_postgres(old: &str, plan: &Plan) -> Result<()> {
    let major = |compose: &str| {
        let line = compose.lines().find_map(|l| l.split_once("/postgres:"))?;
        Some(line.1.split(['.', '@', '-']).next()?.trim().to_owned())
    };
    let new = plan.files.iter().find(|f| f.path == render::COMPOSE);
    match (major(old), new.and_then(|f| major(&f.text))) {
        (Some(old), Some(new)) if old != new => Err(Error(format!(
            "This harmony-deploy brings PostgreSQL {new}, and the server's data is from {old}. It \
             cannot convert that yet. Nothing was changed."
        ))),
        _ => Ok(()),
    }
}

/// Fetches what the name stands for now. What is only on this machine is taken as it is.
fn pull(engine: &Engine, image: &str) -> Result<()> {
    if image.starts_with("localhost/") || image.starts_with("sha256:") {
        return if engine.has_image(image) {
            Ok(())
        } else {
            Err(Error(format!("There is no image {image} on this machine.")))
        };
    }
    match engine.pull(image) {
        // Without a connection, a version that never changes is good as it is.
        Err(e) if moves(image) || !engine.has_image(image) => Err(e),
        _ => Ok(()),
    }
}

fn moves(image: &str) -> bool {
    Answers {
        image: image.to_owned(),
        ..Answers::default()
    }
    .image_moves()
}

/// The name with the digest of what it stands for on this machine; without one if it is from no
/// registry.
pub(crate) fn pinned(engine: &Engine, image: &str) -> Result<String> {
    let id = engine.ask(&["image", "inspect", "-f", "{{.Id}}", image])?;
    let exact = exact(engine, image, id.trim())?;
    Ok(if exact.starts_with("sha256:") {
        image.to_owned()
    } else {
        exact
    })
}

fn version(engine: &Engine, image: &str) -> Result<Version> {
    let id = engine.ask(&["image", "inspect", "-f", "{{.Id}}", image])?;
    let about = engine.ask(&[
        "image",
        "inspect",
        "-f",
        "{{.Created}}|{{with .Config}}{{with .Labels}}\
         {{index . \"org.opencontainers.image.version\"}}{{end}}{{end}}",
        image,
    ])?;
    let (built, version) = about.trim().split_once('|').unwrap_or((about.trim(), ""));
    let mut about = format!("built {}", built.get(..10).unwrap_or("at an unknown time"));
    if !version.is_empty() {
        about = format!("version {version}, {about}");
    }
    Ok(Version {
        image: image.to_owned(),
        id: id.trim().trim_start_matches("sha256:").to_owned(),
        about,
    })
}

/// For `init`: a tag that moves gets the digest it has now, so that the version never changes by
/// itself. A folder that has one keeps it. `start`: whether the engine may be asked.
pub fn pin(cx: &Context, dir: &Path, image: &str, start: bool) -> Result<String> {
    if !moves(image) {
        return Ok(image.to_owned());
    }
    let env = crate::plan::read(&dir.join(render::ENV))?;
    let there = env.map(|t| {
        env_file::parse(&t)
            .remove("HARMONY_IMAGE")
            .unwrap_or_default()
    });
    if let Some(there) = there
        .as_ref()
        .filter(|t| t.starts_with(&format!("{image}@")))
    {
        return Ok(there.clone());
    }
    if !start {
        return Ok(image.to_owned());
    }
    let engine = Engine::with_project(cx, "")?;
    match restore::fetch(&engine, image).and_then(|()| pinned(&engine, image)) {
        Ok(pinned) => Ok(pinned),
        // A server that is there says itself what is wrong, when it starts.
        Err(_) if there.is_some() => Ok(image.to_owned()),
        Err(e) => Err(Error(format!("{e}\nNothing was written."))),
    }
}

/// Makes a backup, starts the new version and waits for it. When it does not come up, the old
/// one is put back with the data from before.
pub fn run(cx: &Context, offer: &Offer) -> Result<Upgraded> {
    let stack = &offer.stack;
    let dir = &stack.dir;
    let _lock = apply::lock_folder(dir)?;
    if offer.up_to_date {
        apply::write_files(&offer.plan)?;
        return Ok(Upgraded { backup: None });
    }
    let (engine, containers) = stack.engine(cx)?;
    let engine_end = engine.to_the_end();

    // From here on nobody can write: going back loses nothing.
    cx.step("Closing the server");
    let open: Vec<_> = containers
        .iter()
        .filter(|c| c.running)
        .filter(|c| {
            stack.is(&c.service, Service::Harmony) || stack.is(&c.service, Service::PocketId)
        })
        .map(|c| c.id.as_str())
        .collect();
    let all = |what| [&[what][..], &open].concat();
    let reopen = |e: Error| {
        let again = engine_end.ask(&all("start"));
        Error(match again {
            Ok(_) => format!("{e}\nThe upgrade was not begun. The server runs as before."),
            Err(again) => format!(
                "{e}\nThe upgrade was not begun, but the server is stopped: {again}\nStart it:\n{}",
                stack.how_to_start(&engine)
            ),
        })
    };
    engine.ask(&all("stop")).map_err(reopen)?;
    let made = backup::make_held(cx, stack, &backup::Options::default()).map_err(reopen)?;
    cx.check_cancel().map_err(reopen)?;
    cx.step(&format!("The backup is in {}", made.path.display()));

    let trial = dir.join(TRIAL);
    let tried = (|| {
        apply::write_files(&offer.plan)?;
        cx.step("Starting the new version, closed to everybody");
        try_new(cx, &engine, offer)
    })();
    let _ = fs::remove_file(&trial);
    if let Err(e) = tried {
        return Err(go_back(cx, offer, &made, &e));
    }

    // It works, and from here on people use it.
    let cx = Context {
        cancel: &NEVER,
        ..*cx
    };
    cx.step("It works. Opening the server");
    let opened = (|| {
        if engine_end.is_podman() {
            down(&engine_end, dir, &engine_end.containers(&stack.project)?)?;
        }
        start(&engine_end, dir)?;
        wait_until_ready(&cx, &engine_end, dir)
    })();
    opened.map_err(|e| {
        Error(format!(
            "The new version works with your data, but the server did not start completely.\n{e}\n\
             People may have used it already, so nothing was put back. When the problem is solved, \
             start it:\n{}\n\
             Or go back to the old version. That loses everything written since the backup:\n  \
             harmony-deploy restore {} --dir {}",
            stack.how_to_start(&engine_end),
            made.path.display(),
            dir.display()
        ))
    })?;
    Ok(Upgraded {
        backup: Some(made.path),
    })
}

/// Harmony and Pocket ID listen only inside their own containers, so no proxy and no published
/// port reaches them. Harmony makes its changes to the database before it listens at all.
fn try_new(cx: &Context, engine: &Engine, offer: &Offer) -> Result<()> {
    let dir = &offer.stack.dir;
    let trial = dir.join(TRIAL);
    let text = format!(
        "# Made by harmony-deploy for the first start of a new version. It can be removed.\n\
         services:\n  {}:\n    restart: \"no\"\n    environment:\n      \
         HARMONY_LISTEN: \"127.0.0.1:8080\"\n    logging:\n      driver: {}\n  {}:\n    environment:\n      HOST: \"127.0.0.1\"\n",
        offer.harmony,
        engine.log_driver(),
        offer.pocket_id
    );
    fs::write(&trial, text).map_err(|e| io_error("write", &trial, &e))?;
    if engine.is_podman() {
        down(engine, dir, &engine.containers(&offer.stack.project)?)?;
    }
    let mut args: Vec<String> = Vec::new();
    for file in compose_files(offer).into_iter().chain([TRIAL.to_owned()]) {
        args.extend(["-f".to_owned(), file]);
    }
    args.extend(["up", "-d", &offer.harmony].map(str::to_owned));
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let up = engine.compose(dir, &args).limit(cx.patience).output();
    // What Harmony itself says is worth more than what compose says.
    let containers = engine.containers(&offer.stack.project)?;
    let Some(harmony) = offer.stack.container(&containers, Service::Harmony) else {
        return up
            .map(drop)
            .and(Err(Error("Harmony has no container.".into())));
    };
    up?;
    wait(
        cx,
        engine,
        &harmony.id,
        &READY,
        "The new version did not start.",
    )
    .map_err(|e| {
        if is_newer_database(&e.0) {
            Error(format!(
                "{} is older than the version in use, and cannot read its database.",
                offer.to.image
            ))
        } else {
            e
        }
    })
}

/// The files compose takes by itself: with `-f` it does not look for them.
fn compose_files(offer: &Offer) -> Vec<String> {
    if let Some(own) = offer
        .stack
        .env
        .get("COMPOSE_FILE")
        .filter(|f| !f.is_empty())
    {
        return own.split(':').map(str::to_owned).collect();
    }
    let mut files = vec![render::COMPOSE.to_owned()];
    let own = [
        "compose.override.yaml",
        "compose.override.yml",
        "docker-compose.override.yml",
        "docker-compose.override.yaml",
    ];
    let own = own.iter().find(|f| offer.stack.dir.join(f).exists());
    files.extend(own.map(|f| (*f).to_owned()));
    files
}

/// Nobody has reached the new version: the old one comes back with the data from before.
fn go_back(cx: &Context, offer: &Offer, made: &backup::Backup, why: &Error) -> Error {
    let cx = Context {
        cancel: &NEVER,
        ..*cx
    };
    let dir = &offer.stack.dir;
    cx.step("The new version did not come up. Going back to the old one");
    let prepared = restore::Prepared {
        file: made.path.clone(),
        dir: dir.clone(),
        manifest: made.manifest.clone(),
        present: Some(restore::Present {
            domain: offer.stack.domain.clone(),
            running: true,
        }),
    };
    match restore::run_held(&cx, &prepared, &restore::Options::default()) {
        Ok(back) => Error(format!(
            "{why}\n\n\
             The old version is running again, with all its data: {}.\n\
             What the new version made of the data is not needed any more. Remove it with:\n  {}",
            offer.from.image,
            back.remove.join("\n  ")
        )),
        Err(e) => Error(format!(
            "{why}\n\n\
             Going back to the old version failed too, so the server is not running:\n{e}\n\
             All data is in the backup. When the problem is solved, run:\n  \
             harmony-deploy restore {} --dir {} --up",
            made.path.display(),
            dir.display()
        )),
    }
}

impl Offer {
    /// The names of the other files that change, for example because this harmony-deploy is newer.
    pub fn changed_files(&self) -> Vec<&str> {
        let changed = self.plan.files.iter().filter(|f| self.plan.is_written(f));
        changed.map(|f| f.path).collect()
    }
}
