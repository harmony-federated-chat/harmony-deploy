// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy` without a command: the wizard, with the flags of `init` filled in.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, Command, builder::NonEmptyStringValueParser};
use harmony_deploy::memory::Memory;
use harmony_deploy::settings::SETTINGS;
use harmony_deploy::wizard::{From, Given, Wizard};
use harmony_deploy::work::Threads;
use harmony_deploy::{Error, Result, answers, tui};

/// Whether these arguments (without the program's name) are for the wizard and not a command.
pub fn is_for_wizard(args: &[OsString]) -> bool {
    let own = ["-h", "--help", "-V", "--version"];
    args.first()
        .and_then(|a| a.to_str())
        .is_none_or(|first| first.starts_with('-') && !own.contains(&first))
}

/// The flags of `init` as plain text: a bad value is shown at its field, and does not stop the
/// wizard.
fn command() -> Command {
    let flags = super::Given::augment_args(Command::new("harmony-deploy"));
    flags
        .mut_args(|a| a.value_parser(NonEmptyStringValueParser::new()))
        .arg(
            clap::Arg::new("engine")
                .long("engine")
                .env("HARMONY_DEPLOY_ENGINE"),
        )
        .override_usage("harmony-deploy [ANSWERS]\n       harmony-deploy <COMMAND>")
}

struct Asked {
    dir: Option<(PathBuf, From)>,
    engine: Option<String>,
    given: Vec<Given>,
}

fn asked(found: &ArgMatches) -> Asked {
    let command = command();
    let one = |id: &str| {
        let values: Vec<_> = found.get_many::<String>(id)?.map(String::as_str).collect();
        let from = match found.value_source(id)? {
            ValueSource::EnvVariable => {
                let arg = command.get_arguments().find(|a| a.get_id() == id)?;
                From::Variable(arg.get_env()?.to_string_lossy().into_owned())
            }
            _ => From::CommandLine,
        };
        Some((values.join(","), from))
    };
    let given = command.get_arguments().filter_map(|arg| {
        let flag = format!("--{}", arg.get_long()?);
        let field = SETTINGS.iter().find(|s| s.flag == flag)?.field;
        let (value, from) = one(arg.get_id().as_str())?;
        Some(Given { field, value, from })
    });
    Asked {
        dir: one("dir").map(|(dir, from)| (dir.into(), from)),
        engine: one("engine").map(|(engine, _)| engine),
        given: given.collect(),
    }
}

pub fn run() -> Result<()> {
    let asked = asked(&command().get_matches());
    if std::env::var_os("HARMONY_DEPLOY_CONTAINER").is_some() {
        return Err(Error(
            "The wizard does not work in a container: from there it sees neither this machine nor \
             docker or podman. Use the program itself, or give the answers to `init`, see `init \
             --help`."
                .into(),
        ));
    }
    let here = std::env::current_dir().ok();
    let here = here.filter(|d| d.join(answers::FILE).exists());
    let dir = asked.dir.or_else(|| Some((here?, From::Default)));
    let default = super::default_dir(Path::new("/opt"));
    let wizard = Wizard::new(dir, &default, asked.given, Memory::load())?;
    let dumb = std::env::var_os("TERM").is_none_or(|t| t.is_empty() || t == "dumb");
    if dumb || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        let missing = wizard.missing();
        return Err(Error(format!(
            "The wizard needs a terminal, and this is none. Nothing was written.\n{}\
             Without a terminal: harmony-deploy init --yes --dir {} and the answers as flags, \
             variables or a file (--answers). See harmony-deploy init --help.",
            if missing.is_empty() {
                String::new()
            } else {
                format!("Answers that are missing or wrong:\n{missing}")
            },
            wizard.dir.display()
        )));
    }
    let colours = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut app = tui::App::new(wizard, Box::new(Threads::new(asked.engine)), colours);
    tui::run(&mut app)?;
    // The terminal may be gone.
    let _ = std::io::stdout().write_all(app.last_words().as_bytes());
    // One of them at most.
    let proxy = app
        .wants_proxy()
        .map_or(Ok(()), crate::proxy_cmd::after_wizard)
        .and_then(|()| app.wants_dns().map_or(Ok(()), crate::dns_cmd::after_wizard));
    if app.has_no_administrator() {
        if let Err(e) = proxy {
            let _ = writeln!(std::io::stderr(), "{e}");
        }
        return Err(Error("The server has no administrator.".into()));
    }
    proxy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_has_its_flag() {
        let command = command();
        let flags: Vec<_> = command
            .get_arguments()
            .filter_map(|a| Some(format!("--{}", a.get_long()?)))
            .collect();
        for s in &SETTINGS {
            assert!(flags.iter().any(|f| f == s.flag), "{}", s.flag);
        }
        for f in flags
            .iter()
            .filter(|f| !["--dir", "--engine"].contains(&&***f))
        {
            assert!(SETTINGS.iter().any(|s| s.flag == f), "{f}");
        }
    }

    #[test]
    fn flags_are_taken_as_they_are() {
        let args = [
            "x",
            "--sfu-port",
            "many",
            "--public-ips",
            "192.0.2.1,b.example.org",
            "--listen-on-all",
            "--dir",
            "/srv/x",
        ];
        let asked = asked(&command().get_matches_from(args));
        let given: Vec<_> = asked.given.iter().map(|g| (g.field, &*g.value)).collect();
        assert_eq!(
            given,
            [
                ("proxy.listen_on_all", "true"),
                ("voice.public_ips", "192.0.2.1,b.example.org"),
                ("voice.sfu_port", "many"),
            ]
        );
        assert_eq!(asked.dir, Some(("/srv/x".into(), From::CommandLine)));
        let wizard = |a: &[&str]| is_for_wizard(&a.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(wizard(&[]) && wizard(&["--domain", "x"]));
        assert!(!wizard(&["init"]) && !wizard(&["--help"]) && !wizard(&["nonsense"]));
    }
}
