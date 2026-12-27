// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The wizard on the screen. It draws and takes keys; what the answers mean is in
//! [`crate::wizard`], and what takes time is in [`crate::work`]. The look is in [`view`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use rustix::event::{PollFd, PollFlags, Timespec};

use crate::administrator::Said;
use crate::ops::start::{Started, by_hand};
use crate::ops::{Stack, reset};
use crate::proxy::Kind;
use crate::proxy::Software;
use crate::report;
use crate::stop::{self, STOP};
use crate::wizard::{DIR, From, Wizard};
use crate::work::{Check, Chosen, News, Ready, Task, Worker};
use crate::{Error, Result, settings};

mod input;
mod view;

use input::Input;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    /// One question. `short`: on the way through; otherwise from the summary.
    Ask {
        field: &'static str,
        short: bool,
    },
    Summary,
    /// Why a setting cannot be changed.
    Locked(&'static str),
    Working(&'static str),
    Failed,
    Plan,
    Firewall,
    Done,
    AllSteps,
    ResetWarning,
    ResetName {
        backup: bool,
    },
    ResetDone,
    /// What was left to say when the terminal went away the last time.
    Word,
}

/// What has been done to the server, for the words at the end.
enum Outcome {
    Nothing,
    Reset(String),
    ResetFailed(String),
    Written,
    StartFailed(String),
    /// It runs, but it has no administrator.
    NoAdministrator(String),
    Started,
}

/// What is below the lines of the summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Below {
    More,
    Forget,
    On,
}

/// A button under a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Start,
    WriteOnly,
    Summary,
    RulesReady,
    StartLater,
    Retry,
    /// Set up Nginx Proxy Manager, in the terminal after the wizard.
    SetUpProxy,
    MakeDns,
    DeleteToken,
    CheckAgain,
    AllSteps,
    Done,
    Finish,
    Leave,
    Stay,
    ResetWarning,
    ResetWithBackup,
    ResetWithoutBackup,
    Reopen,
    Begin,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Start => "Write the files and start the server",
            Self::WriteOnly => "Only write the files",
            Self::Summary | Self::Done => "Back",
            Self::RulesReady => "The rules are in place, start the server",
            Self::StartLater => "Do not start it now",
            Self::Retry => "Try again",
            Self::SetUpProxy => "Set up Nginx Proxy Manager",
            Self::MakeDns => "Make the DNS records at Cloudflare",
            Self::DeleteToken => "Delete the Cloudflare token",
            Self::CheckAgain => "Check again",
            Self::AllSteps => "Show everything to do",
            Self::Finish => "Finish",
            Self::Leave => "Leave",
            Self::Stay => "Stay",
            Self::ResetWarning => "Full reset ...",
            Self::ResetWithBackup => "Make a backup, then reset",
            Self::ResetWithoutBackup => "Reset without a backup",
            Self::Reopen => "Set up the new server",
            Self::Begin => "Go on",
        }
    }
}

pub struct App {
    proxy: Option<std::path::PathBuf>,
    dns: Option<std::path::PathBuf>,
    /// The DNS token that a reset put aside.
    old_token: Option<std::path::PathBuf>,
    pub wizard: Wizard,
    worker: Box<dyn Worker>,
    screen: Screen,
    leaving: bool,
    over: bool,
    colours: bool,
    more: bool,
    input: Input,
    /// The chosen line, choice or button.
    at: usize,
    /// Somebody has changed the field, so a late suggestion leaves it alone.
    touched: bool,
    scroll: usize,
    /// How far the text can be scrolled; the last drawing knows.
    scroll_end: usize,
    page: usize,
    error: Option<String>,
    log: Vec<String>,
    ready: Option<Arc<Ready>>,
    start: bool,
    /// Somebody stopped the work, or a signal did: nothing new is begun.
    cancelled: bool,
    outcome: Outcome,
    written: Option<PathBuf>,
    started: Option<Started>,
    /// The engine that the start took.
    chosen: Option<Chosen>,
    checks: Option<Vec<Check>>,
    /// What to say in [`Screen::Failed`] and [`Screen::ResetDone`].
    message: String,
    retry: Screen,
    turns: usize,
}

impl App {
    pub fn new(wizard: Wizard, mut worker: Box<dyn Worker>, colours: bool) -> Self {
        worker.begin(Task::Look {
            address: wizard.needs_address(),
        });
        let mut app = Self {
            wizard,
            worker,
            screen: Screen::Summary,
            proxy: None,
            dns: None,
            old_token: None,
            leaving: false,
            over: false,
            colours,
            more: false,
            input: Input::default(),
            at: 0,
            touched: false,
            scroll: 0,
            scroll_end: 0,
            page: 10,
            error: None,
            log: Vec::new(),
            ready: None,
            start: false,
            cancelled: false,
            outcome: Outcome::Nothing,
            written: None,
            started: None,
            chosen: None,
            checks: None,
            message: String::new(),
            retry: Screen::Summary,
            turns: 0,
        };
        match app.wizard.take_word() {
            Some(text) => {
                app.message = text;
                app.go(Screen::Word);
            }
            None => app.first_screen(),
        }
        app
    }

    /// Where it begins. The management screen for a server that is there belongs here; until
    /// then a folder that has been set up opens with its summary.
    fn first_screen(&mut self) {
        self.ask_about_volumes();
        if self.wizard.is_set_up() {
            self.ask_dns();
            self.summary();
        } else {
            self.go(Screen::Ask {
                field: DIR,
                short: true,
            });
            // Before somebody presses Enter on a folder that cannot be used.
            self.error = self.wizard.problem(DIR);
        }
    }

    pub fn is_over(&self) -> bool {
        self.over
    }

    /// The folder whose Nginx Proxy Manager is to be set up once the wizard is closed.
    pub fn wants_proxy(&self) -> Option<&std::path::Path> {
        self.proxy.as_deref()
    }

    /// The folder whose DNS records are to be made once the wizard is closed.
    pub fn wants_dns(&self) -> Option<&std::path::Path> {
        self.dns.as_deref()
    }

    fn dns_to_make(&self) -> Option<std::path::PathBuf> {
        let ready = self.ready.as_ref()?;
        (self.wizard.dns_provider.as_deref() == Some("Cloudflare")).then(|| ready.plan.dir.clone())
    }

    fn proxy_to_set_up(&self) -> Option<std::path::PathBuf> {
        let ready = self.ready.as_ref()?;
        (ready.answers.proxy.software == Some(Software::NginxProxyManager))
            .then(|| ready.plan.dir.clone())
    }

    /// The server was started and has no administrator: the program ends with an error.
    pub fn has_no_administrator(&self) -> bool {
        matches!(self.outcome, Outcome::NoAdministrator(_))
    }

    /// What stays in the terminal afterwards, where it can be copied.
    pub fn last_words(&self) -> String {
        let mut s = self.state() + "\n";
        if let Some(file) = &self.written {
            s += &format!("What to do now is in {}\n", file.display());
        }
        if let (Some(ready), Some(started)) = (&self.ready, &self.started) {
            let admin = ready.plan.admin.after(&started.said);
            s += &report::address(&admin);
            if let Some(link) = &started.link {
                s += &format!("{}\n{link}\n", link_title(started.is_old));
                let engine = self.chosen.as_ref().map_or(&ready.engine, |c| &c.engine);
                let pocket_id = started.pocket_id.as_deref();
                let again = report::new_link(&ready.plan, engine, pocket_id, admin.login());
                s += &format!("A new one, if it is lost: {again}\n");
            }
        }
        s
    }

    /// How the server is left.
    fn state(&self) -> String {
        match &self.outcome {
            Outcome::Nothing => "Nothing was written. Your answers are remembered: run \
                                 harmony-deploy again to go on."
                .into(),
            Outcome::Reset(text) => format!(
                "The old server is stopped and put aside, and there is no new one yet. Run \
                 harmony-deploy again to set it up.\n{text}"
            ),
            Outcome::ResetFailed(why) if why.contains("was not reset") => why.clone(),
            Outcome::ResetFailed(why) => format!("The server was not reset.\n{why}"),
            Outcome::Written if self.ready.as_ref().is_some_and(|r| r.runs) => {
                "The files are written. The server still runs with the old ones: run \
                 harmony-deploy again to start it with the new ones."
                    .into()
            }
            Outcome::Written => "The files are written. The server has not been started.".into(),
            Outcome::NoAdministrator(why) => format!("The server is running.\n{why}"),
            Outcome::StartFailed(why) => {
                let engine = match &self.chosen {
                    Some(chosen) => chosen.unclear.is_none().then_some(&*chosen.engine),
                    None => {
                        let ready = self.ready.as_ref().filter(|r| r.unclear.is_none());
                        ready.map(|r| &*r.engine)
                    }
                };
                // Without a sure engine no command: it could start a second server.
                let command = engine.map_or_else(
                    || ".".to_owned(),
                    |engine| format!(", or:\n{}", by_hand(&self.wizard.dir, engine)),
                );
                format!(
                    "The files are written, but the start did not come to its end. A part of the \
                     server may be running, or none of it.\n{why}\nTo start it, run \
                     harmony-deploy again{command}"
                )
            }
            Outcome::Started => match self.started.as_ref().and_then(|s| s.left.as_ref()) {
                Some(left) => format!("The server is running.\n{left}"),
                None => "The server is running.".into(),
            },
        }
    }

    /// Ends it from outside. What has begun stops at a safe point first; the reset, for example,
    /// does not leave a server that is stopped and half moved.
    fn stop(&mut self, mut draw: impl FnMut(&mut Self)) {
        self.cancelled = true;
        self.worker.cancel();
        let was_working = matches!(self.screen, Screen::Working(_));
        if was_working {
            self.log.push("Stopping. This can take a moment".into());
        }
        while matches!(self.screen, Screen::Working(_)) {
            self.tick();
            draw(self);
            std::thread::sleep(Duration::from_millis(50));
        }
        // Perhaps nobody sees the last words.
        if was_working && !matches!(self.outcome, Outcome::Nothing) {
            let state = self.state();
            self.wizard.leave_word(&state);
        }
    }

    fn go(&mut self, screen: Screen) {
        self.screen = screen;
        self.scroll = 0;
        self.at = 0;
        self.error = None;
        self.touched = false;
        match screen {
            Screen::Ask { .. } => self.fill(),
            Screen::ResetName { .. } => self.input = Input::default(),
            _ => {}
        }
    }

    /// Puts the current value into the question.
    fn fill(&mut self) {
        if let Screen::Ask { field, .. } = self.screen {
            self.input = Input::new(&self.wizard.value(field));
            self.at = self.wizard.chosen(field);
        }
    }

    fn below(&self) -> Vec<Below> {
        let forget = self.wizard.has_changes().then_some(Below::Forget);
        [Some(Below::More), forget, Some(Below::On)]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The summary, with the cursor on what is wrong or on the way forward.
    fn summary(&mut self) {
        self.go(Screen::Summary);
        let lines = self.wizard.lines(self.more);
        self.at = lines
            .iter()
            .position(|l| l.problem.is_some())
            .unwrap_or(lines.len() + self.below().len() - 1);
    }

    fn work(&mut self, title: &'static str, task: Task) {
        self.log.clear();
        self.cancelled = false;
        self.go(Screen::Working(title));
        self.worker.begin(task);
    }

    fn plan(&mut self) {
        self.wizard.accept();
        let answers = Box::new(self.wizard.answers.clone());
        self.work("Preparing", Task::Plan(self.wizard.dir.clone(), answers));
    }

    fn ask_dns(&mut self) {
        let domain = self.wizard.value("domain");
        if domain.contains('.') {
            self.worker.begin(Task::Dns(domain));
        }
    }

    fn ask_about_volumes(&mut self) {
        let volumes = self.wizard.answers.storage == crate::answers::Storage::Volumes;
        if volumes && self.wizard.installed.is_some() {
            self.worker.begin(Task::Volumes(self.wizard.dir.clone()));
        }
    }

    /// Takes in what the worker has found out. Call it often.
    pub fn tick(&mut self) {
        self.turns += 1;
        for news in self.worker.news() {
            self.take(news);
        }
    }

    fn take(&mut self, news: News) {
        match news {
            News::Look(look) => {
                // What was found comes first in the list, so the chosen one moves.
                let chosen = match self.screen {
                    Screen::Ask { field, .. } if self.touched => {
                        let chosen = self.wizard.choices(field).get(self.at).cloned();
                        chosen.map(|c| (field, c.value))
                    }
                    _ => None,
                };
                self.wizard.found(look);
                if let Some((field, value)) = chosen {
                    let choices = self.wizard.choices(field);
                    let at = choices.iter().position(|c| c.value == value);
                    self.at = at.unwrap_or(self.at);
                }
                self.error = self.error.take().filter(|e| e != STILL_LOOKING);
                self.refresh();
            }
            News::Program(s) => {
                self.wizard.found_program(s);
                self.refresh();
            }
            News::Dns(who) => self.wizard.dns_provider = who,
            News::NoVolumes => {
                self.wizard.set_not_installed();
                self.refresh();
            }
            News::Step(text) => self.log.push(text),
            News::Planned(Ok(ready)) => {
                self.wizard.set_taken(&ready.taken);
                self.ready = Some(ready);
                self.go(Screen::Plan);
            }
            News::Written(Ok(file)) => {
                self.written = Some(file);
                self.outcome = Outcome::Written;
                self.wizard.written();
                self.ask_about_volumes();
                let Some(ready) = self.ready.clone() else {
                    return;
                };
                if !self.start || self.cancelled {
                    self.finish_up();
                } else if ready.needs_firewall {
                    self.go(Screen::Firewall);
                } else {
                    self.work("Starting the server", Task::Start(ready));
                }
            }
            News::Chosen(chosen) => self.chosen = Some(chosen),
            News::Started(Ok(Started {
                said: Said::Failed(why),
                ..
            })) => {
                let admin = self.ready.as_ref().map(|r| r.plan.admin.clone());
                let why = report::failure(&why, &admin.unwrap_or_default());
                self.started = None;
                self.outcome = Outcome::NoAdministrator(why.clone());
                self.after_start();
                self.fail(Error(why), Screen::Firewall);
            }
            News::Started(Ok(started)) => {
                self.started = Some(started);
                self.outcome = Outcome::Started;
                self.after_start();
                self.finish_up();
            }
            News::Checked(all) => self.checks = Some(all),
            News::Reset(Ok((text, token))) => {
                self.old_token = token;
                self.outcome = Outcome::Reset(text.clone());
                self.message = text;
                self.go(Screen::ResetDone);
            }
            News::Planned(Err(e)) | News::Written(Err(e)) => self.fail(e, Screen::Summary),
            News::Started(Err(e)) => {
                self.started = None;
                self.outcome = Outcome::StartFailed(e.0.clone());
                self.after_start();
                self.fail(e, Screen::Firewall);
            }
            News::Reset(Err(e)) => {
                self.outcome = Outcome::ResetFailed(e.0.clone());
                self.fail(e, Screen::ResetWarning);
            }
        }
    }

    /// The first start fixes some settings, also when it failed.
    fn after_start(&mut self) {
        self.wizard.read_again();
        self.ask_about_volumes();
    }

    /// A late suggestion shows in the open question.
    fn refresh(&mut self) {
        match self.screen {
            Screen::Ask { .. } if !self.touched => self.fill(),
            Screen::Summary if !self.touched => self.summary(),
            _ => {}
        }
    }

    fn fail(&mut self, e: Error, retry: Screen) {
        self.message = e.0;
        self.retry = retry;
        self.go(Screen::Failed);
    }

    fn finish_up(&mut self) {
        self.go(Screen::Done);
        self.check();
    }

    fn check(&mut self) {
        self.checks = None;
        if let Some(ready) = self.ready.clone() {
            self.worker.begin(Task::Check(ready));
        }
    }

    pub fn event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
            Event::Paste(text) if self.types() => {
                // Pasting replaces a suggestion that nobody has touched.
                if !self.touched {
                    self.input = Input::default();
                }
                self.touched = true;
                self.error = None;
                self.input.paste(&text);
            }
            _ => {}
        }
    }

    /// Whether the screen has a field to type in.
    fn types(&self) -> bool {
        match self.screen {
            _ if self.leaving => false,
            Screen::Ask { field, .. } => self.wizard.choices(field).is_empty(),
            Screen::ResetName { .. } => true,
            _ => false,
        }
    }

    fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            if let Screen::Working(_) = self.screen {
                self.cancelled = true;
                self.worker.cancel();
                self.log.push("Stopping. This can take a moment".into());
            } else if self.leaving {
                self.over = true;
            } else {
                self.leaving = true;
                self.at = 0;
            }
            return;
        }
        if let Screen::Working(_) = self.screen {
            return;
        }
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Enter => self.enter(),
            KeyCode::PageDown => self.scroll_by(self.page as isize),
            KeyCode::PageUp => self.scroll_by(-(self.page as isize)),
            KeyCode::Tab => self.step(1),
            KeyCode::BackTab => self.step(-1),
            _ if self.types() => {
                self.touched = true;
                self.error = None;
                self.input.key(key);
            }
            KeyCode::Down | KeyCode::Up => {
                let by = if key.code == KeyCode::Down { 1 } else { -1 };
                if !self.actions().is_empty() && self.scroll_end > 0 {
                    self.scroll_by(by);
                } else {
                    self.step(by);
                }
            }
            KeyCode::Right => self.step(1),
            KeyCode::Left => self.step(-1),
            _ => {}
        }
    }

    fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by).min(self.scroll_end);
    }

    /// To the next line, choice or button, and round.
    fn step(&mut self, by: isize) {
        let count = match self.screen {
            _ if !self.actions().is_empty() => self.actions().len(),
            Screen::Ask { field, .. } => self.wizard.choices(field).len(),
            Screen::Summary => self.wizard.lines(self.more).len() + self.below().len(),
            _ => 0,
        };
        if count > 0 {
            self.touched = true;
            self.at = (self.at as isize + by).rem_euclid(count as isize) as usize;
        }
    }

    /// The buttons of the screen. The first one is chosen.
    fn actions(&self) -> Vec<Action> {
        if self.leaving {
            return vec![Action::Leave, Action::Stay];
        }
        match self.screen {
            // No reset for what is changed in Pocket ID.
            Screen::Locked(f) if settings::ACCOUNT.contains(&f) => vec![Action::Summary],
            Screen::Locked(_) => vec![Action::Summary, Action::ResetWarning],
            Screen::Failed => vec![Action::Retry, Action::Summary, Action::Leave],
            Screen::Plan
                if self
                    .ready
                    .as_ref()
                    .is_some_and(|r| r.cannot_start.is_some()) =>
            {
                vec![Action::WriteOnly, Action::Summary]
            }
            Screen::Plan => vec![Action::Start, Action::WriteOnly, Action::Summary],
            // Never by pressing Enter too often.
            Screen::Firewall => vec![Action::StartLater, Action::RulesReady],
            Screen::Done => {
                let mut all = vec![Action::Finish, Action::CheckAgain, Action::AllSteps];
                if self.proxy_to_set_up().is_some() {
                    all.insert(0, Action::SetUpProxy);
                }
                // Not the first: it is done only when chosen.
                if self.dns_to_make().is_some() {
                    all.push(Action::MakeDns);
                }
                all
            }
            Screen::AllSteps => vec![Action::Done],
            Screen::ResetWarning => vec![
                Action::Summary,
                Action::ResetWithBackup,
                Action::ResetWithoutBackup,
            ],
            Screen::ResetDone => {
                let mut all = vec![Action::Reopen];
                if self.old_token.is_some() {
                    all.push(Action::DeleteToken);
                }
                all
            }
            Screen::Word => vec![Action::Begin],
            _ => Vec::new(),
        }
    }

    fn back(&mut self) {
        if self.leaving {
            self.leaving = false;
            return;
        }
        match self.screen {
            Screen::Ask { field, short: true } => match self.wizard.previous_question(field) {
                Some(field) => self.go(Screen::Ask { field, short: true }),
                None => self.leave(),
            },
            Screen::Summary if self.wizard.is_set_up() => self.leave(),
            Screen::Summary => {
                let field = *self.wizard.questions().last().unwrap_or(&DIR);
                self.go(Screen::Ask { field, short: true });
            }
            Screen::ResetName { .. } => self.go(Screen::ResetWarning),
            Screen::AllSteps => self.go(Screen::Done),
            Screen::Firewall => self.finish_up(),
            Screen::Done => self.leave(),
            Screen::ResetDone => self.act(Action::Reopen),
            Screen::Word => self.first_screen(),
            _ => self.summary(),
        }
    }

    fn leave(&mut self) {
        self.leaving = true;
        self.at = 0;
    }

    fn enter(&mut self) {
        if let Some(action) = self.actions().get(self.at).copied() {
            return self.act(action);
        }
        match self.screen {
            Screen::Ask { field, short } => self.answer(field, short),
            Screen::Summary => {
                let lines = self.wizard.lines(self.more);
                let below = self.at.checked_sub(lines.len());
                match below.and_then(|i| self.below().get(i).copied()) {
                    None if lines.len() <= self.at => self.summary(),
                    None if lines[self.at].locked => {
                        self.go(Screen::Locked(lines[self.at].field));
                    }
                    None => {
                        let (field, problem) =
                            (lines[self.at].field, lines[self.at].problem.clone());
                        self.go(Screen::Ask {
                            field,
                            short: false,
                        });
                        self.error = problem;
                    }
                    Some(Below::Forget) => {
                        self.wizard.forget();
                        self.ask_about_volumes();
                        self.summary();
                    }
                    Some(Below::More) => {
                        self.more = !self.more;
                        self.at = self.wizard.lines(self.more).len();
                        self.touched = true;
                    }
                    Some(Below::On) if self.wizard.has_problems() => self.summary(),
                    Some(Below::On) => self.plan(),
                }
            }
            Screen::ResetName { backup } => {
                let domain = self.input.text();
                if Some(domain.trim()) != self.domain().as_deref() {
                    self.error = Some("That is not the domain of this server.".into());
                    return;
                }
                let dir = self.wizard.dir.clone();
                self.work(
                    "Resetting",
                    Task::Reset {
                        dir,
                        domain,
                        backup,
                    },
                );
            }
            _ => {}
        }
    }

    fn domain(&self) -> Option<String> {
        Some(Stack::find(&self.wizard.dir).ok()??.domain)
    }

    fn losses(&self) -> String {
        match Stack::find(&self.wizard.dir) {
            Ok(Some(stack)) => reset::losses(&stack),
            Ok(None) => "There is no server in this folder.".into(),
            Err(e) => e.0,
        }
    }

    fn answer(&mut self, field: &'static str, short: bool) {
        let choices = self.wizard.choices(field);
        let value = match choices.get(self.at) {
            Some(c) => c.value.clone(),
            None => self.input.text(),
        };
        if self.wizard.waits_for_look(field) && !self.touched {
            self.error = Some(STILL_LOOKING.into());
            return;
        }
        let old_dir = self.wizard.dir.clone();
        if let Err(why) = self.wizard.answer(field, &value) {
            self.error = Some(why);
            return;
        }
        match field {
            "domain" => self.ask_dns(),
            "proxy.trusted_proxies" => {
                let known = matches!(self.wizard.from("proxy.software"), From::You);
                let first = self.wizard.answers.proxy.trusted_proxies.first();
                if let Some(host) = first.filter(|h| !known && !h.contains('/')) {
                    self.worker.begin(Task::Probe(host.clone()));
                }
            }
            _ => {}
        }
        if field == DIR && self.wizard.dir != old_dir {
            self.ask_about_volumes();
            if self.wizard.is_set_up() {
                return self.summary();
            }
        }
        let next = short.then(|| self.wizard.next_question(field)).flatten();
        match next {
            Some(field) => self.go(Screen::Ask { field, short }),
            None => {
                self.summary();
                // Back on the line that was opened, unless something is wrong elsewhere.
                let lines = self.wizard.lines(self.more);
                if !short && !self.wizard.has_problems() {
                    let line = lines.iter().position(|l| l.field == field);
                    self.at = line.unwrap_or(self.at);
                }
            }
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Start | Action::WriteOnly => {
                self.start = action == Action::Start;
                if let Some(ready) = self.ready.clone() {
                    self.work("Writing the files", Task::Write(ready));
                }
            }
            Action::Summary => self.summary(),
            Action::RulesReady => {
                if let Some(ready) = self.ready.clone() {
                    self.work("Starting the server", Task::Start(ready));
                }
            }
            Action::StartLater => self.finish_up(),
            Action::Retry => match self.retry {
                Screen::Firewall => self.act(Action::RulesReady),
                Screen::ResetWarning => self.go(Screen::ResetWarning),
                _ => self.plan(),
            },
            Action::SetUpProxy => {
                self.proxy = self.proxy_to_set_up();
                self.over = true;
            }
            Action::MakeDns => {
                self.dns = self.dns_to_make();
                self.over = true;
            }
            Action::CheckAgain => self.check(),
            Action::AllSteps => self.go(Screen::AllSteps),
            Action::Done => self.go(Screen::Done),
            Action::Finish | Action::Leave => self.over = true,
            Action::Stay => {
                self.leaving = false;
                self.fill();
            }
            Action::ResetWarning => self.go(Screen::ResetWarning),
            Action::ResetWithBackup => self.go(Screen::ResetName { backup: true }),
            Action::ResetWithoutBackup => self.go(Screen::ResetName { backup: false }),
            Action::Begin => self.first_screen(),
            Action::DeleteToken => {
                if let Some(token) = self.old_token.take() {
                    let said = match std::fs::remove_file(&token) {
                        Ok(()) => "The token is deleted.".to_owned(),
                        Err(e) => format!("Could not delete the token: {e}"),
                    };
                    self.message = format!("{}\n{said}", self.message);
                    self.fill();
                }
            }
            Action::Reopen => {
                self.ready = None;
                self.written = None;
                self.started = None;
                match self.wizard.reopen() {
                    Ok(()) => self.summary(),
                    Err(e) => self.fail(e, Screen::Summary),
                }
            }
        }
    }

    /// Whether the DNS is where a record can hide the machine behind a proxy.
    fn needs_grey_cloud(&self) -> bool {
        self.wizard.dns_provider.as_deref() == Some("Cloudflare")
            && (self.wizard.answers.proxy.kind != Kind::Tunnel
                && self.wizard.answers.proxy.hops() == 1)
    }

    fn title(&self) -> String {
        match self.screen {
            _ if self.leaving => "Leave the wizard?".into(),
            Screen::Ask { field: DIR, .. } => "Where should the server's files go?".into(),
            Screen::Ask { field, .. } => settings::setting(field).question.into(),
            Screen::Summary if self.wizard.installed.is_some() => "Your server".into(),
            Screen::Summary => "Is this right?".into(),
            Screen::Locked(field) => {
                format!("{} cannot be changed", settings::setting(field).title)
            }
            Screen::Working(title) => title.into(),
            Screen::Failed => "That did not work".into(),
            Screen::Plan => "This is what will be written".into(),
            Screen::Firewall => "First, the firewall".into(),
            Screen::Done if self.started.is_some() => "Your server is running".into(),
            Screen::Done => "The files are written".into(),
            Screen::AllSteps => "Everything to do".into(),
            Screen::ResetWarning => "Full reset: read this first".into(),
            Screen::ResetName { .. } => "Type the server's domain to reset it".into(),
            Screen::ResetDone => "The old server is put aside".into(),
            Screen::Word => "This happened the last time".into(),
        }
    }
}

const STILL_LOOKING: &str = "Still looking at this machine. Wait a moment, or choose yourself.";

fn link_title(is_old: bool) -> &'static str {
    if is_old {
        "If you have not used it yet, open this link to become the administrator (it works once):"
    } else {
        "Open this link to become the administrator (it works once):"
    }
}

/// Runs it on this terminal until it is over, or until the terminal is gone. The terminal is as
/// before afterwards, also after a panic or a stop from outside.
pub fn run(app: &mut App) -> Result<()> {
    let failed = |e: std::io::Error| Error(format!("Could not use this terminal: {e}"));
    stop::listen()?;
    let mut terminal = ratatui::try_init().map_err(failed)?;
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        restore(info);
    }));
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let keys = Keys::read();
    let done = loop {
        if app.over {
            break Ok(());
        }
        app.tick();
        let drawn = terminal.draw(|frame| app.draw(frame)).map(drop);
        // Without its terminal it cannot go on.
        let is_gone = match keys.events.recv_timeout(Duration::from_millis(120)) {
            Ok(event) => {
                app.event(event);
                false
            }
            Err(e) => e == RecvTimeoutError::Disconnected,
        };
        if STOP.load(Ordering::Relaxed) || is_gone || drawn.is_err() {
            app.stop(|app| drop(terminal.draw(|frame| app.draw(frame))));
            break drawn;
        }
    };
    app.worker.cancel();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    // Whoever asks questions after this needs every line, so the keys are no longer read.
    let stopped = keys.stop();
    let _ = ratatui::try_restore();
    done.map_err(failed)?;
    if !stopped && (app.wants_proxy().is_some() || app.wants_dns().is_some()) {
        return Err(Error(
            "The terminal is still busy. Run harmony-deploy dns or proxy to go on.".into(),
        ));
    }
    Ok(())
}

/// The keys, from a thread of its own: when the terminal goes away while crossterm reads, it
/// tries again for ever. The other end closes when the terminal is gone.
struct Keys {
    events: Receiver<Event>,
    over: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Keys {
    /// True when the thread is gone, which it is not when crossterm tries for ever.
    fn stop(self) -> bool {
        self.over.store(true, Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(1);
        while !self.thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.thread.is_finished()
    }

    fn read() -> Self {
        let (send, events) = channel();
        let over = Arc::new(AtomicBool::new(false));
        let done = over.clone();
        let thread = std::thread::spawn(move || read_events(&send, &done));
        Self {
            events,
            over,
            thread,
        }
    }
}

fn read_events(send: &Sender<Event>, over: &AtomicBool) {
    let stdin = std::io::stdin();
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    loop {
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&wait)) {
            // crossterm still wants to hear about a window of another size: when that waits
            // for the next key, it takes the key's place.
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return,
        }
        let gone = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
        if fds[0].revents().intersects(gone) || over.load(Ordering::Relaxed) {
            return;
        }
        let mut got_any = false;
        while event::poll(Duration::ZERO).unwrap_or(false) {
            let Ok(event) = event::read() else { return };
            got_any = true;
            if send.send(event).is_err() {
                return;
            }
        }
        if !got_any && !fds[0].revents().is_empty() {
            // A part of a key: the rest comes.
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
