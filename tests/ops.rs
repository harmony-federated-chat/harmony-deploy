// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `backup`, `restore` and `upgrade` as an administrator runs them, with `engine.py` instead of
//! docker. What a real engine does with them is in `scripts/smoke-backup.sh`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
        let e = Self {
            tmp: TempDir::new().unwrap(),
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
        if self.read("compose.yaml").contains("postgres-data:/var") {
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
        let out = self.command(what, dir, args).output().unwrap();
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
    let mut c = e.command(what, &e.dir(), args);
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
    e.state("hangs", "");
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

/// Kills the program at each call of the engine, and then finishes the work or goes back. The
/// server is there with its data after both, and nothing starts an empty one in between.
fn killed_everywhere(storage: &str, what: &str, way: &str) {
    let mut cut_off = 0;
    let mut call = 1;
    let mut found = false;
    loop {
        // Before the first change a few calls are enough.
        call += if found { 1 } else { 5 };
        let e = Env::with(&["--storage", storage]);
        let file = e.backup();
        let args: Vec<&str> = if what == "upgrade" {
            vec!["--yes", "--image", "x/new:2"]
        } else {
            fs::write(e.data("postgres/db"), "7 later").unwrap();
            vec![file.to_str().unwrap(), "--replace", "example.org"]
        };
        let (old, new) = if what == "upgrade" {
            ("7 hello", "9 hello")
        } else {
            ("7 later", "7 hello")
        };
        e.state("kill", &call.to_string());
        let out = e.run(what, &args);
        let at = format!("{storage} {what} {way}, killed at call {call}");
        if out.ok {
            assert!(cut_off > 3, "{at}: {cut_off}");
            return;
        }
        e.state("kill", "");
        let note = e.dir().join(".harmony-deploy-unfinished");
        if !note.exists() {
            assert!(e.is(old) && e.runs(), "{at}: not as it was\n{}", out.text);
            continue;
        }
        if !found {
            found = true;
            call -= 5;
            continue;
        }
        cut_off += 1;
        // Somebody starts it by hand, or runs something else.
        let args = ["compose", "up", "-d"];
        let engine = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine.py");
        let mut up = Command::new(engine);
        up.args(args).current_dir(e.dir()).env("FAKE", e.fake());
        if what == "restore" {
            let _ = up.output().unwrap();
            assert!(!e.fake().join("empty-server").exists(), "{at}: empty");
            assert!(!e.runs() || e.is(old) || e.is(new), "{at}: a mixture runs");
        }
        let other = e.run("backup", &[]);
        if other.ok {
            // It was only the start that was missing.
            assert!(e.runs() && !note.exists(), "{at}");
            continue;
        }
        let other = other.bad(&["cut off", "harmony-deploy recover --"]);
        let way = if other.text.contains(&format!("recover --{way}")) {
            way
        } else if way == "back" {
            "finish"
        } else {
            "back"
        };
        // This is cut off too, and run again.
        e.state("kill", "4");
        e.run("recover", &[&format!("--{way}")]);
        e.state("kill", "");
        if note.exists() {
            e.run("recover", &[&format!("--{way}")]).good();
        }
        assert!(e.runs(), "{at}: does not run");
        assert!(
            e.is(if way == "back" { old } else { new }) || e.is(old),
            "{at}"
        );
        if way == "finish" && what == "restore" {
            assert!(e.is(new), "{at}");
        }
        assert!(!note.exists(), "{at}");
        assert!(!e.fake().join("empty-server").exists(), "{at}: empty");
        e.run("backup", &[]).good();
    }
}

/// With folders, the unit test of the exchange kills it between the renames too.
#[test]
fn a_killed_restore_goes_back() {
    killed_everywhere("bind", "restore", "back");
}
#[test]
fn a_killed_restore_into_volumes_goes_back() {
    killed_everywhere("volumes", "restore", "back");
}
#[test]
fn a_killed_restore_into_volumes_is_finished() {
    killed_everywhere("volumes", "restore", "finish");
}
#[test]
fn a_killed_upgrade_goes_back() {
    killed_everywhere("bind", "upgrade", "back");
}
#[test]
fn a_killed_upgrade_is_finished() {
    killed_everywhere("volumes", "upgrade", "finish");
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
