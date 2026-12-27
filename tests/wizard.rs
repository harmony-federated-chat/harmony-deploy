// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The wizard as somebody at the keyboard uses it: scripted keys on a screen of 80 x 24, and the
//! same files as `init` makes from an answers file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use harmony_deploy::administrator::Said;
use harmony_deploy::detect::{Pretend, Record, dns_provider, look, software_at};
use harmony_deploy::memory::Memory;
use harmony_deploy::ops::start::Started;
use harmony_deploy::plan::{Allow, plan, saved_answers};
use harmony_deploy::tui::App;
use harmony_deploy::wizard::{From, Given, Wizard};
use harmony_deploy::work::{self, News, Ready, Task, Worker};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use tempfile::TempDir;

/// Answers at once, and starts nothing.
struct Fake {
    machine: Pretend,
    news: Vec<News>,
    done: Arc<Mutex<Vec<&'static str>>>,
    /// While it is set, it still looks at the machine.
    looks: Arc<AtomicBool>,
    state: PathBuf,
    runs: bool,
    taken: Vec<(&'static str, String)>,
    /// What the server says after a start; unset: it made the administrator as asked.
    said: Option<Said>,
    dir: PathBuf,
}

impl Worker for Fake {
    fn begin(&mut self, task: Task) {
        let mut done = self.done.lock().unwrap();
        let m = &self.machine;
        match task {
            Task::Look { address } => self.news.push(News::Look(look(m, None, address))),
            Task::Probe(host) => self.news.extend(software_at(m, &host).map(News::Program)),
            Task::Dns(name) => self.news.push(News::Dns(dns_provider(m, &name))),
            Task::Volumes(_) => {}
            Task::Plan(dir, answers) => {
                let planned = plan(&dir, &answers, Allow::default());
                self.news.push(News::Planned(planned.map(|plan| {
                    Arc::new(Ready {
                        needs_firewall: plan.firewall.is_some(),
                        plan,
                        answers: *answers,
                        engine: "docker".into(),
                        podman: false,
                        unclear: None,
                        cannot_start: None,
                        runs: self.runs,
                        taken: self.taken.clone(),
                    })
                })));
            }
            Task::Write(ready) => {
                done.push("write");
                self.news.push(News::Written(work::write(&ready)));
            }
            Task::Start(_) => {
                done.push("start");
                let link = "https://auth.chat.example.org/lc/AbCdEf0123456789";
                self.news.push(News::Started(Ok(Started {
                    link: Some(link.into()),
                    pocket_id: Some("harmony-pocket-id-1".into()),
                    said: self.said.clone().unwrap_or_else(|| {
                        let made = saved_answers(&self.dir).unwrap().unwrap().admin_username;
                        Said::Made(made.unwrap())
                    }),
                    is_old: false,
                    left: fs::read_to_string(self.state.with_file_name("left")).ok(),
                })));
            }
            Task::Check(ready) => {
                let all = work::check(m, &ready.answers, &ready.plan.dns);
                self.news.push(News::Checked(all));
            }
            // What a reset does, without an engine.
            Task::Reset { dir, .. } => {
                done.push("reset");
                let answers = saved_answers(&dir).unwrap().unwrap();
                let aside = dir.join("before-reset-1");
                fs::create_dir(&aside).unwrap();
                let token = dir.join("cloudflare-token").exists();
                for entry in fs::read_dir(&dir).unwrap().flatten() {
                    if entry.path() != aside {
                        fs::rename(entry.path(), aside.join(entry.file_name())).unwrap();
                    }
                }
                Memory::at(&self.state).remember(&dir, &answers);
                let mut text = format!("The old server is in {}", aside.display());
                let token = token.then(|| aside.join("cloudflare-token"));
                if let Some(token) = &token {
                    text += &format!("\n{}", token.display());
                }
                self.news.push(News::Reset(Ok((text, token))));
            }
        }
    }
    fn news(&mut self) -> Vec<News> {
        let looks = self.looks.load(Ordering::Relaxed);
        let is_late = |n: &News| looks && matches!(n, News::Look(_));
        let (late, now) = std::mem::take(&mut self.news)
            .into_iter()
            .partition(is_late);
        self.news = late;
        now
    }
    fn cancel(&mut self) {}
}

struct Session {
    tmp: TempDir,
    app: App,
    screen: Terminal<TestBackend>,
    done: Arc<Mutex<Vec<&'static str>>>,
    looks: Arc<AtomicBool>,
    /// How often somebody had to answer something, also by accepting it.
    enters: usize,
}

impl Session {
    fn new(machine: Pretend, given: &[(&'static str, &str)]) -> Self {
        Self::in_folder(TempDir::new().unwrap(), machine, given)
    }

    fn in_folder(tmp: TempDir, machine: Pretend, given: &[(&'static str, &str)]) -> Self {
        Self::looking(tmp, machine, given, false)
    }

    fn looking(
        tmp: TempDir,
        machine: Pretend,
        given: &[(&'static str, &str)],
        still_looks: bool,
    ) -> Self {
        let given = given.iter().map(|(field, value)| Given {
            field,
            value: (*value).to_owned(),
            from: From::CommandLine,
        });
        let memory = Memory::at(&tmp.path().join("state/wizard.toml"));
        let dir = tmp.path().join("harmony");
        let wizard = Wizard::new(
            Some((dir, From::Default)),
            Path::new("/"),
            given.collect(),
            memory,
        );
        let done = Arc::new(Mutex::new(Vec::new()));
        let looks = Arc::new(AtomicBool::new(still_looks));
        let worker = Fake {
            machine,
            news: Vec::new(),
            done: done.clone(),
            looks: looks.clone(),
            state: tmp.path().join("state/wizard.toml"),
            runs: false,
            taken: Vec::new(),
            said: std::fs::read_to_string(tmp.path().join("says"))
                .ok()
                .map(|log| harmony_deploy::administrator::said(&log)),
            dir: tmp.path().join("harmony"),
        };
        let mut s = Self {
            tmp,
            app: App::new(wizard.unwrap(), Box::new(worker), false),
            screen: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            done,
            looks,
            enters: 0,
        };
        s.show();
        s
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("harmony")
    }

    /// Lets the news in and draws.
    fn show(&mut self) -> String {
        for _ in 0..4 {
            self.app.tick();
        }
        self.screen.draw(|f| self.app.draw(f)).unwrap();
        let buffer = self.screen.backend().buffer();
        let width = usize::from(buffer.area.width);
        let cells: Vec<_> = buffer.content().iter().map(|c| c.symbol()).collect();
        let rows = cells
            .chunks(width)
            .map(|r| r.concat().trim_end().to_owned() + "\n");
        rows.collect()
    }

    #[track_caller]
    fn sees(&mut self, parts: &[&str]) {
        let screen = self.show();
        for part in parts {
            assert!(screen.contains(part), "no {part:?} in:\n{screen}");
        }
    }

    fn key(&mut self, code: KeyCode) {
        self.app.event(Event::Key(code.into()));
        self.show();
    }

    fn enter(&mut self) {
        self.enters += 1;
        self.key(KeyCode::Enter);
    }

    fn paste(&mut self, text: &str) {
        let u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        self.app.event(Event::Key(u));
        self.app.event(Event::Paste(text.into()));
        self.show();
    }

    /// Down to the line or button with this text.
    #[track_caller]
    fn choose(&mut self, text: &str) {
        for _ in 0..60 {
            let screen = self.show();
            let mut lines = screen.lines().filter(|l| l.trim_start().starts_with("> "));
            if lines.any(|l| l.contains(text)) {
                return;
            }
            self.key(KeyCode::Tab);
        }
        panic!("no {text:?} to choose in:\n{}", self.show());
    }

    /// Keeps the screen for the documentation when `WIZARD_SCREENS` names a folder.
    fn picture(&mut self, name: &str) {
        let screen = self.show();
        let screen = screen.replace(&*self.tmp.path().to_string_lossy(), "/opt");
        if let Some(to) = std::env::var_os("WIZARD_SCREENS") {
            fs::write(Path::new(&to).join(format!("{name}.txt")), screen).unwrap();
        }
    }

    /// The first five questions, which every setup has.
    fn begin(&mut self) {
        self.sees(&["Question 1 of", "Where should"]);
        self.enter();
        self.paste("chat.example.org\n");
        self.enter();
        self.paste("admin@example.org");
        self.enter();
        self.sees(&["Which username", "> admin", "admin@chat.example.org"]);
        self.enter();
        self.sees(&["What name", "> Admin"]);
        self.enter();
        self.sees(&["What answers on ports 80 and 443 today?"]);
    }

    /// From the summary to the end.
    fn finish(&mut self) {
        self.sees(&["Is this right?", "> This is right, go on"]);
        assert!(
            !self.dir().exists(),
            "written before the summary was accepted"
        );
        self.key(KeyCode::Enter);
        self.sees(&[
            "This is what will be written",
            "> Write the files and start",
        ]);
        assert!(!self.dir().exists());
        self.key(KeyCode::Enter);
    }

    /// The files are those of `init` with this answers file.
    #[track_caller]
    fn same_as(&self, answers: &str) {
        self.same_as_for("chat.example.org", answers);
    }

    #[track_caller]
    fn same_as_for(&self, domain: &str, answers: &str) {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("answers.toml");
        let head = format!(
            "domain = \"{domain}\"\nadmin_email = \"admin@example.org\"\n\
             admin_username = \"admin\"\nadmin_display_name = \"Admin\"\n"
        );
        fs::write(&file, format!("{head}{answers}")).unwrap();
        let dir = tmp.path().join("harmony");
        let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["init", "--yes", "--answers"])
            .arg(&file)
            .arg("--dir")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (mut ours, theirs) = (texts(&self.dir()), texts(&dir));
        ours.retain(|name, _| !name.starts_with("before-"));
        assert!(ours.remove("next-steps.txt").is_some());
        assert_eq!(
            ours.keys().collect::<Vec<_>>(),
            theirs.keys().collect::<Vec<_>>()
        );
        for (name, text) in theirs {
            assert_eq!(ours[&name], text, "{name}");
        }
    }
}

type Texts = std::collections::BTreeMap<String, String>;

/// Every file without what is random: secrets, and the hash of the text with them.
fn texts(dir: &Path) -> Texts {
    let mut all = Texts::new();
    let mut left = vec![dir.to_owned()];
    while let Some(at) = left.pop() {
        for entry in fs::read_dir(&at).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                left.push(path);
                continue;
            }
            let name = path.strip_prefix(dir).unwrap().display().to_string();
            let secret = ["PASSWORD=", "_KEY=", "SECRET="];
            let text = fs::read_to_string(&path).unwrap();
            let text = text.replace(&*dir.to_string_lossy(), "DIR");
            let lines = text.lines().filter(|l| {
                name != ".env"
                    || !(secret.iter().any(|s| l.contains(s)) || l.starts_with("# harmony-deploy"))
            });
            let kept = lines.collect::<Vec<_>>().join("\n");
            all.insert(name, kept);
        }
    }
    all
}

const VOICE: &str = "[voice]\npublic_ips = [\"203.0.113.10\"]\n";

fn empty_vps() -> Pretend {
    Pretend {
        docker: Some(""),
        local: Some("203.0.113.10"),
        dns: vec![
            ("chat.example.org", Record::A, "203.0.113.10"),
            ("example.org", Record::Ns, "ada.ns.cloudflare.com"),
        ],
        ..Pretend::default()
    }
}

/// In a home network, with this in `docker ps`.
fn at_home(docker: &'static str) -> Pretend {
    Pretend {
        docker: Some(docker),
        taken: vec![80, 443],
        local: Some("192.168.1.5"),
        outside: Some("203.0.113.10"),
        ..Pretend::default()
    }
}

#[test]
fn an_empty_vps() {
    let mut s = Session::new(empty_vps(), &[]);
    s.picture("01-folder");
    s.enter();
    s.picture("02-domain");
    s.enter();
    // Nothing typed: it says what is missing, and stays.
    s.sees(&["Question 2 of 6", "set the name people will use"]);
    s.key(KeyCode::Esc);
    s.enters = 0;
    s.begin();
    s.sees(&["> Nothing yet"]);
    s.picture("03-ports");
    s.enter();
    assert_eq!(s.enters, 6);
    s.sees(&["Harmony's own web server", "203.0.113.10"]);
    s.picture("04-summary");
    s.finish();
    s.sees(&[
        "Your server is running",
        "https://auth.chat.example.org/lc/AbCdEf0123456789",
        "[ok]      chat.example.org",
        "[not yet] auth.chat.example.org",
        "next-steps.txt",
    ]);
    s.picture("07-running");
    for _ in 0..8 {
        s.key(KeyCode::Down);
    }
    s.sees(&["Cloudflare"]);
    assert_eq!(*s.done.lock().unwrap(), ["write", "start"]);
    s.same_as(VOICE);
    s.choose("Show everything to do");
    s.key(KeyCode::Enter);
    s.picture("08-everything-to-do");
    s.key(KeyCode::Esc);
    s.choose("Finish");
    s.key(KeyCode::Enter);
    assert!(s.app.is_over());
    assert!(s.app.last_words().contains("/lc/AbCdEf0123456789\n"));
}

#[test]
fn proxies_in_containers() {
    for (line, software, network) in [
        (
            "npm|jc21/nginx-proxy-manager:2|0.0.0.0:80-81->80-81/tcp, 0.0.0.0:443->443/tcp|edge",
            "nginx-proxy-manager",
            "edge",
        ),
        (
            "t|traefik:v3|0.0.0.0:443->443/tcp|traefik_proxy",
            "traefik",
            "traefik_proxy",
        ),
        ("web|caddy:2|0.0.0.0:443->443/tcp|web", "caddy", "web"),
    ] {
        let mut s = Session::new(at_home(line), &[]);
        s.begin();
        s.sees(&["Found on this machine", ", in the container"]);
        if software == "nginx-proxy-manager" {
            s.picture("03b-ports-with-a-proxy");
        }
        s.enter();
        assert_eq!(s.enters, 6, "{software}");
        s.finish();
        if software == "nginx-proxy-manager" {
            s.picture("07b-running-behind-a-proxy");
        }
        s.same_as(&format!(
            "[proxy]\nkind = \"container\"\nsoftware = \"{software}\"\nnetwork = \"{network}\"\n{VOICE}"
        ));
        // One question at the end, only for Nginx Proxy Manager. It is answered in the
        // terminal, after the wizard.
        assert!(s.app.wants_proxy().is_none());
        if software == "nginx-proxy-manager" {
            s.sees(&["> Set up Nginx Proxy Manager"]);
            s.enter();
            assert!(s.app.is_over());
            assert_eq!(s.app.wants_proxy(), Some(&*s.dir()));
        } else {
            assert!(!s.show().contains("Set up Nginx"), "{software}");
        }
    }
}

#[test]
fn nginx_on_the_machine() {
    let machine = Pretend {
        programs: vec!["nginx"],
        ..at_home("")
    };
    let mut s = Session::new(machine, &[]);
    s.begin();
    s.sees(&["> nginx, on this machine"]);
    s.enter();
    assert_eq!(s.enters, 6);
    s.finish();
    s.same_as(&format!(
        "[proxy]\nkind = \"host\"\nsoftware = \"nginx\"\n{VOICE}"
    ));
}

#[test]
fn a_proxy_on_another_machine() {
    let machine = Pretend {
        taken: vec![],
        web_server: Some("openresty"),
        ..at_home("")
    };
    let mut s = Session::new(machine, &[]);
    s.begin();
    s.choose("Another machine");
    s.enter();
    s.sees(&["Question 7 of 7", "the machine with the proxy"]);
    s.picture("03c-another-machine");
    s.paste("192.168.1.2");
    s.enter();
    assert_eq!(s.enters, 7);
    s.sees(&["Nginx Proxy Manager", "192.168.1.5"]);
    s.finish();
    // The rules come before the start, and Enter does not run past them.
    s.sees(&[
        "First, the firewall",
        "DOCKER-USER",
        "> Do not start it now",
    ]);
    s.picture("06-firewall");
    assert_eq!(*s.done.lock().unwrap(), ["write"]);
    s.choose("The rules are in place");
    s.key(KeyCode::Enter);
    assert_eq!(*s.done.lock().unwrap(), ["write", "start"]);
    let proxy = "[proxy]\nkind = \"remote\"\nsoftware = \"nginx-proxy-manager\"\nlisten = \"192.168.1.5\"\ntrusted_proxies = [\"192.168.1.2\"]\n";
    s.same_as(&format!("{proxy}{VOICE}"));
}

#[test]
fn a_tunnel() {
    let machine = Pretend {
        taken: vec![],
        ..at_home("tunnel|cloudflare/cloudflared:latest||tunnel_default")
    };
    let mut s = Session::new(machine, &[]);
    s.begin();
    s.sees(&["> Cloudflare Tunnel, in the container tunnel"]);
    s.enter();
    assert_eq!(s.enters, 6);
    s.finish();
    let proxy =
        "[proxy]\nkind = \"tunnel\"\nsoftware = \"cloudflared\"\nnetwork = \"tunnel_default\"\n";
    s.same_as(&format!("{proxy}{VOICE}"));
}

#[test]
fn back_keeps_the_answers_and_leaving_too() {
    let mut s = Session::new(empty_vps(), &[]);
    s.begin();
    s.key(KeyCode::Esc);
    s.sees(&["Question 5 of 6", "> Admin"]);
    s.key(KeyCode::Esc);
    s.key(KeyCode::Esc);
    s.sees(&["Question 3 of 6", "> admin@example.org"]);
    s.key(KeyCode::Esc);
    s.sees(&["> chat.example.org"]);
    let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    s.app.event(Event::Key(c));
    s.sees(&["Leave the wizard?", "Nothing has been written"]);
    s.picture("09-leave");
    s.key(KeyCode::Esc);
    s.sees(&["> chat.example.org"]);
    s.app.event(Event::Key(c));
    s.key(KeyCode::Enter);
    assert!(s.app.is_over() && !s.dir().exists());
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.enter();
    s.sees(&["> chat.example.org", "from last time"]);
}

#[test]
fn more_settings_and_flags() {
    let flags = [("voice.sfu_port", "many"), ("domain", "chat.example.org")];
    let mut s = Session::new(empty_vps(), &flags);
    s.enter();
    s.sees(&["> chat.example.org", "from the command line"]);
    s.enter();
    s.paste("admin@example.org");
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    // The bad one is shown at its line, and the cursor is there.
    s.sees(&["> Voice port", "\"many\" is not a number"]);
    s.picture("05-bad-flag");
    s.key(KeyCode::Enter);
    s.paste("7000");
    s.key(KeyCode::Enter);
    s.choose("More settings");
    s.key(KeyCode::Enter);
    s.choose("Where the data is kept");
    s.picture("05b-more-settings");
    s.key(KeyCode::Enter);
    s.choose("In volumes");
    s.key(KeyCode::Enter);
    s.choose("This is right, go on");
    s.finish();
    s.same_as("storage = \"volumes\"\n[voice]\npublic_ips = [\"203.0.113.10\"]\nsfu_port = 7000\n");
}

#[test]
fn a_server_that_is_there() {
    let mut s = Session::new(empty_vps(), &[]);
    s.begin();
    s.enter();
    s.finish();
    fs::write(s.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    let flags = [("domain", "other.example.org")];
    let mut s = Session::in_folder(s.tmp, empty_vps(), &flags);
    s.sees(&[
        "Your server",
        "[locked]",
        "Note: Domain from the command line",
        "chat.example.org",
    ]);
    s.picture("10-installed");
    s.choose("Domain");
    s.key(KeyCode::Enter);
    s.sees(&[
        "Domain cannot be changed",
        "passkey",
        "full reset",
        "> Back",
    ]);
    s.picture("11-locked");
    s.choose("Full reset");
    s.key(KeyCode::Enter);
    s.sees(&["all accounts", "all messages", "Other servers", "> Back"]);
    s.picture("12-reset");
    s.choose("Make a backup, then reset");
    s.key(KeyCode::Enter);
    s.paste("chat.example.com");
    s.key(KeyCode::Enter);
    s.sees(&["not the domain"]);
    assert!(!s.done.lock().unwrap().contains(&"reset"));
    s.paste("chat.example.org");
    s.picture("13-reset-name");
    s.key(KeyCode::Enter);
    assert!(s.done.lock().unwrap().contains(&"reset"));
}

#[test]
fn every_size_can_be_drawn() {
    for (w, h) in [(80, 24), (40, 12), (39, 5), (200, 60), (1, 1)] {
        let mut s = Session::new(
            at_home("npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge"),
            &[],
        );
        s.screen = Terminal::new(TestBackend::new(w, h)).unwrap();
        for text in [
            "",
            "chat.example.org",
            "admin@example.org",
            "",
            "",
            "",
            "",
            "",
            "",
        ] {
            if !text.is_empty() {
                s.paste(text);
            }
            s.enter();
        }
        assert!(s.app.is_over() || s.dir().exists(), "{w}x{h}");
        // What is chosen is in sight.
        if w >= 40 && h >= 12 {
            let screen = s.show();
            assert!(
                screen.lines().any(|l| l.trim_start().starts_with('>')),
                "{screen}"
            );
        }
    }
}

/// `init` and the wizard are the only ways in: without a terminal it says what to do.
#[test]
fn without_a_terminal() {
    let tmp = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
        .args(["--domain", "chat.example.org", "--dir"])
        .arg(tmp.path().join("harmony"))
        .env("XDG_STATE_HOME", tmp.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    for part in [
        "needs a terminal",
        "--admin-email or HARMONY_DEPLOY_ADMIN_EMAIL",
        "init --yes",
    ] {
        assert!(text.contains(part), "no {part} in:\n{text}");
    }
    assert!(!text.contains("--domain or"), "{text}");
}

#[test]
fn the_plan_screen() {
    let mut s = Session::new(empty_vps(), &[]);
    s.begin();
    s.enter();
    s.key(KeyCode::Enter);
    s.sees(&["compose.yaml", "new", "more lines below"]);
    s.picture("05c-plan");
    let before = s.show();
    s.key(KeyCode::PageDown);
    assert_ne!(before, s.show());
}

/// From the first question to files that were written and started.
fn set_up(machine: Pretend) -> Session {
    let mut s = Session::new(machine, &[]);
    s.begin();
    s.enter();
    s.finish();
    s
}

#[test]
fn another_domain_after_a_reset_has_its_own_names() {
    let s = set_up(empty_vps());
    fs::write(s.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.choose("Domain");
    s.key(KeyCode::Enter);
    s.choose("Full reset");
    s.key(KeyCode::Enter);
    s.choose("Reset without a backup");
    s.key(KeyCode::Enter);
    s.paste("chat.example.org");
    s.key(KeyCode::Enter);
    s.sees(&["The old server is put aside"]);
    s.key(KeyCode::Enter);
    s.choose("Domain");
    s.key(KeyCode::Enter);
    s.paste("new.example.org");
    s.key(KeyCode::Enter);
    s.choose("This is right, go on");
    s.key(KeyCode::Enter);
    s.key(KeyCode::Enter);
    s.same_as_for("new.example.org", VOICE);
}

#[test]
fn a_typo_in_the_domain_leaves_no_names_behind() {
    let mut s = Session::new(empty_vps(), &[]);
    s.enter();
    s.paste("chta.example.org");
    s.enter();
    s.paste("admin@example.org");
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    s.finish();
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.choose("Domain");
    s.key(KeyCode::Enter);
    s.paste("chat.example.org");
    s.key(KeyCode::Enter);
    s.choose("This is right, go on");
    s.key(KeyCode::Enter);
    s.key(KeyCode::Enter);
    s.same_as(VOICE);
}

#[test]
fn names_of_another_domain_are_on_the_summary() {
    let flags = [
        ("domain", "chat.example.org"),
        ("auth_host", "auth.old.example"),
    ];
    let mut s = Session::new(empty_vps(), &flags);
    s.enter();
    s.enter();
    s.paste("admin@example.org");
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    s.sees(&["Is this right?", "auth.old.example"]);
}

#[test]
fn an_answer_waits_for_the_look_and_then_stays() {
    let npm = "npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge";
    let mut s = Session::looking(TempDir::new().unwrap(), at_home(npm), &[], true);
    s.begin();
    s.sees(&["Still looking at this machine"]);
    s.enter();
    s.sees(&["What answers on ports 80 and 443 today?"]);
    // Whoever chooses does not have to wait, and what is found later changes nothing.
    s.choose("Another machine");
    let tmp = {
        s.looks.store(false, Ordering::Relaxed);
        s.sees(&[
            "Nginx Proxy Manager, in the container npm",
            "> Another machine",
        ]);
        s.tmp
    };
    let mut s = Session::looking(tmp, at_home(npm), &[], true);
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    s.choose("Nothing yet");
    s.choose("Another machine");
    s.choose("Nothing yet");
    s.enter();
    s.looks.store(false, Ordering::Relaxed);
    s.sees(&["At which address", "> 203.0.113.10"]);
    s.enter();
    s.sees(&["Is this right?", "Harmony's own web server"]);
}

#[test]
fn another_kind_of_proxy_forgets_the_answers_for_the_old_one() {
    let npm = "npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge";
    let other = || Pretend {
        taken: vec![],
        ..at_home("")
    };
    let mut s = Session::new(at_home(npm), &[]);
    s.begin();
    s.enter();
    s.sees(&["Is this right?", "Nginx Proxy Manager"]);
    let mut s = Session::in_folder(s.tmp, other(), &[]);
    for _ in 0..5 {
        s.enter();
    }
    s.choose("A program installed on this machine");
    s.enter();
    s.sees(&["Which program is it?"]);
    // The same for flags.
    let flags = [
        ("proxy.kind", "container"),
        ("proxy.software", "nginx-proxy-manager"),
    ];
    let mut s = Session::new(other(), &flags);
    s.begin();
    s.choose("A program installed on this machine");
    s.enter();
    s.sees(&["Which program is it?"]);
}

#[test]
fn accepted_answers_are_remembered() {
    let flags = [
        ("domain", "chat.example.org"),
        ("admin_email", "admin@example.org"),
    ];
    let npm = "npm|jc21/nginx-proxy-manager|0.0.0.0:80->80/tcp|edge";
    let mut s = Session::new(at_home(npm), &flags);
    for _ in 0..6 {
        s.enter();
    }
    s.sees(&["Is this right?"]);
    s.key(KeyCode::Enter);
    let mut s = Session::in_folder(s.tmp, at_home(""), &[]);
    s.enter();
    s.sees(&["> chat.example.org"]);
    s.enter();
    s.sees(&["> admin@example.org"]);
    s.enter();
    s.enter();
    s.enter();
    s.enter();
    s.sees(&[
        "Is this right?",
        "Nginx Proxy Manager",
        "edge",
        "203.0.113.10",
    ]);
}

#[test]
fn changes_that_are_not_applied_are_marked_and_can_be_forgotten() {
    let s = set_up(empty_vps());
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    let screen = s.show();
    assert!(!screen.contains("not applied"), "{screen}");
    s.choose("More settings");
    s.key(KeyCode::Enter);
    s.choose("Voice port");
    s.key(KeyCode::Enter);
    s.paste("7001");
    s.key(KeyCode::Enter);
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.sees(&["Voice port", "7001", "not applied yet, now: 7882"]);
    s.choose("Forget the changes");
    s.key(KeyCode::Enter);
    let screen = s.show();
    assert!(!screen.contains("7001"), "{screen}");
    let screen = Session::in_folder(s.tmp, empty_vps(), &[]).show();
    assert!(!screen.contains("7001"), "{screen}");
}

#[test]
fn newer_files_win_over_a_draft() {
    let s = set_up(empty_vps());
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.choose("More settings");
    s.key(KeyCode::Enter);
    s.choose("Voice port");
    s.key(KeyCode::Enter);
    s.paste("7001");
    s.key(KeyCode::Enter);
    let file = s.dir().join("harmony-deploy.toml");
    std::thread::sleep(std::time::Duration::from_millis(30));
    let text = fs::read_to_string(&file).unwrap() + "\n";
    fs::write(&file, text).unwrap();
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.choose("More settings");
    s.key(KeyCode::Enter);
    s.choose("Voice port");
    let screen = s.show();
    assert!(screen.contains("7882"), "{screen}");
    assert!(!screen.contains("7001"), "{screen}");
}

#[test]
fn a_port_that_is_taken_is_shown_at_its_line() {
    let mut s = Session::new(empty_vps(), &[]);
    s.app
        .wizard
        .set_taken(&[("voice.sfu_port", "port 7882 is taken".into())]);
    s.begin();
    s.enter();
    s.sees(&["Is this right?", "> Voice port", "port 7882 is taken"]);
    s.key(KeyCode::Enter);
    s.sees(&["port 7882 is taken"]);
    s.paste("7883");
    s.key(KeyCode::Enter);
    let screen = s.show();
    assert!(!screen.contains("is taken"), "{screen}");
    // It is still a thing to see, and it does not stop anybody.
    s.sees(&["7883"]);
    s.choose("This is right, go on");
}

#[test]
fn the_first_start_locks_the_domain_at_once() {
    let mut s = set_up(empty_vps());
    s.sees(&["Your server is running"]);
    fs::write(s.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    s.app.wizard.read_again();
    assert!(s.app.wizard.locked("domain").is_some());
    let words = s.app.last_words();
    assert!(words.starts_with("The server is running."), "{words}");
}

#[test]
fn words_that_nobody_saw_come_first_the_next_time() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state/wizard.toml");
    Memory::at(&state).leave_word("The old server is stopped.");
    let mut s = Session::in_folder(tmp, empty_vps(), &[]);
    s.sees(&["This happened the last time", "The old server is stopped."]);
    s.key(KeyCode::Enter);
    s.sees(&["Where should"]);
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.sees(&["Where should"]);
}

#[test]
fn where_the_old_messages_lie_is_said_after_a_start() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir(tmp.path().join("state")).unwrap();
    let text = "The copies are in data/postgres.before-1";
    fs::write(tmp.path().join("state/left"), text).unwrap();
    let mut s = Session::in_folder(tmp, empty_vps(), &[]);
    s.begin();
    s.enter();
    s.finish();
    s.sees(&["data/postgres.before-1"]);
    let words = s.app.last_words();
    assert!(words.contains(text), "{words}");
}

#[test]
fn the_administrators_names() {
    let mut s = Session::new(empty_vps(), &[]);
    s.enter();
    s.paste("chat.example.org\n");
    s.enter();
    s.paste("Kim.Larsen@example.org");
    s.enter();
    s.sees(&["> kim.larsen", "kim.larsen@chat.example.org"]);
    s.sees(&["It cannot be changed later."]);
    s.paste("kim@home");
    s.sees(&["letters, digits"]);
    assert!(!s.show().contains("@chat.example.org"));
    s.paste("Kim");
    s.sees(&["kim@chat.example.org"]);
    s.picture("14-username");
    s.enter();
    // It follows the username until somebody types one.
    s.sees(&["What name", "> Kim"]);
    s.paste("Kim Larsen");
    s.picture("15-display-name");
    s.enter();
    s.enter();
    s.finish();
    let env = fs::read_to_string(s.dir().join(".env")).unwrap();
    assert!(env.contains("\nADMIN_USERNAME=kim\n"), "{env}");
    assert!(
        env.contains("\nADMIN_DISPLAY_NAME=\"Kim Larsen\"\n"),
        "{env}"
    );
    s.sees(&[
        "Your server is running",
        "kim@chat.example.org",
        "one-time-access-token",
    ]);
    let command = "docker exec harmony-pocket-id-1 /app/pocket-id one-time-access-token kim";
    let words = s.app.last_words();
    assert!(words.contains(command), "{words}");
    assert!(words.contains("kim@chat.example.org"), "{words}");
}

#[test]
fn a_suggested_username_follows_the_email() {
    let mut s = Session::new(empty_vps(), &[]);
    s.begin();
    s.key(KeyCode::Esc);
    s.key(KeyCode::Esc);
    s.key(KeyCode::Esc);
    s.paste("lee@example.org");
    s.enter();
    s.sees(&["> lee", "lee@chat.example.org"]);
}

#[test]
fn a_server_without_an_administrator_says_so_and_the_name_can_be_changed() {
    let tmp = TempDir::new().unwrap();
    let why = "the username \"admin\" is taken or reserved";
    fs::write(
        tmp.path().join("says"),
        format!("WARN ADMIN FAILED: {why}\n"),
    )
    .unwrap();
    let mut s = Session::in_folder(tmp, empty_vps(), &[]);
    s.begin();
    s.enter();
    s.finish();
    s.sees(&["taken or reserved", "For another username"]);
    assert!(!s.show().contains("one-time-access-token"));
    s.picture("16-no-administrator");
    assert!(s.app.has_no_administrator());
    let words = s.app.last_words();
    assert!(
        words.contains(why) && !words.contains("Your address"),
        "{words}"
    );
    fs::write(s.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    s.app.wizard.read_again();
    assert!(s.app.wizard.locked("admin_username").is_none());
    s.app.wizard.answer("admin_username", "kim").unwrap();
    assert_eq!(s.app.wizard.value("admin_username"), "kim");
}

#[test]
fn the_wizard_shows_the_name_the_server_made_or_none() {
    for (log, sees, not) in [
        (
            "WARN ADMIN READY: username=you.x\n",
            "you.x@chat.example.org",
            "admin@chat.example.org",
        ),
        ("", "username is seen in Pocket ID", "Your address"),
    ] {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("says"), log).unwrap();
        let mut s = Session::in_folder(tmp, empty_vps(), &[]);
        s.begin();
        s.enter();
        s.finish();
        s.sees(&["Your server is running", sees]);
        assert!(!s.show().contains(not), "{}", s.show());
    }
}

#[test]
fn a_server_from_before_is_not_asked_for_names() {
    let tmp = TempDir::new().unwrap();
    let mut a = harmony_deploy::answers::Answers {
        domain: "chat.example.org".into(),
        admin_email: "admin@example.org".into(),
        ..Default::default()
    };
    a.voice.public_ips = vec!["203.0.113.10".into()];
    a.project = "harmony".into();
    let dir = tmp.path().join("harmony");
    let made = plan(&dir, &a, Allow::default()).unwrap();
    harmony_deploy::apply::apply(&made).unwrap();
    fs::write(dir.join("data/postgres/PG_VERSION"), "17").unwrap();
    for name in [".env", "compose.yaml", "harmony-deploy.toml"] {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        let keep = |l: &&str| {
            ![
                "ADMIN_USERNAME",
                "admin_username",
                "# The administrator's account",
            ]
            .iter()
            .any(|w| l.contains(w))
        };
        let managed = harmony_deploy::managed::split(&text);
        let body = managed.map_or(text.as_str(), |(_, body)| body);
        let body: String = body
            .lines()
            .filter(keep)
            .map(|l| format!("{l}\n"))
            .collect();
        let new = match managed {
            Some(_) => harmony_deploy::managed::wrap(&body),
            None => body,
        };
        fs::write(dir.join(name), new).unwrap();
    }
    let env = fs::read_to_string(dir.join(".env")).unwrap();
    let mut s = Session::in_folder(tmp, empty_vps(), &[]);
    s.sees(&["Your server", "Username", "not chosen here"]);
    assert!(!s.app.wizard.questions().contains(&"admin_username"));
    assert!(!s.app.wizard.has_changes());
    let planned = plan(&dir, &s.app.wizard.answers, Allow::default()).unwrap();
    assert!(!planned.has_changes(), "{env}");
    s.choose("Username");
    s.key(KeyCode::Enter);
    s.sees(&["not chosen here", "Your address cannot be changed."]);
    assert!(!s.show().contains("full reset"));
}

#[test]
fn dns_records_are_offered_where_cloudflare_has_the_dns() {
    let mut s = Session::new(empty_vps(), &[]);
    s.begin();
    s.enter();
    s.finish();
    // Never by pressing Enter alone.
    assert!(!s.show().contains("> Make the DNS records"));
    assert!(s.app.wants_dns().is_none());
    s.choose("Make the DNS records");
    s.enter();
    assert!(s.app.is_over());
    assert_eq!(s.app.wants_dns(), Some(&*s.dir()));

    let mut s = Session::new(at_home("web|caddy:2|0.0.0.0:443->443/tcp|web"), &[]);
    s.begin();
    s.enter();
    s.finish();
    assert!(!s.show().contains("Make the DNS records at Cloudflare"));
}

#[test]
fn a_reset_in_the_wizard_offers_to_delete_the_token() {
    let s = set_up(empty_vps());
    fs::write(s.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    fs::write(s.dir().join("cloudflare-token"), "the-token").unwrap();
    let mut s = Session::in_folder(s.tmp, empty_vps(), &[]);
    s.choose("Domain");
    s.key(KeyCode::Enter);
    s.choose("Full reset");
    s.key(KeyCode::Enter);
    s.choose("Reset without a backup");
    s.key(KeyCode::Enter);
    s.paste("chat.example.org");
    s.key(KeyCode::Enter);
    s.sees(&["cloudflare-token"]);
    let kept = s.dir().join("before-reset-1/cloudflare-token");
    assert!(kept.exists());
    s.choose("Delete the Cloudflare token");
    s.key(KeyCode::Enter);
    s.sees(&["is deleted"]);
    assert!(!kept.exists());
}
