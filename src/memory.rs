// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the wizard remembers outside the stack's folder: the last folder, and answers that have
//! not been written yet. No secrets: there is no answer that is one.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::answers::{self, Answers};
use crate::settings::{self, SETTINGS};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    #[serde(skip)]
    path: Option<PathBuf>,
    pub last: Option<PathBuf>,
    /// What nobody could read, because the terminal was gone.
    unread: Option<String>,
    /// When a folder's draft was kept, in nanoseconds since 1970.
    when: BTreeMap<String, i64>,
    /// By folder, then by the name of the setting.
    folders: BTreeMap<String, BTreeMap<String, String>>,
}

impl Memory {
    /// From `$XDG_STATE_HOME` or `~/.local/state`. A file that cannot be read is an empty one.
    pub fn load() -> Self {
        let home = || std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state"));
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        match state.or_else(home) {
            Some(state) => Self::at(&state.join("harmony-deploy/wizard.toml")),
            None => Self::default(),
        }
    }

    pub fn at(path: &Path) -> Self {
        let text = fs::read_to_string(path).unwrap_or_default();
        let read: Self = toml::from_str(&text).unwrap_or_default();
        Self {
            path: Some(path.to_owned()),
            ..read
        }
    }

    /// Reads the file again.
    pub fn again(&self) -> Self {
        self.path.as_deref().map(Self::at).unwrap_or_default()
    }

    /// The answers that were given for a folder and not written yet. When its files are newer,
    /// somebody has decided something else since.
    pub fn draft(&self, dir: &Path) -> BTreeMap<&'static str, String> {
        let name = dir.to_string_lossy();
        let written = fs::metadata(dir.join(answers::FILE)).and_then(|m| m.modified());
        if written.is_ok_and(|w| nanoseconds(w) > self.when.get(&*name).copied().unwrap_or(0)) {
            return BTreeMap::new();
        }
        let there = self.folders.get(&*name);
        SETTINGS
            .iter()
            .filter_map(|s| Some((s.field, there?.get(s.field)?.clone())))
            .collect()
    }

    /// Keeps the draft of a folder; an empty one is forgotten.
    pub fn keep(&mut self, dir: &Path, draft: &BTreeMap<&'static str, String>) {
        let name = dir.to_string_lossy().into_owned();
        self.last = Some(dir.to_owned());
        if draft.is_empty() {
            self.folders.remove(&name);
            self.when.remove(&name);
        } else {
            self.when
                .insert(name.clone(), nanoseconds(SystemTime::now()));
            let draft = draft.iter().map(|(k, v)| ((*k).to_owned(), v.clone()));
            self.folders.insert(name, draft.collect());
        }
        self.save();
    }

    /// Keeps a text for the next time somebody looks.
    pub fn leave_word(&mut self, text: &str) {
        self.unread = Some(text.to_owned());
        self.save();
    }

    pub fn take_word(&mut self) -> Option<String> {
        let text = self.unread.take()?;
        self.save();
        Some(text)
    }

    /// Keeps all of these answers that are not the default. The kind of proxy is always kept:
    /// what is found on the machine must not take its place.
    pub fn remember(&mut self, dir: &Path, answers: &Answers) {
        let default = Answers::default();
        let draft = SETTINGS
            .iter()
            .filter(|s| settings::applies(answers, s.field))
            .filter_map(|s| Some((s.field, settings::chosen(answers, s.field)?)))
            .filter(|(field, v)| {
                *field == "proxy.kind" || (*v != settings::get(&default, field) && !v.is_empty())
            })
            .collect();
        self.keep(dir, &draft);
    }

    /// Not being able to remember is no reason to stop.
    fn save(&self) {
        let (Some(path), Ok(text)) = (&self.path, toml::to_string(self)) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let new = path.with_extension("new");
        let _ = fs::remove_file(&new);
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new);
        if file.is_ok_and(|mut f| f.write_all(text.as_bytes()).is_ok()) {
            let _ = fs::rename(&new, path);
        }
    }
}

fn nanoseconds(t: SystemTime) -> i64 {
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_drafts_by_folder() {
        let tmp = tempfile::TempDir::new().unwrap();
        let at = tmp.path().join("state/wizard.toml");
        let mut m = Memory::at(&at);
        assert!(m.last.is_none());
        let mut a = Answers {
            domain: "chat.example.org".into(),
            ..Answers::default()
        };
        a.voice.sfu_port = 7000;
        m.remember(Path::new("/srv/a b"), &a);
        let m = Memory::at(&at);
        assert_eq!(m.last.as_deref(), Some(Path::new("/srv/a b")));
        let draft = m.draft(Path::new("/srv/a b"));
        assert_eq!(draft["domain"], "chat.example.org");
        assert_eq!(draft["voice.sfu_port"], "7000");
        assert_eq!(draft["proxy.kind"], "caddy");
        // It is not remembered as somebody's choice.
        assert!(!draft.contains_key("auth_host") && !draft.contains_key("storage"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&at).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(m.draft(Path::new("/srv/b")).is_empty());
        Memory::at(&at).keep(Path::new("/srv/a b"), &BTreeMap::new());
        assert!(Memory::at(&at).draft(Path::new("/srv/a b")).is_empty());
        fs::write(&at, "broken").unwrap();
        assert!(Memory::at(&at).last.is_none());
    }
}
