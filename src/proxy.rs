// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What receives the web traffic, and what follows from that for the rest of the stack. Only
//! this module and [`crate::render`]'s Caddy part know the kinds; everything else asks
//! [`Proxy::is_caddy`], [`Proxy::publish`] and [`Proxy::public_ports`].

use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};

use crate::plan::Port;

/// Paths of Pocket ID that no proxy may pass on. As long as it has no user, they make anybody
/// who asks its administrator. Harmony does that itself, over the inner network.
pub const POCKET_ID_CLOSED: [&str; 3] = ["/setup*", "/signup/setup*", "/api/signup/setup*"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Proxy {
    /// The bundled Caddy, with automatic certificates.
    Caddy {
        #[serde(default = "http")]
        http_port: u16,
        #[serde(default = "https")]
        https_port: u16,
    },
    /// A proxy installed on this machine: the services listen on 127.0.0.1. Not built yet.
    Host {
        #[serde(default = "harmony")]
        harmony_port: u16,
        #[serde(default = "pocket_id")]
        pocket_id_port: u16,
    },
    /// A proxy in a container on this machine, on a network it shares. Not built yet.
    Container {
        network: String,
        trusted_proxies: Vec<String>,
    },
    /// A proxy on another machine: the services listen on one chosen address. Not built yet.
    Remote {
        listen: IpAddr,
        trusted_proxies: Vec<String>,
        #[serde(default = "harmony")]
        harmony_port: u16,
        #[serde(default = "pocket_id")]
        pocket_id_port: u16,
    },
    /// A tunnel or cloud proxy, web only. Not built yet.
    Tunnel {
        #[serde(default = "harmony")]
        harmony_port: u16,
        #[serde(default = "pocket_id")]
        pocket_id_port: u16,
    },
}

fn http() -> u16 {
    80
}
fn https() -> u16 {
    443
}
fn harmony() -> u16 {
    8080
}
fn pocket_id() -> u16 {
    1411
}

impl Default for Proxy {
    fn default() -> Self {
        Self::Caddy {
            http_port: http(),
            https_port: https(),
        }
    }
}

/// Where the services listen on the host, for a proxy outside the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Publish {
    pub listen: IpAddr,
    pub harmony_port: u16,
    pub pocket_id_port: u16,
}

impl Proxy {
    pub fn is_caddy(&self) -> bool {
        matches!(self, Self::Caddy { .. })
    }

    /// Why this kind cannot be used.
    pub fn unsupported(&self) -> Option<String> {
        let kind = match self {
            Self::Caddy { .. } => return None,
            Self::Host { .. } => "host",
            Self::Container { .. } => "container",
            Self::Remote { .. } => "remote",
            Self::Tunnel { .. } => "tunnel",
        };
        Some(format!(
            "{kind:?} is not supported yet; only \"caddy\", the bundled proxy, is"
        ))
    }

    /// The ports of Harmony and Pocket ID on the host. `None` when the proxy reaches them over
    /// a container network. Never all addresses.
    pub fn publish(&self) -> Option<Publish> {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (listen, harmony_port, pocket_id_port) = match *self {
            Self::Caddy { .. } | Self::Container { .. } => return None,
            Self::Host {
                harmony_port,
                pocket_id_port,
            }
            | Self::Tunnel {
                harmony_port,
                pocket_id_port,
            } => (loopback, harmony_port, pocket_id_port),
            Self::Remote {
                listen,
                harmony_port,
                pocket_id_port,
                ..
            } => (listen, harmony_port, pocket_id_port),
        };
        Some(Publish {
            listen,
            harmony_port,
            pocket_id_port,
        })
    }

    /// Every host port this choice takes, with the name of its answer.
    pub fn host_ports(&self) -> Vec<(&'static str, u16)> {
        match (self, self.publish()) {
            (
                Self::Caddy {
                    http_port,
                    https_port,
                },
                _,
            ) => vec![
                ("proxy.http_port", *http_port),
                ("proxy.https_port", *https_port),
            ],
            (_, Some(p)) => vec![
                ("proxy.harmony_port", p.harmony_port),
                ("proxy.pocket_id_port", p.pocket_id_port),
            ],
            _ => Vec::new(),
        }
    }

    /// The web ports people on the internet must be able to reach on this machine.
    pub fn public_ports(&self) -> Vec<Port> {
        let Self::Caddy {
            http_port,
            https_port,
        } = *self
        else {
            return Vec::new();
        };
        let port = |number, protocol, purpose| Port {
            number,
            protocol,
            purpose,
        };
        vec![
            port(http_port, "tcp", "certificates, redirect to HTTPS"),
            port(https_port, "tcp", "web client, API, sign-in"),
            port(https_port, "udp", "the same over HTTP/3 (optional)"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_outside_the_stack_gets_one_address() {
        let host: Proxy = toml::from_str("kind = \"host\"").unwrap();
        let p = host.publish().unwrap();
        assert!(p.listen.is_loopback());
        assert_eq!((p.harmony_port, p.pocket_id_port), (8080, 1411));
        assert!(host.public_ports().is_empty());
        let remote = "kind = \"remote\"\nlisten = \"192.168.1.5\"\ntrusted_proxies = []";
        let remote: Proxy = toml::from_str(remote).unwrap();
        assert_eq!(remote.publish().unwrap().listen.to_string(), "192.168.1.5");
        assert!(Proxy::default().publish().is_none());
        // Which address to listen on is never guessed.
        assert!(toml::from_str::<Proxy>("kind = \"remote\"\ntrusted_proxies = []").is_err());
    }
}
