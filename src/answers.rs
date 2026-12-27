// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the administrator decides, and its checks. `harmony-deploy.toml` holds the same.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::proxy::{Kind, Proxy};
use crate::{Error, Result, io_error};

/// The name of the answers file in the stack's folder.
pub const FILE: &str = "harmony-deploy.toml";
/// Its first line when harmony-deploy wrote it.
pub const HEADER: &str = "# The answers this folder was made from. No secrets here.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Answers {
    /// The stack's folder. Not kept in the folder's own copy, so that the folder can be moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    pub domain: String,
    pub admin_email: String,
    /// The administrator's username, the part of their address before `@`. Without it the server
    /// takes [`derived_username`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_display_name: Option<String>,
    /// Where the web client and the API run, when that is not the domain itself. Default: the
    /// domain, see [`Answers::web_host`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_host: Option<String>,
    /// Default: `auth.<domain>`, see [`Answers::auth_host`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_host: Option<String>,
    pub image: String,
    /// The compose project. Empty: the folder's name, see [`crate::plan::project`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project: String,
    pub storage: Storage,
    pub allow_invite_signups: bool,
    /// Whether the server holds back a sign-in without a passkey. Only scripted test setups
    /// switch it off: in the answers file, not asked for and without a flag.
    #[serde(skip_serializing_if = "Clone::clone")]
    pub require_passkey: bool,
    pub proxy: Proxy,
    pub voice: Voice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Storage {
    /// Bind mounts under `data/` in the folder.
    Bind,
    /// Named volumes.
    Volumes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Voice {
    pub mode: VoiceMode,
    pub public_ips: Vec<String>,
    pub sfu_port: u16,
    /// Default: `turn.<domain>`, see [`Answers::turn_host`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_host: Option<String>,
    pub turn_port: u16,
    pub turns_port: u16,
    /// The compose network of coturn and the media server: coturn may only relay to that one, so
    /// it needs a fixed address.
    pub subnet: String,
    /// Default: follows the proxy, see [`Answers::certificate`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate: Option<Certificate>,
}

/// Where the TURN server's TLS certificate comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", try_from = "RawCertificate")]
pub enum Certificate {
    /// The bundled Caddy gets it and hands over a copy.
    Caddy,
    /// Files that somebody else keeps up to date, such as an existing proxy or certbot.
    Files { certificate: PathBuf, key: PathBuf },
    /// No TURN over TLS.
    None,
}

/// As it is written. The first version called the kind `source`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCertificate {
    #[serde(alias = "source")]
    kind: String,
    certificate: Option<PathBuf>,
    key: Option<PathBuf>,
}

impl TryFrom<RawCertificate> for Certificate {
    type Error = String;

    fn try_from(raw: RawCertificate) -> std::result::Result<Self, String> {
        match (&*raw.kind, raw.certificate, raw.key) {
            ("caddy", None, None) => Ok(Self::Caddy),
            ("none", None, None) => Ok(Self::None),
            ("files", Some(certificate), Some(key)) => Ok(Self::Files { certificate, key }),
            ("files", ..) => Err("\"files\" needs both certificate and key".into()),
            ("caddy" | "none", ..) => Err("certificate and key are only for \"files\"".into()),
            (other, ..) => Err(format!(
                "{other:?} is not one of \"caddy\", \"files\" and \"none\""
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceMode {
    /// Voice with the bundled TURN server.
    Coturn,
    /// Voice without TURN.
    Direct,
    Off,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            dir: None,
            domain: String::new(),
            admin_email: String::new(),
            admin_username: None,
            admin_display_name: None,
            web_host: None,
            auth_host: None,
            image: "ghcr.io/harmony-federated-chat/harmony-server:main".to_owned(),
            project: String::new(),
            storage: Storage::Bind,
            allow_invite_signups: true,
            require_passkey: true,
            proxy: Proxy::default(),
            voice: Voice::default(),
        }
    }
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            mode: VoiceMode::Coturn,
            public_ips: Vec::new(),
            sfu_port: 7882,
            turn_host: None,
            turn_port: 3478,
            turns_port: 5349,
            subnet: "10.213.77.0/24".to_owned(),
            certificate: None,
        }
    }
}

/// An answer that cannot be used. `field` is its name in the answers file, for example
/// `voice.public_ips`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub field: &'static str,
    pub message: String,
}

impl Answers {
    pub fn parse(text: &str) -> std::result::Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| io_error("read", path, &e))?;
        Self::parse(&text).map_err(|e| {
            Error(format!(
                "{} has a mistake. Fix it and run again.\n{e}",
                path.display()
            ))
        })
    }

    /// The text of the folder's own copy.
    pub fn to_file(&self) -> String {
        let kept = Self {
            dir: None,
            ..self.clone()
        };
        format!(
            "{HEADER}\n\
             # Change them, then run `harmony-deploy init --dir <this folder>` again.\n\n{}",
            toml::to_string(&kept).expect("answers are plain values")
        )
    }

    /// The answers by name, for comparing: `voice.sfu_port` is `7882`.
    pub fn by_name(&self) -> BTreeMap<String, String> {
        fn flatten(prefix: &str, table: &toml::Table, all: &mut BTreeMap<String, String>) {
            for (key, value) in table {
                match value {
                    toml::Value::Table(t) => flatten(&format!("{prefix}{key}."), t, all),
                    v => {
                        all.insert(format!("{prefix}{key}"), v.to_string());
                    }
                }
            }
        }
        let mut all = BTreeMap::new();
        let table = toml::Table::try_from(self).expect("answers are plain values");
        flatten("", &table, &mut all);
        all
    }

    pub fn web_host(&self) -> &str {
        self.web_host.as_deref().unwrap_or(&self.domain)
    }

    /// Whether the domain itself only has to show where the server is.
    pub fn has_web_host(&self) -> bool {
        self.web_host() != self.domain
    }

    /// The name of Harmony's service. On a network with other stacks it must be nobody else's:
    /// compose gives every container the name of its service there.
    pub fn harmony_service(&self) -> String {
        self.service("harmony", "server")
    }

    pub fn pocket_id_service(&self) -> String {
        self.service("pocket-id", "pocket-id")
    }

    /// The name by which Harmony reaches the database, also when another stack on the shared
    /// network has a `postgres`.
    pub fn postgres_name(&self) -> String {
        self.service("postgres", "postgres")
    }

    fn service(&self, alone: &str, shared: &str) -> String {
        match self.proxy.shared_network() {
            Some(_) => format!("{}-{shared}", self.project),
            None => alone.to_owned(),
        }
    }

    pub fn auth_host(&self) -> String {
        self.auth_host
            .clone()
            .unwrap_or_else(|| format!("auth.{}", self.domain))
    }

    pub fn turn_host(&self) -> String {
        self.voice
            .turn_host
            .clone()
            .unwrap_or_else(|| format!("turn.{}", self.domain))
    }

    /// Whether the image is a tag that gets new contents, such as `main` or `latest`.
    pub fn image_moves(&self) -> bool {
        let name = self.image.rsplit('/').next().unwrap_or_default();
        let version = |tag: &str| tag.contains(|c: char| c.is_ascii_digit());
        !name.contains('@') && !name.split_once(':').is_some_and(|(_, tag)| version(tag))
    }

    pub fn has_voice(&self) -> bool {
        self.voice.mode != VoiceMode::Off
    }

    pub fn has_coturn(&self) -> bool {
        self.voice.mode == VoiceMode::Coturn
    }

    /// Where the TURN server's certificate comes from. Without an answer: from the bundled Caddy
    /// if it is there, or else nowhere.
    pub fn certificate(&self) -> &Certificate {
        match &self.voice.certificate {
            Some(c) => c,
            None if self.proxy.is_caddy() => &Certificate::Caddy,
            None => &Certificate::None,
        }
    }

    /// Whether there is TURN over TLS.
    pub fn has_turns(&self) -> bool {
        self.has_coturn() && *self.certificate() != Certificate::None
    }

    /// Whether the bundled Caddy hands coturn its certificate.
    pub fn caddy_gives_certificate(&self) -> bool {
        self.has_coturn() && *self.certificate() == Certificate::Caddy
    }

    /// The media server's fixed address.
    pub fn sfu_ip(&self) -> String {
        format!("{}.10", self.subnet_prefix().unwrap_or_default())
    }

    /// The address coturn relays from.
    pub fn relay_ip(&self) -> String {
        format!("{}.11", self.subnet_prefix().unwrap_or_default())
    }

    /// `10.213.77` of `10.213.77.0/24`, if the subnet is a private /24.
    fn subnet_prefix(&self) -> Option<String> {
        let ip: Ipv4Addr = self.voice.subnet.strip_suffix("/24")?.parse().ok()?;
        let [a, b, c, d] = ip.octets();
        (ip.is_private() && d == 0).then(|| format!("{a}.{b}.{c}"))
    }

    /// Makes names lower case and removes spaces around the values.
    pub fn normalize(&mut self) {
        let name = |s: &mut String| *s = s.trim().trim_end_matches('.').to_ascii_lowercase();
        name(&mut self.domain);
        self.web_host.iter_mut().for_each(name);
        if self.web_host.as_ref() == Some(&self.domain) {
            self.web_host = None;
        }
        self.auth_host.iter_mut().for_each(name);
        self.voice.turn_host.iter_mut().for_each(name);
        for s in [
            &mut self.admin_email,
            &mut self.image,
            &mut self.project,
            &mut self.voice.subnet,
        ] {
            *s = s.trim().to_owned();
        }
        self.voice.public_ips.iter_mut().for_each(name);
        for s in [&mut self.admin_username, &mut self.admin_display_name] {
            // Not all control characters: a line break must be seen, not trimmed away.
            *s = s
                .take()
                .map(|v| v.trim_matches(' ').to_owned())
                .filter(|v| !v.is_empty());
        }
        self.admin_username
            .iter_mut()
            .for_each(|v| v.make_ascii_lowercase());
        self.proxy.normalize();
        // The default with that proxy. The first version always wrote it, so with another proxy
        // it does not tell what somebody wants.
        if self.voice.certificate == Some(Certificate::Caddy) {
            self.voice.certificate = None;
        }
    }

    /// Everything that is wrong, all at once. Values end up in `.env` and YAML, so the checks
    /// also keep out every character with a meaning there.
    pub fn problems(&self) -> Vec<Problem> {
        let mut all = Vec::new();
        let mut add = |field, message: String| all.push(Problem { field, message });

        if self.domain.is_empty() {
            add(
                "domain",
                "set the name people will use, for example example.org".into(),
            );
        } else if let Err(m) = check_host(&self.domain) {
            add("domain", m);
        }
        if !self.domain.is_empty() {
            if let Err(m) = check_host(&self.auth_host()) {
                add("auth_host", m);
            } else if [&*self.domain, self.web_host()].contains(&&*self.auth_host()) {
                add(
                    "auth_host",
                    "sign-in needs a name of its own, for example auth.<domain>".into(),
                );
            }
        }
        if let Some(Err(m)) = self.web_host.as_deref().map(check_host) {
            add("web_host", m);
        }
        if self.admin_email.is_empty() {
            add(
                "admin_email",
                "set the email address of the first administrator".into(),
            );
        } else if !is_email(&self.admin_email) {
            add(
                "admin_email",
                format!("{:?} is not an email address", self.admin_email),
            );
        }
        if let Some(Err(m)) = self.admin_username.as_deref().map(check_username) {
            add("admin_username", m);
        }
        if let Some(Err(m)) = self.admin_display_name.as_deref().map(check_display_name) {
            add("admin_display_name", m);
        }
        let image_char = |c: char| c.is_ascii_alphanumeric() || "._-/:@".contains(c);
        let digest = self.image.split_once('@').map(|(_, digest)| digest);
        let hex = |d: &str| d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit());
        if self.image.is_empty() || !self.image.chars().all(image_char) {
            add("image", format!("{:?} is not an image name", self.image));
        } else if digest.is_some_and(|d| !d.strip_prefix("sha256:").is_some_and(hex)) {
            add(
                "image",
                format!("{:?}: a digest is sha256: and 64 digits", self.image),
            );
        }
        let project_char =
            |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
        if !self.project.is_empty()
            && (!self
                .project
                .starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                || !self.project.chars().all(project_char))
        {
            add(
                "project",
                "use lower-case letters, digits, - and _, starting with a letter or digit".into(),
            );
        }

        for p in self.proxy.problems() {
            add(p.field, p.message);
        }
        let mut used = HashMap::new();
        let mut ports = self.proxy.host_ports();
        if self.has_voice() {
            ports.push(("voice.sfu_port", self.voice.sfu_port));
        }
        if self.has_coturn() {
            ports.push(("voice.turn_port", self.voice.turn_port));
        }
        if self.has_turns() {
            ports.push(("voice.turns_port", self.voice.turns_port));
        }
        for (field, port) in ports {
            if port == 0 {
                add(field, "use a port from 1 to 65535".into());
            } else if let Some(other) = used.insert(port, field) {
                add(field, format!("port {port} is already used by {other}"));
            }
        }

        if self.has_voice() {
            if self.voice.sfu_port == 8080 {
                add(
                    "voice.sfu_port",
                    "8080 is taken inside the container; use another port".into(),
                );
            }
            if self.voice.public_ips.is_empty() {
                add(
                    "voice.public_ips",
                    "set the address people on the internet reach this machine at. \
                     To find it: curl -4 https://icanhazip.com"
                        .into(),
                );
            }
            for ip in &self.voice.public_ips {
                let v4 = ip.parse::<Ipv4Addr>().ok();
                if ip.parse::<std::net::Ipv6Addr>().is_ok() {
                    add(
                        "voice.public_ips",
                        format!("{ip}: voice works over IPv4 only for now; give the IPv4 address"),
                    );
                } else if v4.is_some_and(|ip| ip.is_unspecified())
                    || v4.is_none() && check_host(ip).is_err()
                {
                    add(
                        "voice.public_ips",
                        format!("{ip:?} is not an IPv4 address or a name that has one"),
                    );
                }
            }
        }
        if self.has_coturn() {
            if !self.domain.is_empty()
                && let Err(m) = check_host(&self.turn_host())
            {
                add("voice.turn_host", m);
            }
            match self.certificate() {
                Certificate::Caddy if self.proxy.kind != Kind::Caddy => add(
                    "voice.certificate",
                    "\"caddy\" needs the bundled Caddy; use \"files\" or \"none\"".into(),
                ),
                Certificate::Files { certificate, key } => {
                    for path in [certificate, key] {
                        if !is_plain_path(path) {
                            add(
                                "voice.certificate",
                                format!(
                                    "{:?}: give the full path of a file, with only letters, \
                                     digits, spaces and . _ - @ + in it",
                                    path.display().to_string()
                                ),
                            );
                        }
                    }
                }
                _ => {}
            }
            if self.subnet_prefix().is_none() {
                add(
                    "voice.subnet",
                    format!(
                        "{:?} is not a private /24 network such as 10.213.77.0/24",
                        self.voice.subnet
                    ),
                );
            }
        }
        all
    }
}

fn check_host(host: &str) -> std::result::Result<(), String> {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !host.is_ascii() {
        return Err(format!("{host:?}: write the name in its xn-- form"));
    }
    if host.contains("://") || host.contains('/') || host.contains(':') {
        return Err(format!(
            "{host:?}: give only the name, without https://, port or path"
        ));
    }
    if host.len() > 253
        || !host.contains('.')
        || !host.split('.').all(label)
        || host.parse::<Ipv4Addr>().is_ok()
    {
        return Err(format!("{host:?} is not a domain name such as example.org"));
    }
    Ok(())
}

/// A full path of a file, without characters that mean something in YAML or a shell.
fn is_plain_path(path: &Path) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || " ._-@+/".contains(c);
    path.is_absolute()
        && path.file_name().is_some()
        && path
            .components()
            .all(|c| c != std::path::Component::ParentDir)
        && path.to_str().is_some_and(|p| p.chars().all(plain))
}

/// The server's rule for the username of a new user.
pub fn check_username(name: &str) -> std::result::Result<(), String> {
    let end = |c: char| c.is_ascii_alphanumeric();
    let ok = name.len() <= MAX_USERNAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
        && name.starts_with(end)
        && name.ends_with(end);
    ok.then_some(()).ok_or_else(|| {
        format!(
            "{name:?} will not do: 1 to {MAX_USERNAME} letters, digits, . - _, with a letter or \
             digit first and last"
        )
    })
}

const MAX_USERNAME: usize = 32;

/// The server takes 64 characters; `.env` also has no way to hold these three as they are.
fn check_display_name(name: &str) -> std::result::Result<(), String> {
    let ok = !name.trim().is_empty()
        && name.chars().count() <= 64
        && !name.chars().any(|c| c.is_control() || "\"\\$".contains(c));
    ok.then_some(())
        .ok_or_else(|| format!("{name:?} will not do: at most 64 characters, without \" \\ $"))
}

/// The username the server makes from the email address when none is chosen.
pub fn derived_username(email: &str) -> String {
    let local = email.split('@').next().unwrap_or_default();
    let name: String = local
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c))
        .take(40)
        .collect();
    if name.is_empty() {
        "admin".to_owned()
    } else {
        name.to_ascii_lowercase()
    }
}

/// [`derived_username`], made to pass [`check_username`].
pub fn suggested_username(email: &str) -> String {
    let edge = |c: char| !c.is_ascii_alphanumeric();
    let name: String = derived_username(email)
        .trim_start_matches(edge)
        .chars()
        .take(MAX_USERNAME)
        .collect();
    match name.trim_end_matches(edge) {
        "" => "admin".to_owned(),
        name => name.to_owned(),
    }
}

/// `kim.larsen` gives `Kim Larsen`.
pub fn suggested_display_name(username: &str) -> String {
    let words = username.split(['.', '-', '_']).filter(|w| !w.is_empty());
    let capital = |w: &str| {
        let mut all = w.chars();
        all.next()
            .map(|c| c.to_ascii_uppercase().to_string() + all.as_str())
    };
    words.filter_map(capital).collect::<Vec<_>>().join(" ")
}

pub(crate) fn is_email(s: &str) -> bool {
    let local = |c: char| c.is_ascii_alphanumeric() || "._+-".contains(c);
    s.split_once('@')
        .is_some_and(|(l, d)| !l.is_empty() && l.chars().all(local) && check_host(d).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Answers {
        let mut a = Answers {
            domain: "example.org".into(),
            admin_email: "a.b+c@example.org".into(),
            ..Answers::default()
        };
        a.voice.public_ips = vec!["203.0.113.10".into()];
        a
    }

    fn fields(change: impl FnOnce(&mut Answers)) -> Vec<&'static str> {
        let mut a = good();
        change(&mut a);
        a.normalize();
        a.problems().into_iter().map(|p| p.field).collect()
    }

    #[test]
    fn good_answers_have_no_problems() {
        assert!(fields(|_| ()).is_empty());
        assert!(fields(|a| a.domain = " Example.ORG. ".into()).is_empty());
        assert!(fields(|a| a.voice.turn_host = Some("example.org".into())).is_empty());
    }

    #[test]
    fn a_username_is_made_from_the_email() {
        // As the server makes it, without a chosen one.
        assert_eq!(derived_username("Kim.Larsen+x@example.org"), "kim.larsenx");
        assert_eq!(derived_username("+@example.org"), "admin");
        assert_eq!(
            derived_username(&format!("{}@a.org", "x".repeat(50))).len(),
            40
        );
        // What the wizard suggests also passes the rules.
        assert_eq!(suggested_username("Kim.Larsen@example.org"), "kim.larsen");
        assert_eq!(suggested_username("_kim_@example.org"), "kim");
        assert_eq!(suggested_username("+@example.org"), "admin");
        let long = format!("{}.b@a.org", "x".repeat(31));
        assert_eq!(suggested_username(&long), "x".repeat(31));
        assert_eq!(suggested_display_name("kim.larsen-berg"), "Kim Larsen Berg");
        assert_eq!(suggested_display_name("admin"), "Admin");
    }

    #[test]
    fn bad_names() {
        for bad in [
            "https://example.org",
            "example.org:8443",
            "example",
            "a b.org",
            "-a.org",
            "10.0.0.1",
            "exämple.org",
            "a..org",
            "x$y.org",
        ] {
            assert!(
                fields(|a| a.domain = bad.into()).contains(&"domain"),
                "{bad}"
            );
        }
        assert_eq!(
            fields(|a| a.auth_host = Some("example.org".into())),
            ["auth_host"]
        );
        for bad in [
            "admin",
            "a@b",
            "a b@example.org",
            "a$b@example.org",
            "a@example.org\nX=1",
        ] {
            assert_eq!(
                fields(|a| a.admin_email = bad.into()),
                ["admin_email"],
                "{bad}"
            );
        }
        assert_eq!(fields(|a| a.project = "My stack".into()), ["project"]);
        assert_eq!(fields(|a| a.image = "x y".into()), ["image"]);
    }

    #[test]
    fn ports_clash() {
        assert_eq!(fields(|a| a.voice.turns_port = 443), ["voice.turns_port"]);
        assert_eq!(fields(|a| a.proxy.http_port = Some(0)), ["proxy.http_port"]);
        assert_eq!(fields(|a| a.voice.sfu_port = 8080), ["voice.sfu_port"]);
        assert!(
            fields(|a| {
                a.voice.turns_port = 443;
                a.voice.mode = VoiceMode::Direct;
            })
            .is_empty()
        );
    }

    #[test]
    fn voice_addresses() {
        assert_eq!(fields(|a| a.voice.public_ips.clear()), ["voice.public_ips"]);
        assert_eq!(
            fields(|a| a.voice.public_ips = vec!["2001:db8::1".into()]),
            ["voice.public_ips"]
        );
        assert!(fields(|a| a.voice.public_ips = vec!["home.example.net".into()]).is_empty());
        assert_eq!(
            fields(|a| a.voice.public_ips = vec!["1.2.3.4.5/".into()]),
            ["voice.public_ips"]
        );
        assert!(
            fields(|a| {
                a.voice.public_ips.clear();
                a.voice.mode = VoiceMode::Off;
            })
            .is_empty()
        );
        for bad in ["8.8.8.0/24", "10.0.0.0/16", "10.0.0.5/24", "x"] {
            assert_eq!(
                fields(|a| a.voice.subnet = bad.into()),
                ["voice.subnet"],
                "{bad}"
            );
        }
        assert_eq!(good().sfu_ip(), "10.213.77.10");
        assert_eq!(good().relay_ip(), "10.213.77.11");
    }

    #[test]
    fn the_file_reads_back_without_the_folder() {
        let mut a = good();
        a.dir = Some("/somewhere".into());
        let back = Answers::parse(&a.to_file()).unwrap();
        a.dir = None;
        assert_eq!(back, a);
    }

    #[test]
    fn the_example_is_valid() {
        let a = Answers::parse(include_str!("../examples/answers.toml")).unwrap();
        assert!(a.problems().is_empty());
        // The commented lines are the defaults.
        let all = include_str!("../examples/answers.toml")
            .lines()
            .map(|l| match l.strip_prefix('#') {
                Some(rest) if rest.starts_with(|c: char| c.is_ascii_lowercase() || c == '[') => {
                    rest
                }
                _ => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut full = Answers::parse(&all).unwrap();
        full.normalize();
        assert_eq!(full.auth_host.take(), Some(a.auth_host()));
        assert_eq!(std::mem::take(&mut full.project), "harmony");
        assert_eq!(full.voice.turn_host.take(), Some(a.turn_host()));
        assert_eq!(full, a);
    }
}
