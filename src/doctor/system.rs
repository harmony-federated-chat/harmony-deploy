// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The sources of this machine.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::http::Timed;
use super::sources::*;
use crate::net;
use crate::ops::{Context, engine::Engine, engine::SOON, engine::TOO_LONG, engine_flag};

/// The system's resolver, so what this machine gets. `pinned` names have their own answers.
pub struct Resolver {
    pub pinned: Vec<(String, IpAddr)>,
}

impl Dns for Resolver {
    fn lookup(&self, name: &str) -> Result<Vec<IpAddr>, String> {
        let pinned: Vec<_> = self
            .pinned
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, ip)| *ip)
            .collect();
        if !pinned.is_empty() {
            return Ok(pinned);
        }
        // The system's own limit is long, and there is no way to give it another.
        let (answer, found) = mpsc::channel();
        let asked = name.to_owned();
        std::thread::spawn(move || {
            let found = (asked.as_str(), 0).to_socket_addrs();
            let found = found.map(|all| all.map(|a| a.ip()).collect());
            // Nobody waits for a late one.
            let _ = answer.send(found);
        });
        let found = found
            .recv_timeout(DNS_LIMIT)
            .map_err(|_| "DNS took too long".to_owned())?;
        let mut all: Vec<_> = found.map_err(|e| e.to_string())?;
        all.sort();
        all.dedup();
        if all.is_empty() {
            return Err("no address".into());
        }
        Ok(all)
    }
}

const DNS_LIMIT: Duration = Duration::from_secs(8);

pub struct Sockets;

struct Udp(UdpSocket);

impl Channel for Udp {
    fn exchange(&mut self, message: &[u8]) -> Result<Vec<u8>, String> {
        let mut answer = vec![0; 2048];
        let mut last = String::new();
        // A lost packet is no fault.
        for _ in 0..3 {
            self.0.send(message).map_err(|e| e.to_string())?;
            match self.0.recv(&mut answer) {
                Ok(n) => {
                    answer.truncate(n);
                    return Ok(answer);
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(last)
    }
}

struct Tcp(Timed);

impl Channel for Tcp {
    fn exchange(&mut self, message: &[u8]) -> Result<Vec<u8>, String> {
        let text = |e: std::io::Error| e.to_string();
        self.0.write_all(message).map_err(text)?;
        let mut answer = vec![0; 20];
        self.0.read_exact(&mut answer).map_err(text)?;
        let length = usize::from(u16::from_be_bytes([answer[2], answer[3]]));
        answer.resize(20 + length.min(2048), 0);
        self.0.read_exact(&mut answer[20..]).map_err(text)?;
        Ok(answer)
    }
}

impl Wire for Sockets {
    fn held(&self, to: SocketAddr) -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        let mut stream = TcpStream::connect_timeout(&to, Duration::from_secs(3)).map_err(text)?;
        let wait = Some(Duration::from_millis(700));
        stream.set_read_timeout(wait).map_err(text)?;
        match stream.read(&mut [0]) {
            Ok(0) => Err("the connection ends at once".to_owned()),
            Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Err(text(e))
            }
            _ => Ok(()),
        }
    }

    fn open(&self, to: SocketAddr, protocol: Protocol) -> Result<Box<dyn Channel>, String> {
        let text = |e: std::io::Error| e.to_string();
        let wait = Some(Duration::from_secs(1));
        match protocol {
            Protocol::Udp => {
                let local: IpAddr = match to {
                    SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
                    SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
                };
                let socket = UdpSocket::bind((local, 0)).map_err(text)?;
                socket.connect(to).map_err(text)?;
                socket.set_read_timeout(wait).map_err(text)?;
                Ok(Box::new(Udp(socket)))
            }
            Protocol::Tcp => {
                let stream =
                    TcpStream::connect_timeout(&to, Duration::from_secs(3)).map_err(text)?;
                let until = Instant::now() + Duration::from_secs(4);
                Ok(Box::new(Tcp(Timed::new(stream, until))))
            }
        }
    }
}

pub struct System;

impl Clock for System {
    fn now(&self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        now.map_or(0, |d| d.as_secs())
    }
}

impl Host for System {
    fn public_ip(&self) -> Option<Ipv4Addr> {
        net::public_ip()
    }

    fn addresses(&self) -> Vec<IpAddr> {
        let v6 = fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
        v6.lines()
            .filter_map(|l| u128::from_str_radix(l.split(' ').next()?, 16).ok())
            .map(|n| IpAddr::V6(Ipv6Addr::from(n)))
            .chain(
                own_v4(&fs::read_to_string("/proc/net/fib_trie").unwrap_or_default())
                    .into_iter()
                    .chain(net::public_ip())
                    .map(IpAddr::V4),
            )
            .collect()
    }

    fn memory(&self) -> Option<(u64, u64)> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let get = |name: &str| {
            let line = text.lines().find_map(|l| l.strip_prefix(name))?;
            let kb: u64 = line.split_whitespace().next()?.parse().ok()?;
            Some(kb * 1024)
        };
        Some((get("MemAvailable:")?, get("MemTotal:")?))
    }

    fn free_space(&self, dir: &Path) -> Option<u64> {
        let s = rustix::fs::statvfs(dir).ok()?;
        Some(s.f_bavail * s.f_frsize)
    }

    fn listening(&self) -> Vec<(Protocol, u16)> {
        let mut all = Vec::new();
        for (file, protocol, state) in [
            ("tcp", Protocol::Tcp, "0A"),
            ("tcp6", Protocol::Tcp, "0A"),
            ("udp", Protocol::Udp, "07"),
            ("udp6", Protocol::Udp, "07"),
        ] {
            let text = fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default();
            all.extend(text.lines().skip(1).filter_map(|line| {
                let mut fields = line.split_whitespace();
                let local = fields.nth(1)?;
                let port = u16::from_str_radix(local.rsplit_once(':')?.1, 16).ok()?;
                (fields.nth(1)? == state).then_some((protocol, port))
            }));
        }
        all
    }
}

/// The machine's own addresses in the kernel's table of routes: each is a line, and the next one
/// says `/32 host LOCAL`.
fn own_v4(table: &str) -> Vec<Ipv4Addr> {
    let lines: Vec<_> = table.lines().map(str::trim).collect();
    let mut all: Vec<_> = lines
        .windows(2)
        .filter(|w| w[1] == "/32 host LOCAL")
        .filter_map(|w| w[0].strip_prefix("|-- ")?.parse().ok())
        .collect();
    all.sort();
    all.dedup();
    all
}

static NEVER: AtomicBool = AtomicBool::new(false);
const LIMIT: Duration = Duration::from_secs(12);

/// docker or podman.
pub struct Containers<'a> {
    /// The one that was asked for.
    given: Option<&'a str>,
    /// The one that is used, or the name of the one that did not say what it has, and why.
    engine: Result<Engine<'a>, (String, String)>,
    until: Instant,
    /// What it said when it did not answer in time. It is not asked again: the rest needs the
    /// time.
    hangs: Mutex<Option<String>>,
}

impl<'a> Containers<'a> {
    /// `program`, or the one that has the stack called `project` in `dir`. After `until` it is not
    /// asked any more.
    pub fn new(program: Option<&'a str>, dir: &Path, project: &str, until: Instant) -> Self {
        let cx = Context {
            engine: program,
            cancel: &NEVER,
            progress: &|_| {},
            patience: LIMIT,
        };
        Self {
            given: program,
            engine: Engine::choose(&cx, dir, project, SOON)
                .map_err(|refused| (refused.program.clone(), refused.why.0.clone())),
            until,
            hangs: Mutex::new(None),
        }
    }

    fn engine(&self) -> Result<&Engine<'a>, String> {
        self.engine.as_ref().map_err(|(_, why)| why.clone())
    }

    fn ask(&self, args: &[&str]) -> Result<String, String> {
        let hangs = || self.hangs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = &*hangs() {
            return Err(e.clone());
        }
        let call = self.engine()?.call(args).limit(self.limit()?);
        let answer = call.output().map_err(|e| e.0);
        if let Err(e) = &answer
            && e.contains(TOO_LONG)
        {
            *hangs() = Some(e.clone());
        }
        answer
    }

    fn limit(&self) -> Result<Duration, String> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("it took too long".to_owned());
        }
        Ok(left.min(LIMIT))
    }
}

impl Runtime for Containers<'_> {
    fn flag(&self) -> String {
        engine_flag(self.given, &self.name())
    }

    fn name(&self) -> String {
        match &self.engine {
            Ok(engine) => engine.name().to_owned(),
            Err((name, _)) => name.clone(),
        }
    }

    fn available(&self) -> Result<(), String> {
        self.ask(&["ps", "-q"])?;
        self.ask(&["compose", "version"]).map(drop)
    }

    fn containers(&self, project: &str) -> Result<Vec<Container>, String> {
        let filter = format!("label=com.docker.compose.project={project}");
        let ids = self.ask(&["ps", "-a", "-q", "--filter", &filter])?;
        let ids: Vec<_> = ids.split_whitespace().collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // As JSON: what a template can say about a missing health check differs between engines.
        let mut args = vec!["inspect"];
        args.extend(&ids);
        inspected(&self.ask(&args)?)
    }

    fn log(&self, container: &str) -> String {
        let (Ok(engine), Ok(limit)) = (self.engine(), self.limit()) else {
            return String::new();
        };
        let mut out = Vec::new();
        let call = engine.call(&["logs", "--tail", "60", container]);
        let said = call
            .limit(limit)
            .run(&mut std::io::empty(), &mut out)
            .unwrap_or_default();
        String::from_utf8_lossy(&out).into_owned() + &said
    }

    fn whole_log(&self, container: &str) -> String {
        let (Ok(engine), Ok(limit)) = (self.engine(), self.limit()) else {
            return String::new();
        };
        let mut out = Vec::new();
        let call = engine.call(&["logs", container]);
        let said = call
            .limit(limit)
            .run(&mut std::io::empty(), &mut out)
            .unwrap_or_default();
        String::from_utf8_lossy(&out).into_owned() + &said
    }

    fn storage(&self) -> Option<PathBuf> {
        let what = match self.engine().ok()?.is_podman() {
            true => "{{.Store.GraphRoot}}",
            false => "{{.DockerRootDir}}",
        };
        let folder = self.ask(&["info", "-f", what]).ok()?;
        Some(PathBuf::from(folder.trim())).filter(|f| f.is_absolute())
    }

    fn volumes(&self) -> Result<Vec<String>, String> {
        let list = self.ask(&["volume", "ls", "-q"])?;
        Ok(list.lines().map(|l| l.trim().to_owned()).collect())
    }
}

/// What `inspect` says about containers. Only what is needed is kept: it has their secrets too.
fn inspected(json: &str) -> Result<Vec<Container>, String> {
    let all: Vec<Value> =
        serde_json::from_str(json).map_err(|_| "inspect gave no readable answer".to_owned())?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    Ok(all
        .iter()
        // What `compose run` started has the name of the service too.
        .filter(|c| {
            let once = &c["Config"]["Labels"]["com.docker.compose.oneoff"];
            !once
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        })
        .map(|c| {
            let labels = &c["Config"]["Labels"];
            let bindings = c["HostConfig"]["PortBindings"].as_object();
            Container {
                id: text(&c["Id"]),
                service: text(&labels["com.docker.compose.service"]),
                state: text(&c["State"]["Status"]),
                health: text(&c["State"]["Health"]["Status"]),
                restarts: c["RestartCount"].as_u64().unwrap_or(0),
                exit_code: c["State"]["ExitCode"].as_i64().unwrap_or(0),
                out_of_memory: c["State"]["OOMKilled"].as_bool().unwrap_or(false),
                folder: text(&labels["com.docker.compose.project.working_dir"]),
                bindings: bindings
                    .into_iter()
                    .flatten()
                    .flat_map(|(port, at)| {
                        at.as_array().into_iter().flatten().filter_map(move |at| {
                            let (port, protocol) = port.split_once('/')?;
                            Some(Binding {
                                port: port.parse().ok()?,
                                protocol: match protocol {
                                    "udp" => Protocol::Udp,
                                    _ => Protocol::Tcp,
                                },
                                host_ip: text(&at["HostIp"]),
                                host_port: at["HostPort"].as_str()?.parse().ok()?,
                            })
                        })
                    })
                    .collect(),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_inspect_says() {
        let all = inspected(
            r#"[{"Id":"ab","RestartCount":2,"State":{"Status":"running","ExitCode":0},
            "Config":{"Labels":{"com.docker.compose.service":"harmony"}},
            "HostConfig":{"PortBindings":{"7882/udp":[{"HostIp":"","HostPort":"7882"}],
            "8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080"}]}}}]"#,
        )
        .unwrap();
        let c = &all[0];
        assert_eq!((c.service.as_str(), c.restarts), ("harmony", 2));
        assert_eq!(c.health, "");
        assert_eq!(c.bindings.len(), 2);
        assert!(
            c.bindings
                .iter()
                .any(|b| b.protocol == Protocol::Udp && b.host_port == 7882)
        );
        assert!(c.bindings.iter().any(|b| b.host_ip == "127.0.0.1"));
        assert!(inspected("nothing").is_err());
    }

    #[test]
    fn a_container_of_compose_run_is_not_the_service() {
        let one = |once: &str| {
            format!(
                r#"[{{"State":{{"OOMKilled":true}},"Config":{{"Labels":{{
                "com.docker.compose.service":"harmony","com.docker.compose.oneoff":"{once}"}}}}}}]"#
            )
        };
        assert!(inspected(&one("True")).unwrap().is_empty());
        assert!(inspected(&one("False")).unwrap()[0].out_of_memory);
    }

    #[test]
    fn own_addresses() {
        let table = "Local:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 192.0.2.0\n        /24 link UNICAST\n\
                     \x20    |-- 192.0.2.7\n        /32 host LOCAL\n     |-- 192.0.2.255\n\
                     \x20       /32 link BROADCAST\n";
        assert_eq!(own_v4(table), [Ipv4Addr::new(192, 0, 2, 7)]);
    }

    #[test]
    fn a_connection_that_ends_at_once() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            drop(listener.accept());
            let kept = listener.accept();
            std::thread::sleep(Duration::from_secs(1));
            drop(kept);
        });
        assert!(Sockets.held(to).is_err());
        assert!(Sockets.held(to).is_ok());
        server.join().unwrap();
        assert!(Sockets.held(to).is_err());
    }
}
