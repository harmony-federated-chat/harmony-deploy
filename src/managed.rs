// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Generated files carry a hash of their own content, so a later run knows whether somebody
//! edited them.

use sha2::{Digest, Sha256};

pub(crate) const MARK: &str = "# harmony-deploy-sha256: ";

/// What to do with one generated file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Create,
    Update,
    Unchanged,
    /// Edited by the administrator, and there is nothing new for it.
    KeepEdited,
    /// Edited by the administrator, and there is a new version: that goes to `<file>.new`.
    Conflict,
}

pub fn hash(body: &str) -> String {
    Sha256::digest(body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The whole file for a generated body.
pub fn wrap(body: &str) -> String {
    format!(
        "# Written by harmony-deploy from the answers in harmony-deploy.toml.\n\
         # You may edit this file: a later run sees that and keeps your version.\n\
         {MARK}{}\n{body}",
        hash(body)
    )
}

/// The hash in the header and the body after it.
pub(crate) fn split(text: &str) -> Option<(&str, &str)> {
    let start = if text.starts_with(MARK) {
        0
    } else {
        text.find(&format!("\n{MARK}"))? + 1
    };
    let rest = &text[start + MARK.len()..];
    let (hash, body) = rest.split_once('\n')?;
    Some((hash.trim(), body))
}

pub fn is_ours(text: &str) -> bool {
    split(text).is_some()
}

/// Compares the file that is there with the body it should have.
pub fn compare(existing: Option<&str>, body: &str) -> Action {
    let Some(existing) = existing else {
        return Action::Create;
    };
    let Some((written, current)) = split(existing) else {
        return Action::Conflict;
    };
    compare_body(written, current, body)
}

/// The same for a body `current` whose header says `written`.
pub(crate) fn compare_body(written: &str, current: &str, body: &str) -> Action {
    if current == body {
        Action::Unchanged
    } else if hash(current) == written {
        Action::Update
    } else if hash(body) == written {
        Action::KeepEdited
    } else {
        Action::Conflict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions() {
        let file = wrap("a\nb\n");
        assert_eq!(compare(None, "a\n"), Action::Create);
        assert_eq!(compare(Some(&file), "a\nb\n"), Action::Unchanged);
        assert_eq!(compare(Some(&file), "a\nc\n"), Action::Update);
        let edited = file.replace("\nb\n", "\nmine\n");
        assert_eq!(compare(Some(&edited), "a\nb\n"), Action::KeepEdited);
        assert_eq!(compare(Some(&edited), "a\nc\n"), Action::Conflict);
        // Merged by hand to the new version.
        assert_eq!(compare(Some(&edited), "a\nmine\n"), Action::Unchanged);
        assert_eq!(compare(Some("something else\n"), "a\n"), Action::Conflict);
        assert!(is_ours(&edited) && !is_ours("x\n"));
    }
}
