// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reading `.env` files.

use std::collections::BTreeMap;

/// The `KEY=value` lines, without quotes around the value.
pub fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("export ").unwrap_or(l).split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), unquote(v.trim()).to_owned()))
        .collect()
}

fn unquote(v: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(v)
}

#[cfg(test)]
mod tests {
    #[test]
    fn values() {
        let env = super::parse("# A=0\nA=1\nB = \"x y\"\nexport C='z=='\nD=\nnonsense\n");
        let get = |k: &str| env.get(k).map(String::as_str);
        assert_eq!(get("A"), Some("1"));
        assert_eq!(get("B"), Some("x y"));
        assert_eq!(get("C"), Some("z=="));
        assert_eq!(get("D"), Some(""));
        assert_eq!(env.len(), 4);
    }
}
