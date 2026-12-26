// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The texts about a [`Plan`].

use std::fmt::Write as _;

use crate::managed::Action;
use crate::plan::Plan;

/// What a run would change.
pub fn changes(plan: &Plan) -> String {
    let mut s = format!("Folder: {}\n", plan.dir.display());
    for f in &plan.files {
        let what = match f.action {
            Action::Create => "new",
            Action::Update => "changed",
            Action::Unchanged => continue,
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
    s += "Ports to open in the firewall, and to forward in the router if there is one:\n";
    for p in &plan.ports {
        let _ = writeln!(
            s,
            "  {:<34} {}",
            format!("{}/{}", p.number, p.protocol),
            p.purpose
        );
    }
    s
}

/// How to start, and how to sign in the first time. podman-compose cannot replace the containers
/// of a running stack, so they have to be removed first.
pub fn next_steps(plan: &Plan, engine: &str, podman: bool, started: bool) -> String {
    let mut s = String::new();
    if started {
        s += "Started. ";
    } else {
        let _ = write!(
            s,
            "{}:\n  cd {}\n{}",
            if plan.conflicts().next().is_some() {
                "When you have merged the .new files"
            } else {
                "To start it, or to use the changes"
            },
            plan.dir.display(),
            match (podman, plan.new_folder) {
                (true, true) => format!("  {engine} compose up -d\n"),
                (true, false) =>
                    format!("  {engine} compose down --remove-orphans\n  {engine} compose up -d\n"),
                (false, _) => format!("  {engine} compose up -d --remove-orphans\n"),
            }
        );
    }
    let _ = writeln!(
        s,
        "The first time, get the link that makes you the administrator:\n  \
         {engine} compose logs harmony | grep \"ADMIN SETUP\"\n\
         Keep a backup of .env: it holds the secrets, and they are made only once."
    );
    s
}
