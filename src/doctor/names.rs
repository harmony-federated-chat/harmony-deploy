// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The DNS records.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use super::{Asked, Check, Look, v4};
use crate::net;
use crate::proxy::Kind;

const ROUTER: &str = "Compare it with the address your router shows for its internet side.";

pub(super) struct Names {
    pub checks: Vec<Check>,
    /// Names whose record is wrong or missing.
    pub wrong: BTreeSet<String>,
}

/// What was found out about a name by using it.
#[derive(Clone, Copy)]
struct Use {
    /// coturn answers on this name, so it has to lead here, whatever the proxy is.
    voice: bool,
    /// The server was reached through it.
    reached: bool,
    /// Something with a good certificate for it answers there.
    answered: bool,
    /// Another name led here from the same address.
    same: bool,
}

pub(super) fn checks(look: &Look<'_>, web: &Asked, voice: &Asked) -> Names {
    let a = &look.a;
    let mut roles = vec![("names.domain", a.domain.clone(), false)];
    if a.has_web_host() {
        roles.push(("names.web", a.web_host().to_owned(), false));
    }
    roles.push(("names.auth", a.auth_host(), false));
    if a.has_coturn() {
        let turn = a.turn_host();
        match roles.iter_mut().find(|(_, name, _)| *name == turn) {
            Some(role) => role.2 = true,
            None => roles.push(("names.turn", turn, true)),
        }
    }
    // Without another machine in between, a name that led here shows this one's address.
    let web_reached = web.reached.iter().filter(|_| look.has_proxy_here());
    let proven: Vec<_> = web_reached
        .chain(&voice.reached)
        .flat_map(|name| look.lookup(name).into_iter().next())
        .collect();
    let mut all = Names {
        checks: Vec::new(),
        wrong: BTreeSet::new(),
    };
    for (id, name, is_voice) in roles {
        let used = Use {
            voice: is_voice,
            reached: web.reached.contains(&name) || voice.reached.contains(&name),
            answered: web.answered.contains(&name),
            same: look.lookup(&name).iter().any(|ip| proven.contains(ip)),
        };
        let check = one(look, id, &name, used);
        if check.status == super::Status::Problem {
            all.wrong.insert(name);
        }
        all.checks.push(check);
    }
    all
}

/// The command that makes the records. A tunnel's web names it leaves to the tunnel.
fn made(look: &Look<'_>, used: Use) -> String {
    if look.a.proxy.kind == Kind::Tunnel && !used.voice {
        return String::new();
    }
    format!(
        " With Cloudflare this makes it: {}",
        look.command("dns", "")
    )
}

fn one(look: &Look<'_>, id: &str, name: &str, used: Use) -> Check {
    let kind = look.a.proxy.kind;
    // With the other kinds, the web names lead to the proxy or the tunnel, not to this machine.
    let here = used.voice || look.has_proxy_here();
    let own = look.own_public();
    let expected = look.expected();
    let target = match (here, kind) {
        (false, Kind::Tunnel) => "what your tunnel's provider says".to_owned(),
        (false, _) => "the public address of your proxy".to_owned(),
        _ => own.first().map_or_else(
            || "your public address, which your router shows".to_owned(),
            Ipv4Addr::to_string,
        ),
    };
    let all = look.lookup(name);
    if all.is_empty() {
        let why = match look.addresses.get(name) {
            Some(Err(e)) => format!(" ({e})"),
            _ => String::new(),
        };
        let website = if name == look.a.domain && look.a.has_web_host() {
            " If the domain has a website, its record stays with that."
        } else {
            ""
        };
        return Check::problem(
            id,
            format!("{name} has no address in DNS{why}."),
            format!(
                "Add a record for {name} that points to {target}, then wait a few \
                 minutes.{website}{}",
                made(look, used)
            ),
        );
    }
    let list: Vec<_> = all.iter().map(IpAddr::to_string).collect();
    let is = format!("{name} points to {}", list.join(", "));
    let public = |fix: String| format!("{fix} Look it up from a phone on mobile data.");
    if all.iter().any(IpAddr::is_loopback) {
        return Check::note(
            id,
            format!("{is}, this machine itself, probably because of a line in /etc/hosts."),
            public(format!(
                "What others get is not seen here: the public record has to point to {target}."
            )),
        );
    }
    let ips: Vec<_> = all.iter().copied().filter_map(v4).collect();
    if ips.iter().any(|ip| net::is_cgnat(*ip)) {
        return Check::note(
            id,
            format!("{is}, a CGNAT or VPN address: the internet cannot reach it."),
            "If your provider gave you that address, ask for a public one, or use a tunnel. In a \
             VPN this is as it should be.",
        );
    }
    if ips.iter().any(|ip| !net::is_public(*ip)) {
        return Check::note(
            id,
            format!("{is}, a private address."),
            public(format!(
                "If that is your own DNS in the home network, all is well, as long as the public \
                 record points to {target}."
            )),
        );
    }
    if ips.is_empty() {
        return Check::note(
            id,
            format!("{is}, and has no IPv4 address: people with IPv4 only cannot connect."),
            format!(
                "Add an A record for {name} that points to {target}.{}",
                made(look, used).replace(
                    "makes it",
                    "does it, and replaces the AAAA record after asking"
                )
            ),
        );
    }
    // A website of one's own may be there: its record is right wherever it leads.
    if look.is_website(name) && !used.voice {
        return if used.reached {
            Check::ok(id, format!("{is}, and shows where the server is."))
        } else {
            Check::note(
                id,
                format!("{is}. That is another machine, as far as can be seen from here."),
                "That is fine if your website is there. It must pass \
                 /.well-known/polyproto-core on to Harmony (see Web).",
            )
        };
    }
    let agrees = ips.iter().any(|ip| expected.contains(ip));
    if here && !expected.is_empty() && !agrees && !(used.voice && used.reached) {
        return other_address(look, id, name, &is, &target, used);
    }
    let addresses = look.sources.host.addresses();
    if here && all.iter().any(|ip| ip.is_ipv6() && !addresses.contains(ip)) {
        return Check::note(
            id,
            format!("{is}. The IPv6 address is not one of this machine's."),
            "If IPv6 does not lead to the server, people with IPv6 cannot connect: try from such \
             a network, or remove the AAAA record. Voice uses IPv4 only.",
        );
    }
    if used.reached || used.answered || (here && (used.same || !own.is_empty())) {
        return Check::ok(id, format!("{is}."));
    }
    if !here {
        return Check::unknown(
            id,
            format!("{is}. Whether that is your proxy cannot be told from here."),
            format!("It has to be {target}."),
        );
    }
    let but = if agrees {
        "Voice is told the same, but whether it is still your public address cannot be told from \
         here"
    } else {
        "Whether that is your public address cannot be told from here"
    };
    Check::unknown(id, format!("{is}. {but}."), ROUTER)
}

/// The name leads to another address than this machine has, or than voice is told.
fn other_address(
    look: &Look<'_>,
    id: &str,
    name: &str,
    is: &str,
    target: &str,
    used: Use,
) -> Check {
    let own = look.own_public();
    let list = |all: Vec<Ipv4Addr>| {
        let all: Vec<_> = all.iter().map(Ipv4Addr::to_string).collect();
        all.join(", ")
    };
    let known = !own.is_empty();
    let to = if known {
        format!("{is}, but this machine is {}", list(own))
    } else {
        format!("{is}, but voice is told {}", list(look.expected()))
    };
    if used.reached {
        return Check::note(
            id,
            format!("{to}. The server answers there all the same."),
            "That is expected with a service such as Cloudflare in front. If not, correct the \
             record.",
        );
    }
    if used.answered {
        return Check::note(
            id,
            format!("{to}. Something with a certificate for the name answers there."),
            "That is expected with a service such as Cloudflare in front. If there is none, \
             correct the record.",
        );
    }
    if known {
        return Check::problem(
            id,
            format!("{to}."),
            format!(
                "Change the record of {name} to {target}.{}",
                made(look, used)
            ),
        );
    }
    Check::problem(
        id,
        format!("{to}: one of the two is wrong, or old."),
        format!(
            "Compare both with the address your router shows for its internet side. If the record \
             is wrong, change it. If the voice setting is: {}",
            look.command("init", "--public-ips <the address> --up")
        ),
    )
}
