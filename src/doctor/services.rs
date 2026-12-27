// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine with its containers, and the machine under them.

use crate::administrator::{self, Said};
use crate::doctor::sources::Runtime;
use std::fs;
use std::net::SocketAddr;

use super::sources::{Container, Protocol, Request};
use super::{CANNOT_BE_USED, Check, Look, Status, http, text};
use crate::ops::size;
use crate::{plan, render};

/// Whose time the clock is compared with: the registry of docker.io, from which the engine gets
/// PostgreSQL in every setup. Nothing about the server is sent.
const TIME: &str = "registry-1.docker.io";

/// Causes before what depends on them.
const ORDER: [&str; 4] = ["postgres", "pocket-id", "harmony", "coturn"];

fn rank(service: &str) -> usize {
    let found = ORDER.iter().position(|o| service.ends_with(o));
    // Harmony has another name on a network that it shares.
    found.unwrap_or(match service.ends_with("-server") {
        true => 2,
        false => ORDER.len(),
    })
}

/// The services of the stack, under the names of `ORDER` for the check's id.
fn services(look: &Look<'_>) -> Vec<(String, String)> {
    let compose = fs::read_to_string(look.dir.join(render::COMPOSE)).unwrap_or_default();
    let mut all: Vec<_> = plan::services(&compose)
        .into_iter()
        .map(|s| {
            let id = if s == look.a.harmony_service() {
                "harmony".to_owned()
            } else if s == look.a.pocket_id_service() {
                "pocket-id".to_owned()
            } else {
                s.clone()
            };
            (id, s)
        })
        .collect();
    all.sort_by_key(|(id, _)| rank(id));
    all
}

/// The lines of its log that tell of an error. One that ended by itself with an error may have
/// said why in its own way: then the last line counts.
fn said(look: &Look<'_>, container: &Container) -> String {
    // Without .env it is not known what is secret.
    if !look.env_readable {
        return String::new();
    }
    let log = text::plain(&look.sources.engine.log(&container.id));
    let lines: Vec<_> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut chosen: Vec<_> = lines.iter().filter(|l| text::is_loud(l)).collect();
    if chosen.is_empty() && container.state != "running" && container.exit_code != 0 {
        chosen.extend(lines.last());
    }
    let last: Vec<String> = chosen
        .iter()
        .skip(chosen.len().saturating_sub(3))
        // First without the secrets, then short: half a secret is not found.
        .map(|l| {
            look.hidden
                .hide_line(l)
                .trim_end()
                .chars()
                .take(200)
                .collect()
        })
        .collect();
    if last.is_empty() {
        String::new()
    } else {
        format!(" Its log says:\n  {}", last.join("\n  "))
    }
}

/// What the server said about its administrator, or else what the folder knows of it.
fn account(look: &Look<'_>, engine: &dyn Runtime, containers: &[Container]) -> Option<Check> {
    const ID: &str = "services.administrator";
    let harmony = containers
        .iter()
        .find(|c| c.service == look.a.harmony_service());
    let said = harmony.map_or(Said::Nothing, |c| {
        administrator::said(&text::plain(&engine.whole_log(&c.id)))
    });
    let name = match said {
        Said::Failed(why) => {
            return Some(Check::problem(
                ID,
                format!(
                    "The administrator is not set up: {}",
                    look.hidden.hide_line(&why)
                ),
                "For another username: harmony-deploy init --up --admin-username <name>.",
            ));
        }
        Said::Made(name) => name,
        Said::Nothing => administrator::mark(look.dir)?.0,
    };
    let domain = &look.a.domain;
    Some(Check::ok(
        ID,
        format!("The administrator is {name}@{domain}."),
    ))
}

pub(super) fn checks(look: &mut Look<'_>) -> Vec<Check> {
    let services = services(look);
    let engine = look.sources.engine;
    let containers = engine
        .available()
        .and_then(|()| engine.containers(&look.a.project));
    let containers = match containers {
        Ok(c) => c,
        Err(e) => {
            let message = format!("{} {CANNOT_BE_USED}: {e}", engine.name());
            // Missing rights say nothing about the server.
            let engine_check = if e.to_lowercase().contains("permission denied") {
                Check::unknown(
                    "services.engine",
                    message,
                    "Run doctor as the user who runs the stack, or with sudo.",
                )
            } else {
                Check::problem(
                    "services.engine",
                    message,
                    "Install it or start it, or give another engine with --engine.",
                )
            };
            let mut all = vec![engine_check];
            all.extend(services.iter().map(|(id, _)| {
                Check::unknown(
                    &format!("services.{id}"),
                    format!("{id} cannot be seen without the engine."),
                    "Solve the engine's problem first.",
                )
            }));
            return all;
        }
    };
    let real = |p: &str| fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let dir = fs::canonicalize(look.dir).unwrap_or_else(|_| look.dir.to_owned());
    // A program such as Portainer starts it from a copy elsewhere, and .env says where this is.
    let told = look.env.get(render::STACK_DIR);
    let is_told = told.is_some_and(|d| !d.is_empty() && real(d) == dir);
    let mut all = Vec::new();
    let other = containers
        .iter()
        .find(|c| !is_told && !c.folder.is_empty() && real(&c.folder) != dir);
    all.push(match other {
        Some(other) => Check::problem(
            "services.engine",
            format!(
                "The containers called {} are from {}, and not from this folder.",
                look.a.project, other.folder
            ),
            "Look at that folder with --dir, or stop that stack and start this one.",
        ),
        None => Check::ok(
            "services.engine",
            format!("{} with compose answers.", engine.name()),
        ),
    });
    for (id, service) in &services {
        let check_id = format!("services.{id}");
        let container = containers.iter().find(|c| c.service == *service);
        let up = format!("{} up -d", look.compose());
        let logs = format!("{} logs {service}", look.compose());
        let waits = container.is_some_and(|c| c.state == "created") && !look.starting.is_empty();
        let check = match container {
            None => Check::problem(
                &check_id,
                format!("{service} has no container: it was never started, or was removed."),
                up,
            ),
            Some(c) if c.state == "restarting" => Check::problem(
                &check_id,
                format!(
                    "{service} stops and starts again and again.{}",
                    said(look, c)
                ),
                format!("Read all of it with: {logs}"),
            ),
            Some(_) if waits => {
                let first: Vec<_> = look.starting.iter().map(String::as_str).collect();
                Check::note(
                    &check_id,
                    format!("{service} waits for {}.", first.join(", ")),
                    "Run doctor again in a minute.",
                )
            }
            Some(c) if c.out_of_memory && c.state != "running" => Check::problem(
                &check_id,
                format!("{service} was stopped because the memory ran out."),
                format!("Stop something else, or give the machine more memory. Then: {up}"),
            ),
            Some(c) if c.state != "running" && matches!(c.exit_code, 0 | 143) => Check::problem(
                &check_id,
                format!("{service} was stopped, by somebody or by the system."),
                up,
            ),
            Some(c) if c.state != "running" => Check::problem(
                &check_id,
                format!(
                    "{service} is stopped ({}, exit code {}).{}",
                    c.state,
                    c.exit_code,
                    said(look, c)
                ),
                format!("{up}, and if it stops again: {logs}"),
            ),
            Some(c) if c.health == "unhealthy" => Check::problem(
                &check_id,
                format!("{service} runs, but is unhealthy.{}", said(look, c)),
                format!("Read all of it with: {logs}"),
            ),
            Some(c) if c.health == "starting" => Check::note(
                &check_id,
                format!("{service} is still starting."),
                "Run doctor again in a minute.",
            ),
            Some(c) if c.restarts > 0 => Check::note(
                &check_id,
                format!(
                    "{service} runs now, but had to be started again {} times.",
                    c.restarts
                ),
                format!("Look for the reason with: {logs}"),
            ),
            Some(_) => Check::ok(&check_id, format!("{service} runs.")),
        };
        all.push(check);
        if waits {
            look.starting.insert(id.clone());
        } else if container.is_none_or(|c| c.state != "running" || c.health == "unhealthy") {
            look.down.insert(id.clone());
        } else if container.is_some_and(|c| c.health == "starting") {
            look.starting.insert(id.clone());
        }
    }
    // Harmony needs the two others.
    let needs: Vec<_> = ["postgres", "pocket-id"]
        .into_iter()
        .filter(|s| look.down.contains(*s))
        .collect();
    if !needs.is_empty()
        && let Some(harmony) = all
            .iter_mut()
            .find(|c| c.id == "services.harmony" && c.status == Status::Problem)
    {
        harmony.message = format!(
            "Harmony does not work, probably because of {}.",
            needs.join(" and ")
        );
        harmony.fix = Some("Solve that first.".to_owned());
    }
    all.extend(account(look, engine, &containers));
    look.containers = Some(containers);
    all
}

pub(super) fn machine(look: &Look<'_>) -> Vec<Check> {
    vec![clock(look), memory(look), ports(look)]
}

fn clock(look: &Look<'_>) -> Check {
    const ID: &str = "machine.clock";
    let by_hand = "Compare it by hand: date -u. timedatectl shows whether it is set from the \
                   network.";
    let to = look.sources.dns.lookup(TIME).unwrap_or_default();
    // In the clear: with a wrong clock no certificate is good.
    let answer = look.sources.http.request(&Request {
        https: false,
        host: TIME.to_owned(),
        to: to
            .iter()
            .take(4)
            .map(|ip| SocketAddr::new(*ip, 80))
            .collect(),
        method: "GET",
        path: "/v2/".to_owned(),
        headers: Vec::new(),
        body: String::new(),
    });
    let now = look.sources.clock.now();
    let Some(there) = answer
        .ok()
        .and_then(|a| a.header("date").and_then(http::http_date))
    else {
        return Check::unknown(ID, "The clock could not be compared with another.", by_hand);
    };
    let off = now.abs_diff(there);
    let by = match off {
        0..120 => format!("{off} seconds"),
        120..7200 => format!("{} minutes", off / 60),
        7200..172_800 => format!("{} hours", off / 3600),
        _ => format!("{} days", off / 86_400),
    };
    let way = if now > there { "ahead" } else { "behind" };
    let fix = "Set it from the network: sudo timedatectl set-ntp true";
    if off > 30 {
        Check::problem(
            ID,
            format!("The clock is {by} {way}. Sign-in and federation need the right time."),
            fix,
        )
    } else if off > 5 {
        Check::note(ID, format!("The clock is {by} {way}."), fix)
    } else {
        Check::ok(ID, "The clock is right.")
    }
}

fn memory(look: &Look<'_>) -> Check {
    const ID: &str = "machine.memory";
    let Some((free, total)) = look.sources.host.memory() else {
        return Check::unknown(ID, "The memory cannot be read.", "Look with free -h.");
    };
    let message = format!("{} of {} memory are available.", size(free), size(total));
    let fix = "Stop something else, or give the machine more memory.";
    if free < 200_000_000 {
        Check::problem(ID, message, fix)
    } else if free < 500_000_000 {
        Check::note(ID, message, fix)
    } else {
        Check::ok(ID, message)
    }
}

/// The host ports of the stack, with the id of the service that takes them.
fn wanted(look: &Look<'_>) -> Vec<(&'static str, Protocol, u16)> {
    use Protocol::{Tcp, Udp};
    let a = &look.a;
    let mut all = Vec::new();
    for (name, port) in a.proxy.host_ports() {
        let service = match name {
            "proxy.harmony_port" => "harmony",
            "proxy.pocket_id_port" => "pocket-id",
            _ => "caddy",
        };
        all.push((service, Tcp, port));
    }
    if a.has_voice() {
        all.push(("harmony", Udp, a.voice.sfu_port));
        all.push(("harmony", Tcp, a.voice.sfu_port));
    }
    if a.has_coturn() {
        all.push(("coturn", Udp, a.voice.turn_port));
        all.push(("coturn", Tcp, a.voice.turn_port));
    }
    if a.has_turns() {
        all.push(("coturn", Tcp, a.voice.turns_port));
    }
    all
}

fn ports(look: &Look<'_>) -> Check {
    const ID: &str = "machine.ports";
    let Some(containers) = &look.containers else {
        return Check::unknown(
            ID,
            "Without the engine it cannot be told who has the ports.",
            "Solve the engine's problem first.",
        );
    };
    // Restarting ones count too: the engine keeps their ports.
    let runs = |id: &str| {
        let name = match id {
            "harmony" => look.a.harmony_service(),
            "pocket-id" => look.a.pocket_id_service(),
            other => other.to_owned(),
        };
        containers
            .iter()
            .any(|c| c.service == name && matches!(&*c.state, "running" | "restarting"))
    };
    let listening = look.sources.host.listening();
    let taken: Vec<_> = wanted(look)
        .into_iter()
        .filter(|(service, protocol, port)| {
            !runs(service) && listening.contains(&(*protocol, *port))
        })
        .collect();
    let Some((_, _, first)) = taken.first() else {
        return Check::ok(ID, "No other program has a port that the stack needs.");
    };
    let list: Vec<_> = taken
        .iter()
        .map(|(service, protocol, port)| {
            let protocol = match protocol {
                Protocol::Tcp => "tcp",
                Protocol::Udp => "udp",
            };
            format!("{port}/{protocol} ({service})")
        })
        .collect();
    Check::problem(
        ID,
        format!(
            "Something else listens on ports the stack needs: {}.",
            list.join(", ")
        ),
        format!(
            "Find it with: sudo ss -lntup 'sport = :{first}'. Stop it, or give the stack another \
             port."
        ),
    )
}
