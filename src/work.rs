// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the wizard has done for it while the screen stays alive: looking around, writing,
//! starting, checking.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use crate::administrator::Said;
use crate::answers::Answers;
use crate::detect::{self, Look, Machine, Record, Suggestion};
use crate::ops::engine::Engine;
use crate::ops::unfinished;
use crate::ops::{self, Context, Progress, reset, start, upgrade};
use crate::plan::{Allow, DnsRecord, Plan, plan};
use crate::{Error, Result, apply, local, report, settings};

/// The file with everything that has to be copied.
pub const STEPS: &str = "next-steps.txt";

pub enum Task {
    /// `address`: the one that others see is needed.
    Look {
        address: bool,
    },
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
    /// The engine that the start takes, before it is [`News::Started`].
    Chosen(Chosen),
    Started(Result<start::Started>),
    Checked(Vec<Check>),
    /// What to say, and where the DNS token went.
    Reset(Result<(String, Option<PathBuf>)>),
}

/// The engine for what is done with a plan, see [`ops::engine_for_plan`].
pub struct Chosen {
    pub engine: String,
    pub podman: bool,
    /// Why it cannot be told which engine runs the server, see [`report::Start::unclear`].
    pub unclear: Option<String>,
}

impl Chosen {
    fn find(cx: &Context, dir: &Path, project: &str) -> Self {
        let (engine, unclear) = ops::engine_for_plan(cx, dir, project);
        let podman = unclear.is_none() && Engine::named(cx, &engine).is_podman();
        Self {
            engine,
            podman,
            unclear: unclear.map(|u| u.reason),
        }
    }

    /// With this engine, or as before when it cannot be told: then what is done stops and says so.
    pub fn context<'a>(&'a self, cx: Context<'a>) -> Context<'a> {
        let chosen = self.unclear.is_none().then_some(self.engine.as_str());
        Context {
            engine: cx.engine.or(chosen),
            ..cx
        }
    }
}

/// A plan, and whether it can be started.
pub struct Ready {
    pub plan: Plan,
    pub answers: Answers,
    pub engine: String,
    pub podman: bool,
    /// Why it cannot be told which engine runs the server, see [`report::Start::unclear`].
    pub unclear: Option<String>,
    pub cannot_start: Option<String>,
    pub needs_firewall: bool,
    /// The server, or a part of it, runs already.
    pub runs: bool,
    /// Ports that another program has: the setting, and what to say.
    pub taken: Vec<(&'static str, String)>,
}

impl Ready {
    /// The engine now: the one of the plan may be old.
    pub fn chosen(&self, cx: &Context) -> Chosen {
        Chosen::find(cx, &self.plan.dir, &self.plan.project)
    }

    /// Everything to do elsewhere, and how to start by hand if it does not run yet.
    pub fn steps(&self, started: bool) -> String {
        let chosen = Chosen {
            engine: self.engine.clone(),
            podman: self.podman,
            unclear: self.unclear.clone(),
        };
        self.steps_with(&chosen, started, None)
    }

    fn steps_with(&self, chosen: &Chosen, started: bool, said: Option<&Said>) -> String {
        format!(
            "{}\n{}",
            report::network(&self.plan),
            report::next_steps(
                &self.plan,
                &report::Start {
                    engine: &chosen.engine,
                    podman: chosen.podman,
                    done: started,
                    in_container: false,
                    unclear: chosen.unclear.as_deref(),
                    said,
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
        Task::Look { address } => News::Look(detect::look(m, engine, address)),
        Task::Probe(host) => News::Program(detect::software_at(m, &host)?),
        Task::Dns(name) => News::Dns(detect::dns_provider(m, &name)),
        Task::Volumes(dir) => ops::no_volumes(&cx, &dir).then_some(News::NoVolumes)?,
        Task::Plan(dir, answers) => News::Planned(prepare(&cx, &dir, *answers).map(Arc::new)),
        Task::Write(ready) => News::Written(write(&ready)),
        Task::Start(ready) => {
            let chosen = ready.chosen(&cx);
            let started = start::up(&chosen.context(cx), &ready.plan).map_err(|e| {
                let ports = ports_in(&e.0, &ready.answers);
                Error(format!("{e}{ports}"))
            });
            // It said how to start it, with the engine of then. That it stays so is no reason
            // to fail.
            let now = ready.chosen(&cx);
            let said = started.as_ref().ok().map(|s| &s.said);
            let text = ready.steps_with(&now, started.is_ok(), said);
            let _ = apply::write_note(&ready.plan.dir, STEPS, &text);
            tell(News::Chosen(now));
            News::Started(started)
        }
        Task::Check(ready) => News::Checked(check(m, &ready.answers, &ready.plan.dns)),
        Task::Reset {
            dir,
            domain,
            backup,
        } => News::Reset(
            reset::run(&cx, &dir, &domain, backup).map(|r| (report::reset(&r), r.token)),
        ),
    })
}

/// Makes the plan. What stands in the way of a start does not stand in the way of the files.
pub fn prepare(cx: &Context, dir: &Path, mut answers: Answers) -> Result<Ready> {
    unfinished::before_setup(cx, dir)?;
    cx.step("Looking for the exact version of Harmony");
    let first = Chosen::find(cx, dir, &answers.project);
    let pinning = first.context(*cx);
    let mut cannot_start = None;
    match upgrade::pin(&pinning, dir, &answers.image, true) {
        Ok(image) => answers.image = image,
        Err(e) => {
            cannot_start = Some(e.0.replace("\nNothing was written.", ""));
            answers.image = upgrade::pin(&pinning, dir, &answers.image, false)?;
        }
    }
    cx.check_cancel()?;
    let allow = Allow {
        change_domain: false,
        no_volumes: ops::no_volumes(cx, dir),
    };
    let mut plan = plan(dir, &answers, allow)?;
    plan.warnings.extend(local::warnings(&answers));
    let chosen = Chosen::find(cx, dir, &plan.project);
    let cx = &chosen.context(*cx);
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
    if chosen.podman && !apply::is_root() && cannot_start.is_none() {
        cannot_start = low_ports(&answers);
    }
    let runs = start::runs(cx, dir, &plan.project);
    let taken = if runs {
        Vec::new()
    } else {
        taken_ports(&answers)
    };
    if !taken.is_empty() && cannot_start.is_none() {
        let list: Vec<_> = taken.iter().map(|(_, why)| why.as_str()).collect();
        cannot_start = Some(list.join("\n"));
    }
    let needs_firewall = start::needs_firewall(cx, &plan).unwrap_or(plan.firewall.is_some());
    Ok(Ready {
        unclear: chosen.unclear.clone(),
        plan,
        answers,
        engine: chosen.engine.clone(),
        podman: chosen.podman,
        cannot_start,
        needs_firewall,
        runs,
        taken,
    })
}

/// Every port the stack takes on this machine: the setting, the address, and whether UDP too.
fn own_ports(a: &Answers) -> Vec<(&'static str, SocketAddr, bool)> {
    let everywhere = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let listen = a.proxy.publish().map_or(everywhere, |p| p.harmony.ip());
    let web = a.proxy.host_ports().into_iter();
    let mut all: Vec<_> = web
        .map(|(field, port)| (field, SocketAddr::new(listen, port), false))
        .collect();
    let mut voice = |field, port, has: bool| {
        if has {
            all.push((field, SocketAddr::new(everywhere, port), true));
        }
    };
    voice("voice.sfu_port", a.voice.sfu_port, a.has_voice());
    voice("voice.turn_port", a.voice.turn_port, a.has_coturn());
    voice("voice.turns_port", a.voice.turns_port, a.has_turns());
    all
}

/// Those that another program has.
pub fn taken_ports(a: &Answers) -> Vec<(&'static str, String)> {
    let is_taken = |e: std::io::Error| e.kind() == std::io::ErrorKind::AddrInUse;
    own_ports(a)
        .into_iter()
        .filter(|(_, at, udp)| {
            // Anything else, such as a low port without root, is no answer.
            TcpListener::bind(at).is_err_and(is_taken)
                || (*udp && UdpSocket::bind(at).is_err_and(is_taken))
        })
        .map(|(field, at, _)| (field, port_is_taken(field, at.port())))
        .collect()
}

fn port_is_taken(field: &str, port: u16) -> String {
    format!(
        "Another program on this machine has port {port}. Stop it, or go back and choose another \
         port at \"{}\" under \"More settings\".",
        settings::setting(field).title
    )
}

/// What to do when a start failed because of a port.
fn ports_in(text: &str, a: &Answers) -> String {
    if !text.contains("already in use") && !text.contains("already allocated") {
        return String::new();
    }
    let mut all = own_ports(a);
    all.retain(|(_, at, _)| {
        let end = format!(":{}", at.port());
        text.split(&end)
            .skip(1)
            .any(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
    });
    all.iter()
        .map(|(field, at, _)| format!("\n{}", port_is_taken(field, at.port())))
        .collect()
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
    apply::write_note(&ready.plan.dir, STEPS, &ready.steps(false))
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
            // What is in front of the proxy has addresses of its own.
            (Some(ips), Some(want))
                if !ips.contains(&want) && a.proxy.hops() > 1 && r.name != a.turn_host() =>
            {
                (
                    None,
                    format!(
                        "leads to {}, which should be the proxy in front",
                        ips.join(", ")
                    ),
                )
            }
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
    fn a_port_that_another_program_has() {
        let other = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = other.local_addr().unwrap().port();
        let mut a = Answers::default();
        a.voice.sfu_port = port;
        let taken = taken_ports(&a);
        let (field, why) = taken.iter().find(|(f, _)| *f == "voice.sfu_port").unwrap();
        assert!(
            why.contains(&port.to_string()) && why.contains("Voice port"),
            "{field}: {why}"
        );
        let said = ports_in(
            &format!("listen tcp :{port}: bind: address already in use"),
            &a,
        );
        assert!(said.contains("Voice port"), "{said}");
        assert_eq!(
            ports_in(&format!("listen tcp :{port}0: address already in use"), &a),
            ""
        );
        drop(other);
        assert!(!taken_ports(&a).iter().any(|(f, _)| *f == "voice.sfu_port"));
    }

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
