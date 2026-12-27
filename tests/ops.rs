// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `backup`, `restore` and `upgrade` as an administrator runs them, with `engine.py` instead of
//! docker. What a real engine does with them is in `scripts/smoke-backup.sh`.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use harmony_deploy::answers::Answers;
use harmony_deploy::memory::Memory;
use harmony_deploy::ops::reset;
use harmony_deploy::ops::unfinished::Unfinished;
use harmony_deploy::ops::{Context, start};
use harmony_deploy::plan::{Allow, plan, saved_answers};
use harmony_deploy::report;
use harmony_deploy::wizard::{From, Wizard};
use harmony_deploy::work;
use tempfile::TempDir;

struct Env {
    tmp: TempDir,
}

struct Out {
    ok: bool,
    text: String,
}

impl Out {
    #[track_caller]
    fn good(self) -> Self {
        assert!(self.ok, "{}", self.text);
        self
    }
    #[track_caller]
    fn bad(self, parts: &[&str]) -> Self {
        assert!(!self.ok, "{}", self.text);
        self.says(parts)
    }
    #[track_caller]
    fn says(self, parts: &[&str]) -> Self {
        for part in parts {
            assert!(self.text.contains(part), "no {part:?} in:\n{}", self.text);
        }
        self
    }
}

const MAIN: &str = "ghcr.io/harmony-federated-chat/harmony-server:main";

/// What is in the server, apart from its files.
const DATA: [(&str, &str); 4] = [
    ("postgres/db", "7 hello"),
    ("harmony/server-key.pem", "the key"),
    ("pocket-id/pocket-id.db", "SQLite passkeys"),
    ("pocket-id/pocket-id.db-wal", "newest passkey"),
];

impl Env {
    /// A server that runs, with something in it.
    fn new() -> Self {
        Self::with(&[])
    }
    fn with(more: &[&str]) -> Self {
        // The commands write the disk out again and again: the Makefile gives a place in memory.
        let at = std::env::var_os("OPS_TEST_DIR");
        let at = at.map_or_else(std::env::temp_dir, PathBuf::from);
        let e = Self {
            tmp: TempDir::new_in(at).unwrap(),
        };
        fs::create_dir(e.fake()).unwrap();
        e.state(
            "images",
            &format!("{MAIN} sha256:one sha256:1111111111111111111111111111111111111111111111111111111111111111 7\nx/new:2 sha256:two sha256:2222222222222222222222222222222222222222222222222222222222222222 9\n"),
        );
        e.run(
            "init",
            &[
                &[
                    "--yes",
                    "--domain",
                    "example.org",
                    "--admin-email",
                    "a@example.org",
                    "--public-ips",
                    "203.0.113.10",
                ],
                more,
            ]
            .concat(),
        )
        .good();
        if more.contains(&"volumes") {
            e.state("storage", "volumes");
        }
        for (file, text) in DATA {
            let path = e.data(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        e.write("compose.override.yaml", "# mine\n");
        e.state("stack", e.dir().to_str().unwrap());
        e
    }
    /// A file of the data, in the folder or in the volume.
    fn data(&self, file: &str) -> PathBuf {
        let (store, file) = file.split_once('/').unwrap();
        // The compose.yaml may be on its way.
        if self.fake().join("storage").exists() {
            let volume = format!("volumes/harmony_{store}-data");
            return self.fake().join(volume).join(file);
        }
        self.dir().join("data").join(store).join(file)
    }
    fn is(&self, db: &str) -> bool {
        DATA.iter().all(|(file, text)| {
            let text = if *file == "postgres/db" { db } else { text };
            fs::read_to_string(self.data(file)).is_ok_and(|t| t == text)
        })
    }
    fn runs(&self) -> bool {
        let read = |n: &str| fs::read_to_string(self.fake().join(n)).unwrap_or_default();
        !read("stack").is_empty() && read("stopped").is_empty() && read("closed").is_empty()
    }
    fn fake(&self) -> PathBuf {
        self.tmp.path().join("fake")
    }
    fn dir(&self) -> PathBuf {
        self.tmp.path().join("harmony")
    }
    fn state(&self, name: &str, text: &str) {
        fs::write(self.fake().join(name), text).unwrap();
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.dir().join(name), text).unwrap();
    }
    #[track_caller]
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
    fn command(&self, what: &str, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.arg(what).arg("--dir").arg(dir).args(args);
        c.env("XDG_STATE_HOME", self.tmp.path().join("state"));
        if what != "init" {
            let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
            c.args(["--engine", engine]).env("FAKE", self.fake());
        }
        c.stdin(Stdio::null());
        c
    }
    fn run(&self, what: &str, args: &[&str]) -> Out {
        self.run_in(what, &self.dir(), args)
    }
    fn run_in(&self, what: &str, dir: &Path, args: &[&str]) -> Out {
        self.shown(self.command(what, dir, args), what)
    }
    fn shown(&self, mut command: Command, what: &str) -> Out {
        let out = command.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        for key in [
            "POSTGRES_PASSWORD",
            "POCKET_ID_ENCRYPTION_KEY",
            "POCKET_ID_API_KEY",
        ] {
            let env = fs::read_to_string(self.dir().join(".env")).unwrap_or_default();
            let value = env.lines().find_map(|l| l.strip_prefix(&format!("{key}=")));
            if let Some(value) = value.filter(|_| what != "init") {
                assert!(!text.contains(value), "{key} was shown");
                assert!(!self.log().contains(value), "{key} was on a command line");
            }
        }
        Out {
            ok: out.status.success(),
            text,
        }
    }
    fn log(&self) -> String {
        fs::read_to_string(self.fake().join("log")).unwrap_or_default()
    }
    fn backups(&self) -> Vec<PathBuf> {
        files(&self.dir().join("backups"))
    }
    fn backup(&self) -> PathBuf {
        let before = self.backups();
        self.run("backup", &[]).good();
        self.backups()
            .into_iter()
            .find(|b| !before.contains(b))
            .unwrap()
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().path())
        .collect();
    all.sort();
    all
}

fn names(tar: &Path) -> Vec<String> {
    let out = Command::new("tar").arg("tf").arg(tar).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_backup_has_everything_and_is_private() {
    let e = Env::new();
    let out = e
        .run("backup", &[])
        .good()
        .says(&["secrets", "another machine"]);
    let backup = &e.backups()[0];
    assert!(out.text.contains(backup.to_str().unwrap()), "{}", out.text);
    assert_eq!(
        fs::metadata(backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names = names(backup);
    for name in [
        "files/.env",
        "files/compose.yaml",
        "files/compose.override.yaml",
        "files/harmony-deploy.toml",
        "files/config/caddy/Caddyfile",
        "database.dump",
        "harmony.tar",
        "pocket-id.tar",
        "manifest.toml",
    ] {
        assert!(names.contains(&name.to_owned()), "no {name} in {names:?}");
    }
    assert!(!names.iter().any(|n| n.contains("backups")));
}

#[test]
fn a_backup_that_fails_leaves_nothing() {
    for (call, says) in [
        ("pg_dump", "failed"),
        ("/dev/null", "read back"),
        ("/tmp/copy", "failed"),
        ("ps -a", "failed"),
    ] {
        let e = Env::new();
        e.state("fails", call);
        e.run("backup", &[]).bad(&[says]);
        assert_eq!(e.backups(), Vec::<PathBuf>::new(), "{call}");
    }
}

#[test]
fn a_backup_says_what_does_not_run() {
    let e = Env::new();
    e.state("stopped", "postgres");
    e.run("backup", &[])
        .bad(&["database is not running", "compose up -d"]);
    fs::remove_file(e.fake().join("stack")).unwrap();
    e.run("backup", &[])
        .bad(&["not started", "sudo", "compose up -d"]);
    e.state("stack", "/another/folder");
    e.run("backup", &[]).bad(&["/another/folder"]);
    let nothing = e.tmp.path().join("nothing");
    e.run_in("backup", &nothing, &[])
        .bad(&["no Harmony server", "--dir"]);
    // A disk that is not there is not made into a folder.
    let away = e.tmp.path().join("away");
    e.state("stack", e.dir().to_str().unwrap());
    e.state("stopped", "");
    e.run("backup", &["--to", away.to_str().unwrap()])
        .bad(&["not mounted"]);
    assert!(!away.exists());
}

#[test]
fn keep_removes_only_own_backups() {
    let e = Env::new();
    let to = e.tmp.path().join("elsewhere");
    fs::create_dir(&to).unwrap();
    let args = ["--to", to.to_str().unwrap(), "--keep", "2"];
    e.run("backup", &[]).good();
    let one = fs::read(&e.backups()[0]).unwrap();
    let day = |n: u32| to.join(format!("harmony-backup-2020-01-0{n}T00-00-00Z.tar"));
    // Two of ours, one of another server, one that is broken, and files of other people.
    fs::write(day(1), &one).unwrap();
    fs::write(day(2), &one).unwrap();
    let other = e.tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    let run = |args: &[&str]| assert!(Command::new("tar").args(args).status().unwrap().success());
    fs::write(e.tmp.path().join("one.tar"), &one).unwrap();
    run(&[
        "xf",
        e.tmp.path().join("one.tar").to_str().unwrap(),
        "-C",
        other.to_str().unwrap(),
    ]);
    let manifest = fs::read_to_string(other.join("manifest.toml")).unwrap();
    fs::write(
        other.join("manifest.toml"),
        manifest.replace("example.org", "example.net"),
    )
    .unwrap();
    run(&[
        "cf",
        day(3).to_str().unwrap(),
        "-C",
        other.to_str().unwrap(),
        "manifest.toml",
    ]);
    fs::write(day(4), &one[..one.len() / 2]).unwrap();
    fs::write(to.join("harmony-backup-old.tar"), &one).unwrap();
    fs::write(
        to.join("harmony-backup-2020-01-05T00-00-00Z.tar.unfinished"),
        "x",
    )
    .unwrap();
    let out = e.run("backup", &args).good();
    assert!(out.text.contains("2020-01-01"), "{}", out.text);
    let left = files(&to);
    assert!(!day(1).exists() && day(2).exists() && day(3).exists() && day(4).exists());
    assert_eq!(left.len(), 5, "{left:?}");
    e.run("backup", &["--keep", "0"]).bad(&[]);
}

/// Runs until the engine is asked for `at`, and then presses Ctrl-C.
fn interrupted(e: &Env, at: &str, what: &str, args: &[&str]) -> Out {
    e.state("hangs", at);
    let out = pressed(e, at, e.command(what, &e.dir(), args));
    e.state("hangs", "");
    out
}

fn pressed(e: &Env, at: &str, mut c: Command) -> Out {
    let child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while !e.log().contains(at) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let out = child.wait_with_output().unwrap();
    Out {
        ok: out.status.success(),
        text: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn ctrl_c_leaves_everything_in_order() {
    let e = Env::new();
    interrupted(&e, "pg_dump", "backup", &[]).bad(&["Stopped. No backup was made."]);
    assert_eq!(e.backups(), Vec::<PathBuf>::new());

    let new = ["--yes", "--image", "x/new:2"];
    fs::remove_file(e.fake().join("log")).unwrap();
    interrupted(&e, "pg_dump", "upgrade", &new).bad(&["runs as before"]);
    assert_eq!(e.backups(), Vec::<PathBuf>::new());
    // The new version has already changed the database.
    interrupted(&e, "trial.yaml up", "upgrade", &new).bad(&["old version is running again"]);
    has_server(&e.dir(), "7 hello");

    let e = Env::new();
    let backup = e.backup();
    e.write("data/postgres/db", "7 later");
    let args = [backup.to_str().unwrap(), "--replace", "example.org"];
    interrupted(&e, "pg_restore -U", "restore", &args).bad(&["Stopped", "is as it was"]);
    assert_eq!(e.read("data/postgres/db"), "7 later");
    assert_eq!(left_overs(&e.dir()), Vec::<PathBuf>::new());
}

/// Runs it in a terminal that goes away while the engine is asked for `at`, as when an SSH
/// connection drops. The exit code, or the signal as a negative number.
fn hung_up(e: &Env, at: &str, what: &str, args: &[&str]) -> i32 {
    let _ = fs::remove_file(e.fake().join("log"));
    e.state("slow", at);
    let c = e.command(what, &e.dir(), args);
    let script = "import os, pty, sys, time\n\
        pid, terminal = pty.fork()\n\
        if pid == 0: os.execv(sys.argv[3], sys.argv[3:])\n\
        def asked():\n    \
            try: return sys.argv[2] in open(sys.argv[1]).read()\n    \
            except FileNotFoundError: return False\n\
        end = time.time() + 60\n\
        while not asked() and time.time() < end: time.sleep(0.02)\n\
        os.close(terminal)\n\
        print(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))\n";
    let out = Command::new("python3")
        .args(["-c", script])
        .arg(e.fake().join("log"))
        .arg(at)
        .arg(c.get_program())
        .args(c.get_args())
        .env("FAKE", e.fake())
        .output()
        .unwrap();
    e.state("slow", "");
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse().unwrap_or_else(|_| panic!("{out:?}"))
}

#[test]
fn a_terminal_that_goes_away_stops_nothing_halfway() {
    let new = ["--yes", "--image", "x/new:2"];
    for (at, what) in [
        ("pg_dump", "backup"),
        ("stop c", "upgrade"),
        ("pg_dump", "upgrade"),
        ("trial.yaml up", "upgrade"),
    ] {
        let e = Env::new();
        let args = if what == "upgrade" { &new[..] } else { &[] };
        assert_eq!(hung_up(&e, at, what, args), 1, "{what} at {at}");
        has_server(&e.dir(), "7 hello");
        assert!(!e.read(".env").contains("x/new"), "{what} at {at}");
        let left = e.backups();
        assert!(
            !left
                .iter()
                .any(|p| p.to_string_lossy().contains("unfinished")),
            "{left:?}"
        );
        let stopped = fs::read_to_string(e.fake().join("stopped")).unwrap_or_default();
        assert_eq!(stopped, "", "{what} at {at}");
        assert!(!e.dir().join(".harmony-deploy-trial.yaml").exists());
    }
    // From the exchange on, it goes on to the end.
    for at in ["compose down", "compose up"] {
        let e = Env::new();
        let backup = e.backup();
        e.write("data/postgres/db", "7 later");
        let args = [backup.to_str().unwrap(), "--replace", "example.org"];
        assert_eq!(hung_up(&e, at, "restore", &args), 0, "{at}");
        has_server(&e.dir(), "7 hello");
        assert!(e.fake().join("stack").exists(), "{at}: not started");
    }
}

/// For compose the shell wins over `.env`: another version than the one shown would start.
#[test]
fn variables_of_the_shell_do_not_count() {
    let e = Env::new();
    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
    for (what, args) in [
        ("init", &["--yes", "--up", "--engine", engine][..]),
        ("upgrade", &["--yes", "--image", "x/new:2"]),
    ] {
        let mut c = e.command(what, &e.dir(), args);
        c.env("FAKE", e.fake());
        c.env("HARMONY_IMAGE", "x/other:9");
        c.env("COMPOSE_PROJECT_NAME", "other");
        c.env("COMPOSE_FILE", "other.yaml");
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let got = fs::read_to_string(e.fake().join("shell")).unwrap();
        assert_eq!(got, "", "{what}");
    }
}

/// Where a run ends: killed at the n-th call of the engine, killed at the n-th step in the folder
/// (a note, a file, a rename), or with a disk that is full from the n-th step on.
#[derive(Clone, Copy, Debug)]
enum Cut {
    Call(usize),
    Step(usize),
    Full(usize),
}

impl Env {
    fn cut(&self, what: &str, args: &[&str], cut: Cut) -> Out {
        let mut c = self.command(what, &self.dir(), args);
        match cut {
            Cut::Call(n) => self.state("kill", &n.to_string()),
            Cut::Step(n) => drop(c.env("HARMONY_DEPLOY_TEST_KILL", n.to_string())),
            Cut::Full(n) => drop(c.env("HARMONY_DEPLOY_TEST_FULL", n.to_string())),
        }
        let out = self.shown(c, what);
        self.state("kill", "");
        out
    }
    fn note(&self) -> PathBuf {
        self.dir().join(".harmony-deploy-unfinished")
    }
    /// Somebody runs `compose up -d`, and when a server opens, people write in it.
    fn started_by_hand(&self, word: &str) -> bool {
        let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
        let mut up = Command::new(engine);
        up.args(["compose", "up", "-d"]).current_dir(self.dir());
        let up = up.env("FAKE", self.fake()).output().unwrap();
        assert!(!self.fake().join("empty-server").exists(), "empty: {up:?}");
        if up.status.success() {
            let db = fs::read_to_string(self.data("postgres/db")).unwrap();
            fs::write(self.data("postgres/db"), db + word).unwrap();
        }
        up.status.success()
    }
    /// Every database there is, with the folder or the volume it is in.
    fn databases(&self) -> Vec<(PathBuf, String)> {
        let folders = files(&self.dir().join("data")).into_iter();
        let all = folders.chain(files(&self.fake().join("volumes")));
        all.filter_map(|p| Some((p.clone(), fs::read_to_string(p.join("db")).ok()?)))
            .collect()
    }
    /// What is there, without what differs from run to run: most calls of the engine change
    /// nothing, and being killed before or after one is the same.
    fn looks(&self) -> String {
        let mut left = vec![self.dir(), self.fake()];
        let mut all = Vec::new();
        while let Some(at) = left.pop() {
            for path in files(&at) {
                let name = path.strip_prefix(self.tmp.path()).unwrap();
                let name = name.to_str().unwrap().to_owned();
                if path.is_dir() {
                    all.push(name);
                    left.push(path);
                } else if name.contains("/backups/") {
                    all.push(name);
                } else if !["fake/container-", "fake/log", "fake/kill", "fake/shell"]
                    .iter()
                    .any(|n| name.starts_with(n))
                {
                    let text = fs::read(&path).unwrap();
                    // The version of the database counts.
                    let text = String::from_utf8_lossy(&text).replace("7 ", "old ");
                    all.push(name + "=" + &text);
                }
            }
        }
        all.sort();
        let mut text = String::new();
        for c in all.join("\n").chars() {
            if !c.is_ascii_digit() {
                text.push(c);
            } else if !text.ends_with('0') {
                text.push('0');
            }
        }
        text
    }
    fn copy(&self, from: &str, to: &str) {
        let (from, to) = (self.tmp.path().join(from), self.tmp.path().join(to));
        let _ = fs::remove_dir_all(&to);
        let done = Command::new("cp").arg("-a").arg(from).arg(to).status();
        assert!(done.unwrap().success());
    }
}

/// Cuts a run off everywhere, and each time finishes it and goes back. In between the server is
/// started by hand and people write in it. What they wrote is in the server afterwards, or in a
/// copy that the output names; and a server that opens has its data.
fn cut_off_everywhere(storage: &str, what: &str) {
    let e = Env::with(&["--storage", storage]);
    let file = e.backup();
    let (args, old, new): (Vec<&str>, _, _) = if what == "upgrade" {
        (vec!["--yes", "--image", "x/new:2"], "7 hello", "9 hello")
    } else {
        fs::write(e.data("postgres/db"), "7 later").unwrap();
        let args = vec![file.to_str().unwrap(), "--replace", "example.org"];
        (args, "7 later", "7 hello")
    };
    e.state("log", "");
    for part in ["harmony", "fake"] {
        e.copy(part, &format!("start-{part}"));
    }
    let start = || {
        for part in ["harmony", "fake"] {
            e.copy(&format!("start-{part}"), part);
        }
    };
    let mut seen = BTreeSet::new();
    // Before the first note nothing is changed: a few calls are enough.
    assert!(!e.cut(what, &args, Cut::Step(1)).ok);
    let calm = e.log().lines().count();
    let few = (1..=calm).step_by(9);
    let mut points: Vec<_> = few.map(Cut::Call).collect();
    points.push(Cut::Step(1));
    points.push(Cut::Full(1));
    for point in points {
        start();
        let out = e.cut(what, &args, point);
        assert!(!out.ok && !e.note().exists(), "{point:?}\n{}", out.text);
        assert!(e.is(old) && e.runs(), "{point:?}: not as it was");
        assert!(!e.log().contains("compose down"), "{point:?}: was stopped");
    }
    for kind in [
        (|n| Cut::Call(n)) as fn(usize) -> Cut,
        |n| Cut::Step(n),
        |n| Cut::Full(n),
    ] {
        let first = if matches!(kind(1), Cut::Call(_)) {
            calm + 1
        } else {
            2
        };
        for n in first.. {
            start();
            let out = e.cut(what, &args, kind(n));
            if out.ok {
                assert!(n > first + 3, "{:?}", kind(n));
                break;
            }
            if !seen.insert(e.looks()) {
                continue;
            }
            for part in ["harmony", "fake"] {
                e.copy(part, &format!("cut-{part}"));
            }
            for way in ["back", "finish", "broken"] {
                if way == "broken" && what != "upgrade" {
                    continue;
                }
                for part in ["harmony", "fake"] {
                    e.copy(&format!("cut-{part}"), part);
                }
                let at = format!("{storage} {what} {:?}, {way}", kind(n));
                settled(&e, &at, n, way, (old, new), out.text.clone(), what);
            }
        }
    }
}

/// `n` only chooses what else happens.
fn settled(e: &Env, at: &str, n: usize, way: &str, is: (&str, &str), said: String, what: &str) {
    let mut said = said;
    let mut words = Vec::new();
    let mut by_hand = |word: &'static str| {
        if e.started_by_hand(word) {
            words.push(word);
        }
        let db = fs::read_to_string(e.data("postgres/db")).unwrap_or_default();
        let known = |s: &str| db.starts_with(s) || db.is_empty();
        assert!(!e.runs() || known(is.0) || known(is.1), "{at}: {db}");
    };
    by_hand(" +one");
    if way == "broken" {
        let images = fs::read_to_string(e.fake().join("images")).unwrap();
        e.state("images", &images.replace(" 9\n", " broken\n"));
    }
    if n.is_multiple_of(3) {
        // Another command, which may see that nothing is left to do.
        said += &e.run("backup", &[]).text;
    }
    let wanted = if way == "broken" { "finish" } else { way };
    // When only the other way is left, for example because it was on that already.
    let offered = || {
        let text = e.run("recover", &[]).text;
        let other = if wanted == "back" { "finish" } else { "back" };
        let is_offered = |to: &str| text.contains(&format!("recover --{to}"));
        let to = if is_offered(other) && !is_offered(wanted) {
            other
        } else {
            wanted
        };
        (format!("--{to}"), text)
    };
    let (mut to, text) = offered();
    said += &text;
    if e.note().exists() {
        // That is cut off too, and they start it by hand again.
        let cut = if n.is_multiple_of(2) {
            Cut::Call(1 + n % 23)
        } else {
            Cut::Step(1 + n % 11)
        };
        said += &e.cut("recover", &[&to], cut).text;
        by_hand(" +two");
        let (next, text) = offered();
        to = next;
        said += &text;
    }
    for _ in 0..2 {
        if !e.note().exists() {
            said += &e.run("recover", &[&to]).bad(&["Nothing was cut off"]).text;
            continue;
        }
        let out = e.run("recover", &[&to]);
        said += &out.text;
        if way == "broken" && !out.ok {
            out.says(&["recover --back"]);
            kept(e, at, &words, &said);
            said += &e.run("recover", &["--back"]).good().text;
        } else {
            assert!(out.ok, "{at}:\n{said}");
        }
        assert!(!e.note().exists(), "{at}");
    }
    kept(e, at, &words, &said);
    let db = fs::read_to_string(e.data("postgres/db")).unwrap();
    if what == "restore" && !words.contains(&" +one") {
        let wanted = if to == "--back" { is.0 } else { is.1 };
        assert!(db.starts_with(wanted), "{at}: {db}\n{said}");
    }
    assert!(
        e.runs() || !words.is_empty() && way == "broken",
        "{at}: does not run\n{said}"
    );
    // The name of a backup is the second.
    while e.run("backup", &[]).text.contains("there already") {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn kept(e: &Env, at: &str, words: &[&str], said: &str) {
    let all = e.databases();
    let server = e.data("postgres/db");
    for word in words {
        let found = all.iter().any(|(folder, db)| {
            let name = folder.file_name().unwrap().to_str().unwrap();
            db.contains(word) && (server.starts_with(folder) || said.contains(name))
        });
        assert!(
            found,
            "{at}: {word} is gone, or nobody says where it is\n{all:?}\n{said}"
        );
    }
    // Never called unneeded.
    for part in said.split("not needed").skip(1) {
        for (folder, db) in &all {
            let name = folder.file_name().unwrap().to_str().unwrap();
            let named = part
                .split("\n\n")
                .next()
                .unwrap()
                .contains(&format!("{name}\n"));
            let elsewhere = |w: &&&str| {
                let mut others = all.iter().filter(|(f, _)| f != folder);
                others.any(|(_, db)| db.contains(**w))
            };
            let only = words
                .iter()
                .filter(|w| db.contains(**w))
                .any(|w| !elsewhere(&w));
            assert!(!named || !only, "{at}: {name} is called unneeded\n{said}");
        }
    }
}

/// With folders, the unit test of the exchange kills it between the renames too.
#[test]
fn a_restore_cut_off_anywhere_loses_nothing() {
    cut_off_everywhere("bind", "restore");
}
#[test]
fn a_restore_into_volumes_cut_off_anywhere_loses_nothing() {
    cut_off_everywhere("volumes", "restore");
}
#[test]
fn an_upgrade_cut_off_anywhere_loses_nothing() {
    cut_off_everywhere("bind", "upgrade");
}
#[test]
fn an_upgrade_with_volumes_cut_off_anywhere_loses_nothing() {
    cut_off_everywhere("volumes", "upgrade");
}

/// People wrote while the new version opened, and `recover --back` is cut off. Whatever notices that
/// only the start was missing says where their messages are.
fn cut_off_on_the_way_back(storage: &str) {
    let e = Env::with(&["--storage", storage]);
    e.state("fails-open", "yes");
    e.run("upgrade", &["--yes", "--image", "x/new:2"])
        .bad(&["recover --back"]);
    e.state("fails-open", "");
    fs::write(e.data("postgres/db"), "9 hello +one").unwrap();
    for part in ["harmony", "fake"] {
        e.copy(part, &format!("start-{part}"));
    }
    let mut seen = BTreeSet::new();
    let mut settled = BTreeSet::new();
    for kind in [(|n| Cut::Call(n)) as fn(usize) -> Cut, |n| Cut::Step(n)] {
        for n in 1.. {
            for part in ["harmony", "fake"] {
                e.copy(&format!("start-{part}"), part);
            }
            if e.cut("recover", &["--back"], kind(n)).ok {
                assert!(n > 10, "{n}");
                break;
            }
            if !e.note().exists() || !seen.insert(e.looks()) {
                continue;
            }
            for part in ["harmony", "fake"] {
                e.copy(part, &format!("cut-{part}"));
            }
            for next in ["backup", "init"] {
                for part in ["harmony", "fake"] {
                    e.copy(&format!("cut-{part}"), part);
                }
                let at = format!("{storage} {:?}, {next}", kind(n));
                let mut said = if next == "init" {
                    // That starts it itself.
                    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
                    let args = ["--yes", "--up", "--engine", engine];
                    let mut init = e.command("init", &e.dir(), &args);
                    init.env("FAKE", e.fake());
                    e.shown(init, "init").text
                } else {
                    e.started_by_hand(" +two");
                    e.run(next, &[]).text
                };
                if e.note().exists() {
                    // At first back, and once the backup is on its way, to the end of that.
                    let offered = e.run("recover", &[]).text;
                    let is_back = offered.contains("recover --back");
                    let way = if is_back { "--back" } else { "--finish" };
                    said += &e.run("recover", &[way]).good().text;
                } else if e.read(".env").contains("x/new") {
                    // The new version opened after all, with all they wrote.
                } else {
                    settled.insert(next);
                    assert!(said.contains("HOW-TO-GO-BACK.txt"), "{at}:\n{said}");
                }
                assert!(e.runs(), "{at}:\n{said}");
                kept(&e, &at, &["+one"], &said);
            }
        }
    }
    assert_eq!(settled.len(), 2, "{settled:?}");
}
#[test]
fn a_way_back_cut_off_late_says_where_the_messages_are() {
    cut_off_on_the_way_back("bind");
}
#[test]
fn a_way_back_with_volumes_cut_off_late_says_where_the_messages_are() {
    cut_off_on_the_way_back("volumes");
}

/// After the backup and before the new version is tried out.
#[test]
fn a_server_started_by_hand_during_the_upgrade_is_not_taken_back() {
    let new = ["--yes", "--image", "x/new:2"];
    for storage in ["bind", "volumes"] {
        for by_hand in ["pg_restore", "pg_restore\nstop"] {
            let at = format!("{storage} {by_hand:?}");
            let e = Env::with(&["--storage", storage]);
            let images = fs::read_to_string(e.fake().join("images")).unwrap();
            e.state("images", &images.replace(" 9\n", " broken\n"));
            e.state("by-hand", by_hand);
            let out = e.run("upgrade", &new);
            let out = out.bad(&["nothing was put back", "recover --back"]);
            kept(&e, &at, &["+hand"], &out.text);
            assert!(e.is("7 hello +hand"), "{at}");
            let out = e.run("recover", &["--back"]).good();
            kept(&e, &at, &["+hand"], &out.text);
            assert!(e.is("7 hello") && e.runs(), "{at}");
            // One that works has it.
            let e = Env::with(&["--storage", storage]);
            e.state("by-hand", by_hand);
            e.run("upgrade", &new).good();
            assert!(e.is("9 hello +hand") && e.runs(), "{at}");
        }
    }
}

/// A clock that was set back can give a name a second time.
#[test]
fn a_copy_is_never_written_over() {
    for storage in ["bind", "volumes"] {
        let e = Env::with(&["--storage", storage]);
        let file = e.backup();
        fs::write(e.data("postgres/db"), "7 later").unwrap();
        // All the names of the next minutes.
        let now = std::time::SystemTime::now();
        let now = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let seconds: String = (now..now + 300).map(|s| format!("@{s}\n")).collect();
        fs::write(e.tmp.path().join("seconds"), seconds).unwrap();
        let stamps = Command::new("date")
            .args(["-u", "+%Y-%m-%dT%H-%M-%SZ", "-f"])
            .arg(e.tmp.path().join("seconds"))
            .output()
            .unwrap();
        let stamps = String::from_utf8(stamps.stdout).unwrap();
        assert_eq!(stamps.lines().count(), 300);
        let real = e.data("postgres/db").parent().unwrap().to_owned();
        let dash = if storage == "bind" { "." } else { "-" };
        let old: Vec<_> = stamps
            .lines()
            .map(|s| PathBuf::from(format!("{}{dash}before-{s}", real.display())))
            .collect();
        for copy in &old {
            fs::create_dir(copy).unwrap();
            fs::write(copy.join("db"), "7 older").unwrap();
        }
        let args = [file.to_str().unwrap(), "--replace", "example.org"];
        let out = e.run("restore", &args).good();
        assert!(e.is("7 hello") && e.runs(), "{storage}");
        for copy in &old {
            let db = fs::read_to_string(copy.join("db")).unwrap();
            assert_eq!(db, "7 older", "{}", copy.display());
        }
        fs::write(e.data("postgres/db"), "7 hello").unwrap();
        let all = e.databases();
        let later = all.iter().find(|(_, db)| db == "7 later").unwrap();
        let name = later.0.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with("Z-2"), "{name}");
        out.says(&[name]);
    }
}

/// A server that runs but never gets ready is not one that is open.
#[test]
fn a_note_stays_until_the_server_is_ready() {
    let e = Env::new();
    e.state("fails-open", "yes");
    e.run("upgrade", &["--yes", "--image", "x/new:2"])
        .bad(&["recover --back"]);
    e.run("backup", &[]).bad(&["cut off", "recover --back"]);
    e.run("recover", &[]).bad(&["recover --back"]);
    e.state("fails-open", "");
    e.run("recover", &["--back"]).good();
    has_server(&e.dir(), "7 hello");
}

/// The engine goes on with a `stop` when the program that asked is gone.
#[test]
fn ctrl_c_while_the_server_closes_leaves_it_open() {
    let e = Env::new();
    e.state("late-stop", "yes");
    let c = e.command("upgrade", &e.dir(), &["--yes", "--image", "x/new:2"]);
    pressed(&e, "stop c2", c).bad(&["not begun", "runs as before"]);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(e.runs() && !e.note().exists());
}

#[test]
fn keep_never_removes_the_new_backup() {
    let e = Env::new();
    let first = e.backup();
    let later = first.with_file_name("harmony-backup-2999-01-01T00-00-00Z.tar");
    fs::rename(first, &later).unwrap();
    let old = later.with_file_name("harmony-backup-2020-01-01T00-00-00Z.tar");
    fs::copy(&later, &old).unwrap();
    e.run("backup", &["--keep", "1"])
        .good()
        .says(&["2999-01-01", "later"]);
    assert!(later.exists() && !old.exists());
    assert_eq!(e.backups().len(), 2);
}

/// With sudo, a rootless engine has other containers: the server would run on while its folders
/// are moved.
#[test]
fn recover_wants_the_same_engine_and_user() {
    let e = Env::new();
    let file = e.backup();
    let args = [file.to_str().unwrap(), "--replace", "example.org"];
    e.cut("restore", &args, Cut::Step(4));
    e.state("info", "two");
    let calls = e.log().matches("compose").count();
    for way in ["--back", "--finish"] {
        e.run("recover", &[way])
            .bad(&["same user", "Nothing was changed"]);
    }
    e.run("backup", &[]).bad(&["cut off"]);
    assert_eq!(e.log().matches("compose").count(), calls);
    e.state("info", "");
    e.run("recover", &["--back"]).good();
    has_server(&e.dir(), "7 hello");
}

/// Without it, nobody could tell later whether it is the same one.
#[test]
fn an_engine_that_does_not_say_which_it_is_changes_nothing() {
    let e = Env::new();
    let file = e.backup();
    let restore = [file.to_str().unwrap(), "--replace", "example.org"];
    e.state("fails", "info --format");
    for (what, args) in [
        ("upgrade", &["--yes", "--image", "x/new:2"][..]),
        ("restore", &restore),
    ] {
        e.run(what, args).bad(&["told to fail"]);
        assert!(!e.note().exists() && e.is("7 hello") && e.runs(), "{what}");
        assert!(!e.log().contains("stop c2") && !e.log().contains("compose down"));
        assert_eq!(left_overs(&e.dir()), Vec::<PathBuf>::new());
    }
    e.state("fails", "");
    e.cut("restore", &restore, Cut::Step(4));
    e.state("fails", "info --format");
    e.run("recover", &["--back"])
        .bad(&["info", "Nothing was changed"]);
    e.run("backup", &[]).bad(&["cut off"]);
    e.state("fails", "");
    e.run("recover", &["--back"]).good();
    has_server(&e.dir(), "7 hello");
}

/// What a container says may have a password in it. `run` looks for them.
#[test]
fn recover_shows_no_secrets() {
    let e = Env::new();
    let env = e.read(".env");
    let password = env
        .lines()
        .find_map(|l| l.strip_prefix("POSTGRES_PASSWORD="));
    e.state(
        "says",
        &format!("cannot log in with {}\n", password.unwrap()),
    );
    // The second note is there, and the first new file is not.
    e.cut("upgrade", &["--yes", "--image", "x/new:2"], Cut::Step(3));
    assert!(fs::read_to_string(e.note()).unwrap().contains("changing"));
    e.state("ends", "yes");
    e.run("recover", &["--finish"])
        .bad(&["***", "recover --back"]);
}

/// A half-filled volume must not be taken for a server.
#[test]
fn what_cannot_be_removed_is_said() {
    let e = Env::with(&["--storage", "volumes"]);
    let file = e.backup();
    let kept = e.tmp.path().join("kept.tar");
    fs::copy(&file, &kept).unwrap();
    fs::remove_dir_all(e.dir()).unwrap();
    fs::remove_dir_all(e.fake().join("volumes")).unwrap();
    e.state("stack", "");
    e.cut("restore", &[kept.to_str().unwrap()], Cut::Step(6));
    assert!(e.note().exists());
    fs::create_dir_all(e.fake().join("volumes/harmony_postgres-data")).unwrap();
    e.state("fails", "volume rm harmony_postgres-data");
    e.run("recover", &["--back"])
        .bad(&["harmony_postgres-data", "run the same command again"]);
    e.state("fails", "");
    e.run("recover", &["--back"]).good();
    assert!(!e.fake().join("volumes/harmony_postgres-data").exists());
}

#[test]
fn a_backup_without_the_key_or_the_sign_in_is_none() {
    for (file, says) in [
        ("harmony/server-key.pem", "the server's key"),
        ("pocket-id/pocket-id.db", "Pocket ID's database"),
    ] {
        let e = Env::new();
        fs::remove_file(e.data(file)).unwrap();
        e.run("backup", &[]).bad(&[says]);
        assert_eq!(e.backups(), Vec::<PathBuf>::new());
        fs::write(e.data(file), "").unwrap();
        e.run("backup", &[]).bad(&[says]);
    }
    for (container, setting) in [
        ("c2", "HARMONY_SERVER_KEY_FILE=/keys/a.pem"),
        ("c2", "HARMONY_DATA_DIR=/other"),
        ("c2", "HARMONY_DATABASE_URL=postgres://x@elsewhere/harmony"),
        ("c3", "DB_CONNECTION_STRING=postgres://x"),
    ] {
        let e = Env::new();
        e.state(&format!("variables-{container}"), setting);
        let key = setting.split('=').next().unwrap();
        e.run("backup", &[]).bad(&[key, "none was made"]);
    }
    for host in ["postgres", "harmony-postgres"] {
        let e = Env::new();
        let url = format!("HARMONY_DATABASE_URL=postgres://harmony:x@{host}:5432/harmony");
        e.state("variables-c2", &url);
        e.run("backup", &[]).good();
    }
    let e = Env::new();
    e.state("variables-c2", "HARMONY_CHAT_STORAGE_DIR=/mnt/big");
    e.write("notes.txt", "x");
    let left = "data/postgres.new-2026-01-01T00-00-00Z";
    fs::create_dir(e.dir().join(left)).unwrap();
    let out = e.run("backup", &[]).good();
    out.says(&["NOT in the backup", "/mnt/big", "notes.txt", "rm -rf", left]);
}

#[test]
fn restored_files_keep_their_rights() {
    let e = Env::new();
    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let set = |name: &str, mode| {
        let path = e.dir().join(name);
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    e.write(".env.smtp", "PASSWORD=x");
    e.write("run.yaml", "x");
    set("compose.override.yaml", 0o600);
    set("run.yaml", 0o777);
    let backup = e.backup();
    fs::remove_file(e.fake().join("stack")).unwrap();
    let new = e.tmp.path().join("new");
    restore(&e, &new, &backup, &[]).good();
    assert_eq!(mode(new.join("compose.override.yaml")), 0o600);
    assert_eq!(mode(new.join(".env")), 0o600);
    assert_eq!(mode(new.join("run.yaml")), 0o755);
    assert_eq!(mode(new.join("compose.yaml")), 0o644);
    assert!(new.join(".env.smtp").exists());
}

#[test]
fn an_upgrade_looks_for_everything_before_it_closes_the_server() {
    let new = ["--yes", "--image", "x/new:2"];
    let untouched = |e: &Env| {
        assert!(!e.log().contains("stop c") && e.is("7 hello") && e.runs());
        assert!(!e.read(".env").contains("x/new") && e.backups().is_empty());
    };
    // Room for the way back.
    let e = Env::new();
    e.state("room", "1000000000000 90000000");
    e.run("upgrade", &new).bad(&["way back", "Make room"]);
    untouched(&e);
    // Without a name there is no newer one to look for.
    let e = Env::new();
    e.run("init", &["--yes", "--image", "sha256:one"]).good();
    e.run("upgrade", &["--yes"])
        .bad(&["digest only", "--image"]);
    // The version that runs is gone, because its tag got another image.
    let e = Env::new();
    let two = "x/new:2 sha256:two sha256:22 9\n";
    e.state("runs-gone", "yes");
    e.state("images", &format!("{MAIN} sha256:three - 8\n{two}"));
    e.run("upgrade", &new)
        .bad(&["no way back", "Make a backup"]);
    untouched(&e);
    e.run("backup", &[]).good();
    // Another service's image.
    let e = Env::new();
    e.state("missing", "coturn");
    e.state("fails", "pull -q docker.io/coturn");
    e.run("upgrade", &new)
        .bad(&["coturn", "Nothing was changed"]);
    untouched(&e);
    let backup = e.backup();
    restore(&e, &e.dir(), &backup, &["--replace", "example.org"]).bad(&["coturn", "is as it was"]);
    assert!(!e.log().contains("compose down"));
}

#[test]
fn a_version_that_ends_after_a_while_is_not_opened() {
    let e = Env::new();
    e.state("ends", "yes");
    e.run("upgrade", &["--yes", "--image", "x/new:2"])
        .bad(&["ended again", "old version is running again"]);
    has_server(&e.dir(), "7 hello");
}

/// Harmony is ready before it has set up Pocket ID, and only says in its log that it cannot.
#[test]
fn a_version_that_does_not_fit_pocket_id_is_not_opened() {
    let e = Env::new();
    for says in [
        "identity provider setup failed: Pocket ID answered 404 for /api/admin/users",
        "Pocket ID not ready (it answered 500); retrying in 8s",
    ] {
        e.state("says", says);
        // Nothing says that it is done.
        e.state("silent", "yes");
        e.run("upgrade", &["--yes", "--image", "x/new:2"]).bad(&[
            "Pocket ID",
            says,
            "old version is running again",
        ]);
        has_server(&e.dir(), "7 hello");
    }
    // Another version may use other words.
    e.state("says", "");
    e.run("upgrade", &["--yes", "--image", "x/new:2"]).good();
    // They reach each other, at a port that no proxy knows and that is not published.
    let trial = fs::read_to_string(e.fake().join("trial")).unwrap();
    for line in [
        "HARMONY_LISTEN: \"127.0.0.1:8080\"",
        "HARMONY_POCKET_ID_URL: \"http://pocket-id:14711\"",
        "PORT: \"14711\"",
    ] {
        assert!(trial.contains(line), "{trial}");
    }
}

/// A copy of the data of a Pocket ID that runs, or was killed.
#[test]
fn a_restore_waits_for_the_lock_of_pocket_id() {
    let e = Env::new();
    let backup = e.backup();
    e.state("locked", "yes");
    restore(&e, &e.dir(), &backup, &["--replace", "example.org"])
        .good()
        .says(&["Waiting for Pocket ID", "two minutes"]);
    has_server(&e.dir(), "7 hello");
}

#[test]
fn a_proxy_elsewhere_needs_its_firewall_before_a_restored_server_starts() {
    let remote = |listen: &str| {
        Env::with(&[
            "--proxy",
            "remote",
            "--proxy-software",
            "nginx",
            "--trusted-proxies",
            "192.0.2.9",
            "--listen",
            listen,
        ])
    };
    // An address of this machine.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let e = remote(&socket.local_addr().unwrap().ip().to_string());
    let backup = e.backup();
    // Here the same rules are in place already.
    let over = ["--replace", "example.org"];
    restore(&e, &e.dir(), &backup, &over).good();
    fs::remove_file(e.fake().join("stack")).unwrap();
    let new = e.tmp.path().join("new");
    restore(&e, &new, &backup, &["--up"]).bad(&["iptables", "--firewall-ready"]);
    assert!(!new.exists());
    restore(&e, &new, &backup, &["--up", "--firewall-ready"]).good();
    fs::remove_file(e.fake().join("stack")).unwrap();
    let other = e.tmp.path().join("other");
    restore(&e, &other, &backup, &[]).good().says(&["iptables"]);

    let e = remote("203.0.113.77");
    let backup = e.backup();
    fs::remove_file(e.fake().join("stack")).unwrap();
    restore(&e, &new.join("x"), &backup, &["--up", "--firewall-ready"]).bad(&[
        "203.0.113.77",
        "--listen",
        "Nothing was changed",
    ]);
}

/// `| head`, or a log program that ended.
#[test]
fn a_closed_output_stops_nothing() {
    let e = Env::new();
    let mut c = e.command("upgrade", &e.dir(), &["--yes", "--image", "x/new:2"]);
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop((child.stdout.take(), child.stderr.take()));
    assert!(child.wait().unwrap().success());
    has_server(&e.dir(), "9 hello");
}

fn restore(e: &Env, dir: &Path, backup: &Path, args: &[&str]) -> Out {
    e.run_in(
        "restore",
        dir,
        &[&[backup.to_str().unwrap()], args].concat(),
    )
}

#[track_caller]
fn has_server(dir: &Path, db: &str) {
    for (file, text) in [
        ("data/postgres/db", db),
        ("data/harmony/server-key.pem", "the key"),
        ("data/pocket-id/pocket-id.db", "SQLite passkeys"),
        ("data/pocket-id/pocket-id.db-wal", "newest passkey"),
        ("compose.override.yaml", "# mine\n"),
    ] {
        let there = fs::read_to_string(dir.join(file));
        assert_eq!(
            there.unwrap_or_else(|e| panic!("{file}: {e}")),
            text,
            "{file}"
        );
    }
}

fn left_overs(dir: &Path) -> Vec<PathBuf> {
    let mut all = files(dir);
    all.extend(files(&dir.join("data")));
    all.retain(|p| {
        let p = p.to_string_lossy();
        p.contains(".new-") || p.contains(".harmony-restore") || p.contains("before-")
    });
    all
}

#[test]
fn restores_into_another_folder() {
    let e = Env::new();
    fs::write(
        e.dir().join(".env"),
        e.read(".env") + "STACK_DIR=/old/place\n",
    )
    .unwrap();
    let backup = e.backup();
    fs::remove_file(e.fake().join("stack")).unwrap();
    let new = e.tmp.path().join("another name/here");
    let out = restore(&e, &new, &backup, &[]).good();
    out.says(&["To start it", "compose up -d", "--public-ips", "STACK_DIR"]);
    has_server(&new, "7 hello");
    let env = fs::read_to_string(new.join(".env")).unwrap();
    assert!(
        env.contains(&format!("STACK_DIR={}\n", new.display())),
        "{env}"
    );
    assert_eq!(
        fs::metadata(new.join(".env")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // The very image of the backup, though its tag moves.
    assert!(
        env.contains(&format!("HARMONY_IMAGE={MAIN}@sha256:1111111111111111111111111111111111111111111111111111111111111111\n")),
        "{env}"
    );
    assert!(new.join("data/caddy").is_dir());
    assert_eq!(left_overs(&new), Vec::<PathBuf>::new());
    // For `init` it is a folder that nobody edited.
    let mut init = e.command("init", &new, &["--yes", "--sfu-port", "7999"]);
    let out = init.output().unwrap();
    assert!(
        out.status.success() && !new.join(".env.new").exists(),
        "{out:?}"
    );
    // With --up it is started.
    let third = e.tmp.path().join("third");
    restore(&e, &third, &backup, &["--up"])
        .good()
        .says(&["is running"]);
}

#[test]
fn restoring_over_a_server_moves_it_aside() {
    let e = Env::new();
    let backup = e.backup();
    e.write("data/postgres/db", "7 later");
    e.write("compose.override.yaml", "# changed\n");
    restore(&e, &e.dir(), &backup, &[]).bad(&["example.org", "--replace"]);
    restore(&e, &e.dir(), &backup, &["--replace", "yes"]).bad(&["Nothing was changed"]);
    assert_eq!(e.read("data/postgres/db"), "7 later");
    let out = restore(&e, &e.dir(), &backup, &["--replace", "example.org"]).good();
    out.says(&["rm -rf", "HOW-TO-GO-BACK.txt", "is running"]);
    has_server(&e.dir(), "7 hello");
    let aside = left_overs(&e.dir());
    let text = |start: &str, file: &str| {
        let dir = aside
            .iter()
            .find(|p| p.to_string_lossy().contains(start))
            .unwrap();
        fs::read_to_string(dir.join(file)).unwrap()
    };
    assert_eq!(aside.len(), 4, "{aside:?}");
    assert_eq!(text("postgres.before-", "db"), "7 later");
    assert_eq!(
        text("before-restore-", "compose.override.yaml"),
        "# changed\n"
    );
}

#[test]
fn a_restore_that_fails_changes_nothing() {
    for (call, says) in [
        ("pg_restore -U", "failed"),
        ("-xf", "failed"),
        ("APP_URL", "failed"),
        ("down", "failed"),
    ] {
        let e = Env::new();
        let backup = e.backup();
        e.write("data/postgres/db", "7 later");
        let env = e.read(".env");
        e.state("fails", call);
        let out = restore(&e, &e.dir(), &backup, &["--replace", "example.org"]);
        if call == "down" {
            // Then the containers are removed one by one.
            out.good();
            continue;
        }
        out.bad(&[says, "is as it was"]);
        assert_eq!(e.read("data/postgres/db"), "7 later", "{call}");
        assert_eq!(e.read(".env"), env);
        assert_eq!(left_overs(&e.dir()), Vec::<PathBuf>::new(), "{call}");
        assert!(e.fake().join("stack").exists(), "{call} stopped the server");
    }
    // In the middle of the exchange.
    let e = Env::new();
    let backup = e.backup();
    e.write("data/postgres/db", "7 later");
    let key = e.dir().join("data/harmony");
    let elsewhere = e.tmp.path().join("ro/harmony");
    fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    fs::rename(&key, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &key).unwrap();
    e.state("removes-stage", elsewhere.to_str().unwrap());
    restore(&e, &e.dir(), &backup, &["--replace", "example.org"]).bad(&["is as it was"]);
    has_server_with(&e, "7 later");
    assert_eq!(left_overs(&e.dir()), Vec::<PathBuf>::new());
    assert!(e.fake().join("stack").exists(), "not started again");
}

#[track_caller]
fn has_server_with(e: &Env, db: &str) {
    has_server(&e.dir(), db);
}

#[test]
fn broken_and_newer_backups_are_refused() {
    let e = Env::new();
    let backup = e.backup();
    let good = fs::read(&backup).unwrap();
    let new = e.tmp.path().join("new");
    let bad = e.tmp.path().join("bad.tar");
    let mut changed = good.clone();
    let at = changed.windows(8).position(|w| w == b"PGDMP 7 ").unwrap();
    changed[at + 8] ^= 1;
    for (bytes, says) in [
        (&good[..good.len() / 2], "not a complete backup"),
        (&good[..0], "not a complete backup"),
        (&changed[..], "database.dump is damaged"),
        (b"hello", "not a complete backup"),
    ] {
        fs::write(&bad, bytes).unwrap();
        restore(&e, &new, &bad, &[]).bad(&[says]);
        assert!(!new.exists());
    }
    fs::remove_file(e.fake().join("stack")).unwrap();
    // The image that is here knows less than the backup's database.
    e.state(
        "images",
        "x/old:1 sha256:old sha256:d0 5\nx/new:2 sha256:two sha256:2222222222222222222222222222222222222222222222222222222222222222 9\n",
    );
    restore(&e, &new, &backup, &["--image", "x/old:1"]).bad(&["newer version", "--image"]);
    assert_eq!(files(&new), Vec::<PathBuf>::new());
    restore(&e, &new, &backup, &["--image", "x/new:2"]).good();
    has_server(&new, "9 hello");
    // A folder with something else in it.
    let other = e.tmp.path().join("other");
    fs::create_dir_all(other.join("config")).unwrap();
    restore(&e, &other, &backup, &[]).bad(&["config", "--dir"]);
    // An image that needs a login.
    e.state("images", "");
    e.state(
        "private",
        &format!("{MAIN}@sha256:1111111111111111111111111111111111111111111111111111111111111111"),
    );
    let third = e.tmp.path().join("third");
    restore(&e, &third, &backup, &[]).bad(&["login ghcr.io"]);
}

const PINNED: &str = "ghcr.io/harmony-federated-chat/harmony-server:main@sha256:";

#[test]
fn an_upgrade_pins_the_new_version() {
    let e = Env::new();
    let one = "1".repeat(64);
    let three = "3".repeat(64);
    // The same version: only its digest is noted, and nothing is stopped.
    e.run("upgrade", &["--yes"])
        .good()
        .says(&["nothing to upgrade", &one]);
    assert!(
        e.read(".env")
            .contains(&format!("HARMONY_IMAGE={PINNED}{one}\n"))
    );
    assert!(e.backups().is_empty() && !e.log().contains("stop c"));
    // The tag has a new one.
    e.state("newer", &format!("{MAIN} sha256:three sha256:{three} 8\n"));
    e.run("upgrade", &[]).bad(&["--yes", &one, &three]);
    assert_eq!(e.read("data/postgres/db"), "7 hello");
    let out = e.run("upgrade", &["--yes"]).good();
    out.says(&["The new version is running", "harmony-backup-"]);
    has_server(&e.dir(), "8 hello");
    for file in [".env", "harmony-deploy.toml"] {
        assert!(e.read(file).contains(&format!("{PINNED}{three}")), "{file}");
    }
    assert_eq!(e.backups().len(), 1);
    assert!(!e.dir().join(".harmony-deploy-trial.yaml").exists());
    // `init` with the tag keeps the version.
    let out = e.run("init", &["--yes", "--image", MAIN]).good();
    assert!(out.text.contains("Nothing to change"), "{}", out.text);
}

#[test]
fn a_version_that_does_not_come_up_is_taken_back() {
    let e = Env::new();
    e.state(
        "images",
        &format!(
            "{MAIN} sha256:one sha256:{} 7\nx/broken:3 sha256:three - broken\nx/old:1 sha256:old - 5\n",
            "1".repeat(64)
        ),
    );
    e.state("fails", "-q x/");
    let out = e.run("upgrade", &["--yes", "--image", "x/broken:3"]);
    out.bad(&["old version is running again", "rm -rf", "main@sha256:1"]);
    has_server(&e.dir(), "7 hello");
    assert!(e.read(".env").contains(&format!("HARMONY_IMAGE={PINNED}1")));
    assert!(e.fake().join("stack").exists());
    e.run("upgrade", &["--yes", "--image", "x/old:1"])
        .bad(&["old version is running again"]);
    has_server(&e.dir(), "7 hello");
}

#[test]
fn an_upgrade_that_cannot_begin_leaves_the_server_open() {
    let e = Env::new();
    e.state("fails", "pg_dump");
    let new = ["--yes", "--image", "x/new:2"];
    e.run("upgrade", &new).bad(&["not begun", "runs as before"]);
    assert!(e.log().contains("start c2 c3"));
    assert!(!e.read(".env").contains("x/new"));
    e.state("fails", "");
    e.state("private", "x/new:3");
    e.run("upgrade", &["--yes", "--image", "x/new:3"])
        .bad(&["login docker.io", "Nothing was changed"]);
    e.state("stopped", "harmony");
    e.run("upgrade", &new)
        .bad(&["not running", "compose up -d"]);
    e.state("stopped", "");
    let env = e.read(".env").replace("TURN_PORT=3478", "TURN_PORT=3479");
    e.write(".env", &env);
    e.run("upgrade", &new).bad(&["You edited .env", "init"]);
}

/// Once people may have used the new version, only they decide what is lost.
#[test]
fn an_open_server_is_not_taken_back() {
    let e = Env::new();
    e.state("fails-open", "yes");
    let out = e.run("upgrade", &["--yes", "--image", "x/new:2"]);
    out.bad(&["nothing was put back", "recover --finish", "recover --back"]);
    assert_eq!(e.read("data/postgres/db"), "9 hello");
}

#[test]
fn a_full_reset_moves_everything_aside() {
    let e = Env::new();
    e.run("reset", &[])
        .bad(&["accounts", "messages", "keys", "--confirm example.org"]);
    e.run("reset", &["--confirm", "yes"])
        .bad(&["Nothing was changed"]);
    assert_eq!(e.read("data/postgres/db"), "7 hello");
    let out = e.run("reset", &["--confirm", "example.org"]).good();
    out.says(&["before-reset-", "The backup is", "HOW-TO-GO-BACK.txt"]);
    assert!(e.log().contains("down"), "{}", e.log());
    assert_eq!(e.backups().len(), 1);
    let names: Vec<_> = fs::read_dir(e.dir())
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    let aside = names
        .iter()
        .find(|n| n.starts_with("before-reset-"))
        .unwrap();
    // The old data is there, and can be read.
    for (file, text) in [
        ("data/postgres/db", "7 hello"),
        ("data/harmony/server-key.pem", "the key"),
        ("compose.override.yaml", "# mine\n"),
    ] {
        assert_eq!(e.read(&format!("{aside}/{file}")), text);
    }
    let old = e.read(&format!("{aside}/.env"));
    // The folder is free for another server now, with other secrets.
    e.run(
        "init",
        &[
            "--yes",
            "--domain",
            "other.example.org",
            "--admin-email",
            "a@example.org",
            "--public-ips",
            "203.0.113.10",
        ],
    )
    .good();
    assert_ne!(old, e.read(".env"));
    assert!(!e.dir().join("reset-not-finished.txt").exists());
    let state = fs::read_to_string(e.tmp.path().join("state/harmony-deploy/wizard.toml")).unwrap();
    assert!(state.contains("domain = \"example.org\""), "{state}");
}

#[test]
fn a_reset_without_a_running_server_needs_no_backup() {
    let e = Env::new();
    e.state("stack", "");
    e.run("reset", &["--confirm", "example.org"])
        .bad(&["was not reset"]);
    assert_eq!(e.read("data/postgres/db"), "7 hello");
    e.run("reset", &["--confirm", "example.org", "--no-backup"])
        .good();
}

/// The token of `harmony-deploy dns` goes with the old server: it is named, and can be deleted.
#[test]
fn a_reset_names_the_token_and_asks_about_it() {
    let e = Env::new();
    e.write("cloudflare-token", "the-token");
    let out = e.run("reset", &["--confirm", "example.org", "--no-backup"]);
    let out = out.good().says(&["cloudflare-token", "Cloudflare"]);
    let kept = aside(&e).join("cloudflare-token");
    assert!(kept.exists(), "{}", out.text);
    let how = fs::read_to_string(aside(&e).join("HOW-TO-GO-BACK.txt")).unwrap();
    assert!(how.contains("cloudflare-token"), "{how}");

    for (answer, stays) in [(r"type \r", true), (r"type y\r", false)] {
        let e = Env::new();
        e.write("cloudflare-token", "the-token");
        let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
        let steps = [
            "read Type example.org to go on:",
            r"type example.org\r",
            "read Delete it now? [y/N]",
            answer,
            "end",
        ];
        let out = Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/terminal.py"))
            .arg(steps.join("\n"))
            .arg(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["reset", "--no-backup", "--engine", engine, "--dir"])
            .arg(e.dir())
            .env("FAKE", e.fake())
            .env("XDG_STATE_HOME", e.tmp.path().join("state"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(said.contains("ended 0"), "{said}");
        assert_eq!(aside(&e).join("cloudflare-token").exists(), stays, "{said}");
    }
}

/// A program that answers like this, in a folder for `PATH`.
fn program(at: &Path, name: &str, script: &str) {
    fs::create_dir_all(at).unwrap();
    let file = at.join(name);
    fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
}

/// "No volumes" needs an answer from everybody who could have them.
#[test]
fn volumes_of_another_engine_count() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("harmony");
    let init = |domain: &str, engines: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.args(["init", "--yes", "--storage", "volumes", "--domain", domain])
            .args([
                "--admin-email",
                "a@example.org",
                "--public-ips",
                "203.0.113.10",
            ])
            .arg("--dir")
            .arg(&dir)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", tmp.path().join(engines).display()),
            );
        c.output().unwrap()
    };
    let refused = |out: std::process::Output| {
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success() && text.contains("This server is"),
            "{text}"
        );
    };
    let has = "[ \"$1\" = volume ] && echo harmony_postgres-data; true";
    for (folder, docker, podman) in [
        ("both", "true", "true"),
        ("podman-has-it", "true", has),
        ("podman-is-silent", "true", "exit 1"),
        // Another stack's, whose name begins the same way.
        (
            "another-stack",
            "true",
            "[ \"$1\" = volume ] && echo harmony_test_postgres-data; true",
        ),
    ] {
        program(&tmp.path().join(folder), "docker", docker);
        program(&tmp.path().join(folder), "podman", podman);
    }
    assert!(init("one.example.org", "both").status.success());
    refused(init("two.example.org", "podman-has-it"));
    refused(init("two.example.org", "podman-is-silent"));
    let out = init("two.example.org", "another-stack");
    assert!(out.status.success(), "{out:?}");
    assert!(init("one.example.org", "both").status.success());
    let out = init("two.example.org", "both");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The mark of a start is enough.
    harmony_deploy::ops::mark_started(&dir).unwrap();
    refused(init("one.example.org", "both"));
}

/// Starts it like the wizard, with an engine called podman.
fn start_with_podman(e: &Env) -> start::Started {
    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
    let bin = e.tmp.path().join("bin");
    let script = format!("FAKE={} exec {engine} \"$@\"", e.fake().display());
    program(&bin, "podman", &script);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let podman = bin.join("podman");
    let cx = Context {
        engine: podman.to_str(),
        cancel: &cancel,
        progress: &|_| {},
        patience: std::time::Duration::from_secs(5),
    };
    let answers = saved_answers(&e.dir()).unwrap().unwrap();
    let plan = plan(&e.dir(), &answers, Allow::default()).unwrap();
    assert!(!plan.has_changes());
    start::up(&cx, &plan).unwrap()
}

const LINK: &str = "https://auth.example.org/lc/abc";

#[test]
fn a_start_replaces_containers_that_are_older_than_the_files() {
    let e = Env::new();
    e.state("says", &format!("ADMIN SETUP: open {LINK} once\n"));
    e.state("created", "1000");
    let started = start_with_podman(&e);
    assert!(e.log().contains("compose down"), "{}", e.log());
    assert_eq!(
        (started.link.as_deref(), started.is_old),
        (Some(LINK), false)
    );
    // Up to date now: it stays, and its link is an old one.
    fs::remove_file(e.fake().join("log")).unwrap();
    e.state("created", "99999999999");
    let started = start_with_podman(&e);
    assert!(!e.log().contains("compose down"), "{}", e.log());
    assert_eq!(
        (started.link.as_deref(), started.is_old),
        (Some(LINK), true)
    );
}

#[test]
fn a_link_that_nobody_used_is_not_lost_with_its_container() {
    let e = Env::new();
    e.state("harmony-says", &format!("ADMIN SETUP: open {LINK} once\n"));
    e.state("created", "1000");
    let started = start_with_podman(&e);
    assert!(e.log().contains("compose down"), "{}", e.log());
    assert_eq!(
        (started.link.as_deref(), started.is_old),
        (Some(LINK), true)
    );
}

/// Runs the commands in a text: the lines that are set in and are not in brackets.
fn run_commands(e: &Env, text: &str) {
    let lines = text.lines().filter_map(|l| l.strip_prefix("  "));
    let lines = lines.map(str::trim).filter(|l| !l.starts_with('('));
    let commands: Vec<_> = lines.filter(|l| !l.starts_with("folder named")).collect();
    let out = Command::new("sh")
        .args(["-c", &commands.join("\n")])
        .env("FAKE", e.fake())
        .current_dir(e.tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{commands:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn aside(e: &Env) -> PathBuf {
    let mut all = files_and_folders(&e.dir()).into_iter();
    let is_aside = |p: &PathBuf| p.to_string_lossy().contains("before-reset-");
    all.find(is_aside).unwrap()
}

fn files_and_folders(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect()
}

const NEW: [&str; 7] = [
    "--yes",
    "--domain",
    "other.example.org",
    "--admin-email",
    "a@example.org",
    "--public-ips",
    "203.0.113.10",
];

#[test]
fn the_way_back_keeps_both_servers() {
    let e = Env::new();
    e.write(".mine", "a hidden file");
    let old = e.read(".env");
    e.run("reset", &["--confirm", "example.org", "--no-backup"])
        .good();
    e.run("init", &NEW).good();
    e.write("data/postgres/db", "7 new");
    // A run on the new server that was cut off.
    let note = ".harmony-deploy-unfinished";
    e.write(note, "of the new server");
    e.write(".harmony-deploy-trial.yaml", "of the new server");
    let new = e.read(".env");
    let text = fs::read_to_string(aside(&e).join("HOW-TO-GO-BACK.txt")).unwrap();
    run_commands(&e, &text);
    assert_eq!(
        (e.read(".env"), e.read("data/postgres/db")),
        (old, "7 hello".into())
    );
    assert_eq!(e.read(".mine"), "a hidden file");
    for left in [note, ".harmony-deploy-trial.yaml"] {
        assert!(!e.dir().join(left).exists(), "{left}");
    }
    assert_eq!(files_and_folders(&aside(&e)), Vec::<PathBuf>::new());
    let mut all = files_and_folders(&e.dir()).into_iter();
    let kept = all
        .find(|p| p.to_string_lossy().contains("before-return-"))
        .unwrap();
    assert_eq!(fs::read_to_string(kept.join(".env")).unwrap(), new);
    assert_eq!(
        fs::read_to_string(kept.join("data/postgres/db")).unwrap(),
        "7 new"
    );
}

#[test]
fn a_reset_waits_for_an_unfinished_upgrade() {
    let e = Env::new();
    e.state("fails-open", "yes");
    e.run("upgrade", &["--yes", "--image", "x/new:2"])
        .bad(&["recover --finish"]);
    for more in [&[] as &[&str], &["--no-backup"]] {
        let args = [&["--confirm", "example.org"], more].concat();
        e.run("reset", &args)
            .bad(&["recover --finish", "recover --back"]);
    }
    assert!(e.note().exists());
    assert_eq!(e.read("data/postgres/db"), "9 hello");
}

#[test]
fn nothing_else_is_done_while_a_reset_is_unfinished() {
    let e = Env::new();
    let file = e.backup();
    e.write("reset-not-finished.txt", "A full reset was interrupted.\n");
    let file = file.to_str().unwrap();
    for (what, args) in [
        ("backup", &[] as &[&str]),
        ("upgrade", &["--yes", "--image", "x/new:2"]),
        ("restore", &[file, "--replace", "example.org"]),
        ("recover", &[]),
        ("recover", &["--finish"]),
        ("reset", &["--confirm", "example.org", "--no-backup"]),
        ("init", &["--yes"]),
    ] {
        e.run(what, args).bad(&["A full reset was interrupted."]);
    }
    assert_eq!(e.read("data/postgres/db"), "7 hello");
    assert_eq!(e.backups().len(), 1);
}

#[test]
fn a_full_reset_never_deletes_a_backup() {
    let e = Env::new();
    let made = e.backup();
    // Under another name: the reset makes its own, maybe in the same second.
    let old = made.with_file_name("kept.tar");
    fs::rename(made, &old).unwrap();
    let was = fs::read(&old).unwrap();
    e.run("reset", &["--confirm", "example.org"]).good();
    assert_eq!(e.backups().len(), 2);
    assert_eq!(fs::read(&old).unwrap(), was);

    let e = Env::new();
    let old = e.backup();
    e.run("reset", &["--confirm", "example.org", "--no-backup"])
        .good();
    assert_eq!(e.backups(), [old]);
}

/// The wizard's start, after its screen has been open for a while.
fn try_start(e: &Env) -> Result<start::Started, String> {
    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
    let bin = e.tmp.path().join("bin");
    let script = format!("FAKE={} exec {engine} \"$@\"", e.fake().display());
    program(&bin, "podman", &script);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let podman = bin.join("podman");
    let cx = Context {
        engine: podman.to_str(),
        cancel: &cancel,
        progress: &|_| {},
        patience: std::time::Duration::from_secs(5),
    };
    let answers = saved_answers(&e.dir()).unwrap().unwrap();
    let plan = plan(&e.dir(), &answers, Allow::default()).unwrap();
    start::up(&cx, &plan).map_err(|e| e.0)
}

#[test]
fn the_wizard_does_not_start_a_server_that_another_run_works_on() {
    let e = Env::new();
    let other = fs::File::open(e.dir()).unwrap();
    other.try_lock().unwrap();
    e.state("log", "");
    let said = try_start(&e).err().unwrap();
    assert!(said.contains("Another harmony-deploy"), "{said}");
    assert!(!e.log().contains("compose up"), "{}", e.log());
}

#[test]
fn a_restored_or_upgraded_server_with_volumes_is_marked_as_started() {
    let e = Env::with(&["--storage", "volumes"]);
    let file = e.backup();
    let mark = e.dir().join("started.txt");
    let _ = fs::remove_file(&mark);
    e.run("upgrade", &["--yes", "--image", "x/new:2"]).good();
    assert!(mark.exists());
    fs::remove_file(&mark).unwrap();
    restore(&e, &e.dir(), &file, &["--replace", "example.org"]).good();
    assert!(mark.exists());
}

// Two engines on one machine, and only one of them runs the server.

/// What an engine that this user may not use answers.
const DENIED: &str = "permission denied while trying to connect to the engine";

fn refuses() -> String {
    format!("echo '{DENIED}' >&2; exit 1")
}

/// An engine whose state is in `fake`.
fn stand_in(fake: &Path) -> String {
    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
    format!("FAKE={} exec {engine} \"$@\"", fake.display())
}

impl Env {
    /// The state of an engine that has nothing of this server.
    fn other(&self) -> PathBuf {
        let other = self.tmp.path().join("other");
        fs::create_dir_all(&other).unwrap();
        other
    }
    /// A `PATH` with a docker and a podman that answer like this.
    fn engines(&self, docker: &str, podman: &str) -> String {
        let bin = self.tmp.path().join("bin");
        program(&bin, "docker", docker);
        program(&bin, "podman", podman);
        format!("{}:/usr/bin:/bin", bin.display())
    }
    /// Runs it without `--engine`.
    fn found(&self, path: &str, what: &str, args: &[&str]) -> Out {
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.arg(what).arg("--dir").arg(self.dir()).args(args);
        c.env("XDG_STATE_HOME", self.tmp.path().join("state"));
        c.env("PATH", path).stdin(Stdio::null());
        self.shown(c, what)
    }
    /// What the engine with nothing was asked to do, apart from questions.
    fn done_by_other(&self) -> Vec<String> {
        let log = fs::read_to_string(self.other().join("log")).unwrap_or_default();
        let acts = |l: &&str| {
            let mut words = l.split(' ');
            let first = words.next().unwrap_or_default();
            ["compose", "run", "start", "stop", "rm", "exec", "pull"].contains(&first)
                && !l.starts_with("compose version")
        };
        log.lines().filter(acts).map(str::to_owned).collect()
    }
}

/// Each of them, with docker refusing and podman empty, and the other way round.
fn refused_and_nothing_moved(what: &str, args: &[&str]) {
    for denied in ["docker", "podman"] {
        let e = Env::new();
        let file = e.backup();
        let empty = stand_in(&e.other());
        let path = if denied == "docker" {
            e.engines(&refuses(), &empty)
        } else {
            e.engines(&empty, &refuses())
        };
        let before = files_and_folders(&e.dir());
        e.state("log", "");
        let file = file.to_str().unwrap().to_owned();
        let args: Vec<_> = args
            .iter()
            .map(|a| if *a == "FILE" { &*file } else { *a })
            .collect();
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.arg(what);
        if what == "restore" {
            c.arg(&file).args(&args[1..]).arg("--dir").arg(e.dir());
        } else {
            c.arg("--dir").arg(e.dir()).args(&args);
        }
        c.env("XDG_STATE_HOME", e.tmp.path().join("state"));
        c.env("PATH", &path).stdin(Stdio::null());
        e.shown(c, what).bad(&[DENIED, "--engine"]);
        assert_eq!(files_and_folders(&e.dir()), before, "{what} {denied}");
        assert!(e.is("7 hello"), "{what} {denied}");
        assert_eq!(e.done_by_other(), Vec::<String>::new(), "{what} {denied}");
    }
}

#[test]
fn a_restore_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("restore", &["FILE", "--replace", "example.org", "--up"]);
}

#[test]
fn a_reset_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("reset", &["--confirm", "example.org"]);
}

#[test]
fn a_reset_without_a_backup_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("reset", &["--confirm", "example.org", "--no-backup"]);
}

#[test]
fn an_upgrade_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("upgrade", &["--yes", "--image", "x/new:2"]);
}

#[test]
fn a_backup_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("backup", &[]);
}

#[test]
fn init_up_stops_when_an_engine_refuses() {
    refused_and_nothing_moved("init", &["--yes", "--up"]);
}

#[test]
fn doctor_reports_the_engine_that_refuses() {
    let e = Env::new();
    let path = e.engines(&refuses(), &stand_in(&e.other()));
    let out = e.found(&path, "doctor", &["--resolve", "example.org=203.0.113.10"]);
    let out = out.says(&[
        "docker with compose cannot be used",
        DENIED,
        "cannot be seen",
    ]);
    // The empty one is never named, so no command starts a server there.
    assert!(!out.text.contains("podman"), "{}", out.text);
}

#[test]
fn doctor_reports_the_engine_that_is_too_slow() {
    let e = Env::new();
    let path = e.engines("exec sleep 20", &stand_in(&e.other()));
    let out = e.found(&path, "doctor", &["--resolve", "example.org=203.0.113.10"]);
    let out = out.says(&["docker with compose cannot be used", "did not end in time"]);
    assert!(!out.text.contains("podman"), "{}", out.text);
}

#[test]
fn the_engine_that_has_the_stack_is_taken_while_another_refuses() {
    let e = Env::new();
    let path = e.engines(&refuses(), &stand_in(&e.fake()));
    e.found(&path, "backup", &[]).good();
    // And it is in the commands that are printed, because there are two.
    let said = e.found(&path, "init", &["--yes", "--up"]).good();
    assert!(e.runs(), "{}", said.text);
}

#[test]
fn a_new_folder_takes_the_engine_that_answers() {
    let e = Env::new();
    let dir = e.tmp.path().join("new");
    let path = e.engines(&refuses(), &stand_in(&e.other()));
    fs::copy(e.fake().join("images"), e.other().join("images")).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
    c.args(["init", "--yes", "--up", "--domain", "new.example.org"])
        .args([
            "--admin-email",
            "a@example.org",
            "--public-ips",
            "203.0.113.10",
        ])
        .args(["--project", "other", "--image", "x/new:2", "--dir"])
        .arg(&dir);
    c.env("XDG_STATE_HOME", e.tmp.path().join("state"));
    c.env("PATH", &path).stdin(Stdio::null());
    e.shown(c, "init").good();
    let log = fs::read_to_string(e.other().join("log")).unwrap();
    assert!(log.contains("compose up"), "{log}");
}

/// The wizard's start looks for the engines in `PATH`, which only a program of its own can
/// have to itself: this test runs itself again.
#[test]
fn the_wizards_start_stops_when_an_engine_refuses() {
    if let Some(dir) = std::env::var_os("START_IN") {
        let dir = PathBuf::from(dir);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let cx = Context {
            engine: None,
            cancel: &cancel,
            progress: &|_| {},
            patience: std::time::Duration::from_secs(5),
        };
        let answers = saved_answers(&dir).unwrap().unwrap();
        let plan = plan(&dir, &answers, Allow::default()).unwrap();
        let said = start::up(&cx, &plan).err().unwrap().0;
        assert!(said.contains(DENIED) && said.contains("--engine"), "{said}");
        return;
    }
    for denied in ["docker", "podman"] {
        let e = Env::new();
        let empty = stand_in(&e.other());
        let path = if denied == "docker" {
            e.engines(&refuses(), &empty)
        } else {
            e.engines(&empty, &refuses())
        };
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_wizards_start_stops_when_an_engine_refuses"])
            .env("START_IN", e.dir())
            .env("PATH", path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        assert_eq!(e.done_by_other(), Vec::<String>::new(), "{denied}");
        assert!(e.is("7 hello"));
    }
}

/// A new folder is planned with the engine that answers; its files must not stop the start.
#[test]
fn the_wizards_first_start_keeps_the_engine_of_its_plan() {
    if let Some(dir) = std::env::var_os("FIRST_START_IN") {
        let dir = PathBuf::from(dir);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let cx = Context {
            engine: None,
            cancel: &cancel,
            progress: &|_| {},
            patience: std::time::Duration::from_secs(5),
        };
        let mut answers = Answers {
            domain: "new.example.org".into(),
            admin_email: "a@example.org".into(),
            project: "other".into(),
            image: "x/new:2".into(),
            ..Answers::default()
        };
        answers.voice.public_ips = vec!["203.0.113.10".into()];
        let ready = work::prepare(&cx, &dir, answers).unwrap();
        work::write(&ready).unwrap();
        start::up(&ready.chosen(&cx).context(cx), &ready.plan).unwrap();
        return;
    }
    let e = Env::new();
    let dir = e.tmp.path().join("new");
    let path = e.engines(&refuses(), &stand_in(&e.other()));
    fs::copy(e.fake().join("images"), e.other().join("images")).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_wizards_first_start_keeps_the_engine_of_its_plan",
        ])
        .env("FIRST_START_IN", &dir)
        .env("PATH", path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

/// A restore over the server, cut at each step in the folder: `look` sees what is left.
fn after_each_cut_of_a_restore(mut look: impl FnMut(&Env, &Unfinished)) {
    for n in 1..200 {
        let e = Env::new();
        let file = e.backup();
        let args = [file.to_str().unwrap(), "--replace", "example.org", "--up"];
        let out = e.cut("restore", &args, Cut::Step(n));
        if out.ok {
            assert!(n > 5, "{n}");
            return;
        }
        if let Some(u) = Unfinished::find(&e.dir()).unwrap() {
            look(&e, &u);
        }
    }
    panic!("it never ended");
}

#[test]
fn the_wizard_says_first_that_a_run_was_cut_off() {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut seen = 0;
    after_each_cut_of_a_restore(|e, u| {
        if u.only_start() {
            return;
        }
        seen += 1;
        let answers = saved_answers(&e.dir()).ok().flatten().unwrap_or_default();
        let memory = Memory::at(&e.tmp.path().join("state/wizard.toml"));
        let dir = Some((e.dir(), From::Default));
        let opened = Wizard::new(dir, Path::new("/"), Vec::new(), memory);
        let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
        let cx = Context {
            engine: Some(engine),
            cancel: &cancel,
            progress: &|_| {},
            patience: std::time::Duration::from_secs(5),
        };
        let prepared = work::prepare(&cx, &e.dir(), answers);
        for said in [opened.err(), prepared.err()] {
            let said = said.expect("nothing said").0;
            assert!(said.contains("harmony-deploy recover"), "{said}");
        }
    });
    assert!(seen > 3, "{seen}");
}

#[test]
fn the_start_gives_back_where_the_old_messages_lie() {
    let mut last = None;
    after_each_cut_of_a_restore(|e, u| {
        if u.only_start() {
            last = Some(try_start(e).unwrap().left);
        }
    });
    let left = last.expect("never only the start").expect("no word");
    assert!(left.contains(".before-"), "{left}");
}

/// podman has the stack, and docker, the first of the two, has nothing.
#[test]
fn a_failed_upgrade_goes_back_with_the_engine_it_used() {
    let e = Env::new();
    let other = stand_in(&e.other());
    let path = e.engines(&other, &stand_in(&e.fake()));
    fs::copy(e.fake().join("images"), e.other().join("images")).unwrap();
    e.state("fails-once", "up -d");
    e.found(&path, "upgrade", &["--yes", "--image", "x/new:2"])
        .bad(&["The old version is running again"]);
    assert!(e.runs() && e.is("7 hello"));
    assert_eq!(e.done_by_other(), Vec::<String>::new());
}

#[test]
fn a_reset_names_its_own_volumes_and_no_other_stacks() {
    let e = Env::with(&["--storage", "volumes"]);
    let others = "harmony_test_postgres-data harmony_test_harmony-data";
    let copy = "harmony_postgres-data-before-1";
    e.state("more-volumes", &format!("{others} {copy}"));
    let out = e
        .run("reset", &["--confirm", "example.org", "--no-backup"])
        .good();
    let how = fs::read_to_string(aside(&e).join("HOW-TO-GO-BACK.txt")).unwrap();
    for text in [&out.text, &how] {
        assert!(!text.contains("harmony_test"), "{text}");
        for volume in ["harmony_postgres-data", "harmony_pocket-id-data", copy] {
            assert!(text.contains(volume), "no {volume} in:\n{text}");
        }
    }
    assert!(!how.contains("begin with"), "{how}");
}

/// Its volumes are the ones a reset left, so its way back will not bring what was there.
#[test]
fn a_restore_into_the_volumes_of_a_reset_says_so() {
    let e = Env::with(&["--storage", "volumes"]);
    let file = e.backup();
    e.run("reset", &["--confirm", "example.org", "--no-backup"])
        .good();
    let folder = aside(&e);
    let name = folder.file_name().unwrap().to_str().unwrap();
    restore(&e, &e.dir(), &file, &["--replace", "example.org"])
        .good()
        .says(&["a full reset left", name]);
}

#[test]
fn a_reset_that_cannot_write_the_way_back_says_what_happened() {
    let e = Env::new();
    // It is moved along, and is in the way of the text.
    fs::create_dir(e.dir().join("HOW-TO-GO-BACK.txt")).unwrap();
    e.run("reset", &["--confirm", "example.org", "--no-backup"])
        .bad(&["Could not write", "stopped", "before-reset-", "mv -n"]);
}

// The recheck: stopped containers and old volumes are no proof of who runs the server.

const ALL_SERVICES: &str = "postgres\nharmony\npocket-id\ncaddy\n";

impl Env {
    /// The other engine keeps the stopped containers of a try.
    fn leftovers(&self) -> String {
        let other = self.other();
        fs::write(other.join("stack"), self.dir().to_str().unwrap()).unwrap();
        fs::write(other.join("stopped"), ALL_SERVICES).unwrap();
        fs::copy(self.fake().join("images"), other.join("images")).unwrap();
        stand_in(&other)
    }
    /// `what` without `--engine`; "FILE" among `args` stands for `file`.
    fn without_engine(&self, path: &str, file: &Path, what: &str, args: &[&str]) -> Out {
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.arg(what);
        for arg in args {
            match *arg {
                "FILE" => c.arg(file),
                _ => c.arg(arg),
            };
        }
        c.arg("--dir").arg(self.dir());
        c.env("XDG_STATE_HOME", self.tmp.path().join("state"));
        c.env("PATH", path).stdin(Stdio::null());
        self.shown(c, what)
    }
}

const RESTORE: &[&str] = &["FILE", "--replace", "example.org", "--up"];
const MOVERS: [(&str, &[&str]); 4] = [
    ("restore", RESTORE),
    ("reset", &["--confirm", "example.org"]),
    ("reset", &["--confirm", "example.org", "--no-backup"]),
    ("init", &["--yes", "--up"]),
];

#[test]
fn the_engine_that_runs_the_server_wins_over_stopped_containers() {
    for (what, args) in MOVERS {
        for runs_it in ["docker", "podman"] {
            let e = Env::new();
            let file = e.backup();
            let (runs, left) = (stand_in(&e.fake()), e.leftovers());
            let path = if runs_it == "docker" {
                e.engines(&runs, &left)
            } else {
                e.engines(&left, &runs)
            };
            e.without_engine(&path, &file, what, args).good();
            assert_eq!(e.done_by_other(), Vec::<String>::new(), "{what} {runs_it}");
        }
    }
}

/// The one that runs it refuses: what the other has left says nothing.
#[test]
fn stopped_containers_are_no_proof_while_an_engine_refuses() {
    for (what, args) in MOVERS {
        for denied in ["docker", "podman"] {
            let e = Env::new();
            let file = e.backup();
            let left = e.leftovers();
            let path = if denied == "docker" {
                e.engines(&refuses(), &left)
            } else {
                e.engines(&left, &refuses())
            };
            let before = files_and_folders(&e.dir());
            e.without_engine(&path, &file, what, args)
                .bad(&[DENIED, "--engine"]);
            assert_eq!(files_and_folders(&e.dir()), before, "{what} {denied}");
            assert_eq!(e.done_by_other(), Vec::<String>::new(), "{what} {denied}");
        }
    }
}

/// Nothing is moved while two engines run it, or while two have it stopped.
#[test]
fn two_engines_that_both_have_the_server_stop_everything() {
    for running in [true, false] {
        let e = Env::new();
        let file = e.backup();
        let left = e.leftovers();
        if running {
            fs::remove_file(e.other().join("stopped")).unwrap();
        } else {
            e.state("stopped", ALL_SERVICES);
        }
        let path = e.engines(&left, &stand_in(&e.fake()));
        let before = files_and_folders(&e.dir());
        for (what, args) in MOVERS {
            e.without_engine(&path, &file, what, args)
                .bad(&["--engine docker", "--engine podman"]);
        }
        assert_eq!(files_and_folders(&e.dir()), before);
        assert_eq!(e.done_by_other(), Vec::<String>::new());
    }
}

#[test]
fn old_volumes_are_no_proof_while_an_engine_refuses() {
    let e = Env::with(&["--storage", "volumes"]);
    let file = e.backup();
    fs::write(e.other().join("more-volumes"), "harmony_postgres-data").unwrap();
    let path = e.engines(&refuses(), &stand_in(&e.other()));
    let before = files_and_folders(&e.dir());
    e.without_engine(
        &path,
        &file,
        "reset",
        &["--confirm", "example.org", "--no-backup"],
    )
    .bad(&[DENIED, "--engine"]);
    assert_eq!(files_and_folders(&e.dir()), before);
}

/// The backup of another server moves into this folder: the folder's stack says who runs it.
#[test]
fn a_backup_with_another_stack_name_goes_to_the_engine_of_the_folder() {
    let file = Env::with(&["--project", "chat"]);
    let file = (file.backup(), file);
    for docker in ["empty", "refuses"] {
        let e = Env::new();
        let other = if docker == "empty" {
            stand_in(&e.other())
        } else {
            refuses()
        };
        let path = e.engines(&other, &stand_in(&e.fake()));
        e.without_engine(&path, &file.0, "restore", RESTORE).good();
        assert_eq!(e.done_by_other(), Vec::<String>::new(), "{docker}");
    }
}

#[test]
fn init_without_up_says_nothing_wrong_about_engines() {
    let e = Env::new();
    let args: &[&str] = &["--yes"];
    let file = PathBuf::new();
    let none = e
        .without_engine("/usr/bin:/bin", &file, "init", args)
        .good();
    assert!(!none.text.contains("Neither docker"), "{}", none.text);
    for (docker, why, ip) in [
        (refuses(), DENIED, "203.0.113.11"),
        ("exec sleep 60".into(), "did not end", "203.0.113.12"),
    ] {
        let path = e.engines(&docker, &stand_in(&e.other()));
        let begin = std::time::Instant::now();
        let out = e
            .without_engine(&path, &file, "init", &["--yes", "--public-ips", ip])
            .good()
            .says(&[why]);
        assert!(begin.elapsed().as_secs() < 40, "{:?}", begin.elapsed());
        for wrong in ["Nothing was changed", "compose up"] {
            assert!(!out.text.contains(wrong), "{wrong}: {}", out.text);
        }
    }
}

/// Runs `name` again as a program with its own `PATH`, with the folder in `variable`.
fn again(name: &str, variable: &str, dir: &Path, path: &str) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env(variable, dir)
        .env("PATH", path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

/// A context without `--engine`.
fn any_engine(cancel: &std::sync::atomic::AtomicBool) -> Context<'_> {
    Context {
        engine: None,
        cancel,
        progress: &|_| {},
        patience: std::time::Duration::from_secs(5),
    }
}

fn new_answers() -> Answers {
    let mut a = Answers {
        domain: "new.example.org".into(),
        admin_email: "a@example.org".into(),
        project: "other".into(),
        image: "x/new:2".into(),
        ..Answers::default()
    };
    a.voice.public_ips = vec!["203.0.113.10".into()];
    a
}

#[test]
fn the_wizards_file_names_no_engine_when_it_cannot_tell() {
    if let Some(dir) = std::env::var_os("STEPS_IN") {
        let dir = PathBuf::from(dir);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let answers = saved_answers(&dir).unwrap().unwrap();
        let ready = work::prepare(&any_engine(&cancel), &dir, answers).unwrap();
        assert!(ready.cannot_start.is_some());
        work::write(&ready).unwrap();
        let steps = fs::read_to_string(dir.join(work::STEPS)).unwrap();
        assert!(!steps.contains(" compose "), "{steps}");
        assert!(steps.contains(DENIED), "{steps}");
        return;
    }
    let e = Env::new();
    let path = e.engines(&stand_in(&e.other()), &refuses());
    again(
        "the_wizards_file_names_no_engine_when_it_cannot_tell",
        "STEPS_IN",
        &e.dir(),
        &path,
    );
}

#[test]
fn a_start_after_the_plan_chooses_again() {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let cx = any_engine(&cancel);
    let plan_and_write = |dir: &Path| {
        let ready = work::prepare(&cx, dir, new_answers()).unwrap();
        work::write(&ready).unwrap();
        ready
    };
    if let Some(dir) = std::env::var_os("BY_HAND_IN") {
        let dir = PathBuf::from(dir);
        let ready = plan_and_write(&dir);
        // Somebody started it by hand with the engine that refuses, which wrote data.
        fs::write(dir.join("data/postgres/PG_VERSION"), "17").unwrap();
        let said = start::up(&ready.chosen(&cx).context(cx), &ready.plan)
            .err()
            .unwrap()
            .0;
        assert!(said.contains(DENIED), "{said}");
        return;
    }
    if let Some(dir) = std::env::var_os("RETRY_IN") {
        let dir = PathBuf::from(dir);
        plan_and_write(&dir);
        // Nothing was started yet, so a second try is like the first.
        let ready = plan_and_write(&dir);
        assert_eq!(ready.cannot_start, None);
        start::up(&ready.chosen(&cx).context(cx), &ready.plan).unwrap();
        return;
    }
    if let Some(dir) = std::env::var_os("BACK_IN") {
        let dir = PathBuf::from(dir);
        let ready = plan_and_write(&dir);
        // It answers again, and somebody has started the server with it.
        let base = dir.parent().unwrap();
        let back = base.join("back");
        fs::create_dir_all(&back).unwrap();
        fs::copy(base.join("fake/images"), back.join("images")).unwrap();
        fs::write(back.join("stack"), dir.to_str().unwrap()).unwrap();
        program(&base.join("bin"), "docker", &stand_in(&back));
        start::up(&ready.chosen(&cx).context(cx), &ready.plan).unwrap();
        return;
    }
    for variable in ["BY_HAND_IN", "RETRY_IN", "BACK_IN"] {
        let e = Env::new();
        let path = e.engines(&refuses(), &stand_in(&e.other()));
        fs::copy(e.fake().join("images"), e.other().join("images")).unwrap();
        again(
            "a_start_after_the_plan_chooses_again",
            variable,
            &e.tmp.path().join("new"),
            &path,
        );
        if variable != "RETRY_IN" {
            assert_eq!(e.done_by_other(), Vec::<String>::new(), "{variable}");
        }
    }
}

/// The names a restore gives its volumes are the ones a reset lists.
#[test]
fn a_reset_lists_the_volumes_that_a_way_back_keeps() {
    for n in 1..200 {
        let e = Env::with(&["--storage", "volumes"]);
        let file = e.backup();
        let args = [file.to_str().unwrap(), "--replace", "example.org", "--up"];
        assert!(!e.cut("restore", &args, Cut::Step(n)).ok, "never kept");
        let note = Unfinished::find(&e.dir()).unwrap();
        if !note.is_some_and(|u| u.only_start()) || !e.run("recover", &["--back"]).ok {
            continue;
        }
        let volumes = files_in(&e.fake().join("volumes"));
        if !volumes.iter().any(|v| v.contains("-restored-")) {
            continue;
        }
        let out = e
            .run("reset", &["--confirm", "example.org", "--no-backup"])
            .good();
        for volume in volumes.iter().filter(|v| v.starts_with("harmony_")) {
            assert!(
                out.text.contains(volume.as_str()),
                "{volume}:\n{}",
                out.text
            );
        }
        return;
    }
    panic!("no way back");
}

fn files_in(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// The files with the date in their names that say where the old messages lie.
fn old_data(dir: &Path) -> String {
    let named = files_in(dir)
        .into_iter()
        .filter(|n| n.starts_with("old-data-"));
    named
        .map(|n| fs::read_to_string(dir.join(n)).unwrap())
        .collect()
}

#[test]
fn a_reset_says_where_the_old_messages_lie_and_keeps_it_in_a_file() {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
    for what in ["start", "reset"] {
        for n in 1..200 {
            let e = Env::new();
            let file = e.backup();
            let args = [file.to_str().unwrap(), "--replace", "example.org", "--up"];
            let cut = e.cut("restore", &args, Cut::Step(n));
            let note = Unfinished::find(&e.dir()).unwrap();
            if cut.ok || !note.is_some_and(|u| u.only_start()) {
                continue;
            }
            if what == "start" {
                try_start(&e).unwrap();
                // A later run of the wizard writes its own file again.
                e.write(work::STEPS, "later");
            } else {
                let cx = Context {
                    engine: Some(engine),
                    ..any_engine(&cancel)
                };
                // The reset wants a server that is complete: somebody has started it.
                e.started_by_hand("hand");
                // The stand-in finds its state by this name.
                let script = format!("FAKE={} exec {engine} \"$@\"", e.fake().display());
                program(&e.tmp.path().join("bin"), "podman", &script);
                let podman = e.tmp.path().join("bin/podman");
                let cx = Context {
                    engine: podman.to_str(),
                    ..cx
                };
                let done = reset::run(&cx, &e.dir(), "example.org", false).unwrap();
                let said = report::reset(&done);
                assert!(said.contains(".before-"), "{said}");
            }
            let kept = old_data(&e.dir());
            assert!(kept.contains(".before-"), "{what}: {kept:?}");
            break;
        }
    }
}
