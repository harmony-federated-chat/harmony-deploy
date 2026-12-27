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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harmony_deploy::answers::{Answers, Storage, VoiceMode};
use harmony_deploy::doctor::sources::*;
use harmony_deploy::doctor::{Check, Report, Status, run};
use harmony_deploy::plan::{Allow, plan};
use harmony_deploy::proxy::{Kind, Proxy, Software};
use harmony_deploy::{apply::apply, env_file};
use tempfile::TempDir;

const DOMAIN: &str = "chat.example.org";
const AUTH: &str = "auth.chat.example.org";
const TURN: &str = "turn.chat.example.org";
const HERE: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 5);
const ELSEWHERE: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);
/// Whose time the clock is compared with.
const REGISTRY: &str = "registry-1.docker.io";
const NOW: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

type Asked = (String, Vec<SocketAddr>);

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
    /// More addresses of this machine.
    interfaces: Vec<IpAddr>,
    /// Published ports with nobody behind them.
    empty: Vec<u16>,
    /// The error the TURN server gives to a signed request.
    turn_error: Option<u16>,
    /// Free space where the engine keeps its things.
    engine_disk: u64,
    volumes: Vec<String>,
    /// Every question over HTTP: the name and the addresses.
    asked: Arc<Mutex<Vec<Asked>>>,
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
            dns: [DOMAIN, AUTH, TURN, REGISTRY]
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
            interfaces: Vec::new(),
            empty: Vec::new(),
            turn_error: None,
            engine_disk: 100 << 30,
            volumes: Vec::new(),
            asked: Arc::default(),
        }
    }

    /// The stack of `s` without the bundled Caddy, healthy.
    fn without_caddy(s: &Stack) -> Self {
        let mut w = Self::healthy();
        w.containers.retain(|c| c.service != "caddy");
        w.set("coturn").bindings.retain(|b| b.port != 5349);
        let a = &s.answers;
        if let Some(p) = a.proxy.publish() {
            let (ip, port) = (p.harmony.ip().to_string(), p.harmony.port());
            let own = binding(8080, Protocol::Tcp, &ip, port);
            w.set("harmony").bindings.push(own);
            let own = binding(1411, Protocol::Tcp, &ip, p.pocket_id.port());
            w.set("pocket-id").bindings.push(own);
        }
        w.set("harmony").service = a.harmony_service();
        w.set("pocket-id").service = a.pocket_id_service();
        w
    }

    /// Everything that is not the voice server's leads to `ip`.
    fn web_at(&mut self, ip: Ipv4Addr) {
        for name in [DOMAIN, AUTH] {
            self.dns.insert(name.to_owned(), vec![ip.into()]);
        }
    }

    /// At home: the router has the public address and does not lead back in.
    fn at_home(&mut self) {
        self.public_ip = None;
        self.unreachable.insert(HERE.into());
    }

    /// At home: the router answers for its own address with its login page.
    fn at_home_with_login_page(&mut self) {
        self.public_ip = None;
        self.foreign.insert(HERE.into());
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
        let asked = (r.host.clone(), r.to.clone());
        self.asked.lock().unwrap().push(asked);
        if r.to.iter().all(|a| self.unreachable.contains(&a.ip())) {
            return Err(Failure::Connect("timed out".to_owned()));
        }
        if r.to.iter().all(|a| self.foreign.contains(&a.ip())) {
            return if r.https {
                let why = "it is for router.local".to_owned();
                Err(Failure::Certificate(Rejected::OtherName, why))
            } else {
                Ok(response(200, "<h1>Login</h1>"))
            };
        }
        if r.https && self.clock_off > 60 * DAY {
            let why = "it has expired".to_owned();
            return Err(Failure::Certificate(Rejected::Time, why));
        }
        // On this machine only.
        if r.to[0].ip().is_loopback()
            && let Some(a) = self.answers.get(&format!(
                "here {}://{} {}",
                if r.https { "https" } else { "http" },
                r.host,
                r.path
            ))
        {
            return a.clone();
        }
        if let Some(a) = self.answers.get(&format!("{} {}", r.host, r.path)) {
            return a.clone();
        }
        let mut ok = match (r.host.as_str(), r.path.as_str()) {
            (REGISTRY, _) => {
                let mut ok = response(301, "");
                // NOW
                let date = "Fri, 15 Jan 2027 08:00:00 GMT".to_owned();
                ok.headers.push(("date".to_owned(), date));
                ok
            }
            (_, "/readyz") if r.to[0].port() == 8080 => response(200, "ok"),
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
struct Turn(Option<u16>);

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
            0x0003 => match self.0 {
                Some(code) => {
                    let code = [0, 0, (code / 100) as u8, (code % 100) as u8];
                    stun(0x0113, id, &[(0x0009, &code)])
                }
                None => stun(0x0103, id, &[]),
            },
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
        Ok(Box::new(Turn(self.turn_error)))
    }

    fn held(&self, to: SocketAddr) -> Result<(), String> {
        if self.empty.contains(&to.port()) {
            return Err("the connection ends at once".to_owned());
        }
        self.open(to, Protocol::Tcp).map(drop)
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
    fn whole_log(&self, _: &str) -> String {
        self.log.clone()
    }
    fn storage(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/var/lib/docker"))
    }
    fn volumes(&self) -> Result<Vec<String>, String> {
        Ok(self.volumes.clone())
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
        let own = self.public_ip.into_iter().map(IpAddr::V4);
        own.chain(self.interfaces.iter().copied()).collect()
    }
    fn memory(&self) -> Option<(u64, u64)> {
        Some(self.memory)
    }
    fn free_space(&self, dir: &Path) -> Option<u64> {
        // The engine's own folder is closed to others.
        match dir.to_str()? {
            "/var/lib/docker" => None,
            "/var/lib" => Some(self.engine_disk),
            _ => Some(self.disk),
        }
    }
    fn listening(&self) -> Vec<(Protocol, u16)> {
        self.listening.clone()
    }
}

struct Stack {
    tmp: TempDir,
    dir: PathBuf,
    answers: Answers,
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
        answers = Answers::load(&dir.join("harmony-deploy.toml")).unwrap();
        answers.project = "chat".to_owned();
        Self { tmp, dir, answers }
    }

    fn new() -> Self {
        Self::with(|_| {})
    }

    /// With a proxy of one's own.
    fn behind(kind: Kind, change: impl FnOnce(&mut Answers)) -> Self {
        Self::with(|a| {
            a.proxy = Proxy::new(kind);
            match kind {
                Kind::Caddy => {}
                Kind::Host => a.proxy.software = Some(Software::Nginx),
                Kind::Container => {
                    a.proxy.software = Some(Software::NginxProxyManager);
                    a.proxy.network = Some("npm_default".to_owned());
                }
                Kind::Remote => {
                    a.proxy.software = Some(Software::Nginx);
                    a.proxy.listen = Some("10.8.0.2".parse().unwrap());
                    a.proxy.trusted_proxies = vec!["10.8.0.1".to_owned()];
                }
                Kind::Tunnel => a.proxy.software = Some(Software::Cloudflared),
            }
            change(a);
        })
    }

    fn look(&self, w: &World) -> Report {
        self.look_until(w, Instant::now() + Duration::from_secs(60))
    }

    fn look_until(&self, w: &World, until: Instant) -> Report {
        let sources = Sources {
            dns: w,
            http: w,
            wire: w,
            engine: w,
            clock: w,
            host: w,
            until,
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
        until: Instant::now(),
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
    w.dns.remove(REGISTRY);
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
    let fix = check(&r, "names.auth").fix.clone().unwrap();
    assert!(fix.contains("harmony-deploy dns --dir"), "{fix}");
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
    let bad = Err(Failure::Certificate(Rejected::Time, "expired".to_owned()));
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

fn redirect_to(url: &str) -> Result<Response, Failure> {
    let mut r = response(301, "");
    r.headers.push(("location".to_owned(), url.to_owned()));
    Ok(r)
}

/// The home address, asked for by a name as an updater keeps it.
const HOME: &str = "home.example.net";
/// A rented server with the proxy.
const RENTED: Ipv4Addr = ELSEWHERE;

/// The proxy runs on a rented server and reaches this machine through a VPN. Voice goes to the
/// address at home, which has a name.
fn rented_proxy() -> (Stack, World) {
    let s = Stack::behind(Kind::Remote, |a| {
        a.voice.public_ips = vec![HOME.to_owned()];
    });
    let mut w = World::without_caddy(&s);
    w.public_ip = None;
    w.web_at(RENTED);
    w.dns.insert(HOME.to_owned(), vec![HERE.into()]);
    (s, w)
}

#[test]
fn a_proxy_on_a_rented_server() {
    // The router leads back in, does not, or answers for itself.
    for router in 0..3 {
        let (s, mut w) = rented_proxy();
        match router {
            0 => {}
            1 => w.at_home(),
            _ => w.at_home_with_login_page(),
        }
        let r = s.look(&w);
        only(&r, &[]);
        for id in [
            "names.domain",
            "names.auth",
            "web.certificate",
            "web.redirect",
            "web.ready",
            "web.discovery",
            "web.signin",
            "web.websocket",
            "web.setup",
            "web.ports",
            "voice.media",
        ] {
            is(&r, id, Status::Ok, "");
        }
        let (status, says) = match router {
            1 => (Status::Unknown, "router"),
            _ => (Status::Ok, ""),
        };
        is(&r, "voice.address", status, says);
        is(&r, "names.turn", status, says);
        // The web side was seen through another machine; voice was not.
        is(&r, "web.outside", Status::Unknown, "3478");
        let c = check(&r, "web.outside");
        assert!(!c.fix.as_ref().unwrap().contains("443"), "{}", text(&r));
    }
}

#[test]
fn a_rented_server_with_a_bad_certificate_is_no_router() {
    let (s, mut w) = rented_proxy();
    w.foreign.insert(RENTED.into());
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Problem, "router.local");
    is(&r, "web.ready", Status::Unknown, "Harmony itself answers");
    assert!(!text(&r).contains("Caddy"), "{}", text(&r));
}

#[test]
fn a_proxy_elsewhere_at_home_behind_a_router_that_answers() {
    for voice in [true, false] {
        let s = Stack::behind(Kind::Remote, |a| {
            if !voice {
                a.voice.mode = VoiceMode::Off;
                a.voice.public_ips.clear();
            }
        });
        let mut w = World::without_caddy(&s);
        if !voice {
            w.containers.retain(|c| c.service != "coturn");
        }
        w.at_home_with_login_page();
        let r = s.look(&w);
        is(&r, "web.certificate", Status::Unknown, "router");
        is(&r, "web.redirect", Status::Unknown, "mobile data");
        is(&r, "web.discovery", Status::Unknown, "mobile data");
        only(&r, &[]);
    }
}

/// `harmony-deploy dns` leaves a tunnel's web names alone, and replaces an AAAA record.
#[test]
fn the_command_for_dns_is_only_named_where_it_does_that() {
    let s = Stack::behind(Kind::Tunnel, |_| {});
    let mut w = World::without_caddy(&s);
    w.at_home();
    w.web_at(ELSEWHERE);
    w.dns.remove(AUTH);
    let r = s.look(&w);
    let fix = check(&r, "names.auth").fix.clone().unwrap();
    assert!(!fix.contains("harmony-deploy dns"), "{fix}");

    let s = Stack::new();
    let mut w = World::healthy();
    w.dns
        .insert(AUTH.to_owned(), vec!["2001:db8::1".parse().unwrap()]);
    let r = s.look(&w);
    let fix = check(&r, "names.auth").fix.clone().unwrap();
    assert!(fix.contains("replaces the AAAA"), "{fix}");
}

#[test]
fn a_tunnel() {
    let s = Stack::behind(Kind::Tunnel, |_| {});
    let mut w = World::without_caddy(&s);
    w.at_home();
    w.web_at(ELSEWHERE);
    // The provider makes both records, and they are not this machine's.
    for name in [DOMAIN, AUTH] {
        w.dns
            .get_mut(name)
            .unwrap()
            .push("2001:db8::1".parse().unwrap());
    }
    let r = s.look(&w);
    is(&r, "names.domain", Status::Ok, "");
    is(&r, "names.auth", Status::Ok, "");
    is(&r, "web.ready", Status::Ok, "");
    only(&r, &[]);

    // There is no router in between: a refused certificate is a fault.
    let none = "the server refused the handshake".to_owned();
    for path in ["/.well-known/openid-configuration", "/setup"] {
        let none = Err(Failure::Certificate(Rejected::Missing, none.clone()));
        w.answers.insert(format!("{AUTH} {path}"), none);
    }
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Problem, "--auth-host");
    let fix = check(&r, "web.certificate").fix.clone().unwrap();
    assert!(!fix.contains("router"), "{fix}");
    only(&r, &["web.certificate"]);
}

#[test]
fn a_proxy_in_a_container() {
    let s = Stack::behind(Kind::Container, |_| {});
    let healthy = World::without_caddy(&s);
    only(&s.look(&healthy), &[]);

    // A router that answers for itself: the proxy is asked on this machine.
    let mut w = healthy.clone();
    w.at_home_with_login_page();
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Ok, "on this machine");
    is(&r, "web.redirect", Status::Ok, "on this machine");
    only(&r, &[]);

    // The proxy is not on port 443 here.
    w.unreachable.insert(Ipv4Addr::LOCALHOST.into());
    w.closed.clear();
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Unknown, "router");
    is(&r, "web.redirect", Status::Unknown, "mobile data");
    let problems = text(&r);
    assert!(!problems.contains("Problem web."), "{problems}");

    // A certificate for the name that ran out is no router's.
    let mut w = healthy.clone();
    w.at_home_with_login_page();
    let old = Err(Failure::Certificate(Rejected::Time, "expired".to_owned()));
    w.answers
        .insert(format!("here https://{DOMAIN} /readyz"), old);
    is(&s.look(&w), "web.certificate", Status::Problem, "expired");

    // A record that leads elsewhere.
    let mut w = healthy;
    w.web_at(ELSEWHERE);
    w.unreachable.insert(ELSEWHERE.into());
    let r = s.look(&w);
    is(&r, "names.domain", Status::Problem, "198.51.100.7");
    only(&r, &["names.domain", "names.auth"]);
}

#[test]
fn a_proxy_on_this_machine() {
    let s = Stack::behind(Kind::Host, |_| {});
    let mut w = World::without_caddy(&s);
    only(&s.look(&w), &[]);
    w.at_home_with_login_page();
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Ok, "on this machine");
    only(&r, &[]);
    // The proxy itself shows a wrong certificate.
    for path in [
        "/readyz",
        "/.well-known/polyproto-core",
        "/.p2/core/v1/gateway",
    ] {
        let why = "it is for old.example.org".to_owned();
        let bad = Err(Failure::Certificate(Rejected::OtherName, why));
        w.answers
            .insert(format!("here https://{DOMAIN} {path}"), bad);
    }
    let r = s.look(&w);
    is(&r, "web.certificate", Status::Problem, "old.example.org");
}

#[test]
fn a_website_of_ones_own_on_the_domain() {
    const SITE: &str = "example.org";
    let s = Stack::with(|a| {
        a.domain = SITE.to_owned();
        a.web_host = Some(DOMAIN.to_owned());
        a.auth_host = Some(AUTH.to_owned());
        a.voice.turn_host = Some(TURN.to_owned());
    });
    let mut w = World::healthy();
    w.dns.insert(SITE.to_owned(), vec![ELSEWHERE.into()]);
    let r = s.look(&w);
    // It does not pass on the one path yet: that is the fault, not the record.
    is(&r, "web.discovery", Status::Problem, SITE);
    is(&r, "names.domain", Status::Note, "another machine");
    only(&r, &["web.discovery"]);
    assert!(!text(&r).contains("Change the record"), "{}", text(&r));

    // Also when it does not answer at all: this machine is not asked in its place.
    w.unreachable.insert(ELSEWHERE.into());
    let r = s.look(&w);
    is(&r, "web.discovery", Status::Unknown, "mobile data");
    only(&r, &[]);

    w.unreachable.clear();
    let api = format!("{{\"api\":\"{DOMAIN}/.p2/core/\"}}");
    w.answer(SITE, "/.well-known/polyproto-core", 200, &api);
    let r = s.look(&w);
    is(&r, "names.domain", Status::Ok, "");
    only(&r, &[]);
}

#[test]
fn a_service_in_front_while_harmony_is_down() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns.insert(DOMAIN.to_owned(), vec![ELSEWHERE.into()]);
    for path in [
        "/readyz",
        "/.well-known/polyproto-core",
        "/.p2/core/v1/gateway",
    ] {
        w.answer(DOMAIN, path, 502, "");
    }
    let r = s.look(&w);
    is(&r, "names.domain", Status::Note, "in front");
    is(&r, "web.ready", Status::Problem, "502");
    // The bundled Caddy is told by its own file.
    is(&r, "web.ready", Status::Problem, "config/caddy/Caddyfile");
}

#[test]
fn from_the_machine_itself_the_outside_is_not_seen() {
    let s = Stack::new();
    let r = s.look(&World::healthy());
    is(&r, "web.outside", Status::Unknown, "443");
    is(&r, "web.outside", Status::Unknown, "mobile data");
    is(&r, "web.ready", Status::Ok, "from the machine itself");
    is(&r, "voice.turn", Status::Ok, "from the machine itself");
    let mut w = World::healthy();
    w.public_ip = None;
    is(&s.look(&w), "web.outside", Status::Unknown, "443");
}

#[test]
fn a_router_does_not_redirect_for_us() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.at_home_with_login_page();
    let r = s.look(&w);
    is(&r, "web.redirect", Status::Ok, "on this machine");

    // To its own page is not to ours.
    let mut w = World::healthy();
    w.answers.insert(
        format!("{DOMAIN} /"),
        redirect_to("https://router.local/login"),
    );
    let r = s.look(&w);
    is(&r, "web.redirect", Status::Problem, "router.local");
    let same = redirect_to("https://chat.example.org:443/");
    w.answers.insert(format!("{DOMAIN} /"), same);
    is(&s.look(&w), "web.redirect", Status::Ok, "");
}

#[test]
fn an_address_at_home_that_may_have_changed() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.at_home();
    let r = s.look(&w);
    // DNS and the voice setting agree, which says nothing about today's address.
    for id in ["names.domain", "names.auth", "names.turn", "voice.address"] {
        is(&r, id, Status::Unknown, "your router");
    }
    only(&r, &[]);

    // One name led here: the others with that address do too.
    w.closed = vec![("udp", 3478)];
    w.unreachable.clear();
    let r = s.look(&w);
    is(&r, "names.turn", Status::Ok, "");
    w.closed.clear();

    // Reached through the name: it is right.
    w.unreachable.clear();
    let r = s.look(&w);
    for id in ["names.domain", "names.turn", "voice.address"] {
        is(&r, id, Status::Ok, "");
    }
}

#[test]
fn a_changed_address_at_home() {
    // DNS follows, the voice setting does not, and the router leads back in.
    let s = Stack::new();
    let mut w = World::healthy();
    w.public_ip = None;
    for name in [DOMAIN, AUTH, TURN] {
        w.dns.insert(name.to_owned(), vec![ELSEWHERE.into()]);
    }
    let r = s.look(&w);
    is(
        &r,
        "voice.address",
        Status::Problem,
        "--public-ips 198.51.100.7",
    );
    is(&r, "names.turn", Status::Ok, "");
    only(&r, &["voice.address"]);

    // It does not lead back in: one of the two is wrong, and which one cannot be told.
    w.unreachable.insert(ELSEWHERE.into());
    let r = s.look(&w);
    is(&r, "names.turn", Status::Problem, "voice");
    is(&r, "names.turn", Status::Problem, "your router");
    assert!(!text(&r).contains("this machine is 203"), "{}", text(&r));

    // A TURN server of somebody else proves nothing.
    w.unreachable.clear();
    w.turn_error = Some(401);
    let r = s.look(&w);
    assert!(
        check(&r, "voice.address").status != Status::Problem,
        "{}",
        text(&r)
    );
}

#[test]
fn long_certificates() {
    let s = Stack::new();
    let mut w = World::healthy();
    let mut look = |before: u64, after: u64| {
        let mut r = response(200, "ok");
        r.validity = Some((NOW - before * DAY, NOW + after * DAY));
        w.answers.insert(format!("{DOMAIN} /readyz"), Ok(r));
        check(&s.look(&w), "web.certificate").status
    };
    assert_eq!(look(323, 75), Status::Ok);
    assert_eq!(look(2950, 700), Status::Ok);
    assert_eq!(look(388, 10), Status::Problem);
}

#[test]
fn a_clock_that_is_far_off() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.clock_off = 400 * DAY;
    let r = s.look(&w);
    is(&r, "machine.clock", Status::Problem, "400 days ahead");
    is(&r, "web.certificate", Status::Unknown, "clock");
    let problems: Vec<_> = r
        .checks
        .iter()
        .filter(|c| c.status == Status::Problem)
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(problems, ["machine.clock"], "{}", text(&r));
}

#[test]
fn whom_it_talks_to() {
    let s = Stack::new();
    let mut w = World::healthy();
    let many = (1..20).map(|n| IpAddr::V4(Ipv4Addr::new(198, 51, 100, n)));
    w.dns.insert(AUTH.to_owned(), many.collect());
    s.look(&w);
    let own = [DOMAIN, AUTH, TURN, REGISTRY];
    for (host, to) in w.asked.lock().unwrap().iter() {
        assert!(own.contains(&host.as_str()), "{host}");
        assert!(to.len() <= 4, "{host}: {to:?}");
        // In the clear: with a wrong clock no certificate is good.
        assert!(host != REGISTRY || to[0].port() == 80);
    }
}

#[test]
fn no_time_left() {
    let s = Stack::new();
    let w = World::healthy();
    let r = s.look_until(&w, Instant::now());
    for id in ["machine.all", "names.all", "web.all", "voice.all"] {
        is(&r, id, Status::Unknown, "too long");
    }
    assert!(w.asked.lock().unwrap().is_empty());
    only(&r, &[]);
}

#[test]
fn colours_do_not_hide_the_cause() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.stop("harmony");
    let request = "\x1b[32m INFO\x1b[0m request error=none path=/error ip=198.51.100.99\n";
    w.log = format!(
        "\x1b[2m12:00\x1b[0m \x1b[31mERROR\x1b[0m the \x1b]0;title\x07cause\x08\u{9b}2J\n{}",
        request.repeat(3)
    );
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Problem, "ERROR the cause");
    let shown = text(&r);
    assert!(!shown.contains("request"), "{shown}");
    assert!(
        !shown.contains(|c: char| c.is_control() && c != '\n'),
        "{shown:?}"
    );
}

#[test]
fn ordinary_lines_are_no_errors() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.log = "INFO request path=/a error=none\n\
             {\"level\":\"info\",\"error\":null,\"msg\":\"handled\"}\n\
             2026-12-26 10:00:00 UTC [1] LOG:  no error at all\n\
             \"GET /error HTTP/1.1\" 200\n"
        .to_owned();
    // Unhealthy: nothing loud in the log, so only the command that shows it.
    w.set("harmony").health = "unhealthy".to_owned();
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Problem, "logs harmony");
    let c = check(&r, "services.harmony");
    assert!(!c.message.contains("Its log says"), "{}", c.message);

    // Stopped by somebody.
    for code in [0, 143] {
        let mut w = w.clone();
        w.stop("harmony");
        w.set("harmony").exit_code = code;
        let r = s.look(&w);
        is(&r, "services.harmony", Status::Problem, "by somebody");
        is(&r, "services.harmony", Status::Problem, "up -d");
        let c = check(&r, "services.harmony");
        assert!(!c.message.contains("Its log says"), "{}", c.message);
    }

    // It gave up: its last words count, however they look.
    w.stop("harmony");
    w.log += "harmony-server: invalid configuration: no domain\n";
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Problem, "no domain");
    assert!(!text(&r).contains("handled"), "{}", text(&r));

    w.set("harmony").exit_code = 137;
    w.set("harmony").out_of_memory = true;
    is(&s.look(&w), "services.harmony", Status::Problem, "memory");
}

#[test]
fn no_part_of_a_secret_is_shown() {
    let s = Stack::new();
    let env = s.dir.join(".env");
    let own = "SMTP_PASSWORD=hunter2hunter2\nMY_PLAIN=visible-value\n";
    fs::write(&env, fs::read_to_string(&env).unwrap() + own).unwrap();
    let mut w = World::healthy();
    w.stop("harmony");
    let secret = s.secrets()[0].clone();
    w.log = format!(
        "ERROR {} {secret}\n\
         ERROR 12:00:01 login of someone@example.net from 198.51.100.99:4711 and 2001:db8::77 \
         with hunter2hunter2 visible-value\n\
         ERROR at 12:00:02 api_token=abc123 Authorization: Bearer zyx987 smtp://me:pw99@mail\n",
        "x".repeat(170)
    );
    let shown = text(&s.look(&w));
    for hidden in [
        &secret[..12],
        "hunter2",
        "someone@",
        "198.51.100.99",
        "2001:db8::77",
        "abc123",
        "zyx987",
        "pw99",
    ] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }
    assert!(shown.contains("visible-value"), "{shown}");
    assert!(shown.contains("12:00:01"), "{shown}");
}

/// The report for somebody who does not own the folder.
fn as_another_user(s: &Stack, w: &World) -> Report {
    use rustix::thread::set_thread_res_uid;
    let open = fs::Permissions::from_mode(0o755);
    fs::set_permissions(s.tmp.path(), open.clone()).unwrap();
    fs::set_permissions(&s.dir, open).unwrap();
    std::thread::scope(|t| {
        t.spawn(|| {
            // Only root can become somebody else; everybody can take rights from themselves.
            let nobody = rustix::process::Uid::from_raw(65534);
            if set_thread_res_uid(nobody, nobody, nobody).is_err() {
                let none = fs::Permissions::from_mode(0o000);
                fs::set_permissions(s.dir.join(".env"), none.clone()).unwrap();
                fs::set_permissions(s.dir.join("data"), none).unwrap();
            }
            let r = s.look(w);
            for f in [".env", "data"] {
                let _ = fs::set_permissions(s.dir.join(f), fs::Permissions::from_mode(0o700));
            }
            r
        })
        .join()
        .unwrap()
    })
}

#[test]
fn another_user_sees_no_faults() {
    let s = Stack::new();
    let data = fs::Permissions::from_mode(0o700);
    fs::set_permissions(s.dir.join("data"), data).unwrap();
    let mut w = World::healthy();
    w.set("harmony").health = "unhealthy".to_owned();
    w.log = "ERROR something-with-a-secret".to_owned();
    let r = as_another_user(&s, &w);
    is(&r, "folder.files", Status::Unknown, "sudo");
    is(&r, "folder.data", Status::Unknown, "sudo");
    // Without .env nobody knows what is secret.
    assert!(!text(&r).contains("something-with"), "{}", text(&r));
    only(&r, &["services.harmony"]);

    // The containers are another user's too, and the router does not lead back in.
    let mut w = World::healthy();
    w.at_home();
    w.containers.clear();
    let r = as_another_user(&s, &w);
    is(&r, "services.harmony", Status::Unknown, "sudo");
    is(&r, "machine.ports", Status::Unknown, "sudo");
    only(&r, &[]);
}

#[test]
fn started_by_another_program() {
    let s = Stack::new();
    let mut w = World::healthy();
    for c in &mut w.containers {
        c.folder = "/data/compose/12".to_owned();
    }
    let r = s.look(&w);
    is(&r, "services.engine", Status::Problem, "/data/compose/12");
    let env = s.dir.join(".env");
    let own = format!("STACK_DIR={}\n", s.dir.display());
    fs::write(&env, fs::read_to_string(&env).unwrap() + &own).unwrap();
    is(&s.look(&w), "services.engine", Status::Ok, "");
}

#[test]
fn volumes_and_the_disk_of_the_engine() {
    let s = Stack::with(|a| a.storage = Storage::Volumes);
    let mut w = World::healthy();
    let all = ["postgres", "harmony", "pocket-id", "caddy", "coturn"];
    w.volumes = all.map(|v| format!("chat_{v}-data")).to_vec();
    let r = s.look(&w);
    is(&r, "folder.data", Status::Ok, "");
    is(&r, "folder.disk", Status::Ok, "");
    only(&r, &[]);
    w.volumes.remove(1);
    w.engine_disk = 100 << 20;
    let r = s.look(&w);
    is(&r, "folder.data", Status::Problem, "chat_harmony-data");
    is(&r, "folder.disk", Status::Problem, "/var/lib/docker");
    only(&r, &["folder.data", "folder.disk"]);
}

#[test]
fn a_published_port_with_nobody_behind_it() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.empty = vec![7882];
    let r = s.look(&w);
    is(&r, "voice.media", Status::Problem, "7882");
    only(&r, &["voice.media"]);
}

#[test]
fn what_turn_answers() {
    let s = Stack::behind(Kind::Container, |_| {});
    let mut w = World::without_caddy(&s);
    w.turn_error = Some(401);
    let r = s.look(&w);
    is(&r, "voice.turn", Status::Problem, "coturn chat-server");
    is(
        &r,
        "voice.turn",
        Status::Problem,
        &format!("cd {} ", s.dir.display()),
    );
    w.turn_error = Some(486);
    is(&s.look(&w), "voice.turn", Status::Unknown, "486");
}

#[test]
fn a_first_start() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.set("postgres").health = "starting".to_owned();
    let harmony = w.set("harmony");
    harmony.state = "created".to_owned();
    harmony.health = String::new();
    w.listening.retain(|(_, port)| *port != 7882);
    w.closed = vec![("tcp", 7882), ("udp", 7882)];
    w.answer(DOMAIN, "/readyz", 502, "");
    let r = s.look(&w);
    is(&r, "services.harmony", Status::Note, "waits for postgres");
    is(&r, "web.ready", Status::Unknown, "starting");
    only(&r, &[]);
}

#[test]
fn an_open_path_counts_when_another_is_silent() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.answer(AUTH, "/setup", 200, "");
    let silent = Err(Failure::Other("timed out".to_owned()));
    w.answers.insert(format!("{AUTH} /signup/setup"), silent);
    is(&s.look(&w), "web.setup", Status::Problem, "/setup");
}

#[test]
fn odd_records() {
    let s = Stack::new();
    let mut w = World::healthy();
    w.dns
        .insert(DOMAIN.to_owned(), vec!["127.0.1.1".parse().unwrap()]);
    is(&s.look(&w), "names.domain", Status::Note, "/etc/hosts");

    let own: IpAddr = "2001:db8::5".parse().unwrap();
    w.interfaces = vec![own];
    w.dns.insert(DOMAIN.to_owned(), vec![own]);
    is(&s.look(&w), "names.domain", Status::Note, "IPv4");

    // A second address of this machine is as good as the first.
    let mut w = World::healthy();
    w.public_ip = Some(ELSEWHERE);
    w.interfaces = vec![HERE.into()];
    let r = s.look(&w);
    is(&r, "voice.address", Status::Ok, "203.0.113.5");
    is(&r, "names.domain", Status::Ok, "");
}

#[test]
fn a_reset_that_was_cut_off() {
    let s = Stack::new();
    let said = "A full reset was interrupted.\nMove that back:\n  mv -n before-reset-1/* .\n";
    fs::write(s.dir.join("reset-not-finished.txt"), said).unwrap();
    let r = s.look(&World::healthy());
    is(
        &r,
        "folder.unfinished",
        Status::Problem,
        "mv -n before-reset-1/* .",
    );
    only(&r, &["folder.unfinished"]);
    // Also when the settings are gone already.
    fs::remove_file(s.dir.join(".env")).unwrap();
    fs::remove_file(s.dir.join("harmony-deploy.toml")).unwrap();
    let r = s.look(&World::healthy());
    is(
        &r,
        "folder.unfinished",
        Status::Problem,
        "mv -n before-reset-1/* .",
    );
}

/// The first thing to settle, whatever else is wrong; also when the answers cannot be read.
#[test]
fn work_that_was_cut_off() {
    let s = Stack::new();
    let note = "engine = \"podman\"\n[upgrade]\nstage = \"changing\"\nfrom = \"x/old:1\"\nto = \"x/new:2\"\nbackup = \"/b/one\"\n";
    fs::write(s.dir.join(".harmony-deploy-unfinished"), note).unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.unfinished", Status::Problem, "recover --back");
    only(&r, &["folder.unfinished"]);
    assert_eq!(r.checks[0].id, "folder.unfinished");

    fs::write(s.dir.join("harmony-deploy.toml"), "domain = [").unwrap();
    let r = s.look(&World::healthy());
    is(&r, "folder.unfinished", Status::Problem, "recover");
}

#[test]
fn the_administrator() {
    let s = Stack::new();
    let mut world = World::healthy();
    world.log = "WARN identity provider setup starting\n\
                 WARN ADMIN FAILED: Pocket ID answered 400 for /api/users\n"
        .to_owned();
    let r = s.look(&world);
    is(
        &r,
        "services.administrator",
        Status::Problem,
        "answered 400",
    );
    world.log = "WARN ADMIN READY: username=kim\n".to_owned();
    let r = s.look(&world);
    is(&r, "services.administrator", Status::Ok, "kim@");
    // The log no longer says it, the folder does.
    world.log = String::new();
    std::fs::write(
        s.dir.join("administrator.txt"),
        "username=lee\nemail=admin@example.org\n",
    )
    .unwrap();
    is(
        &s.look(&world),
        "services.administrator",
        Status::Ok,
        "lee@",
    );
}
