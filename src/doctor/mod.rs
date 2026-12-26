// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `doctor`: finds out why a server does not work, and says what to do. It only reads and
//! asks. The checks go from causes to symptoms, and one that cannot work because an earlier
//! one failed says so.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::answers::{self, Answers};
use crate::plan::{project, saved_answers};
use crate::{Error, Result, env_file, render, secrets};

mod folder;
pub mod http;
mod names;
mod services;
pub mod sources;
mod stun;
pub mod system;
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
            self.dir.display(),
            self.sources.engine.name()
        )
    }

    /// The addresses the internet should find this machine at, as far as that is known.
    fn expected(&self) -> Vec<Ipv4Addr> {
        if let Some(ip) = self.sources.host.public_ip() {
            return vec![ip];
        }
        self.voice_addresses()
            .into_iter()
            .filter(|ip| crate::net::is_public(*ip))
            .collect()
    }

    /// What `voice.public_ips` stands for.
    fn voice_addresses(&self) -> Vec<Ipv4Addr> {
        if !self.a.has_voice() {
            return Vec::new();
        }
        self.a
            .voice
            .public_ips
            .iter()
            .flat_map(|ip| match ip.parse() {
                Ok(ip) => vec![ip],
                Err(_) => self
                    .sources
                    .dns
                    .lookup(ip)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|ip| match ip {
                        IpAddr::V4(ip) => Some(ip),
                        IpAddr::V6(_) => None,
                    })
                    .collect(),
            })
            .collect()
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
    let (dir, a) = open(dir)?;
    let env = fs::read_to_string(dir.join(render::ENV)).unwrap_or_default();
    let env = env_file::parse(&env);
    progress(Group::Folder);
    let a = match a {
        Ok(a) => a,
        Err(check) => {
            let rest = Check::unknown(
                "services.all",
                "Nothing else can be checked without the answers of this folder.",
                "Repair that file first, then run doctor again.",
            );
            return Ok(Report {
                checks: vec![check, rest],
            });
        }
    };
    let mut look = Look {
        dir: &dir,
        a,
        env,
        sources: *sources,
        containers: None,
        down: BTreeSet::new(),
        starting: BTreeSet::new(),
        addresses: BTreeMap::new(),
    };
    let mut checks = folder::checks(&look);
    progress(Group::Services);
    checks.extend(services::checks(&mut look));
    progress(Group::Machine);
    let names = look.names();
    std::thread::scope(|s| {
        let asked: Vec<_> = names
            .iter()
            .map(|name| (name, s.spawn(|| sources.dns.lookup(name))))
            .collect();
        for (name, answer) in asked {
            let answer = answer
                .join()
                .unwrap_or_else(|_| Err("the lookup failed".into()));
            look.addresses.insert(name.clone(), answer);
        }
    });
    // The questions over the network take the longest: all at once.
    let (machine, web, voice) = std::thread::scope(|s| {
        let machine = s.spawn(|| services::machine(&look));
        let web = s.spawn(|| web::checks(&look));
        let voice = s.spawn(|| voice::checks(&look));
        (machine.join(), web.join(), voice.join())
    });
    let failed = |_| Error("A check failed in an unexpected way. Please report this.".into());
    checks.extend(machine.map_err(failed)?);
    progress(Group::Names);
    let (mut web, mut voice) = (web.map_err(failed)?, voice.map_err(failed)?);
    let reached: BTreeSet<_> = web.reached.union(&voice.reached).cloned().collect();
    let names = names::checks(&look, &reached);
    // What fails because a name is wrong is not a fault of its own.
    for (name, check) in web.about.iter().chain(&voice.about) {
        if names.wrong.contains(name)
            && let Some(at) = web
                .checks
                .iter_mut()
                .chain(&mut voice.checks)
                .find(|c| c.id == *check && c.status == Status::Problem)
        {
            *at = Check::unknown(
                check,
                format!("This cannot be checked until {name} points here (see Names)."),
                "Correct the DNS record first, then run doctor again.",
            );
        }
    }
    checks.extend(names.checks);
    progress(Group::Web);
    checks.extend(web.checks);
    progress(Group::Voice);
    checks.extend(voice.checks);
    wait_for_starting(&mut checks, &look.starting);
    if look.containers.as_ref().is_some_and(Vec::is_empty) {
        not_visible(&mut checks, !reached.is_empty());
    }
    hide_secrets(&mut checks, &look.env);
    Ok(Report { checks })
}

/// What the groups that ask over the network find out.
#[derive(Default)]
struct Asked {
    checks: Vec<Check>,
    /// Names that led to this server.
    reached: BTreeSet<String>,
    /// Which check depends on which name.
    about: Vec<(String, &'static str)>,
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
        let about = check.id.starts_with("services.") || check.id == "machine.ports";
        if !about || check.status != Status::Problem {
            continue;
        }
        if answers {
            check.status = Status::Unknown;
            check.message = "The server answers, but this user's engine does not show its \
                             containers."
                .to_owned();
            check.fix = Some(HINT.to_owned());
        } else {
            let fix = check.fix.take().unwrap_or_default();
            check.fix = Some(format!("{fix}. {HINT}"));
        }
    }
}

/// The folder and its answers. Answers that cannot be read are a fault to report.
fn open(dir: &Path) -> Result<(PathBuf, std::result::Result<Answers, Check>)> {
    let file = dir.join(answers::FILE);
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
    let answers = answers.map_err(|e| {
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
fn overdue((from, to): (u64, u64), now: u64) -> bool {
    to.saturating_sub(now) < to.saturating_sub(from) / 5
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

/// No secret may be shown, wherever it came from.
fn hide_secrets(checks: &mut [Check], env: &BTreeMap<String, String>) {
    let secrets: Vec<_> = secrets::ALL
        .iter()
        .filter_map(|k| env.get(k.key))
        .filter(|v| v.len() >= 6)
        .collect();
    let hide = |text: &mut String| {
        for secret in &secrets {
            *text = text.replace(secret.as_str(), "***");
        }
        // Pocket ID's one-time sign-in links, and what looks like a session token.
        for marker in ["/lc/", "one-time-access-token/", "eyJ"] {
            let mut from = 0;
            while let Some(at) = text[from..].find(marker) {
                let start = from + at + marker.len();
                let end = text[start..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
                    .map_or(text.len(), |n| start + n);
                text.replace_range(start..end, "***");
                from = start;
            }
        }
    };
    for check in checks {
        hide(&mut check.message);
        check.fix.iter_mut().for_each(hide);
    }
}
