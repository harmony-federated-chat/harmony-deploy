// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy dns` against a small Cloudflare that only lives in memory. How it answers is
//! taken from the documentation of the API, and was not tried against Cloudflare.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "tok-en_never-shown-0123456789abcdefghij";
const HERE: &str = "203.0.113.10";
const CHAT: &str = "chat.example.org";
const AUTH: &str = "auth.example.org";
const TURN: &str = "turn.example.org";
const DOMAIN: &str = "example.org";

#[derive(Default)]
struct State {
    /// Name and id.
    zones: Vec<(String, String)>,
    records: Vec<Value>,
    /// The token may not change records.
    read_only: bool,
    redirects: bool,
    /// The zones are not taken over yet.
    pending: bool,
    /// A pending zone of the same name comes before the active one.
    pending_twin: bool,
    /// Somebody takes the record of the web name over when it is read the second time.
    taken_over: bool,
    /// A batch with this name in it fails, after its first operations.
    batch_fails: Option<&'static str>,
    /// Every request: method, path with query, and body.
    seen: Vec<(String, String, String)>,
    next: u64,
}

impl State {
    fn writes(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|(m, _, _)| m != "GET")
            .map(|(m, p, _)| format!("{m} {p}"))
            .collect()
    }

    fn add(&mut self, kind: &str, name: &str, content: &str, proxied: bool, comment: &str) {
        self.next += 1;
        let zone = self.zone_of(name);
        self.records.push(json!({
            "id": format!("r{}", self.next), "zone": zone, "type": kind, "name": name,
            "content": content, "proxied": proxied, "comment": comment, "ttl": 1,
        }));
    }

    fn zone_of(&self, name: &str) -> String {
        self.zones
            .iter()
            .filter(|(z, _)| name == z || name.ends_with(&format!(".{z}")))
            .max_by_key(|(z, _)| z.len())
            .map(|(_, id)| id.clone())
            .unwrap_or_default()
    }

    /// `type content [proxied]` of each record of the name, sorted.
    fn of(&self, name: &str) -> Vec<String> {
        let mut all: Vec<_> = self
            .records
            .iter()
            .filter(|r| r["name"] == name)
            .map(|r| {
                format!(
                    "{} {}{}",
                    r["type"].as_str().unwrap(),
                    r["content"].as_str().unwrap(),
                    if r["proxied"] == true { " proxied" } else { "" }
                )
            })
            .collect();
        all.sort();
        all
    }

    fn batch(&mut self, zone: &str, body: &Value) -> Result<(), (u32, &'static str)> {
        let list = |key: &str| body[key].as_array().cloned().unwrap_or_default();
        let fails = self.batch_fails;
        let is_failing = |name: &Value| fails.is_some_and(|n| name == n);
        for op in list("deletes") {
            let at = self.records.iter().position(|r| r["id"] == op["id"]);
            let at = at.ok_or((81044, "Record does not exist."))?;
            if is_failing(&self.records.remove(at)["name"]) && list("posts").is_empty() {
                return Err((1004, "DNS Validation Error"));
            }
        }
        for op in list("patches") {
            let record = self.records.iter_mut().find(|r| r["id"] == op["id"]);
            let record = record.ok_or((81044, "Record does not exist."))?;
            if op.get("type").is_some_and(|t| *t != record["type"]) {
                return Err((9999, "The type of a record cannot be changed."));
            }
            for (k, v) in op.as_object().unwrap() {
                record[k] = v.clone();
            }
            if is_failing(&record["name"]) {
                return Err((1004, "DNS Validation Error"));
            }
        }
        for mut made in list("posts") {
            if is_failing(&made["name"]) {
                return Err((1004, "DNS Validation Error"));
            }
            self.next += 1;
            made["id"] = json!(format!("r{}", self.next));
            made["zone"] = json!(zone);
            self.records.push(made);
        }
        Ok(())
    }

    fn answer(&mut self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if self.redirects {
            return (302, Value::Null);
        }
        let ok = |result: Value| {
            (
                200,
                json!({"success": true, "errors": [], "messages": [], "result": result}),
            )
        };
        let no = |status: u16, code: u32, why: &str| {
            (
                status,
                json!({"success": false, "errors": [{"code": code, "message": why}],
                       "messages": [], "result": null}),
            )
        };
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let value = |key: &str| {
            query
                .split('&')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.replace("%2A", "*"))
        };
        let Some(rest) = path.strip_prefix("/client/v4/zones") else {
            return no(404, 7003, "No route for the URI");
        };
        if rest.is_empty() {
            let name = value("name").unwrap_or_default();
            let status = if self.pending { "pending" } else { "active" };
            let mut all: Vec<_> = self
                .zones
                .iter()
                .filter(|(z, _)| *z == name)
                .map(|(z, id)| json!({"id": id, "name": z, "status": status}))
                .collect();
            if self.pending_twin && !all.is_empty() {
                all.insert(
                    0,
                    json!({"id": "zother", "name": name, "status": "pending"}),
                );
            }
            return ok(Value::Array(all));
        }
        let mut parts = rest.trim_start_matches('/').split('/');
        let zone = parts.next().unwrap_or_default().to_owned();
        if parts.next() != Some("dns_records") {
            return no(404, 7003, "No route for the URI");
        }
        let id = parts.next();
        if method != "GET" && self.read_only {
            return no(403, 10000, "Authentication error");
        }
        match (method, id) {
            ("GET", None) => {
                let name = value("name.exact").expect("asked by name");
                let asked = format!("name.exact={CHAT}&");
                let reads = self.seen.iter().filter(|(_, p, _)| p.contains(&asked));
                if self.taken_over && name == CHAT && reads.count() == 2 {
                    for r in self.records.iter_mut().filter(|r| r["name"] == CHAT) {
                        r["comment"] = json!("Kari's new site");
                        r["content"] = json!("192.0.2.77");
                    }
                }
                let all = self.records.iter();
                let all = all.filter(|r| r["zone"] == zone.as_str() && r["name"] == name.as_str());
                ok(Value::Array(all.cloned().collect()))
            }
            // All of it or nothing: deletes, then patches, then posts.
            ("POST", Some("batch")) => {
                let before = self.records.clone();
                match self.batch(&zone, &body) {
                    Ok(()) => ok(json!({})),
                    Err((code, why)) => {
                        self.records = before;
                        no(400, code, why)
                    }
                }
            }
            _ => no(405, 10405, "Method not allowed"),
        }
    }
}

struct Cloudflare {
    state: Arc<Mutex<State>>,
    url: String,
}

impl Cloudflare {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/client/v4", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            zones: vec![(DOMAIN.into(), "z1".into())],
            ..State::default()
        }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut words = line.split(' ');
                let method = words.next().unwrap_or_default().to_owned();
                let path = words.next().unwrap_or_default().to_owned();
                let mut length = 0;
                let mut authorized = false;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    authorized |= header.trim() == format!("Authorization: Bearer {TOKEN}");
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let mut state = shared.lock().unwrap();
                state
                    .seen
                    .push((method.clone(), path.clone(), body.clone()));
                let (status, value) = if authorized {
                    state.answer(&method, &path, &body)
                } else {
                    (
                        401,
                        json!({"success": false, "result": null,
                               "errors": [{"code": 1000, "message": "Invalid API Token"}]}),
                    )
                };
                let text = value.to_string();
                let extra = if status == 302 {
                    "Location: http://192.0.2.7/\r\n"
                } else {
                    ""
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\n{extra}Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        Self { state, url }
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }
}

struct Env {
    tmp: TempDir,
    cf: Cloudflare,
}

impl Env {
    fn new() -> Self {
        Self::with(&["--web-host", CHAT, "--public-ips", HERE])
    }

    fn with(flags: &[&str]) -> Self {
        let env = Self {
            tmp: TempDir::new().unwrap(),
            cf: Cloudflare::start(),
        };
        let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["init", "--yes", "--dir"])
            .arg(env.dir())
            .args(["--domain", DOMAIN, "--admin-email", "admin@example.org"])
            .args(flags)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        env
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("chat")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        command
            .arg("dns")
            .arg("--dir")
            .arg(self.dir())
            .args(args)
            .env("HARMONY_DEPLOY_CLOUDFLARE_API", &self.cf.url)
            .env("HARMONY_DEPLOY_CLOUDFLARE_TOKEN", TOKEN)
            .env_remove("HARMONY_DEPLOY_DNS_TARGET")
            .stdin(Stdio::null());
        command
    }

    fn output(command: &mut Command) -> (bool, String) {
        let out = command.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(!text.contains(TOKEN), "{text}");
        (out.status.success(), text)
    }

    /// With `--yes`, to where the settings lead.
    fn run(&self, target: &str) -> (bool, String) {
        Self::output(&mut self.command(&["--yes", "--target", target]))
    }

    fn good(&self) -> String {
        let (ok, text) = self.run(HERE);
        assert!(ok, "{text}");
        text
    }

    fn bad(&self) -> String {
        let (ok, text) = self.run(HERE);
        assert!(!ok, "{text}");
        text
    }

    fn writes(&self) -> Vec<String> {
        self.cf.with(|s| s.writes())
    }

    fn of(&self, name: &str) -> Vec<String> {
        self.cf.with(|s| s.of(name))
    }

    fn nothing_to_change(&self, target: &str) {
        let before = self.writes();
        let (ok, text) = self.run(target);
        assert!(ok && text.contains("Nothing to change"), "{text}");
        assert_eq!(self.writes(), before, "{text}");
    }
}

#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
}

fn a(ip: &str) -> Vec<String> {
    vec![format!("A {ip}")]
}

#[test]
fn everything_is_new() {
    let e = Env::new();
    let text = e.good();
    has(
        &text,
        &[CHAT, AUTH, TURN, "new", "public", HERE, "as they should be"],
    );
    for name in [DOMAIN, CHAT, AUTH, TURN] {
        assert_eq!(e.of(name), a(HERE), "{name}");
    }
    e.cf.with(|s| {
        assert!(s.records.iter().all(|r| r["comment"] == "harmony-deploy"));
        assert!(s.records.iter().all(|r| r["proxied"] == false));
        assert_eq!(s.records.len(), 4);
    });
    e.nothing_to_change(HERE);
}

#[test]
fn without_a_yes_or_a_target_nothing_is_written() {
    let e = Env::new();
    let (ok, text) = Env::output(&mut e.command(&["--target", HERE]));
    assert!(!ok, "{text}");
    has(&text, &["--yes", "Nothing was changed"]);
    let (ok, text) = Env::output(&mut e.command(&["--yes"]));
    assert!(!ok, "{text}");
    has(&text, &["--target", "public"]);
    assert_eq!(e.writes(), Vec::<String>::new());
}

#[test]
fn ours_is_changed_old_to_new() {
    let e = Env::new();
    e.good();
    let (ok, text) = e.run("198.51.100.7");
    assert!(ok, "{text}");
    has(&text, &[&format!("A {HERE} -> A 198.51.100.7")]);
    assert_eq!(e.of(CHAT), a("198.51.100.7"));
    // Voice goes to this machine, not to the other proxy.
    assert_eq!(e.of(TURN), a(HERE));
    e.nothing_to_change("198.51.100.7");
}

#[test]
fn a_name_as_target_and_back() {
    let e = Env::new();
    e.good();
    let (ok, text) = e.run("Proxy.Example.NET.");
    assert!(ok, "{text}");
    assert_eq!(e.of(CHAT), ["CNAME proxy.example.net"]);
    assert_eq!(e.of(TURN), a(HERE));
    e.nothing_to_change("proxy.example.net");
    e.good();
    assert_eq!(e.of(CHAT), a(HERE));
}

#[test]
fn somebody_elses_record_needs_its_own_yes() {
    let e = Env::new();
    e.cf.with(|s| {
        s.add("A", AUTH, "192.0.2.1", false, "my old one");
        s.add("A", CHAT, HERE, false, "");
        s.add("AAAA", CHAT, "2001:db8::1", false, "");
        s.add("MX", CHAT, "mail.example.org", false, "");
        s.add("A", "www.example.org", "192.0.2.9", false, "harmony-deploy");
    });
    let text = e.bad();
    has(
        &text,
        &[
            "not made by harmony-deploy",
            "192.0.2.1",
            "2001:db8::1",
            "Nothing was changed",
        ],
    );
    assert_eq!(e.writes(), Vec::<String>::new());
    assert_eq!(e.of(AUTH), a("192.0.2.1"));
    assert_eq!(e.of("www.example.org"), a("192.0.2.9"));
}

#[test]
fn a_website_at_the_domain_stays() {
    let e = Env::new();
    e.cf.with(|s| s.add("A", DOMAIN, "192.0.2.80", true, ""));
    let text = e.good();
    has(&text, &["website", "/.well-known/polyproto-core"]);
    assert_eq!(e.of(DOMAIN), ["A 192.0.2.80 proxied"]);
    assert_eq!(e.of(CHAT), a(HERE));
    e.nothing_to_change(HERE);
}

#[test]
fn a_proxied_web_name_stays_and_voice_does_not() {
    let e = Env::new();
    e.good();
    let before = e.writes().len();
    e.cf.with(|s| {
        for r in &mut s.records {
            r["proxied"] = json!(true);
        }
    });
    let text = e.good();
    has(&text, &["DNS only", "UDP"]);
    assert_eq!(e.writes().len(), before + 1);
    assert_eq!(e.of(CHAT), [format!("A {HERE} proxied")]);
    assert_eq!(e.of(TURN), a(HERE));
    has(&text, &[&format!("{HERE} becomes public")]);
    e.nothing_to_change(HERE);

    // Somebody else's needs its own yes for that too.
    let e = Env::new();
    e.cf.with(|s| s.add("A", TURN, HERE, true, ""));
    has(&e.bad(), &["not made by harmony-deploy", "UDP"]);
    assert_eq!(e.writes(), Vec::<String>::new());
}

/// The owner's own dynamic name is not one of the server's: it is never written, only said.
#[test]
fn a_dynamic_name_that_voice_leads_to_is_only_said_when_proxied() {
    let e = Env::with(&["--public-ips", "home.example.org"]);
    e.cf.with(|s| s.add("A", "home.example.org", "192.0.2.4", true, "harmony-deploy"));
    let (ok, text) = e.run("home.example.org");
    assert!(!ok, "{text}");
    has(
        &text,
        &[
            "home.example.org",
            "UDP",
            "DNS only",
            "192.0.2.4",
            "not changed here",
        ],
    );
    assert_eq!(e.of("home.example.org"), ["A 192.0.2.4 proxied"]);
    assert_eq!(e.of(TURN), ["CNAME home.example.org"]);
}

/// The same for a web name that voice leads to: a proxied web name stays.
#[test]
fn a_web_name_that_voice_leads_to_is_only_said_when_proxied() {
    let e = Env::with(&["--web-host", CHAT, "--public-ips", CHAT]);
    e.cf.with(|s| s.add("A", CHAT, "192.0.2.4", true, ""));
    let (ok, text) = e.run(CHAT);
    assert!(!ok, "{text}");
    has(&text, &["UDP", "DNS only", "192.0.2.4"]);
    assert_eq!(e.of(CHAT), ["A 192.0.2.4 proxied"]);
}

#[test]
fn a_wildcard_that_leads_there_is_enough() {
    let e = Env::new();
    e.cf.with(|s| s.add("A", "*.example.org", HERE, false, ""));
    let text = e.good();
    has(&text, &["*.example.org"]);
    assert_eq!(e.of(CHAT), Vec::<String>::new());
    assert_eq!(e.of(TURN), Vec::<String>::new());
    assert_eq!(e.of(DOMAIN), a(HERE));
    e.nothing_to_change(HERE);

    // One that leads elsewhere gets a record of its own over it.
    let e = Env::new();
    e.cf.with(|s| s.add("A", "*.example.org", "192.0.2.6", false, ""));
    has(&e.good(), &["until now answered by *.example.org"]);
    assert_eq!(e.of(CHAT), a(HERE));
    assert_eq!(e.of("*.example.org"), a("192.0.2.6"));
}

#[test]
fn the_zone_of_a_subdomain_of_its_own_is_taken() {
    let e = Env::new();
    e.cf.with(|s| s.zones.push((CHAT.into(), "z2".into())));
    e.good();
    e.cf.with(|s| {
        let zone =
            |name: &str| s.records.iter().find(|r| r["name"] == name).unwrap()["zone"].clone();
        assert_eq!(zone(CHAT), "z2");
        assert_eq!(zone(AUTH), "z1");
    });
    let e = Env::new();
    e.cf.with(|s| s.zones.clear());
    has(&e.bad(), &["no zone", "Zone:Read", "DNS:Edit"]);
}

#[test]
fn a_tunnel_makes_its_own_web_records_and_a_proxy_elsewhere_has_no_default() {
    let e = Env::with(&[
        "--public-ips",
        HERE,
        "--proxy",
        "tunnel",
        "--proxy-software",
        "cloudflared",
    ]);
    let (ok, text) = Env::output(&mut e.command(&["--yes"]));
    assert!(ok, "{text}");
    has(&text, &["tunnel"]);
    assert_eq!(e.of(DOMAIN), Vec::<String>::new());
    assert_eq!(e.of(TURN), a(HERE));
}

#[test]
fn missing_rights_are_said_in_one_line() {
    let e = Env::new();
    e.cf.with(|s| s.read_only = true);
    let text = e.bad();
    let line = text.lines().find(|l| l.contains("DNS:Edit")).expect(&text);
    has(line, &["Zone:Read"]);
    assert_eq!(e.writes().len(), 1);

    let e = Env::new();
    let (ok, text) = Env::output(e.command(&["--yes", "--target", HERE]).env(
        "HARMONY_DEPLOY_CLOUDFLARE_TOKEN",
        "another-token-that-is-wrong",
    ));
    assert!(!ok, "{text}");
    has(&text, &["Zone:Read", "DNS:Edit"]);
    assert!(!text.contains("another-token"), "{text}");
}

#[test]
fn the_token_comes_from_a_file_but_not_from_a_flag_or_the_global_key() {
    let e = Env::new();
    let file = e.tmp.path().join("token");
    std::fs::write(&file, format!("{TOKEN}\n")).unwrap();
    let (ok, text) = Env::output(
        e.command(&["--yes", "--target", HERE, "--token-file"])
            .arg(&file)
            .env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN"),
    );
    assert!(ok, "{text}");
    // Nothing is stored unasked.
    assert!(!e.dir().join("cloudflare-token").exists());
    // One that was stored before is used.
    std::fs::write(e.dir().join("cloudflare-token"), TOKEN).unwrap();
    let (ok, text) = Env::output(
        e.command(&["--yes", "--target", HERE])
            .env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN"),
    );
    assert!(ok, "{text}");
    std::fs::remove_file(e.dir().join("cloudflare-token")).unwrap();
    let (ok, text) = Env::output(
        e.command(&["--yes", "--target", HERE])
            .env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN"),
    );
    assert!(!ok, "{text}");
    has(&text, &["HARMONY_DEPLOY_CLOUDFLARE_TOKEN"]);
    assert!(!Env::output(&mut e.command(&["--token", "x"])).0);
    let hex = "0123456789abcdef".repeat(3);
    for key in [
        &hex[..37],
        &hex[..38],
        &hex[..40],
        &hex[..45],
        "cfk_abcdefgh",
    ] {
        let before = e.cf.with(|s| s.seen.len());
        let (ok, text) = Env::output(
            e.command(&["--yes", "--target", HERE])
                .env("HARMONY_DEPLOY_CLOUDFLARE_TOKEN", key),
        );
        assert!(!ok && !text.contains(key), "{text}");
        has(&text, &["global API key"]);
        assert_eq!(e.cf.with(|s| s.seen.len()), before);
    }
}

#[test]
fn the_token_goes_nowhere_else() {
    let e = Env::new();
    e.cf.with(|s| s.redirects = true);
    has(&e.bad(), &["redirect"]);
    assert_eq!(e.cf.with(|s| s.seen.len()), 1);
    // The address of the API is only for the tests, on this machine.
    let (ok, text) = Env::output(e.command(&["--yes", "--target", HERE]).env(
        "HARMONY_DEPLOY_CLOUDFLARE_API",
        "http://192.0.2.1/client/v4",
    ));
    assert!(!ok, "{text}");
    has(&text, &["HARMONY_DEPLOY_CLOUDFLARE_API"]);
}

#[test]
fn what_others_wrote_cannot_draw_on_the_terminal() {
    let e = Env::new();
    e.cf.with(|s| s.add("CNAME", CHAT, "x\u{1b}[2J\u{202e}y\nforged", false, ""));
    let text = e.bad();
    assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
    has(&text, &["x[2Jy forged"]);
    assert!(!text.lines().any(|l| l.starts_with("forged")), "{text}");
}

/// In a real terminal: the target and the token are asked for, somebody else's record has its
/// own question, and the token is kept only on a yes.
#[test]
fn in_a_terminal() {
    let e = Env::new();
    e.cf.with(|s| s.add("A", AUTH, "192.0.2.1", false, ""));
    let on_a_terminal = |steps: &[&str]| {
        let out = Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/terminal.py"))
            .arg(steps.join("\n"))
            .arg(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["dns", "--dir"])
            .arg(e.dir())
            .env("HARMONY_DEPLOY_CLOUDFLARE_API", &e.cf.url)
            .env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN")
            .env_remove("HARMONY_DEPLOY_DNS_TARGET")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(!said.contains(TOKEN), "{said}");
        assert!(out.status.success(), "{said}");
        said
    };
    let token = format!("type {TOKEN}\\r");
    // No to the other's record: the rest is done.
    let said = on_a_terminal(&[
        "read public",
        &format!("read [{HERE}]:"),
        r"type \r",
        "read API token (",
        &token,
        "read Change it? [y/N]",
        r"type n\r",
        "read Do this? [y/N]",
        r"type y\r",
        "read Keep the token",
        r"type \r",
        "end",
        "restored",
    ]);
    has(&said, &["ended 1"]);
    assert_eq!(e.of(AUTH), a("192.0.2.1"));
    assert_eq!(e.of(CHAT), a(HERE));
    assert!(!e.dir().join("cloudflare-token").exists());
    let said = on_a_terminal(&[
        &format!("read [{HERE}]:"),
        r"type \r",
        "read API token (",
        &token,
        "read Change it? [y/N]",
        r"type y\r",
        "read Keep the token",
        r"type y\r",
        "end",
        "restored",
    ]);
    has(&said, &["ended 0"]);
    assert_eq!(e.of(AUTH), a(HERE));
    let file = e.dir().join("cloudflare-token");
    assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), TOKEN);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_change_of_type_replaces_the_record_in_one_batch() {
    let e = Env::new();
    e.good();
    e.cf.with(|s| {
        s.add("AAAA", CHAT, "2001:db8::1", false, "harmony-deploy");
        s.seen.clear();
    });
    let (ok, text) = e.run("proxy.example.net");
    assert!(ok, "{text}");
    for name in [DOMAIN, CHAT, AUTH] {
        assert_eq!(e.of(name), ["CNAME proxy.example.net"], "{name}");
    }
    let writes = e.writes();
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert!(writes.iter().all(|w| w.ends_with("/dns_records/batch")));
    e.cf.with(|s| assert!(s.records.iter().all(|r| r["comment"] == "harmony-deploy")));
    let (ok, text) = e.run("2001:db8::7");
    assert!(ok, "{text}");
    assert_eq!(e.of(CHAT), ["AAAA 2001:db8::7"]);
}

#[test]
fn a_failed_change_leaves_the_name_as_it_was() {
    let e = Env::new();
    e.good();
    e.cf.with(|s| {
        s.add("AAAA", CHAT, "2001:db8::1", false, "harmony-deploy");
        s.batch_fails = Some(CHAT);
    });
    let (ok, text) = e.run("proxy.example.net");
    assert!(!ok, "{text}");
    has(&text, &["DNS Validation Error"]);
    assert_eq!(e.of(CHAT), [format!("A {HERE}"), "AAAA 2001:db8::1".into()]);
    assert_eq!(e.of(AUTH), ["CNAME proxy.example.net"]);
}

#[test]
fn a_record_that_changed_after_the_plan_is_left() {
    let e = Env::new();
    e.good();
    e.cf.with(|s| {
        s.seen.clear();
        s.taken_over = true;
    });
    let (ok, text) = e.run("198.51.100.7");
    assert!(!ok, "{text}");
    has(&text, &["changed since", "192.0.2.77"]);
    assert_eq!(e.of(CHAT), a("192.0.2.77"));
    assert_eq!(e.of(AUTH), a("198.51.100.7"));
    assert_eq!(e.writes().len(), 2);
}

#[test]
fn only_our_own_comment_is_our_mark() {
    let e = Env::new();
    e.cf.with(|s| {
        s.add(
            "A",
            CHAT,
            "192.0.2.1",
            false,
            "harmony-deployment of Ola, do not touch",
        )
    });
    has(&e.bad(), &["not made by harmony-deploy"]);
    assert_eq!(e.writes(), Vec::<String>::new());
}

#[test]
fn a_zone_that_is_not_active_is_said() {
    let e = Env::new();
    e.cf.with(|s| s.pending = true);
    has(&e.bad(), &["not active", DOMAIN]);
    // Also when there is nothing to write.
    has(&e.bad(), &["not active"]);

    // Of two zones with the name, the active one.
    let e = Env::new();
    e.cf.with(|s| s.pending_twin = true);
    e.good();
    assert_eq!(e.of(CHAT), a(HERE));
}

#[test]
fn a_name_that_is_delegated_elsewhere_is_said() {
    let e = Env::with(&[
        "--web-host",
        CHAT,
        "--auth-host",
        "auth.chat.example.org",
        "--public-ips",
        HERE,
    ]);
    e.cf.with(|s| s.add("NS", CHAT, "ns1.example.net", false, ""));
    has(&e.bad(), &["delegated"]);
    assert_eq!(e.of("auth.chat.example.org"), Vec::<String>::new());
    assert_eq!(
        e.of(CHAT),
        Vec::<String>::new()
            .into_iter()
            .chain(["NS ns1.example.net".into()])
            .collect::<Vec<String>>()
    );
}

#[test]
fn a_target_without_a_record_of_its_own_is_said() {
    let e = Env::new();
    let (ok, text) = e.run(AUTH);
    assert!(!ok, "{text}");
    has(&text, &["auth.example.org: has no record"]);
    assert_eq!(e.of(CHAT), ["CNAME auth.example.org"]);
    assert_eq!(e.of(AUTH), Vec::<String>::new());
}

#[test]
fn a_proxied_web_name_that_is_changed_is_said_to_stay_so() {
    let e = Env::new();
    e.good();
    e.cf.with(|s| {
        for r in s.records.iter_mut().filter(|r| r["name"] == CHAT) {
            r["proxied"] = json!(true);
        }
    });
    let (ok, text) = e.run("198.51.100.7");
    assert!(ok, "{text}");
    has(&text, &["stays proxied"]);
    assert_eq!(e.of(CHAT), ["A 198.51.100.7 proxied"]);
}

#[test]
fn ctrl_c_at_the_question_about_the_token_is_a_no() {
    let e = Env::new();
    let out = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/terminal.py"))
        .arg(
            [
                &format!("read [{HERE}]:"),
                r"type \r",
                "read API token (",
                &format!("type {TOKEN}\\r"),
                "read Do this? [y/N]",
                r"type y\r",
                "read Keep the token",
                r"type \x03",
                "end",
                "restored",
            ]
            .join("\n"),
        )
        .arg(env!("CARGO_BIN_EXE_harmony-deploy"))
        .args(["dns", "--dir"])
        .arg(e.dir())
        .env("HARMONY_DEPLOY_CLOUDFLARE_API", &e.cf.url)
        .env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN")
        .env_remove("HARMONY_DEPLOY_DNS_TARGET")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    has(&said, &["All records are as they should be", "ended 0"]);
    assert!(!said.contains("Nothing was changed"), "{said}");
    assert!(!e.dir().join("cloudflare-token").exists());
}

#[test]
fn a_token_file_that_others_can_read_is_said() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    let mode = |path: &PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for file in [e.tmp.path().join("token"), e.dir().join("cloudflare-token")] {
        std::fs::write(&file, TOKEN).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let own = file.starts_with(e.dir());
        let mut command = e.command(&["--yes", "--target", HERE]);
        command.env_remove("HARMONY_DEPLOY_CLOUDFLARE_TOKEN");
        if !own {
            command.arg("--token-file").arg(&file);
        }
        let (ok, text) = Env::output(&mut command);
        assert!(ok, "{text}");
        has(&text, &["others can read", file.to_str().unwrap()]);
        // Only our own file is closed.
        assert_eq!(mode(&file), if own { 0o600 } else { 0o644 }, "{text}");
    }
}
