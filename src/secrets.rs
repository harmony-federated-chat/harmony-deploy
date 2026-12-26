// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The stack's secrets. They live only in `.env`, are made once, and are never shown.

use std::collections::BTreeMap;

use base64::Engine as _;

use crate::env_file::Entry;
use crate::{Error, Result};

/// A secret: its variable, and whether existing data is useless without it.
pub struct Kind {
    pub key: &'static str,
    pub tied_to_data: bool,
    make: fn(&[u8; 32]) -> String,
}

pub const ALL: [Kind; 4] = [
    Kind {
        key: "POSTGRES_PASSWORD",
        tied_to_data: true,
        make: hex,
    },
    Kind {
        key: "POCKET_ID_ENCRYPTION_KEY",
        tied_to_data: true,
        make: |b| base64::engine::general_purpose::STANDARD.encode(b),
    },
    Kind {
        key: "POCKET_ID_API_KEY",
        tied_to_data: false,
        make: hex,
    },
    Kind {
        key: "TURN_SECRET",
        tied_to_data: false,
        make: hex,
    },
];

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// All secrets by variable name, as they are written in `.env`: with quotes, if they have them.
pub struct Secrets(BTreeMap<&'static str, String>);

impl Secrets {
    /// Keeps the ones in `env` and makes the others. When `has_data` is set, one that the data
    /// depends on must not be missing.
    pub fn from_env(env: &[Entry], has_data: bool) -> Result<Self> {
        let mut all = BTreeMap::new();
        for kind in &ALL {
            let value = match env
                .iter()
                .rfind(|e| e.key == kind.key && !e.value.is_empty())
            {
                Some(e) => e.raw.clone(),
                None if has_data && kind.tied_to_data => {
                    return Err(Error(format!(
                        "{} is missing from .env, and the data of this server cannot be opened \
                         without it. A new one would not fit.\n\
                         Put the .env file back from your backup and run again.\n\
                         If this server was never started, delete compose.yaml, \
                         harmony-deploy.toml and the data yourself and run again.",
                        kind.key
                    )));
                }
                None => {
                    let mut bytes = [0; 32];
                    getrandom::fill(&mut bytes)
                        .map_err(|e| Error(format!("The system gave no random numbers: {e}")))?;
                    (kind.make)(&bytes)
                }
            };
            all.insert(kind.key, value);
        }
        Ok(Self(all))
    }

    pub fn get(&self, key: &str) -> &str {
        &self.0[key]
    }
}

/// A file other than `.env` for diffs: hides what looks like a secret that somebody wrote into
/// it, unless the line is in `generated`, our own version.
pub fn redact(text: &str, generated: &str) -> String {
    text.lines()
        .map(|line| {
            if generated.lines().any(|g| g == line) {
                format!("{line}\n")
            } else {
                hide(line) + "\n"
            }
        })
        .collect()
}

/// Whether a variable or a setting with this name may hold a secret.
pub(crate) fn is_name_of_one(name: &str) -> bool {
    let name = name.to_lowercase();
    ["pass", "secret", "token", "key", "credential"]
        .iter()
        .any(|w| name.contains(w))
}

fn hide(line: &str) -> String {
    if let Some(at) = line.find([':', '=']) {
        let (name, value) = (&line[..at], line[at + 1..].trim());
        if is_name_of_one(name)
            && !value.is_empty()
            && !value.trim_start_matches(['"', '\'']).starts_with("${")
        {
            return format!("{} <hidden>", &line[..=at]);
        }
    }
    // user:password@ in an address.
    if let Some((scheme, rest)) = line.split_once("://")
        && let Some((user, host)) = rest.rsplit_once('@')
        && user.contains(':')
    {
        return format!("{scheme}://<hidden>@{host}");
    }
    line.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_secrets_are_kept() {
        let env = crate::env_file::entries("POSTGRES_PASSWORD='old'\n");
        let s = Secrets::from_env(&env, false).unwrap();
        assert_eq!(s.get("POSTGRES_PASSWORD"), "'old'");
        assert_eq!(s.get("TURN_SECRET").len(), 64);
        assert!(Secrets::from_env(&env, true).is_err());
    }

    #[test]
    fn redacted() {
        let ours = "KEY: ours\n";
        let text = "KEY: ours\nPORT: 1\nSMTP_PASSWORD: abc\n  - API_KEY=abc\nKEY: ${KEY:?}\nA: smtp://me:abc@host\n";
        assert_eq!(
            redact(text, ours),
            "KEY: ours\nPORT: 1\nSMTP_PASSWORD: <hidden>\n  - API_KEY= <hidden>\nKEY: ${KEY:?}\nA: smtp://<hidden>@host\n"
        );
    }
}
