// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Everything `doctor` learns from outside its own folder, behind traits, so that tests can
//! give their own answers.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub trait Dns: Sync {
    /// The addresses of a name, as this machine gets them. None at all is an error.
    fn lookup(&self, name: &str) -> Result<Vec<IpAddr>, String>;
}

pub struct Request {
    pub https: bool,
    /// The name that is asked for, and that the certificate has to be for.
    pub host: String,
    /// Where to connect to, tried in this order.
    pub to: Vec<SocketAddr>,
    pub method: &'static str,
    pub path: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// From when to when the certificate is valid, in seconds since 1970. Only with HTTPS.
    pub validity: Option<(u64, u64)>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// What is wrong with a certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// It is for the name, but expired, or not valid yet.
    Time,
    /// It is for the name, but from nobody we trust.
    Untrusted,
    /// It is for another name.
    OtherName,
    /// The server showed none.
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nobody answered.
    Connect(String),
    /// The certificate is not accepted.
    Certificate(Rejected, String),
    /// Somebody answered, but not as expected.
    Other(String),
}

pub trait Http: Sync {
    fn request(&self, request: &Request) -> Result<Response, Failure>;
    /// The validity of the certificate that `to` shows for `name`.
    fn certificate(&self, to: SocketAddr, name: &str) -> Result<(u64, u64), Failure>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// One socket: questions and answers on it belong together.
pub trait Channel {
    fn exchange(&mut self, message: &[u8]) -> Result<Vec<u8>, String>;
}

pub trait Wire: Sync {
    fn open(&self, to: SocketAddr, protocol: Protocol) -> Result<Box<dyn Channel>, String>;
    /// Whether somebody takes a TCP connection and keeps it. The engine itself accepts one to a
    /// published port, and ends it at once when nothing listens in the container.
    fn held(&self, to: SocketAddr) -> Result<(), String>;
}

/// A published port of a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// The port inside.
    pub port: u16,
    pub protocol: Protocol,
    /// The address of the host it listens on. Empty: all.
    pub host_ip: String,
    pub host_port: u16,
}

#[derive(Clone, Debug, Default)]
pub struct Container {
    pub id: String,
    pub service: String,
    /// `running`, `exited`, `created`, `restarting`, ...
    pub state: String,
    /// `healthy`, `unhealthy`, `starting`, or empty without a health check.
    pub health: String,
    pub restarts: u64,
    pub exit_code: i64,
    /// It was stopped because the memory ran out.
    pub out_of_memory: bool,
    /// The folder compose made it from, if the engine knows.
    pub folder: String,
    pub bindings: Vec<Binding>,
}

pub trait Runtime: Sync {
    /// `docker` or `podman`.
    fn name(&self) -> String;
    /// What a command of harmony-deploy needs, so that it takes the same one.
    fn flag(&self) -> String {
        String::new()
    }
    /// Whether the engine answers and has compose.
    fn available(&self) -> Result<(), String>;
    fn containers(&self, project: &str) -> Result<Vec<Container>, String>;
    /// The last lines a container wrote. May hold secrets.
    fn log(&self, container: &str) -> String;
    /// Everything a container wrote. May hold secrets.
    fn whole_log(&self, container: &str) -> String;
    /// The folder where it keeps images, volumes and logs.
    fn storage(&self) -> Option<PathBuf>;
    /// The names of the volumes it has.
    fn volumes(&self) -> Result<Vec<String>, String>;
}

pub trait Clock: Sync {
    /// Seconds since 1970.
    fn now(&self) -> u64;
}

pub trait Host: Sync {
    /// The address of this machine, if the internet can reach it directly.
    fn public_ip(&self) -> Option<Ipv4Addr>;
    /// Every address of its network interfaces that is known.
    fn addresses(&self) -> Vec<IpAddr>;
    /// Available and total memory in bytes.
    fn memory(&self) -> Option<(u64, u64)>;
    /// Free space where `dir` is, in bytes.
    fn free_space(&self, dir: &Path) -> Option<u64>;
    /// The ports something listens on.
    fn listening(&self) -> Vec<(Protocol, u16)>;
}

#[derive(Clone, Copy)]
pub struct Sources<'a> {
    pub dns: &'a dyn Dns,
    pub http: &'a dyn Http,
    pub wire: &'a dyn Wire,
    pub engine: &'a dyn Runtime,
    pub clock: &'a dyn Clock,
    pub host: &'a dyn Host,
    /// After this, nothing more is asked: the rest is reported as not checked.
    pub until: Instant,
}
