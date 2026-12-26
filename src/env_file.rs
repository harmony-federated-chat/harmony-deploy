// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reading `.env` files as compose does, and telling the administrator's own lines from ours.

use std::collections::BTreeMap;

/// Starts the part of `.env` with the administrator's own lines.
pub const OWN: &str = "# Your own lines. harmony-deploy keeps them.";

/// One `KEY=value`. It may take several lines when the value is in quotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub value: String,
    /// The value as it is written, with quotes and a comment after it.
    pub raw: String,
    /// The lines it takes: the first, and the one after the last.
    lines: (usize, usize),
}

pub fn entries(text: &str) -> Vec<Entry> {
    let lines: Vec<&str> = text.lines().collect();
    let mut all = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let first = at;
        at += 1;
        let line = lines[first].trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let quoted = rest.trim_start();
        let quote = quoted.chars().next().filter(|c| "\"'".contains(*c));
        let (value, raw) = quote
            .and_then(|quote| {
                // The closing quote may be on a later line.
                let mut raw = quoted.to_owned();
                loop {
                    if let Some(end) = closing(&raw, quote) {
                        let inner = &raw[1..end];
                        let value = if quote == '"' {
                            unescape(inner)
                        } else {
                            inner.to_owned()
                        };
                        return Some((value, raw.trim_end().to_owned()));
                    }
                    raw = format!("{raw}\n{}", lines.get(at)?);
                    at += 1;
                }
            })
            .unwrap_or_else(|| {
                at = first + 1;
                let end = [" #", "\t#"].iter().filter_map(|c| rest.find(c)).min();
                let value = rest[..end.unwrap_or(rest.len())].trim();
                (value.to_owned(), rest.trim().to_owned())
            });
        all.push(Entry {
            key: key.to_owned(),
            value,
            raw,
            lines: (first, at),
        });
    }
    all
}

/// Where the quote that `text` starts with is closed.
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    text.char_indices().skip(1).find_map(|(i, c)| {
        let end = c == quote && !escaped;
        escaped = c == '\\' && !escaped;
        end.then_some(i)
    })
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(c) => out.push(c),
            None => out.push('\\'),
        }
    }
    out
}

/// The values by name; the last one counts.
pub fn parse(text: &str) -> BTreeMap<String, String> {
    entries(text)
        .into_iter()
        .map(|e| (e.key, e.value))
        .collect()
}

/// What each line of a file is.
enum Line<'a> {
    /// The first line of an entry.
    Entry(&'a Entry),
    /// One more line of the entry before.
    More,
    Other(&'a str),
}

fn classify<'a>(text: &'a str, entries: &'a [Entry]) -> Vec<Line<'a>> {
    text.lines()
        .enumerate()
        .map(
            |(n, line)| match entries.iter().find(|e| (e.lines.0..e.lines.1).contains(&n)) {
                Some(e) if e.lines.0 == n => Line::Entry(e),
                Some(_) => Line::More,
                None => Line::Other(line),
            },
        )
        .collect()
}

/// `.env` without its header, in two parts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub ours: String,
    pub own: String,
}

impl Parts {
    /// `untouched`: whether a text is what we wrote. `ours`: whether a variable is ours.
    /// `generated`: the new version, to know our comments.
    pub fn of(
        body: &str,
        untouched: impl Fn(&str) -> bool,
        ours: impl Fn(&str) -> bool,
        generated: &str,
    ) -> Self {
        let (before, after) = body.split_once(&format!("{OWN}\n")).unwrap_or((body, ""));
        let before = format!("{}\n", before.trim_end());
        if untouched(&before) {
            return Self {
                ours: before,
                own: after.to_owned(),
            };
        }
        let mut parts = Self::default();
        let entries = entries(&before);
        let mut own = false;
        for (line, what) in before.lines().zip(classify(&before, &entries)) {
            match what {
                Line::Entry(e) => own = !ours(&e.key),
                Line::More => {}
                Line::Other(line) => {
                    own = !line.trim().is_empty() && !generated.lines().any(|l| l == line);
                }
            }
            let to = if own { &mut parts.own } else { &mut parts.ours };
            // What is taken out in between leaves no hole.
            if line.is_empty() && !own && to.ends_with("\n\n") {
                continue;
            }
            *to += line;
            to.push('\n');
        }
        parts.ours = format!("{}\n", parts.ours.trim_end());
        parts.own += after;
        parts
    }

    /// The names of the administrator's own variables.
    pub fn own_names(&self) -> Vec<String> {
        entries(&self.own).into_iter().map(|e| e.key).collect()
    }

    /// The part to add to the file.
    pub fn own_section(&self) -> String {
        if self.own.trim().is_empty() {
            String::new()
        } else {
            format!("\n{OWN}\n{}", self.own)
        }
    }
}

/// The file for showing: only values that are known to be `harmless`, and our own comments.
pub fn redact(text: &str, harmless: impl Fn(&str) -> bool, generated: &str) -> String {
    let entries = entries(text);
    classify(text, &entries)
        .into_iter()
        .map(|line| match line {
            Line::Entry(e) if harmless(&e.key) && !e.value.contains('\n') => {
                format!("{}={}\n", e.key, e.value)
            }
            Line::Entry(e) => format!("{}=<hidden>\n", e.key),
            Line::More => String::new(),
            Line::Other(l) if l.is_empty() || l == OWN || generated.lines().any(|g| g == l) => {
                format!("{l}\n")
            }
            Line::Other(_) => "# <hidden>\n".to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let env = parse(concat!(
            "# A=0\nA=1\nB = \"x y\"\nexport C='z=='\nD=\nnonsense\nE=a#b # c\nF= # c\n",
            "G='a # b' # c\nH=\"a\\\"b\\nc\"\nI=\"one\nJ=two\"\nK=\"open\nL='\\n'\nA=2\n",
        ));
        let get = |k: &str| env.get(k).map(String::as_str);
        assert_eq!(get("A"), Some("2"));
        assert_eq!(get("B"), Some("x y"));
        assert_eq!(get("C"), Some("z=="));
        assert_eq!(get("D"), Some(""));
        assert_eq!(get("E"), Some("a#b"));
        assert_eq!(get("F"), Some(""));
        assert_eq!(get("G"), Some("a # b"));
        assert_eq!(get("H"), Some("a\"b\nc"));
        assert_eq!(get("I"), Some("one\nJ=two"));
        assert_eq!(get("K"), Some("\"open"));
        assert_eq!(get("L"), Some("\\n"));
        assert_eq!(env.len(), 11);
    }

    #[test]
    fn hidden() {
        let text = "# ours\nA=1\nS=abc\n T = 'abc'\n#U=abc\nexport V=\"x\nabc\"\nabc\n";
        let out = redact(text, |k| k == "A", "# ours\n");
        assert_eq!(
            out,
            "# ours\nA=1\nS=<hidden>\nT=<hidden>\n# <hidden>\nV=<hidden>\n# <hidden>\n"
        );
    }
}
