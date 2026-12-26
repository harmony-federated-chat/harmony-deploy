// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Voice: the media port and the TURN server.

use std::net::{Ipv4Addr, SocketAddr};

use super::sources::{Failure, Protocol};
use super::{Asked, Check, Look, left, overdue, stun};
use crate::answers::VoiceMode;
use crate::net;

const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

pub(super) fn checks(look: &Look<'_>) -> Asked {
    let mut all = Asked::default();
    if look.a.voice.mode == VoiceMode::Off {
        all.checks.push(Check::note(
            "voice.media",
            "Voice is switched off.",
            "Switch it on with harmony-deploy init --voice coturn --up.",
        ));
        return all;
    }
    all.checks.push(media(look));
    all.checks.push(address(look));
    if look.a.has_coturn() {
        let turn = turn(look, &mut all);
        all.checks.push(turn);
        all.checks.push(turns(look));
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
    let tcp = look
        .sources
        .wire
        .open(SocketAddr::from((HERE, port)), Protocol::Tcp);
    if tcp.is_err() {
        return Check::problem(
            ID,
            format!("Nothing answers on TCP port {port}, the media server's."),
            fix,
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
            "The media server listens on port {port}. Whether the internet reaches it shows in a \
             call from another network."
        ),
    )
}

fn address(look: &Look<'_>) -> Check {
    const ID: &str = "voice.address";
    let told = look.voice_addresses();
    let list: Vec<_> = told.iter().map(Ipv4Addr::to_string).collect();
    let list = list.join(", ");
    let change = |ip: String| {
        format!(
            "harmony-deploy init --dir {} --public-ips {ip} --up",
            look.dir.display()
        )
    };
    if told.is_empty() {
        return Check::problem(
            ID,
            format!(
                "Clients are told to reach voice at {}, which has no address.",
                look.a.voice.public_ips.join(", ")
            ),
            change("<your public address>".to_owned()),
        );
    }
    if let Some(ip) = look.sources.host.public_ip() {
        return if told.contains(&ip) {
            Check::ok(ID, format!("Voice is told the public address, {ip}."))
        } else {
            Check::problem(
                ID,
                format!("Voice is told {list}, but this machine is {ip}."),
                change(ip.to_string()),
            )
        };
    }
    if told.iter().any(|ip| !net::is_public(*ip)) {
        return Check::note(
            ID,
            format!("Voice is told {list}: calls work only inside that network."),
            change("<your public address>".to_owned()),
        );
    }
    // Behind NAT: the names of this machine are the other thing to compare with.
    let name = if look.a.has_coturn() {
        look.a.turn_host()
    } else {
        look.a.web_host().to_owned()
    };
    let points: Vec<_> = look
        .lookup(&name)
        .into_iter()
        .filter_map(|ip| match ip {
            std::net::IpAddr::V4(ip) if net::is_public(ip) => Some(ip),
            _ => None,
        })
        .collect();
    if points.iter().any(|ip| told.contains(ip)) {
        return Check::ok(ID, format!("Voice is told {list}, as {name} points to."));
    }
    Check::unknown(
        ID,
        format!("Voice is told {list}. Whether that is still your public address is not known."),
        format!(
            "Compare it with what your router shows. If it changed: {}",
            change("<the new address>".to_owned())
        ),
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
            Err(stun::Refused::Code(code)) => {
                return Check::problem(
                    ID,
                    format!("TURN refuses the credentials Harmony would give (error {code})."),
                    format!(
                        "It runs with another secret or another configuration than the files \
                         have: {} up -d --force-recreate coturn harmony",
                        look.compose()
                    )
                    .replace("harmony", &look.a.harmony_service()),
                );
            }
        }
    }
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
    if answers(look, public, Protocol::Udp, None).is_ok() {
        all.reached.insert(name.clone());
        return Check::ok(
            ID,
            format!("TURN relays with Harmony's credentials, and answers on {name}."),
        );
    }
    Check::unknown(
        ID,
        format!(
            "TURN works on this machine, but {name} port {port} does not answer from here. Many \
             routers cannot send a machine back to itself, so this may be no fault."
        ),
        format!(
            "Make a call with a phone on mobile data. If there is no sound, open port {port}, TCP \
             and UDP, in the router and the firewall."
        ),
    )
}

fn turns(look: &Look<'_>) -> Check {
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
    let fix = format!(
        "coturn takes the certificate over from data/coturn/turn.pem: {} logs coturn",
        look.compose()
    );
    let local = SocketAddr::from((HERE, port));
    match look.sources.http.certificate(local, &name) {
        Ok(validity) => {
            let now = look.sources.clock.now();
            let time = left(validity.1, now);
            if overdue(validity, now) {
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
        Err(Failure::Certificate(why)) => Check::problem(
            ID,
            format!("The certificate of TURN over TLS is not accepted: {why}."),
            fix,
        ),
        Err(Failure::Connect(e) | Failure::Other(e)) => Check::problem(
            ID,
            format!("No TLS answers on port {port} of this machine ({e})."),
            fix,
        ),
    }
}
