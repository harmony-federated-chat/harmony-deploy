// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `backup`, `restore` and `upgrade` as an administrator runs them, with `engine.py` instead of
//! docker. What a real engine does with them is in `scripts/smoke-backup.sh`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use harmony_deploy::ops::{Context, start};
use harmony_deploy::plan::{Allow, plan, saved_answers};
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

impl Env {
    /// A server that runs, with something in it.
    fn new() -> Self {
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
                "--yes",
                "--domain",
                "example.org",
                "--admin-email",
                "a@example.org",
                "--public-ips",
                "203.0.113.10",
            ],
        )
        .good();
        e.write("data/postgres/db", "7 hello");
        e.write("data/harmony/server-key.pem", "the key");
        e.write("data/pocket-id/pocket-id.db", "SQLite passkeys");
        e.write("data/pocket-id/pocket-id.db-wal", "newest passkey");
        e.write("compose.override.yaml", "# mine\n");
        e.state("stack", e.dir().to_str().unwrap());
        e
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
    out.bad(&[
        "nothing was put back",
        "harmony-deploy restore",
        "harmony-backup-",
    ]);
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
    ] {
        program(&tmp.path().join(folder), "docker", docker);
        program(&tmp.path().join(folder), "podman", podman);
    }
    assert!(init("one.example.org", "both").status.success());
    refused(init("two.example.org", "podman-has-it"));
    refused(init("two.example.org", "podman-is-silent"));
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
    let new = e.read(".env");
    let text = fs::read_to_string(aside(&e).join("HOW-TO-GO-BACK.txt")).unwrap();
    run_commands(&e, &text);
    assert_eq!(
        (e.read(".env"), e.read("data/postgres/db")),
        (old, "7 hello".into())
    );
    assert_eq!(e.read(".mine"), "a hidden file");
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
