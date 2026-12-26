// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The wizard on the screen. It draws and takes keys; what the answers mean is in
//! [`crate::wizard`], and what takes time is in [`crate::work`]. The look is in [`view`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;

use crate::ops::{Stack, reset};
use crate::proxy::Kind;
use crate::wizard::{DIR, From, Wizard};
use crate::work::{Check, News, Ready, Task, Worker};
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
            Self::CheckAgain => "Check again",
            Self::AllSteps => "Show everything to do",
            Self::Finish => "Finish",
            Self::Leave => "Leave",
            Self::Stay => "Stay",
            Self::ResetWarning => "Full reset ...",
            Self::ResetWithBackup => "Make a backup, then reset",
            Self::ResetWithoutBackup => "Reset without a backup",
            Self::Reopen => "Set up the new server",
        }
    }
}

pub struct App {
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
    started: bool,
    written: Option<PathBuf>,
    link: Option<String>,
    checks: Option<Vec<Check>>,
    /// What to say in [`Screen::Failed`] and [`Screen::ResetDone`].
    message: String,
    retry: Screen,
    turns: usize,
}

impl App {
    pub fn new(wizard: Wizard, mut worker: Box<dyn Worker>, colours: bool) -> Self {
        worker.begin(Task::Look);
        let mut app = Self {
            wizard,
            worker,
            screen: Screen::Summary,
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
            started: false,
            written: None,
            link: None,
            checks: None,
            message: String::new(),
            retry: Screen::Summary,
            turns: 0,
        };
        app.first_screen();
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
        }
    }

    pub fn is_over(&self) -> bool {
        self.over
    }

    /// What stays in the terminal afterwards, where it can be copied.
    pub fn last_words(&self) -> String {
        let mut s = String::new();
        if let Some(file) = &self.written {
            s += if self.started {
                "The server is running.\n"
            } else {
                "The files are written. The server has not been started.\n"
            };
            s += &format!("What to do now is in {}\n", file.display());
        } else {
            s += "Nothing was written. Your answers are remembered: run harmony-deploy again to go on.\n";
        }
        if let Some(link) = &self.link {
            s += &format!("Open this link to become the administrator (it works once):\n{link}\n");
        }
        s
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

    /// The summary, with the cursor on what is wrong or on the way forward.
    fn summary(&mut self) {
        self.go(Screen::Summary);
        let lines = self.wizard.lines(self.more);
        self.at = lines
            .iter()
            .position(|l| l.problem.is_some())
            .unwrap_or(lines.len() + 1);
    }

    fn work(&mut self, title: &'static str, task: Task) {
        self.log.clear();
        self.go(Screen::Working(title));
        self.worker.begin(task);
    }

    fn plan(&mut self) {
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
                self.wizard.found(look);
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
                self.ready = Some(Arc::new(ready));
                self.go(Screen::Plan);
            }
            News::Written(Ok(file)) => {
                self.written = Some(file);
                self.wizard.written();
                let Some(ready) = self.ready.clone() else {
                    return;
                };
                if !self.start {
                    self.finish_up();
                } else if ready.needs_firewall {
                    self.go(Screen::Firewall);
                } else {
                    self.work("Starting the server", Task::Start(ready));
                }
            }
            News::Started(Ok(link)) => {
                self.started = true;
                self.link = link;
                self.finish_up();
            }
            News::Checked(all) => self.checks = Some(all),
            News::Reset(Ok(text)) => {
                self.message = text;
                self.go(Screen::ResetDone);
            }
            News::Planned(Err(e)) | News::Written(Err(e)) => self.fail(e, Screen::Summary),
            News::Started(Err(e)) => self.fail(e, Screen::Firewall),
            News::Reset(Err(e)) => self.fail(e, Screen::ResetWarning),
        }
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
            Screen::Summary => self.wizard.lines(self.more).len() + 2,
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
            Screen::Done => vec![Action::Finish, Action::CheckAgain, Action::AllSteps],
            Screen::AllSteps => vec![Action::Done],
            Screen::ResetWarning => vec![
                Action::Summary,
                Action::ResetWithBackup,
                Action::ResetWithoutBackup,
            ],
            Screen::ResetDone => vec![Action::Reopen],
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
                match self.at.checked_sub(lines.len()) {
                    None if lines[self.at].locked => {
                        self.go(Screen::Locked(lines[self.at].field));
                    }
                    None => {
                        let field = lines[self.at].field;
                        self.go(Screen::Ask {
                            field,
                            short: false,
                        });
                        self.error = self.wizard.problem(field);
                    }
                    Some(0) => {
                        self.more = !self.more;
                        self.at = self.wizard.lines(self.more).len();
                        self.touched = true;
                    }
                    Some(_) if self.wizard.has_problems() => self.summary(),
                    Some(_) => self.plan(),
                }
            }
            Screen::ResetName { backup } => {
                let domain = self.input.text();
                if Some(&*domain.trim()) != self.domain().as_deref() {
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
            Action::Reopen => {
                self.ready = None;
                self.written = None;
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
            Screen::Done if self.started => "Your server is running".into(),
            Screen::Done => "The files are written".into(),
            Screen::AllSteps => "Everything to do".into(),
            Screen::ResetWarning => "Full reset: read this first".into(),
            Screen::ResetName { .. } => "Type the server's domain to reset it".into(),
            Screen::ResetDone => "The old server is put aside".into(),
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

/// Runs it on this terminal until it is over. The terminal is as before afterwards, also after a
/// panic or a stop from outside.
pub fn run(app: &mut App) -> Result<()> {
    let failed = |e: std::io::Error| Error(format!("Could not use this terminal: {e}"));
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))
        .map_err(|e| Error(format!("Could not listen for a stop: {e}")))?;
    let mut terminal = ratatui::try_init().map_err(failed)?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let done = (|| {
        while !app.over && !STOP.load(Ordering::Relaxed) {
            app.tick();
            terminal.draw(|frame| app.draw(frame))?;
            if event::poll(Duration::from_millis(120))? {
                app.event(event::read()?);
            }
        }
        Ok(())
    })();
    app.worker.cancel();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    done.map_err(failed)
}
