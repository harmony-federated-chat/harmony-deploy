// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command line of harmony-deploy.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use harmony_deploy::answers::{Answers, Storage, VoiceMode};
use harmony_deploy::plan::{Allow, plan, saved_answers};
use harmony_deploy::proxy::Proxy;
use harmony_deploy::{Error, Result, apply::apply, net, render, report};

mod engine;

const DEFAULT_DIR: &str = "/opt/stacks/harmony";

/// Sets up a Harmony server. It writes plain compose files that you own.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write the files of a server into a folder, or bring them up to date. Safe to run again.
    Init(Box<Init>),
}

#[derive(Args)]
struct Init {
    /// A file with the answers, see examples/answers.toml. Without it, the answers saved in the
    /// folder are used. Flags and HARMONY_DEPLOY_* variables win over both.
    #[arg(long, value_name = "FILE", env = "HARMONY_DEPLOY_ANSWERS")]
    answers: Option<PathBuf>,
    /// Show what would be written, and write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Write without asking.
    #[arg(long, short)]
    yes: bool,
    /// Never ask: stop when a question would be needed.
    #[arg(long)]
    non_interactive: bool,
    /// Start the server afterwards (runs `compose up -d`).
    #[arg(long)]
    up: bool,
    /// The program for --up. Default: docker if it is installed, or else podman.
    #[arg(long, env = "HARMONY_DEPLOY_ENGINE")]
    engine: Option<String>,
    /// Allow another domain or sign-in name on an existing server. This breaks everybody's
    /// address and passkeys.
    #[arg(long)]
    change_domain: bool,
    #[command(flatten)]
    given: Given,
}

/// The answers as flags and variables.
#[derive(Args)]
#[command(next_help_heading = "Answers")]
struct Given {
    /// The folder of the stack [default: /opt/stacks/harmony]
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// The name people will use, for example example.org
    #[arg(long, env = "HARMONY_DEPLOY_DOMAIN")]
    domain: Option<String>,
    /// The email address of the first administrator
    #[arg(long, env = "HARMONY_DEPLOY_ADMIN_EMAIL")]
    admin_email: Option<String>,
    /// The name sign-in runs on [default: auth.<domain>]
    #[arg(long, env = "HARMONY_DEPLOY_AUTH_HOST")]
    auth_host: Option<String>,
    /// The server image
    #[arg(long, env = "HARMONY_DEPLOY_IMAGE")]
    image: Option<String>,
    /// The compose project name [default: the name of the folder]
    #[arg(long, env = "HARMONY_DEPLOY_PROJECT")]
    project: Option<String>,
    /// Where the data lives: data/ in the folder, or named volumes [default: bind]
    #[arg(long, env = "HARMONY_DEPLOY_STORAGE")]
    storage: Option<StorageArg>,
    /// May invite links create accounts? [default: true]
    #[arg(long, env = "HARMONY_DEPLOY_ALLOW_INVITE_SIGNUPS")]
    allow_invite_signups: Option<bool>,
    /// The bundled Caddy's port for HTTP [default: 80]
    #[arg(long, env = "HARMONY_DEPLOY_HTTP_PORT")]
    http_port: Option<u16>,
    /// The bundled Caddy's port for HTTPS [default: 443]
    #[arg(long, env = "HARMONY_DEPLOY_HTTPS_PORT")]
    https_port: Option<u16>,
    /// Voice with the bundled TURN server, without TURN, or no voice [default: coturn]
    #[arg(long, env = "HARMONY_DEPLOY_VOICE")]
    voice: Option<VoiceArg>,
    /// Public IPv4 address of this machine, for voice; several with commas
    #[arg(long, env = "HARMONY_DEPLOY_PUBLIC_IPS", value_delimiter = ',')]
    public_ips: Option<Vec<String>>,
    /// Voice and video, UDP and TCP [default: 7882]
    #[arg(long, env = "HARMONY_DEPLOY_SFU_PORT")]
    sfu_port: Option<u16>,
    /// The TURN server's name [default: turn.<domain>]
    #[arg(long, env = "HARMONY_DEPLOY_TURN_HOST")]
    turn_host: Option<String>,
    /// TURN, UDP and TCP [default: 3478]
    #[arg(long, env = "HARMONY_DEPLOY_TURN_PORT")]
    turn_port: Option<u16>,
    /// TURN over TLS [default: 5349]
    #[arg(long, env = "HARMONY_DEPLOY_TURNS_PORT")]
    turns_port: Option<u16>,
    /// The compose network with coturn, a private /24 [default: 10.213.77.0/24]
    #[arg(long, env = "HARMONY_DEPLOY_SUBNET")]
    subnet: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum StorageArg {
    Bind,
    Volumes,
}

#[derive(Clone, Copy, ValueEnum)]
enum VoiceArg {
    Coturn,
    Direct,
    Off,
}

impl Given {
    fn put_into(self, a: &mut Answers) {
        fn set<T>(to: &mut T, from: Option<T>) {
            if let Some(v) = from {
                *to = v;
            }
        }
        set(&mut a.domain, self.domain);
        set(&mut a.admin_email, self.admin_email);
        a.auth_host = self.auth_host.or(a.auth_host.take());
        set(&mut a.image, self.image);
        set(&mut a.project, self.project);
        let storage = self.storage.map(|s| match s {
            StorageArg::Bind => Storage::Bind,
            StorageArg::Volumes => Storage::Volumes,
        });
        set(&mut a.storage, storage);
        set(&mut a.allow_invite_signups, self.allow_invite_signups);
        if let Proxy::Caddy {
            http_port,
            https_port,
        } = &mut a.proxy
        {
            set(http_port, self.http_port);
            set(https_port, self.https_port);
        }
        let mode = self.voice.map(|v| match v {
            VoiceArg::Coturn => VoiceMode::Coturn,
            VoiceArg::Direct => VoiceMode::Direct,
            VoiceArg::Off => VoiceMode::Off,
        });
        set(&mut a.voice.mode, mode);
        set(&mut a.voice.public_ips, self.public_ips);
        set(&mut a.voice.sfu_port, self.sfu_port);
        a.voice.turn_host = self.turn_host.or(a.voice.turn_host.take());
        set(&mut a.voice.turn_port, self.turn_port);
        set(&mut a.voice.turns_port, self.turns_port);
        set(&mut a.voice.subnet, self.subnet);
    }
}

fn main() -> ExitCode {
    let Cmd::Init(init) = Cli::parse().command;
    match run(*init) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(mut init: Init) -> Result<()> {
    let from_file = init.answers.as_deref().map(Answers::load).transpose()?;
    let dir = init
        .given
        .dir
        .take()
        .or_else(|| from_file.as_ref()?.dir.clone())
        .unwrap_or_else(|| DEFAULT_DIR.into());
    let dir = std::path::absolute(&dir).map_err(|e| Error(format!("{}: {e}", dir.display())))?;
    let mut answers = match from_file {
        Some(a) => a,
        None => saved_answers(&dir)?.unwrap_or_default(),
    };
    let in_container = std::env::var_os("HARMONY_DEPLOY_CONTAINER").is_some();
    if in_container {
        check_container(&init, &dir)?;
    }
    init.given.put_into(&mut answers);
    answers.normalize();
    // The project gets its name from the folder, and that name is only known outside.
    if in_container
        && answers.project.is_empty()
        && net::is_mount(&dir)
        && !dir.join(render::COMPOSE).exists()
        && !init.dry_run
    {
        return Err(Error(
            "Give the stack a name with --project, for example the name of its folder. Two servers \
             on one machine need two names."
                .into(),
        ));
    }
    if answers.has_voice()
        && answers.voice.public_ips.is_empty()
        && let Some(ip) = net::public_ip()
    {
        println!("Using {ip}, the address of this machine, as the public address for voice.");
        answers.voice.public_ips.push(ip.to_string());
    }

    let allow = Allow {
        change_domain: init.change_domain,
    };
    let plan = plan(&dir, &answers, allow)?;
    print!("{}{}", report::changes(&plan), report::warnings(&plan));
    if init.dry_run {
        print!(
            "\n{}\nDry run: nothing was written.\n",
            report::network(&plan)
        );
        return Ok(());
    }

    let engine = engine::Engine::new(init.engine);
    if init.up {
        engine.check_project(&plan)?;
    }
    let changed = plan.has_changes();
    if changed {
        if !init.yes {
            confirm(init.non_interactive)?;
        }
        apply(&plan)?;
        println!("Written.");
    }
    print!("{}", report::conflicts(&plan));
    if init.up {
        if plan.conflicts().next().is_some() {
            return Err(Error(
                "Not started: merge the .new files first, then run again.".into(),
            ));
        }
        engine.up(&plan)?;
    }
    if changed || init.up {
        print!(
            "\n{}\n{}",
            report::network(&plan),
            report::next_steps(
                &plan,
                &report::Start {
                    engine: engine.name(),
                    podman: engine.is_podman(),
                    done: init.up,
                    in_container,
                }
            )
        );
    }
    Ok(())
}

/// What only goes wrong in a container: it sees neither the engine nor the folder of the host.
fn check_container(init: &Init, dir: &Path) -> Result<()> {
    if init.up {
        return Err(Error(
            "In a container harmony-deploy cannot start the server. Run it without --up, and use \
             the command it prints."
                .into(),
        ));
    }
    if init.dry_run {
        return Ok(());
    }
    if !net::is_mounted(dir) {
        return Err(Error(format!(
            "{0} is inside this container, so the files and their secrets would vanish with it. \
             Nothing was written.\n\
             Mount the folder of the stack: -v <its folder on this machine>:{0}",
            dir.display()
        )));
    }
    Ok(())
}

fn confirm(non_interactive: bool) -> Result<()> {
    if non_interactive || !std::io::stdin().is_terminal() {
        return Err(Error(
            "Nothing was written. Add --yes to write these files without a question.".into(),
        ));
    }
    print!("Write these files? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error(format!("Could not read your answer: {e}")))?;
    if matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(Error("Nothing was written.".into()))
    }
}
