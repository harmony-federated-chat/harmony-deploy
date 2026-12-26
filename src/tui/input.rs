// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One line of text that can be edited, and text that fits the screen.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Debug, Default)]
pub struct Input {
    text: Vec<char>,
    at: usize,
}

impl Input {
    pub fn new(text: &str) -> Self {
        let text: Vec<_> = text.chars().collect();
        Self {
            at: text.len(),
            text,
        }
    }

    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    /// Pasted text often ends with a new line.
    pub fn paste(&mut self, text: &str) {
        for c in text.trim().chars().filter(|c| !c.is_control()) {
            self.text.insert(self.at, c);
            self.at += 1;
        }
    }

    pub fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if control => *self = Self::default(),
            KeyCode::Char('a') if control => self.at = 0,
            KeyCode::Char('e') if control => self.at = self.text.len(),
            KeyCode::Char(c) if !control => {
                self.text.insert(self.at, c);
                self.at += 1;
            }
            KeyCode::Backspace if self.at > 0 => {
                self.at -= 1;
                self.text.remove(self.at);
            }
            KeyCode::Delete if self.at < self.text.len() => {
                self.text.remove(self.at);
            }
            KeyCode::Left => self.at = self.at.saturating_sub(1),
            KeyCode::Right => self.at = (self.at + 1).min(self.text.len()),
            KeyCode::Home => self.at = 0,
            KeyCode::End => self.at = self.text.len(),
            _ => {}
        }
    }

    /// The part around the cursor that fits, and where the cursor is in it.
    pub fn view(&self, width: usize) -> (String, usize) {
        let start = (self.at + 1).saturating_sub(width);
        let shown = self.text.iter().skip(start).take(width).collect();
        (shown, self.at - start)
    }
}

/// Breaks text into lines. A line that begins with spaces goes on with as many. Commands may be
/// longer than the screen; they are in a file too.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut all = Vec::new();
    for line in text.lines() {
        let indent = line.len() - line.trim_start().len();
        let first = " ".repeat(indent.min(width / 2));
        let list = line.trim_start().starts_with("- ");
        let pad = first.clone() + if list { "  " } else { "" };
        let mut now = first;
        let mut empty = true;
        for word in line.trim_start().split(' ') {
            let mut word = word;
            if !empty && now.chars().count() + 1 + word.chars().count() > width {
                all.push(std::mem::replace(&mut now, pad.clone()));
                empty = true;
            }
            if !empty {
                now.push(' ');
            }
            // A word that never fits.
            while now.chars().count() + word.chars().count() > width {
                let room = width.saturating_sub(now.chars().count()).max(1);
                let cut = word.char_indices().nth(room).map_or(word.len(), |(i, _)| i);
                now += &word[..cut];
                word = &word[cut..];
                all.push(std::mem::replace(&mut now, pad.clone()));
                if word.is_empty() {
                    break;
                }
            }
            now += word;
            empty = false;
        }
        all.push(now);
    }
    all
}

/// The texts for a plain terminal have lines of about 80 characters. Those that go on are put
/// together, so that they can be broken anew. Commands and tables stay as they are.
pub fn reflow(text: &str) -> String {
    let programs = [
        "iptables",
        "docker",
        "podman",
        "sudo",
        "cd",
        "systemctl",
        "loginctl",
    ];
    let is_prose = |line: &str| {
        let words = line.trim_start();
        !words.is_empty()
            && !words.contains("  ")
            && !words.starts_with(['-', '+', '@', '#'])
            && !programs.iter().any(|p| words.split(' ').next() == Some(p))
    };
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut out = String::new();
    let mut last: Option<&str> = None;
    for line in text.lines() {
        let goes_on = last.is_some_and(|l| {
            l.chars().count() > 68 && indent(l) == indent(line) && is_prose(l) && is_prose(line)
        });
        if goes_on {
            out.push(' ');
            out += line.trim_start();
        } else {
            if last.is_some() {
                out.push('\n');
            }
            out += line;
        }
        last = Some(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits() {
        let mut i = Input::new("chat.org");
        for code in [KeyCode::Left, KeyCode::Left, KeyCode::Left, KeyCode::Left] {
            i.key(code.into());
        }
        i.paste(".example\n");
        assert_eq!(i.text(), "chat.example.org");
        i.key(KeyCode::Backspace.into());
        i.key(KeyCode::Delete.into());
        assert_eq!(i.text(), "chat.examplorg");
        assert_eq!(i.view(5), ("ampl".to_owned() + "o", 4));
        i.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(i.text(), "");
    }

    #[test]
    fn puts_prose_together_but_not_commands() {
        let long = "x".repeat(70);
        let text = format!("{long}\nand on.\n  iptables {long}\n  iptables {long}\n  a  b\n");
        let want = format!("{long} and on.\n  iptables {long}\n  iptables {long}\n  a  b");
        assert_eq!(reflow(&text), want);
    }

    #[test]
    fn wraps() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("  - one two", 8), ["  - one", "    two"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 4), ["a", "", "b"]);
    }
}
