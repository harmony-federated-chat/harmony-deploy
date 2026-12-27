// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy proxy`: sets up Nginx Proxy Manager for a folder, through its API.

use std::io::{IsTerminal, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use clap::{Args, Parser};
use harmony_deploy::npm::{self, Address, Api};
use harmony_deploy::proxy::{Kind, Software};
use harmony_deploy::snippets::npm_hosts;
use harmony_deploy::{Error, Result, answers, plan};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};

use crate::maintain::{self, CANCEL};

const PASSWORD: &str = "HARMONY_DEPLOY_NPM_PASSWORD";

/// Sets up Nginx Proxy Manager for this server through its API.
///
/// It makes the hosts, their certificates and Advanced texts. It shows what it would do first,
/// leaves hosts of others alone and deletes nothing. The sign-in is not saved. The password is
/// asked for, or in the variable HARMONY_DEPLOY_NPM_PASSWORD, or in a file.
#[derive(Args)]
pub struct Proxy {
    /// The folder of the server. Default: /opt/stacks/harmony or /opt/harmony
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// The web page of Nginx Proxy Manager, such as 192.168.1.2:81
    #[arg(
        long,
        value_name = "URL",
        env = "HARMONY_DEPLOY_NPM_URL",
        hide_env_values = true
    )]
    npm_url: Option<String>,
    /// The email you sign in to it with
    #[arg(
        long,
        value_name = "EMAIL",
        env = "HARMONY_DEPLOY_NPM_EMAIL",
        hide_env_values = true
    )]
    npm_email: Option<String>,
    /// A file with the password
    #[arg(
        long,
        value_name = "FILE",
        env = "HARMONY_DEPLOY_NPM_PASSWORD_FILE",
        hide_env_values = true
    )]
    npm_password_file: Option<PathBuf>,
    /// The address of this machine that Nginx Proxy Manager reaches, when the server listens on
    /// all of them
    #[arg(long, value_name = "ADDRESS")]
    forward_to: Option<IpAddr>,
    /// Send the password over HTTP also to an address on the internet
    #[arg(long)]
    allow_plain_http: bool,
    /// Do it without asking. This accepts the terms of Let's Encrypt for new certificates
    #[arg(long, short)]
    yes: bool,
}

/// As the wizard starts it: everything is asked for.
pub fn after_wizard(dir: &Path) -> Result<()> {
    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        proxy: Proxy,
    }
    let args = ["proxy".into(), "--dir".into(), dir.as_os_str().to_owned()];
    proxy(Command::parse_from(args).proxy)
}

pub fn proxy(args: Proxy) -> Result<()> {
    maintain::listen()?;
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| super::default_dir(Path::new("/opt")));
    let Some(mut answers) = plan::saved_answers(&dir)? else {
        return Err(Error(format!(
            "{} has no {}. Set up the server first, or give its folder with --dir.",
            dir.display(),
            answers::FILE
        )));
    };
    if answers.proxy.software != Some(Software::NginxProxyManager) {
        return Err(Error(format!(
            "The proxy of {} is not Nginx Proxy Manager. See proxy/steps.txt there.",
            dir.display()
        )));
    }
    if answers.project.is_empty() {
        answers.project = plan::project(&dir)?;
    }
    let terminal = std::io::stdin().is_terminal();
    if answers
        .proxy
        .publish()
        .is_some_and(|p| p.harmony.ip().is_unspecified())
    {
        let to = match args.forward_to {
            Some(to) => to,
            None if terminal => ask("Address of this machine that Nginx Proxy Manager reaches: ")?
                .parse()
                .map_err(|_| Error("That is no IP address.".into()))?,
            None => {
                return Err(Error(
                    "Give the address of this machine that Nginx Proxy Manager reaches with \
                     --forward-to."
                        .into(),
                ));
            }
        };
        answers.proxy.listen = Some(to);
    }
    if answers.proxy.kind == Kind::Host {
        say("127.0.0.1 only works when Nginx Proxy Manager runs with network_mode: host.");
    }

    let missing = |what: &str| Error(format!("Without a terminal, give {what}."));
    let url = match args.npm_url {
        Some(url) => url,
        None if terminal => ask("Address of Nginx Proxy Manager (such as 192.168.1.2:81): ")?,
        None => {
            return Err(missing(
                "its address with --npm-url or HARMONY_DEPLOY_NPM_URL",
            ));
        }
    };
    let address = Address::parse(&url)?;
    if address.is_plain_over_internet() && !args.allow_plain_http {
        let warning = format!(
            "{} is on the internet, and with http the password goes there unencrypted.",
            address.host()
        );
        if !terminal || !yes(&format!("{warning} Send it anyway? [y/N] "))? {
            return Err(Error(format!(
                "{warning} Nothing was sent. Use https, or add --allow-plain-http."
            )));
        }
    }
    let email = match args.npm_email {
        Some(email) => email,
        None if terminal => ask("Email: ")?,
        None => {
            return Err(missing(
                "the email with --npm-email or HARMONY_DEPLOY_NPM_EMAIL",
            ));
        }
    };
    let password = if let Some(file) = &args.npm_password_file {
        let text = std::fs::read_to_string(file)
            .map_err(|e| Error(format!("Could not read {}: {e}", file.display())))?;
        text.trim_end_matches(['\r', '\n']).to_owned()
    } else if let Ok(password) = std::env::var(PASSWORD) {
        password
    } else if terminal {
        hidden("Password: ")?
    } else {
        return Err(missing(
            "the password in HARMONY_DEPLOY_NPM_PASSWORD or with --npm-password-file",
        ));
    };
    let mut api = Api::new(address)?;
    api.sign_in(&email, &password, &mut || {
        if !terminal {
            return Err(Error(
                "This account asks for a second factor, so it cannot be used unattended. Run \
                 harmony-deploy proxy in a terminal."
                    .into(),
            ));
        }
        ask("Code of the second factor: ")
    })?;

    let found = npm::plan(&api, &npm_hosts(&answers))?;
    say(found.text().trim_end());
    if found.has_changes() && !args.yes {
        if !terminal {
            return Err(Error(
                "Nothing was written. Add --yes to do this without a question.".into(),
            ));
        }
        if !yes("Do this? [y/N] ")? {
            return Err(Error("Nothing was written.".into()));
        }
    }
    let outcome = npm::apply(&api, &found, &|| CANCEL.load(Ordering::Relaxed), &|text| {
        say(text)
    });
    if !outcome.done.is_empty() {
        say(outcome.done.trim_end());
    }
    if !outcome.left.is_empty() {
        return Err(Error(outcome.left.trim_end().to_owned()));
    }
    if !found.has_changes() {
        say("Nothing to change.");
    }
    Ok(())
}

/// The terminal may be gone.
pub(crate) fn say(text: &str) {
    let _ = writeln!(std::io::stdout(), "{text}");
}

pub(crate) fn ask(question: &str) -> Result<String> {
    Ok(maintain::read_answer(question)?.trim().to_owned())
}

pub(crate) fn yes(question: &str) -> Result<bool> {
    Ok(matches!(&*ask(question)?.to_lowercase(), "y" | "yes"))
}

/// A line that is not shown while it is typed.
pub(crate) fn hidden(question: &str) -> Result<String> {
    let failed = |e: rustix::io::Errno| Error(format!("Could not hide what you type: {e}"));
    let stdin = std::io::stdin();
    let before = tcgetattr(&stdin).map_err(failed)?;
    let mut quiet = before.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    tcsetattr(&stdin, OptionalActions::Now, &quiet).map_err(failed)?;
    let line = maintain::read_answer(question);
    let restored = tcsetattr(&stdin, OptionalActions::Now, &before).map_err(failed);
    say("");
    restored?;
    Ok(line?.trim_end_matches(['\r', '\n']).to_owned())
}
