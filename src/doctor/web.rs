// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The web side, asked through the public names.
//!
//! Many routers cannot send a machine's own connection to their public address back to it. So
//! with the bundled Caddy, what cannot be reached that way is asked on this machine instead,
//! and the result says so.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde_json::Value;

use super::sources::{Failure, Protocol, Request, Response};
use super::{Asked, Check, Look, left, overdue};
use crate::proxy::Kind;

const GATEWAY: &str = "/.p2/core/v1/gateway";
const DISCOVERY: &str = "/.well-known/polyproto-core";
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const PHONE: &str = "Check from a phone on mobile data: open";

struct Answer {
    result: Result<Response, Failure>,
    /// Asked on this machine, not through the public address.
    local: bool,
}

impl Answer {
    fn note(&self) -> &'static str {
        if self.local {
            " (Checked on this machine: from here the public address does not lead here.)"
        } else {
            ""
        }
    }
}

/// `None` when the name has no address.
fn ask(
    look: &Look<'_>,
    https: bool,
    host: &str,
    method: &'static str,
    path: &str,
    headers: Vec<(&'static str, String)>,
    body: &str,
) -> Option<Answer> {
    let port = if https { 443 } else { 80 };
    let to: Vec<_> = look
        .lookup(host)
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    if to.is_empty() {
        return None;
    }
    let mut request = Request {
        https,
        host: host.to_owned(),
        to,
        method,
        path: path.to_owned(),
        headers,
        body: body.to_owned(),
    };
    let result = look.sources.http.request(&request);
    let proxy = &look.a.proxy;
    if let Err(failure) = &result
        && matches!(proxy.kind, Kind::Caddy | Kind::Host)
    {
        // The proxy is on this machine: it can be asked here. From inside, a router may not
        // send the public address back, or answer for it itself.
        let own = if https {
            proxy.https_port
        } else {
            proxy.http_port
        };
        request.to = vec![SocketAddr::new(HERE, own.unwrap_or(port))];
        let local = look.sources.http.request(&request);
        if local.is_ok() || (proxy.is_caddy() && matches!(failure, Failure::Connect(_))) {
            return Some(Answer {
                result: local,
                local: true,
            });
        }
    }
    Some(Answer {
        result,
        local: false,
    })
}

fn get(look: &Look<'_>, host: &str, path: &str) -> Option<Answer> {
    ask(look, true, host, "GET", path, Vec::new(), "")
}

/// The service that has to run for a check, if it does not.
fn stopped(look: &Look<'_>, needs: &[&str]) -> Option<&'static str> {
    [
        ("caddy", "Caddy"),
        ("pocket-id", "Pocket ID"),
        ("harmony", "Harmony"),
    ]
    .into_iter()
    .find(|(id, _)| needs.contains(id) && look.down.contains(*id))
    .map(|(_, name)| name)
}

fn waits(id: &str, service: &str) -> Check {
    Check::unknown(
        id,
        format!("This cannot be checked while {service} does not work (see Services)."),
        "Solve that first.",
    )
}

fn no_name(id: &str, name: &str) -> Check {
    Check::unknown(
        id,
        format!("This needs the name {name} in DNS (see Names)."),
        "Add the record first.",
    )
}

/// What to make of an answer that did not come.
fn silent(look: &Look<'_>, id: &str, url: &str, failure: &Failure) -> Check {
    match failure {
        Failure::Certificate(_) => Check::unknown(
            id,
            "This cannot be checked while the certificate is not accepted (see above).",
            "Solve that first.",
        ),
        Failure::Connect(e) if look.a.proxy.is_caddy() => Check::problem(
            id,
            format!("Nothing answers for {url}, not even on this machine ({e})."),
            format!("See whether Caddy runs: {} logs caddy", look.compose()),
        ),
        Failure::Connect(e) | Failure::Other(e) => Check::unknown(
            id,
            format!("{url} did not answer from here ({e})."),
            format!("{PHONE} {url}"),
        ),
    }
}

/// Harmony's own port, past the proxy.
fn harmony_here(look: &Look<'_>) -> Option<bool> {
    let publish = look.a.proxy.publish()?;
    let ip = publish.harmony.ip();
    let ip = if ip.is_unspecified() { HERE } else { ip };
    let request = Request {
        https: false,
        host: look.a.web_host().to_owned(),
        to: vec![SocketAddr::new(ip, publish.harmony.port())],
        method: "GET",
        path: "/readyz".to_owned(),
        headers: Vec::new(),
        body: String::new(),
    };
    let answer = look.sources.http.request(&request);
    Some(answer.is_ok_and(|r| r.status == 200))
}

pub(super) fn checks(look: &Look<'_>) -> Asked {
    let a = &look.a;
    let (web, auth) = (a.web_host(), a.auth_host());
    let (domain, auth) = (a.domain.as_str(), auth.as_str());
    let upgrade = vec![
        ("Connection", "Upgrade".to_owned()),
        ("Upgrade", "websocket".to_owned()),
        ("Sec-WebSocket-Version", "13".to_owned()),
        ("Sec-WebSocket-Key", "aGFybW9ueS1kb2N0b3IwMA==".to_owned()),
    ];
    let (ready, plain, discovery, signin, socket, setup) = std::thread::scope(|s| {
        let ready = s.spawn(|| get(look, web, "/readyz"));
        let plain = s.spawn(|| ask(look, false, web, "GET", "/", Vec::new(), ""));
        let discovery = s.spawn(|| get(look, domain, DISCOVERY));
        let signin = s.spawn(|| get(look, auth, "/.well-known/openid-configuration"));
        let socket = s.spawn(|| ask(look, true, web, "GET", GATEWAY, upgrade, ""));
        let setup = s.spawn(|| setup_paths(look, auth));
        (
            ready.join().ok().flatten(),
            plain.join().ok().flatten(),
            discovery.join().ok().flatten(),
            signin.join().ok().flatten(),
            socket.join().ok().flatten(),
            setup.join().unwrap_or_default(),
        )
    });
    let mut all = Asked::default();
    let answers = [(web, &ready), (domain, &discovery), (auth, &signin)];
    for (name, answer) in answers {
        if let Some(Answer {
            result: Ok(r),
            local: false,
        }) = answer
            && r.status == 200
        {
            all.reached.insert(name.to_owned());
        }
    }
    let checks = [
        (web, certificate(look, &answers)),
        (web, redirect(look, plain)),
        (web, readiness(look, ready)),
        (domain, discovery_check(look, discovery)),
        (auth, sign_in(look, signin)),
        (web, websocket(look, socket)),
        (auth, closed_setup(look, setup)),
    ];
    for (name, check) in checks {
        for id in [
            "web.certificate",
            "web.redirect",
            "web.ready",
            "web.discovery",
            "web.signin",
            "web.websocket",
            "web.setup",
        ] {
            if check.id == id {
                all.about.push((name.to_owned(), id));
            }
        }
        all.checks.push(check);
    }
    all.checks.push(published(look));
    all.checks.push(forwarded(look));
    all
}

fn certificate(look: &Look<'_>, answers: &[(&str, &Option<Answer>)]) -> Check {
    const ID: &str = "web.certificate";
    let fix = if look.a.proxy.is_caddy() {
        format!(
            "Caddy gets certificates by itself when ports 80 and 443 reach it and the names are \
             right. Its reason is in: {} logs caddy",
            look.compose()
        )
    } else {
        "Look at the certificates of your proxy or tunnel. From inside the proxy's network a \
         router may answer in its place: check from a phone on mobile data."
            .to_owned()
    };
    let now = look.sources.clock.now();
    // The one that ends first, or one that is overdue.
    let mut shortest: Option<(bool, u64, &str)> = None;
    let mut local = "";
    for (name, answer) in answers {
        let Some(answer) = answer else { continue };
        match &answer.result {
            Err(Failure::Certificate(why)) => {
                return Check::problem(
                    ID,
                    format!("The certificate of {name} is not accepted: {why}."),
                    fix,
                );
            }
            Ok(r) => {
                if let Some(validity) = r.validity {
                    let this = (overdue(validity, now), validity.1, *name);
                    if shortest.is_none_or(|(late, end, _)| (!this.0, this.1) < (!late, end)) {
                        shortest = Some(this);
                        local = answer.note();
                    }
                }
            }
            Err(_) => {}
        }
    }
    match shortest {
        None => Check::unknown(
            ID,
            "No certificate could be seen from here.",
            format!("{PHONE} https://{}", look.a.web_host()),
        ),
        Some((true, end, name)) => Check::problem(
            ID,
            format!(
                "The certificate of {name} ends in {}: it is not being renewed.{local}",
                left(end, now)
            ),
            fix,
        ),
        Some((false, end, _)) => Check::ok(
            ID,
            format!(
                "The certificates are valid for at least {} more.{local}",
                left(end, now)
            ),
        ),
    }
}

fn redirect(look: &Look<'_>, answer: Option<Answer>) -> Check {
    const ID: &str = "web.redirect";
    let web = look.a.web_host();
    let Some(answer) = answer else {
        return no_name(ID, web);
    };
    if let Some(service) = stopped(look, &["caddy"]) {
        return waits(ID, service);
    }
    match &answer.result {
        Ok(r)
            if (300..400).contains(&r.status)
                && r.header("location")
                    .is_some_and(|l| l.starts_with("https://")) =>
        {
            Check::ok(ID, format!("http leads to https.{}", answer.note()))
        }
        Ok(r) => Check::problem(
            ID,
            format!(
                "http://{web} answers {} and does not lead to https.",
                r.status
            ),
            "Make your proxy redirect http to https.",
        ),
        Err(_) => Check::unknown(
            ID,
            format!(
                "http://{web} did not answer from here. That is fine if port 80 is closed on \
                 purpose."
            ),
            format!("{PHONE} http://{web}"),
        ),
    }
}

fn readiness(look: &Look<'_>, answer: Option<Answer>) -> Check {
    const ID: &str = "web.ready";
    let web = look.a.web_host();
    let url = format!("https://{web}/readyz");
    let Some(answer) = answer else {
        return no_name(ID, web);
    };
    if let Some(service) = stopped(look, &["caddy", "harmony"]) {
        return waits(ID, service);
    }
    let hairpin = || {
        Check::unknown(
            ID,
            format!(
                "Harmony answers on this machine, but {url} cannot be reached from here. Many \
                 routers cannot send a machine back to itself, so this may be no fault."
            ),
            format!(
                "{PHONE} {url}. If it does not load, open ports 80 and 443 in the router and the \
                 firewall."
            ),
        )
    };
    match &answer.result {
        Ok(r) if r.status == 200 && answer.local => hairpin(),
        Ok(r) if r.status == 200 => Check::ok(ID, format!("{url} says that the server is ready.")),
        Ok(r) if matches!(r.status, 502 | 504) => Check::problem(
            ID,
            format!(
                "{url} answers {}: the proxy does not reach Harmony.",
                r.status
            ),
            "Look at the address your proxy passes this name to; proxy/ in the folder has it.",
        ),
        Ok(r) => Check::problem(
            ID,
            format!("{url} answers {} instead of 200.", r.status),
            format!(
                "Harmony's reason is in: {} logs {}. If it shows nothing, the name leads to \
                 something else.",
                look.compose(),
                look.a.harmony_service()
            ),
        ),
        Err(Failure::Certificate(_)) => {
            silent(look, ID, &url, &Failure::Certificate(String::new()))
        }
        Err(e) => match harmony_here(look) {
            Some(true) => hairpin(),
            Some(false) => Check::problem(
                ID,
                "Harmony does not answer, neither through the name nor on its port here.",
                format!("{} logs {}", look.compose(), look.a.harmony_service()),
            ),
            None => silent(look, ID, &url, e),
        },
    }
}

fn discovery_check(look: &Look<'_>, answer: Option<Answer>) -> Check {
    const ID: &str = "web.discovery";
    let domain = &look.a.domain;
    let url = format!("https://{domain}{DISCOVERY}");
    let Some(answer) = answer else {
        return no_name(ID, domain);
    };
    if let Some(service) = stopped(look, &["caddy", "harmony"]) {
        return waits(ID, service);
    }
    let r = match &answer.result {
        Ok(r) => r,
        Err(e) => return silent(look, ID, &url, e),
    };
    let fix = format!(
        "{domain} must pass {DISCOVERY} on to Harmony, unchanged. Other apps and servers find \
         yours that way."
    );
    if r.status != 200 {
        return Check::problem(ID, format!("{url} answers {}.", r.status), fix);
    }
    let want = format!("{}/.p2/core/", look.a.web_host());
    let document: Value = serde_json::from_str(&r.body).unwrap_or_default();
    match document["api"].as_str() {
        Some(api) if api == want => Check::ok(
            ID,
            format!("{domain} shows where the server is.{}", answer.note()),
        ),
        Some(api) => Check::problem(
            ID,
            format!("{url} says the server is at {api:?}, but it is at {want:?}."),
            fix,
        ),
        None => Check::problem(
            ID,
            format!("{url} does not give what Harmony gives there: something else answers."),
            fix,
        ),
    }
}

fn sign_in(look: &Look<'_>, answer: Option<Answer>) -> Check {
    const ID: &str = "web.signin";
    let auth = look.a.auth_host();
    let url = format!("https://{auth}/.well-known/openid-configuration");
    let Some(answer) = answer else {
        return no_name(ID, &auth);
    };
    if let Some(service) = stopped(look, &["caddy", "pocket-id"]) {
        return waits(ID, service);
    }
    let r = match &answer.result {
        Ok(r) => r,
        Err(e) => return silent(look, ID, &url, e),
    };
    let fix = format!("{auth} must lead to Pocket ID, with https and the same name.");
    if r.status != 200 {
        return Check::problem(ID, format!("{url} answers {}.", r.status), fix);
    }
    let document: Value = serde_json::from_str(&r.body).unwrap_or_default();
    let want = format!("https://{auth}");
    match document["issuer"].as_str() {
        Some(issuer) if issuer == want => {
            Check::ok(ID, format!("Sign-in answers.{}", answer.note()))
        }
        issuer => Check::problem(
            ID,
            format!(
                "Sign-in calls itself {:?} instead of {want:?}.",
                issuer.unwrap_or("nothing")
            ),
            fix,
        ),
    }
}

fn websocket(look: &Look<'_>, answer: Option<Answer>) -> Check {
    const ID: &str = "web.websocket";
    let web = look.a.web_host();
    let Some(answer) = answer else {
        return no_name(ID, web);
    };
    if let Some(service) = stopped(look, &["caddy", "harmony"]) {
        return waits(ID, service);
    }
    match &answer.result {
        Ok(r) if r.status == 101 => {
            Check::ok(ID, format!("WebSocket connections work.{}", answer.note()))
        }
        Ok(r) => Check::problem(
            ID,
            format!(
                "A WebSocket connection to {web} gets {} instead of 101: messages would not \
                 arrive live.",
                r.status
            ),
            "Turn on WebSocket support for this name in your proxy or tunnel.",
        ),
        Err(e) => silent(look, ID, &format!("https://{web}{GATEWAY}"), e),
    }
}

/// Each way to Pocket ID's setup, asked without anything it could act on.
fn setup_paths(look: &Look<'_>, auth: &str) -> Vec<(&'static str, Option<Answer>)> {
    let json = vec![("Content-Type", "application/json".to_owned())];
    vec![
        ("/setup", get(look, auth, "/setup")),
        ("/signup/setup", get(look, auth, "/signup/setup")),
        (
            "/api/signup/setup",
            // An empty request cannot make anybody.
            ask(look, true, auth, "POST", "/api/signup/setup", json, "{}"),
        ),
    ]
}

fn closed_setup(look: &Look<'_>, paths: Vec<(&'static str, Option<Answer>)>) -> Check {
    const ID: &str = "web.setup";
    let auth = look.a.auth_host();
    if paths.iter().all(|(_, a)| a.is_none()) {
        return no_name(ID, &auth);
    }
    if let Some(service) = stopped(look, &["caddy", "pocket-id"]) {
        return waits(ID, service);
    }
    let fix = "Close /setup, /signup/setup and /api/signup/setup (and all below them) in your \
               proxy, as the files in proxy/ do. Until the server has its administrator, whoever \
               opens them becomes it.";
    let mut open = Vec::new();
    let mut unclear = None;
    let mut note = "";
    for (path, answer) in &paths {
        let Some(answer) = answer else { continue };
        note = answer.note();
        match &answer.result {
            Ok(r) if matches!(r.status, 401 | 403 | 404 | 410) => {}
            Ok(r) if matches!(r.status, 200..300 | 400 | 409 | 422) => open.push(*path),
            Ok(r) => unclear = Some(format!("{path} answers {}", r.status)),
            Err(e) => return silent(look, ID, &format!("https://{auth}{path}"), e),
        }
    }
    if !open.is_empty() {
        return Check::problem(
            ID,
            format!(
                "Pocket ID's setup is open from outside: {}.{note}",
                open.join(", ")
            ),
            fix,
        );
    }
    match unclear {
        Some(what) => Check::unknown(
            ID,
            format!("Whether Pocket ID's setup is closed is unclear: {what}."),
            fix,
        ),
        None => Check::ok(
            ID,
            format!("Pocket ID's setup is closed from outside.{note}"),
        ),
    }
}

/// Published ports that more can reach than was chosen.
fn published(look: &Look<'_>) -> Check {
    const ID: &str = "web.ports";
    let Some(containers) = &look.containers else {
        return Check::unknown(
            ID,
            "Without the engine the published ports cannot be seen.",
            "Solve the engine's problem first.",
        );
    };
    let a = &look.a;
    let publish = a.proxy.publish();
    let all = |ip: &str| matches!(ip, "" | "0.0.0.0" | "::");
    let mut wide = Vec::new();
    for c in containers {
        for b in &c.bindings {
            // The port inside, and the address that was chosen for it.
            let chosen = if c.service == a.harmony_service() {
                if b.protocol == Protocol::Tcp && b.port == 8080 {
                    publish.map(|p| p.harmony.ip())
                } else {
                    continue;
                }
            } else if c.service == a.pocket_id_service() {
                publish.map(|p| p.pocket_id.ip())
            } else if c.service == "postgres" {
                None
            } else {
                continue;
            };
            let fine = chosen.is_some_and(|ip| {
                ip.is_unspecified() || (!all(&b.host_ip) && b.host_ip == ip.to_string())
            });
            if !fine {
                let ip = if all(&b.host_ip) {
                    "all addresses"
                } else {
                    &b.host_ip
                };
                wide.push(format!("{} of {} on {ip}", b.host_port, c.service));
            }
        }
    }
    if wide.is_empty() {
        return Check::ok(ID, "No inner service is published wider than chosen.");
    }
    Check::problem(
        ID,
        format!(
            "More can reach these ports than was chosen: {}. Docker goes past firewalls such as \
             ufw.",
            wide.join(", ")
        ),
        format!(
            "Look for ports in compose.override.yaml or your edits, remove them, then: {} up -d",
            look.compose()
        ),
    )
}

fn forwarded(look: &Look<'_>) -> Check {
    const ID: &str = "web.forwarded";
    if look.a.proxy.kind == Kind::Caddy {
        let caddyfile = std::fs::read_to_string(look.dir.join("config/caddy/Caddyfile"));
        if caddyfile.is_ok_and(|text| {
            crate::managed::split(&text)
                .is_some_and(|(hash, body)| crate::managed::hash(body) == hash)
        }) {
            return Check::ok(
                ID,
                "The bundled Caddy replaces what a visitor claims to be their address.",
            );
        }
    }
    Check::unknown(
        ID,
        "Whether a faked visitor address (X-Forwarded-For) gets through cannot be seen without a \
         login.",
        "Your proxy must replace that header, not add to it, as the files in proxy/ do.",
    )
}
