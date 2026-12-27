// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy dns`: makes the server's DNS records at Cloudflare.

use std::fs::Permissions;
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use clap::{Args, Parser};
use harmony_deploy::cloudflare::{Cloudflare, check_token};
use harmony_deploy::dns::{self, Names, TOKEN_FILE, Target};
use harmony_deploy::{Error, Result, answers, plan};

use crate::maintain::{self, CANCEL};
use crate::proxy_cmd::{ask, hidden, say, yes};

const TOKEN: &str = "HARMONY_DEPLOY_CLOUDFLARE_TOKEN";

/// Makes the DNS records of this server at Cloudflare.
///
/// It shows what it would do first. Records that somebody else made are only changed or deleted
/// after a question of their own, and other names are never touched. It needs an API token with
/// Zone:Read and DNS:Edit for the one zone: asked for, or in the variable
/// HARMONY_DEPLOY_CLOUDFLARE_TOKEN, or in a file.
#[derive(Args)]
pub struct Dns {
    /// The folder of the server. Default: /opt/stacks/harmony or /opt/harmony
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// Where the web names lead: an IP address, or a name such as that of a proxy elsewhere.
    /// It becomes public
    #[arg(long, value_name = "ADDRESS|NAME", env = "HARMONY_DEPLOY_DNS_TARGET")]
    target: Option<String>,
    /// A file with the API token
    #[arg(
        long,
        value_name = "FILE",
        env = "HARMONY_DEPLOY_CLOUDFLARE_TOKEN_FILE",
        hide_env_values = true
    )]
    token_file: Option<PathBuf>,
    /// Do it without asking, except to records that somebody else made
    #[arg(long, short)]
    yes: bool,
}

/// As the wizard starts it: everything is asked for.
pub fn after_wizard(dir: &Path) -> Result<()> {
    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        dns: Dns,
    }
    let args = ["dns".into(), "--dir".into(), dir.as_os_str().to_owned()];
    dns(Command::parse_from(args).dns)
}

fn read(file: &Path) -> Result<String> {
    std::fs::read_to_string(file)
        .map_err(|e| Error(format!("Could not read {}: {e}", file.display())))
}

fn others_can_read(file: &Path) -> bool {
    std::fs::metadata(file).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

pub fn dns(args: Dns) -> Result<()> {
    maintain::listen()?;
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| super::default_dir(Path::new("/opt")));
    let Some(answers) = plan::saved_answers(&dir)? else {
        return Err(Error(format!(
            "{} has no {}. Set up the server first, or give its folder with --dir.",
            dir.display(),
            answers::FILE
        )));
    };
    let terminal = std::io::stdin().is_terminal();
    let names = Names::of(&answers);
    let target = match &args.target {
        Some(target) => Some(Target::parse(target)?),
        None if !names.need_target() => None,
        None if terminal => {
            say("DNS records are public: anybody can look up where your names lead.");
            let default = names.default.as_ref().map(Target::content);
            let shown = default
                .as_ref()
                .map_or(String::new(), |d| format!(" [{d}]"));
            let typed = ask(&format!(
                "Where should the web names lead? An IP address or a name{shown}: "
            ))?;
            Some(Target::parse(if typed.is_empty() {
                default.as_deref().unwrap_or_default()
            } else {
                &typed
            })?)
        }
        None => {
            return Err(Error(
                "Without a terminal, say where the web names lead with --target. It becomes \
                 public."
                    .into(),
            ));
        }
    };

    let kept = dir.join(TOKEN_FILE);
    let mut typed = false;
    let token = if let Some(file) = &args.token_file {
        if others_can_read(file) {
            say(&format!(
                "Warning: others can read the token in {}.",
                file.display()
            ));
        }
        read(file)?
    } else if let Ok(token) = std::env::var(TOKEN) {
        token
    } else if kept.exists() {
        if others_can_read(&kept) {
            say(&format!(
                "{} held a token that others can read. It is closed to them now.",
                kept.display()
            ));
            std::fs::set_permissions(&kept, Permissions::from_mode(0o600))
                .map_err(|e| Error(format!("Could not close {}: {e}", kept.display())))?;
        }
        read(&kept)?
    } else if terminal {
        typed = true;
        hidden("Cloudflare API token (Zone:Read and DNS:Edit for the zone): ")?
    } else {
        return Err(Error(format!(
            "Without a terminal, give the API token in {TOKEN} or with --token-file."
        )));
    };
    let token = check_token(&token)?;
    let elsewhere = std::env::var("HARMONY_DEPLOY_CLOUDFLARE_API").ok();
    let cloudflare = Cloudflare::new(token.clone(), elsewhere.as_deref())?;

    let found = dns::read(&cloudflare, &names, target.as_ref())?;
    say(found.text().trim_end());
    let mut declined = Vec::new();
    let foreign = found.foreign();
    if found.has_changes() {
        if !terminal && !args.yes {
            return Err(Error(
                "Nothing was changed. Add --yes to do this without a question.".into(),
            ));
        }
        if args.yes && !foreign.is_empty() {
            return Err(Error(
                "Nothing was changed: --yes does not cover records that somebody else made. Run \
                 this without --yes to decide about each."
                    .into(),
            ));
        }
        for (name, what) in foreign {
            if !yes(&format!(
                "{name} has a record that harmony-deploy did not make: {what}. Change it? [y/N] "
            ))? {
                declined.push(name);
            }
        }
        if !args.yes && found.has_own_changes() && !yes("Do this? [y/N] ")? {
            return Err(Error("Nothing was changed.".into()));
        }
    }
    let wrong = dns::apply(&cloudflare, &found, &declined, &|| {
        CANCEL.load(Ordering::Relaxed)
    });
    // Looked at again, to say whether it is as it should be now.
    let written = found.has_changes();
    let after = if written {
        dns::read(&cloudflare, &names, target.as_ref())
    } else {
        Ok(found)
    };
    // Somebody who has pressed Ctrl-C is not asked anything more.
    if typed && terminal && !args.yes && after.is_ok() && !CANCEL.load(Ordering::Relaxed) {
        let question = format!(
            "Keep the token in {} (only you can read it) for next time? [y/N] ",
            kept.display()
        );
        // Ctrl-C here is a no: what was written is written.
        if yes(&question).unwrap_or(false)
            && let Err(e) = dns::keep_token(&dir, &token)
        {
            say(&e.0);
        }
    }
    let left = match &after {
        Ok(after) => wrong + &after.left(&declined),
        Err(e) => format!("{wrong}Could not look at the records again: {e}\n"),
    };
    if !left.is_empty() {
        return Err(Error(left.trim_end().to_owned()));
    }
    say(if written {
        "All records are as they should be."
    } else {
        "Nothing to change."
    });
    Ok(())
}
