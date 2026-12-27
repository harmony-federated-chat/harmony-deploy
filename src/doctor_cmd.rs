// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy doctor`: prints what [`harmony_deploy::doctor`] finds.

use std::io::{IsTerminal, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Args;
use harmony_deploy::doctor::sources::Sources;
use harmony_deploy::doctor::system::{Containers, Resolver, Sockets, System};
use harmony_deploy::doctor::{Group, Report, Status, http, run};
use harmony_deploy::plan::project;
use harmony_deploy::{Error, Result};

#[derive(Args)]
pub struct Doctor {
    /// The stack's folder.
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// docker, podman or a path. Default: the one that has the stack.
    #[arg(long)]
    engine: Option<String>,
    /// Print the result as JSON, for programs. Read it before you show it to others: it has your
    /// names and addresses.
    #[arg(long)]
    json: bool,
    /// Trust this certificate authority too (PEM), for one of your own.
    #[arg(long, value_name = "FILE")]
    ca: Option<PathBuf>,
    /// For tests: NAME=ADDRESS instead of asking DNS.
    #[arg(long, hide = true, value_parser = pinned)]
    resolve: Vec<(String, IpAddr)>,
    /// For tests: ADDRESS:PORT=ADDRESS:PORT connects to the second instead of the first.
    #[arg(long, hide = true, value_parser = elsewhere)]
    connect: Vec<(SocketAddr, SocketAddr)>,
}

fn pinned(s: &str) -> std::result::Result<(String, IpAddr), String> {
    let (name, ip) = s.split_once('=').ok_or("NAME=ADDRESS")?;
    Ok((name.to_owned(), ip.parse().map_err(|_| "not an address")?))
}

fn elsewhere(s: &str) -> std::result::Result<(SocketAddr, SocketAddr), String> {
    let (from, to) = s.split_once('=').ok_or("ADDRESS:PORT=ADDRESS:PORT")?;
    let parse = |a: &str| a.parse().map_err(|_| "not an address and port");
    Ok((parse(from)?, parse(to)?))
}

/// 0 without problems, 1 with, 2 when it could not look.
pub fn command(args: Doctor, default_dir: PathBuf) -> ExitCode {
    match look(args, default_dir) {
        Ok(false) => ExitCode::SUCCESS,
        Ok(true) => ExitCode::from(1),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}

fn look(args: Doctor, default_dir: PathBuf) -> Result<bool> {
    if std::env::var_os("HARMONY_DEPLOY_CONTAINER").is_some() {
        return Err(Error(
            "In a container harmony-deploy sees neither the engine nor the machine. Run doctor \
             with the program on the machine itself."
                .into(),
        ));
    }
    let dir = args.dir.unwrap_or(default_dir);
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let resolver = Resolver {
        pinned: args.resolve,
    };
    let client = http::Client::new(args.ca.as_deref(), args.connect)?;
    let project = project(&dir).unwrap_or_default();
    // What was asked before this may still take a while: about a minute for everything.
    let until = Instant::now() + Duration::from_secs(40);
    let engine = Containers::new(args.engine.as_deref(), &dir, &project, until);
    let sources = Sources {
        dns: &resolver,
        http: &client,
        wire: &Sockets,
        engine: &engine,
        clock: &System,
        host: &System,
        until,
    };
    let terminal = std::io::stderr().is_terminal() && !args.json;
    let report = run(&dir, &sources, &|group| {
        if terminal {
            eprint!("\r\x1b[KChecking {} ...", title(group).to_lowercase());
            let _ = std::io::stderr().flush();
        }
    })?;
    if terminal {
        eprint!("\r\x1b[K");
    }
    if args.json {
        let json = serde_json::to_string_pretty(&report);
        println!("{}", json.map_err(|e| Error(e.to_string()))?);
    } else {
        print(&report);
    }
    Ok(report.has_problems())
}

fn title(group: Group) -> &'static str {
    match group {
        Group::Folder => "Folder",
        Group::Services => "Services",
        Group::Machine => "Machine",
        Group::Names => "Names",
        Group::Web => "Web",
        Group::Voice => "Voice",
    }
}

fn print(report: &Report) {
    let mut last = None;
    for check in &report.checks {
        if last != Some(check.group) {
            println!("\n{}", title(check.group));
            last = Some(check.group);
        }
        let mark = match check.status {
            Status::Ok => "ok",
            Status::Note => "note",
            Status::Problem => "PROBLEM",
            Status::Unknown => "not checked",
        };
        println!(
            "  {mark:<12}{}",
            check.message.replace('\n', "\n              ")
        );
        if let Some(fix) = &check.fix {
            println!(
                "              -> {}",
                fix.replace('\n', "\n                 ")
            );
        }
    }
    let count = |s| report.checks.iter().filter(|c| c.status == s).count();
    println!(
        "\nProblems: {}. Notes: {}. Could not check: {}.",
        count(Status::Problem),
        count(Status::Note),
        count(Status::Unknown)
    );
}
