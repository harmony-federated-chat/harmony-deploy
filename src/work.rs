// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the wizard has done for it while the screen stays alive: looking around, writing,
//! starting, checking.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use crate::answers::Answers;
use crate::detect::{self, Look, Machine, Record, Suggestion};
use crate::ops::{self, Context, Progress, reset, start, upgrade};
use crate::plan::{Allow, DnsRecord, Plan, plan};
use crate::{Result, apply, local, report};

/// The file with everything that has to be copied.
pub const STEPS: &str = "next-steps.txt";

pub enum Task {
    Look,
    /// The program of the proxy on another machine.
    Probe(String),
    /// Who runs the DNS of this name.
    Dns(String),
    /// Whether named volumes of the stack in this folder were ever made.
    Volumes(PathBuf),
    Plan(PathBuf, Box<Answers>),
    Write(Arc<Ready>),
    Start(Arc<Ready>),
    Check(Arc<Ready>),
    Reset {
        dir: PathBuf,
        domain: String,
        backup: bool,
    },
}

pub enum News {
    Look(Look),
    Program(Suggestion),
    Dns(Option<String>),
    /// They were not: the server has never been started.
    NoVolumes,
    Step(String),
    Planned(Result<Arc<Ready>>),
    Written(Result<PathBuf>),
    /// The administrator's link.
    Started(Result<Option<String>>),
    Checked(Vec<Check>),
    Reset(Result<String>),
}

/// A plan, and whether it can be started.
pub struct Ready {
    pub plan: Plan,
    pub answers: Answers,
    pub engine: String,
    pub podman: bool,
    pub cannot_start: Option<String>,
    pub needs_firewall: bool,
}

impl Ready {
    /// Everything to do elsewhere, and how to start by hand.
    pub fn steps(&self) -> String {
        format!(
            "{}\n{}",
            report::network(&self.plan),
            report::next_steps(
                &self.plan,
                &report::Start {
                    engine: &self.engine,
                    podman: self.podman,
                    done: false,
                    in_container: false,
                }
            )
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub what: String,
    /// `None`: it cannot be told from here.
    pub good: Option<bool>,
    pub says: String,
}

/// Does the tasks. The tests have one that answers at once.
pub trait Worker {
    fn begin(&mut self, task: Task);
    fn news(&mut self) -> Vec<News>;
    /// Stops what runs, at a safe point.
    fn cancel(&mut self);
}

static CANCEL: AtomicBool = AtomicBool::new(false);

/// Every task has a thread.
pub struct Threads {
    engine: Option<String>,
    send: Sender<News>,
    receive: Receiver<News>,
}

impl Threads {
    pub fn new(engine: Option<String>) -> Self {
        let (send, receive) = channel();
        Self {
            engine,
            send,
            receive,
        }
    }
}

impl Worker for Threads {
    fn begin(&mut self, task: Task) {
        CANCEL.store(false, Ordering::Relaxed);
        let (send, engine) = (self.send.clone(), self.engine.clone());
        std::thread::spawn(move || {
            let tell = |n: News| drop(send.send(n));
            let news = work(&detect::Real, engine.as_deref(), &CANCEL, task, &tell);
            news.map(tell);
        });
    }

    fn news(&mut self) -> Vec<News> {
        self.receive.try_iter().collect()
    }

    fn cancel(&mut self) {
        CANCEL.store(true, Ordering::Relaxed);
    }
}

fn work(
    m: &dyn Machine,
    engine: Option<&str>,
    cancel: &AtomicBool,
    task: Task,
    tell: &(dyn Fn(News) + Sync),
) -> Option<News> {
    // `Sender` is not for several threads at once; the progress comes from the one that asks.
    let progress = |p: Progress<'_>| {
        if let Progress::Step(text) = p {
            tell(News::Step(text.to_owned()));
        }
    };
    let cx = Context {
        engine,
        cancel,
        progress: &progress,
        patience: Duration::from_secs(15 * 60),
    };
    Some(match task {
        Task::Look => News::Look(detect::look(m, engine)),
        Task::Probe(host) => News::Program(detect::software_at(m, &host)?),
        Task::Dns(name) => News::Dns(detect::dns_provider(m, &name)),
        Task::Volumes(dir) => ops::no_volumes(&cx, &dir).then_some(News::NoVolumes)?,
        Task::Plan(dir, answers) => News::Planned(prepare(&cx, &dir, *answers).map(Arc::new)),
        Task::Write(ready) => News::Written(write(&ready)),
        Task::Start(ready) => {
            let started = start::up(&cx, &ready.plan, ready.plan.has_changes());
            News::Started(started.map(|s| s.link))
        }
        Task::Check(ready) => News::Checked(check(m, &ready.answers, &ready.plan.dns)),
        Task::Reset {
            dir,
            domain,
            backup,
        } => News::Reset(reset::run(&cx, &dir, &domain, backup).map(|r| report::reset(&r))),
    })
}

/// Makes the plan. What stands in the way of a start does not stand in the way of the files.
pub fn prepare(cx: &Context, dir: &Path, mut answers: Answers) -> Result<Ready> {
    cx.step("Looking for the exact version of Harmony");
    let mut cannot_start = None;
    match upgrade::pin(cx, dir, &answers.image, true) {
        Ok(image) => answers.image = image,
        Err(e) => {
            cannot_start = Some(e.0.replace("\nNothing was written.", ""));
            answers.image = upgrade::pin(cx, dir, &answers.image, false)?;
        }
    }
    cx.check_cancel()?;
    let allow = Allow {
        change_domain: false,
        no_volumes: ops::no_volumes(cx, dir),
    };
    let mut plan = plan(dir, &answers, allow)?;
    plan.warnings.extend(local::warnings(&answers));
    let (engine, podman) =
        start::engine(cx, &plan.project).unwrap_or_else(|_| ("docker".into(), false));
    if cannot_start.is_none() {
        cannot_start = start::check(cx, &plan).err().map(|e| e.0);
    }
    if plan.conflicts().next().is_some() {
        cannot_start = Some(report::conflicts(&plan));
    } else if let Some(folder) = local::missing_certificate_folder(&answers) {
        cannot_start = Some(format!(
            "{} is not there. Get the certificate first.",
            folder.display()
        ));
    }
    if podman && !apply::is_root() && cannot_start.is_none() {
        cannot_start = low_ports(&answers);
    }
    let needs_firewall = start::needs_firewall(cx, &plan).unwrap_or(plan.firewall.is_some());
    Ok(Ready {
        plan,
        answers,
        engine,
        podman,
        cannot_start,
        needs_firewall,
    })
}

/// Podman without root may not use the usual web ports, until somebody allows it.
fn low_ports(a: &Answers) -> Option<String> {
    let first = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start").ok()?;
    let first: u16 = first.trim().parse().ok()?;
    let lowest = a.proxy.host_ports().into_iter().map(|(_, p)| p).min()?;
    (lowest < first).then(|| {
        format!(
            "Podman without root may not use port {lowest} on this machine. Allow it once in \
             another window, then go back and on again:\n\
             sudo sysctl net.ipv4.ip_unprivileged_port_start={lowest}\n\
             (put the same line in /etc/sysctl.d/ to keep it after a restart)"
        )
    })
}

/// Writes the files, and the steps next to them.
pub fn write(ready: &Ready) -> Result<PathBuf> {
    apply::apply(&ready.plan)?;
    apply::write_note(&ready.plan.dir, STEPS, &ready.steps())
}

/// Whether the names lead here and the website answers, as seen from this machine.
pub fn check(m: &dyn Machine, a: &Answers, records: &[DnsRecord]) -> Vec<Check> {
    let mut all = Vec::new();
    for r in records {
        let there = m.dns(&r.name, Record::A);
        let wanted = r.value.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string());
        let (good, says) = match (there, wanted) {
            (None, _) => (None, "no DNS server answers this machine".to_owned()),
            (Some(ips), _) if ips.is_empty() => (
                Some(false),
                format!("no record yet; it should be {}", r.value),
            ),
            (Some(ips), Some(want)) if !ips.contains(&want) => (
                Some(false),
                format!("leads to {}, and should to {want}", ips.join(", ")),
            ),
            (Some(ips), _) => (Some(true), format!("leads to {}", ips.join(", "))),
        };
        all.push(Check {
            what: r.name.clone(),
            good,
            says,
        });
    }
    let has_curl = m.run("curl", &["--version"]).is_some();
    for (what, host, path) in [
        (
            "The website",
            a.web_host().to_owned(),
            "/.well-known/polyproto-core",
        ),
        (
            "Sign-in",
            a.auth_host(),
            "/.well-known/openid-configuration",
        ),
    ] {
        let url = format!("https://{host}{path}");
        let ask = ["-fsS", "-m", "8", "-o", "/dev/null", &url];
        let good = has_curl.then(|| m.run("curl", &ask).is_some());
        all.push(Check {
            what: what.to_owned(),
            good,
            says: match good {
                Some(true) => format!("https://{host} answers"),
                Some(false) => format!("https://{host} does not answer yet, asked from here"),
                None => format!("open https://{host} in a browser"),
            },
        });
    }
    if a.has_voice() {
        all.push(Check {
            what: "Voice".into(),
            good: None,
            says: "try a call from a phone that is not on your own network".into(),
        });
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::Pretend;

    #[test]
    fn checks_from_here() {
        let a = Answers {
            domain: "chat.example.org".into(),
            ..Answers::default()
        };
        let record = |name: &str, value: &str| DnsRecord {
            name: name.into(),
            value: value.into(),
        };
        let m = Pretend {
            dns: vec![
                ("chat.example.org", Record::A, "203.0.113.10"),
                ("auth.example.org", Record::A, "203.0.113.99"),
            ],
            ..Pretend::default()
        };
        let all = check(
            &m,
            &a,
            &[
                record("chat.example.org", "203.0.113.10"),
                record("auth.example.org", "203.0.113.10"),
                record("turn.example.org", "203.0.113.10"),
                record("chat.example.org", "<public address of your proxy>"),
            ],
        );
        let good: Vec<_> = all.iter().map(|c| c.good).collect();
        assert_eq!(
            good,
            [
                Some(true),
                Some(false),
                Some(false),
                Some(true),
                None,
                None,
                None
            ]
        );
    }
}
