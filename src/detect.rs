// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What this machine and the domain look like, for suggestions. Everything found is a value with
//! a reason, never a decision. All of it may take seconds, so ask from another thread.

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::net;
use crate::proxy::{Kind, Software};

/// How long one question may take.
const SHORT: Duration = Duration::from_secs(3);

/// Where the answers come from. The tests have a machine of their own.
pub trait Machine: Send + Sync {
    fn read(&self, path: &str) -> Option<String>;
    /// The output of a program that ended well and in time.
    fn run(&self, program: &str, args: &[&str]) -> Option<String>;
    /// The names of the running programs outside containers.
    fn programs(&self) -> Vec<String>;
    /// This machine's address on its way to the internet.
    fn local_ip(&self) -> Option<Ipv4Addr>;
    /// The address that somebody outside sees.
    fn outside_ip(&self) -> Option<Ipv4Addr>;
    /// The records of a name. `None`: nobody answered. Empty: there are none.
    fn dns(&self, name: &str, what: Record) -> Option<Vec<String>>;
    /// The `Server` header of a web server; empty when it does not say.
    fn web_server(&self, host: &str) -> Option<String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    A = 1,
    Ns = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundProxy {
    pub kind: Kind,
    pub software: Software,
    pub network: Option<String>,
    /// The name of the container or program.
    pub name: String,
    /// It has port 80 or 443.
    pub has_web_ports: bool,
}

impl FoundProxy {
    /// `Nginx Proxy Manager, in the container npm`
    pub fn describe(&self) -> String {
        match (self.kind, self.software) {
            (Kind::Host, Software::Other) => format!("{}, on this machine", self.name),
            (Kind::Host, s) => format!("{}, on this machine", title(s)),
            (_, s) if self.name == "cloudflared" => title(s).to_owned(),
            (_, s) => format!("{}, in the container {}", title(s), self.name),
        }
    }

    /// The answers this proxy means.
    pub fn answers(&self) -> Vec<(&'static str, String)> {
        let word = |s: Software| match toml::Value::try_from(s) {
            Ok(toml::Value::String(s)) => s,
            _ => String::new(),
        };
        let mut all = vec![
            ("proxy.kind", self.kind.name().to_owned()),
            ("proxy.software", word(self.software)),
        ];
        all.extend(self.network.iter().map(|n| ("proxy.network", n.clone())));
        all
    }
}

fn title(s: Software) -> &'static str {
    match s {
        Software::Caddy => "Caddy",
        Software::Nginx => "nginx",
        Software::NginxProxyManager => "Nginx Proxy Manager",
        Software::Traefik => "Traefik",
        Software::Haproxy => "HAProxy",
        Software::Cloudflared => "Cloudflare Tunnel",
        Software::Pangolin => "Pangolin",
        Software::Other => "A proxy",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub field: &'static str,
    pub value: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Look {
    /// docker or podman, when it answers.
    pub engine: Option<String>,
    /// Installed, but they do not answer this user.
    pub silent: Vec<String>,
    /// Which of 80 and 443 are taken.
    pub taken: Vec<u16>,
    /// The likeliest first.
    pub proxies: Vec<FoundProxy>,
    pub local_ip: Option<Ipv4Addr>,
    pub outside_ip: Option<Ipv4Addr>,
}

/// Looks at the machine. `engine`: the one that was asked for. `address`: whether the address that
/// others see has to be found out, which may need a question to a server outside.
pub fn look(m: &dyn Machine, engine: Option<&str>, address: bool) -> Look {
    let candidates = engine.map_or(vec!["docker", "podman"], |e| vec![e]);
    let format = "{{.Names}}|{{.Image}}|{{.Ports}}|{{.Networks}}";
    let mut found = Look::default();
    // The first that answers is the one that starts the server. A proxy in another one cannot
    // join its networks.
    for engine in candidates {
        if let Some(list) = m.run(engine, &["ps", "--format", format]) {
            found.engine = Some(engine.to_owned());
            found
                .proxies
                .extend(list.lines().filter_map(container_proxy));
            break;
        }
        if m.run(engine, &["--version"]).is_some() {
            found.silent.push(engine.to_owned());
        }
    }
    found.taken = [80, 443]
        .into_iter()
        .filter(|port| {
            ["/proc/net/tcp", "/proc/net/tcp6"]
                .iter()
                .any(|f| listens(&m.read(f).unwrap_or_default(), *port))
        })
        .collect();
    let in_container = found.proxies.iter().any(|p| p.has_web_ports);
    for (program, software) in [
        ("nginx", Software::Nginx),
        ("caddy", Software::Caddy),
        ("haproxy", Software::Haproxy),
        ("traefik", Software::Traefik),
        ("apache2", Software::Other),
        ("httpd", Software::Other),
        ("cloudflared", Software::Cloudflared),
        ("newt", Software::Pangolin),
    ] {
        let tunnel = matches!(software, Software::Cloudflared | Software::Pangolin);
        if m.programs().iter().any(|p| p == program) {
            found.proxies.push(FoundProxy {
                kind: if tunnel { Kind::Tunnel } else { Kind::Host },
                software,
                network: None,
                name: program.to_owned(),
                has_web_ports: !tunnel && !found.taken.is_empty() && !in_container,
            });
        }
    }
    // A tunnel needs no port. Another program without the web ports is there for something else.
    found
        .proxies
        .retain(|p| p.has_web_ports || p.kind == Kind::Tunnel);
    found.proxies.sort_by_key(|p| !p.has_web_ports);
    found.local_ip = m.local_ip();
    found.outside_ip = found.local_ip.filter(|ip| net::is_public(*ip)).or_else(|| {
        let ip = address.then(|| m.outside_ip()).flatten();
        ip.filter(|ip| net::is_public(*ip))
    });
    found
}

impl Look {
    pub fn suggestions(&self) -> Vec<Suggestion> {
        let mut all = Vec::new();
        let mut add = |field, value: String, reason: String| {
            all.push(Suggestion {
                field,
                value,
                reason,
            });
        };
        if let Some(p) = self.proxies.first() {
            let why = format!("found {}", p.describe());
            for (field, value) in p.answers() {
                add(field, value, why.clone());
            }
        } else if !self.taken.is_empty() {
            let why = format!("something has port {}", self.taken[0]);
            add("proxy.kind", "host".into(), why.clone());
            add("proxy.software", "other".into(), why);
        }
        if let Some(ip) = self.outside_ip {
            let why = if self.local_ip == Some(ip) {
                "this machine's own address"
            } else {
                "how others see this machine, a server of OpenDNS says"
            };
            add("voice.public_ips", ip.to_string(), why.into());
        }
        if let Some(ip) = self.local_ip.filter(|ip| net::is_private(IpAddr::V4(*ip))) {
            let why = "this machine's address in your network";
            add("proxy.listen", ip.to_string(), why.into());
        }
        all
    }

    /// What somebody should know before the first question is answered.
    pub fn warnings(&self) -> Vec<String> {
        let mut all = Vec::new();
        if let Some(silent) = self.silent.first() {
            let mut text = format!(
                "{silent} is installed, but it does not answer you. Is it running, and may you use \
                 it? "
            );
            if silent == "docker" {
                text += "On most machines only root and the members of the group docker may: run \
                         this with sudo, or add yourself (sudo usermod -aG docker \"$(id -un)\") \
                         and log in again. ";
            }
            text += &match &self.engine {
                Some(used) => format!("Until then the server gets {used}."),
                None => "You can answer the questions and get the files, but starting the server \
                         has to wait."
                    .to_owned(),
            };
            all.push(text);
        } else if self.engine.is_none() {
            all.push(
                "Neither docker nor podman answers here. The server needs one of them. You can \
                 answer the questions and get the files, but starting it has to wait."
                    .to_owned(),
            );
        }
        if self.local_ip.is_some_and(net::is_cgnat) {
            all.push(
                "Your provider shares one public address between customers (CGNAT). People outside \
                 cannot reach this machine directly. A tunnel works for the web, but voice needs an \
                 address of your own: ask the provider."
                    .to_owned(),
            );
        }
        all
    }
}

/// A line of `docker ps`.
fn container_proxy(line: &str) -> Option<FoundProxy> {
    let mut parts = line.split('|').map(str::trim);
    let (name, image) = (parts.next()?, parts.next()?);
    let (ports, networks) = (parts.next()?, parts.next().unwrap_or_default());
    let image = image.split('@').next()?;
    let short = image.rsplit('/').next()?.split(':').next()?;
    let software = match short {
        "nginx-proxy-manager" | "npmplus" => Software::NginxProxyManager,
        "traefik" => Software::Traefik,
        "swag" | "nginx" | "nginx-proxy" | "openresty" => Software::Nginx,
        "haproxy" => Software::Haproxy,
        "cloudflared" => Software::Cloudflared,
        "newt" => Software::Pangolin,
        s if s.starts_with("caddy") => Software::Caddy,
        _ => return None,
    };
    let tunnel = matches!(software, Software::Cloudflared | Software::Pangolin);
    let networks: Vec<_> = networks
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    // On the machine's own network it is like an installed program.
    let host = networks == ["host"];
    let own = |n: &&&str| !["bridge", "host", "none", "podman"].contains(*n);
    let named = networks.iter().filter(own);
    let network = named
        .clone()
        .find(|n| n.contains("proxy"))
        .or_else(|| named.clone().next())
        .map(|n| (*n).to_owned());
    Some(FoundProxy {
        kind: match (tunnel, host) {
            (true, _) => Kind::Tunnel,
            (_, true) => Kind::Host,
            _ => Kind::Container,
        },
        software,
        network,
        name: name.to_owned(),
        has_web_ports: !tunnel && (host || [":80->", ":443->"].iter().any(|p| ports.contains(p))),
    })
}

/// Whether something listens on the port, in the text of `/proc/net/tcp`.
fn listens(table: &str, port: u16) -> bool {
    let end = format!(":{port:04X}");
    table.lines().skip(1).any(|l| {
        let mut fields = l.split_whitespace().skip(1);
        let local = fields.next().unwrap_or_default();
        // Not what listens for this machine only.
        local.ends_with(&end) && fields.nth(1) == Some("0A") && !local.starts_with("0100007F")
    })
}

/// The program of a proxy on another machine, by what its web server says.
pub fn software_at(m: &dyn Machine, host: &str) -> Option<Suggestion> {
    let says = m.web_server(host)?.to_lowercase();
    let value = ["openresty", "nginx", "caddy"]
        .into_iter()
        .find(|s| says.starts_with(s))?;
    let value = if value == "openresty" {
        "nginx-proxy-manager"
    } else {
        value
    };
    Some(Suggestion {
        field: "proxy.software",
        value: value.to_owned(),
        reason: format!("{host} says {says}"),
    })
}

/// Who runs the DNS of a name: the names of the servers, from the name upwards.
pub fn dns_provider(m: &dyn Machine, name: &str) -> Option<String> {
    let mut at = name;
    while at.contains('.') {
        if let Some(server) = m.dns(at, Record::Ns)?.first() {
            let server = server.to_lowercase();
            for (part, title) in [
                (".cloudflare.com", "Cloudflare"),
                (".awsdns", "Amazon Route 53"),
                (".googledomains.com", "Google"),
                (".hetzner.", "Hetzner"),
                (".ovh.", "OVH"),
                (".gandi.net", "Gandi"),
                (".digitalocean.com", "DigitalOcean"),
                (".domaincontrol.com", "GoDaddy"),
                (".registrar-servers.com", "Namecheap"),
            ] {
                if server.contains(part) {
                    return Some(title.to_owned());
                }
            }
            return Some(server);
        }
        at = at.split_once('.')?.1;
    }
    None
}

pub struct Real;

impl Machine for Real {
    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    fn run(&self, program: &str, args: &[&str]) -> Option<String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = out.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        // A slow disk or a sleeping podman needs a while.
        let end = Instant::now() + 4 * SHORT;
        loop {
            match child.try_wait().ok()? {
                Some(status) => return reader.join().ok().filter(|_| status.success()),
                None if Instant::now() > end => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(Duration::from_millis(30)),
            }
        }
    }

    fn programs(&self) -> Vec<String> {
        let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
        entries
            .filter_map(|e| {
                let name = fs::read_to_string(e.path().join("comm")).ok()?;
                let group = fs::read_to_string(e.path().join("cgroup")).unwrap_or_default();
                let inside = ["docker", "libpod", "containerd", "kubepods", "lxc"];
                (!inside.iter().any(|i| group.contains(i))).then(|| name.trim().to_owned())
            })
            .collect()
    }

    fn local_ip(&self) -> Option<Ipv4Addr> {
        net::local_ip()
    }

    /// OpenDNS answers this name with the address the question came from.
    fn outside_ip(&self) -> Option<Ipv4Addr> {
        let answer = ask_dns("208.67.222.222:53", "myip.opendns.com", Record::A)?;
        answer.first()?.parse().ok()
    }

    fn dns(&self, name: &str, what: Record) -> Option<Vec<String>> {
        let conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        let servers = conf
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver"))
            .filter_map(|s| s.trim().parse::<IpAddr>().ok());
        servers.take(2).find_map(|s| {
            let at = SocketAddr::new(s, 53).to_string();
            ask_dns(&at, name, what)
        })
    }

    fn web_server(&self, host: &str) -> Option<String> {
        let at = (host, 80).to_socket_addrs().ok()?.next()?;
        let mut stream = TcpStream::connect_timeout(&at, SHORT).ok()?;
        stream.set_read_timeout(Some(SHORT)).ok()?;
        let ask = format!("HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(ask.as_bytes()).ok()?;
        let mut text = Vec::new();
        let _ = stream.take(4096).read_to_end(&mut text);
        let text = String::from_utf8_lossy(&text).into_owned();
        let server = text.lines().find_map(|l| {
            let (key, value) = l.split_once(':')?;
            key.eq_ignore_ascii_case("server").then(|| value.trim())
        });
        Some(server.unwrap_or_default().to_owned())
    }
}

/// One question over UDP. `None` without a usable answer; no such name is an empty one.
fn ask_dns(server: &str, name: &str, what: Record) -> Option<Vec<String>> {
    let server: SocketAddr = server.parse().ok()?;
    let any = if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(any).ok()?;
    socket.connect(server).ok()?;
    socket.set_read_timeout(Some(SHORT)).ok()?;
    let mut id = [0; 2];
    getrandom::fill(&mut id).ok()?;
    let mut ask = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.trim_end_matches('.').split('.') {
        ask.push(u8::try_from(label.len()).ok().filter(|l| *l < 64)?);
        ask.extend(label.as_bytes());
    }
    ask.extend([0, 0, what as u8, 0, 1]);
    socket.send(&ask).ok()?;
    let mut answer = [0; 1500];
    let size = socket.recv(&mut answer).ok()?;
    read_dns(&answer[..size], &id, what)
}

fn read_dns(data: &[u8], id: &[u8], what: Record) -> Option<Vec<String>> {
    let number = |at: usize| {
        Some(usize::from(u16::from_be_bytes([
            *data.get(at)?,
            *data.get(at + 1)?,
        ])))
    };
    if data.get(..2)? != id || data.get(2)? & 0x80 == 0 {
        return None;
    }
    match data.get(3)? & 0xf {
        0 => {}
        3 => return Some(Vec::new()),
        _ => return None,
    }
    let mut at = 12;
    for _ in 0..number(4)? {
        at = dns_name(data, at)?.1 + 4;
    }
    let mut all = Vec::new();
    for _ in 0..number(6)? {
        at = dns_name(data, at)?.1;
        let (kind, size) = (number(at)?, number(at + 8)?);
        at += 10;
        if kind == what as usize {
            all.push(match what {
                Record::A => {
                    let ip: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
                    Ipv4Addr::from(ip).to_string()
                }
                Record::Ns => dns_name(data, at)?.0,
            });
        }
        at += size;
    }
    Some(all)
}

/// A name and where it ends. It may point back to an earlier one.
fn dns_name(data: &[u8], mut at: usize) -> Option<(String, usize)> {
    let (mut name, mut end) = (String::new(), None);
    for _ in 0..128 {
        let size = usize::from(*data.get(at)?);
        if size == 0 {
            return Some((name, end.unwrap_or(at + 1)));
        }
        if size >= 0xc0 {
            end.get_or_insert(at + 2);
            at = (size & 0x3f) << 8 | usize::from(*data.get(at + 1)?);
            continue;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name += &String::from_utf8_lossy(data.get(at + 1..at + 1 + size)?);
        at += 1 + size;
    }
    None
}

/// A machine for tests: what is not said is not there.
#[derive(Default)]
pub struct Pretend {
    /// The answers of `docker ps`; `None` when there is no docker.
    pub docker: Option<&'static str>,
    pub podman: Option<&'static str>,
    /// docker is installed, and refuses this user.
    pub docker_refuses: bool,
    pub programs: Vec<&'static str>,
    pub taken: Vec<u16>,
    pub local: Option<&'static str>,
    pub outside: Option<&'static str>,
    pub dns: Vec<(&'static str, Record, &'static str)>,
    pub web_server: Option<&'static str>,
}

impl Machine for Pretend {
    fn read(&self, path: &str) -> Option<String> {
        let line = |p: &u16| format!("  0: 00000000:{p:04X} 00000000:0000 0A 0\n");
        (path == "/proc/net/tcp")
            .then(|| "header\n".to_owned() + &self.taken.iter().map(line).collect::<String>())
    }
    fn run(&self, program: &str, args: &[&str]) -> Option<String> {
        if self.docker_refuses && program == "docker" {
            return (args == ["--version"]).then(String::new);
        }
        let says = match program {
            "docker" => self.docker,
            "podman" => self.podman,
            _ => None,
        };
        says.map(Into::into)
    }
    fn programs(&self) -> Vec<String> {
        self.programs.iter().map(|p| (*p).to_owned()).collect()
    }
    fn local_ip(&self) -> Option<Ipv4Addr> {
        self.local?.parse().ok()
    }
    fn outside_ip(&self) -> Option<Ipv4Addr> {
        self.outside?.parse().ok()
    }
    fn dns(&self, name: &str, what: Record) -> Option<Vec<String>> {
        let found = self.dns.iter().filter(|(n, w, _)| *n == name && *w == what);
        Some(found.map(|(.., v)| (*v).to_owned()).collect())
    }
    fn web_server(&self, _: &str) -> Option<String> {
        self.web_server.map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(m: &Pretend) -> Vec<(&'static str, String)> {
        let all = look(m, None, true).suggestions().into_iter();
        all.map(|s| (s.field, s.value)).collect()
    }

    #[test]
    fn one_engine_is_used() {
        let mut m = Pretend {
            docker: Some(""),
            podman: Some("npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge"),
            ..Pretend::default()
        };
        // docker starts the server, and a proxy in podman cannot reach it by a network.
        let found = look(&m, None, true);
        assert_eq!(
            (found.engine.as_deref(), found.proxies.len()),
            (Some("docker"), 0)
        );
        m.docker_refuses = true;
        let found = look(&m, None, true);
        assert_eq!(
            (found.engine.as_deref(), found.proxies.len()),
            (Some("podman"), 1)
        );
        let says = found.warnings().join("\n");
        assert!(
            says.contains("group docker") && says.contains("gets podman"),
            "{says}"
        );
        m.podman = None;
        let says = look(&m, None, true).warnings().join("\n");
        assert!(says.contains("has to wait"), "{says}");
    }

    #[test]
    fn nobody_outside_is_asked_without_need() {
        let m = Pretend {
            outside: Some("203.0.113.10"),
            ..Pretend::default()
        };
        assert!(look(&m, None, true).outside_ip.is_some());
        assert!(look(&m, None, false).outside_ip.is_none());
    }

    #[test]
    fn an_empty_machine() {
        let m = Pretend {
            docker: Some(""),
            local: Some("203.0.113.10"),
            ..Pretend::default()
        };
        assert_eq!(
            values(&m),
            [("voice.public_ips", "203.0.113.10".to_owned())]
        );
        assert!(look(&m, None, true).warnings().is_empty());
        assert!(look(&Pretend::default(), None, true).warnings()[0].contains("docker"));
    }

    #[test]
    fn proxies_in_containers() {
        for (line, kind, software, network) in [
            (
                "npm|docker.io/jc21/nginx-proxy-manager:2|0.0.0.0:80-81->80-81/tcp, 0.0.0.0:443->443/tcp|edge_default",
                "container",
                "nginx-proxy-manager",
                Some("edge_default"),
            ),
            (
                "t|traefik:v3|0.0.0.0:80->80/tcp|bridge,proxy",
                "container",
                "traefik",
                Some("proxy"),
            ),
            (
                "c|ghcr.io/x/caddy-dns:2|[::]:443->443/tcp|web",
                "container",
                "caddy",
                Some("web"),
            ),
            (
                "s|lscr.io/linuxserver/swag@sha256:00|0.0.0.0:443->443/tcp|swag",
                "container",
                "nginx",
                Some("swag"),
            ),
            ("t|traefik||host", "host", "traefik", None),
            (
                "t|cloudflare/cloudflared:latest||tun",
                "tunnel",
                "cloudflared",
                Some("tun"),
            ),
        ] {
            let m = Pretend {
                docker: Some(line),
                local: None,
                ..Pretend::default()
            };
            let mut want = vec![
                ("proxy.kind", kind.to_owned()),
                ("proxy.software", software.to_owned()),
            ];
            want.extend(network.map(|n| ("proxy.network", n.to_owned())));
            assert_eq!(values(&m), want, "{line}");
        }
        // One that nobody outside reaches is not the proxy.
        let m = Pretend {
            docker: Some("x|nginx|127.0.0.1:9000->80/tcp|app\ndb|postgres|80/tcp|app"),
            ..Pretend::default()
        };
        assert_eq!(values(&m), []);
    }

    #[test]
    fn programs_on_the_machine() {
        let mut m = Pretend {
            taken: vec![80],
            programs: vec!["bash", "nginx"],
            ..Pretend::default()
        };
        assert_eq!(
            values(&m)[..2],
            [
                ("proxy.kind", "host".to_owned()),
                ("proxy.software", "nginx".to_owned())
            ]
        );
        m.programs.clear();
        assert_eq!(values(&m)[1].1, "other");
        m.taken.clear();
        m.programs = vec!["nginx", "cloudflared"];
        assert_eq!(values(&m)[0].1, "tunnel");
    }

    #[test]
    fn the_program_on_another_machine() {
        let at = |s| {
            software_at(
                &Pretend {
                    web_server: Some(s),
                    ..Pretend::default()
                },
                "192.168.1.2",
            )
            .map(|s| s.value)
        };
        assert_eq!(at("openresty").as_deref(), Some("nginx-proxy-manager"));
        assert_eq!(at("nginx/1.29").as_deref(), Some("nginx"));
        assert_eq!(at("Caddy").as_deref(), Some("caddy"));
        assert_eq!(at(""), None);
    }

    #[test]
    fn behind_a_shared_address() {
        let m = Pretend {
            docker: Some(""),
            local: Some("100.70.1.1"),
            ..Pretend::default()
        };
        assert!(look(&m, None, true).warnings()[0].contains("CGNAT"));
    }

    #[test]
    fn who_runs_the_dns() {
        let m = Pretend {
            dns: vec![("example.org", Record::Ns, "ada.ns.cloudflare.com")],
            ..Pretend::default()
        };
        assert_eq!(
            dns_provider(&m, "chat.example.org").as_deref(),
            Some("Cloudflare")
        );
        assert_eq!(dns_provider(&m, "chat.example.net"), None);
    }

    #[test]
    fn reads_dns_answers() {
        // a.example.org A 203.0.113.10, with a name that points back.
        let mut data = vec![7, 7, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        data.extend(b"\x01a\x07example\x03org\x00\x00\x01\x00\x01");
        data.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 203, 0, 113, 10]);
        assert_eq!(
            read_dns(&data, &[7, 7], Record::A),
            Some(vec!["203.0.113.10".into()])
        );
        assert_eq!(read_dns(&data, &[7, 8], Record::A), None);
        assert_eq!(read_dns(&data[..30], &[7, 7], Record::A), None);
        data[3] = 0x83;
        assert_eq!(read_dns(&data, &[7, 7], Record::A), Some(vec![]));
        // One that points to itself ends.
        assert_eq!(dns_name(&[0xc0, 0], 0), None);
    }
}
