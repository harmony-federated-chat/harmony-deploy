// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Another version of Harmony, and of what this harmony-deploy brings along. A new version
//! changes the database, and an old one cannot read that any more. So going back needs the
//! backup from just before, and that is only right as long as nobody has written anything new:
//! the new version first starts behind a closed door.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::backup::{self, exact, image_of, split_tag};
use super::engine::{Container, Engine};
use super::restore::{self, READY, down, is_newer_database, start, wait, wait_until_ready};
use super::unfinished::{self, Stage, Unfinished, Upgrade, Way};
use super::{Context, Service, Stack, archive, images};
use crate::answers::Answers;
use crate::plan::{Allow, Firewall, OVERRIDES, Plan, plan, saved_answers};
use crate::{Error, Result, apply, env_file, io_error, render};

/// Compose settings for the start behind a closed door.
pub(crate) const TRIAL: &str = ".harmony-deploy-trial.yaml";
/// What it sets for Harmony and for Pocket ID.
pub(crate) const CLOSED: &str = "HARMONY_LISTEN=127.0.0.1:8080";
pub(crate) const CLOSED_POCKET_ID: &str = "PORT=14711";

/// What would be done. Nothing has been changed, only the new image was fetched.
pub struct Offer {
    pub stack: Stack,
    pub from: Version,
    pub to: Version,
    /// The files that change.
    pub plan: Plan,
    /// The version is the one that runs, and no file changes what runs.
    pub up_to_date: bool,
    /// The rules of `plan.firewall` are in place. Set it when they changed: [`run`] refuses before.
    pub firewall_ready: bool,
    names: Names,
}

/// The services as they are called in the new files.
struct Names {
    harmony: String,
    pocket_id: String,
}

impl Names {
    fn of(a: &Answers) -> Self {
        Self {
            harmony: a.harmony_service(),
            pocket_id: a.pocket_id_service(),
        }
    }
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
    if let Some(u) = unfinished::find(cx, dir)? {
        return Err(u.error(dir));
    }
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
            (_, tag)
                if answers.image.starts_with("sha256:")
                    || tag.is_none() && answers.image.contains('@') =>
            {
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
    cx.check_cancel()?;
    // Going back needs it, and the tag may just have got another one.
    if restore::fetch(&engine, &now.exact).is_err() {
        cx.check_cancel()?;
        return Err(Error(format!(
            "The image of the version that runs ({}) is not on this machine any more, so there would \
             be no way back. Nothing was changed.\nMake a backup, and then start the new version \
             yourself, or get the old image again.",
            now.exact
        )));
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
    fetch_all(cx, &engine, &plan)?;
    let only_names = plan
        .files
        .iter()
        .filter(|f| plan.is_written(f))
        .all(|f| f.path == render::ENV || f.path == crate::answers::FILE);
    Ok(Offer {
        up_to_date: from.id == to.id && only_names,
        firewall_ready: false,
        names: Names::of(&answers),
        stack,
        from,
        to,
        plan,
    })
}

/// Everything the new files start: what cannot be fetched has to show while the server runs.
fn fetch_all(cx: &Context, engine: &Engine, plan: &Plan) -> Result<()> {
    let new = |path: &str| plan.files.iter().find(|f| f.path == path);
    let env = env_file::parse(new(render::ENV).map_or("", |f| &f.text));
    let mut all = images(new(render::COMPOSE).map_or("", |f| &f.text), &env);
    for file in OVERRIDES {
        let own = crate::plan::read(&plan.dir.join(file))?.unwrap_or_default();
        all.extend(images(&own, &env));
    }
    for image in all {
        if engine.has_image(&image) {
            continue;
        }
        cx.step(&format!("Getting {image}"));
        engine
            .pull(&image)
            .map_err(|e| Error(format!("{e}\nNothing was changed.")))?;
    }
    Ok(())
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
    let project = Stack::find(dir)?.map(|s| s.project).unwrap_or_default();
    let engine = match Engine::with_project(cx, dir, &project) {
        Ok(engine) => engine,
        // As below: a server that is there says itself what is wrong, when it starts.
        Err(_) if there.is_some() => return Ok(image.to_owned()),
        Err(e) => return Err(Error(format!("{e}\nNothing was written."))),
    };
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
    unfinished::refuse(cx, dir)?;
    if offer.up_to_date {
        apply::write_files(&offer.plan)?;
        return Ok(Upgraded { backup: None });
    }
    let other_rules = |f: &Firewall| f.changed && !offer.firewall_ready;
    if offer.plan.firewall.as_ref().is_some_and(other_rules) {
        return Err(Error(
            "Nothing was changed. The firewall needs other rules before the new files count. When \
             they are in place, run again with --firewall-ready."
                .into(),
        ));
    }
    let (engine, containers) = stack.engine(cx)?;
    let engine_end = engine.to_the_end();
    // Nothing may be missing for the way back when it is needed.
    backup::check_room(cx, stack, &containers, &engine)?;
    cx.check_cancel()?;

    let nothing = |e: Error| Error(format!("{e}\nNothing was changed."));
    let place = engine_end.place().map_err(nothing)?;
    let shut = Shut::new(&engine_end, stack).map_err(nothing)?;

    // From here on nobody can write, unless somebody starts it by hand: going back loses nothing.
    cx.step("Closing the server");
    let mut u = Unfinished {
        engine: engine.name().to_owned(),
        place,
        upgrade: Some(Upgrade {
            stage: Stage::Closing,
            from: offer.from.image.clone(),
            to: offer.to.image.clone(),
            backup: None,
        }),
        exchange: None,
    };
    let reopen = |e: Error| {
        let again = open_again(&engine_end, stack, &containers)
            .and_then(|()| wait_until_ready(&cx.to_the_end(), &engine_end, dir))
            .and_then(|()| Unfinished::clear(dir));
        Error(match again {
            Ok(()) => format!("{e}\nThe upgrade was not begun. The server runs as before."),
            Err(again) => format!(
                "{e}\nThe upgrade was not begun, but not everything is as before: {again}\nWhen that is \
                 solved, run:\n  harmony-deploy recover --back --dir {}",
                apply::quoted(dir)
            ),
        })
    };
    u.save(dir)?;
    let open = [&["stop"][..], &closable(stack, &containers, true)].concat();
    // Not cut short by Ctrl-C: docker goes on with it when nobody waits for the answer, and would
    // stop them after we have started them again.
    engine_end.ask(&open).map_err(reopen)?;
    cx.check_cancel().map_err(reopen)?;
    let made = backup::make_held(cx, stack, &backup::Options::default()).map_err(reopen)?;
    cx.check_cancel().map_err(reopen)?;
    cx.step(&format!("The backup is in {}", made.path.display()));
    if let Some(up) = &mut u.upgrade {
        up.stage = Stage::Changing;
        up.backup = Some(made.path.clone());
    }
    u.save(dir).map_err(reopen)?;
    change(cx, &engine, dir, &offer.plan, &offer.names, u, Some(&shut))?;
    // The server runs: that is no reason to fail.
    let _ = super::mark_started(dir);
    Ok(Upgraded {
        backup: Some(made.path),
    })
}

/// Harmony and Pocket ID, as far as they run (or not).
fn closable<'c>(stack: &Stack, containers: &'c [Container], running: bool) -> Vec<&'c str> {
    containers
        .iter()
        .filter(|c| c.running == running)
        .filter(|c| {
            stack.is(&c.service, Service::Harmony) || stack.is(&c.service, Service::PocketId)
        })
        .map(|c| c.id.as_str())
        .collect()
}

/// `containers`: the ones to start, as they were before they were stopped.
fn open_again(engine: &Engine, stack: &Stack, containers: &[Container]) -> Result<()> {
    let ids = closable(stack, containers, true);
    engine.ask(&[&["start"][..], &ids].concat()).map(drop)
}

/// The containers as they are when the server is closed. A start by hand gives others, or starts
/// these again, and what people wrote then may not be in the backup.
struct Shut {
    project: String,
    /// All of them, and when Harmony and Pocket ID were started: a stop does not change that.
    all: Vec<String>,
    started: Vec<(String, String)>,
}

impl Shut {
    /// Just before they are stopped.
    fn new(engine: &Engine, stack: &Stack) -> Result<Self> {
        let containers = engine.containers(&stack.project)?;
        let mut started = Vec::new();
        for running in [true, false] {
            for id in closable(stack, &containers, running) {
                started.push((id.to_owned(), started_at(engine, id)?));
            }
        }
        Ok(Self {
            project: stack.project.clone(),
            all: containers.into_iter().map(|c| c.id).collect(),
            started,
        })
    }

    /// Whether nobody has started anything since.
    fn holds(&self, engine: &Engine) -> Result<bool> {
        let now = engine.containers(&self.project)?;
        if now.len() != self.all.len() || now.iter().any(|c| !self.all.contains(&c.id)) {
            return Ok(false);
        }
        for (id, at) in &self.started {
            let is_running = now.iter().any(|c| c.id == *id && c.running);
            if is_running || started_at(engine, id)? != *at {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn started_at(engine: &Engine, id: &str) -> Result<String> {
    engine.ask(&["container", "inspect", "-f", "{{.State.StartedAt}}", id])
}

/// From the first change to the open server, or back. `shut`: from just before the backup, in this
/// run. Without it, or when it does not hold any more, somebody may have started the server by hand
/// and written in it, and nothing goes back by itself.
fn change(
    cx: &Context,
    engine: &Engine,
    dir: &Path,
    plan: &Plan,
    names: &Names,
    u: Unfinished,
    shut: Option<&Shut>,
) -> Result<()> {
    let written = apply::write_files(plan);
    // The last moment: the trial makes other containers of them.
    let closed = shut.is_some_and(|s| s.holds(&engine.to_the_end()).unwrap_or(false));
    let tried = written.and_then(|_| {
        cx.step("Starting the new version, closed to everybody");
        let to = u.upgrade.as_ref().map_or("", |up| &up.to);
        try_new(cx, engine, dir, names, to)
    });
    if let Err(e) = tried {
        if closed && !unfinished::may_be_used(&engine.to_the_end(), dir).unwrap_or(true) {
            return Err(go_back(cx, dir, u, &e));
        }
        let dir = apply::quoted(dir);
        return Err(Error(format!(
            "The new version did not come up.\n{e}\n\n\
             People may have used the server since the backup, so nothing was put back. When the \
             problem is solved, try it again:\n  harmony-deploy recover --finish --dir {dir}\n\
             Or go back to the old version with the data of the backup. Everything written since is \
             moved aside, and the output says where:\n  harmony-deploy recover --back --dir {dir}"
        )));
    }
    cx.step("It works. Opening the server");
    open(&cx.to_the_end(), &engine.to_the_end(), dir, u)
}

/// From here on people use it, and nothing goes back by itself.
fn open(cx: &Context, engine: &Engine, dir: &Path, mut u: Unfinished) -> Result<()> {
    if let Some(up) = &mut u.upgrade {
        up.stage = Stage::Opening;
    }
    let opened = (|| {
        u.save(dir)?;
        if engine.is_podman() {
            let project = Stack::open(dir)?.project;
            down(engine, dir, &engine.containers(&project)?)?;
        }
        start(engine, dir)?;
        wait_until_ready(cx, engine, dir)
    })();
    opened.map_err(|e| {
        let dir = apply::quoted(dir);
        Error(format!(
            "The new version works with your data, but the server did not start completely.\n{e}\n\
             People may have used it already, so nothing was put back. When the problem is solved, \
             start it:\n  harmony-deploy recover --finish --dir {dir}\n\
             Or go back to the old version. Everything written since the backup is moved aside:\n  \
             harmony-deploy recover --back --dir {dir}"
        ))
    })?;
    Unfinished::clear(dir)
}

/// What was cut off, finished or taken back.
pub(crate) fn recover(
    cx: &Context,
    engine: &Engine,
    dir: &Path,
    u: Unfinished,
    way: Way,
) -> Result<String> {
    let stage = u.upgrade.as_ref().map(|up| up.stage);
    if stage == Some(Stage::Closing) {
        let stack = Stack::open(dir)?;
        let containers = engine.containers(&stack.project)?;
        let stopped = closable(&stack, &containers, false);
        if closable(&stack, &containers, true).is_empty() && stopped.is_empty() {
            start(engine, dir)?;
        } else if !stopped.is_empty() {
            engine.ask(&[&["start"][..], &stopped].concat())?;
        }
        wait_until_ready(cx, engine, dir)?;
        Unfinished::clear(dir)?;
        return Ok("The server runs as before the upgrade.".into());
    }
    if way == Way::Back {
        let back = put_back(cx, dir, u, true)?;
        return Ok(format!(
            "The old version is running again, with the data of the backup.\n\
             What was there until now, with everything that people wrote since the backup, is in:\n  \
             {}\nIt is nowhere else. Only if you do not want it any more:\n  {}",
            back.aside.join("\n  "),
            back.remove.join("\n  ")
        ));
    }
    let up = u.upgrade.clone().ok_or_else(|| Error("?".into()))?;
    if stage == Some(Stage::Opening) {
        open(cx, engine, dir, u)?;
    } else {
        let mut answers = saved_answers(dir)?.unwrap_or_default();
        answers.image.clone_from(&up.to);
        let plan = plan(dir, &answers, Allow::default())?;
        if let Some(f) = plan.conflicts().next() {
            return Err(Error(format!(
                "Somebody edited {} since. Nothing was changed. Put it back, or go back with\n  \
                 harmony-deploy recover --back --dir {}",
                f.path,
                apply::quoted(dir)
            )));
        }
        // Somebody has started the new version already, and people use it.
        if !plan.files.iter().any(|f| plan.is_written(f)) && runs(engine, dir, &up.to)? {
            Unfinished::clear(dir)?;
            return Ok(format!("The new version is running already: {}.", up.to));
        }
        fetch_all(cx, engine, &plan)?;
        change(cx, engine, dir, &plan, &Names::of(&answers), u, None)?;
    }
    Ok(format!("The new version is running: {}.", up.to))
}

/// Whether the server is open with this image.
fn runs(engine: &Engine, dir: &Path, image: &str) -> Result<bool> {
    if !unfinished::is_open(engine, dir)? {
        return Ok(false);
    }
    let stack = Stack::open(dir)?;
    let containers = engine.containers(&stack.project)?;
    let Some(harmony) = stack.container(&containers, Service::Harmony) else {
        return Ok(false);
    };
    let format = "{{.Config.Image}}|{{.Image}}";
    let said = engine.ask(&["container", "inspect", "-f", format, &harmony.id])?;
    let id = said.trim().rsplit('|').next().unwrap_or_default();
    Ok(id.trim_start_matches("sha256:") == version(engine, image)?.id)
}

/// Harmony listens only inside its own container, and Pocket ID at another port than the one that
/// is published and that proxies know: Harmony reaches it, and nobody from outside does. Harmony
/// makes its changes to the database before it listens at all.
fn try_new(cx: &Context, engine: &Engine, dir: &Path, names: &Names, to: &str) -> Result<()> {
    let stack = Stack::open(dir)?;
    let trial = dir.join(TRIAL);
    let text = format!(
        "# Made by harmony-deploy for the first start of a new version. It can be removed.\n\
         services:\n  {}:\n    restart: \"no\"\n    environment:\n      \
         HARMONY_LISTEN: \"127.0.0.1:8080\"\n      \
         HARMONY_POCKET_ID_URL: \"http://{pocket_id}:14711\"\n    \
         logging:\n      driver: {}\n  \
         {pocket_id}:\n    environment:\n      PORT: \"14711\"\n",
        names.harmony,
        engine.log_driver(),
        pocket_id = names.pocket_id
    );
    fs::write(&trial, text).map_err(|e| io_error("write", &trial, &e))?;
    if engine.is_podman() {
        down(engine, dir, &engine.containers(&stack.project)?)?;
    }
    let mut args: Vec<String> = Vec::new();
    for file in compose_files(&stack).into_iter().chain([TRIAL.to_owned()]) {
        args.extend(["-f".to_owned(), file]);
    }
    args.extend(["up", "-d", &names.harmony].map(str::to_owned));
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let up = engine.compose(dir, &args).limit(cx.patience).output();
    // What Harmony itself says is worth more than what compose says.
    let containers = engine.containers(&stack.project)?;
    let Some(harmony) = stack.container(&containers, Service::Harmony) else {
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
                "{to} is older than the version in use, and cannot read its database."
            ))
        } else {
            e
        }
    })?;
    wait_for_sign_in(cx, engine, &harmony.id)?;
    // One that ends after some seconds, again and again, is ready in between.
    let begun = || {
        let format = "{{.State.StartedAt}} {{.RestartCount}}";
        engine.ask(&["container", "inspect", "-f", format, &harmony.id])
    };
    let before = begun()?;
    std::thread::sleep(STEADY);
    if begun()? == before
        && engine
            .ask(&[&["exec", &harmony.id], &READY[..]].concat())
            .is_ok()
    {
        return Ok(());
    }
    cx.check_cancel()?;
    Err(Error(format!(
        "The new version started, and ended again. It says:\n{}",
        engine.log(&harmony.id)
    )))
}

/// Harmony sets up Pocket ID when it is ready already, and only its log says how that went.
fn wait_for_sign_in(cx: &Context, engine: &Engine, harmony: &str) -> Result<()> {
    let begin = Instant::now();
    loop {
        let said = engine.last_lines(harmony, "1000");
        let says = |text: &str| said.contains(text);
        if says("identity provider setup done") || says("skipping identity provider setup") {
            return Ok(());
        }
        let is_late = begin.elapsed() > SIGN_IN;
        if says("identity provider setup failed") || is_late && says("Pocket ID not ready") {
            return Err(Error(format!(
                "The new version started, but nobody could sign in: it does not get on with Pocket \
                 ID. It says:\n{}",
                engine.log(harmony)
            )));
        }
        // Another version may say it in other words.
        if is_late {
            return Ok(());
        }
        cx.check_cancel()?;
        std::thread::sleep(STEADY.min(Duration::from_secs(1)));
    }
}

/// How long it may take to set up Pocket ID, which is healthy by then.
const SIGN_IN: Duration = Duration::from_secs(if cfg!(debug_assertions) { 1 } else { 60 });

/// How long the new version has to keep running before it is opened.
const STEADY: Duration = Duration::from_millis(if cfg!(debug_assertions) { 100 } else { 8000 });

/// The files compose takes by itself: with `-f` it does not look for them.
fn compose_files(stack: &Stack) -> Vec<String> {
    if let Some(own) = stack.env.get("COMPOSE_FILE").filter(|f| !f.is_empty()) {
        return own.split(':').map(str::to_owned).collect();
    }
    let mut files = vec![render::COMPOSE.to_owned()];
    let own = [
        "compose.override.yaml",
        "compose.override.yml",
        "docker-compose.override.yml",
        "docker-compose.override.yaml",
    ];
    let own = own.iter().find(|f| stack.dir.join(f).exists());
    files.extend(own.map(|f| (*f).to_owned()));
    files
}

/// Nobody has reached the new version: the old one comes back with the data from before.
fn go_back(cx: &Context, dir: &Path, u: Unfinished, why: &Error) -> Error {
    // The same engine: by now the containers may be gone, and another one would look as good.
    let used = u.engine.clone();
    let cx = &Context {
        engine: cx.engine.or(Some(&used)),
        ..*cx
    };
    cx.step("The new version did not come up. Going back to the old one");
    let up = u.upgrade.clone();
    let (from, backup) = up.map_or_else(Default::default, |up| (up.from, up.backup));
    match put_back(cx, dir, u, false) {
        Ok(back) => Error(format!(
            "{why}\n\n\
             The old version is running again, with all its data: {from}.\n\
             What the new version made of the data is not needed any more. Remove it with:\n  {}",
            back.remove.join("\n  ")
        )),
        Err(e) => {
            let next = Unfinished::find(dir).ok().flatten();
            Error(format!(
                "{why}\n\n\
                 Going back to the old version failed too, so the server is not running:\n{e}\n\n\
                 The uploads and the server's key are still in their place. The database and the data \
                 of Pocket ID are in the backup {}.\n{}",
                backup.unwrap_or_default().display(),
                next.map_or_else(String::new, |u| u.error(dir).0)
            ))
        }
    }
}

/// `check_it`: read the whole backup first, because it was not made in this run.
fn put_back(cx: &Context, dir: &Path, u: Unfinished, check_it: bool) -> Result<restore::Restored> {
    let cx = cx.to_the_end();
    let file = u.upgrade.as_ref().and_then(|up| up.backup.clone());
    let file = file.ok_or_else(|| Error("There is no backup to go back to.".into()))?;
    let manifest = if check_it {
        archive::check(&cx, &file)?
    } else {
        archive::manifest(&file)?
    };
    let prepared = restore::Prepared {
        file,
        dir: dir.to_owned(),
        manifest,
        present: None,
        firewall: None,
        listen_missing: None,
    };
    restore::take_back(&cx, &prepared, u)
}

impl Offer {
    /// The names of the other files that change, for example because this harmony-deploy is newer.
    pub fn changed_files(&self) -> Vec<&str> {
        let changed = self.plan.files.iter().filter(|f| self.plan.is_written(f));
        changed.map(|f| f.path).collect()
    }
}
