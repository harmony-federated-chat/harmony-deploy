// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy doctor` with a made-up world around a real folder: each check when all is
//! well and with the fault it is for.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use harmony_deploy::answers::{Answers, VoiceMode};
use harmony_deploy::doctor::sources::*;
use harmony_deploy::doctor::{Check, Report, Status, run};
use harmony_deploy::plan::{Allow, plan};
use harmony_deploy::{apply::apply, env_file};
use tempfile::TempDir;

const DOMAIN: &str = "chat.example.org";
const AUTH: &str = "auth.chat.example.org";
const TURN: &str = "turn.chat.example.org";
const HERE: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 5);
const ELSEWHERE: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);
const NOW: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

/// Everything around the folder, healthy unless a test says otherwise.
#[derive(Clone)]
struct World {
    dns: BTreeMap<String, Vec<IpAddr>>,
    public_ip: Option<Ipv4Addr>,
    /// Addresses that nothing answers on.
    unreachable: BTreeSet<IpAddr>,
    /// Addresses where somebody else answers, as a router does for its own.
    foreign: BTreeSet<IpAddr>,
    /// `host path` of a request, and its answer instead of the healthy one.
    answers: BTreeMap<String, Result<Response, Failure>>,
    closed: Vec<(&'static str, u16)>,
    turns_days: u64,
    engine: Result<(), String>,
    containers: Vec<Container>,
    log: String,
    memory: (u64, u64),
    disk: u64,
    listening: Vec<(Protocol, u16)>,
    clock_off: u64,
}

fn binding(port: u16, protocol: Protocol, host_ip: &str, host_port: u16) -> Binding {
    Binding {
        port,
        protocol,
        host_ip: host_ip.to_owned(),
        host_port,
    }
}

fn container(service: &str, bindings: Vec<Binding>) -> Container {
    Container {
        id: service.to_owned(),
        service: service.to_owned(),
        state: "running".to_owned(),
        health: "healthy".to_owned(),
        bindings,
        ..Container::default()
    }
}

impl World {
    fn healthy() -> Self {
        use Protocol::{Tcp, Udp};
        let here = IpAddr::V4(HERE);
        Self {
            dns: [DOMAIN, AUTH, TURN, "acme-v02.api.letsencrypt.org"]
                .into_iter()
                .map(|n| (n.to_owned(), vec![here]))
                .collect(),
            public_ip: Some(HERE),
            unreachable: BTreeSet::new(),
            foreign: BTreeSet::new(),
            answers: BTreeMap::new(),
            closed: Vec::new(),
            turns_days: 60,
            engine: Ok(()),
            containers: vec![
                container("postgres", vec![]),
                container("pocket-id", vec![]),
                container(
                    "harmony",
                    vec![binding(7882, Udp, "", 7882), binding(7882, Tcp, "", 7882)],
                ),
                container(
                    "caddy",
                    vec![binding(80, Tcp, "", 80), binding(443, Tcp, "", 443)],
                ),
                container(
                    "coturn",
                    vec![
                        binding(3478, Udp, "", 3478),
                        binding(3478, Tcp, "", 3478),
                        binding(5349, Tcp, "", 5349),
                    ],
                ),
            ],
            log: String::new(),
            memory: (4 << 30, 8 << 30),
            disk: 100 << 30,
            listening: vec![
                (Tcp, 80),
                (Tcp, 443),
                (Udp, 7882),
                (Tcp, 7882),
                (Udp, 3478),
                (Tcp, 3478),
                (Tcp, 5349),
            ],
            clock_off: 0,
        }
    }

    fn set(&mut self, service: &str) -> &mut Container {
        self.containers
            .iter_mut()
            .find(|c| c.service == service)
            .unwrap()
    }

    fn stop(&mut self, service: &str) {
        let c = self.set(service);
        c.state = "exited".to_owned();
        c.health = String::new();
        c.exit_code = 1;
    }

    fn answer(&mut self, host: &str, path: &str, status: u16, body: &str) {
        self.answers
            .insert(format!("{host} {path}"), Ok(response(status, body)));
    }
}

fn response(status: u16, body: &str) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: body.to_owned(),
        validity: Some((NOW - 30 * DAY, NOW + 60 * DAY)),
    }
}

impl Dns for World {
    fn lookup(&self, name: &str) -> Result<Vec<IpAddr>, String> {
        self.dns.get(name).cloned().ok_or("no such name".to_owned())
    }
}

impl Http for World {
    fn request(&self, r: &Request) -> Result<Response, Failure> {
        if r.to.iter().all(|a| self.unreachable.contains(&a.ip())) {
            return Err(Failure::Connect("timed out".to_owned()));
        }
        if r.https && r.to.iter().all(|a| self.foreign.contains(&a.ip())) {
            return Err(Failure::Certificate("unknown issuer".to_owned()));
        }
        if let Some(a) = self.answers.get(&format!("{} {}", r.host, r.path)) {
            return a.clone();
        }
        let mut ok = match (r.host.as_str(), r.path.as_str()) {
            ("acme-v02.api.letsencrypt.org", _) => {
                let mut ok = response(200, "{}");
                // NOW
                let date = "Fri, 15 Jan 2027 08:00:00 GMT".to_owned();
                ok.headers.push(("date".to_owned(), date));
                ok
            }
            _ if !r.https => {
                let mut ok = response(308, "");
                ok.headers
                    .push(("location".to_owned(), format!("https://{}/", r.host)));
                ok
            }
            (_, "/readyz") => response(200, "ok"),
            (DOMAIN, "/.well-known/polyproto-core") => response(
                200,
                &format!(
                    "{{\"api\":\"{DOMAIN}/.p2/core/\",\"oidc_discovery\":\
                     \"https://{AUTH}/.well-known/openid-configuration\"}}"
                ),
            ),
            (AUTH, "/.well-known/openid-configuration") => {
                response(200, &format!("{{\"issuer\":\"https://{AUTH}\"}}"))
            }
            (_, "/.p2/core/v1/gateway") => response(101, ""),
            (AUTH, _) => response(404, ""),
            _ => response(404, ""),
        };
        if !r.https {
            ok.validity = None;
        }
        Ok(ok)
    }

    fn certificate(&self, to: SocketAddr, _: &str) -> Result<(u64, u64), Failure> {
        if self.closed.contains(&("tcp", to.port())) {
            return Err(Failure::Connect("refused".to_owned()));
        }
        let end = NOW + self.turns_days * DAY;
        Ok((end - 90 * DAY, end))
    }
}

/// A TURN server, as far as `doctor` talks to one.
struct Turn;

fn stun(kind: u16, id: &[u8], attributes: &[(u16, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (attribute, value) in attributes {
        body.extend(attribute.to_be_bytes());
        body.extend((value.len() as u16).to_be_bytes());
        body.extend(*value);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    let mut all = kind.to_be_bytes().to_vec();
    all.extend((body.len() as u16).to_be_bytes());
    all.extend(id);
    all.extend(body);
    all
}

impl Channel for Turn {
    fn exchange(&mut self, m: &[u8]) -> Result<Vec<u8>, String> {
        let kind = u16::from_be_bytes([m[0], m[1]]);
        let id = &m[4..20];
        let signed = m.windows(4).any(|w| w == [0, 8, 0, 20]);
        Ok(match kind {
            0x0001 => stun(0x0101, id, &[]),
            0x0003 if !signed => stun(
                0x0113,
                id,
                &[
                    (0x0009, b"\0\0\x04\x01Unauthorized"),
                    (0x0014, TURN.as_bytes()),
                    (0x0015, b"nonce"),
                ],
            ),
            0x0003 => stun(0x0103, id, &[]),
            _ => stun(kind | 0x0100, id, &[]),
        })
    }
}

struct Closed;

impl Channel for Closed {
    fn exchange(&mut self, _: &[u8]) -> Result<Vec<u8>, String> {
        Err("no answer".to_owned())
    }
}

impl Wire for World {
    fn open(&self, to: SocketAddr, protocol: Protocol) -> Result<Box<dyn Channel>, String> {
        let name = match protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        if self.closed.contains(&(name, to.port())) || self.unreachable.contains(&to.ip()) {
            return match protocol {
                Protocol::Tcp => Err("refused".to_owned()),
                Protocol::Udp => Ok(Box::new(Closed)),
            };
        }
        Ok(Box::new(Turn))
    }
}

impl Runtime for World {
    fn name(&self) -> String {
        "docker".to_owned()
    }
    fn available(&self) -> Result<(), String> {
        self.engine.clone()
    }
    fn containers(&self, _: &str) -> Result<Vec<Container>, String> {
        Ok(self.containers.clone())
    }
    fn log(&self, _: &str) -> String {
        self.log.clone()
    }
}

impl Clock for World {
    fn now(&self) -> u64 {
        NOW + self.clock_off
    }
}

impl Host for World {
    fn public_ip(&self) -> Option<Ipv4Addr> {
        self.public_ip
    }
    fn addresses(&self) -> Vec<IpAddr> {
        self.public_ip.into_iter().map(IpAddr::V4).collect()
    }
    fn memory(&self) -> Option<(u64, u64)> {
        Some(self.memory)
    }
    fn free_space(&self, _: &Path) -> Option<u64> {
        Some(self.disk)
    }
    fn listening(&self) -> Vec<(Protocol, u16)> {
        self.listening.clone()
    }
}

struct Stack {
    _tmp: TempDir,
    dir: PathBuf,
}

impl Stack {
    fn with(change: impl FnOnce(&mut Answers)) -> Self {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("chat");
        let mut answers = Answers {
            domain: DOMAIN.to_owned(),
            admin_email: "admin@example.org".to_owned(),
            ..Answers::default()
        };
        answers.voice.public_ips = vec![HERE.to_string()];
        change(&mut answers);
        apply(&plan(&dir, &answers, Allow::default()).unwrap()).unwrap();
        Self { _tmp: tmp, dir }
    }

    fn new() -> Self {
        Self::with(|_| {})
    }

    fn look(&self, w: &World) -> Report {
        let sources = Sources {
            dns: w,
            http: w,
            wire: w,
            engine: w,
            clock: w,
            host: w,
        };
        run(&self.dir, &sources, &|_| {}).unwrap()
    }

    fn secrets(&self) -> Vec<String> {
        let env = env_file::parse(&fs::read_to_string(self.dir.join(".env")).unwrap());
        env.into_iter()
            .filter(|(k, _)| k.contains("PASSWORD") || k.contains("KEY") || k.contains("SECRET"))
            .map(|(_, v)| v)
            .collect()
    }
}

fn text(r: &Report) -> String {
    r.checks
        .iter()
        .map(|c| {
            format!(
                "{:?} {}: {} [{}]\n",
                c.status,
                c.id,
                c.message,
                c.fix.as_deref().unwrap_or("")
            )
        })
        .collect()
}

fn check<'a>(r: &'a Report, id: &str) -> &'a Check {
    r.checks
        .iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no {id} in\n{}", text(r)))
}

#[track_caller]
fn is(r: &Report, id: &str, status: Status, says: &str) {
    let c = check(r, id);
    let all = format!("{} {}", c.message, c.fix.as_deref().unwrap_or(""));
    assert!(
        c.status == status && all.contains(says),
        "{id}: wanted {status:?} with {says:?} in\n{}",
        text(r)
    );
}

/// No other problem than these.
#[track_caller]
fn only(r: &Report, ids: &[&str]) {
    let problems: Vec<_> = r
        .checks
        .iter()
        .filter(|c| c.status == Status::Problem)
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(problems, ids, "\n{}", text(r));
}

#[test]
fn a_healthy_server() {
    let s = Stack::new();
    let r = s.look(&World::healthy());
    only(&r, &[]);
    for id in [
        "folder.files",
        "folder.data",
        "folder.disk",
        "folder.modes",
        "services.engine",
        "services.postgres",
        "services.pocket-id",
        "services.harmony",
        "services.caddy",
        "services.coturn",
        "machine.clock",
        "machine.memory",
        "machine.ports",
        "names.domain",
        "names.auth",
        "names.turn",
        "web.certificate",
        "web.redirect",
        "web.ready",
        "web.discovery",
        "web.signin",
        "web.websocket",
        "web.setup",
        "web.ports",
        "voice.media",
        "voice.address",
        "voice.turn",
        "voice.turns",
    ] {
        is(&r, id, Status::Ok, "");
    }
    // Causes first.
    let groups: Vec<_> = r.checks.iter().map(|c| c.group).collect();
    assert!(groups.is_sorted(), "{}", text(&r));
    assert!(!r.has_problems());
}

#[test]
fn a_folder_without_a_server_cannot_be_looked_at() {
    let tmp = TempDir::new().unwrap();
    let w = World::healthy();
    let sources = Sources {
        dns: &w,
        http: &w,
        wire: &w,
        engine: &w,
        clock: &w,
        host: &w,
    };
    assert!(run(tmp.path(), &sources, &|_| {}).is_err());
}

#[test]
fn edited_and_waiting_files() {
    let s = Stack::new();
    let compose = s.dir.join("compose.yaml");
    let edited = fs::read_to_string(&compose).unwrap() + "# mine\n";
    fs::write(&compose, edited).unwrap();
    fs::write(s.dir.join("compose.yaml.new"), "x").unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.files", Status::Note, "compose.yaml.new");
    only(&r, &[]);
}

#[test]
fn a_missing_or_broken_file() {
    let s = Stack::new();
    fs::remove_file(s.dir.join("config/coturn/run.sh")).unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.files", Status::Problem, "config/coturn/run.sh");

    fs::write(s.dir.join("harmony-deploy.toml"), "domain = [").unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.files", Status::Problem, "harmony-deploy.toml");
    only(&r, &["folder.files"]);
}

#[test]
fn a_missing_data_folder() {
    let s = Stack::new();
    fs::remove_dir_all(s.dir.join("data/harmony")).unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.data", Status::Problem, "data/harmony");
}

#[test]
fn little_disk_space() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.disk = 200 << 20;
    is(&s.look(&w), "folder.disk", Status::Problem, "free");
    w.disk = 3 << 30;
    is(&s.look(&w), "folder.disk", Status::Note, "free");
}

#[test]
fn secrets_that_others_can_read() {
    let s = Stack::new();
    let mode = fs::Permissions::from_mode(0o644);
    fs::set_permissions(s.dir.join(".env"), mode).unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.modes", Status::Problem, "chmod");
    only(&r, &["folder.modes"]);
}

#[test]
fn the_newest_backup() {
    let s = Stack::new();
    is(
        &s.look(&World::healthy()),
        "folder.backup",
        Status::Note,
        "backup",
    );
    fs::create_dir(s.dir.join("backups")).unwrap();
    fs::set_permissions(s.dir.join("backups"), fs::Permissions::from_mode(0o700)).unwrap();
    let file = s.dir.join("backups/a.tar");
    fs::write(&file, "x").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let time = |age: u64| {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(NOW - age * DAY);
        let f = fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(at).unwrap();
    };
    time(1);
    is(
        &s.look(&World::healthy()),
        "folder.backup",
        Status::Ok,
        "1 day",
    );
    time(30);
    is(
        &s.look(&World::healthy()),
        "folder.backup",
        Status::Note,
        "30 days",
    );
}

#[test]
fn no_engine() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.engine = Err("cannot connect to the daemon".to_owned());
    let r = s.look(&w);
    is(&r, "services.engine", Status::Problem, "daemon");
    is(&r, "services.harmony", Status::Unknown, "");
    only(&r, &["services.engine"]);
}

#[test]
fn a_stopped_service_is_the_cause() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.stop("postgres");
    w.set("harmony").health = "unhealthy".to_owned();
    w.log = "starting\nERROR: the disk is on fire\nbye".to_owned();
    w.answer(DOMAIN, "/readyz", 502, "");
    let r = s.look(&w);
    is(&r, "services.postgres", Status::Problem, "disk is on fire");
    is(&r, "services.postgres", Status::Problem, "up -d");
    is(&r, "services.harmony", Status::Problem, "postgres");
    is(&r, "web.ready", Status::Unknown, "Harmony");
    only(&r, &["services.postgres", "services.harmony"]);
}

#[test]
fn a_service_that_restarts_or_is_not_there() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.set("coturn").state = "restarting".to_owned();
    w.containers.retain(|c| c.service != "pocket-id");
    let r = s.look(&w);
    is(&r, "services.coturn", Status::Problem, "again and again");
    is(&r, "services.pocket-id", Status::Problem, "no container");
    is(&r, "voice.turn", Status::Unknown, "coturn");
    is(&r, "web.signin", Status::Unknown, "Pocket ID");
    only(&r, &["services.pocket-id", "services.coturn"]);
}

#[test]
fn secrets_are_not_shown() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.stop("harmony");
    w.log = format!(
        "error: {}\nerror: ADMIN SETUP: open https://{AUTH}/lc/AbCdEf123456",
        s.secrets().join(" ")
    );
    let shown = text(&s.look(&w));
    for secret in s.secrets() {
        assert!(!shown.contains(&secret), "{shown}");
    }
    assert!(!shown.contains("AbCdEf123456"), "{shown}");
    assert!(shown.contains("ADMIN SETUP"), "{shown}");
}

#[test]
fn the_clock() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.clock_off = 600;
    is(
        &s.look(&w),
        "machine.clock",
        Status::Problem,
        "10 minutes ahead",
    );
    w.dns.remove("acme-v02.api.letsencrypt.org");
    is(&s.look(&w), "machine.clock", Status::Unknown, "");
}

#[test]
fn memory() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.memory = (100 << 20, 1 << 30);
    is(&s.look(&w), "machine.memory", Status::Problem, "memory");
}

#[test]
fn a_port_that_something_else_has() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.containers.retain(|c| c.service != "caddy");
    let r = s.look(&w);
    is(&r, "machine.ports", Status::Problem, "443");
}

#[test]
fn a_name_without_a_record() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns.remove(AUTH);
    let r = s.look(&w);
    is(&r, "names.auth", Status::Problem, AUTH);
    is(&r, "web.signin", Status::Unknown, "name");
    only(&r, &["names.auth"]);
}

#[test]
fn a_name_that_points_elsewhere() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns.insert(DOMAIN.to_owned(), vec![ELSEWHERE.into()]);
    w.unreachable.insert(ELSEWHERE.into());
    let r = s.look(&w);
    is(&r, "names.domain", Status::Problem, "198.51.100.7");
    only(&r, &["names.domain"]);
}

#[test]
fn a_name_behind_a_service_in_front_is_no_fault() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns.insert(DOMAIN.to_owned(), vec![ELSEWHERE.into()]);
    let r = s.look(&w);
    is(&r, "names.domain", Status::Note, "198.51.100.7");
    only(&r, &[]);
}

#[test]
fn private_and_shared_answers() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns
        .insert(DOMAIN.to_owned(), vec!["192.168.1.4".parse().unwrap()]);
    is(&s.look(&w), "names.domain", Status::Note, "home network");
    w.dns
        .insert(DOMAIN.to_owned(), vec!["100.64.1.4".parse().unwrap()]);
    is(&s.look(&w), "names.domain", Status::Note, "CGNAT");
    w.dns.insert(
        DOMAIN.to_owned(),
        vec![HERE.into(), "2001:db8::1".parse().unwrap()],
    );
    is(&s.look(&w), "names.domain", Status::Note, "IPv6");
}

#[test]
fn a_router_that_cannot_send_back() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.public_ip = None;
    w.unreachable.insert(HERE.into());
    let r = s.look(&w);
    is(&r, "web.ready", Status::Unknown, "mobile data");
    is(&r, "web.discovery", Status::Ok, "on this machine");
    is(&r, "web.setup", Status::Ok, "on this machine");
    is(&r, "voice.turn", Status::Unknown, "mobile data");
    only(&r, &[]);
}

#[test]
fn a_router_that_answers_for_itself() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.public_ip = None;
    w.foreign.insert(HERE.into());
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Ok, "on this machine");
    only(&r, &[]);
}

#[test]
fn what_is_still_starting_is_no_fault() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.set("harmony").health = "starting".to_owned();
    w.answer(DOMAIN, "/readyz", 502, "");
    let r = s.look(&w);
    is(&r, "web.ready", Status::Unknown, "starting");
    only(&r, &[]);
}

#[test]
fn containers_of_another_user_are_no_fault() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.containers.clear();
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Unknown, "sudo");
    is(&r, "machine.ports", Status::Unknown, "sudo");
    only(&r, &[]);

    // When the server does not answer either, it is down.
    w.unreachable.insert(HERE.into());
    w.unreachable.insert(Ipv4Addr::LOCALHOST.into());
    w.listening.clear();
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Problem, "sudo");
}

#[test]
fn an_engine_without_the_rights_is_no_fault() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.engine = Err("permission denied while trying to connect".to_owned());
    let r = s.look(&w);
    is(&r, "services.engine", Status::Unknown, "sudo");
    only(&r, &[]);
}

#[test]
fn the_log_lines_that_matter() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.stop("harmony");
    w.log = "FATAL: the cause\nINF request error_code=not_found\n\
             GET /api/one-time-access-token/Tok3nTok3n"
        .to_owned();
    let shown = text(&s.look(&w));
    assert!(shown.contains("the cause"), "{shown}");
    assert!(!shown.contains("error_code"), "{shown}");
}

#[test]
fn a_certificate() {
    let s = Stack::new();
    let mut w = World::healthy();
    let bad = Err(Failure::Certificate("expired".to_owned()));
    w.answers.insert(format!("{DOMAIN} /readyz"), bad);
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Problem, "expired");
    only(&r, &["web.certificate"]);

    let mut w = World::healthy();
    let mut soon = response(200, "ok");
    soon.validity = Some((NOW - 87 * DAY, NOW + 3 * DAY));
    w.answers.insert(format!("{DOMAIN} /readyz"), Ok(soon));
    is(&s.look(&w), "web.certificate", Status::Problem, "3 days");

    // Short-lived certificates are renewed late, and that is fine.
    let mut fresh = response(200, "ok");
    fresh.validity = Some((NOW - 3600, NOW + 11 * 3600));
    w.answers.insert(format!("{DOMAIN} /readyz"), Ok(fresh));
    is(&s.look(&w), "web.certificate", Status::Ok, "11 hours");
}

#[test]
fn no_way_to_https() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.answer(DOMAIN, "/", 200, "hello");
    is(&s.look(&w), "web.redirect", Status::Problem, "https");
}

#[test]
fn harmony_does_not_answer() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.answer(DOMAIN, "/readyz", 503, "");
    let r = s.look(&w);
    is(&r, "web.ready", Status::Problem, "503");
}

#[test]
fn a_wrong_well_known() {
    let s = Stack::new();
    let mut w = World::healthy();
    let path = "/.well-known/polyproto-core";
    w.answer(DOMAIN, path, 200, "{\"api\":\"old.example.org/.p2/core/\"}");
    let r = s.look(&w);
    is(&r, "web.discovery", Status::Problem, "old.example.org");
    only(&r, &["web.discovery"]);
    w.answer(DOMAIN, path, 404, "");
    is(&s.look(&w), "web.discovery", Status::Problem, "404");
}

#[test]
fn sign_in_and_websocket() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.answer(
        AUTH,
        "/.well-known/openid-configuration",
        200,
        "{\"issuer\":\"http://x\"}",
    );
    w.answer(DOMAIN, "/.p2/core/v1/gateway", 200, "");
    let r = s.look(&w);
    is(&r, "web.signin", Status::Problem, "http://x");
    is(&r, "web.websocket", Status::Problem, "WebSocket");
}

#[test]
fn an_open_setup_path() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.answer(AUTH, "/api/signup/setup", 400, "");
    let r = s.look(&w);
    is(&r, "web.setup", Status::Problem, "/api/signup/setup");
    only(&r, &["web.setup"]);
}

#[test]
fn a_port_that_listens_wider_than_chosen() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.set("postgres").bindings = vec![binding(5432, Protocol::Tcp, "", 5432)];
    let r = s.look(&w);
    is(&r, "web.ports", Status::Problem, "5432");
}

#[test]
fn voice_ports() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.closed = vec![("udp", 3478)];
    let r = s.look(&w);
    is(&r, "voice.turn", Status::Problem, "UDP port 3478");
    only(&r, &["voice.turn"]);

    w.closed = vec![("tcp", 7882), ("tcp", 5349)];
    let r = s.look(&w);
    is(&r, "voice.media", Status::Problem, "7882");
    is(&r, "voice.turns", Status::Problem, "5349");

    let mut w = World::healthy();
    w.turns_days = 2;
    is(&s.look(&w), "voice.turns", Status::Problem, "2 days");
}

#[test]
fn an_old_voice_address() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.public_ip = Some(ELSEWHERE);
    for ips in w.dns.values_mut() {
        *ips = vec![ELSEWHERE.into()];
    }
    let r = s.look(&w);
    is(&r, "voice.address", Status::Problem, "203.0.113.5");
    only(&r, &["voice.address"]);
}

#[test]
fn voice_off() {
    let s = Stack::with(|a| a.voice.mode = VoiceMode::Off);
    let mut w = World::healthy();
    w.containers.retain(|c| c.service != "coturn");
    w.set("harmony").bindings.clear();
    let r = s.look(&w);
    is(&r, "voice.media", Status::Note, "switched off");
    only(&r, &[]);
}

#[test]
fn the_command_says_when_it_cannot_run() {
    let tmp = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
        .args(["doctor", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
