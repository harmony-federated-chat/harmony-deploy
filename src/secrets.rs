// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The stack's secrets. They live only in `.env`, are made once, and are never shown.

use std::collections::BTreeMap;

use base64::Engine as _;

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

/// All secrets by variable name.
pub struct Secrets(BTreeMap<&'static str, String>);

impl Secrets {
    /// Keeps the ones in `env` and makes the others. When `has_data` is set, one that the data
    /// depends on must not be missing.
    pub fn from_env(env: &BTreeMap<String, String>, has_data: bool) -> Result<Self> {
        let mut all = BTreeMap::new();
        for kind in &ALL {
            let value = match env.get(kind.key).filter(|v| !v.is_empty()) {
                Some(v) => v.clone(),
                None if has_data && kind.tied_to_data => {
                    return Err(Error(format!(
                        "{} is missing from .env, and the data of this server cannot be opened \
                         without it. A new one would not fit.\n\
                         Put the .env file back from your backup and run again.\n\
                         If this server was never started, delete compose.yaml and the data \
                         folder yourself and run again.",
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

/// `text` (an `.env` file) with the values of the secrets hidden, for diffs.
pub fn redact(text: &str) -> String {
    text.lines()
        .map(|line| {
            let name = line.split('=').next().unwrap_or_default();
            let name = name
                .trim()
                .trim_start_matches("export ")
                .trim_start_matches(['#', ' ']);
            if line.contains('=') && ALL.iter().any(|k| k.key == name.trim()) {
                format!("{}=<hidden>\n", name.trim())
            } else {
                format!("{line}\n")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_secrets_are_kept() {
        let env = BTreeMap::from([("POSTGRES_PASSWORD".to_owned(), "old".to_owned())]);
        let s = Secrets::from_env(&env, false).unwrap();
        assert_eq!(s.get("POSTGRES_PASSWORD"), "old");
        assert_eq!(s.get("TURN_SECRET").len(), 64);
        assert!(Secrets::from_env(&env, true).is_err());
    }

    #[test]
    fn redacted() {
        let text = "A=1\nTURN_SECRET=abc\n POSTGRES_PASSWORD = 'abc'\n#POCKET_ID_API_KEY=abc\nexport TURN_SECRET=abc\n";
        let out = redact(text);
        assert!(out.starts_with("A=1\n") && !out.contains("abc"), "{out}");
    }
}
