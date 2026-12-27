// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy proxy` against a small Nginx Proxy Manager that only lives in memory.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use harmony_deploy::npm::{self, Address, Api};
use serde_json::{Value, json};
use tempfile::TempDir;

const EMAIL: &str = "boss@example.net";
const PASSWORD: &str = "p4ss-w0rd-never-shown";
const CHAT: &str = "chat.example.org";
const AUTH: &str = "auth.example.org";
const DOMAIN: &str = "example.org";

#[derive(Default)]
struct State {
    proxy: Vec<Value>,
    redirect: Vec<Value>,
    dead: Vec<Value>,
    certificates: Vec<Value>,
    /// The code of the second factor, when the account has one.
    second_factor: Option<String>,
    certificate_fails: bool,
    offline: Option<&'static str>,
    /// This many writes go through, then the connection is dropped on each.
    writes_left: Option<usize>,
    /// Every answer is a redirect to another place.
    redirects: bool,
    /// The account, when it is not the administrator's.
    me: Option<Value>,
    /// Something in front of it gives up while it asks Let's Encrypt.
    gateway_gives_up: bool,
    /// A host cannot be read back after it was written.
    no_reading_back: bool,
    /// Every request: method, path and body.
    seen: Vec<(String, String, String)>,
    next: u64,
}

impl State {
    fn writes(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|(m, p, _)| m != "GET" && !p.starts_with("/api/tokens"))
            .map(|(m, p, _)| format!("{m} {p}"))
            .collect()
    }

    fn names(list: &[Value]) -> Vec<String> {
        list.iter()
            .map(|h| h["domain_names"][0].as_str().unwrap().to_owned())
            .collect()
    }

    fn host(&self, name: &str) -> Value {
        let all = self.proxy.iter().chain(&self.redirect);
        all.into_iter()
            .find(|h| h["domain_names"][0] == name)
            .unwrap_or_else(|| panic!("no host {name}"))
            .clone()
    }

    fn answer(&mut self, method: &str, path: &str, body: &str) -> Option<(u16, Value)> {
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if self.redirects {
            return Some((302, Value::Null));
        }
        let refused = |why: &str| Some((400, json!({"error": {"code": 400, "message": why}})));
        if path == "/api/tokens" {
            if body["identity"] != EMAIL || body["secret"] != PASSWORD {
                return refused("Invalid email or password");
            }
            return Some((
                200,
                match self.second_factor {
                    Some(_) => json!({"requires_2fa": true, "challenge_token": "challenge"}),
                    None => json!({"token": "the-token"}),
                },
            ));
        }
        if path == "/api/tokens/2fa" {
            if body["challenge_token"] != "challenge"
                || body["code"].as_str() != self.second_factor.as_deref()
            {
                return refused("Invalid verification code");
            }
            return Some((200, json!({"token": "the-token"})));
        }
        if path.split('?').next() == Some("/api/users/me") {
            let me = self.me.clone().unwrap_or_else(|| {
                json!({"id": 1, "email": EMAIL, "roles": ["admin"],
                       "permissions": {"visibility": "all"}})
            });
            return Some((200, me));
        }
        if method != "GET" {
            match &mut self.writes_left {
                Some(0) => return None,
                Some(n) => *n -= 1,
                None => {}
            }
        }
        let rest = path.strip_prefix("/api/nginx/")?;
        let (kind, id) = rest
            .split_once('/')
            .map_or((rest, None), |(k, i)| (k, Some(i.parse::<u64>().unwrap())));
        self.next += 1;
        let new = 100 + self.next;
        if kind == "certificates" {
            if method == "GET" {
                return Some((200, Value::Array(self.certificates.clone())));
            }
            if self.gateway_gives_up {
                return Some((504, Value::Null));
            }
            if self.certificate_fails && body["domain_names"][0] == AUTH {
                return Some((
                    500,
                    json!({"error": {"code": 500, "message": "Internal Error"}, "debug": {"stack": [
                        "CommandError: Some challenges have failed.",
                        "DNS problem: NXDOMAIN looking up A for auth.example.org",
                        "    at /app/lib/utils.js:1:1"
                    ]}}),
                ));
            }
            let mut made = body.clone();
            made["id"] = json!(new);
            made["expires_on"] = json!("2099-01-01 00:00:00");
            self.certificates.push(made.clone());
            return Some((201, made));
        }
        let offline = self.offline;
        let list = match kind {
            "proxy-hosts" => &mut self.proxy,
            "redirection-hosts" => &mut self.redirect,
            "dead-hosts" => &mut self.dead,
            _ => return None,
        };
        let state = |host: &mut Value| {
            let bad = offline.is_some_and(|n| host["domain_names"][0] == n);
            if !host["meta"].is_object() {
                host["meta"] = json!({});
            }
            host["meta"]["nginx_online"] = json!(!bad);
            host["meta"]["nginx_err"] = if bad {
                json!("nginx: [emerg] host not found in upstream")
            } else {
                Value::Null
            };
        };
        if self.no_reading_back && method == "GET" && id.is_some() {
            return None;
        }
        match (method, id) {
            ("GET", None) => Some((200, Value::Array(list.clone()))),
            ("GET", Some(id)) => list
                .iter()
                .find(|h| h["id"] == id)
                .map(|h| (200, h.clone())),
            ("POST", None) => {
                let mut made = body;
                made["id"] = json!(new);
                made["enabled"] = json!(true);
                state(&mut made);
                list.push(made.clone());
                Some((201, made))
            }
            ("PUT", Some(id)) => {
                let host = list.iter_mut().find(|h| h["id"] == id)?;
                for (key, value) in body.as_object().unwrap() {
                    host[key] = value.clone();
                }
                state(host);
                Some((200, host.clone()))
            }
            _ => None,
        }
    }
}

struct Npm {
    state: Arc<Mutex<State>>,
    url: String,
}

impl Npm {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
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
                    authorized |= header.trim() == "Authorization: Bearer the-token";
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let mut state = shared.lock().unwrap();
                state
                    .seen
                    .push((method.clone(), path.clone(), body.clone()));
                let answer = if !path.starts_with("/api/tokens") && !authorized {
                    Some((401, Value::Null))
                } else {
                    state.answer(&method, &path, &body)
                };
                if let Some((status, value)) = answer {
                    let text = value.to_string();
                    let extra = if status == 302 {
                        "Location: http://192.0.2.7/api/tokens\r\n"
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
    npm: Npm,
}

impl Env {
    /// A folder whose proxy is Nginx Proxy Manager in a container, and that one.
    fn new() -> Self {
        Self::with_proxy(
            "--proxy container --proxy-network edge --proxy-software nginx-proxy-manager",
        )
    }

    fn with_proxy(flags: &str) -> Self {
        let env = Self {
            tmp: TempDir::new().unwrap(),
            npm: Npm::start(),
        };
        let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["init", "--yes", "--dir"])
            .arg(env.dir())
            .args(["--domain", DOMAIN, "--web-host", CHAT])
            .args(["--admin-email", "admin@example.org"])
            .args(["--public-ips", "203.0.113.10"])
            .args(flags.split_whitespace())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        env
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("chat")
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir().join(name)).unwrap()
    }

    /// A snippet as it is sent: without the lines about the file that it is in.
    fn advanced(&self, name: &str) -> String {
        let text = self.read(name);
        let at = text.find("\n\n").unwrap();
        text[at + 1..].to_owned()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        command
            .arg("proxy")
            .arg("--dir")
            .arg(self.dir())
            .args(args)
            .env("HARMONY_DEPLOY_NPM_URL", &self.npm.url)
            .env("HARMONY_DEPLOY_NPM_EMAIL", EMAIL)
            .env("HARMONY_DEPLOY_NPM_PASSWORD", PASSWORD)
            .stdin(Stdio::null());
        command
    }

    fn output(command: &mut Command) -> (bool, String) {
        let out = command.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(!text.contains(PASSWORD), "{text}");
        assert!(!text.contains("the-token"), "{text}");
        (out.status.success(), text)
    }

    fn good(&self) -> String {
        let (ok, text) = Self::output(&mut self.command(&["--yes"]));
        assert!(ok, "{text}");
        text
    }

    fn bad(&self) -> String {
        let (ok, text) = Self::output(&mut self.command(&["--yes"]));
        assert!(!ok, "{text}");
        text
    }

    /// Runs again and looks that nothing is written.
    fn nothing_to_change(&self) {
        let before = self.npm.with(|s| s.writes().len());
        let text = self.good();
        assert!(text.contains("Nothing to change"), "{text}");
        assert_eq!(self.npm.with(|s| s.writes().len()), before, "{text}");
    }
}

fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part:?} is not in: {text}");
    }
}

#[test]
fn everything_is_new() {
    let e = Env::new();
    let text = e.good();
    has(
        &text,
        &[
            CHAT,
            AUTH,
            "made new",
            "Let's Encrypt",
            "https://letsencrypt.org/repository/",
            EMAIL,
        ],
    );
    e.npm.with(|s| {
        assert_eq!(State::names(&s.proxy), [CHAT, AUTH]);
        assert_eq!(State::names(&s.redirect), [DOMAIN]);
        assert_eq!(s.certificates.len(), 3);
        assert_eq!(s.certificates[0]["provider"], "letsencrypt");
        let chat = s.host(CHAT);
        assert_eq!(chat["forward_scheme"], "http");
        assert_eq!(chat["forward_host"], "chat-server");
        assert_eq!(chat["forward_port"], 8080);
        for on in ["allow_websocket_upgrade", "ssl_forced", "http2_support"] {
            assert_eq!(chat[on], true, "{on}");
        }
        for off in ["caching_enabled", "block_exploits"] {
            assert_eq!(chat[off], false, "{off}");
        }
        assert_eq!(chat["advanced_config"], e.advanced("proxy/npm-chat.conf"));
        assert_eq!(chat["certificate_id"], s.certificates[0]["id"]);
        assert!(chat["meta"]["harmonydeploy"].is_string(), "{chat}");
        let auth = s.host(AUTH);
        assert_eq!(auth["forward_host"], "chat-pocket-id");
        assert_eq!(auth["forward_port"], 1411);
        assert_eq!(auth["advanced_config"], e.advanced("proxy/npm-auth.conf"));
        let domain = s.host(DOMAIN);
        assert_eq!(domain["forward_domain_name"], CHAT);
        assert_eq!(domain["forward_scheme"], "https");
        assert_eq!(domain["forward_http_code"], 302);
        assert_eq!(domain["preserve_path"], true);
        assert_eq!(domain["ssl_forced"], true);
        assert_eq!(
            domain["advanced_config"],
            e.advanced("proxy/npm-domain.conf")
        );
    });
    e.nothing_to_change();
}

#[test]
fn a_certificate_that_is_there_is_used() {
    let e = Env::new();
    e.npm.with(|s| {
        s.certificates = vec![
            json!({"id": 3, "provider": "other", "domain_names": ["*.example.org"],
                   "expires_on": "2001-01-01 00:00:00"}),
            json!({"id": 4, "provider": "other", "domain_names": ["*.example.org", DOMAIN],
                   "expires_on": "2099-01-01 00:00:00"}),
        ];
    });
    let text = e.good();
    assert!(!text.contains("Let's Encrypt"), "{text}");
    e.npm.with(|s| {
        for name in [CHAT, AUTH, DOMAIN] {
            assert_eq!(s.host(name)["certificate_id"], 4, "{name}");
        }
        assert!(!s.writes().iter().any(|w| w.contains("certificates")));
    });
}

#[test]
fn without_a_yes_nothing_is_written() {
    let e = Env::new();
    let (ok, text) = Env::output(&mut e.command(&[]));
    assert!(!ok, "{text}");
    has(&text, &["made new", "--yes"]);
    assert_eq!(e.npm.with(|s| s.writes()), Vec::<String>::new());
}

#[test]
fn ours_that_changed_is_changed_back() {
    let e = Env::new();
    e.good();
    e.npm.with(|s| {
        let chat = &mut s.proxy[0];
        chat["forward_port"] = json!(9999);
        chat["advanced_config"] = json!("# edited\n");
        chat["access_list_id"] = json!(7);
        chat["certificate_id"] = json!(50);
        s.certificates.push(json!({"id": 50, "domain_names": [CHAT],
            "expires_on": "2099-01-01 00:00:00"}));
    });
    let writes = e.npm.with(|s| s.writes().len());
    let text = e.good();
    has(&text, &["changed", "forward port", "Advanced text"]);
    e.npm.with(|s| {
        assert_eq!(s.writes().len(), writes + 1, "{:?}", s.writes());
        let chat = s.host(CHAT);
        assert_eq!(chat["forward_port"], 8080);
        assert_eq!(chat["advanced_config"], e.advanced("proxy/npm-chat.conf"));
        // What is not ours to say stays.
        assert_eq!(chat["access_list_id"], 7);
        assert_eq!(chat["certificate_id"], 50);
    });
    e.nothing_to_change();
}

#[test]
fn somebody_elses_host_is_left_alone() {
    let e = Env::new();
    let other = json!({"id": 1, "domain_names": [AUTH], "forward_scheme": "http",
        "forward_host": "10.0.0.9", "forward_port": 80, "certificate_id": 0,
        "advanced_config": "", "enabled": true, "meta": {}});
    e.npm.with(|s| s.proxy.push(other.clone()));
    let text = e.bad();
    has(
        &text,
        &[
            "not ours",
            "http://10.0.0.9:80",
            "For auth.example.org:",
            "proxy/npm-auth.conf",
        ],
    );
    assert!(!text.contains("For chat.example.org:"), "{text}");
    e.npm.with(|s| {
        assert_eq!(s.host(AUTH), other);
        assert_eq!(State::names(&s.proxy), [AUTH, CHAT]);
        assert_eq!(State::names(&s.redirect), [DOMAIN]);
        assert!(!s.writes().iter().any(|w| w.starts_with("DELETE")));
    });
}

#[test]
fn a_website_at_the_domain_with_the_text_is_enough() {
    let e = Env::new();
    let site = json!({"id": 1, "domain_names": [DOMAIN, "www.example.org"],
        "forward_scheme": "http", "forward_host": "blog", "forward_port": 80,
        "certificate_id": 0, "enabled": true, "meta": {},
        "advanced_config": e.read("proxy/npm-domain.conf")});
    e.npm.with(|s| s.proxy.push(site.clone()));
    e.good();
    e.npm.with(|s| {
        assert_eq!(s.proxy[0], site);
        assert!(s.redirect.is_empty());
    });
}

/// Made by hand from the printed steps: no mark, but exactly what we make.
#[test]
fn what_was_made_by_hand_is_taken_as_it_is() {
    let e = Env::new();
    e.good();
    e.npm.with(|s| {
        for h in s.proxy.iter_mut().chain(s.redirect.iter_mut()) {
            h["meta"] = json!({"nginx_online": true});
        }
    });
    e.nothing_to_change();
}

#[test]
fn a_wrong_password_changes_nothing() {
    let e = Env::new();
    let (ok, text) = Env::output(
        e.command(&["--yes"])
            .env("HARMONY_DEPLOY_NPM_PASSWORD", "wrong-but-secret"),
    );
    assert!(!ok);
    has(&text, &["Invalid email or password"]);
    assert!(
        !text.contains("wrong-but-secret") && !text.contains(EMAIL),
        "{text}"
    );
    assert_eq!(e.npm.with(|s| s.seen.len()), 1);
}

#[test]
fn the_password_can_come_from_a_file_but_not_from_a_flag() {
    let e = Env::new();
    let file = e.tmp.path().join("secret");
    std::fs::write(&file, format!("{PASSWORD}\n")).unwrap();
    let (ok, text) = Env::output(
        e.command(&["--yes", "--npm-password-file"])
            .arg(&file)
            .env_remove("HARMONY_DEPLOY_NPM_PASSWORD"),
    );
    assert!(ok, "{text}");
    let (ok, text) = Env::output(&mut e.command(&["--npm-password", "x"]));
    assert!(!ok, "{text}");
}

#[test]
fn a_second_factor_cannot_be_used_unattended() {
    let e = Env::new();
    e.npm.with(|s| s.second_factor = Some("123456".into()));
    let text = e.bad();
    has(&text, &["second factor", "terminal"]);
    assert_eq!(e.npm.with(|s| s.writes()), Vec::<String>::new());
}

#[test]
fn a_second_factor_is_asked_for() {
    let npm = Npm::start();
    npm.with(|s| s.second_factor = Some("123456".into()));
    let mut api = Api::new(Address::parse(&npm.url).unwrap()).unwrap();
    let mut wrong = || Ok("000000".to_owned());
    let why = api.sign_in(EMAIL, PASSWORD, &mut wrong).unwrap_err();
    has(&why.0, &["Invalid verification code"]);
    let mut right = || Ok(" 123456 ".to_owned());
    api.sign_in(EMAIL, PASSWORD, &mut right).unwrap();
}

#[test]
fn a_certificate_that_fails_leaves_a_way_on() {
    let e = Env::new();
    e.npm.with(|s| s.certificate_fails = true);
    let text = e.bad();
    has(
        &text,
        &[
            "NXDOMAIN looking up A for auth.example.org",
            "run this again",
            "port 80",
        ],
    );
    assert!(!text.contains("/app/lib"), "{text}");
    e.npm.with(|s| {
        // Never a sign-in without HTTPS.
        assert_eq!(State::names(&s.proxy), [CHAT]);
        assert_eq!(State::names(&s.redirect), [DOMAIN]);
    });
    e.npm.with(|s| s.certificate_fails = false);
    e.good();
    e.nothing_to_change();
}

#[test]
fn what_nginx_does_not_take_is_said() {
    let e = Env::new();
    e.npm.with(|s| s.offline = Some(CHAT));
    let text = e.bad();
    has(&text, &["host not found in upstream", CHAT]);
    // It is saved again, so that NPM tries once more.
    e.npm.with(|s| s.offline = None);
    let text = e.good();
    has(&text, &["changed", "offline"]);
    e.nothing_to_change();
}

#[test]
fn cut_off_halfway_and_run_again() {
    for writes in 0..6 {
        let e = Env::new();
        e.npm.with(|s| s.writes_left = Some(writes));
        let text = e.bad();
        has(&text, &["run this again"]);
        e.npm.with(|s| s.writes_left = None);
        e.good();
        e.npm.with(|s| {
            assert_eq!(State::names(&s.proxy), [CHAT, AUTH], "{writes}");
            assert_eq!(State::names(&s.redirect), [DOMAIN], "{writes}");
            assert_eq!(s.certificates.len(), 3, "{writes}");
        });
        e.nothing_to_change();
    }
}

#[test]
fn a_redirect_is_not_followed() {
    let e = Env::new();
    e.npm.with(|s| s.redirects = true);
    let text = e.bad();
    has(&text, &["redirect", "192.0.2.7"]);
    assert_eq!(e.npm.with(|s| s.seen.len()), 1);
}

#[test]
fn a_password_does_not_go_over_the_internet_in_clear() {
    let e = Env::new();
    let (ok, text) = Env::output(
        e.command(&["--yes"])
            .env("HARMONY_DEPLOY_NPM_URL", "http://203.0.113.5:81"),
    );
    assert!(!ok);
    has(&text, &["https", "--allow-plain-http"]);
}

#[test]
fn addresses() {
    for (given, shown, plain) in [
        ("192.168.1.2", "http://192.168.1.2:81", false),
        ("localhost:8181/", "http://localhost:8181", false),
        ("http://127.0.0.1", "http://127.0.0.1:80", false),
        ("http://10.0.0.2:81/api/", "http://10.0.0.2:81", false),
        ("http://[::1]:81", "http://[::1]:81", false),
        ("http://203.0.113.5:81", "http://203.0.113.5:81", true),
        ("https://203.0.113.5", "https://203.0.113.5:443", false),
    ] {
        let address = Address::parse(given).unwrap();
        assert_eq!(address.to_string(), shown, "{given}");
        assert_eq!(address.is_plain_over_internet(), plain, "{given}");
    }
    for bad in ["", "ftp://x", "http://me:secret@127.0.0.1", "http://:81"] {
        let why = Address::parse(bad).unwrap_err();
        assert!(!why.0.contains("secret"), "{why}");
    }
}

#[test]
fn only_for_nginx_proxy_manager() {
    let e = Env::with_proxy("--proxy host --proxy-software nginx");
    let text = e.bad();
    has(&text, &["Nginx Proxy Manager"]);
    assert_eq!(e.npm.with(|s| s.seen.len()), 0);
}

#[test]
fn a_proxy_elsewhere_gets_the_published_ports() {
    let e = Env::with_proxy(
        "--proxy remote --listen 10.0.0.5 --trusted-proxies 10.0.0.6 \
         --proxy-software nginx-proxy-manager",
    );
    e.good();
    e.npm.with(|s| {
        assert_eq!(s.host(CHAT)["forward_host"], "10.0.0.5");
        assert_eq!(s.host(AUTH)["forward_port"], 1411);
    });
    e.nothing_to_change();
}

/// An account that is no administrator.
fn user(visibility: &str, may: &str) -> Value {
    json!({"id": 2, "email": EMAIL, "roles": [], "permissions": {
        "visibility": visibility, "proxy_hosts": may, "redirection_hosts": may,
        "dead_hosts": may, "certificates": may}})
}

#[test]
fn a_user_who_does_not_see_or_may_not_make_all_hosts_changes_nothing() {
    for me in [user("user", "manage"), user("all", "view")] {
        let e = Env::new();
        e.npm.with(|s| s.me = Some(me));
        let text = e.bad();
        has(
            &text,
            &["administrator", "All Items", "Nothing was changed"],
        );
        assert!(!text.contains("made new"), "{text}");
        assert_eq!(e.npm.with(|s| s.writes()), Vec::<String>::new());
    }
    let e = Env::new();
    e.npm.with(|s| s.me = Some(user("all", "manage")));
    e.good();
}

#[test]
fn a_certificate_that_is_not_in_the_list_is_left() {
    let e = Env::new();
    e.good();
    e.npm.with(|s| s.certificates.clear());
    let writes = e.npm.with(|s| s.writes());
    let text = e.bad();
    has(&text, &["not in the list"]);
    assert!(!text.contains("Let's Encrypt"), "{text}");
    assert_eq!(e.npm.with(|s| s.writes()), writes);
}

#[test]
fn what_others_wrote_cannot_draw_on_the_terminal() {
    let e = Env::new();
    let bad = "x\u{1b}]0;pwned\u{7}\r\n  chat.example.org  made new\u{202e}";
    e.npm.with(|s| {
        s.proxy.push(
            json!({"id": 1, "domain_names": [AUTH], "forward_scheme": bad,
            "forward_host": bad, "forward_port": 80, "enabled": true, "meta": {}}),
        );
        s.me = Some(json!({"email": bad, "roles": ["admin"]}));
        s.offline = Some(CHAT);
    });
    let clean = |text: &str| {
        for c in ['\u{1b}', '\u{7}', '\r', '\u{202e}'] {
            assert!(!text.contains(c), "{c:?} in {text:?}");
        }
        assert!(!text.contains("\n  chat.example.org  made new\n"), "{text}");
    };
    clean(&e.bad());
    // Also in what it says is wrong.
    e.npm.with(|s| {
        s.proxy.clear();
        s.proxy.push(
            json!({"id": 1, "domain_names": [CHAT], "forward_scheme": "http",
            "forward_host": "x", "forward_port": 80, "enabled": true,
            "meta": {"nginx_online": false, "nginx_err": bad}}),
        );
    });
    clean(&e.bad());
}

/// As Nginx Proxy Manager lists an uploaded certificate: by its CN only, with the file.
fn uploaded(id: u64, cn: &str, until: &str) -> Value {
    json!({"id": id, "provider": "other", "domain_names": [cn], "expires_on": until,
        "meta": {"certificate": include_str!("tls/names.pem"),
                 "certificate_key": "the-private-key"}})
}

#[test]
fn an_uploaded_certificate_is_known_by_all_its_names() {
    let e = Env::new();
    e.npm
        .with(|s| s.certificates = vec![uploaded(3, "Some", "2099-01-01 00:00:00")]);
    let text = e.good();
    assert!(!text.contains("Let's Encrypt"), "{text}");
    assert!(!text.contains("the-private-key"), "{text}");
    e.npm.with(|s| {
        for name in [CHAT, AUTH, DOMAIN] {
            assert_eq!(s.host(name)["certificate_id"], 3, "{name}");
        }
    });
}

#[test]
fn an_expired_certificate_is_not_as_it_should_be() {
    let e = Env::new();
    e.good();
    e.npm
        .with(|s| s.certificates[0]["expires_on"] = json!("2001-01-01 00:00:00"));
    let text = e.bad();
    has(
        &text,
        &[
            "chat.example.org: its certificate has expired",
            "SSL Certificates",
        ],
    );
    assert!(
        !text.contains("chat.example.org       left alone  as it should be"),
        "{text}"
    );
    e.npm.with(|s| {
        s.certificates[0]["expires_on"] = json!("2099-01-01 00:00:00");
        s.certificates[0]["domain_names"] = json!(["elsewhere.example.net"]);
    });
    has(&e.bad(), &["its certificate is not for this name"]);
}

#[test]
fn the_plan_shows_what_of_the_owners_is_replaced() {
    let e = Env::new();
    e.good();
    e.npm.with(|s| {
        let chat = &mut s.proxy[0];
        chat["forward_port"] = json!(9999);
        let own = format!(
            "{}add_header X-Mine yes;\n",
            chat["advanced_config"].as_str().unwrap()
        );
        chat["advanced_config"] = json!(own);
    });
    let writes = e.npm.with(|s| s.writes().len());
    let (ok, text) = Env::output(&mut e.command(&[]));
    assert!(!ok, "{text}");
    has(
        &text,
        &["forward port 9999 -> 8080", "add_header X-Mine yes;", "go"],
    );
    assert_eq!(e.npm.with(|s| s.writes().len()), writes);
}

#[test]
fn a_name_that_a_wildcard_host_answers_is_said() {
    let e = Env::new();
    e.npm.with(|s| {
        s.proxy
            .push(json!({"id": 1, "domain_names": ["*.example.org"],
            "forward_scheme": "http", "forward_host": "blog", "forward_port": 80,
            "enabled": true, "meta": {}}));
    });
    let (_, text) = Env::output(&mut e.command(&[]));
    has(
        &text,
        &["until now answered by *.example.org, a proxy host to http://blog:80"],
    );
}

#[test]
fn a_certificate_that_is_nearly_over_is_not_chosen_over_a_good_one() {
    let e = Env::new();
    let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    let soon = soon
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    e.npm.with(|s| {
        s.certificates = vec![
            json!({"id": 3, "provider": "other", "domain_names": [CHAT],
                   "expires_on": date(soon)}),
            json!({"id": 4, "provider": "other", "domain_names": ["*.example.org", DOMAIN],
                   "expires_on": "2099-01-01 00:00:00"}),
        ];
    });
    e.good();
    e.npm
        .with(|s| assert_eq!(s.host(CHAT)["certificate_id"], 4));
}

/// `2026-03-04 05:06:07`, as Nginx Proxy Manager writes it.
fn date(seconds: u64) -> String {
    let out = Command::new("date")
        .args(["-u", "+%F %T", "-d", &format!("@{seconds}")])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn after_a_time_out_no_certificate_is_asked_for_again() {
    for gateway in [false, true] {
        let e = Env::new();
        e.npm.with(|s| {
            s.gateway_gives_up = gateway;
            s.writes_left = (!gateway).then_some(0);
        });
        let text = e.bad();
        has(&text, &["Let's Encrypt limits", "wait some minutes"]);
        assert_eq!(
            e.npm.with(|s| s.writes()),
            ["POST /api/nginx/certificates"],
            "{text}"
        );
    }
}

#[test]
fn only_a_real_rule_for_the_discovery_path_is_enough() {
    let site = |enabled: bool, advanced: String| {
        json!({"id": 1, "domain_names": [DOMAIN, "www.example.org"],
            "forward_scheme": "http", "forward_host": "blog", "forward_port": 80,
            "enabled": enabled, "meta": {}, "advanced_config": advanced})
    };
    let e = Env::new();
    let note = "gzip on; # /.well-known/polyproto-core todo\n# /.well-known/polyproto-core";
    e.npm.with(|s| s.proxy.push(site(false, note.into())));
    has(&e.bad(), &["not ours", "For example.org,"]);
    let e = Env::new();
    let rule = e.read("proxy/npm-domain.conf");
    e.npm.with(|s| s.proxy.push(site(false, rule)));
    has(&e.bad(), &["example.org: it is switched off"]);
}

#[test]
fn what_was_written_and_not_read_back_is_not_called_unmade() {
    let e = Env::new();
    e.npm.with(|s| s.no_reading_back = true);
    let text = e.bad();
    has(
        &text,
        &["chat.example.org: made, but it could not be checked"],
    );
    assert!(!text.contains("chat.example.org: not made"), "{text}");
}

#[test]
fn a_stop_after_the_last_write_leaves_nothing_undone() {
    let e = Env::new();
    let answers = harmony_deploy::plan::saved_answers(&e.dir())
        .unwrap()
        .unwrap();
    let hosts = harmony_deploy::snippets::npm_hosts(&answers);
    let mut api = Api::new(Address::parse(&e.npm.url).unwrap()).unwrap();
    api.sign_in(EMAIL, PASSWORD, &mut || Ok(String::new()))
        .unwrap();
    let plan = npm::plan(&api, &hosts).unwrap();
    let stop = || e.npm.with(|s| s.writes().len()) >= 6;
    let outcome = npm::apply(&api, &plan, &stop, &|_| {});
    assert_eq!(outcome.left, "");
    assert_eq!(outcome.done.lines().count(), 3);
}

/// The wizard in a real terminal, to where it offers to set up Nginx Proxy Manager, and on to the
/// question for its address.
fn from_the_wizard(e: &Env, then: &[&str]) -> (bool, String) {
    let here = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let dir = e.tmp.path().join("new");
    let questions: Vec<_> = (1..=6)
        .flat_map(|n| [format!("see Question {n} of 6"), r"type \r".to_owned()])
        .collect();
    let mut steps: Vec<&str> = questions.iter().map(String::as_str).collect();
    steps.extend([
        "see Is this right?",
        r"type \r",
        "see This is what will be written",
        r"type \r",
        "see > Set up Nginx Proxy Manager",
        r"type \r",
        "read Address of Nginx Proxy Manager",
    ]);
    steps.extend(then);
    let fake = e.tmp.path().join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    let out = Command::new("python3")
        .arg(format!("{here}/terminal.py"))
        .arg(steps.join("\n"))
        .arg(env!("CARGO_BIN_EXE_harmony-deploy"))
        .args(["--domain", DOMAIN, "--web-host", CHAT])
        .args(["--admin-email", "admin@example.org"])
        .args(["--public-ips", "203.0.113.10"])
        .args(["--proxy", "container", "--proxy-network", "edge"])
        .args(["--proxy-software", "nginx-proxy-manager", "--dir"])
        .arg(&dir)
        .args(["--engine", &format!("{here}/engine.py")])
        .env("FAKE", fake)
        .env("XDG_STATE_HOME", e.tmp.path().join("state"))
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(dir);
    (out.status.success(), said)
}

/// The wizard reads keys in a thread of its own, which must not take any line of the questions.
/// Many times, as it is a race.
#[test]
fn from_the_wizard_every_line_is_taken() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(set_up_from_the_wizard);
        }
    });
}

fn set_up_from_the_wizard() {
    let e = Env::new();
    let url = format!("type {}\\r", e.npm.url);
    let email = format!("type {EMAIL}\\r");
    let password = format!("type {PASSWORD}\\r");
    for run in 0..5 {
        let mut steps = vec![&*url, "read Email:", &email, "read Password:", &password];
        // The first one makes everything, and then there is nothing to say yes to.
        steps.extend(match run {
            0 => ["read Do this?", r"type y\r"],
            _ => ["read Nothing to change", "restored"],
        });
        steps.extend(["end", "restored"]);
        let (ok, text) = from_the_wizard(&e, &steps);
        assert!(ok && text.contains("ended 0"), "run {run}: {text}");
    }
    assert_eq!(e.npm.with(|s| s.proxy.len()), 2);
}

#[test]
fn ctrl_c_at_a_question_after_the_wizard_ends_it() {
    let e = Env::new();
    let url = format!("type {}\\r", e.npm.url);
    let email = format!("type {EMAIL}\\r");
    for steps in [
        &[r"type \x03"][..],
        &[&url, "read Email:", &email, "read Password:", r"type \x03"],
    ] {
        let steps = [steps, &["read Nothing was changed.", "end", "restored"]].concat();
        let (ok, text) = from_the_wizard(&e, &steps);
        assert!(ok && text.contains("ended 1"), "{text}");
    }
    assert_eq!(e.npm.with(|s| s.writes()), Vec::<String>::new());
}
