// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Compares what the answers ask for with what is in the folder. Changes nothing.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use similar::TextDiff;

use crate::answers::{self, Answers, Storage};
use crate::env_file::Parts;
use crate::managed::{self, Action};
use crate::proxy::{Kind, Publish};
use crate::secrets::{self, Secrets};
use crate::{Error, Result, apply, env_file, io_error, net, render, snippets};

/// What may be done that is refused otherwise.
#[derive(Clone, Copy, Debug, Default)]
pub struct Allow {
    pub change_domain: bool,
}

pub struct Plan {
    pub dir: PathBuf,
    /// The compose project name.
    pub project: String,
    pub new_folder: bool,
    /// The named volumes of a server that has not been here before.
    pub new_volumes: Vec<String>,
    /// Folders to make, relative to `dir`.
    pub new_dirs: Vec<&'static str>,
    pub files: Vec<FileChange>,
    pub ports: Vec<Port>,
    pub dns: Vec<DnsRecord>,
    /// The services had other names, so the running ones have to go before the new ones come.
    pub renamed: bool,
    /// The kind of proxy.
    pub proxy_kind: Kind,
    /// The name of Harmony's service in the compose file.
    pub harmony_service: String,
    /// What to do with a proxy outside the stack.
    pub proxy_steps: Option<String>,
    /// Only these may reach the services, and only a firewall can see to it.
    pub firewall: Option<Firewall>,
    /// Where voice reaches this machine: a changed one has to be told.
    pub voice_ip: Option<String>,
    pub warnings: Vec<String>,
}

/// One file. Its text may hold secrets, so it is not for showing; `diff` is.
pub struct FileChange {
    pub path: &'static str,
    pub action: Action,
    pub diff: String,
    /// The administrator's own variables in it, which come along.
    pub own: Vec<String>,
    /// What was there. Another text at the time of writing means somebody changed it.
    pub(crate) before: Option<String>,
    pub(crate) text: String,
    pub(crate) secret: bool,
}

impl FileChange {
    /// The path that is written: a new version of an edited file goes next to it.
    pub fn target(&self) -> String {
        match self.action {
            Action::Conflict => format!("{}.new", self.path),
            _ => self.path.to_owned(),
        }
    }
}

/// A port that people on the internet must be able to reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub number: u16,
    pub protocol: &'static str,
    pub purpose: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firewall {
    /// Other rules than the files that were there needed.
    pub changed: bool,
    pub allowed: Vec<String>,
    pub at: Publish,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: String,
    pub value: String,
}

impl Plan {
    /// Whether applying would write anything.
    pub fn has_changes(&self) -> bool {
        self.new_folder
            || !self.new_dirs.is_empty()
            || self.files.iter().any(|f| self.is_written(f))
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &FileChange> {
        self.files.iter().filter(|f| f.action == Action::Conflict)
    }

    pub(crate) fn is_written(&self, f: &FileChange) -> bool {
        match f.action {
            Action::Create | Action::Update => true,
            Action::Unchanged | Action::KeepEdited => false,
            // The same new version may be there from the last run.
            Action::Conflict => {
                fs::read_to_string(self.dir.join(f.target()))
                    .ok()
                    .as_deref()
                    != Some(&*f.text)
            }
        }
    }
}

/// The answers the folder was made from, if it has any.
pub fn saved_answers(dir: &Path) -> Result<Option<Answers>> {
    let path = dir.join(answers::FILE);
    match read(&path)? {
        Some(_) => {
            let mut saved = Answers::load(&path)?;
            // So that only a difference in meaning counts.
            saved.normalize();
            Ok(Some(saved))
        }
        None => Ok(None),
    }
}

/// The project name when the answers have none: an existing folder keeps its own, and a new one
/// gets it from its name. Compose goes by this name, so two servers must not share one.
pub fn project(dir: &Path) -> Result<String> {
    if let Some(compose) = read(&dir.join(render::COMPOSE))?
        && let Some(name) = project_of(&compose)
    {
        return Ok(name.to_owned());
    }
    if let Some(saved) = saved_answers(dir)?
        && !saved.project.is_empty()
    {
        return Ok(saved.project);
    }
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let name: String = name
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '_' => c,
            _ => '-',
        })
        .collect();
    let name = name.trim_start_matches(['-', '_']).trim_end_matches('-');
    Ok(if name.is_empty() { "harmony" } else { name }.to_owned())
}

/// The name in a compose file, with or without quotes.
pub(crate) fn project_of(compose: &str) -> Option<&str> {
    let name = compose.lines().find_map(|l| l.strip_prefix("name:"))?;
    Some(name.trim().trim_matches(['"', '\''])).filter(|n| !n.is_empty())
}

pub fn plan(dir: &Path, answers: &Answers, allow: Allow) -> Result<Plan> {
    let mut answers = answers.clone();
    answers.normalize();
    if answers.project.is_empty() {
        answers.project = project(dir)?;
    }
    let answers = &answers;
    let problems = answers.problems();
    if !problems.is_empty() {
        let list: Vec<_> = problems
            .iter()
            .map(|p| format!("  {}: {}", p.field, p.message))
            .collect();
        return Err(Error(format!(
            "Some answers are missing or wrong:\n{}",
            list.join("\n")
        )));
    }

    let new_folder = !check_folder(dir)?;
    let env_text = read(&dir.join(render::ENV))?;
    let compose_text = read(&dir.join(render::COMPOSE))?;
    let env_entries = env_file::entries(env_text.as_deref().unwrap_or_default());
    let old_env = env_file::parse(env_text.as_deref().unwrap_or_default());
    let old_compose = compose_text.as_deref().unwrap_or_default();
    refuse_new_identity(answers, &old_env, old_compose, allow)?;

    refuse_missing_data(dir, answers, old_compose)?;

    let saved = read(&dir.join(answers::FILE))?.unwrap_or_default();
    let has_data = managed::is_ours(old_compose)
        || has_content(&dir.join("data/postgres"))
        || saved.starts_with(answers::HEADER);
    let secrets = Secrets::from_env(&env_entries, has_data)?;

    let mut files = Vec::new();
    for f in render::files(answers, &secrets) {
        let existing = read(&dir.join(f.path))?;
        let mut text = managed::wrap(&f.body);
        let mut own = Vec::new();
        let action = match &existing {
            Some(old) if f.path == render::ENV => {
                let (written, body) = managed::split(old).unwrap_or(("", old));
                let parts = Parts::of(body, |t| managed::hash(t) == written, is_ours, &text);
                text += &parts.own_section();
                own = parts.own_names();
                managed::compare_body(written, &parts.ours, &f.body)
            }
            _ => managed::compare(existing.as_deref(), &f.body),
        };
        files.push(FileChange {
            path: f.path,
            action,
            diff: match (&existing, action) {
                (Some(old), Action::Update | Action::Conflict) => diff(f.path, old, &text),
                _ => String::new(),
            },
            own,
            before: existing,
            text,
            secret: f.secret,
        });
    }
    files.push(answers_file(dir, answers)?);

    let mut warnings = warnings(answers);
    let mut saved_proxies = Vec::new();
    if let Some(saved) = saved_answers(dir)? {
        warnings.extend(back_to_default(&saved, answers));
        saved_proxies = saved.proxy.trusted_proxies;
    }
    warnings.extend(override_warnings(dir, answers)?);
    let new: Vec<_> = files.iter().map(|f| f.path).collect();
    for old in snippets::ALL {
        if !new.contains(&old) && dir.join(old).exists() {
            warnings.push(format!(
                "{old} is from an earlier choice and is no longer kept up to date. Do not use it; \
                 you can delete it."
            ));
        }
    }
    if let Some(old) = old_env
        .get("ADMIN_EMAIL")
        .filter(|old| !old.is_empty() && **old != answers.admin_email)
    {
        warnings.push(format!(
            "The administrator's address changes from {old} to {}. Harmony makes whoever has the \
             new one another administrator; the old one stays administrator too. Check the \
             spelling.",
            answers.admin_email
        ));
    }
    // Once the network is there, it is in the routes itself.
    if answers.has_coturn()
        && !old_compose.contains(&answers.voice.subnet)
        && let Some(interface) = net::clash(&answers.voice.subnet)
    {
        warnings.push(format!(
            "{} overlaps with a network this machine is already in ({interface}). Choose another \
             private /24 with --subnet.",
            answers.voice.subnet
        ));
    }

    Ok(Plan {
        dir: dir.to_owned(),
        project: answers.project.clone(),
        new_folder,
        new_volumes: if has_data {
            Vec::new()
        } else {
            render::volumes(answers)
        },
        new_dirs: render::data_dirs(answers)
            .into_iter()
            .filter(|d| !dir.join(d).exists())
            .collect(),
        files,
        ports: ports(answers),
        dns: dns(answers),
        renamed: managed::is_ours(old_compose)
            && !old_compose.contains(&format!("\n  {}:\n", answers.harmony_service())),
        proxy_kind: answers.proxy.kind,
        harmony_service: answers.harmony_service(),
        proxy_steps: (!answers.proxy.is_caddy()).then(|| snippets::steps(answers)),
        firewall: answers
            .proxy
            .publish()
            .filter(|_| answers.proxy.kind == Kind::Remote)
            .map(|at| Firewall {
                changed: old_env.get("HARMONY_LISTEN") != Some(&at.harmony.to_string())
                    || old_env.get("POCKET_ID_LISTEN") != Some(&at.pocket_id.to_string())
                    || saved_proxies != answers.proxy.trusted_proxies,
                allowed: answers.proxy.trusted_proxies.clone(),
                at,
            }),
        voice_ip: answers
            .voice
            .public_ips
            .first()
            .filter(|_| answers.has_voice())
            .cloned(),
        warnings,
    })
}

/// The names compose reads the administrator's own file by.
pub const OVERRIDES: [&str; 2] = ["compose.override.yaml", "compose.override.yml"];

/// Settings for a service that has another name now make a new, empty service, and compose
/// refuses the whole stack.
fn override_warnings(dir: &Path, a: &Answers) -> Result<Vec<String>> {
    let mut all = Vec::new();
    for file in OVERRIDES {
        let text = read(&dir.join(file))?.unwrap_or_default();
        for name in services(&text) {
            let new = if name == "harmony" || name == format!("{}-server", a.project) {
                Some(a.harmony_service())
            } else if name == "pocket-id" || name == format!("{}-pocket-id", a.project) {
                Some(a.pocket_id_service())
            } else {
                None
            };
            let gone = match (&*name, &new) {
                (_, Some(new)) => name != *new,
                ("caddy", _) => !a.proxy.is_caddy(),
                ("coturn", _) => !a.has_coturn(),
                _ => false,
            };
            if gone {
                all.push(format!(
                    "{file} has settings for {name}, and this stack has no service with that name \
                     any more, so it will not start. {}",
                    match new {
                        Some(new) => format!("Change the name to {new} there."),
                        None => "Remove them there.".to_owned(),
                    }
                ));
            }
        }
    }
    Ok(all)
}

/// The names under `services:` in a compose file.
pub(crate) fn services(text: &str) -> Vec<String> {
    let mut depth = None;
    text.lines()
        .skip_while(|l| l.trim_end() != "services:")
        .skip(1)
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .take_while(|l| l.starts_with([' ', '\t']))
        .filter_map(|l| {
            let indent = l.len() - l.trim_start().len();
            (indent == *depth.get_or_insert(indent)).then(|| {
                let name = l.trim().split(':').next().unwrap_or_default();
                name.trim_matches(['"', '\'']).to_owned()
            })
        })
        .collect()
}

/// An answers file replaces the saved answers completely, so what somebody once set with a flag
/// goes back without being mentioned in it.
fn back_to_default(saved: &Answers, new: &Answers) -> Vec<String> {
    let (saved, new, default) = (saved.by_name(), new.by_name(), Answers::default().by_name());
    saved
        .iter()
        .filter(|(name, was)| {
            new.get(*name) == default.get(*name) && default.get(*name).is_some_and(|d| d != *was)
        })
        .map(|(name, was)| {
            format!(
                "{name} goes back to its default, {} (it was {was}).{}",
                default[name],
                if name == "allow_invite_signups" {
                    " Invite links can make accounts again."
                } else {
                    ""
                }
            )
        })
        .collect()
}

/// The folder's copy of the answers. It is there to be edited, so only its meaning counts.
fn answers_file(dir: &Path, answers: &Answers) -> Result<FileChange> {
    let text = answers.to_file();
    let kept = Answers {
        dir: None,
        ..answers.clone()
    };
    let action = match saved_answers(dir)? {
        None => Action::Create,
        Some(saved) if saved == kept => Action::Unchanged,
        Some(_) => Action::Update,
    };
    let old = read(&dir.join(answers::FILE))?;
    Ok(FileChange {
        path: answers::FILE,
        action,
        diff: old
            .as_deref()
            .map_or(String::new(), |old| diff(answers::FILE, old, &text)),
        before: old,
        own: Vec::new(),
        text,
        secret: false,
    })
}

/// Whether the folder exists. An error if it holds something that is not ours.
fn check_folder(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_error("open", dir, &e)),
    };
    let ours = dir.join(answers::FILE).exists()
        || [render::ENV, render::COMPOSE]
            .iter()
            .any(|f| fs::read_to_string(dir.join(f)).is_ok_and(|t| managed::is_ours(&t)));
    // A first run that was interrupted leaves only this.
    let unfinished =
        |e: &fs::DirEntry| e.file_name().to_string_lossy().ends_with(apply::UNFINISHED);
    if !ours && entries.flatten().any(|e| !unfinished(&e)) {
        return Err(Error(format!(
            "{} is not empty, and harmony-deploy did not make it. Nothing was changed.\n\
             Choose another folder with --dir, or empty this one yourself.",
            dir.display()
        )));
    }
    Ok(true)
}

/// Refuses what would break an existing server. It looks at the generated files, not at the
/// saved answers: those may be edited.
fn refuse_new_identity(
    a: &Answers,
    env: &BTreeMap<String, String>,
    compose: &str,
    allow: Allow,
) -> Result<()> {
    let differs = |key: &str, new: &str| {
        env.get(key)
            .filter(|old| !old.is_empty() && *old != new)
            .cloned()
    };
    if !allow.change_domain {
        if let Some(old) = differs("HARMONY_DOMAIN", &a.domain) {
            return Err(Error(format!(
                "This server is {old}, and the answers now say {}. Nothing was changed.\n\
                 The domain is part of everybody's address. With another one, all accounts on \
                 this server become strangers to the people and servers that know them, and every \
                 passkey stops working.\n\
                 To keep the server, set the domain back to {old}. A second server needs \
                 another folder (--dir), other ports and another voice.subnet.\n\
                 If you really want this, run again with --change-domain.",
                a.domain
            )));
        }
        if let Some(old) = differs("AUTH_HOST", &a.auth_host()) {
            return Err(Error(format!(
                "Sign-in runs on {old}, and the answers now say {}. Nothing was changed.\n\
                 Every passkey is bound to that name, so nobody could sign in any more.\n\
                 To keep it, set auth_host = \"{old}\".\n\
                 If you really want this, run again with --change-domain.",
                a.auth_host()
            )));
        }
    }

    if let Some(old) = project_of(compose).filter(|old| *old != a.project) {
        return Err(Error(format!(
            "This stack is called {old}, and the answers now say {}. Nothing was changed.\n\
             Compose would start a second stack next to the old one.\n\
             Set the project back to {old}.",
            a.project
        )));
    }
    let old_storage = if compose.contains("/data/postgres") {
        Some(Storage::Bind)
    } else if compose.contains("postgres-data:/var/lib/postgresql/data") {
        Some(Storage::Volumes)
    } else {
        None
    };
    if old_storage.is_some_and(|old| old != a.storage) {
        return Err(Error(
            "The answers now ask for another storage than this stack uses. Nothing was changed.\n\
             The server would start with an empty database; harmony-deploy does not move data.\n\
             Set storage back to what it was."
                .into(),
        ));
    }
    Ok(())
}

/// The data folders are made before `compose.yaml`, so one that is missing now was there: a disk
/// that is not mounted, or an incomplete backup.
fn refuse_missing_data(dir: &Path, a: &Answers, compose: &str) -> Result<()> {
    if a.storage != Storage::Bind || !managed::is_ours(compose) {
        return Ok(());
    }
    let missing: Vec<_> = render::SERVER_DATA
        .into_iter()
        .filter(|d| !dir.join(d).exists())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error(format!(
        "The data of this server is missing in {}: {}. Nothing was changed.\n\
         A new, empty folder would make it another server. Is a disk not mounted? If not, put the \
         folder back from your backup and run again.",
        dir.display(),
        missing.join(", ")
    )))
}

/// The file's text, or `None` if there is no such file.
pub(crate) fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(Error(format!(
            "You may not read {}. Run harmony-deploy as the owner of that file, or with sudo.",
            path.display()
        ))),
        Err(e) => Err(io_error("read", path, &e)),
    }
}

/// Whether the folder has something in it. PostgreSQL's belongs to its own user: a folder we
/// may not read counts as used.
fn has_content(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != ErrorKind::NotFound,
    }
}

/// Whether a variable in `.env` is one of ours, and not the administrator's own.
pub(crate) fn is_ours(key: &str) -> bool {
    render::SETTINGS.contains(&key) || secrets::ALL.iter().any(|k| k.key == key)
}

/// The difference, without secrets and without the hash in the header.
fn diff(path: &str, old: &str, new: &str) -> String {
    let show = |text: &str| {
        if path == render::ENV {
            let harmless = |k: &str| render::SETTINGS.contains(&k) || k == render::STACK_DIR;
            // Our comments are in the part of the new version before the administrator's lines.
            let generated = new.split(env_file::OWN).next().unwrap_or_default();
            env_file::redact(&without_hash(text), harmless, generated)
        } else {
            secrets::redact(&without_hash(text), new)
        }
    };
    TextDiff::from_lines(&show(old), &show(new))
        .unified_diff()
        .context_radius(2)
        .to_string()
}

fn without_hash(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with(managed::MARK))
        .fold(String::new(), |s, l| s + l + "\n")
}

fn ports(a: &Answers) -> Vec<Port> {
    let mut all = a.proxy.public_ports();
    let mut add = |number, protocol, purpose| {
        all.push(Port {
            number,
            protocol,
            purpose,
        });
    };
    if a.has_voice() {
        add(a.voice.sfu_port, "udp", "voice and video");
        add(a.voice.sfu_port, "tcp", "voice and video without UDP");
    }
    if a.has_coturn() {
        add(
            a.voice.turn_port,
            "udp",
            "TURN: voice through strict firewalls",
        );
        add(a.voice.turn_port, "tcp", "TURN");
    }
    if a.has_turns() {
        add(a.voice.turns_port, "tcp", "TURN over TLS");
    }
    all
}

fn dns(a: &Answers) -> Vec<DnsRecord> {
    let here = "<public address of this machine>".to_owned();
    let machine = a
        .voice
        .public_ips
        .first()
        .filter(|_| a.has_voice())
        .map_or(here.clone(), |ip| match ip.parse::<Ipv4Addr>() {
            Ok(_) => ip.clone(),
            Err(_) => format!("the same address as {ip}"),
        });
    let web = match a.proxy.kind {
        Kind::Remote => "<public address of your proxy>".to_owned(),
        Kind::Tunnel => "<your tunnel, as its provider says>".to_owned(),
        _ => machine.clone(),
    };
    let mut names = vec![a.web_host().to_owned()];
    if a.has_web_host() {
        names.push(a.domain.clone());
    }
    names.push(a.auth_host());
    let mut all: Vec<_> = names
        .iter()
        .map(|name| DnsRecord {
            name: name.clone(),
            value: web.clone(),
        })
        .collect();
    if a.has_coturn() && !names.contains(&a.turn_host()) {
        all.push(DnsRecord {
            name: a.turn_host(),
            value: machine,
        });
    }
    // The name that follows the address by itself has its record already.
    all.retain(|r| r.value != format!("the same address as {}", r.name));
    all
}

/// What is different with the chosen proxy.
fn proxy_warnings(a: &Answers) -> Vec<String> {
    let mut all = Vec::new();
    let proxy = &a.proxy;
    if a.has_web_host() {
        all.push(format!(
            "People have addresses at {}, and the server runs on {}. So https://{}{} must be \
             passed on to Harmony, also when another machine has that site.",
            a.domain,
            a.web_host(),
            a.domain,
            snippets::DISCOVERY
        ));
    }
    if a.has_coturn() && !a.has_turns() && !proxy.is_caddy() {
        all.push(
            "No TURN over TLS, because this stack has no certificate: people behind the strictest \
             firewalls have no voice. If your proxy or certbot keeps a certificate for the TURN \
             name in files, give them with --turn-certificate and --turn-key."
                .into(),
        );
    }
    if matches!(proxy.kind, Kind::Remote | Kind::Tunnel)
        && a.has_coturn()
        && [&*a.domain, a.web_host(), &a.auth_host()].contains(&&*a.turn_host())
    {
        all.push(format!(
            "{} leads to your proxy and not to this machine, so TURN cannot work there. Give \
             another name with --turn-host.",
            a.turn_host()
        ));
    }
    match proxy.kind {
        Kind::Remote => {
            all.push(
                "Between your proxy and this machine the traffic is not encrypted. Use your own \
                 network or a VPN such as WireGuard, never the open internet."
                    .into(),
            );
            let public = |p: &&String| {
                let ip = p.split('/').next().unwrap_or_default().parse();
                ip.is_ok_and(|ip| !net::is_private(ip))
            };
            if let Some(p) = proxy.trusted_proxies.iter().find(public) {
                all.push(format!(
                    "{p} is a public address. Harmony believes only a proxy with a private one, \
                     so all people look like one visitor and share the limits against abuse. \
                     Connect the two machines with a VPN and give the addresses in it."
                ));
            }
        }
        Kind::Tunnel if a.has_voice() => {
            all.push(format!(
                "A tunnel carries only the web, not voice. Voice goes straight to this machine, so \
                 the ports below must be open here{}. If you cannot open ports, use --voice off.",
                if a.has_coturn() {
                    format!(
                        ", and {} must point to this machine itself (in Cloudflare: \"DNS only\", \
                         the grey cloud)",
                        a.turn_host()
                    )
                } else {
                    String::new()
                }
            ));
        }
        _ => {}
    }
    all
}

fn warnings(a: &Answers) -> Vec<String> {
    let mut all = Vec::new();
    if a.proxy.is_caddy()
        && let [(_, http), (_, https)] = a.proxy.host_ports()[..]
        && (http, https) != (80, 443)
    {
        all.push(format!(
            "People always use ports 80 and 443. Forward 80 to {http} and 443 to {https} in your \
             router or firewall."
        ));
    }
    all.extend(proxy_warnings(a));
    if a.image_moves() {
        all.push(format!(
            "{} is a moving tag: it can become a newer server that changes the database, and \
             then there is no way back. Give a version or a digest (--image name@sha256:...), and \
             make a backup before you change it.",
            a.image
        ));
    }
    if a.has_voice() {
        for ip in a
            .voice
            .public_ips
            .iter()
            .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
        {
            if net::is_cgnat(ip) {
                all.push(format!(
                    "{ip} is shared by several customers of your provider (CGNAT). People outside \
                     cannot reach this machine; ask the provider for an address of your own."
                ));
            } else if !net::is_public(ip) {
                all.push(format!(
                    "{ip} is not a public address. Voice will only work in your own network."
                ));
            }
        }
    }
    all
}
