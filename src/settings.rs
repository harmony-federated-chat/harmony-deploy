// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every setting: its name, its flag, its words, and whether it can be changed once the server
//! has been started. The flags, the answers file and the wizard all go by this list.

use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::str::FromStr;

use crate::answers::{Answers, Certificate, Problem, Storage};
use crate::plan::{project_of, read};
use crate::proxy::{Kind, Proxy, Software};
use crate::{Result, administrator, env_file, managed, render};

/// What happens to a server that is there when the setting changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Free,
    /// It can be changed, and this is what follows.
    Consequence(&'static str),
    /// It cannot be changed any more, and this is why.
    Locked(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Text,
    /// Several values, with commas.
    List,
    /// One of these: the value, its label, and one line about it.
    Choice(&'static [(&'static str, &'static str, &'static str)]),
}

#[derive(Debug)]
pub struct Setting {
    /// The name in the answers file.
    pub field: &'static str,
    pub flag: &'static str,
    pub title: &'static str,
    pub question: &'static str,
    /// One line, in plain words.
    pub help: &'static str,
    pub shape: Shape,
    pub change: Change,
}

const YES_NO: Shape = Shape::Choice(&[("true", "Yes", ""), ("false", "No", "")]);
const WEB_GAP: Change = Change::Consequence("The website is away for a moment.");
const NEW_PORT: Change =
    Change::Consequence("Your proxy must be told the new port, or the website is away.");
const VOICE_GAP: Change = Change::Consequence("Calls that are going on are cut off.");
const VOICE_PORT: Change = Change::Consequence(
    "Calls that are going on are cut off, and the new port must be opened in firewall and router.",
);

macro_rules! setting {
    ($field:literal, $flag:literal, $title:literal, $question:literal, $help:literal, $shape:expr, $change:expr) => {
        Setting {
            field: $field,
            flag: $flag,
            title: $title,
            question: $question,
            help: $help,
            shape: $shape,
            change: $change,
        }
    };
}

/// The settings that only make the administrator's account.
pub const ACCOUNT: [&str; 2] = ["admin_username", "admin_display_name"];
/// In the order they are applied: what decides about others comes first.
pub const SETTINGS: [Setting; 32] = [
    setting!(
        "domain",
        "--domain",
        "Domain",
        "Which domain is your server for?",
        "A name you own, such as chat.example.org. People get addresses like anna@chat.example.org.",
        Shape::Text,
        Change::Locked(
            "The domain is part of everybody's address. With another one, all accounts on this \
             server become strangers to the people and servers that know them, and every passkey \
             stops working."
        )
    ),
    setting!(
        "admin_email",
        "--admin-email",
        "Your email address",
        "What is your email address?",
        "The account with this address becomes the administrator.",
        Shape::Text,
        Change::Consequence(
            "Whoever has the new address becomes another administrator. The old one stays \
             administrator too."
        )
    ),
    setting!(
        "admin_username",
        "--admin-username",
        "Username",
        "Which username do you want?",
        "Your address. It cannot be changed later.",
        Shape::Text,
        Change::Locked("Your address cannot be changed.")
    ),
    setting!(
        "admin_display_name",
        "--admin-display-name",
        "Display name",
        "What name should others see?",
        "Optional.",
        Shape::Text,
        Change::Locked(
            "The account is made once, at the first start. Change it in Pocket ID: Administration, \
             Users."
        )
    ),
    setting!(
        "proxy.kind",
        "--proxy",
        "Web traffic goes through",
        "What answers on ports 80 and 443 today?",
        "Those are the two ports of every website. Only one program can have them.",
        Shape::Choice(&[
            (
                "caddy",
                "Nothing yet",
                "Harmony brings its own web server and gets the certificates."
            ),
            (
                "host",
                "A program installed on this machine",
                "Such as nginx, Caddy, Apache or HAProxy."
            ),
            (
                "container",
                "A program in a container on this machine",
                "Such as Nginx Proxy Manager or Traefik."
            ),
            (
                "remote",
                "Another machine",
                "It passes the websites on to this one."
            ),
            (
                "tunnel",
                "A tunnel",
                "Such as Cloudflare Tunnel or Pangolin. No open web ports needed."
            ),
        ]),
        Change::Consequence(
            "The website is away until the new way in is set up. Accounts and messages stay."
        )
    ),
    setting!(
        "proxy.software",
        "--proxy-software",
        "Program of your proxy",
        "Which program is it?",
        "You get the settings for it, ready to copy.",
        Shape::Choice(&[
            ("nginx-proxy-manager", "Nginx Proxy Manager", ""),
            ("nginx", "nginx", "Also SWAG."),
            ("caddy", "Caddy", ""),
            ("traefik", "Traefik", ""),
            ("haproxy", "HAProxy", ""),
            (
                "cloudflared",
                "Cloudflare Tunnel",
                "The program cloudflared."
            ),
            ("pangolin", "Pangolin", "The program newt."),
            (
                "other",
                "Another program",
                "You get a description that fits every program."
            ),
        ]),
        Change::Consequence("The new program must get its settings, or the website is away.")
    ),
    setting!(
        "proxy.network",
        "--proxy-network",
        "Container network",
        "Which container network is your proxy on?",
        "Harmony joins it, so that the two can talk. To see all: docker network ls",
        Shape::Text,
        Change::Consequence("The website is away until your proxy is on the new network.")
    ),
    setting!(
        "proxy.listen",
        "--listen",
        "Address for your proxy",
        "At which address does your proxy reach this machine?",
        "This machine's address in your own network or VPN, such as 192.168.1.5. Never a public one.",
        Shape::Text,
        Change::Consequence("Your proxy and the firewall rules need the new address.")
    ),
    setting!(
        "proxy.trusted_proxies",
        "--trusted-proxies",
        "Address of your proxy",
        "What is the address of the machine with the proxy?",
        "In your own network or VPN, such as 192.168.1.2. A firewall keeps everybody else out.",
        Shape::List,
        Change::Consequence("The firewall rules must be made again for the new address.")
    ),
    setting!(
        "proxy.listen_on_all",
        "--listen-on-all",
        "Listen on every address",
        "Listen on every address of this machine, also a public one?",
        "Only needed for the address 0.0.0.0. Without the firewall rules, this is dangerous.",
        YES_NO,
        Change::Consequence("With yes, only the firewall keeps strangers away from the server.")
    ),
    setting!(
        "proxy.harmony_port",
        "--harmony-port",
        "Port for Harmony",
        "At which port does your proxy reach Harmony?",
        "Any free port of this machine.",
        Shape::Text,
        NEW_PORT
    ),
    setting!(
        "proxy.pocket_id_port",
        "--pocket-id-port",
        "Port for sign-in",
        "At which port does your proxy reach the sign-in service?",
        "Any free port of this machine.",
        Shape::Text,
        NEW_PORT
    ),
    setting!(
        "proxy.hops",
        "--proxy-hops",
        "Proxies in a row",
        "How many proxies does a visitor pass?",
        "1 is usual. 2 when a service such as Cloudflare's orange cloud is in front of yours.",
        Shape::Text,
        Change::Consequence(
            "With a wrong number, the server mixes up visitors, and the limits against abuse fail."
        )
    ),
    setting!(
        "proxy.traefik_entrypoint",
        "--traefik-entrypoint",
        "Traefik's entry point",
        "What is Traefik's entry point for HTTPS called?",
        "Usually websecure. It is in Traefik's own configuration.",
        Shape::Text,
        WEB_GAP
    ),
    setting!(
        "proxy.traefik_cert_resolver",
        "--traefik-cert-resolver",
        "Traefik's certificates from",
        "Which certificate resolver does Traefik use?",
        "Empty when Traefik already has a certificate for these names.",
        Shape::Text,
        WEB_GAP
    ),
    setting!(
        "proxy.http_port",
        "--http-port",
        "Web port (HTTP)",
        "Which port should the web server use for HTTP?",
        "80, unless your router sends port 80 to another one.",
        Shape::Text,
        WEB_GAP
    ),
    setting!(
        "proxy.https_port",
        "--https-port",
        "Web port (HTTPS)",
        "Which port should the web server use for HTTPS?",
        "443, unless your router sends port 443 to another one.",
        Shape::Text,
        WEB_GAP
    ),
    setting!(
        "voice.mode",
        "--voice",
        "Voice and video",
        "Do you want voice and video calls?",
        "They need open ports on this machine; the summary says which.",
        Shape::Choice(&[
            (
                "coturn",
                "Yes, for everybody",
                "With a helper (TURN) for people behind strict firewalls."
            ),
            (
                "direct",
                "Yes, without the helper",
                "Fewer ports. Does not work in some offices and hotels."
            ),
            ("off", "No", "Text only. No extra ports."),
        ]),
        VOICE_GAP
    ),
    setting!(
        "voice.public_ips",
        "--public-ips",
        "Public address",
        "At which address do people on the internet reach this machine?",
        "Such as 203.0.113.10, or a name that follows it (dynamic DNS). To see it: curl -4 icanhazip.com",
        Shape::List,
        VOICE_GAP
    ),
    setting!(
        "auth_host",
        "--auth-host",
        "Name for sign-in",
        "Under which name should people sign in?",
        "It needs a name of its own. The suggestion is right for nearly everybody.",
        Shape::Text,
        Change::Locked("Every passkey is bound to that name, so nobody could sign in any more.")
    ),
    setting!(
        "web_host",
        "--web-host",
        "Name of the website",
        "Under which name should the website run?",
        "The domain itself, unless another website is there already.",
        Shape::Text,
        Change::Consequence(
            "The website moves: the new name needs a DNS record, and old links stop working."
        )
    ),
    setting!(
        "voice.turn_host",
        "--turn-host",
        "Name of the voice helper",
        "Under which name should the voice helper (TURN) run?",
        "It must lead to this machine itself, not to a proxy.",
        Shape::Text,
        Change::Consequence(
            "The new name needs a DNS record. Calls that are going on are cut off."
        )
    ),
    setting!(
        "voice.certificate",
        "--turn-certificate",
        "Certificate for the helper",
        "Where does the voice helper get its certificate?",
        "caddy (from the web server of this stack), none, or the full path of the certificate file.",
        Shape::Text,
        VOICE_GAP
    ),
    setting!(
        "voice.certificate.key",
        "--turn-key",
        "Key of that certificate",
        "Which file has the key of that certificate?",
        "The full path.",
        Shape::Text,
        VOICE_GAP
    ),
    setting!(
        "voice.sfu_port",
        "--sfu-port",
        "Voice port",
        "Which port should voice and video use?",
        "Over UDP and TCP. The suggestion is fine unless something else has it.",
        Shape::Text,
        VOICE_PORT
    ),
    setting!(
        "voice.turn_port",
        "--turn-port",
        "Port of the helper",
        "Which port should the voice helper use?",
        "Over UDP and TCP. The suggestion is the usual one.",
        Shape::Text,
        VOICE_PORT
    ),
    setting!(
        "voice.turns_port",
        "--turns-port",
        "Encrypted helper port",
        "Which port should the voice helper use for encrypted traffic?",
        "Over TCP. The suggestion is the usual one.",
        Shape::Text,
        VOICE_PORT
    ),
    setting!(
        "voice.subnet",
        "--subnet",
        "Inner network for voice",
        "Which inner network may voice use?",
        "Change it only when it clashes with a network you have. A private one ending in .0/24.",
        Shape::Text,
        VOICE_GAP
    ),
    setting!(
        "allow_invite_signups",
        "--allow-invite-signups",
        "Invited people can join",
        "May somebody with an invite link make an account?",
        "With no, you make every account yourself.",
        YES_NO,
        Change::Free
    ),
    setting!(
        "storage",
        "--storage",
        "Where the data is kept",
        "Where should the data be kept?",
        "Messages, files and accounts.",
        Shape::Choice(&[
            (
                "bind",
                "In the folder",
                "In data/, next to the settings. Easy to see and to back up."
            ),
            (
                "volumes",
                "In volumes",
                "Docker or podman looks after the place."
            ),
        ]),
        Change::Locked(
            "The server would start with an empty database; harmony-deploy does not move data."
        )
    ),
    setting!(
        "project",
        "--project",
        "Name of the stack",
        "What should docker or podman call this stack?",
        "Two servers on one machine need two names.",
        Shape::Text,
        Change::Locked("Compose would start a second stack next to the old one.")
    ),
    setting!(
        "image",
        "--image",
        "Version of Harmony",
        "Which version of Harmony should run?",
        "The name of the container image. The suggestion is the newest one.",
        Shape::Text,
        Change::Consequence(
            "A newer version can change the database, and then there is no way back. \
             harmony-deploy upgrade makes a backup first."
        )
    ),
];

pub fn setting(field: &str) -> &'static Setting {
    SETTINGS
        .iter()
        .find(|s| s.field == field)
        .unwrap_or_else(|| panic!("{field} is not in SETTINGS"))
}

/// Whether the setting means anything with these answers.
pub fn applies(a: &Answers, field: &str) -> bool {
    let ports = a.proxy.publish().is_some();
    match field {
        "proxy.software" | "proxy.hops" => !a.proxy.is_caddy(),
        "proxy.network" => matches!(a.proxy.kind, Kind::Container | Kind::Tunnel),
        "proxy.listen" | "proxy.trusted_proxies" | "proxy.listen_on_all" => {
            a.proxy.kind == Kind::Remote
        }
        "proxy.harmony_port" | "proxy.pocket_id_port" => ports,
        "proxy.traefik_entrypoint" | "proxy.traefik_cert_resolver" => a.proxy.is_traefik(),
        "proxy.http_port" | "proxy.https_port" => a.proxy.is_caddy(),
        "voice.public_ips" | "voice.sfu_port" => a.has_voice(),
        "voice.turn_host" | "voice.turn_port" | "voice.subnet" | "voice.certificate" => {
            a.has_coturn()
        }
        "voice.turns_port" => a.has_turns(),
        "voice.certificate.key" => {
            a.has_coturn() && matches!(a.certificate(), Certificate::Files { .. })
        }
        _ => true,
    }
}

/// The value as the flag takes it. What has a default shows it.
pub fn get(a: &Answers, field: &str) -> String {
    fn text<T: Display>(v: Option<T>) -> String {
        v.map_or(String::new(), |v| v.to_string())
    }
    let (p, v) = (&a.proxy, &a.voice);
    match field {
        "domain" => a.domain.clone(),
        "admin_email" => a.admin_email.clone(),
        "admin_username" => a.admin_username.clone().unwrap_or_default(),
        "admin_display_name" => a.admin_display_name.clone().unwrap_or_default(),
        "web_host" => a.web_host().to_owned(),
        "auth_host" if a.auth_host.is_none() && a.domain.is_empty() => String::new(),
        "auth_host" => a.auth_host(),
        "image" => a.image.clone(),
        "project" => a.project.clone(),
        "storage" => word(&a.storage),
        "allow_invite_signups" => a.allow_invite_signups.to_string(),
        "proxy.kind" => p.kind.name().to_owned(),
        "proxy.http_port" => text(p.http_port),
        "proxy.https_port" => text(p.https_port),
        "proxy.software" => p.software.as_ref().map_or(String::new(), word),
        "proxy.network" => text(p.network.as_ref()),
        "proxy.listen" => text(p.listen),
        "proxy.listen_on_all" => p.listen_on_all.to_string(),
        "proxy.trusted_proxies" => p.trusted_proxies.join(", "),
        "proxy.harmony_port" => text(p.harmony_port),
        "proxy.pocket_id_port" => text(p.pocket_id_port),
        "proxy.hops" => p.hops().to_string(),
        "proxy.traefik_entrypoint" => crate::snippets::entrypoint(a).to_owned(),
        "proxy.traefik_cert_resolver" => text(p.traefik_cert_resolver.as_ref()),
        "voice.mode" => word(&v.mode),
        "voice.public_ips" => v.public_ips.join(", "),
        "voice.sfu_port" => v.sfu_port.to_string(),
        "voice.turn_host" if v.turn_host.is_none() && a.domain.is_empty() => String::new(),
        "voice.turn_host" => a.turn_host(),
        "voice.turn_port" => v.turn_port.to_string(),
        "voice.turns_port" => v.turns_port.to_string(),
        "voice.subnet" => v.subnet.clone(),
        "voice.certificate" => match a.certificate() {
            Certificate::Caddy => "caddy".into(),
            Certificate::None => "none".into(),
            Certificate::Files { certificate, .. } => certificate.display().to_string(),
        },
        "voice.certificate.key" => match a.certificate() {
            Certificate::Files { key, .. } => key.display().to_string(),
            _ => String::new(),
        },
        _ => panic!("{field} is not in SETTINGS"),
    }
}

/// The settings whose default follows from other answers, such as `auth.<domain>`.
pub const DERIVED: [&str; 4] = [
    "web_host",
    "auth_host",
    "voice.turn_host",
    "voice.certificate",
];

/// Like [`get`], but `None` for a default that follows from other answers: with other answers it
/// is another one, so nobody has chosen it.
pub fn chosen(a: &Answers, field: &str) -> Option<String> {
    let is_chosen = match field {
        "admin_username" => a.admin_username.is_some(),
        "admin_display_name" => a.admin_display_name.is_some(),
        "web_host" => a.web_host.is_some(),
        "auth_host" => a.auth_host.is_some(),
        "voice.turn_host" => a.voice.turn_host.is_some(),
        "voice.certificate" => a.voice.certificate.is_some(),
        _ => true,
    };
    is_chosen.then(|| get(a, field))
}

/// Sets the value as the flag takes it. The error says what is wrong with it; what
/// [`Answers::problems`] finds is not looked for here.
pub fn put(a: &mut Answers, field: &str, value: &str) -> std::result::Result<(), String> {
    let value = value.trim();
    let some = || (!value.is_empty()).then(|| value.to_owned());
    let list = || {
        value
            .split([',', ' '])
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (p, v) = (&mut a.proxy, &mut a.voice);
    match field {
        "domain" => a.domain = value.to_owned(),
        "admin_email" => a.admin_email = value.to_owned(),
        "admin_username" => a.admin_username = some(),
        "admin_display_name" => a.admin_display_name = some(),
        "web_host" => a.web_host = some().filter(|v| *v != a.domain),
        "auth_host" => a.auth_host = some().filter(|v| *v != format!("auth.{}", a.domain)),
        "image" => a.image = value.to_owned(),
        "project" => a.project = value.to_owned(),
        "storage" => a.storage = from_word(field, value)?,
        "allow_invite_signups" => a.allow_invite_signups = yes(value)?,
        "proxy.kind" => {
            let kind = from_word(field, value)?;
            // Another kind starts with its own defaults, not with the ports of the old one.
            if p.kind != kind {
                *p = Proxy::new(kind);
            }
        }
        "proxy.http_port" => p.http_port = port(value)?,
        "proxy.https_port" => p.https_port = port(value)?,
        "proxy.software" => {
            p.software = if value.is_empty() {
                None
            } else if value == "npm" {
                Some(Software::NginxProxyManager)
            } else {
                Some(from_word(field, value)?)
            };
            if !p.is_traefik() {
                p.traefik_entrypoint = None;
                p.traefik_cert_resolver = None;
            }
        }
        "proxy.network" => {
            p.network = some();
            if p.kind == Kind::Tunnel && p.network.is_some() {
                // It takes the place of the ports.
                p.harmony_port = None;
                p.pocket_id_port = None;
            }
        }
        "proxy.listen" => {
            p.listen = some()
                .map(|v| v.parse())
                .transpose()
                .map_err(|_| format!("{value:?} is not an address such as 192.168.1.5"))?;
        }
        "proxy.listen_on_all" => p.listen_on_all = yes(value)?,
        "proxy.trusted_proxies" => p.trusted_proxies = list(),
        "proxy.harmony_port" => p.harmony_port = port(value)?,
        "proxy.pocket_id_port" => p.pocket_id_port = port(value)?,
        "proxy.hops" => p.hops = number::<u8>(value, "1 to 9")?.filter(|n| *n != 1),
        "proxy.traefik_entrypoint" => p.traefik_entrypoint = some().filter(|v| v != "websecure"),
        "proxy.traefik_cert_resolver" => p.traefik_cert_resolver = some(),
        "voice.mode" => v.mode = from_word(field, value)?,
        "voice.public_ips" => v.public_ips = list(),
        "voice.sfu_port" => v.sfu_port = port(value)?.unwrap_or(7882),
        "voice.turn_host" => {
            v.turn_host = some().filter(|v| *v != format!("turn.{}", a.domain));
        }
        "voice.turn_port" => v.turn_port = port(value)?.unwrap_or(3478),
        "voice.turns_port" => v.turns_port = port(value)?.unwrap_or(5349),
        "voice.subnet" => v.subnet = value.to_owned(),
        "voice.certificate" => {
            v.certificate = match value {
                "" => None,
                "caddy" => Some(Certificate::Caddy),
                "none" => Some(Certificate::None),
                file => Some(Certificate::Files {
                    certificate: file.into(),
                    key: match v.certificate.take() {
                        Some(Certificate::Files { key, .. }) => key,
                        _ => Default::default(),
                    },
                }),
            }
        }
        "voice.certificate.key" => match &mut v.certificate {
            Some(Certificate::Files { key, .. }) => *key = value.into(),
            _ => return Err("is for a certificate in a file: give that first".into()),
        },
        _ => panic!("{field} is not in SETTINGS"),
    }
    Ok(())
}

/// The name an enum has in the answers file.
fn word<T: serde::Serialize>(v: &T) -> String {
    match toml::Value::try_from(v) {
        Ok(toml::Value::String(s)) => s,
        _ => String::new(),
    }
}

fn from_word<T: serde::de::DeserializeOwned>(
    field: &str,
    value: &str,
) -> std::result::Result<T, String> {
    toml::Value::String(value.to_owned())
        .try_into()
        .map_err(|_| {
            let Shape::Choice(all) = setting(field).shape else {
                return format!("{value:?} cannot be used here");
            };
            let all: Vec<_> = all.iter().map(|(v, ..)| *v).collect();
            format!("{value:?} is not one of {}", all.join(", "))
        })
}

fn yes(value: &str) -> std::result::Result<bool, String> {
    value
        .parse()
        .map_err(|_| format!("{value:?} is not true or false"))
}

fn port(value: &str) -> std::result::Result<Option<u16>, String> {
    number(value, "1 to 65535")
}

fn number<T: FromStr>(value: &str, range: &str) -> std::result::Result<Option<T>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    let bad = |_| format!("{value:?} is not a number from {range}");
    value.parse().map(Some).map_err(bad)
}

/// The locked settings of a server that has been started with data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub values: Vec<(&'static str, String)>,
    /// The administrator's username and display name in `.env`, locked or not.
    pub account: [Option<String>; 2],
}

impl Installed {
    /// Looks at the files that were generated, not at the saved answers: those may be edited.
    /// `no_volumes`: the engine was asked, and the named volumes of this stack are not there.
    pub fn find(dir: &Path, no_volumes: bool) -> Result<Option<Self>> {
        let compose = read(&dir.join(render::COMPOSE))?.unwrap_or_default();
        let env = read(&dir.join(render::ENV))?.unwrap_or_default();
        let storage = storage_of(&compose);
        let postgres = dir.join(render::SERVER_DATA[0]);
        let started = match storage {
            // The folders are made before compose.yaml: a missing one had data.
            Some(Storage::Bind) => render::SERVER_DATA.iter().any(|d| {
                let at = dir.join(d);
                (managed::is_ours(&compose) && !at.exists()) || has_content(&at)
            }),
            Some(Storage::Volumes) => !no_volumes,
            None => has_content(&postgres),
        };
        if !started {
            return Ok(None);
        }
        let mut env = env_file::parse(&env);
        let mut values = Vec::new();
        for (field, was) in [
            ("domain", env.remove("HARMONY_DOMAIN")),
            ("auth_host", env.remove("AUTH_HOST")),
            ("project", project_of(&compose).map(str::to_owned)),
            ("storage", storage.map(|s| word(&s))),
        ] {
            values.extend(was.filter(|w| !w.is_empty()).map(|w| (field, w)));
        }
        let account = [
            env.remove("ADMIN_USERNAME").map(|v| v.to_ascii_lowercase()),
            env.remove("ADMIN_DISPLAY_NAME"),
        ];
        // Fixed once the server has said that the account is there. A folder from before the
        // names were chosen here has its account too: it is never asked.
        if account[0].is_none() || administrator::mark(dir).is_some() {
            for (field, value) in ACCOUNT.into_iter().zip(&account) {
                values.push((field, value.clone().unwrap_or_default()));
            }
        }
        Ok(Some(Self { values, account }))
    }

    pub fn value(&self, field: &str) -> Option<&str> {
        let found = self.values.iter().find(|(f, _)| *f == field);
        found.map(|(_, was)| &**was)
    }

    /// Every locked setting that the answers would change. The words are the same for a flag, a
    /// file and the wizard.
    pub fn refusals(&self, a: &Answers) -> Vec<Problem> {
        self.values
            .iter()
            .filter(|(field, was)| get(a, field) != *was)
            .map(|(field, was)| Problem {
                field,
                message: refusal(field, was, &get(a, field)),
            })
            .collect()
    }
}

/// Why a locked setting stays as it is, and what to do.
pub fn refusal(field: &str, was: &str, now: &str) -> String {
    let Change::Locked(why) = setting(field).change else {
        return String::new();
    };
    let (what, instead) = match field {
        "admin_username" | "admin_display_name" => {
            let title = setting(field).title.to_lowercase();
            if was.is_empty() {
                (
                    format!(
                        "The {title} of the administrator was not chosen here, and the answers \
                         now say {now}."
                    ),
                    "Leave it out.".to_owned(),
                )
            } else {
                (
                    format!("The administrator's {title} is {was}, and the answers now say {now}."),
                    format!("Set {field} back to {was}."),
                )
            }
        }
        "domain" => (
            format!("This server is {was}, and the answers now say {now}."),
            format!(
                "To keep the server, set the domain back to {was}. A second server needs another \
                 folder (--dir), other ports and another voice.subnet.\n\
                 If you really want this, run init again with --change-domain."
            ),
        ),
        "auth_host" => (
            format!("Sign-in runs on {was}, and the answers now say {now}."),
            format!(
                "To keep it, set auth_host = \"{was}\".\n\
                 If you really want this, run init again with --change-domain."
            ),
        ),
        "project" => (
            format!("This stack is called {was}, and the answers now say {now}."),
            format!("Set the project back to {was}."),
        ),
        _ => (
            format!(
                "The answers now ask for another storage ({now}) than this stack uses ({was})."
            ),
            "Set storage back to what it was.".to_owned(),
        ),
    };
    format!("{what} Nothing was changed.\n{why}\n{instead}")
}

pub(crate) fn storage_of(compose: &str) -> Option<Storage> {
    if compose.contains("/data/postgres") {
        Some(Storage::Bind)
    } else if compose.contains("postgres-data:/var/lib/postgresql/data") {
        Some(Storage::Volumes)
    } else {
        None
    }
}

/// Whether the folder has something in it. PostgreSQL's belongs to its own user: a folder we
/// may not read counts as used.
pub(crate) fn has_content(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answers::VoiceMode;

    /// Answers with a value in every place that is not always written.
    fn full() -> Answers {
        // Without `..`, so that a new answer does not compile before somebody has looked here.
        Answers {
            dir: None,
            domain: "chat.example.org".into(),
            admin_email: "admin@example.org".into(),
            admin_username: Some("kim".into()),
            admin_display_name: Some("Kim Larsen".into()),
            web_host: Some("www.example.org".into()),
            auth_host: Some("id.example.org".into()),
            image: "example.org/harmony:1".into(),
            project: "chat".into(),
            storage: Storage::Volumes,
            allow_invite_signups: false,
            require_passkey: true,
            proxy: Proxy {
                kind: Kind::Remote,
                http_port: Some(81),
                https_port: Some(444),
                software: Some(Software::Traefik),
                network: Some("edge".into()),
                listen: Some("192.168.1.5".parse().unwrap()),
                listen_on_all: true,
                trusted_proxies: vec!["192.168.1.2".into(), "192.168.1.3".into()],
                harmony_port: Some(9000),
                pocket_id_port: Some(9001),
                hops: Some(2),
                traefik_entrypoint: Some("https".into()),
                traefik_cert_resolver: Some("le".into()),
            },
            voice: crate::answers::Voice {
                mode: VoiceMode::Coturn,
                public_ips: vec!["203.0.113.10".into()],
                sfu_port: 7000,
                turn_host: Some("relay.example.org".into()),
                turn_port: 7001,
                turns_port: 7002,
                subnet: "10.9.8.0/24".into(),
                certificate: Some(Certificate::Files {
                    certificate: "/c.pem".into(),
                    key: "/k.pem".into(),
                }),
            },
        }
    }

    #[test]
    fn every_answer_is_a_setting_and_keeps_its_value() {
        let full = full();
        for name in full.by_name().keys() {
            let name = match &**name {
                "voice.certificate.kind" | "voice.certificate.certificate" => "voice.certificate",
                n => n,
            };
            assert!(SETTINGS.iter().any(|s| s.field == name), "{name}");
        }
        let mut copy = Answers::default();
        for s in &SETTINGS {
            put(&mut copy, s.field, &get(&full, s.field)).unwrap();
        }
        assert_eq!(copy, full);
        // The defaults too, and none of them is written down as if somebody chose it.
        let mut copy = Answers::default();
        for s in &SETTINGS {
            if applies(&copy, s.field) {
                let value = get(&copy, s.field);
                put(&mut copy, s.field, &value).unwrap_or_else(|e| panic!("{}: {e}", s.field));
            }
        }
        copy.normalize();
        copy.auth_host = None;
        copy.voice.turn_host = None;
        assert_eq!(copy, Answers::default());
    }

    #[test]
    fn bad_values_say_what_is_possible() {
        let mut a = Answers::default();
        let bad = |a: &mut Answers, f: &str, v: &str| put(a, f, v).unwrap_err();
        assert!(bad(&mut a, "proxy.kind", "nginx").contains("caddy, host, container"));
        assert!(bad(&mut a, "voice.sfu_port", "70000").contains("1 to 65535"));
        assert!(bad(&mut a, "proxy.listen", "here").contains("192.168.1.5"));
        assert!(bad(&mut a, "allow_invite_signups", "maybe").contains("true or false"));
    }

    #[test]
    fn locked_ones_are_those_that_are_compared() {
        let locked: Vec<_> = SETTINGS
            .iter()
            .filter(|s| matches!(s.change, Change::Locked(_)))
            .map(|s| s.field)
            .collect();
        assert_eq!(
            locked,
            [
                "domain",
                "admin_username",
                "admin_display_name",
                "auth_host",
                "storage",
                "project"
            ]
        );
        for s in &SETTINGS {
            assert!(!s.question.is_empty() && s.title.len() <= 28, "{}", s.field);
            assert!(s.help.len() <= 110, "{}: {}", s.field, s.help.len());
        }
        let installed = Installed {
            account: [None, None],
            values: vec![("domain", "a.example.org".into()), ("project", "x".into())],
        };
        let mut a = full();
        a.project = "x".into();
        let refused = installed.refusals(&a);
        assert_eq!(refused.len(), 1);
        assert!(refused[0].message.contains("a.example.org") && refused[0].field == "domain");
    }
}
