// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Nginx Proxy Manager through its API: what is there is read, compared with the hosts of
//! [`crate::snippets::npm_hosts`], and made or changed. Nothing is ever deleted, and a host that
//! is not ours is not touched. The sign-in is only held in memory, and no error repeats it.

use std::fmt::Write as _;
use std::net::{IpAddr, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::doctor::http::{Client, seconds};
use crate::doctor::sources::{Failure, Http, Request, Response};
use crate::net;
use crate::snippets::{DISCOVERY, NpmHost, NpmTo};
use crate::{Error, Result};

/// The key in a host's `meta` that says we made it. The web page of Nginx Proxy Manager sends
/// `meta` back as it got it, so the mark stays when somebody edits the host there. One word:
/// the page turns other keys into camelCase and back.
pub const MARK: &str = "harmonydeploy";

pub const TERMS: &str = "https://letsencrypt.org/repository/";

/// The port of its web page and API.
const PORT: u16 = 81;
/// For one question. Saving a host reloads nginx.
const PATIENCE: Duration = Duration::from_secs(60);
/// Let's Encrypt looks at the name first, which takes minutes when it does not work.
const CERTIFICATE_PATIENCE: Duration = Duration::from_secs(300);
/// The list of certificates has the uploaded ones in full.
const LIMIT: usize = 8 * 1024 * 1024;

/// Where Nginx Proxy Manager is.
#[derive(Clone, Debug)]
pub struct Address {
    https: bool,
    /// Without brackets.
    host: String,
    port: u16,
    /// What comes before `/api`, without a slash at the end.
    path: String,
    to: Vec<std::net::SocketAddr>,
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.https { "https" } else { "http" };
        write!(
            f,
            "{scheme}://{}:{}{}",
            self.bracketed(),
            self.port,
            self.path
        )
    }
}

impl Address {
    /// `192.168.1.2`, `localhost:81` or `https://npm.example.org`. Without `http://` or
    /// `https://` it is HTTP, at port 81 unless one is given.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        // What was typed is not repeated: it may have a password in it.
        let bad = |why: &str| Error(format!("The address of Nginx Proxy Manager {why}."));
        let (https, rest, given) = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (false, rest, true),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (true, rest, true),
            Some(_) => return Err(bad("must begin with http:// or https://")),
            None => (false, text, false),
        };
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err(bad("must not have a sign-in in it"));
        }
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (host, after) = inner.split_once(']').ok_or_else(|| bad("lacks a ]"))?;
            (host, after.strip_prefix(':'))
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            }
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
        {
            return Err(bad("has no usable name"));
        }
        let port = match port {
            Some(p) => p
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| bad("has a port that is no number"))?,
            None if !given => PORT,
            None if https => 443,
            None => 80,
        };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix("/api").unwrap_or(path);
        if path
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "?#".contains(c))
        {
            return Err(bad("must end after its name, port or folder"));
        }
        let to = (host, port)
            .to_socket_addrs()
            .map_err(|e| Error(format!("{host} has no address here: {e}")))?
            .collect();
        Ok(Self {
            https,
            host: host.to_owned(),
            port,
            path: path.to_owned(),
            to,
        })
    }

    fn bracketed(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// HTTP to an address that is not this machine's or a private network's: whoever is on the
    /// way reads the password.
    pub fn is_plain_over_internet(&self) -> bool {
        !self.https
            && !self
                .to
                .iter()
                .all(|a| net::is_private(a.ip().to_canonical()) || is_link_local(a.ip()))
    }
}

fn is_link_local(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(ip) if ip.is_link_local())
}

/// A signed-in connection to the API.
pub struct Api {
    address: Address,
    http: Client,
    slow: Client,
    token: Option<String>,
    /// What no message may repeat.
    secrets: Vec<String>,
}

/// Why a question got no usable answer.
#[derive(Debug)]
struct No {
    /// Nginx Proxy Manager answered, and said no. Else it is not known what happened.
    said: bool,
    why: String,
}

impl Api {
    pub fn new(address: Address) -> Result<Self> {
        let client =
            |patience| Ok::<_, Error>(Client::new(None, Vec::new())?.patient(patience, LIMIT));
        Ok(Self {
            address,
            http: client(PATIENCE)?,
            slow: client(CERTIFICATE_PATIENCE)?,
            token: None,
            secrets: Vec::new(),
        })
    }

    /// `code` asks for the second factor, and is only called when the account has one.
    pub fn sign_in(
        &mut self,
        email: &str,
        password: &str,
        code: &mut dyn FnMut() -> Result<String>,
    ) -> Result<()> {
        self.secrets = vec![email.to_owned(), password.to_owned()];
        let failed = |no: No| Error(format!("Could not sign in to {}: {}", self.address, no.why));
        let mut answer = self
            .call(
                "POST",
                "tokens",
                Some(json!({"identity": email, "secret": password})),
            )
            .map_err(failed)?;
        if answer["requires_2fa"] == true {
            let code = code()?.trim().to_owned();
            self.secrets.push(code.clone());
            let challenge = text(&answer["challenge_token"]);
            self.secrets.push(challenge.clone());
            answer = self
                .call(
                    "POST",
                    "tokens/2fa",
                    Some(json!({"challenge_token": challenge, "code": code})),
                )
                .map_err(|no| {
                    Error(format!("Could not sign in to {}: {}", self.address, no.why))
                })?;
        }
        let token = text(&answer["token"]);
        if token.is_empty() || token.contains(char::is_whitespace) {
            return Err(Error(format!(
                "{} did not let us in. Is it Nginx Proxy Manager?",
                self.address
            )));
        }
        self.secrets.push(token.clone());
        self.token = Some(token);
        Ok(())
    }

    /// The email of the account: Let's Encrypt gets it.
    pub fn email(&self) -> Result<String> {
        Ok(text(&self.get("users/me")?["email"]))
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.call("GET", path, None)
            .map_err(|no| Error(format!("Could not read {path}: {}", no.why)))
    }

    fn list(&self, path: &str) -> Result<Vec<Value>> {
        match self.get(path)? {
            Value::Array(all) => Ok(all),
            _ => Err(Error(format!("Nginx Proxy Manager gave no list of {path}"))),
        }
    }

    fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> std::result::Result<Value, No> {
        let a = &self.address;
        let mut headers = vec![("Content-Type", "application/json".to_owned())];
        if let Some(token) = &self.token {
            headers.push(("Authorization", format!("Bearer {token}")));
        }
        let request = Request {
            https: a.https,
            // It is also the Host header, which needs the brackets; TLS needs the name without.
            host: if a.https {
                a.host.clone()
            } else {
                format!("{}:{}", a.bracketed(), a.port)
            },
            to: a.to.clone(),
            method,
            path: format!("{}/api/{path}", a.path),
            headers,
            body: body.map(|b| b.to_string()).unwrap_or_default(),
        };
        let slow = method == "POST" && path == "nginx/certificates";
        let client = if slow { &self.slow } else { &self.http };
        let lost = |why: String| No {
            said: false,
            why: self.hide(&why),
        };
        let response = client.request(&request).map_err(|f| {
            lost(match f {
                Failure::Connect(e) => format!("nobody answers ({e})"),
                Failure::Certificate(_, e) => {
                    format!("its HTTPS certificate is not accepted: {e}")
                }
                Failure::Other(e) => format!("the connection broke off ({e})"),
            })
        })?;
        let value = serde_json::from_str::<Value>(&response.body);
        match response.status {
            200..300 => value.map_err(|_| lost("the answer was cut off or is no JSON".into())),
            300..400 => Err(No {
                said: true,
                why: self.hide(&format!(
                    "it answers with a redirect to {}, which is not followed with a password. \
                     Give that address itself, if it is the right one",
                    response.header("location").unwrap_or("another address")
                )),
            }),
            _ => Err(No {
                said: true,
                why: self.hide(&said(&response, value.ok())),
            }),
        }
    }

    /// Takes the sign-in out of a text that goes to the screen.
    fn hide(&self, text: &str) -> String {
        let mut text: String = text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        for secret in self.secrets.iter().filter(|s| s.len() >= 4) {
            text = text.replace(secret, "***");
        }
        text
    }
}

/// What Nginx Proxy Manager says is wrong. For a certificate the message is "Internal Error",
/// and what certbot wrote is in the trace.
fn said(response: &Response, value: Option<Value>) -> String {
    let value = value.unwrap_or(Value::Null);
    let message = text(&value["error"]["message"]);
    let trace: Vec<_> = value["debug"]["stack"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|l| !l.trim_start().starts_with("at ") && !l.trim().is_empty())
        .map(|l| l.trim_start_matches("CommandError: "))
        .collect();
    if message == "Internal Error" && !trace.is_empty() {
        trace[..trace.len().min(12)].join("\n")
    } else if message.is_empty() {
        format!("it answers with status {}", response.status)
    } else {
        message
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

/// Older versions answer 0 and 1.
fn yes(v: &Value) -> bool {
    v.as_bool()
        .unwrap_or_else(|| v.as_i64().is_some_and(|n| n != 0))
}

fn number(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Proxy,
    Redirection,
    Dead,
}

impl Sort {
    fn path(self) -> &'static str {
        match self {
            Self::Proxy => "nginx/proxy-hosts",
            Self::Redirection => "nginx/redirection-hosts",
            Self::Dead => "nginx/dead-hosts",
        }
    }

    fn of(host: &NpmHost) -> Self {
        match host.to {
            NpmTo::Forward { .. } => Self::Proxy,
            NpmTo::Redirect { .. } => Self::Redirection,
        }
    }
}

/// The fields that we have a say in, as the API takes them.
fn fields(host: &NpmHost) -> Map<String, Value> {
    let mut all = match &host.to {
        NpmTo::Forward {
            scheme,
            host: to,
            port,
        } => json!({
            "forward_scheme": scheme,
            "forward_host": to,
            "forward_port": port,
            "allow_websocket_upgrade": host.websockets,
            "caching_enabled": host.cache,
        }),
        NpmTo::Redirect {
            scheme,
            domain,
            code,
            preserve_path,
        } => json!({
            "forward_scheme": scheme,
            "forward_domain_name": domain,
            "forward_http_code": code,
            "preserve_path": preserve_path,
        }),
    };
    let both = json!({
        "block_exploits": host.block_exploits,
        "ssl_forced": host.force_ssl,
        "http2_support": host.http2,
        "advanced_config": host.advanced,
    });
    let all = all.as_object_mut().map(std::mem::take).unwrap_or_default();
    all.into_iter()
        .chain(both.as_object().cloned().unwrap_or_default())
        .collect()
}

/// The words of the web page for a field.
fn word(field: &str) -> &'static str {
    match field {
        "forward_scheme" => "scheme",
        "forward_host" => "forward host",
        "forward_port" => "forward port",
        "forward_domain_name" => "forward domain",
        "forward_http_code" => "HTTP code",
        "preserve_path" => "Preserve Path",
        "allow_websocket_upgrade" => "Websockets Support",
        "caching_enabled" => "Cache Assets",
        "block_exploits" => "Block Common Exploits",
        "ssl_forced" => "Force SSL",
        "http2_support" => "HTTP/2 Support",
        "advanced_config" => "Advanced text",
        _ => "certificate",
    }
}

/// What of `there` is not as `host` needs it.
fn differences(host: &NpmHost, there: &Value) -> Vec<&'static str> {
    let same = |key: &str, wanted: &Value| {
        let is = &there[key];
        match wanted {
            Value::Bool(b) => yes(is) == *b,
            Value::Number(_) => number(is) == number(wanted),
            _ if key == "advanced_config" => tidy(&text(is)) == tidy(&host.advanced),
            _ => is == wanted,
        }
    };
    let mut all: Vec<_> = fields(host)
        .iter()
        .filter(|(key, wanted)| !same(key, wanted))
        .map(|(key, _)| word(key))
        .collect();
    if host.force_ssl && number(&there["certificate_id"]) == 0 {
        all.push("certificate");
    }
    all
}

/// The text without what nginx does not read. What is pasted from the file has its first lines
/// about harmony-deploy; what we send does not.
fn tidy(text: &str) -> String {
    let lines = text.lines().map(str::trim_end);
    let read = lines.filter(|l| !l.is_empty() && !l.trim_start().starts_with('#'));
    read.collect::<Vec<_>>().join("\n")
}

/// What a host of somebody else is, in a few words.
fn describe(sort: Sort, host: &Value) -> String {
    match sort {
        Sort::Proxy => format!(
            "a proxy host to {}://{}:{}",
            text(&host["forward_scheme"]),
            text(&host["forward_host"]),
            number(&host["forward_port"])
        ),
        Sort::Redirection => format!("a redirection to {}", text(&host["forward_domain_name"])),
        Sort::Dead => "a 404 host".into(),
    }
}

/// Whether a certificate is for `name`, and until when it is good, when it still is.
fn fits(certificate: &Value, name: &str, now: u64) -> Option<(bool, u64)> {
    let until = expires(&text(&certificate["expires_on"]))?;
    if until <= now {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let wildcard = name.split_once('.').map(|(_, rest)| format!("*.{rest}"));
    let names = certificate["domain_names"].as_array()?;
    let has = |wanted: &str| {
        names
            .iter()
            .filter_map(Value::as_str)
            .any(|n| n.eq_ignore_ascii_case(wanted))
    };
    if has(&name) {
        Some((true, until))
    } else {
        wildcard.filter(|w| has(w)).map(|_| (false, until))
    }
}

/// `2026-03-04 05:06:07`, also with a `T`.
fn expires(text: &str) -> Option<u64> {
    let mut parts = text
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse::<u64>().ok());
    let mut next = || parts.next().flatten();
    let (year, month, day) = (next()?, next()?, next()?);
    let (hour, minute, second) = (
        next().unwrap_or(0),
        next().unwrap_or(0),
        next().unwrap_or(0),
    );
    (year >= 1970 && (1..=12).contains(&month))
        .then(|| seconds(year, month, day, hour, minute, second))
}

#[derive(Debug)]
enum Do {
    Make,
    /// The one with this number, for these reasons.
    Change {
        id: u64,
        what: String,
        meta: Value,
    },
    Keep(String),
    NotOurs(String),
}

#[derive(Debug)]
struct Item {
    host: NpmHost,
    sort: Sort,
    action: Do,
    /// The certificate to set: a number of one that is there, or none yet when `request`.
    certificate: Option<u64>,
    request: bool,
    /// What is wrong that writing does not put right.
    warning: Option<String>,
}

/// What would be done.
#[derive(Debug)]
pub struct Plan {
    items: Vec<Item>,
    email: String,
}

/// Reads what is there and compares it with `hosts`. Writes nothing.
pub fn plan(api: &Api, hosts: &[NpmHost]) -> Result<Plan> {
    let certificates = api.list("nginx/certificates")?;
    let mut there = Vec::new();
    for sort in [Sort::Proxy, Sort::Redirection, Sort::Dead] {
        there.extend(api.list(sort.path())?.into_iter().map(|h| (sort, h)));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let exists = |id: u64| certificates.iter().any(|c| number(&c["id"]) == id);
    let usable = |name: &str| {
        certificates
            .iter()
            .filter_map(|c| fits(c, name, now).map(|good| (good, number(&c["id"]))))
            .max()
            .map(|(_, id)| id)
    };
    let items = hosts
        .iter()
        .map(|host| {
            let claims = there.iter().find(|(_, h)| {
                h["domain_names"].as_array().is_some_and(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|n| n.eq_ignore_ascii_case(&host.name))
                })
            });
            let sort = Sort::of(host);
            let mut warning = None;
            let (action, certificate) = match claims {
                None => (Do::Make, usable(&host.name)),
                Some((is, h)) => {
                    let differs = differences(host, h);
                    let marked = h["meta"].get(MARK).is_some();
                    let exact = *is == sort
                        && differs.is_empty()
                        && h["domain_names"].as_array().is_some_and(|n| n.len() == 1)
                        && number(&h["access_list_id"]) == 0
                        && h["locations"].as_array().is_none_or(Vec::is_empty);
                    let has_certificate =
                        number(&h["certificate_id"]) != 0 && exists(number(&h["certificate_id"]));
                    let offline = h["meta"]["nginx_online"] == false;
                    if matches!(h.get("enabled"), Some(v) if !yes(v)) && (marked || exact) {
                        warning = Some("it is switched off. Switch it on in its web page".into());
                        (Do::Keep("switched off".into()), None)
                    } else if marked && *is == sort {
                        let mut what = differs.clone();
                        if !has_certificate && host.force_ssl && !what.contains(&"certificate") {
                            what.push("certificate");
                        }
                        if offline {
                            what.push("NPM says it is offline");
                        }
                        if what.is_empty() {
                            (Do::Keep("as it should be".into()), None)
                        } else {
                            let certificate = if has_certificate {
                                None
                            } else {
                                usable(&host.name)
                            };
                            let change = Do::Change {
                                id: number(&h["id"]),
                                what: what.join(", "),
                                meta: h["meta"].clone(),
                            };
                            (change, certificate)
                        }
                    } else if exact {
                        if offline {
                            warning = Some(format!(
                                "NPM says it is offline: {}",
                                text(&h["meta"]["nginx_err"])
                            ));
                        }
                        (Do::Keep("as it should be".into()), None)
                    } else if sort == Sort::Redirection
                        && *is != Sort::Dead
                        && text(&h["advanced_config"]).contains(DISCOVERY)
                    {
                        let keep = format!("has a rule for {DISCOVERY} already");
                        (Do::Keep(keep), None)
                    } else {
                        let mut what = describe(*is, h);
                        if *is == sort && !differs.is_empty() {
                            let _ = write!(what, "; not as needed: {}", differs.join(", "));
                        }
                        (Do::NotOurs(what), None)
                    }
                }
            };
            let needs = host.force_ssl
                && certificate.is_none()
                && match &action {
                    Do::Make => true,
                    Do::Change { what, .. } => what.contains("certificate"),
                    Do::Keep(_) | Do::NotOurs(_) => false,
                };
            Item {
                host: host.clone(),
                sort,
                action,
                certificate,
                request: needs,
                warning,
            }
        })
        .collect();
    let mut plan = Plan {
        items,
        email: String::new(),
    };
    if plan.items.iter().any(|i| i.request) {
        plan.email = api.email()?;
    }
    Ok(plan)
}

fn destination(host: &NpmHost) -> String {
    match &host.to {
        NpmTo::Forward { scheme, host, port } => format!("-> {scheme}://{host}:{port}"),
        NpmTo::Redirect { domain, .. } => format!("-> redirection to {domain}"),
    }
}

impl Plan {
    pub fn has_changes(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.action, Do::Make | Do::Change { .. }))
    }

    /// One line per name.
    pub fn text(&self) -> String {
        let width = self.items.iter().map(|i| i.host.name.len()).max();
        let width = width.unwrap_or_default();
        let mut s = String::new();
        for i in &self.items {
            let what = match &i.action {
                Do::Make => format!("made new    {}", destination(&i.host)),
                Do::Change { what, .. } => format!("changed     {what}"),
                Do::Keep(why) => format!("left alone  {why}"),
                Do::NotOurs(what) => format!("not ours    left alone: {what}"),
            };
            let _ = writeln!(s, "  {:width$}  {what}", i.host.name);
        }
        let requests: Vec<_> = self
            .items
            .iter()
            .filter(|i| i.request)
            .map(|i| &*i.host.name)
            .collect();
        if !requests.is_empty() {
            let _ = writeln!(
                s,
                "A Let's Encrypt certificate is asked for {}, as {}. A yes accepts its terms: \
                 {TERMS}",
                requests.join(", "),
                self.email
            );
        }
        s
    }

    /// The printed steps for the names that are not ours.
    fn steps_for_the_others(&self) -> String {
        self.items
            .iter()
            .filter(|i| matches!(i.action, Do::NotOurs(_)))
            .map(|i| format!("\n{}\n", i.host.steps()))
            .collect()
    }
}

/// What came of it.
#[derive(Debug, Default)]
pub struct Outcome {
    /// What was done, a line each.
    pub done: String,
    /// What is not as it should be, and how to go on. Empty when all is well.
    pub left: String,
}

/// Does what `plan` says: the certificates first, then the hosts. `stop` is asked between two
/// writes. A name whose certificate fails gets no host: a sign-in without HTTPS is worse than
/// none.
pub fn apply(api: &Api, plan: &Plan, stop: &dyn Fn() -> bool, say: &dyn Fn(&str)) -> Outcome {
    let mut out = Outcome::default();
    let mut certificates: Vec<Option<u64>> = plan.items.iter().map(|i| i.certificate).collect();
    let mut failed = vec![false; plan.items.len()];
    // Once an answer is lost it is not known what was done, so nothing more is.
    let mut lost = false;
    let mut certificate_failed = false;
    for (n, i) in plan.items.iter().enumerate().filter(|(_, i)| i.request) {
        if lost || stop() {
            break;
        }
        say(&format!("Asking for a certificate for {} ...", i.host.name));
        let body = json!({
            "provider": "letsencrypt",
            "domain_names": [i.host.name],
            "meta": {"dns_challenge": false},
        });
        match api.call("POST", "nginx/certificates", Some(body)) {
            Ok(made) if number(&made["id"]) != 0 => certificates[n] = Some(number(&made["id"])),
            answer => {
                let (said, why) = match answer {
                    Err(no) => (no.said, no.why),
                    Ok(_) => (false, "the answer names no certificate".into()),
                };
                lost |= !said;
                certificate_failed = true;
                failed[n] = true;
                let _ = writeln!(
                    out.left,
                    "{}: no certificate, so nothing was made for it. {why}",
                    i.host.name
                );
            }
        }
    }
    for (n, i) in plan.items.iter().enumerate() {
        let name = &i.host.name;
        if let Some(warning) = &i.warning {
            let _ = writeln!(out.left, "{name}: {warning}");
        }
        if failed[n] || lost || stop() || (i.request && certificates[n].is_none()) {
            continue;
        }
        let mut body = fields(&i.host);
        if let Some(id) = certificates[n] {
            body.insert("certificate_id".into(), json!(id));
        }
        let (method, path, done) = match &i.action {
            Do::Keep(_) | Do::NotOurs(_) => continue,
            Do::Make => {
                body.insert("domain_names".into(), json!([name]));
                body.insert("meta".into(), json!({ MARK: "1" }));
                if i.sort == Sort::Proxy {
                    body.insert("access_list_id".into(), json!(0));
                    body.insert("locations".into(), json!([]));
                }
                ("POST", i.sort.path().to_owned(), "made")
            }
            Do::Change { id, meta, .. } => {
                let mut meta = meta.as_object().cloned().unwrap_or_default();
                meta.insert(MARK.into(), json!("1"));
                body.insert("meta".into(), Value::Object(meta));
                ("PUT", format!("{}/{id}", i.sort.path()), "changed")
            }
        };
        let answer = api
            .call(method, &path, Some(Value::Object(body)))
            .and_then(|made| {
                let id = number(&made["id"]);
                api.call("GET", &format!("{}/{id}", i.sort.path()), None)
            });
        match answer {
            Ok(host) if host["meta"]["nginx_online"] == false => {
                let _ = writeln!(
                    out.left,
                    "{name}: {done}, but nginx does not take it:\n{}",
                    api.hide(&text(&host["meta"]["nginx_err"]))
                );
            }
            Ok(_) => {
                let _ = writeln!(out.done, "{name}: {done}");
            }
            Err(no) => {
                lost |= !no.said;
                let _ = writeln!(out.left, "{name}: not {done}. {}", no.why);
            }
        }
    }
    if certificate_failed {
        out.left += "For a certificate, the name must point to Nginx Proxy Manager in public DNS, \
                     and port 80 must reach it from the internet. Then run this again. Or add a \
                     certificate for the name in its web page (SSL Certificates) and run this \
                     again: it is used.\n";
    } else if lost || stop() {
        out.left += "Not all was done. What is there is kept: run this again to finish.\n";
    } else if !out.left.is_empty() {
        out.left += "When that is put right, run this again.\n";
    }
    let steps = plan.steps_for_the_others();
    if !steps.is_empty() {
        let _ = write!(
            out.left,
            "What is not ours is not touched. To do it by hand, in the web page of Nginx Proxy \
             Manager:\n{steps}"
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_certificate_fits() {
        let c = json!({"domain_names": ["*.example.org"], "expires_on": "2030-01-02 03:04:05"});
        assert!(fits(&c, "chat.Example.org", 0).is_some_and(|(exact, _)| !exact));
        assert!(fits(&c, "example.org", 0).is_none());
        assert!(fits(&c, "a.b.example.org", 0).is_none());
        assert!(fits(&c, "chat.example.org", u64::MAX).is_none());
        assert_eq!(expires("1970-01-02T00:00:01.000Z"), Some(86_401));
        assert_eq!(expires(""), None);
    }
}
