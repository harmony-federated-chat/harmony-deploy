// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The texts about a [`Plan`].

use std::fmt::Write as _;

use crate::administrator::{Admin, Said};
use crate::apply::is_root;
use crate::managed::Action;
use crate::plan::{Firewall, Plan};
use crate::proxy::Kind;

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
    let tunnel = plan.proxy_kind == Kind::Tunnel;
    let mut s = if tunnel {
        "DNS records at your domain provider:\n".to_owned()
    } else {
        "DNS records (type A) to make at your domain provider:\n".to_owned()
    };
    for r in &plan.dns {
        let _ = writeln!(s, "  {:<34} {}", r.name, r.value);
    }
    s += if tunnel {
        "  The tunnel's records are of the type its provider says, and some providers make them\n  \
          themselves (cloudflared: cloudflared tunnel route dns <tunnel> <name>). Any other is type A.\n"
    } else {
        "  Only type A: the server has no IPv6 yet. Remove AAAA records of these names, they break\n  \
          the certificate or make all visitors look like one.\n"
    };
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
    if plan.proxy_steps.is_some() && !tunnel {
        s += "  Those for the web (80 and 443) are your proxy's.\n";
    }
    s
}

/// The rules that keep everybody but the proxy away from the services. They have to be there
/// before the server starts.
pub fn firewall(f: &Firewall, podman: bool) -> String {
    let ports = [f.at.harmony.port(), f.at.pocket_id.port()];
    let mut s = format!(
        "FIRST, before the server starts: let only your proxy ({}) reach ports {} and {}.\n\
         Anybody else who does can pretend to be somebody else, and at the first start can become\n\
         the administrator.",
        f.allowed.join(", "),
        ports[0],
        ports[1]
    );
    if podman {
        s += " In the firewall of this machine (ufw, firewalld), allow these two ports\n\
              only from there. Podman as root goes past those two: then use the firewall between\n\
              the machines, or a listen address only the proxy can reach.\n";
        return s;
    }
    s += " Docker goes past ufw and firewalld, so it needs rules of its\n\
          own (as root, with docker running; put them where they run after each start of docker):\n";
    let to = if f.at.harmony.ip().is_unspecified() {
        String::new()
    } else {
        format!(" --ctorigdst {}", f.at.harmony.ip())
    };
    for port in ports {
        // The state DNAT: only what comes in through a published port, not what containers ask
        // of other machines.
        let rule = |from: &str, then: &str| {
            format!(
                "  iptables -I DOCKER-USER{from} -p tcp -m conntrack --ctstate DNAT \
                 --ctdir ORIGINAL{to} --ctorigdstport {port} -j {then}\n"
            )
        };
        // -I puts each before the last, so the one for everybody comes first.
        s += &rule("", "DROP");
        for p in &f.allowed {
            s += &rule(&format!(" -s {p}"), "RETURN");
        }
    }
    s += "If iptables says that there is no such chain, these rules do not work with your docker: do\n\
          not start the server then. Rules for an earlier proxy or port stay until you remove them\n\
          (iptables -S DOCKER-USER shows all; -D instead of -I removes one).\n";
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
    /// Why it cannot be told which engine runs the server. Then no command names one: it could
    /// start a second server on the same data.
    pub unclear: Option<&'a str>,
    /// What the server said after it was started.
    pub said: Option<&'a Said>,
}

/// The administrator's address, when it can be said.
pub fn address(admin: &Admin) -> String {
    match (admin.address(), &admin.wanted) {
        (Some(address), Some(wanted)) if admin.other => format!(
            "You chose the username {wanted}, but the server made another one.\n\
             Your address: {address}\n"
        ),
        (Some(address), _) => format!("Your address: {address}\n"),
        (None, _) => "Your username is seen in Pocket ID: Administration, Users.\n".into(),
    }
}

/// The server has no administrator: why, and how to set another name.
pub fn failure(why: &str, admin: &Admin) -> String {
    let mut s = format!("The administrator is not set up: {why}");
    if !admin.marked && admin.wanted.is_some() {
        s += "\nFor another username: harmony-deploy init --up --admin-username <name>, or change \
              Username in the wizard.";
    }
    s
}

/// The command for another sign-in link of the administrator. `container`: Pocket ID's, when it
/// runs; without it compose finds it, from the stack's folder.
pub fn new_link(plan: &Plan, engine: &str, container: Option<&str>, login: &str) -> String {
    let exec = match container {
        Some(name) => format!("{engine} exec {name}"),
        None => format!("{engine} compose exec {}", plan.pocket_id_service),
    };
    format!("{exec} /app/pocket-id one-time-access-token {login}")
}

/// How to start, and how to sign in the first time.
pub fn next_steps(plan: &Plan, start: &Start) -> String {
    let engine = start.engine;
    let mut s = String::new();
    if start.done {
        s += "Started.\n";
    } else if let Some(why) = start.unclear {
        let _ = writeln!(
            s,
            "No command to start it is named here, because it cannot be told which engine runs \
             it.\n{why}"
        );
    } else {
        if let Some(f) = &plan.firewall {
            s += &firewall(f, start.podman);
        }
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
        if start.podman && !plan.new_folder || plan.renamed {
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
    if let Some(steps) = &plan.proxy_steps {
        let _ = write!(
            s,
            "Then your proxy (these steps are also in {}):\n{steps}",
            crate::snippets::STEPS
        );
    }
    let admin = start
        .said
        .map_or_else(|| plan.admin.clone(), |said| plan.admin.after(said));
    let failed = match start.said {
        Some(Said::Failed(why)) => Some(why),
        _ => None,
    };
    match failed {
        Some(why) => {
            let _ = writeln!(s, "{}", failure(why, &plan.admin));
        }
        None => s += &address(&admin),
    }
    if start.unclear.is_none() && failed.is_none() {
        let _ = writeln!(
            s,
            "The first time, get the link that makes you the administrator:\n  \
             {engine} compose logs {} | grep \"ADMIN SETUP\"\n\
             It is shown once. A new one: {}",
            plan.harmony_service,
            new_link(plan, engine, None, admin.login())
        );
    }
    s += "Keep a backup of .env: it holds the secrets, and they are made only once.\n";
    s
}

/// Where the old server went.
pub fn reset(done: &crate::ops::reset::Reset) -> String {
    let mut s = format!("The old server is in {}\n", done.aside.display());
    if !done.volumes.is_empty() {
        let _ = writeln!(s, "Its data is still in these volumes:");
        for v in &done.volumes {
            let _ = writeln!(s, "  {v}");
        }
        let _ = writeln!(s, "The new stack is called {}.", done.answers.project);
    }
    if let Some(backup) = &done.backup {
        let _ = writeln!(s, "The backup is {}", backup.display());
    }
    if let Some(token) = &done.token {
        let _ = writeln!(
            s,
            "Your Cloudflare API token went with it. Delete it if the old server does not come \
             back:\n  {}",
            token.display()
        );
    }
    let _ = write!(s, "How to go back is in {}", done.how_to_go_back.display());
    if let Some(left) = &done.left {
        let _ = write!(s, "\n{left}");
    }
    s
}
