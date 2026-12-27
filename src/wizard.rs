// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the wizard knows and decides; [`crate::tui`] only draws it. The value of a setting comes
//! from the first of these that has one: what somebody typed, the command line, a variable, last
//! time, what was found on the machine, the default.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::answers::{self, Answers, Problem};
use crate::detect::{Look, Suggestion};
use crate::memory::Memory;
use crate::ops::{Context, unfinished};
use crate::plan;
use crate::proxy::Kind;
use crate::settings::{self, Change, Installed, SETTINGS, Shape, applies, get, put};
use crate::{Error, Result};

/// The folder is the first question, but no setting: it is not in the answers file.
pub const DIR: &str = "dir";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum From {
    You,
    CommandLine,
    /// The name of the variable.
    Variable(String),
    LastTime,
    /// Why.
    Found(String),
    Default,
}

impl From {
    pub fn mark(&self) -> String {
        match self {
            Self::You | Self::Default => String::new(),
            Self::CommandLine => "from the command line".into(),
            Self::Variable(name) => format!("from {name}"),
            Self::LastTime => "from last time".into(),
            Self::Found(why) => why.clone(),
        }
    }
}

/// A flag or variable, as it was written.
#[derive(Clone, Debug)]
pub struct Given {
    pub field: &'static str,
    pub value: String,
    pub from: From,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub help: String,
}

/// One line of the summary.
#[derive(Clone, Debug)]
pub struct Line {
    pub field: &'static str,
    pub title: &'static str,
    pub value: String,
    pub from: From,
    pub problem: Option<String>,
    pub locked: bool,
    /// What the files have, when that is something else.
    pub now: Option<String>,
}

pub struct Wizard {
    pub dir: PathBuf,
    dir_from: From,
    pub answers: Answers,
    pub installed: Option<Installed>,
    pub look: Look,
    /// Which program runs the domain's DNS.
    pub dns_provider: Option<String>,
    /// What somebody should know: flags without effect or for a locked setting.
    pub notes: Vec<String>,
    /// The look around is over, so there is something to suggest.
    pub looked: bool,
    /// Ports that another program has: the setting, its value then, and what to say.
    taken: Vec<(&'static str, String, String)>,
    memory: Memory,
    given: Vec<Given>,
    /// What somebody typed or accepted, and where it came from.
    typed: BTreeMap<&'static str, (String, From)>,
    draft: BTreeMap<&'static str, String>,
    saved: Option<Answers>,
    probed: Option<Suggestion>,
    /// Values that could not be read, and why.
    bad: BTreeMap<&'static str, (String, String)>,
    from: BTreeMap<&'static str, From>,
    /// The settings that are not the default.
    own: BTreeSet<&'static str>,
    problems: Vec<Problem>,
    asked: BTreeSet<&'static str>,
}

impl Wizard {
    /// `dir` was given, or it is the folder of last time, or `default`.
    pub fn new(
        dir: Option<(PathBuf, From)>,
        default: &Path,
        given: Vec<Given>,
        memory: Memory,
    ) -> Result<Self> {
        let last = memory
            .last
            .clone()
            .filter(|last| last.join(answers::FILE).exists() || !memory.draft(last).is_empty());
        let (dir, dir_from) = dir
            .or_else(|| Some((last?, From::LastTime)))
            .unwrap_or_else(|| (default.to_owned(), From::Default));
        let mut new = Self {
            dir: PathBuf::new(),
            dir_from,
            answers: Answers::default(),
            installed: None,
            look: Look::default(),
            dns_provider: None,
            notes: Vec::new(),
            looked: false,
            taken: Vec::new(),
            memory,
            given,
            typed: BTreeMap::new(),
            draft: BTreeMap::new(),
            saved: None,
            probed: None,
            bad: BTreeMap::new(),
            from: BTreeMap::new(),
            own: BTreeSet::new(),
            problems: Vec::new(),
            asked: BTreeSet::new(),
        };
        new.open(&dir)?;
        Ok(new)
    }

    /// Reads what is known about a folder.
    fn open(&mut self, dir: &Path) -> Result<()> {
        let dir = std::path::absolute(dir).map_err(|e| Error(format!("{}: {e}", dir.display())))?;
        // A run that was cut off leaves files that look like something else.
        static NEVER: AtomicBool = AtomicBool::new(false);
        let cx = Context {
            engine: None,
            cancel: &NEVER,
            progress: &|_| {},
            patience: Duration::ZERO,
        };
        unfinished::before_setup(&cx, &dir)?;
        // Whether volumes are there, the engine tells later; until then they count.
        let (saved, installed) = (plan::saved_answers(&dir)?, Installed::find(&dir, false)?);
        self.saved = saved;
        self.installed = installed;
        self.draft = self.memory.draft(&dir);
        self.dir = dir;
        self.resolve();
        Ok(())
    }

    /// After a reset: the same folder with nothing in it.
    pub fn reopen(&mut self) -> Result<()> {
        self.memory = self.memory.again();
        self.typed.clear();
        self.asked.clear();
        self.open(&self.dir.clone())
    }

    /// The engine says that the volumes of this stack were never made.
    pub fn set_not_installed(&mut self) {
        self.installed = None;
        self.resolve();
    }

    /// Whether the address that others see has to be found out.
    pub fn needs_address(&self) -> bool {
        applies(&self.answers, "voice.public_ips") && self.value("voice.public_ips").is_empty()
    }

    pub fn is_set_up(&self) -> bool {
        self.saved.is_some()
    }

    pub fn found(&mut self, look: Look) {
        self.look = look;
        self.looked = true;
        self.resolve();
    }

    /// The program of the proxy on another machine.
    pub fn found_program(&mut self, s: Suggestion) {
        self.probed = Some(s);
        self.resolve();
    }

    /// Puts the answers together again.
    fn resolve(&mut self) {
        let mut a = Answers::default();
        self.bad.clear();
        self.from.clear();
        self.own.clear();
        self.notes.clear();
        let found = self.look.suggestions();
        // Not one of the settings asked about.
        a.require_passkey = self.saved.as_ref().is_none_or(|s| s.require_passkey);
        // Which kind of proxy the flags and the draft were for, if they say.
        let given_kind = self.given.iter().find(|g| g.field == "proxy.kind");
        let given_kind = given_kind.map(|g| g.value.clone());
        let draft_kind = self.draft.get("proxy.kind").cloned();
        let saved_kind = || Some(self.saved.as_ref()?.proxy.kind.name().to_owned());
        let draft_kind = draft_kind.or_else(saved_kind);
        for s in &SETTINGS {
            let field = s.field;
            let given = self.given.iter().find(|g| g.field == field);
            if !applies(&a, field) {
                if let Some(g) = given.filter(|_| !self.typed.contains_key("proxy.kind")) {
                    self.notes.push(format!(
                        "{} {} has no effect with these answers, so it is left out.",
                        s.flag, g.value
                    ));
                }
                continue;
            }
            let of_proxy = |kind: &str| {
                !field.starts_with("proxy.") || field == "proxy.kind" || kind == a.proxy.kind.name()
            };
            let saved = || {
                let saved = self.saved.as_ref()?;
                let fits = of_proxy(saved.proxy.kind.name()) && applies(saved, field);
                let value = fits.then(|| settings::chosen(saved, field)).flatten();
                let value = value.filter(|v| !v.is_empty())?;
                Some((value, From::LastTime))
            };
            let suggested = || {
                if self.saved.is_some() {
                    return None;
                }
                let kind = found.iter().find(|s| s.field == "proxy.kind");
                let kind = kind.map_or("", |s| &s.value);
                let probed = self.probed.iter().filter(|_| a.proxy.kind == Kind::Remote);
                let all = found
                    .iter()
                    .filter(|s| of_proxy(kind) || s.field == "proxy.listen");
                let hit = all.chain(probed).find(|s| s.field == field)?;
                Some((hit.value.clone(), From::Found(hit.reason.clone())))
            };
            let given = given.filter(|_| given_kind.as_deref().is_none_or(of_proxy));
            let draft = self.draft.get(field);
            let draft = draft.filter(|_| draft_kind.as_deref().is_none_or(of_proxy));
            let last = |v: &String| (v.clone(), From::LastTime);
            let value = self
                .typed
                .get(field)
                .cloned()
                .or_else(|| given.map(|g| (g.value.clone(), g.from.clone())))
                .or_else(|| draft.map(last))
                .or_else(saved)
                .or_else(suggested)
                .or_else(|| {
                    let other = field == "proxy.software" && a.proxy.kind == Kind::Remote;
                    other.then(|| ("other".to_owned(), From::Default))
                });
            let before = get(&a, field);
            let installed = self.installed.as_ref().and_then(|i| i.value(field));
            let (value, from) = match (value, installed) {
                (Some((v, from)), Some(was)) => {
                    if !v.is_empty() && !v.trim().eq_ignore_ascii_case(was) {
                        let whose = if from == From::LastTime {
                            format!("in {}", answers::FILE)
                        } else {
                            from.mark()
                        };
                        let refused = settings::refusal(field, was, &v);
                        self.notes.push(format!("{} {whose}: {refused}", s.title));
                    }
                    (was.to_owned(), From::LastTime)
                }
                (None, Some(was)) => (was.to_owned(), From::LastTime),
                (Some(v), None) => v,
                (None, None) => {
                    self.from.insert(field, From::Default);
                    continue;
                }
            };
            if let Err(why) = put(&mut a, field, &value) {
                self.bad.insert(field, (value, why));
            }
            let same = get(&a, field) == before;
            if !same || self.bad.contains_key(field) {
                self.own.insert(field);
            }
            let is_default = from == From::LastTime && same;
            self.from
                .insert(field, if is_default { From::Default } else { from });
        }
        a.normalize();
        self.suggest_account(&mut a);
        // Typed, but the same as what follows from the rest: it goes on following.
        for field in settings::DERIVED {
            if !self.bad.contains_key(field)
                && settings::chosen(&a, field).is_none()
                && let Some((value, _)) = self.typed.get_mut(field)
            {
                value.clear();
            }
        }
        if a.project.is_empty()
            && let Ok(name) = plan::project(&self.dir)
        {
            a.project = name;
        }
        self.problems = self
            .bad
            .iter()
            .map(|(field, (_, message))| Problem {
                field,
                message: message.clone(),
            })
            .collect();
        for p in a.problems() {
            if !self.bad.contains_key(p.field) {
                self.problems.push(p);
            }
        }
        self.answers = a;
    }

    /// On a new server: the administrator's names, until somebody types one. They follow the
    /// email address, and the display name follows the username.
    fn suggest_account(&mut self, a: &mut Answers) {
        if self.saved.is_some() || self.installed.is_some() {
            return;
        }
        for field in settings::ACCOUNT {
            let username = a.admin_username.as_deref();
            let suggestion = match field {
                "admin_username" => answers::is_email(&a.admin_email)
                    .then(|| answers::suggested_username(&a.admin_email)),
                _ => username.map(answers::suggested_display_name),
            };
            let Some(suggestion) = suggestion else {
                continue;
            };
            let typed = self.typed.get(field).map(|(value, _)| value);
            // Emptied by hand stays empty; the username cannot be.
            let emptied = typed.or_else(|| self.draft.get(field));
            let emptied = field == "admin_display_name" && emptied.is_some_and(String::is_empty);
            let now = settings::get(a, field);
            if now.is_empty() && !emptied {
                let _ = put(a, field, &suggestion);
            } else if now == suggestion {
                // The same as suggested: it goes on following.
                self.typed.remove(field);
                self.draft.remove(field);
            }
        }
    }

    pub fn problem(&self, field: &str) -> Option<String> {
        if field == DIR {
            return self.dir_problem();
        }
        let found = self.problems.iter().find(|p| p.field == field)?;
        Some(without_flags(&found.message))
    }

    /// Ports that another program has. The files can still be written, so it stops nobody.
    pub fn set_taken(&mut self, taken: &[(&'static str, String)]) {
        self.taken = taken
            .iter()
            .map(|(field, why)| (*field, self.value(field), why.clone()))
            .collect();
    }

    fn taken(&self, field: &str) -> Option<String> {
        let (_, value, why) = self.taken.iter().find(|(f, ..)| *f == field)?;
        (*value == self.value(field)).then(|| why.clone())
    }

    pub fn has_problems(&self) -> bool {
        !self.problems.is_empty() || self.dir_problem().is_some()
    }

    /// Nothing can be written there.
    fn dir_problem(&self) -> Option<String> {
        if let Err(e) = plan::check_folder(&self.dir) {
            return Some(without_flags(&e.0));
        }
        let there = self.dir.ancestors().find(|d| d.exists())?;
        let writable = rustix::fs::access(
            there,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        );
        writable.is_err().then(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            format!(
                "You may not write in {}. Choose a folder in your home, such as \
                 {home}/harmony, or make this one in another window and press Enter again:\n\
                 sudo install -d -o \"$(id -un)\" -g \"$(id -gn)\" {}",
                there.display(),
                self.dir.display()
            )
        })
    }

    /// The short way: what has to be asked with what is known now.
    pub fn questions(&self) -> Vec<&'static str> {
        let mut all = vec![DIR, "domain", "admin_email"];
        // A server that is there has its account.
        all.extend(
            settings::ACCOUNT
                .into_iter()
                .filter(|f| self.locked(f).is_none()),
        );
        all.push("proxy.kind");
        all.extend(
            [
                "proxy.software",
                "proxy.network",
                "proxy.listen",
                "proxy.trusted_proxies",
                "voice.public_ips",
            ]
            .into_iter()
            .filter(|f| applies(&self.answers, f))
            .filter(|f| self.asked.contains(f) || self.problem(f).is_some()),
        );
        all
    }

    pub fn next_question(&mut self, after: &str) -> Option<&'static str> {
        let all = self.questions();
        let at = all.iter().position(|f| *f == after)?;
        let next = *all.get(at + 1)?;
        self.asked.insert(next);
        Some(next)
    }

    pub fn previous_question(&self, before: &str) -> Option<&'static str> {
        let all = self.questions();
        let at = all.iter().position(|f| *f == before)?;
        at.checked_sub(1).map(|i| all[i])
    }

    /// The value to show in the field.
    pub fn value(&self, field: &str) -> String {
        match self.bad.get(field) {
            _ if field == DIR => self.dir.display().to_string(),
            Some((raw, _)) => raw.clone(),
            None => get(&self.answers, field),
        }
    }

    pub fn from(&self, field: &str) -> From {
        if field == DIR {
            return self.dir_from.clone();
        }
        self.from.get(field).cloned().unwrap_or(From::Default)
    }

    /// The installed value and the reason, when the setting cannot be changed any more.
    pub fn locked(&self, field: &str) -> Option<&'static str> {
        self.installed.as_ref()?.value(field)?;
        match settings::setting(field).change {
            Change::Locked(why) => Some(why),
            _ => None,
        }
    }

    /// What follows from changing it, when there is a server already.
    pub fn consequence(&self, field: &str) -> Option<&'static str> {
        self.installed.as_ref().filter(|_| field != DIR)?;
        match settings::setting(field).change {
            Change::Consequence(what) => Some(what),
            _ => None,
        }
    }

    /// The answers to choose from; none when it is typed. What was found comes first.
    pub fn choices(&self, field: &str) -> Vec<Choice> {
        if field == DIR {
            return Vec::new();
        }
        let Shape::Choice(all) = settings::setting(field).shape else {
            return Vec::new();
        };
        let tunnel = self.answers.proxy.kind == Kind::Tunnel;
        let fits = |v: &str| {
            field != "proxy.software"
                || v == "other"
                || ["cloudflared", "pangolin"].contains(&v) == tunnel
        };
        let mut choices = Vec::new();
        if field == "proxy.kind" {
            for (i, p) in self.look.proxies.iter().enumerate() {
                choices.push(Choice {
                    value: format!("found:{i}"),
                    label: p.describe(),
                    help: "Found on this machine. Harmony goes behind it.".into(),
                });
            }
        }
        choices.extend(
            all.iter()
                .filter(|(v, ..)| fits(v))
                .map(|(v, label, help)| {
                    let taken = field == "proxy.kind"
                        && *v == "caddy"
                        && !self.look.taken.is_empty()
                        && !self.is_set_up();
                    Choice {
                        value: (*v).to_owned(),
                        label: (*label).to_owned(),
                        help: if taken {
                            format!(
                                "Careful: something has port {} already.",
                                self.look.taken[0]
                            )
                        } else {
                            (*help).to_owned()
                        },
                    }
                }),
        );
        choices
    }

    /// Which of the choices is the current one.
    pub fn chosen(&self, field: &str) -> usize {
        let choices = self.choices(field);
        let found = (field == "proxy.kind")
            .then(|| {
                self.look
                    .proxies
                    .iter()
                    .position(|p| p.answers().iter().all(|(f, v)| get(&self.answers, f) == *v))
            })
            .flatten();
        let value = self.value(field);
        found
            .or_else(|| choices.iter().position(|c| c.value == value))
            .unwrap_or(0)
    }

    /// Takes an answer. The error is what is wrong with it; it stays in the field.
    pub fn answer(&mut self, field: &'static str, value: &str) -> std::result::Result<(), String> {
        if field == DIR {
            let value = value.trim();
            let home = std::env::var("HOME").unwrap_or_default();
            let dir = match value.strip_prefix("~/") {
                Some(rest) if !home.is_empty() => Path::new(&home).join(rest),
                _ => PathBuf::from(value),
            };
            if !dir.is_absolute() {
                return Err("Give the full path, beginning with /".into());
            }
            if dir != self.dir {
                self.dir_from = From::You;
                self.open(&dir).map_err(|e| e.0)?;
            }
            return self.dir_problem().map_or(Ok(()), Err);
        }
        if let Some(was) = self.installed.as_ref().and_then(|i| i.value(field))
            && self.locked(field).is_some()
        {
            return if value.trim() == was {
                Ok(())
            } else {
                Err(settings::refusal(field, was, value))
            };
        }
        // An accepted answer is an answer: nothing that is found out later takes its place.
        let index = value.strip_prefix("found:").and_then(|i| i.parse().ok());
        let new = match index.and_then(|i: usize| self.look.proxies.get(i)) {
            Some(p) => p.answers(),
            None => vec![(field, value.to_owned())],
        };
        let accept = |(f, v): (&'static str, String)| {
            let is_new = self.bad.contains_key(f) || self.value(f) != v;
            let from = if is_new { From::You } else { self.from(f) };
            (f, (v, from))
        };
        let new: Vec<_> = new.into_iter().map(accept).collect();
        if field == "proxy.kind" && new.iter().any(|(_, (_, from))| *from == From::You) {
            // They belong to the old one.
            self.typed.retain(|f, _| !f.starts_with("proxy."));
            self.draft.retain(|f, _| !f.starts_with("proxy."));
        }
        self.typed.extend(new);
        self.resolve();
        self.keep();
        self.problem(field).map_or(Ok(()), Err)
    }

    /// Remembers what has been answered, for when the wizard is left half way.
    pub fn keep(&mut self) {
        let mut all = self.draft.clone();
        all.extend(self.typed.iter().map(|(f, (v, _))| (*f, v.clone())));
        // Nothing for a name that follows from the domain.
        all.retain(|f, v| {
            applies(&self.answers, f) && !(v.is_empty() && settings::DERIVED.contains(f))
        });
        self.memory.keep(&self.dir, &all);
    }

    /// The summary was accepted, and with it what it suggested.
    pub fn accept(&mut self) {
        for s in &SETTINGS {
            let from = self.from(s.field);
            let is_known = from == From::Default
                || (from == From::LastTime && self.saved.is_some())
                || self.locked(s.field).is_some();
            if is_known || !applies(&self.answers, s.field) {
                continue;
            }
            if let Some(value) = settings::chosen(&self.answers, s.field) {
                self.typed.entry(s.field).or_insert((value, from));
            }
        }
        self.keep();
    }

    /// The files are written and have it all.
    pub fn written(&mut self) {
        self.forget();
    }

    /// Back to what the files have, without the changes that are not applied.
    pub fn forget(&mut self) {
        self.memory.keep(&self.dir, &BTreeMap::new());
        self.typed.clear();
        self.draft.clear();
        self.given.clear();
        self.read_again();
    }

    /// Something has changed in the folder. What cannot be read now is read when it is needed.
    pub fn read_again(&mut self) {
        if let Ok(saved) = plan::saved_answers(&self.dir) {
            self.saved = saved;
        }
        if let Ok(installed) = Installed::find(&self.dir, false) {
            self.installed = installed;
        }
        self.resolve();
    }

    /// Whether something differs from the files.
    pub fn has_changes(&self) -> bool {
        self.lines(true).iter().any(|l| l.now.is_some())
    }

    /// What the files have, when it is not what the wizard shows.
    fn now(&self, field: &'static str) -> Option<String> {
        let saved = self
            .saved
            .as_ref()
            .filter(|_| self.locked(field).is_none())?;
        let was = get(saved, field);
        if was == self.value(field) || (!applies(saved, field) && !self.own.contains(field)) {
            return None;
        }
        Some(match was.is_empty() || !applies(saved, field) {
            true => "not set".into(),
            false => words(field, was),
        })
    }

    /// Whether a name has nothing to do with the domain, or a setting was changed before there
    /// are files: both must be seen without looking for them.
    fn stands_out(&self, field: &'static str) -> bool {
        let is_name = ["web_host", "auth_host", "voice.turn_host"].contains(&field);
        let domain = &self.answers.domain;
        (is_name && !self.value(field).ends_with(&**domain))
            || (self.saved.is_none() && self.own.contains(field) && !self.value(field).is_empty())
    }

    pub fn leave_word(&mut self, text: &str) {
        self.memory.leave_word(text);
    }

    pub fn take_word(&mut self) -> Option<String> {
        self.memory.take_word()
    }

    /// Whether the suggestion for this question is still being looked for.
    pub fn waits_for_look(&self, field: &str) -> bool {
        field == "proxy.kind"
            && !self.looked
            && self.saved.is_none()
            && self.from(field) == From::Default
            && !self.typed.contains_key(field)
    }

    /// What is special about this question here.
    pub fn hint(&self, field: &str) -> Option<String> {
        if field != "proxy.network" || !self.value(field).is_empty() {
            return None;
        }
        let mut found = self.look.proxies.iter();
        let p = found.find(|p| p.kind == Kind::Container && p.network.is_none())?;
        let engine = self.look.engine.as_deref().unwrap_or("docker");
        Some(format!(
            "{0} is only on the default network, where containers do not find each other by name. \
             Make one for it in another window, and type proxy here:\n\
             {engine} network create proxy\n\
             {engine} network connect proxy {0}",
            p.name
        ))
    }

    /// The lines of the summary; `more`: every setting that means something.
    pub fn lines(&self, more: bool) -> Vec<Line> {
        let first = [
            "domain",
            "admin_email",
            "admin_username",
            "admin_display_name",
            "proxy.kind",
            "proxy.software",
            "proxy.network",
            "proxy.listen",
            "proxy.trusted_proxies",
            "voice.mode",
            "voice.public_ips",
        ];
        let mut all = vec![Line {
            field: DIR,
            title: "Folder",
            value: self.value(DIR),
            from: self.from(DIR),
            problem: self.dir_problem(),
            locked: false,
            now: None,
        }];
        let rest = SETTINGS
            .iter()
            .map(|s| s.field)
            .filter(|f| !first.contains(f));
        for field in first.into_iter().chain(rest) {
            let problem = self.problem(field).or_else(|| self.taken(field));
            let now = self.now(field);
            let shown = more
                || first.contains(&field)
                || problem.is_some()
                || now.is_some()
                || self.stands_out(field);
            if !shown || !(applies(&self.answers, field) || problem.is_some()) {
                continue;
            }
            all.push(Line {
                field,
                title: settings::setting(field).title,
                value: self.label(field),
                from: self.from(field),
                problem,
                locked: self.locked(field).is_some(),
                now,
            });
        }
        all
    }

    /// The value in words.
    fn label(&self, field: &str) -> String {
        let value = self.value(field);
        if value.is_empty() && settings::ACCOUNT.contains(&field) {
            return match field {
                _ if self.locked(field).is_some() => "not chosen here",
                "admin_username" => "from the email",
                _ => "not set",
            }
            .into();
        }
        words(field, value)
    }

    /// For somebody without a terminal: what `init` still needs.
    pub fn missing(&self) -> String {
        let mut s = String::new();
        for p in &self.problems {
            let flag = settings::setting(p.field).flag;
            let variable = flag
                .trim_start_matches("--")
                .replace('-', "_")
                .to_uppercase();
            let why = without_flags(&p.message);
            s += &format!("  {flag} or HARMONY_DEPLOY_{variable}: {why}\n");
        }
        s
    }
}

fn words(field: &str, value: String) -> String {
    if field == "proxy.kind" && value == "caddy" {
        return "Harmony's own web server".into();
    }
    let label = match settings::setting(field).shape {
        Shape::Choice(all) => all.iter().find(|(v, ..)| *v == value).map(|(_, l, _)| *l),
        _ => None,
    };
    label.map_or(value, str::to_owned)
}

/// The messages name flags in brackets; on a screen with fields those are only in the way.
fn without_flags(message: &str) -> String {
    let mut text = message.to_owned();
    while let Some(start) = text.find(" (--")
        && let Some(end) = text[start..].find(')')
    {
        text.replace_range(start..=start + end, "");
    }
    text.replace(" with --dir,", ",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{Pretend, look};
    use tempfile::TempDir;

    fn wizard(tmp: &TempDir, given: &[(&'static str, &str)]) -> Wizard {
        let given = given.iter().map(|(field, value)| Given {
            field,
            value: (*value).to_owned(),
            from: From::CommandLine,
        });
        let memory = Memory::at(&tmp.path().join("state.toml"));
        Wizard::new(None, &tmp.path().join("harmony"), given.collect(), memory).unwrap()
    }

    #[test]
    fn which_value_wins() {
        let tmp = TempDir::new().unwrap();
        let mut w = wizard(
            &tmp,
            &[
                ("voice.sfu_port", "7000"),
                ("proxy.kind", "host"),
                ("proxy.harmony_port", "9000"),
            ],
        );
        w.found(look(
            &Pretend {
                docker: Some("npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge"),
                outside: Some("203.0.113.10"),
                ..Pretend::default()
            },
            None,
            true,
        ));
        // The command line wins over what was found, and nothing of the found one gets mixed in.
        assert_eq!(w.value("proxy.kind"), "host");
        assert_eq!(
            (w.value("proxy.software"), w.value("proxy.harmony_port")),
            (String::new(), "9000".into())
        );
        assert_eq!(w.from("voice.sfu_port"), From::CommandLine);
        assert_eq!(w.value("voice.public_ips"), "203.0.113.10");
        assert!(matches!(w.from("voice.public_ips"), From::Found(_)));
        // Somebody at the keyboard wins over both.
        w.answer("voice.sfu_port", "7001").unwrap();
        w.answer("proxy.kind", "found:0").unwrap();
        assert_eq!(
            (w.value("voice.sfu_port"), w.value("proxy.network")),
            ("7001".into(), "edge".into())
        );
        // Left half way, the next one knows it.
        let w = wizard(&tmp, &[]);
        assert_eq!(
            (w.value("voice.sfu_port"), w.value("proxy.network")),
            ("7001".into(), "edge".into())
        );
        assert_eq!(w.from("voice.sfu_port"), From::LastTime);
    }

    #[test]
    fn a_bad_flag_is_shown_at_its_field() {
        let tmp = TempDir::new().unwrap();
        let mut w = wizard(&tmp, &[("voice.sfu_port", "many"), ("proxy.network", "x")]);
        assert!(w.problem("voice.sfu_port").unwrap().contains("many"));
        assert_eq!(w.value("voice.sfu_port"), "many");
        assert!(w.lines(false).iter().any(|l| l.field == "voice.sfu_port"));
        assert!(w.notes[0].contains("--proxy-network x has no effect"));
        w.answer("voice.sfu_port", "7000").unwrap();
        assert!(w.problem("voice.sfu_port").is_none());
        assert!(w.missing().contains("--domain or HARMONY_DEPLOY_DOMAIN"));
    }

    /// The wizard does not ask for it, and does not lose it either.
    #[test]
    fn a_switched_off_passkey_requirement_is_kept() {
        let tmp = TempDir::new().unwrap();
        let mut a = Answers {
            domain: "chat.example.org".into(),
            admin_email: "a@example.org".into(),
            require_passkey: false,
            ..Answers::default()
        };
        a.voice.public_ips = vec!["203.0.113.10".into()];
        let made = plan::plan(&tmp.path().join("harmony"), &a, plan::Allow::default()).unwrap();
        crate::apply::apply(&made).unwrap();
        assert!(!wizard(&tmp, &[]).answers.require_passkey);
    }

    #[test]
    fn locked_settings_stay_and_say_why() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("harmony");
        let mut a = Answers {
            domain: "chat.example.org".into(),
            admin_email: "a@example.org".into(),
            ..Answers::default()
        };
        a.voice.public_ips = vec!["203.0.113.10".into()];
        let made = plan::plan(&dir, &a, plan::Allow::default()).unwrap();
        crate::apply::apply(&made).unwrap();
        // Written, but never started.
        assert!(wizard(&tmp, &[]).locked("domain").is_none());
        std::fs::write(dir.join("data/postgres/PG_VERSION"), "17").unwrap();
        let mut w = wizard(&tmp, &[("domain", "other.example.org")]);
        assert_eq!(w.value("domain"), "chat.example.org");
        a.domain = "other.example.org".into();
        a.project = "harmony".into();
        let Err(refused) = plan::plan(&dir, &a, plan::Allow::default()) else {
            panic!("not refused");
        };
        // The same words for a flag in the wizard, the keyboard and init.
        assert!(w.notes[0].ends_with(&refused.0), "{}", w.notes[0]);
        assert_eq!(
            w.answer("domain", "other.example.org").unwrap_err(),
            refused.0
        );
        assert!(
            w.lines(false)
                .iter()
                .any(|l| l.field == "domain" && l.locked)
        );
        assert!(!w.has_problems());
        assert!(w.consequence("admin_email").is_some());
    }

    #[test]
    fn every_setting_can_be_reached() {
        let tmp = TempDir::new().unwrap();
        let mut seen = BTreeSet::new();
        for (kind, software) in [
            ("caddy", ""),
            ("container", "traefik"),
            ("remote", "other"),
            ("tunnel", "cloudflared"),
        ] {
            let mut given = vec![("proxy.kind", kind), ("voice.certificate", "/etc/a.pem")];
            if !software.is_empty() {
                given.push(("proxy.software", software));
            }
            let w = wizard(&tmp, &given);
            seen.extend(w.lines(true).iter().map(|l| l.field));
        }
        for s in &SETTINGS {
            assert!(
                seen.contains(s.field),
                "{} has no place in the wizard",
                s.field
            );
        }
    }
}
