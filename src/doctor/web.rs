// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The web side, asked through the public names.
//!
//! Many routers cannot send a machine's own connection to their public address back to it. So
//! with a proxy on this machine, what cannot be reached that way is asked here instead, and the
//! result says so. Where neither works, it cannot be told whether a router stands in the way.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde_json::Value;

use super::sources::{Failure, Protocol, Rejected, Request, Response};
use super::{Asked, Check, Look, left, overdue};
use crate::proxy::Kind;

const GATEWAY: &str = "/.p2/core/v1/gateway";
const OPENID: &str = "/.well-known/openid-configuration";
const DISCOVERY: &str = "/.well-known/polyproto-core";
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const PHONE: &str = "Check from a phone on mobile data: open";

/// More addresses of a name are not tried.
const ADDRESSES: usize = 4;

struct Answer {
    result: Result<Response, Failure>,
    /// Asked on this machine, not through the public address.
    local: bool,
    /// What this machine said, when it was asked too and was no better.
    here: Option<Failure>,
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

/// The question, and who is asked it.
struct Question<'a> {
    https: bool,
    host: &'a str,
    method: &'static str,
    path: &'a str,
    headers: Vec<(&'static str, String)>,
    body: &'static str,
}

impl<'a> Question<'a> {
    fn get(host: &'a str, path: &'a str) -> Self {
        Self {
            https: true,
            host,
            method: "GET",
            path,
            headers: Vec::new(),
            body: "",
        }
    }

    fn send(&self, look: &Look<'_>, to: Vec<SocketAddr>) -> Result<Response, Failure> {
        look.sources.http.request(&Request {
            https: self.https,
            host: self.host.to_owned(),
            to,
            method: self.method,
            path: self.path.to_owned(),
            headers: self.headers.clone(),
            body: self.body.to_owned(),
        })
    }

    fn port(&self) -> u16 {
        if self.https { 443 } else { 80 }
    }

    /// Asks the proxy on this machine.
    fn here(&self, look: &Look<'_>) -> Result<Response, Failure> {
        let proxy = &look.a.proxy;
        let own = if self.https {
            proxy.https_port
        } else {
            proxy.http_port
        };
        self.send(
            look,
            vec![SocketAddr::new(HERE, own.unwrap_or(self.port()))],
        )
    }

    /// `None` when the name has no address.
    fn ask(&self, look: &Look<'_>) -> Option<Answer> {
        let mut to = look.lookup(self.host);
        if to.is_empty() {
            return None;
        }
        to.truncate(ADDRESSES);
        let to = to.into_iter().map(|ip| SocketAddr::new(ip, self.port()));
        let result = self.send(look, to.collect());
        let mut answer = Answer {
            result,
            local: false,
            here: None,
        };
        if let Err(failure) = &answer.result
            && look.has_proxy_here()
            && !look.is_website(self.host)
        {
            // From inside, a router may not send the public address back, or answer for it
            // itself. The bundled Caddy has the last word; another proxy may use other ports.
            let has_the_last_word = look.a.proxy.is_caddy()
                && (matches!(failure, Failure::Connect(_)) || look.router_may_answer(self.host));
            match self.here(look) {
                Err(e) if !has_the_last_word => answer.here = Some(e),
                result => {
                    answer.result = result;
                    answer.local = true;
                }
            }
        }
        Some(answer)
    }
}

fn get(look: &Look<'_>, host: &str, path: &str) -> Option<Answer> {
    Question::get(host, path).ask(look)
}

/// Whether http leads to https for the same name.
fn is_redirect(r: &Response, host: &str) -> bool {
    let to = r.header("location").unwrap_or_default();
    let name = to
        .strip_prefix("https://")
        .and_then(|to| to.split(['/', '?', '#', ':']).next());
    (300..400).contains(&r.status) && name.is_some_and(|n| n.eq_ignore_ascii_case(host))
}

/// The start page over http. A router's own page is an answer like any other, so what is not a
/// redirect to the name is asked here too.
fn ask_plain(look: &Look<'_>, host: &str) -> Option<Answer> {
    let question = Question {
        https: false,
        ..Question::get(host, "/")
    };
    let answer = question.ask(look)?;
    let good = answer.result.as_ref().is_ok_and(|r| is_redirect(r, host));
    if !good && !answer.local && look.has_proxy_here() && look.router_may_answer(host) {
        let result = question.here(look);
        if let Ok(r) = &result
            && (is_redirect(r, host) || look.a.proxy.is_caddy())
        {
            return Some(Answer {
                result,
                local: true,
                here: None,
            });
        }
    }
    Some(answer)
}

/// Where the reason for a wrong answer of the bundled Caddy is; of another proxy, `otherwise`.
fn in_proxy(look: &Look<'_>, otherwise: &str) -> String {
    if look.a.proxy.is_caddy() {
        format!(
            "Compare config/caddy/Caddyfile with what this would write: {}",
            look.command("init", "--dry-run")
        )
    } else {
        otherwise.to_owned()
    }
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

/// Whether what refused the connection may be a router, and not what the name leads to.
fn may_be_router(look: &Look<'_>, host: &str, failure: &Failure) -> bool {
    matches!(
        failure,
        Failure::Certificate(Rejected::OtherName | Rejected::Missing, _)
    ) && look.router_may_answer(host)
}

/// What to make of an answer that did not come.
fn silent(look: &Look<'_>, id: &str, host: &str, path: &str, failure: &Failure) -> Check {
    let url = format!("https://{host}{path}");
    match failure {
        _ if may_be_router(look, host, failure) => Check::unknown(
            id,
            format!("From here something else answers for {host}, probably your router."),
            format!("{PHONE} {url}"),
        ),
        Failure::Certificate(..) => Check::unknown(
            id,
            "This cannot be checked while the certificate is not accepted (see above).",
            "Solve that first.",
        ),
        Failure::Connect(e) if look.a.proxy.is_caddy() && !look.is_website(host) => Check::problem(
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
    let socket = Question {
        headers: vec![
            ("Connection", "Upgrade".to_owned()),
            ("Upgrade", "websocket".to_owned()),
            ("Sec-WebSocket-Version", "13".to_owned()),
            ("Sec-WebSocket-Key", "aGFybW9ueS1kb2N0b3IwMA==".to_owned()),
        ],
        ..Question::get(web, GATEWAY)
    };
    let (ready, plain, discovery, signin, socket, setup) = std::thread::scope(|s| {
        let ready = s.spawn(|| get(look, web, "/readyz"));
        let plain = s.spawn(|| ask_plain(look, web));
        let discovery = s.spawn(|| get(look, domain, DISCOVERY));
        let signin = s.spawn(|| get(look, auth, OPENID));
        let socket = s.spawn(|| socket.ask(look));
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
    let good = |answer: &Option<Answer>| {
        let result = answer.as_ref().map(|a| &a.result);
        result.is_some_and(|r| r.as_ref().is_ok_and(|r| r.status == 200))
    };
    for (name, answer) in answers {
        if let Some(Answer {
            result: Ok(_),
            local: false,
            ..
        }) = answer
        {
            all.answered.insert(name.to_owned());
        }
    }
    // Also here, past the proxy, if there is no container to see.
    all.alive = good(&ready)
        || good(&signin)
        || (look.containers.as_ref().is_some_and(Vec::is_empty)
            && harmony_here(look) == Some(true));
    let public = |answer: &Option<Answer>| answer.as_ref().is_some_and(|a| !a.local);
    let (ready_public, discovery_public, signin_public) =
        (public(&ready), public(&discovery), public(&signin));
    let (certificate, dated) = certificate(look, &answers);
    if dated {
        all.dated.push("web.certificate");
    }
    let (ready_good, ready) = (good(&ready), readiness(look, ready));
    let (discovery, signin) = (discovery_check(look, discovery), sign_in(look, signin));
    let is_ok = |c: &Check| c.status == super::Status::Ok;
    for (name, reached) in [
        (web, ready_good && ready_public),
        (domain, is_ok(&discovery) && discovery_public),
        (auth, is_ok(&signin) && signin_public),
    ] {
        if reached {
            all.reached.insert(name.to_owned());
        }
    }
    let checks = [
        (web, certificate),
        (web, redirect(look, plain, all.reached.contains(web))),
        (web, ready),
        (domain, discovery),
        (auth, signin),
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
    let outside = outside(look, all.reached.contains(web));
    all.checks.extend(outside);
    all.checks.push(published(look));
    all.checks.push(forwarded(look));
    all
}

/// What to do about the certificate of `name`.
fn certificate_fix(look: &Look<'_>, name: &str, rejected: Option<Rejected>) -> String {
    let mut fix = if look.is_website(name) {
        format!("{name} is on another machine: look at its certificate there.")
    } else {
        match look.a.proxy.kind {
            Kind::Caddy => format!(
                "Caddy gets certificates by itself when ports 80 and 443 reach it and the names \
                 are right. Its reason is in: {} logs caddy",
                look.compose()
            ),
            Kind::Tunnel => format!(
                "Look at the certificates of your tunnel. The free ones of Cloudflare are good for \
                 one level only: for auth.example.org, but not for auth.chat.example.org. The \
                 sign-in name is {}. Another one can be chosen with --auth-host, but only before \
                 the first start: passkeys are bound to it.",
                look.a.auth_host()
            ),
            _ => "Look at the certificates of your proxy.".to_owned(),
        }
    };
    match rejected {
        Some(Rejected::Time) => fix += " Or the clock of this machine is wrong: date -u",
        Some(Rejected::Untrusted) => {
            fix += " An authority of your own is given with --ca. A very new public one may not \
                    be known to this version of harmony-deploy.";
        }
        _ => {}
    }
    fix
}

/// The check, and whether its problem is a date.
fn certificate(look: &Look<'_>, answers: &[(&str, &Option<Answer>)]) -> (Check, bool) {
    const ID: &str = "web.certificate";
    let now = look.sources.clock.now();
    // The one that ends first, or one that is overdue.
    let mut shortest: Option<(bool, u64, &str)> = None;
    let mut local = "";
    let mut router = None;
    for (name, answer) in answers {
        let Some(answer) = answer else { continue };
        match &answer.result {
            Err(failure @ Failure::Certificate(rejected, why)) => {
                // The proxy on this machine shows a bad one too: then that is the fault. Another
                // program may have the port of a proxy in a container.
                let own = match &answer.here {
                    Some(Failure::Certificate(rejected, why))
                        if look.a.proxy.kind == Kind::Host
                            || matches!(rejected, Rejected::Time | Rejected::Untrusted) =>
                    {
                        Some((rejected, why))
                    }
                    _ => None,
                };
                if own.is_none() && !answer.local && may_be_router(look, name, failure) {
                    router.get_or_insert(*name);
                    continue;
                }
                let (rejected, why) = own.unwrap_or((rejected, why));
                let check = Check::problem(
                    ID,
                    format!("The certificate of {name} is not accepted: {why}."),
                    certificate_fix(look, name, Some(*rejected)),
                );
                return (check, *rejected == Rejected::Time);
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
    if let Some((true, end, name)) = shortest {
        let check = Check::problem(
            ID,
            format!(
                "The certificate of {name} ends in {} and was not renewed yet.{local}",
                left(end, now)
            ),
            certificate_fix(look, name, None),
        );
        return (check, true);
    }
    if let Some(name) = router {
        let check = Check::unknown(
            ID,
            format!(
                "From here something else answers for {name}, with a certificate for another name \
                 or none: probably your router."
            ),
            format!("{PHONE} https://{name}"),
        );
        return (check, false);
    }
    let check = match shortest {
        None => Check::unknown(
            ID,
            "No certificate could be seen from here.",
            format!("{PHONE} https://{}", look.a.web_host()),
        ),
        Some((_, end, _)) => Check::ok(
            ID,
            format!(
                "The certificates are valid for at least {} more.{local}",
                left(end, now)
            ),
        ),
    };
    (check, false)
}

/// What the answers above do not show: whether the ports are open for the internet. `reached`:
/// the web side answered through its name.
fn outside(look: &Look<'_>, reached: bool) -> Option<Check> {
    let a = &look.a;
    let web = a.web_host();
    let expected = look.expected();
    let first = look.lookup(web).first().copied();
    // Through another machine: a tunnel, a service in front or a proxy elsewhere.
    let from_outside = reached
        && !look.is_own(web)
        && (a.proxy.kind == Kind::Tunnel
            || (!expected.is_empty()
                && !first
                    .and_then(super::v4)
                    .is_some_and(|ip| expected.contains(&ip))));
    let (mut ports, mut tests) = (Vec::new(), Vec::new());
    if !from_outside {
        ports.push("80 and 443 (TCP)".to_owned());
        tests.push(format!("open https://{web}/readyz"));
    }
    if a.has_voice() {
        ports.push(format!("{} (TCP and UDP)", a.voice.sfu_port));
        tests.push("make a call".to_owned());
    }
    if a.has_coturn() {
        ports.push(format!("{} (TCP and UDP)", a.voice.turn_port));
    }
    if a.has_turns() {
        ports.push(format!("{} (TCP)", a.voice.turns_port));
    }
    if ports.is_empty() {
        return None;
    }
    Some(Check::unknown(
        "web.outside",
        format!(
            "Whether the internet reaches these ports cannot be seen from this machine: {}.",
            ports.join(", ")
        ),
        format!(
            "On a phone with mobile data, {}. If that does not work, open the ports in your \
             provider's firewall, your router and the firewall of this machine.",
            tests.join(" and ")
        ),
    ))
}

/// `reached`: the web side answered through its name, so no router is in the way.
fn redirect(look: &Look<'_>, answer: Option<Answer>, reached: bool) -> Check {
    const ID: &str = "web.redirect";
    let web = look.a.web_host();
    let Some(answer) = answer else {
        return no_name(ID, web);
    };
    if let Some(service) = stopped(look, &["caddy"]) {
        return waits(ID, service);
    }
    match &answer.result {
        Ok(r) if is_redirect(r, web) => {
            Check::ok(ID, format!("http leads to https.{}", answer.note()))
        }
        Ok(_) if !answer.local && !reached && look.router_may_answer(web) => Check::unknown(
            ID,
            format!("From here something else answers for http://{web}, probably your router."),
            format!("{PHONE} http://{web}"),
        ),
        Ok(r) => Check::problem(
            ID,
            match r.header("location") {
                Some(to) => format!("http://{web} leads to {to:?} instead of https://{web}."),
                None => format!(
                    "http://{web} answers {} and does not lead to https.",
                    r.status
                ),
            },
            in_proxy(look, "Make your proxy redirect http to https."),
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
        Ok(r) if r.status == 200 => {
            let itself = if look.is_own(web) {
                " (Asked from the machine itself.)"
            } else {
                ""
            };
            Check::ok(ID, format!("{url} says that the server is ready.{itself}"))
        }
        Ok(r) if matches!(r.status, 502 | 504) => Check::problem(
            ID,
            format!(
                "{url} answers {}: the proxy does not reach Harmony.",
                r.status
            ),
            in_proxy(
                look,
                "Look at the address your proxy passes this name to; proxy/ in the folder has it.",
            ),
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
        Err(e) => match (harmony_here(look), e) {
            (Some(false), _) => Check::problem(
                ID,
                "Harmony does not answer, neither through the name nor on its port here.",
                format!("{} logs {}", look.compose(), look.a.harmony_service()),
            ),
            (Some(true), Failure::Certificate(..)) => {
                let mut check = silent(look, ID, web, "/readyz", e);
                check.message += " Harmony itself answers on this machine.";
                check
            }
            (Some(true), _) => hairpin(),
            (None, _) => silent(look, ID, web, "/readyz", e),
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
        Err(e) => return silent(look, ID, domain, DISCOVERY, e),
    };
    let fix = format!(
        "{domain} must pass {DISCOVERY} on to Harmony, unchanged. Other apps and servers find \
         yours that way. {}",
        if look.is_website(domain) {
            String::new()
        } else {
            in_proxy(look, "")
        }
    );
    let fix = fix.trim_end();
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
    let url = format!("https://{auth}{OPENID}");
    let Some(answer) = answer else {
        return no_name(ID, &auth);
    };
    if let Some(service) = stopped(look, &["caddy", "pocket-id"]) {
        return waits(ID, service);
    }
    let r = match &answer.result {
        Ok(r) => r,
        Err(e) => return silent(look, ID, &auth, OPENID, e),
    };
    let fix = format!(
        "{auth} must lead to Pocket ID, with https and the same name. {}",
        in_proxy(look, "")
    );
    let fix = fix.trim_end();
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
            in_proxy(
                look,
                "Turn on WebSocket support for this name in your proxy or tunnel.",
            ),
        ),
        Err(e) => silent(look, ID, web, GATEWAY, e),
    }
}

/// Each way to Pocket ID's setup, asked without anything it could act on.
fn setup_paths(look: &Look<'_>, auth: &str) -> Vec<(&'static str, Option<Answer>)> {
    let post = Question {
        method: "POST",
        headers: vec![("Content-Type", "application/json".to_owned())],
        // An empty request cannot make anybody.
        body: "{}",
        ..Question::get(auth, "/api/signup/setup")
    };
    vec![
        ("/setup", get(look, auth, "/setup")),
        ("/signup/setup", get(look, auth, "/signup/setup")),
        ("/api/signup/setup", post.ask(look)),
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
    let close = in_proxy(
        look,
        "Close /setup, /signup/setup and /api/signup/setup (and all below them) in your proxy, as \
         the files in proxy/ do.",
    );
    let fix =
        format!("Until the server has its administrator, whoever opens them becomes it. {close}");
    let mut open = Vec::new();
    let mut unclear = None;
    let mut failed = None;
    let mut note = "";
    for (path, answer) in &paths {
        let Some(answer) = answer else { continue };
        note = answer.note();
        match &answer.result {
            Ok(r) if matches!(r.status, 401 | 403 | 404 | 410) => {}
            Ok(r) if matches!(r.status, 200..300 | 400 | 409 | 422) => open.push(*path),
            Ok(r) => unclear = Some(format!("{path} answers {}", r.status)),
            Err(e) => {
                failed.get_or_insert((*path, e));
            }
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
    if let Some((path, e)) = failed {
        return silent(look, ID, &auth, path, e);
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
