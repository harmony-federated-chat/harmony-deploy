// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Text from outside: what may be shown of it, and which lines of a log matter.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use crate::secrets;

/// Without colours, escape sequences and other control characters. Lines stay lines.
pub(super) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push(c),
            '\t' => out.push(' '),
            '\x1b' | '\u{9b}' => {
                let kind = if c == '\x1b' {
                    chars.next_if(|c| *c != '\n')
                } else {
                    Some('[')
                };
                match kind {
                    // Up to its last letter.
                    Some('[') => {
                        while let Some(c) = chars.next_if(|c| *c != '\n') {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                    // A title and the like, up to a bell or ESC \.
                    Some(']' | 'P' | 'X' | '^' | '_') => {
                        while let Some(c) = chars.next_if(|c| *c != '\n') {
                            if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                                break;
                            }
                        }
                    }
                    Some('(' | ')' | '#' | '%') => {
                        chars.next_if(|c| *c != '\n');
                    }
                    _ => {}
                }
            }
            // Those that turn the direction of the text can hide something too.
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The values that must never be shown, the longest first.
pub(super) struct Hidden(Vec<String>);

impl Hidden {
    /// Of `.env`, whatever has a name like a secret's: also the administrator's own.
    pub(super) fn of(env: &BTreeMap<String, String>) -> Self {
        let mut all: Vec<_> = env
            .iter()
            .filter(|(name, _)| secrets::is_name_of_one(name))
            .flat_map(|(_, value)| value.lines().chain([value.as_str()]))
            .filter(|v| v.len() >= 6)
            .map(str::to_owned)
            .collect();
        all.sort_by_key(|v| std::cmp::Reverse(v.len()));
        all.dedup();
        Self(all)
    }

    pub(super) fn hide(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.0 {
            text = text.replace(secret.as_str(), "***");
        }
        // Pocket ID's one-time sign-in links, and what looks like a session token.
        for marker in ["/lc/", "one-time-access-token/", "eyJ"] {
            let mut from = 0;
            while let Some(at) = text[from..].find(marker) {
                let start = from + at + marker.len();
                let end = end_of(&text, start, |c| {
                    c.is_ascii_alphanumeric() || "-_.".contains(c)
                });
                text.replace_range(start..end, "***");
                from = start;
            }
        }
        // user:password@ in an address.
        let mut from = 0;
        while let Some(at) = text[from..].find("://") {
            let start = from + at + 3;
            let end = end_of(&text, start, |c| {
                !(c.is_whitespace() || "\"'<>".contains(c))
            });
            if let Some((user, _)) = text[start..end].rsplit_once('@')
                && user.contains(':')
            {
                let user = start..start + user.len();
                text.replace_range(user, "***");
            }
            from = start;
        }
        text
    }

    /// A line of a log: besides the secrets it can hold those of others, and who the visitors
    /// were.
    pub(super) fn hide_line(&self, line: &str) -> String {
        without_addresses(&without_emails(&without_values(&self.hide(line))))
    }
}

/// Where the characters that are `part` end, from `start` on.
fn end_of(text: &str, start: usize, part: impl Fn(char) -> bool) -> usize {
    text[start..]
        .find(|c| !part(c))
        .map_or(text.len(), |n| start + n)
}

/// Where the characters that are `part` begin that end at `end`.
fn start_of(text: &str, end: usize, part: impl Fn(char) -> bool) -> usize {
    let same = text[..end].trim_end_matches(part);
    same.len()
}

/// Hides the value of each `name=value` and `name: value` whose name is one of a secret.
fn without_values(line: &str) -> String {
    let mut out = String::new();
    let mut rest = 0;
    for (at, _) in line.match_indices([':', '=']) {
        if at < rest {
            continue;
        }
        let name = line[..at].trim_end_matches(['"', '\'']);
        let name = &name[start_of(name, name.len(), |c| {
            c.is_alphanumeric() || "_-.".contains(c)
        })..];
        if !secrets::is_name_of_one(name) && !name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let mut start = end_of(line, at + 1, |c| c == ' ');
        let quote = line[start..].chars().next().filter(|c| "\"'".contains(*c));
        start += usize::from(quote.is_some());
        let word = |from| match quote {
            Some(quote) => end_of(line, from, |c| c != quote),
            None => end_of(line, from, |c| {
                !(c.is_whitespace() || ",;&)}\"'".contains(c))
            }),
        };
        let mut end = word(start);
        // `Bearer` alone is not the secret.
        if quote.is_none() && ["bearer", "basic"].contains(&&*line[start..end].to_lowercase()) {
            end = word(end_of(line, end, |c| c == ' '));
        }
        if end > start {
            out += &line[rest..start];
            out += "***";
            rest = end;
        }
    }
    out + &line[rest..]
}

fn without_emails(line: &str) -> String {
    let mut out = String::new();
    let mut rest = 0;
    for (at, _) in line.match_indices('@') {
        let start = start_of(line, at, |c| c.is_alphanumeric() || "._%+-".contains(c)).max(rest);
        let end = end_of(line, at + 1, |c| c.is_alphanumeric() || ".-".contains(c));
        if at >= rest && start < at && end > at + 1 {
            out += &line[rest..start];
            out += "<email>";
            rest = end;
        }
    }
    out + &line[rest..]
}

/// Replaces IP addresses, except those that mean the machine itself.
fn without_addresses(line: &str) -> String {
    let v4 = replace_runs(
        line,
        |c| c.is_ascii_digit() || c == '.',
        |run| {
            let ip: Ipv4Addr = run.parse().ok()?;
            (!ip.is_loopback() && !ip.is_unspecified()).then_some(())
        },
    );
    replace_runs(
        &v4,
        |c| c.is_ascii_hexdigit() || c == ':',
        |run| {
            let ip: Ipv6Addr = run.parse().ok()?;
            (!ip.is_loopback() && !ip.is_unspecified()).then_some(())
        },
    )
}

/// Replaces each run of the characters `part` that `is_one` finds to be an address.
fn replace_runs(
    line: &str,
    part: impl Fn(char) -> bool,
    is_one: impl Fn(&str) -> Option<()>,
) -> String {
    let mut out = String::new();
    let mut at = 0;
    while let Some(found) = line[at..].find(&part) {
        let mut start = at + found;
        let end = end_of(line, start, &part);
        // In the middle of a word it begins after the first colon: `of:2001:db8::1`.
        if line[..start].ends_with(char::is_alphanumeric) {
            start = line[start..end].find(':').map_or(end, |n| start + n + 1);
        }
        out += &line[at..start];
        let run = line[start..end].trim_end_matches('.');
        let run = run
            .strip_suffix(':')
            .filter(|r| !r.ends_with(':'))
            .unwrap_or(run);
        let whole = !line[end..].starts_with(char::is_alphanumeric);
        if whole && is_one(run).is_some() {
            out += "<address>";
            out += &line[start + run.len()..end];
        } else {
            out += &line[start..end];
        }
        at = end;
    }
    out + &line[at..]
}

/// Whether a line of a log tells of an error. A line that names its level is believed;
/// `error=none` in one about a request is no error.
pub(super) fn is_loud(line: &str) -> bool {
    let bad = |w: &str| {
        let w = w.to_ascii_lowercase();
        matches!(
            &*w,
            "error" | "err" | "fatal" | "ftl" | "panic" | "panicked" | "critical"
        )
    };
    let quiet = |w: &str| {
        matches!(
            w,
            "INFO" | "INF" | "DEBUG" | "DBG" | "TRACE" | "TRC" | "NOTICE" | "LOG"
        )
    };
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    let in_path = |c: char| in_word(c) || "-.%~".contains(c);
    let mut words = Vec::new();
    let mut at = 0;
    while let Some(found) = line[at..].find(in_word) {
        let start = at + found;
        at = end_of(line, start, in_word);
        // Not a part of an address or a path.
        if !line[..start_of(line, start, in_path)].ends_with('/') {
            words.push((&line[start..at], &line[at..]));
        }
    }
    let level = words.windows(2).find(|w| {
        let (name, after) = w[0];
        ["level", "lvl", "severity"].contains(&&*name.to_ascii_lowercase())
            && after.trim_start_matches('"').starts_with([':', '='])
    });
    if let Some(level) = level {
        return bad(level[1].0);
    }
    let first = words.iter().find(|(w, _)| bad(w) || quiet(w));
    first.is_some_and(|(w, _)| bad(w))
}

/// A path as a shell takes it.
pub(super) fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    if path
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+@:,".contains(c))
    {
        path
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters() {
        assert_eq!(plain("\x1b[1;31mERROR\x1b[0m a\tb\r\nc"), "ERROR a b\nc");
        assert_eq!(
            plain("a\x1b]0;x\x07b\x1b]0;y\x1b\\c\x1b(Bd\u{9b}2Je"),
            "abcde"
        );
        assert_eq!(plain("a\x1b[31\nb\x1b"), "a\nb");
        assert_eq!(plain("\u{202e}abc"), "abc");
    }

    #[test]
    fn what_is_hidden() {
        let env = BTreeMap::from([
            ("SMTP_PASSWORD".to_owned(), "abcdef".to_owned()),
            ("PLAIN".to_owned(), "visible".to_owned()),
        ]);
        let hidden = Hidden::of(&env);
        for (line, shown) in [
            ("x abcdefg visible", "x ***g visible"),
            ("12:01:02 password=a,b", "12:01:02 password=***,b"),
            (
                "{\"api_key\": \"a b\", \"n\":1}",
                "{\"api_key\": \"***\", \"n\":1}",
            ),
            ("Authorization: Bearer abc x", "Authorization: *** x"),
            ("Key (email)=(a@b.example)", "Key (email)=(<email>)"),
            ("duplicate key value: x", "duplicate key value: x"),
            ("smtp://me:pw@mail", "smtp://***@mail"),
            ("ip=198.51.100.9:80,", "ip=<address>:80,"),
            ("from:198.51.100.9.", "from:<address>."),
            (
                "of:2001:db8::1 [2001:db8::2]:443",
                "of:<address> [<address>]:443",
            ),
            (
                "std::fs at 10:11:12 on 127.0.0.1 ::1",
                "std::fs at 10:11:12 on 127.0.0.1 ::1",
            ),
            ("dead::beef::cafe v1.2.3", "dead::beef::cafe v1.2.3"),
        ] {
            assert_eq!(hidden.hide_line(line), shown);
        }
    }

    #[test]
    fn loud_lines() {
        for line in [
            "2026-12-26T10:00:00Z ERROR harmony: x",
            "FATAL:  the database system is starting up",
            "{\"level\":\"error\",\"msg\":\"https://a/b\"}",
            "thread 'main' panicked at src/main.rs:1:2:",
            "0: : ERROR: cannot bind",
            "error: no info",
        ] {
            assert!(is_loud(line), "{line}");
        }
        for line in [
            "INFO request error=none",
            "{\"error\":null,\"level\":\"info\"}",
            "GET /api/error/x 200",
            "GET /last-error 200",
            "INF request error_code=not_found",
            "2026-12-26 LOG:  no error",
            "0: : INFO: error log is off",
        ] {
            assert!(!is_loud(line), "{line}");
        }
    }

    #[test]
    fn paths_for_a_shell() {
        assert_eq!(quoted(Path::new("/opt/harmony")), "/opt/harmony");
        assert_eq!(
            quoted(Path::new("/my stacks/it's")),
            "'/my stacks/it'\\''s'"
        );
    }
}
