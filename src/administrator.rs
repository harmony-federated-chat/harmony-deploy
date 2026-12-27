// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The administrator's account: what the server says about it, and what the folder keeps of that.

use std::fs;
use std::path::Path;

use crate::{Result, apply};

/// In the folder once the server has said that its administrator is there.
pub const MARK: &str = "administrator.txt";

/// What the server logs before it sets up sign-in. Lines before it are of an earlier start.
const STARTING: &str = "identity provider setup starting";
const READY: &str = "ADMIN READY: username=";
const FAILED: &str = "ADMIN FAILED: ";

/// What the server said after its last start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    /// The administrator is there, under this username.
    Made(String),
    /// There is none, and this is why.
    Failed(String),
    /// Nothing (yet): an older server image, or it is not that far.
    Nothing,
}

pub fn said(log: &str) -> Said {
    let log = log.rsplit_once(STARTING).map_or(log, |(_, after)| after);
    // A line that does not end yet may be half of one.
    let whole = log.rsplit_once('\n').map_or("", |(whole, _)| whole);
    let one = |line: &str| {
        if let Some((_, rest)) = line.split_once(READY) {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c))
                .collect();
            return (!name.is_empty()).then_some(Said::Made(name));
        }
        let (before, rest) = line.split_once(FAILED)?;
        // With `log_format = "json"` the reason is inside a string.
        let why = match before.trim_start().starts_with('{') {
            true => rest.split("\"}").next()?.replace("\\\"", "\""),
            false => rest.split('\x1b').next()?.to_owned(),
        };
        Some(Said::Failed(why.trim().to_owned()))
    };
    let found = whole.lines().rev().find_map(one);
    found.unwrap_or(Said::Nothing)
}

/// The username and the email address it was made for, if the server has ever said it.
pub fn mark(dir: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(dir.join(MARK)).ok()?;
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::to_owned)
    };
    Some((value("username=")?, value("email=")?))
}

pub(crate) fn write_mark(dir: &Path, username: &str, email: &str) -> Result<()> {
    if mark(dir).is_some_and(|(u, e)| u == username && e == email) {
        return Ok(());
    }
    let text = format!(
        "The administrator was made, so harmony-deploy no longer changes these. Leave it here.\n\
         username={username}\nemail={email}\n"
    );
    apply::write_note(dir, MARK, &text).map(|_| ())
}

/// What can be said about the account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Admin {
    pub domain: String,
    pub email: String,
    /// The username the folder asks for. `None`: it was set up before they were chosen here.
    pub wanted: Option<String>,
    /// The username the server has said, for this email address.
    pub made: Option<String>,
    /// Before the first start: the username the server is asked to make.
    pub planned: Option<String>,
    /// The server has said one before, so the names are fixed.
    pub marked: bool,
    /// The server made another one than was asked for.
    pub other: bool,
}

impl Admin {
    pub fn of(dir: &Path, domain: &str, email: &str, wanted: Option<&str>, started: bool) -> Self {
        let mark = mark(dir);
        let made = mark
            .as_ref()
            .filter(|(_, e)| e.eq_ignore_ascii_case(email))
            .map(|(u, _)| u.clone());
        Self {
            domain: domain.to_owned(),
            email: email.to_owned(),
            wanted: wanted.map(str::to_owned),
            planned: wanted
                .filter(|_| !started && mark.is_none())
                .map(str::to_owned),
            made,
            marked: mark.is_some(),
            other: false,
        }
    }

    /// Their address, when it can be said.
    pub fn address(&self) -> Option<String> {
        let name = self.made.as_ref().or(self.planned.as_ref())?;
        Some(format!("{name}@{}", self.domain))
    }

    /// What Pocket ID surely knows them by.
    pub fn login(&self) -> &str {
        self.made.as_deref().unwrap_or(&self.email)
    }

    /// With what the server said after a start.
    #[must_use]
    pub fn after(&self, said: &Said) -> Self {
        let mut new = self.clone();
        new.planned = None;
        match said {
            Said::Made(name) => {
                new.other = !self.marked
                    && self
                        .wanted
                        .as_ref()
                        .is_some_and(|w| !w.eq_ignore_ascii_case(name));
                new.made = Some(name.clone());
            }
            Said::Failed(_) => new.made = None,
            Said::Nothing => {}
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_of_this_start_counts() {
        let made = |log: &str| match said(log) {
            Said::Made(name) => Some(name),
            _ => None,
        };
        let start = "WARN identity provider setup starting\n";
        let ready = "WARN ADMIN READY: username=kim\n";
        assert_eq!(made(&format!("{start}{ready}")).as_deref(), Some("kim"));
        // Of an earlier start.
        assert_eq!(said(&format!("{ready}{start}")), Said::Nothing);
        // Half a line.
        assert_eq!(
            said(&format!("{start}WARN ADMIN READY: username=ki")),
            Said::Nothing
        );
        // The beginning of the log is gone.
        assert_eq!(made(ready).as_deref(), Some("kim"));
        let failed = "WARN ADMIN FAILED: Pocket ID answered 400 for /api/users\n";
        let why = Said::Failed("Pocket ID answered 400 for /api/users".into());
        assert_eq!(said(&format!("{start}{failed}")), why);
        let json = "{\"level\":\"WARN\",\"fields\":{\"message\":\"ADMIN FAILED: the username \\\"kim\\\" is taken\"}}\n";
        assert_eq!(
            said(json),
            Said::Failed("the username \"kim\" is taken".into())
        );
    }
}
