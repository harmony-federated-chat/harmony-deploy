// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The program in a real terminal, which goes away. `terminal.py` makes the terminal, and
//! `engine.py` stands in for docker.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;

struct Env {
    tmp: TempDir,
}

impl Env {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("fake")).unwrap();
        Self { tmp }
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("harmony")
    }

    fn fake(&self, name: &str) -> PathBuf {
        self.tmp.path().join("fake").join(name)
    }

    /// A server that runs.
    fn with_server() -> Self {
        let e = Self::new();
        let made = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["init", "--yes", "--domain", "example.org"])
            .args(["--admin-email", "a@example.org"])
            .args(["--public-ips", "203.0.113.10", "--dir"])
            .arg(e.dir())
            .output();
        assert!(made.unwrap().status.success());
        fs::write(e.dir().join("data/postgres/db"), "7 hello").unwrap();
        fs::write(e.fake("stack"), e.dir().to_str().unwrap()).unwrap();
        e
    }

    /// Does the steps, and returns what was on the screen.
    #[track_caller]
    fn run(&self, steps: &[&str], args: &[&str]) -> String {
        let here = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
        let out = Command::new("python3")
            .arg(format!("{here}/terminal.py"))
            .arg(steps.join("\n"))
            .arg(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(args)
            .arg("--dir")
            .arg(self.dir())
            .args(["--engine", &format!("{here}/engine.py")])
            .env("FAKE", self.tmp.path().join("fake"))
            .env("XDG_STATE_HOME", self.tmp.path().join("state"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The steps from the summary to a reset that has begun to stop the server.
    fn reset_steps(&self) -> Vec<String> {
        fs::write(self.fake("slow"), "compose down").unwrap();
        [
            "see Your server",
            // From "go on" round to the folder, and down to the domain.
            r"type \t\t\r",
            "see Domain cannot be changed",
            r"type \t\r",
            "see read this first",
            r"type \t\t\r",
            "see to go on:",
            r"type example.org\r",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain([format!("wait {} compose down", self.fake("log").display())])
        .collect()
    }

    /// Everything is moved, and the next wizard says so.
    #[track_caller]
    fn is_reset(&self) {
        let all = fs::read_dir(self.dir()).unwrap();
        let names: Vec<_> = all
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.len() == 1 && names[0].starts_with("before-reset-"),
            "{names:?}"
        );
        let aside = self.dir().join(&names[0]);
        assert!(aside.join("HOW-TO-GO-BACK.txt").exists());
        let db = fs::read_to_string(aside.join("data/postgres/db")).unwrap();
        assert_eq!(db, "7 hello");
        self.run(
            &[
                "see This happened the last time",
                "see The old server is stopped and put aside",
                "see HOW-TO-GO-BACK.txt",
                r"type \r",
                "see Where should the server's files go?",
                "signal 15",
                "end",
            ],
            &[],
        );
    }
}

#[test]
fn it_ends_with_its_terminal() {
    let e = Env::new();
    let steps = ["see Where should", "hangup", "end"];
    e.run(&steps, &[]);
    // Also when no signal comes, and with a signal while the terminal is there.
    let screen = e.run(&["see Where should", "signal 15", "end"], &[]);
    assert!(screen.contains("Nothing was written"), "{screen}");
}

#[test]
fn a_reset_goes_to_its_end_without_the_terminal() {
    let e = Env::with_server();
    let mut steps = e.reset_steps();
    steps.extend(["hangup", "end"].map(str::to_owned));
    let steps: Vec<_> = steps.iter().map(String::as_str).collect();
    e.run(&steps, &[]);
    e.is_reset();
}

#[test]
fn a_reset_goes_to_its_end_after_a_signal() {
    let e = Env::with_server();
    let mut steps = e.reset_steps();
    steps.extend(["signal 15", "end"].map(str::to_owned));
    let steps: Vec<_> = steps.iter().map(String::as_str).collect();
    let screen = e.run(&steps, &[]);
    assert!(screen.contains("stopped and put aside"), "{screen}");
    e.is_reset();
}

/// `init` asks for no answers, but somebody at a terminal hears who does.
#[test]
fn init_names_the_wizard_to_a_person() {
    let e = Env::new();
    let screen = e.run(&["end"], &["init", "--domain", "example.org"]);
    assert!(screen.contains("admin_email"), "{screen}");
    assert!(screen.contains("without a command"), "{screen}");
    let screen = e.run(&["end"], &["init", "--domain", "example.org", "--yes"]);
    assert!(!screen.contains("without a command"), "{screen}");
}
