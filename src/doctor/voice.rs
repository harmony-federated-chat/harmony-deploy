// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Voice: the media port and the TURN server.

use std::net::{Ipv4Addr, SocketAddr};

use super::sources::{Failure, Protocol, Rejected};
use super::{Asked, Check, Look, left, overdue, stun, v4};
use crate::answers::{Certificate, VoiceMode};
use crate::net;

const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

pub(super) fn checks(look: &Look<'_>) -> Asked {
    let mut all = Asked::default();
    if look.a.voice.mode == VoiceMode::Off {
        all.checks.push(Check::note(
            "voice.media",
            "Voice is switched off.",
            format!(
                "Switch it on with: {}",
                look.command("init", "--voice coturn --up")
            ),
        ));
        return all;
    }
    all.checks.push(media(look));
    if look.a.has_coturn() {
        let turn = turn(look, &mut all);
        all.checks.push(turn);
        let turns = turns(look, &mut all);
        all.checks.push(turns);
    }
    all
}

fn stopped(id: &str, service: &str) -> Check {
    Check::unknown(
        id,
        format!("This cannot be checked while {service} does not work (see Services)."),
        "Solve that first.",
    )
}

fn media(look: &Look<'_>) -> Check {
    const ID: &str = "voice.media";
    let port = look.a.voice.sfu_port;
    if look.down.contains("harmony") {
        return stopped(ID, "Harmony");
    }
    let fix = format!(
        "See that compose.yaml publishes {port} for Harmony, TCP and UDP, then: {} up -d",
        look.compose()
    );
    let logs = format!("{} logs {}", look.compose(), look.a.harmony_service());
    if let Err(e) = look.sources.wire.held(SocketAddr::from((HERE, port))) {
        return Check::problem(
            ID,
            format!("The media server does not answer on TCP port {port} ({e})."),
            format!("{fix}. Its reason is in: {logs}"),
        );
    }
    let published = look.containers.iter().flatten().any(|c| {
        c.bindings
            .iter()
            .any(|b| b.protocol == Protocol::Udp && b.host_port == port)
    });
    if !published
        && !look
            .sources
            .host
            .listening()
            .contains(&(Protocol::Udp, port))
    {
        return Check::problem(ID, format!("Nothing listens on UDP port {port}."), fix);
    }
    Check::ok(
        ID,
        format!(
            "The media server answers on TCP port {port}, and UDP port {port} is open for it. \
             Whether UDP gets through shows in a call from another network."
        ),
    )
}

/// What clients are told. `web` and `voice`: which names led here.
pub(super) fn address(look: &Look<'_>, web: &Asked, voice: &Asked) -> Check {
    const ID: &str = "voice.address";
    let told = look.voice_addresses();
    let list: Vec<_> = told.iter().map(Ipv4Addr::to_string).collect();
    let list = list.join(", ");
    let change = |ip: &str| look.command("init", &format!("--public-ips {ip} --up"));
    if told.is_empty() {
        return Check::problem(
            ID,
            format!(
                "Clients are told to reach voice at {}, which has no address.",
                look.a.voice.public_ips.join(", ")
            ),
            change("<your public address>"),
        );
    }
    let own = look.own_public();
    if let Some(ip) = own.first() {
        return if let Some(ip) = told.iter().find(|ip| own.contains(ip)) {
            Check::ok(ID, format!("Voice is told the public address, {ip}."))
        } else {
            Check::problem(
                ID,
                format!("Voice is told {list}, but this machine is {ip}."),
                change(&ip.to_string()),
            )
        };
    }
    if told.iter().any(|ip| !net::is_public(*ip)) {
        return Check::note(
            ID,
            format!("Voice is told {list}: calls work only inside that network."),
            change("<your public address>"),
        );
    }
    // At home only a name that led here shows today's address.
    let leads_to = |name: &str| {
        let ip = look.lookup(name).first().copied().and_then(v4);
        ip.filter(|ip| net::is_public(*ip))
    };
    let turn = look.a.turn_host();
    let turn = Some(turn).filter(|t| voice.reached.contains(t));
    if let Some((name, ip)) = turn.and_then(|t| leads_to(&t).map(|ip| (t, ip))) {
        return if told.contains(&ip) {
            Check::ok(ID, format!("Voice is told {list}, and {name} leads here."))
        } else {
            Check::problem(
                ID,
                format!(
                    "Voice is told {list}, but {name} leads here at {ip}: the address has changed."
                ),
                change(&ip.to_string()),
            )
        };
    }
    // The web names lead here only without another machine in between.
    let led = web
        .reached
        .iter()
        .find(|name| look.has_proxy_here() && leads_to(name).is_some_and(|ip| told.contains(&ip)));
    if let Some(name) = led {
        return Check::ok(ID, format!("Voice is told {list}, and {name} leads here."));
    }
    let by_name = look
        .a
        .voice
        .public_ips
        .iter()
        .find(|n| n.parse::<Ipv4Addr>().is_err());
    Check::unknown(
        ID,
        format!("Voice is told {list}. Whether that is still your public address is not known."),
        match by_name {
            Some(name) => format!(
                "Compare it with the address your router shows for its internet side. If it \
                 differs, what keeps {name} up to date does not work."
            ),
            None => format!(
                "Compare it with the address your router shows for its internet side. If it \
                 changed: {}",
                change("<the new address>")
            ),
        },
    )
}

/// A binding request and an allocation on one socket each.
fn answers(
    look: &Look<'_>,
    to: SocketAddr,
    protocol: Protocol,
    credentials: Option<&(String, String)>,
) -> Result<(), stun::Refused> {
    let wire = look.sources.wire;
    let mut channel = wire.open(to, protocol).map_err(stun::Refused::Silent)?;
    stun::binding(channel.as_mut())?;
    if let Some((user, password)) = credentials {
        stun::allocate(channel.as_mut(), user, password)?;
    }
    Ok(())
}

fn turn(look: &Look<'_>, all: &mut Asked) -> Check {
    const ID: &str = "voice.turn";
    if look.down.contains("coturn") {
        return stopped(ID, "coturn");
    }
    let port = look.a.voice.turn_port;
    let secret = look.env.get("TURN_SECRET");
    let credentials = secret.map(|s| stun::credentials(s, look.sources.clock.now()));
    let local = SocketAddr::from((HERE, port));
    for (protocol, name) in [(Protocol::Udp, "UDP"), (Protocol::Tcp, "TCP")] {
        match answers(look, local, protocol, credentials.as_ref()) {
            Ok(()) => {}
            Err(stun::Refused::Silent(e)) => {
                return Check::problem(
                    ID,
                    format!("TURN does not answer on {name} port {port} of this machine ({e})."),
                    format!(
                        "See that compose.yaml publishes {port} for coturn, TCP and UDP, and: {} \
                         logs coturn",
                        look.compose()
                    ),
                );
            }
            Err(stun::Refused::Code(code @ (401 | 441))) => {
                return Check::problem(
                    ID,
                    format!("TURN refuses the credentials Harmony would give (error {code})."),
                    format!(
                        "It runs with another secret or another configuration than the files \
                         have: {} up -d --force-recreate coturn {}",
                        look.compose(),
                        look.a.harmony_service()
                    ),
                );
            }
            Err(stun::Refused::Code(code)) => {
                return Check::unknown(
                    ID,
                    format!("TURN answers, but gives no relay now (error {code})."),
                    format!(
                        "Error 486 means too many calls at once: try again later. Otherwise the \
                         reason is in: {} logs coturn",
                        look.compose()
                    ),
                );
            }
        }
    }
    all.alive = true;
    if credentials.is_none() {
        return Check::unknown(
            ID,
            "TURN answers on this machine. Whether it takes Harmony's credentials was not tried: \
             TURN_SECRET cannot be read from .env.",
            "Run doctor as the owner of the folder, or with sudo.",
        );
    }
    let name = look.a.turn_host();
    let Some(public) = look.at(&name, port) else {
        return Check::unknown(
            ID,
            format!("TURN answers on this machine. Its name {name} has no address (see Names)."),
            "Add the record first.",
        );
    };
    all.about.push((name.clone(), ID));
    // With the credentials: only ours takes them.
    match answers(look, public, Protocol::Udp, credentials.as_ref()) {
        Ok(()) => {
            all.reached.insert(name.clone());
            let itself = if look.is_own(&name) {
                " (Asked from the machine itself.)"
            } else {
                ""
            };
            Check::ok(
                ID,
                format!("TURN relays with Harmony's credentials, and answers on {name}.{itself}"),
            )
        }
        Err(stun::Refused::Code(code)) => Check::unknown(
            ID,
            format!(
                "TURN works on this machine, but what answers on {name} does not take Harmony's \
                 credentials (error {code}): it may be another server."
            ),
            format!("See whether {name} points to your public address."),
        ),
        Err(stun::Refused::Silent(_)) => Check::unknown(
            ID,
            format!(
                "TURN works on this machine, but {name} port {port} does not answer from here. \
                 Many routers cannot send a machine back to itself, so this may be no fault."
            ),
            format!(
                "Make a call with a phone on mobile data. If there is no sound, open port {port}, \
                 TCP and UDP, in the router and the firewall."
            ),
        ),
    }
}

fn turns(look: &Look<'_>, all: &mut Asked) -> Check {
    const ID: &str = "voice.turns";
    if !look.a.has_turns() {
        return Check::note(
            ID,
            "There is no TURN over TLS, so voice may fail behind very strict firewalls.",
            "Give coturn a certificate: see the README on the certificate.",
        );
    }
    if look.down.contains("coturn") {
        return stopped(ID, "coturn");
    }
    let (port, name) = (look.a.voice.turns_port, look.a.turn_host());
    let fix = match look.a.certificate() {
        Certificate::Files { .. } => format!(
            "coturn gets a copy of your certificate: {0} logs turn-certificate, and {0} logs \
             coturn",
            look.compose()
        ),
        _ => format!(
            "coturn gets its certificate from Caddy: {0} logs caddy, and {0} logs coturn",
            look.compose()
        ),
    };
    let local = SocketAddr::from((HERE, port));
    match look.sources.http.certificate(local, &name) {
        Ok(validity) => {
            let now = look.sources.clock.now();
            let time = left(validity.1, now);
            if overdue(validity, now) {
                all.dated.push(ID);
                Check::problem(
                    ID,
                    format!("The certificate of TURN ends in {time}: it is not renewed."),
                    fix,
                )
            } else {
                Check::ok(
                    ID,
                    format!("TURN over TLS has a certificate for {time} more."),
                )
            }
        }
        Err(Failure::Certificate(rejected, why)) => {
            if rejected == Rejected::Time {
                all.dated.push(ID);
            }
            Check::problem(
                ID,
                format!("The certificate of TURN over TLS is not accepted: {why}."),
                fix,
            )
        }
        Err(Failure::Connect(e) | Failure::Other(e)) => Check::problem(
            ID,
            format!("No TLS answers on port {port} of this machine ({e})."),
            fix,
        ),
    }
}
