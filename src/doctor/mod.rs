// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `doctor`: finds out why a server does not work, and says what to do. It only reads and
//! asks. The checks go from causes to symptoms, and one that cannot work because an earlier
//! one failed says so.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

use crate::answers::{self, Answers};
use crate::plan::{project, saved_answers};
use crate::proxy::Kind;
use crate::{Error, Result, env_file, net, render};

mod folder;
pub mod http;
mod names;
mod services;
pub mod sources;
mod stun;
pub mod system;
mod text;
mod voice;
mod web;

use sources::{Container, Sources};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// Worth knowing, not a fault.
    Note,
    Problem,
    /// It cannot be told from here.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Folder,
    Services,
    Machine,
    Names,
    Web,
    Voice,
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    /// `group.what`, for programs.
    pub id: String,
    pub group: Group,
    pub status: Status,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn has_problems(&self) -> bool {
        self.checks.iter().any(|c| c.status == Status::Problem)
    }
}

impl Check {
    fn new(id: &str, status: Status, message: String, fix: Option<String>) -> Self {
        let group = match id.split('.').next() {
            Some("folder") => Group::Folder,
            Some("services") => Group::Services,
            Some("machine") => Group::Machine,
            Some("names") => Group::Names,
            Some("web") => Group::Web,
            _ => Group::Voice,
        };
        Self {
            id: id.to_owned(),
            group,
            status,
            message,
            fix,
        }
    }

    fn ok(id: &str, message: impl Into<String>) -> Self {
        Self::new(id, Status::Ok, message.into(), None)
    }

    fn note(id: &str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::new(id, Status::Note, message.into(), Some(fix.into()))
    }

    fn problem(id: &str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::new(id, Status::Problem, message.into(), Some(fix.into()))
    }

    fn unknown(id: &str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::new(id, Status::Unknown, message.into(), Some(fix.into()))
    }
}

/// What the checks look at.
struct Look<'a> {
    dir: &'a Path,
    a: Answers,
    env: BTreeMap<String, String>,
    /// `.env` can be read, so it is known what is secret.
    env_readable: bool,
    hidden: text::Hidden,
    sources: Sources<'a>,
    /// The stack's containers, if the engine told.
    containers: Option<Vec<Container>>,
    /// Services that do not run, or are unhealthy.
    down: BTreeSet<String>,
    /// Services that run, but are not ready yet.
    starting: BTreeSet<String>,
    /// Every name and what it resolves to.
    addresses: BTreeMap<String, std::result::Result<Vec<IpAddr>, String>>,
}

fn v4(ip: IpAddr) -> Option<Ipv4Addr> {
    match ip {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

impl Look<'_> {
    /// The IPv4 addresses first, as they are the ones that have to work.
    fn lookup(&self, name: &str) -> Vec<IpAddr> {
        let mut all = match self.addresses.get(name) {
            Some(Ok(all)) => all.clone(),
            _ => Vec::new(),
        };
        all.sort_by_key(IpAddr::is_ipv6);
        all
    }

    /// The first address of a name, with a port.
    fn at(&self, name: &str, port: u16) -> Option<SocketAddr> {
        self.lookup(name)
            .first()
            .map(|ip| SocketAddr::new(*ip, port))
    }

    fn compose(&self) -> String {
        format!(
            "cd {} && {} compose",
            text::quoted(self.dir),
            self.sources.engine.name()
        )
    }

    /// Our own command for this folder.
    fn command(&self, what: &str, options: &str) -> String {
        let dir = text::quoted(self.dir);
        let engine = if options.contains("--up") {
            self.sources.engine.flag()
        } else {
            String::new()
        };
        format!("harmony-deploy {what} --dir {dir} {options}{engine}")
            .trim_end()
            .to_owned()
    }

    /// The public addresses that this machine has itself.
    fn own_public(&self) -> Vec<Ipv4Addr> {
        let host = self.sources.host;
        let others = host.addresses().into_iter().filter_map(v4);
        let mut all: Vec<_> = host.public_ip().into_iter().collect();
        for ip in others.filter(|ip| net::is_public(*ip)) {
            if !all.contains(&ip) {
                all.push(ip);
            }
        }
        all
    }

    /// The addresses the internet should find this machine at, as far as that is known: its own,
    /// or at home the one that voice is told.
    fn expected(&self) -> Vec<Ipv4Addr> {
        let own = self.own_public();
        if !own.is_empty() {
            return own;
        }
        self.voice_addresses()
            .into_iter()
            .filter(|ip| net::is_public(*ip))
            .collect()
    }

    /// What `voice.public_ips` stands for.
    fn voice_addresses(&self) -> Vec<Ipv4Addr> {
        if !self.a.has_voice() {
            return Vec::new();
        }
        let all = self.a.voice.public_ips.iter();
        all.flat_map(|ip| match ip.parse() {
            Ok(ip) => vec![ip],
            Err(_) => self.lookup(ip).into_iter().filter_map(v4).collect(),
        })
        .collect()
    }

    /// Whether a connection to the first address of `name` does not leave this machine.
    fn is_own(&self, name: &str) -> bool {
        let own = self.sources.host.addresses();
        self.lookup(name).first().is_some_and(|ip| {
            ip.is_loopback()
                || own.contains(ip)
                || v4(*ip).is_some_and(|ip| self.own_public().contains(&ip))
        })
    }

    /// Whether the proxy for the web names is on this machine.
    fn has_proxy_here(&self) -> bool {
        matches!(
            self.a.proxy.kind,
            Kind::Caddy | Kind::Host | Kind::Container
        )
    }

    /// Whether `name` is the domain next to a web address of its own, and leads to another
    /// machine as far as can be seen. That is allowed: a website may be there.
    fn is_website(&self, name: &str) -> bool {
        if !self.a.has_web_host() || name != self.a.domain {
            return false;
        }
        let ours = self.lookup(self.a.web_host());
        let expected = self.expected();
        !self.lookup(name).iter().any(|ip| {
            ours.contains(ip)
                || v4(*ip).is_some_and(|ip| expected.contains(&ip) || !net::is_public(ip))
        })
    }

    /// Whether a router may answer in place of what `name` leads to: this machine is at home,
    /// and the name leads there, or may do so. Many routers take connections from inside to
    /// their public address for themselves.
    fn router_may_answer(&self, name: &str) -> bool {
        if !self.own_public().is_empty() || self.is_website(name) {
            return false;
        }
        let expected = self.expected();
        let home = self
            .lookup(name)
            .into_iter()
            .filter_map(v4)
            .any(|ip| expected.contains(&ip));
        match self.a.proxy.kind {
            Kind::Caddy | Kind::Host | Kind::Container => true,
            Kind::Remote => home || expected.is_empty(),
            Kind::Tunnel => home,
        }
    }

    fn names(&self) -> Vec<String> {
        let mut all = vec![
            self.a.domain.clone(),
            self.a.web_host().to_owned(),
            self.a.auth_host(),
        ];
        if self.a.has_coturn() {
            all.push(self.a.turn_host());
        }
        all.sort();
        all.dedup();
        all
    }
}

/// Looks at the server in `dir`. `progress` hears which group is next. An error means that
/// there is nothing to look at.
pub fn run(dir: &Path, sources: &Sources<'_>, progress: &(dyn Fn(Group) + Sync)) -> Result<Report> {
    if let Some(check) = folder::half_reset(dir) {
        progress(Group::Folder);
        return Ok(Report {
            checks: vec![check],
        });
    }
    let (dir, a) = open(dir)?;
    let env = fs::read_to_string(dir.join(render::ENV));
    let env_readable = env.is_ok();
    let env = env_file::parse(&env.unwrap_or_default());
    progress(Group::Folder);
    let mut checks = Vec::from_iter(folder::unfinished(&dir));
    let a = match a {
        Ok(a) => a,
        Err(check) => {
            let rest = Check::unknown(
                "services.all",
                "Nothing else can be checked without the answers of this folder.",
                "Repair that file first, then run doctor again.",
            );
            checks.extend([check, rest]);
            return Ok(Report { checks });
        }
    };
    let mut look = Look {
        dir: &dir,
        a,
        hidden: text::Hidden::of(&env),
        env,
        env_readable,
        sources: *sources,
        containers: None,
        down: BTreeSet::new(),
        starting: BTreeSet::new(),
        addresses: BTreeMap::new(),
    };
    checks.extend(folder::checks(&look));
    progress(Group::Services);
    checks.extend(services::checks(&mut look));
    if Instant::now() < sources.until {
        over_the_network(&mut look, &mut checks, progress)?;
    } else {
        for group in ["machine", "names", "web", "voice"] {
            checks.push(Check::unknown(
                &format!("{group}.all"),
                "This was not looked at: what came before took too long.",
                "Solve that first, then run doctor again.",
            ));
        }
    }
    wait_for_starting(&mut checks, &look.starting);
    for check in &mut checks {
        for text in [&mut check.message].into_iter().chain(&mut check.fix) {
            *text = look.hidden.hide(&text::plain(text));
        }
    }
    Ok(Report { checks })
}

/// The checks that wait for answers from elsewhere. They take the longest: all at once.
fn over_the_network(
    look: &mut Look<'_>,
    checks: &mut Vec<Check>,
    progress: &(dyn Fn(Group) + Sync),
) -> Result<()> {
    let failed = |_| Error("A check failed in an unexpected way. Please report this.".into());
    progress(Group::Machine);
    let dns = look.sources.dns;
    let mut names = look.names();
    if look.a.has_voice() {
        let told = look.a.voice.public_ips.iter();
        names.extend(told.filter(|n| n.parse::<IpAddr>().is_err()).cloned());
        names.sort();
        names.dedup();
    }
    look.addresses = std::thread::scope(|s| {
        let asked: Vec<_> = names
            .iter()
            .map(|name| (name, s.spawn(|| dns.lookup(name))))
            .collect();
        asked
            .into_iter()
            .map(|(name, answer)| {
                let answer = answer
                    .join()
                    .unwrap_or_else(|_| Err("the lookup failed".into()));
                (name.clone(), answer)
            })
            .collect()
    });
    let look = &*look;
    let (machine, web, voice) = std::thread::scope(|s| {
        let machine = s.spawn(|| services::machine(look));
        let web = s.spawn(|| web::checks(look));
        let voice = s.spawn(|| voice::checks(look));
        (machine.join(), web.join(), voice.join())
    });
    let machine = machine.map_err(failed)?;
    let (mut web, mut voice) = (web.map_err(failed)?, voice.map_err(failed)?);
    let clock_is_wrong = machine
        .iter()
        .any(|c| c.id == "machine.clock" && c.status == Status::Problem);
    checks.extend(machine);
    progress(Group::Names);
    if look.a.has_voice() {
        // After the first one, about the media port.
        voice.checks.insert(1, voice::address(look, &web, &voice));
    }
    let names = names::checks(look, &web, &voice);
    let mut later = |id: &str, message: String, fix: &str| {
        let mut all = web.checks.iter_mut().chain(&mut voice.checks);
        if let Some(at) = all.find(|c| c.id == id && c.status == Status::Problem) {
            *at = Check::unknown(id, message, fix);
        }
    };
    // What fails because a name is wrong is not a fault of its own.
    for (name, check) in web.about.iter().chain(&voice.about) {
        if names.wrong.contains(name) {
            later(
                check,
                format!("This cannot be checked until {name} points here (see Names)."),
                "Correct the DNS record first, then run doctor again.",
            );
        }
    }
    if clock_is_wrong {
        for check in web.dated.iter().chain(&voice.dated) {
            later(
                check,
                "The dates of a certificate say nothing until the clock is right (see Machine)."
                    .to_owned(),
                "Set the clock first, then run doctor again.",
            );
        }
    }
    checks.extend(names.checks);
    progress(Group::Web);
    checks.extend(web.checks);
    progress(Group::Voice);
    checks.extend(voice.checks);
    if look.containers.as_ref().is_some_and(Vec::is_empty) {
        not_visible(checks, web.alive || voice.alive);
    }
    Ok(())
}

/// What the groups that ask over the network find out.
#[derive(Default)]
struct Asked {
    checks: Vec<Check>,
    /// Names that led to this server.
    reached: BTreeSet<String>,
    /// Names where something answers with a good certificate for them.
    answered: BTreeSet<String>,
    /// Which check depends on which name.
    about: Vec<(String, &'static str)>,
    /// Checks whose problem is a date.
    dated: Vec<&'static str>,
    /// The server answers, through its names or on this machine.
    alive: bool,
}

/// What does not work while something is still starting may work in a minute.
fn wait_for_starting(checks: &mut [Check], starting: &BTreeSet<String>) {
    if starting.is_empty() {
        return;
    }
    let names: Vec<_> = starting.iter().map(String::as_str).collect();
    let waiting = [
        "web.ready",
        "web.discovery",
        "web.signin",
        "web.websocket",
        "voice.media",
        "voice.turn",
        "voice.turns",
    ];
    for check in checks {
        if check.status == Status::Problem && waiting.contains(&check.id.as_str()) {
            check.status = Status::Unknown;
            check.message = format!("{} (still starting: {})", check.message, names.join(", "));
            check.fix = Some("Run doctor again in a minute.".to_owned());
        }
    }
}

/// Without any container: an engine shows only those of its own user. If the server answers
/// all the same, they are there.
fn not_visible(checks: &mut [Check], answers: bool) {
    const HINT: &str = "If another user started the stack (root, for example), run doctor as \
                        that one, or with sudo.";
    for check in checks {
        let about = check.id.starts_with("services.")
            || check.id == "machine.ports"
            || (check.id == "folder.data" && check.message.contains(folder::NO_VOLUMES));
        if !about || check.status != Status::Problem {
            continue;
        }
        // An engine that did not answer keeps its own words: they are the cause.
        if answers && check.message.contains(CANNOT_BE_USED) {
            check.status = Status::Unknown;
            check.fix = Some(HINT.to_owned());
        } else if answers {
            check.status = Status::Unknown;
            check.message = "The server answers, but this user's engine does not show its \
                             containers."
                .to_owned();
            check.fix = Some(HINT.to_owned());
        } else {
            let fix = check.fix.take().unwrap_or_default();
            check.fix = Some(format!("{HINT} Otherwise: {fix}"));
        }
    }
}

/// In what is said about an engine that did not answer.
pub(super) const CANNOT_BE_USED: &str = "with compose cannot be used";

const AS_OWNER: &str = "Run doctor as the owner of the folder, or with sudo.";

/// The folder and its answers. Answers that cannot be read are a fault to report.
fn open(dir: &Path) -> Result<(PathBuf, std::result::Result<Answers, Check>)> {
    let file = dir.join(answers::FILE);
    if file
        .try_exists()
        .is_err_and(|e| e.kind() == ErrorKind::PermissionDenied)
    {
        return Err(Error(format!(
            "You may not look into {}. {AS_OWNER}",
            dir.display()
        )));
    }
    if !file.exists() && !dir.join(render::COMPOSE).exists() {
        return Err(Error(format!(
            "There is no Harmony server in {}.\nGive its folder with --dir.",
            dir.display()
        )));
    }
    let answers = saved_answers(dir).and_then(|a| {
        let mut a = a.ok_or_else(|| Error(format!("{} is missing", answers::FILE)))?;
        if a.project.is_empty() {
            a.project = project(dir)?;
        }
        match a.problems().first() {
            Some(p) => Err(Error(format!("{}: {}", p.field, p.message))),
            None => Ok(a),
        }
    });
    let denied = fs::File::open(&file).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied);
    let answers = answers.map_err(|e| {
        if denied {
            let message = format!("You may not read {}.", answers::FILE);
            return Check::unknown("folder.files", message, AS_OWNER);
        }
        Check::problem(
            "folder.files",
            format!("{} cannot be used: {e}", answers::FILE),
            "Correct it, or take it from a backup, or run harmony-deploy init again.",
        )
    });
    Ok((dir.to_owned(), answers))
}

/// Whether a certificate should have been renewed by now: less than a fifth of its time is
/// left. Those who get them renew at a third, whether they last twelve hours or ninety days.
/// One for a year or more is often renewed by hand, late: two weeks are enough.
fn overdue((from, to): (u64, u64), now: u64) -> bool {
    to.saturating_sub(now) < (to.saturating_sub(from) / 5).min(14 * 86_400)
}

/// `3 days`, or `11 hours` when it is less than two days.
fn left(to: u64, now: u64) -> String {
    let seconds = to.saturating_sub(now);
    if seconds < 2 * 86_400 {
        format!("{} hours", seconds / 3600)
    } else {
        format!("{} days", seconds / 86_400)
    }
}
