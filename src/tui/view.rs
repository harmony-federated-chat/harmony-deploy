// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What each screen looks like. Only plain characters, and nothing that only a colour tells.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::input::{reflow, wrap};
use super::{App, Below, Outcome, Screen, link_title};
use crate::answers;
use crate::report;
use crate::settings;
use crate::wizard::DIR;
use crate::work::STEPS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Plain,
    Bold,
    Dim,
    Good,
    Bad,
    Chosen,
}

struct Row {
    text: String,
    look: Look,
}

/// The rows, the one that has to be seen, and the place of the cursor in it.
#[derive(Default)]
struct Body {
    rows: Vec<Row>,
    focus: Option<usize>,
    cursor: Option<usize>,
}

impl Body {
    fn add(&mut self, width: usize, look: Look, text: &str) {
        for text in wrap(text, width) {
            self.rows.push(Row { text, look });
        }
    }
    fn gap(&mut self) {
        self.add(1, Look::Plain, "\n");
    }
    fn field(&mut self, width: usize, input: &super::Input) {
        let (text, at) = input.view(width.saturating_sub(4));
        self.focus = Some(self.rows.len());
        self.cursor = Some(at + 2);
        self.add(width, Look::Bold, &format!("> {text}"));
        self.add(width, Look::Dim, &"-".repeat(width.min(70)));
    }
}

impl App {
    fn style(&self, look: Look) -> Style {
        let plain = Style::default();
        let colour = |c| if self.colours { plain.fg(c) } else { plain };
        match look {
            Look::Plain => plain,
            Look::Bold => plain.add_modifier(Modifier::BOLD),
            Look::Dim => plain.add_modifier(Modifier::DIM),
            Look::Good => colour(Color::Green),
            Look::Bad => colour(Color::Red).add_modifier(Modifier::BOLD),
            Look::Chosen => plain.add_modifier(Modifier::REVERSED),
        }
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        if width < 40 || height < 12 {
            let text = "Please make this window larger: at least 40 x 12.";
            frame.render_widget(Paragraph::new(wrap(text, width.max(1)).join("\n")), area);
            return;
        }
        let inner = width - 2;
        let actions = self.actions();
        let body = self.body(inner);
        let bottom = if actions.is_empty() {
            0
        } else {
            actions.len() + 1
        };
        // Title and gap above, gap and keys below.
        let room = height - 4 - bottom;
        let end = body.rows.len().saturating_sub(room);
        self.scroll_end = if actions.is_empty() { 0 } else { end };
        self.page = room.saturating_sub(1).max(1);
        let scroll = match body.focus {
            // What is chosen stays in sight, with what is written about it.
            Some(focus) => (focus + 4).saturating_sub(room).min(end).min(focus),
            None => self.scroll.min(end),
        };
        self.scroll = if body.focus.is_some() { 0 } else { scroll };

        let mut lines = vec![self.header(inner), Line::default()];
        for row in body.rows.iter().skip(scroll).take(room) {
            lines.push(Line::styled(row.text.clone(), self.style(row.look)));
        }
        lines.resize(2 + room, Line::default());
        let below = end - scroll;
        lines.push(if below > 0 {
            Line::styled(
                format!("-- {below} more lines below --"),
                self.style(Look::Dim),
            )
        } else {
            Line::default()
        });
        for (i, action) in actions.iter().enumerate() {
            let (mark, look) = if i == self.at {
                (">", Look::Chosen)
            } else {
                (" ", Look::Plain)
            };
            lines.push(Line::styled(
                format!("{mark} {} ", action.label()),
                self.style(look),
            ));
        }
        lines.resize(height - 1, Line::default());
        lines.push(Line::styled(self.keys(), self.style(Look::Dim)));
        let inside = Rect::new(1, 0, area.width - 2, area.height);
        frame.render_widget(Paragraph::new(lines), inside);
        if let (Some(cursor), Some(focus)) = (body.cursor, body.focus)
            && !self.leaving
        {
            let y = 2 + focus.saturating_sub(scroll);
            frame.set_cursor_position(Position::new(cursor as u16 + 1, y as u16));
        }
    }

    fn header(&self, width: usize) -> Line<'static> {
        let title = self.title();
        let place = match self.screen {
            Screen::Ask { field, short: true } if !self.leaving => {
                let all = self.wizard.questions();
                let at = all.iter().position(|f| *f == field).unwrap_or(0);
                format!("Question {} of {}", at + 1, all.len())
            }
            _ => "Harmony setup".to_owned(),
        };
        let gap = width.saturating_sub(title.chars().count() + place.len());
        let title: String = title.chars().take(width).collect();
        let mut spans = vec![Span::styled(title, self.style(Look::Bold))];
        if gap > 1 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(place, self.style(Look::Dim)));
        }
        Line::from(spans)
    }

    fn keys(&self) -> String {
        match self.screen {
            Screen::Working(_) => "Ctrl-C stop",
            _ if self.leaving => "Up/Down choose   Enter go on   Esc stay",
            _ if self.types() => "Enter go on   Esc back   Ctrl-U clear the line   Ctrl-C leave",
            Screen::Summary => "Up/Down choose   Enter change or go on   Esc back   Ctrl-C leave",
            _ if self.scroll_end > 0 => {
                "Up/Down read   Tab next choice   Enter do it   Esc back   Ctrl-C leave"
            }
            _ => "Up/Down choose   Enter go on   Esc back   Ctrl-C leave",
        }
        .to_owned()
    }

    fn body(&self, w: usize) -> Body {
        let mut b = Body::default();
        if self.leaving {
            let text = match self.outcome {
                Outcome::Nothing => {
                    "Nothing has been written. Your answers are remembered, so you can go on \
                     later: just run harmony-deploy again."
                        .into()
                }
                _ => format!("{}\nThis is shown once more in the terminal.", self.state()),
            };
            b.add(w, Look::Plain, &text);
            return b;
        }
        match self.screen {
            Screen::Ask { field, .. } => self.question(&mut b, w, field),
            Screen::Summary => self.show_summary(&mut b, w),
            Screen::Locked(field) if settings::ACCOUNT.contains(&field) => {
                let value = self.wizard.value(field);
                let now = if value.is_empty() {
                    "It was not chosen here.".to_owned()
                } else {
                    format!("It is {value}.")
                };
                b.add(w, Look::Bold, &now);
                b.gap();
                b.add(
                    w,
                    Look::Plain,
                    self.wizard.locked(field).unwrap_or_default(),
                );
            }
            Screen::Locked(field) => {
                let value = self.wizard.value(field);
                b.add(
                    w,
                    Look::Bold,
                    &format!("It is {value}, and it stays that way."),
                );
                b.gap();
                b.add(
                    w,
                    Look::Plain,
                    self.wizard.locked(field).unwrap_or_default(),
                );
                b.gap();
                b.add(
                    w,
                    Look::Plain,
                    "It was fixed when the server started for the first time. The only way to \
                     another one is a full reset: a new, empty server. The old data is kept.",
                );
            }
            Screen::Working(_) => self.show_work(&mut b, w),
            Screen::Failed => {
                b.add(w, Look::Plain, &self.message);
                if self.written.is_some() {
                    b.gap();
                    b.add(w, Look::Plain, "The files are written.");
                }
            }
            Screen::Plan => self.show_plan(&mut b, w),
            Screen::Firewall => {
                b.add(
                    w,
                    Look::Plain,
                    "The files are written, and the server is not started yet.",
                );
                if let Some(ready) = &self.ready
                    && let Some(f) = &ready.plan.firewall
                {
                    b.gap();
                    // With podman there are none.
                    if !ready.podman {
                        b.add(
                            w,
                            Look::Bold,
                            &format!("To copy the commands: {}", self.steps_file()),
                        );
                        b.gap();
                    }
                    b.add(w, Look::Plain, &reflow(&report::firewall(f, ready.podman)));
                }
            }
            Screen::Done => self.show_done(&mut b, w),
            Screen::AllSteps => {
                b.add(
                    w,
                    Look::Bold,
                    &format!("To copy from: {}", self.steps_file()),
                );
                b.gap();
                if let Some(ready) = &self.ready {
                    b.add(
                        w,
                        Look::Plain,
                        &reflow(&ready.steps(self.started.is_some())),
                    );
                }
            }
            Screen::ResetWarning => b.add(w, Look::Plain, &self.losses()),
            Screen::ResetName { backup } => {
                b.add(
                    w,
                    Look::Plain,
                    if backup {
                        "First a backup is made. Then the server stops, and everything is moved aside."
                    } else {
                        "No backup is made. The server stops, and everything is moved aside."
                    },
                );
                b.gap();
                let domain = self.domain().unwrap_or_default();
                b.add(w, Look::Plain, &format!("Type {domain} to go on:"));
                b.gap();
                b.field(w, &self.input);
                if let Some(e) = &self.error {
                    b.gap();
                    b.add(w, Look::Bad, e);
                }
            }
            Screen::ResetDone | Screen::Word => b.add(w, Look::Plain, &self.message),
        }
        b
    }

    fn question(&self, b: &mut Body, w: usize, field: &'static str) {
        let help = if field == DIR {
            "Settings and data are kept together in one folder. A new one is made for you."
        } else {
            settings::setting(field).help
        };
        b.add(w, Look::Plain, help);
        b.gap();
        let choices = self.wizard.choices(field);
        if choices.is_empty() {
            b.field(w, &self.input);
        }
        // Said under the field while it is typed.
        if field == "admin_username" {
            let name = self.input.text().trim().to_ascii_lowercase();
            match answers::check_username(&name) {
                _ if name.is_empty() => {}
                Ok(()) => {
                    let domain = &self.wizard.answers.domain;
                    b.add(w, Look::Good, &format!("{name}@{domain}"));
                }
                Err(why) if self.error.is_none() => b.add(w, Look::Bad, &why),
                Err(_) => {}
            }
        }
        for (i, c) in choices.iter().enumerate() {
            let chosen = i == self.at;
            if chosen {
                b.focus = Some(b.rows.len());
            }
            let (mark, look) = if chosen {
                (">", Look::Chosen)
            } else {
                (" ", Look::Plain)
            };
            b.add(w, look, &format!("{mark} {} ", c.label));
            if !c.help.is_empty() {
                b.add(w, Look::Dim, &format!("    {}", c.help));
            }
        }
        if let Some(e) = &self.error {
            b.gap();
            b.add(w, Look::Bad, e);
        } else if !self.touched && self.wizard.waits_for_look(field) {
            b.gap();
            b.add(w, Look::Bold, "Still looking at this machine ...");
        } else if !self.touched {
            let mark = self.wizard.from(field).mark();
            if !mark.is_empty() {
                b.gap();
                b.add(w, Look::Dim, &format!("Filled in: {mark}."));
            }
        }
        if let Some(hint) = self.wizard.hint(field) {
            b.gap();
            b.add(w, Look::Plain, &hint);
        }
        if let Some(what) = self.wizard.consequence(field) {
            b.gap();
            b.add(w, Look::Bold, &format!("If you change this: {what}"));
        }
        if field == DIR {
            for warning in self.wizard.look.warnings() {
                b.gap();
                b.add(w, Look::Bold, &warning);
            }
        }
    }

    fn show_summary(&self, b: &mut Body, w: usize) {
        for note in &self.wizard.notes {
            // The whole reason is on the screen of the locked setting.
            let first = note.lines().next().unwrap_or_default();
            b.add(w, Look::Bad, &format!("Note: {first}"));
        }
        if !self.wizard.notes.is_empty() {
            b.gap();
        }
        let lines = self.wizard.lines(self.more);
        for (i, line) in lines.iter().enumerate() {
            let chosen = i == self.at;
            let mark = if chosen { ">" } else { " " };
            let value = match &*line.value {
                "" => "(empty)",
                v => v,
            };
            let mut text = format!("{mark} {:<29}{value}", line.title);
            if line.locked {
                text += "  [locked]";
            }
            let look = match line {
                _ if chosen => Look::Chosen,
                l if l.problem.is_some() => Look::Bad,
                l if l.locked => Look::Dim,
                _ => Look::Plain,
            };
            let short: String = text.chars().take(w).collect();
            if chosen {
                b.focus = Some(b.rows.len());
            }
            let is_cut = chosen && short != text;
            b.rows.push(Row { text: short, look });
            if is_cut {
                b.add(w, Look::Plain, &format!("    {value}"));
            }
            if let Some(problem) = &line.problem {
                b.add(w, Look::Bad, &format!("    {problem}"));
            } else if chosen {
                let from = line.from.mark();
                let about = match (line.locked, line.field) {
                    (true, _) => "Cannot be changed any more. Enter tells why.".to_owned(),
                    (_, DIR) => from,
                    (_, field) if from.is_empty() => settings::setting(field).help.into(),
                    _ => format!("Filled in: {from}."),
                };
                b.add(w, Look::Dim, &format!("    {about}"));
            } else if matches!(
                line.from,
                crate::wizard::From::CommandLine | crate::wizard::From::Variable(_)
            ) {
                b.add(w, Look::Dim, &format!("    {}", line.from.mark()));
            }
            if let Some(now) = &line.now {
                b.add(w, Look::Bold, &format!("    not applied yet, now: {now}"));
            }
        }
        b.gap();
        let more = if self.more {
            "Fewer settings"
        } else {
            "More settings"
        };
        let on = if self.wizard.has_problems() {
            "Go on (first fill in what is missing)"
        } else {
            "This is right, go on"
        };
        for (i, below) in self.below().into_iter().enumerate() {
            let label = match below {
                Below::More => more,
                Below::Forget => "Forget the changes that are not applied",
                Below::On => on,
            };
            let chosen = self.at == lines.len() + i;
            if chosen {
                b.focus = Some(b.rows.len());
            }
            let (mark, look) = if chosen {
                (">", Look::Chosen)
            } else {
                (" ", Look::Plain)
            };
            b.add(w, look, &format!("{mark} {label} "));
        }
        b.gap();
        b.add(
            w,
            Look::Dim,
            "Nothing is written yet. You see the files first.",
        );
    }

    fn show_work(&self, b: &mut Body, w: usize) {
        for (i, step) in self.log.iter().enumerate() {
            let last = i + 1 == self.log.len();
            let look = if last { Look::Bold } else { Look::Dim };
            let mark = if last { "..." } else { "done" };
            b.add(w, look, &format!("  {mark:<5}{step}"));
        }
        b.gap();
        let dots = ["|", "/", "-", "\\"][self.turns / 2 % 4];
        b.add(
            w,
            Look::Plain,
            &format!("{dots} This can take a few minutes the first time."),
        );
        b.focus = Some(b.rows.len() - 1);
    }

    fn show_plan(&self, b: &mut Body, w: usize) {
        let Some(ready) = &self.ready else { return };
        if let Some(why) = &ready.cannot_start {
            b.add(w, Look::Bad, "The server cannot be started from here yet:");
            b.add(w, Look::Plain, why);
            b.gap();
        }
        b.add(
            w,
            Look::Plain,
            "Nothing is written before you choose below. These are the settings of your server, \
             and the folders for its data:",
        );
        b.gap();
        b.add(w, Look::Plain, &report::changes(&ready.plan));
        if !ready.plan.warnings.is_empty() {
            b.gap();
            b.add(w, Look::Bold, &report::warnings(&ready.plan));
        }
        b.gap();
        b.add(w, Look::Plain, &reflow(&report::network(&ready.plan)));
    }

    fn steps_file(&self) -> String {
        self.written.as_ref().map_or_else(
            || self.wizard.dir.join(STEPS).display().to_string(),
            |p| p.display().to_string(),
        )
    }

    fn show_done(&self, b: &mut Body, w: usize) {
        let Some(ready) = &self.ready else { return };
        if let Some(started) = &self.started {
            if let Some(left) = &started.left {
                for line in left.lines() {
                    b.add(w, Look::Plain, line);
                }
                b.gap();
            }
            let admin = ready.plan.admin.after(&started.said);
            b.add(w, Look::Bold, report::address(&admin).trim_end());
            let engine = self.chosen.as_ref().map_or(&ready.engine, |c| &c.engine);
            let pocket_id = started.pocket_id.as_deref();
            let again = report::new_link(&ready.plan, engine, pocket_id, admin.login());
            if let Some(link) = &started.link {
                b.add(w, Look::Bold, link_title(started.is_old));
                b.add(w, Look::Good, link);
                b.add(
                    w,
                    Look::Dim,
                    "It opens once the website answers. You see it again when you finish.",
                );
                b.add(
                    w,
                    Look::Plain,
                    &format!("A new one, if it is lost: {again}"),
                );
            } else {
                b.add(
                    w,
                    Look::Bold,
                    "The server gave no link for the administrator.",
                );
                b.add(
                    w,
                    Look::Plain,
                    "That is right when somebody has used it already. If nobody has, get a new one:",
                );
                b.add(w, Look::Good, &again);
            }
            b.gap();
        } else {
            b.add(w, Look::Bold, report::address(&ready.plan.admin).trim_end());
            b.gap();
            b.add(
                w,
                Look::Bold,
                if ready.runs {
                    "The server still runs with the old files. The file below says how to start \
                     it with the new ones."
                } else {
                    "The server has not been started. The file below says how."
                },
            );
            b.gap();
        }
        let file = self.steps_file();
        b.add(
            w,
            Look::Plain,
            &format!("Everything to do, ready to copy: {file}"),
        );
        b.gap();
        b.add(w, Look::Bold, "Does it work from outside?");
        match &self.checks {
            None => b.add(w, Look::Plain, "  Checking ..."),
            Some(all) => {
                for c in all {
                    let (mark, look) = match c.good {
                        Some(true) => ("[ok]     ", Look::Good),
                        Some(false) => ("[not yet]", Look::Bad),
                        None => ("[?]      ", Look::Plain),
                    };
                    b.add(w, look, &format!("  {mark} {}: {}", c.what, c.says));
                }
            }
        }
        b.gap();
        b.add(w, Look::Bold, "If something is not ready yet:");
        let who = self.wizard.dns_provider.as_deref();
        b.add(
            w,
            Look::Plain,
            &format!(
                "  - Make the DNS records{}. New ones can take an hour.",
                who.map_or(" at your domain provider".into(), |w| format!(
                    ". Your DNS is at {w}"
                ))
            ),
        );
        if self.needs_grey_cloud() {
            b.add(
                w,
                Look::Plain,
                "  - In Cloudflare, set the records to \"DNS only\" (the grey cloud).",
            );
        }
        if !ready.plan.ports.is_empty() {
            let mut ports: Vec<_> = ready
                .plan
                .ports
                .iter()
                .map(|p| format!("{}/{}", p.number, p.protocol))
                .collect();
            ports.dedup();
            b.add(
                w,
                Look::Plain,
                &format!(
                    "  - Open these ports in the firewall, and forward them in your router: {}",
                    ports.join(", ")
                ),
            );
        }
        if ready.plan.proxy_steps.is_some() {
            b.add(
                w,
                Look::Plain,
                "  - Give your proxy its settings, see \"Show everything to do\".",
            );
        }
    }
}
