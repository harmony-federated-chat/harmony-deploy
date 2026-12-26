// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The DNS records.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use super::{Check, Look};
use crate::net;
use crate::proxy::Kind;

pub(super) struct Names {
    pub checks: Vec<Check>,
    /// Names whose record is wrong or missing.
    pub wrong: BTreeSet<String>,
}

pub(super) fn checks(look: &Look<'_>, reached: &BTreeSet<String>) -> Names {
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
    let mut all = Names {
        checks: Vec::new(),
        wrong: BTreeSet::new(),
    };
    for (id, name, voice) in roles {
        let check = one(look, id, &name, voice, reached.contains(&name));
        if check.status == super::Status::Problem {
            all.wrong.insert(name);
        }
        all.checks.push(check);
    }
    all
}

/// `voice`: coturn answers on this name, so it has to lead here, whatever the proxy is.
fn one(look: &Look<'_>, id: &str, name: &str, voice: bool, reached: bool) -> Check {
    let kind = look.a.proxy.kind;
    // With the other kinds, the web names lead to the proxy or the tunnel, not to this machine.
    let here = voice || matches!(kind, Kind::Caddy | Kind::Host);
    let expected = look.expected();
    let target = match (here, kind) {
        (false, Kind::Tunnel) => "what your tunnel's provider says".to_owned(),
        (false, Kind::Remote) => "the public address of your proxy".to_owned(),
        _ => expected.first().map_or_else(
            || "the public address of this machine (your router's)".to_owned(),
            Ipv4Addr::to_string,
        ),
    };
    let all = look.lookup(name);
    if all.is_empty() {
        let why = match look.addresses.get(name) {
            Some(Err(e)) => format!(" ({e})"),
            _ => String::new(),
        };
        return Check::problem(
            id,
            format!("{name} has no address in DNS{why}."),
            format!("Add a record for {name} that points to {target}, then wait a few minutes."),
        );
    }
    let list: Vec<_> = all.iter().map(IpAddr::to_string).collect();
    let is = format!("{name} points to {}", list.join(", "));
    let v4: Vec<_> = all
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(ip) => Some(*ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    if v4.iter().any(|ip| net::is_cgnat(*ip)) {
        return Check::note(
            id,
            format!("{is}, a CGNAT or VPN address: the internet cannot reach it."),
            "If your provider gave you that address, ask for a public one, or use a tunnel. In a \
             VPN this is as it should be.",
        );
    }
    if v4.iter().any(|ip| !net::is_public(*ip)) {
        return Check::note(
            id,
            format!("{is}, a private address."),
            format!(
                "If that is your own DNS in the home network, all is well, as long as the public \
                 record points to {target}. Look it up from a phone on mobile data."
            ),
        );
    }
    let other = here && !expected.is_empty() && !v4.iter().any(|ip| expected.contains(ip));
    if other && !v4.is_empty() {
        let to = format!("{is}, but this machine is {}", expected[0]);
        return if reached {
            Check::note(
                id,
                format!("{to}. The server answers there all the same."),
                "That is expected with a service such as Cloudflare in front. If not, correct the \
                 record.",
            )
        } else {
            Check::problem(
                id,
                format!("{to}."),
                format!("Change the record of {name} to {target}."),
            )
        };
    }
    let own = look.sources.host.addresses();
    if all.iter().any(|ip| ip.is_ipv6() && !own.contains(ip)) {
        return Check::note(
            id,
            format!("{is}. The IPv6 address is not one of this machine's."),
            "If IPv6 does not lead to the server, people with IPv6 cannot connect: try from such \
             a network, or remove the AAAA record. Voice uses IPv4 only.",
        );
    }
    if here && expected.is_empty() && !reached {
        return Check::unknown(
            id,
            format!("{is}. Whether that is your public address cannot be told from here."),
            "Compare it with the address your router shows for its internet side.",
        );
    }
    Check::ok(id, format!("{is}."))
}
