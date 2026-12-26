// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The texts about a [`Plan`].

use std::fmt::Write as _;

use crate::apply::is_root;
use crate::managed::Action;
use crate::plan::{Firewall, Plan};

/// What a run would change.
pub fn changes(plan: &Plan) -> String {
    let mut s = format!("Folder: {}\n", plan.dir.display());
    for f in &plan.files {
        let what = match f.action {
            Action::Create => "new",
            Action::Update => "changed",
            Action::Unchanged => continue,
            Action::KeepEdited if f.path.starts_with("config/caddy/") => {
                "edited by you, left alone (an edit counts after: compose restart caddy)"
            }
            Action::KeepEdited if f.path.starts_with("config/coturn/") => {
                "edited by you, left alone (an edit counts after: compose restart coturn)"
            }
            Action::KeepEdited if f.path.starts_with("config/turn-certificate/") => {
                "edited by you, left alone (an edit counts after: compose restart turn-certificate)"
            }
            Action::KeepEdited => "edited by you, left alone",
            Action::Conflict => "edited by you, left alone; the new version goes to",
        };
        let _ = write!(s, "  {:<30} {what}", f.path);
        if f.action == Action::Conflict {
            let _ = write!(s, " {}", f.target());
        }
        s.push('\n');
    }
    for d in &plan.new_dirs {
        let _ = writeln!(s, "  {:<30} new folder", format!("{d}/"));
    }
    for f in &plan.files {
        if plan.is_written(f) && !f.diff.is_empty() {
            let _ = write!(s, "\n{} -> new version:\n{}", f.path, f.diff);
            if !f.own.is_empty() {
                let _ = writeln!(s, "Your own lines come along: {}", f.own.join(", "));
            }
        }
    }
    if !plan.has_changes() {
        s += "Nothing to change.\n";
    }
    s
}

pub fn warnings(plan: &Plan) -> String {
    plan.warnings.iter().fold(String::new(), |mut s, w| {
        let _ = writeln!(s, "Note: {w}");
        s
    })
}

/// How to merge new versions of files the administrator edited.
pub fn conflicts(plan: &Plan) -> String {
    let mut s = String::new();
    for f in plan.conflicts() {
        let _ = writeln!(
            s,
            "You edited {0}, so the new version is in {1}. Copy your edits into {1}, then: mv {1} {0}{2}",
            f.path,
            f.target(),
            if f.own.is_empty() {
                ""
            } else {
                " (The lines you added are in it already.)"
            }
        );
    }
    if !s.is_empty() {
        s += "Do not start or restart the server before that: the files do not fit together yet.\n";
    }
    s
}

/// What the network needs: DNS records and open ports.
pub fn network(plan: &Plan) -> String {
    let mut s = "DNS records (type A) to make at your domain provider:\n".to_owned();
    for r in &plan.dns {
        let _ = writeln!(s, "  {:<34} {}", r.name, r.value);
    }
    s += "  Only type A: the server has no IPv6 yet. Remove AAAA records of these names, they break\n  \
          the certificate or make all visitors look like one.\n";
    if let Some(ip) = &plan.voice_ip
        && ip.parse::<std::net::Ipv4Addr>().is_ok()
    {
        let _ = writeln!(
            s,
            "  When {ip} changes (most home connections), change the records and run init again with\n  \
             the new --public-ips. Until then voice does not work from outside. Better: give\n  \
             --public-ips a name that follows the address (dynamic DNS)."
        );
    }
    if plan.ports.is_empty() {
        return s + "Ports to open for people on the internet: none on this machine.\n";
    }
    s += "Ports to open in the firewall, and to forward in the router if there is one:\n";
    for p in &plan.ports {
        let _ = writeln!(
            s,
            "  {:<34} {}",
            format!("{}/{}", p.number, p.protocol),
            p.purpose
        );
    }
    if plan.proxy_steps.is_some() {
        s += "  Those for the web (80 and 443) are your proxy's.\n";
    }
    s
}

/// The rules that keep everybody but the proxy away from the services.
fn firewall(f: &Firewall, podman: bool) -> String {
    let ports = [f.at.harmony.port(), f.at.pocket_id.port()];
    let mut s = format!(
        "Let only your proxy ({}) reach ports {} and {}. Anybody else who does can pretend to be\n\
         somebody else, and can open Pocket ID's setup.",
        f.allowed.join(", "),
        ports[0],
        ports[1]
    );
    if podman {
        s += " In the firewall of this machine (ufw, firewalld), allow\n\
              these two ports only from there. Podman as root goes past those two: then use the\n\
              firewall between the machines, or a listen address only the proxy can reach.\n";
        return s;
    }
    s += " Docker goes past ufw and firewalld, so it\n\
          needs rules of its own (as root; put them where they run after each start of docker):\n";
    for v6 in [false, true] {
        let ours = |p: &&String| p.contains(':') == v6;
        let all = f.at.harmony.ip().is_unspecified();
        if !all && f.at.harmony.is_ipv6() != v6 {
            continue;
        }
        let to = if all {
            String::new()
        } else {
            format!(" --ctorigdst {}", f.at.harmony.ip())
        };
        let program = if v6 { "ip6tables" } else { "iptables" };
        for port in ports {
            let rule = |from: &str, then: &str| {
                format!(
                    "  {program} -I DOCKER-USER{from} -p tcp -m conntrack --ctstate NEW \
                     --ctdir ORIGINAL{to} --ctorigdstport {port} -j {then}\n"
                )
            };
            // -I puts each before the last, so the one for everybody comes first.
            s += &rule("", "DROP");
            for p in f.allowed.iter().filter(ours) {
                s += &rule(&format!(" -s {p}"), "RETURN");
            }
        }
    }
    s
}

/// How the server is started.
pub struct Start<'a> {
    pub engine: &'a str,
    /// podman-compose cannot replace the containers of a running stack, so they have to be
    /// removed first.
    pub podman: bool,
    /// By `--up`, just now.
    pub done: bool,
    /// harmony-deploy itself runs in a container, so the folder has another name outside.
    pub in_container: bool,
}

/// How to start, and how to sign in the first time.
pub fn next_steps(plan: &Plan, start: &Start) -> String {
    let engine = start.engine;
    let mut s = String::new();
    if start.done {
        s += "Started.\n";
    } else {
        s += if plan.conflicts().next().is_some() {
            "When you have merged the .new files:\n"
        } else {
            "To start it, or to use the changes:\n"
        };
        if start.in_container {
            s += "  (in the folder you mounted, on the machine itself)\n";
        } else {
            let _ = writeln!(s, "  cd {}", plan.dir.display());
        }
        if start.podman && !plan.new_folder {
            let _ = writeln!(s, "  {engine} compose down --remove-orphans");
        }
        let _ = writeln!(
            s,
            "  {engine} compose up -d{}",
            if start.podman {
                ""
            } else {
                " --remove-orphans"
            }
        );
        if start.in_container && !start.podman {
            s += "  (with podman: run this again with --engine podman to see its commands)\n";
        }
    }
    if start.podman {
        s += "Once, so that the server is back after the machine restarts:\n";
        s += if is_root() {
            "  sudo systemctl enable podman-restart.service\n"
        } else {
            "  systemctl --user enable podman-restart.service\n  loginctl enable-linger\n"
        };
        s += "Without root, podman gives all visitors one address. They share the limits against\n\
              abuse, so one of them can use those up for all.\n";
    }
    if let Some(f) = &plan.firewall {
        s += &firewall(f, start.podman);
    }
    if let Some(steps) = &plan.proxy_steps {
        let _ = write!(
            s,
            "Then your proxy (these steps are also in {}):\n{steps}",
            crate::snippets::STEPS
        );
    }
    let _ = writeln!(
        s,
        "The first time, get the link that makes you the administrator:\n  \
         {engine} compose logs {} | grep \"ADMIN SETUP\"\n\
         Keep a backup of .env: it holds the secrets, and they are made only once.",
        plan.harmony_service
    );
    s
}
