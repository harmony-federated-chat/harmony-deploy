// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What receives the web traffic, and what follows from that for the rest of the stack. The
//! texts for a proxy outside the stack are in [`crate::snippets`].

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::answers::Problem;
use crate::net;
use crate::plan::Port;

/// Paths of Pocket ID that no proxy may pass on. As long as it has no user, they make anybody
/// who asks its administrator. Harmony does that itself, over the inner network.
pub const POCKET_ID_CLOSED: [&str; 3] = ["/setup*", "/signup/setup*", "/api/signup/setup*"];

/// [`POCKET_ID_CLOSED`] as a regular expression without its beginning. `slash` is what counts
/// as a slash.
pub fn closed_pattern(slash: &str) -> String {
    let paths: Vec<_> = POCKET_ID_CLOSED
        .iter()
        .map(|p| p.trim_matches(['/', '*']).replace('/', slash))
        .collect();
    format!("{slash}({})", paths.join("|"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The bundled Caddy, with automatic certificates.
    #[default]
    Caddy,
    /// A proxy installed on this machine: the services listen on 127.0.0.1.
    Host,
    /// A proxy in a container on this machine, on a network it shares.
    Container,
    /// A proxy on another machine: the services listen on one chosen address.
    Remote,
    /// A tunnel or cloud proxy, web only. Its program runs on this machine, or in a container.
    Tunnel,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Caddy => "caddy",
            Self::Host => "host",
            Self::Container => "container",
            Self::Remote => "remote",
            Self::Tunnel => "tunnel",
        }
    }
}

/// The program outside the stack, for its snippets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Software {
    Caddy,
    Nginx,
    NginxProxyManager,
    Traefik,
    Haproxy,
    Cloudflared,
    Pangolin,
    Other,
}

/// The kind and its answers. Which kinds an answer belongs to is in [`Proxy::problems`]; one
/// that would have no effect is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proxy {
    #[serde(default)]
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software: Option<Software>,
    /// The existing network of the proxy's container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The address of this machine that the other machine reaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<IpAddr>,
    /// `listen` may be every address of the machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub listen_on_all: bool,
    /// Who may connect to `listen`. Harmony cannot check it, so a firewall must:
    /// [`crate::report::next_steps`] gives the rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harmony_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pocket_id_port: Option<u16>,
    /// How many proxies a request passes, when it is not 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hops: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traefik_entrypoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traefik_cert_resolver: Option<String>,
}

impl Default for Proxy {
    fn default() -> Self {
        Self::new(Kind::Caddy)
    }
}

/// Where the services listen on the host, for a proxy outside the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Publish {
    pub harmony: SocketAddr,
    pub pocket_id: SocketAddr,
}

impl Proxy {
    /// A kind with the defaults that it has.
    pub fn new(kind: Kind) -> Self {
        let mut new = Self {
            kind,
            http_port: None,
            https_port: None,
            software: None,
            network: None,
            listen: None,
            listen_on_all: false,
            trusted_proxies: Vec::new(),
            harmony_port: None,
            pocket_id_port: None,
            hops: None,
            traefik_entrypoint: None,
            traefik_cert_resolver: None,
        };
        new.normalize();
        new
    }

    /// Fills in the default ports, so that the saved answers show them.
    pub fn normalize(&mut self) {
        for text in [
            &mut self.network,
            &mut self.traefik_entrypoint,
            &mut self.traefik_cert_resolver,
        ] {
            if let Some(t) = text {
                *t = t.trim().to_owned();
            }
            if text.as_deref() == Some("") {
                *text = None;
            }
        }
        for p in &mut self.trusted_proxies {
            *p = p.trim().to_owned();
        }
        if self.is_caddy() {
            self.http_port.get_or_insert(80);
            self.https_port.get_or_insert(443);
        } else if self.has_ports() {
            self.harmony_port.get_or_insert(8080);
            self.pocket_id_port.get_or_insert(1411);
        }
    }

    pub fn is_caddy(&self) -> bool {
        self.kind == Kind::Caddy
    }

    pub fn is_traefik(&self) -> bool {
        self.software == Some(Software::Traefik)
    }

    /// The network that Harmony and Pocket ID share with the proxy.
    pub fn shared_network(&self) -> Option<&str> {
        match self.kind {
            Kind::Container | Kind::Tunnel => self.network.as_deref(),
            _ => None,
        }
    }

    pub fn hops(&self) -> u8 {
        self.hops.unwrap_or(1)
    }

    /// Whether the services listen on ports of the host.
    fn has_ports(&self) -> bool {
        match self.kind {
            Kind::Caddy | Kind::Container => false,
            Kind::Host | Kind::Remote => true,
            Kind::Tunnel => self.network.is_none(),
        }
    }

    /// The ports of Harmony and Pocket ID on the host. `None` when the proxy reaches them over
    /// a container network. All addresses only when that was asked for.
    pub fn publish(&self) -> Option<Publish> {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let listen = match self.kind {
            Kind::Remote => self.listen.unwrap_or(local),
            _ => local,
        };
        self.has_ports().then(|| Publish {
            harmony: SocketAddr::new(listen, self.harmony_port.unwrap_or(8080)),
            pocket_id: SocketAddr::new(listen, self.pocket_id_port.unwrap_or(1411)),
        })
    }

    /// Every host port this choice takes, with the name of its answer.
    pub fn host_ports(&self) -> Vec<(&'static str, u16)> {
        if self.is_caddy() {
            return vec![
                ("proxy.http_port", self.http_port.unwrap_or(80)),
                ("proxy.https_port", self.https_port.unwrap_or(443)),
            ];
        }
        self.publish().map_or(Vec::new(), |p| {
            vec![
                ("proxy.harmony_port", p.harmony.port()),
                ("proxy.pocket_id_port", p.pocket_id.port()),
            ]
        })
    }

    /// The web ports people on the internet must be able to reach on this machine.
    pub fn public_ports(&self) -> Vec<Port> {
        if !self.is_caddy() {
            return Vec::new();
        }
        let port = |number: Option<u16>, protocol, purpose| Port {
            number: number.unwrap_or_default(),
            protocol,
            purpose,
        };
        vec![
            port(self.http_port, "tcp", "certificates, redirect to HTTPS"),
            port(self.https_port, "tcp", "web client, API, sign-in"),
            port(self.https_port, "udp", "the same over HTTP/3 (optional)"),
        ]
    }

    /// Everything that is wrong or would have no effect.
    pub fn problems(&self) -> Vec<Problem> {
        let kind = self.kind;
        let mut all = Vec::new();
        let mut add = |field, message: String| all.push(Problem { field, message });
        let outside = kind != Kind::Caddy;
        let ports = self.has_ports();
        for (field, given, has_effect) in [
            ("proxy.http_port", self.http_port.is_some(), !outside),
            ("proxy.https_port", self.https_port.is_some(), !outside),
            ("proxy.software", self.software.is_some(), outside),
            (
                "proxy.network",
                self.network.is_some(),
                matches!(kind, Kind::Container | Kind::Tunnel),
            ),
            ("proxy.listen", self.listen.is_some(), kind == Kind::Remote),
            (
                "proxy.listen_on_all",
                self.listen_on_all,
                kind == Kind::Remote,
            ),
            (
                "proxy.trusted_proxies",
                !self.trusted_proxies.is_empty(),
                kind == Kind::Remote,
            ),
            ("proxy.harmony_port", self.harmony_port.is_some(), ports),
            ("proxy.pocket_id_port", self.pocket_id_port.is_some(), ports),
        ] {
            if given && !has_effect {
                add(
                    field,
                    format!(
                        "has no effect with the proxy kind \"{}\"{}. Remove it, or choose another \
                         kind (--proxy)",
                        kind.name(),
                        if kind == Kind::Tunnel && self.network.is_some() {
                            " and a network"
                        } else {
                            ""
                        }
                    ),
                );
            }
        }
        for (field, value) in [
            ("proxy.traefik_entrypoint", &self.traefik_entrypoint),
            ("proxy.traefik_cert_resolver", &self.traefik_cert_resolver),
        ] {
            if let Some(v) = value {
                if !self.is_traefik() {
                    add(field, "is only for the software \"traefik\"".into());
                } else if !is_name(v) {
                    add(field, format!("{v:?} is not a name Traefik uses"));
                }
            }
        }
        match self.hops {
            Some(n) if kind == Kind::Caddy && n != 1 => add(
                "proxy.hops",
                "must be 1 with the bundled Caddy: it only passes on the address it sees itself"
                    .into(),
            ),
            Some(n) if !(1..=9).contains(&n) => add(
                "proxy.hops",
                "count the proxies a request passes, from 1 to 9".into(),
            ),
            _ => {}
        }
        if outside {
            self.software_problem(&mut add);
        }
        match &self.network {
            None if kind == Kind::Container => add(
                "proxy.network",
                "give the container network your proxy is on (--proxy-network). To see them: \
                 docker network ls"
                    .into(),
            ),
            // Containers have no names on docker's own networks.
            Some(n) if ["bridge", "host", "none"].contains(&&**n) => add(
                "proxy.network",
                format!(
                    "{n:?} is one of docker's own networks, where containers do not find each \
                     other. Make one with docker network create proxy, and connect your proxy's \
                     container to it with docker network connect proxy <container>"
                ),
            ),
            Some(n) if !is_name(n) => add(
                "proxy.network",
                format!("{n:?} is not the name of a container network"),
            ),
            _ => {}
        }
        if kind == Kind::Remote {
            self.remote_problems(&mut add);
        }
        all
    }

    fn software_problem(&self, add: &mut impl FnMut(&'static str, String)) {
        let choices = if self.kind == Kind::Tunnel {
            "\"cloudflared\", \"pangolin\" or \"other\""
        } else {
            "\"caddy\", \"nginx\", \"nginx-proxy-manager\", \"traefik\", \"haproxy\" or \"other\""
        };
        let tunnel = match self.software {
            None => {
                return add(
                    "proxy.software",
                    format!("say which program it is (--proxy-software): {choices}"),
                );
            }
            Some(Software::Other) => return,
            Some(s) => matches!(s, Software::Cloudflared | Software::Pangolin),
        };
        if tunnel != (self.kind == Kind::Tunnel) {
            add(
                "proxy.software",
                format!("with the kind \"{}\" use {choices}", self.kind.name()),
            );
        }
    }

    fn remote_problems(&self, add: &mut impl FnMut(&'static str, String)) {
        match self.listen {
            None => add(
                "proxy.listen",
                "give the address of this machine that your proxy reaches, in your own network or \
                 VPN (--listen)"
                    .into(),
            ),
            // Docker serves IPv6 with a program of its own, past the chain that the printed
            // firewall rules are for. Harmony's networks have only IPv4.
            Some(ip) if ip.is_ipv6() => add(
                "proxy.listen",
                format!(
                    "{ip} is an IPv6 address, and docker lets IPv6 past the firewall rules that \
                     keep everybody but your proxy out. Give an IPv4 address of this machine, for \
                     example in a VPN"
                ),
            ),
            Some(ip) if ip.is_unspecified() && !self.listen_on_all => add(
                "proxy.listen",
                format!(
                    "{ip} means every address of this machine, also a public one, and past the \
                     proxy anybody can pretend to be somebody else. Give one address. If you \
                     really want all, add --listen-on-all"
                ),
            ),
            Some(ip) if ip.is_loopback() => add(
                "proxy.listen",
                format!(
                    "another machine cannot reach {ip}. For a proxy on this machine use the kind \
                     \"host\""
                ),
            ),
            _ => {}
        }
        if self.trusted_proxies.is_empty() {
            add(
                "proxy.trusted_proxies",
                "give the address your proxy connects from (--trusted-proxies), for the firewall \
                 rule that keeps everybody else out"
                    .into(),
            );
        }
        for p in &self.trusted_proxies {
            if !net::is_address_or_network(p) {
                add(
                    "proxy.trusted_proxies",
                    format!("{p:?} is not an IPv4 address such as 192.168.1.2 or 10.8.0.0/24"),
                );
            }
        }
    }
}

/// Names of networks, entry points and resolvers.
fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_outside_the_stack_gets_one_address() {
        let host = Proxy::new(Kind::Host).publish().unwrap();
        assert_eq!(host.harmony.to_string(), "127.0.0.1:8080");
        assert_eq!(host.pocket_id.to_string(), "127.0.0.1:1411");
        assert!(Proxy::new(Kind::Host).public_ports().is_empty());
        let remote = Proxy {
            listen: Some("192.168.1.5".parse().unwrap()),
            ..Proxy::new(Kind::Remote)
        };
        assert_eq!(
            remote.publish().unwrap().harmony.to_string(),
            "192.168.1.5:8080"
        );
        assert!(Proxy::default().publish().is_none());
        // Which address to listen on is never guessed.
        let fields: Vec<_> = Proxy::new(Kind::Remote)
            .problems()
            .iter()
            .map(|p| p.field)
            .collect();
        assert_eq!(
            fields,
            ["proxy.software", "proxy.listen", "proxy.trusted_proxies"]
        );
    }

    #[test]
    fn closed_paths_as_a_pattern() {
        assert_eq!(
            closed_pattern("/+"),
            "/+(setup|signup/+setup|api/+signup/+setup)"
        );
    }
}
