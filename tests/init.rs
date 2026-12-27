// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy init` as an administrator runs it.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const ANSWERS: &str = r#"
domain = "example.org"
admin_email = "admin@example.org"
[voice]
public_ips = ["203.0.113.10"]
"#;
const SECRETS: [&str; 4] = [
    "POSTGRES_PASSWORD",
    "POCKET_ID_ENCRYPTION_KEY",
    "POCKET_ID_API_KEY",
    "TURN_SECRET",
];

struct Env {
    tmp: TempDir,
}

struct Out {
    ok: bool,
    text: String,
}

impl Env {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("answers.toml"), ANSWERS).unwrap();
        Self { tmp }
    }
    fn dir(&self) -> PathBuf {
        self.tmp.path().join("stacks/harmony")
    }
    fn answers(&self, text: &str) {
        fs::write(self.tmp.path().join("answers.toml"), text).unwrap();
    }
    fn command(&self, args: &[&str]) -> Command {
        self.command_in(&self.dir(), args)
    }
    fn command_in(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"));
        c.arg("init").arg("--dir").arg(dir).args(args);
        c.stdin(std::process::Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Out {
        run(&mut self.command(args))
    }
    /// With the answers file and `--yes`.
    fn init(&self, args: &[&str]) -> Out {
        self.init_in(&self.dir(), args)
    }
    fn init_in(&self, dir: &Path, args: &[&str]) -> Out {
        let answers = self.tmp.path().join("answers.toml");
        let mut all = vec!["--answers", answers.to_str().unwrap(), "--yes"];
        all.extend(args);
        run(&mut self.command_in(dir, &all))
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
    /// As if the server had been started: the database has written something.
    fn started(&self) {
        fs::write(self.dir().join("data/postgres/PG_VERSION"), "17").unwrap();
    }
    fn value(&self, key: &str) -> String {
        value(&self.read(".env"), key)
    }
    fn edit(&self, name: &str, from: &str, to: &str) {
        let text = self.read(name);
        assert!(text.contains(from), "{name} has no {from}");
        fs::write(self.dir().join(name), text.replace(from, to)).unwrap();
    }
}

fn run(c: &mut Command) -> Out {
    let out = c.output().unwrap();
    Out {
        ok: out.status.success(),
        text: String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr),
    }
}

fn value(env: &str, key: &str) -> String {
    env.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key}"))
        .to_owned()
}

/// Every file below `dir` with its content and modification time.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>, i64, i64)> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(snapshot(&path));
        } else {
            let m = fs::metadata(&path).unwrap();
            all.push((
                path.clone(),
                fs::read(&path).unwrap(),
                m.mtime(),
                m.mtime_nsec(),
            ));
        }
    }
    all.sort();
    all
}

fn mode(path: PathBuf) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn writes_a_stack_with_bind_mounts() {
    let e = Env::new();
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    let compose = e.read("compose.yaml");
    assert!(compose.contains("\nname: \"harmony\"\n"));
    for name in ["postgres", "harmony", "pocket-id", "caddy", "coturn"] {
        assert!(e.dir().join("data").join(name).is_dir(), "data/{name}");
        assert!(
            compose.contains(&format!("source: ${{STACK_DIR:-.}}/data/{name}\n")),
            "{name}"
        );
    }
    assert!(!compose.contains("\nvolumes:"));
    // The server's own image is a moving tag until there are releases: that gives a note.
    let images = compose
        .lines()
        .filter(|l| l.trim_start().starts_with("image: "));
    let (own, others): (Vec<_>, Vec<_>) = images.partition(|l| l.contains("${HARMONY_IMAGE:?}"));
    assert_eq!((own.len(), others.len()), (1, 4));
    assert!(out.text.contains("moving tag"), "{}", out.text);
    for line in others {
        let tag = line.rsplit(':').next().unwrap();
        assert!(tag.contains('.'), "not pinned: {line}");
    }
    assert_eq!(e.value("HARMONY_DOMAIN"), "example.org");
    assert_eq!(e.value("AUTH_HOST"), "auth.example.org");
    assert_eq!(e.value("TURN_HOST"), "turn.example.org");
    assert_eq!(mode(e.dir().join(".env")), 0o600);
    assert_eq!(mode(e.dir().join("data")), 0o700);
    // What to do next: DNS, ports, how to start, how to sign in.
    for part in [
        "auth.example.org",
        "turn.example.org",
        "203.0.113.10",
        "3478",
        "5349",
        "7882",
        "compose up -d",
        "ADMIN SETUP",
    ] {
        assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
    }
}

/// As long as Pocket ID has no user, its setup page makes anybody who asks an administrator.
#[test]
fn pocket_ids_setup_is_closed_from_outside() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let caddyfile = e.read("config/caddy/Caddyfile");
    let site = caddyfile.split("{$AUTH_HOST} {\n").nth(1).unwrap();
    let site = site.split("\n}\n").next().unwrap();
    assert!(
        site.contains(
            "@setup path /setup* /signup/setup* /api/signup/setup*\n\trespond @setup 404"
        ),
        "{site}"
    );
}

#[test]
fn every_variable_of_the_compose_file_is_in_env() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let env = e.read(".env");
    let compose = e.read("compose.yaml");
    let mut seen = 0;
    for part in compose
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(|l| l.split("${").skip(1))
    {
        let name: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name != "STACK_DIR" {
            value(&env, &name);
            seen += 1;
        }
    }
    assert!(seen > 10);
}

#[test]
fn named_volumes() {
    let e = Env::new();
    assert!(e.init(&["--storage", "volumes"]).ok);
    let compose = e.read("compose.yaml");
    assert!(compose.contains("\nvolumes:"));
    assert!(compose.contains("postgres-data:/var/lib/postgresql/data"));
    assert!(!compose.contains("/data/postgres"));
    assert!(!e.dir().join("data").exists());
}

/// The lines of one service.
fn service(compose: &str, name: &str) -> String {
    compose
        .lines()
        .skip_while(|l| *l != format!("  {name}:"))
        .enumerate()
        .take_while(|(n, l)| *n == 0 || l.is_empty() || l.starts_with("   "))
        .map(|(_, l)| format!("{l}\n"))
        .collect()
}

/// The networks of one service.
fn networks(compose: &str, name: &str) -> Vec<String> {
    service(compose, name)
        .lines()
        .skip_while(|l| *l != "    networks:")
        .skip(1)
        .take_while(|l| l.starts_with("      "))
        .filter(|l| !l.starts_with("       "))
        .map(|l| l.trim().trim_end_matches(':').to_owned())
        .collect()
}

/// Strangers talk to Caddy and coturn. Those reach only what they need.
#[test]
fn containers_reach_only_what_they_need() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let compose = e.read("compose.yaml");
    assert_eq!(networks(&compose, "caddy"), ["web"]);
    assert_eq!(networks(&compose, "pocket-id"), ["web"]);
    assert_eq!(networks(&compose, "harmony"), ["web", "db", "voice"]);
    assert_eq!(networks(&compose, "postgres"), ["db"]);
    assert_eq!(networks(&compose, "coturn"), ["turn", "voice"]);
    for inner in ["db", "voice"] {
        assert!(compose.contains(&format!("\n  {inner}:\n    internal: true\n")));
    }
    for name in ["caddy", "pocket-id", "harmony", "postgres", "coturn"] {
        let service = service(&compose, name);
        assert!(service.contains("    cap_drop: [ALL]\n"), "{service}");
        assert!(
            service.contains("    security_opt: [\"no-new-privileges:true\"]\n"),
            "{service}"
        );
    }
    // Voice comes and goes without a change to the other networks.
    assert!(e.init(&["--voice", "off"]).ok);
    let without = e.read("compose.yaml");
    assert_eq!(networks(&without, "harmony"), ["web", "db"]);
    assert!(!without.contains("voice:") && !without.contains("10.213.77"));
}

/// Otherwise compose makes a missing folder, and the server starts empty with a new key.
#[test]
fn a_missing_data_folder_stops_the_stack() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let compose = e.read("compose.yaml");
    let binds = compose.matches("- type: bind\n").count();
    assert_eq!(binds, 8);
    assert_eq!(compose.matches("create_host_path: false").count(), binds);
    assert!(!compose.contains("- ${STACK_DIR"));
    // Neither does harmony-deploy make it again.
    fs::rename(e.dir().join("data"), e.tmp.path().join("elsewhere")).unwrap();
    let before = snapshot(&e.dir());
    let out = e.init(&["--sfu-port", "7999"]);
    assert!(
        !out.ok && out.text.contains("data/postgres") && out.text.contains("backup"),
        "{}",
        out.text
    );
    assert_eq!(before, snapshot(&e.dir()));
    fs::rename(e.tmp.path().join("elsewhere"), e.dir().join("data")).unwrap();
    assert!(e.init(&["--sfu-port", "7999"]).ok);
}

#[test]
fn a_slow_first_start_has_time() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    for name in ["postgres", "pocket-id"] {
        assert!(service(&e.read("compose.yaml"), name).contains("start_period: 120s\n"));
    }
}

#[test]
fn secrets_are_random_and_never_shown() {
    let (a, b) = (Env::new(), Env::new());
    let out = a.init(&[]);
    let dry = a.init(&["--dry-run", "--sfu-port", "7999"]);
    let again = a.init(&["--sfu-port", "7999"]);
    assert!(b.init(&[]).ok);
    for key in SECRETS {
        let secret = a.value(key);
        assert!(secret.len() >= 32, "{key}");
        assert_ne!(secret, b.value(key), "{key}");
        for text in [
            &out.text,
            &dry.text,
            &again.text,
            &a.read("harmony-deploy.toml"),
            &a.read("compose.yaml"),
        ] {
            assert!(!text.contains(&secret), "{key} leaked");
        }
    }
}

#[test]
fn a_second_run_changes_nothing() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let before = snapshot(&e.dir());
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    assert!(out.text.contains("Nothing to change"), "{}", out.text);
    // Without the answers file: the folder has its own copy.
    assert!(e.run(&["--yes"]).ok);
    assert_eq!(before, snapshot(&e.dir()));
}

#[test]
fn a_changed_answer_updates_files_and_keeps_secrets() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let secrets = SECRETS.map(|k| e.value(k));
    let out = e.run(&["--yes", "--sfu-port", "7999"]);
    assert!(out.ok, "{}", out.text);
    assert_eq!(e.value("SFU_PORT"), "7999");
    assert_eq!(secrets, SECRETS.map(|k| e.value(k)));
    assert!(e.read("harmony-deploy.toml").contains("sfu_port = 7999"));
    assert_eq!(mode(e.dir().join(".env")), 0o600);
}

#[test]
fn dry_run_writes_nothing() {
    let e = Env::new();
    let out = e.init(&["--dry-run"]);
    assert!(out.ok, "{}", out.text);
    assert!(out.text.contains("compose.yaml"));
    assert!(!e.dir().exists());
}

#[test]
fn a_hand_edit_is_kept() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.edit("compose.yaml", "restart: unless-stopped", "restart: always");
    let edited = e.read("compose.yaml");
    // Nothing new for that file: it is left alone, and the run says so.
    let out = e.init(&[]);
    assert!(out.ok && out.text.contains("edited by you"), "{}", out.text);
    assert!(!e.dir().join("compose.yaml.new").exists());
    // A new version of an edited file goes next to it, with a diff.
    let out = e.init(&["--voice", "direct"]);
    assert!(out.ok, "{}", out.text);
    assert!(out.text.contains("compose.yaml.new"), "{}", out.text);
    assert!(out.text.contains("-    restart: always"), "{}", out.text);
    assert_eq!(e.read("compose.yaml"), edited);
    assert!(!e.read("compose.yaml.new").contains("coturn"));
    // --up does not start a stack whose files still have to be merged.
    let docker = Engine::new(&e, "docker");
    let out = docker.up(&e, &["--voice", "direct"]);
    assert!(!out.ok && out.text.contains("Not started"), "{}", out.text);
    assert!(docker.calls().is_empty());
    // Once merged, the run is quiet again.
    fs::rename(
        e.dir().join("compose.yaml.new"),
        e.dir().join("compose.yaml"),
    )
    .unwrap();
    assert!(
        e.init(&["--voice", "direct"])
            .text
            .contains("Nothing to change")
    );
}

#[test]
fn an_edited_env_keeps_its_secrets_and_hides_them() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.edit(".env", "HTTP_PORT=80", "HTTP_PORT=81");
    let secret = e.value("POSTGRES_PASSWORD");
    let out = e.init(&["--sfu-port", "7999"]);
    assert!(out.ok, "{}", out.text);
    assert!(!out.text.contains(&secret));
    assert_eq!(e.value("HTTP_PORT"), "81");
    assert_eq!(value(&e.read(".env.new"), "POSTGRES_PASSWORD"), secret);
    assert_eq!(mode(e.dir().join(".env.new")), 0o600);
}

const OWN: &str = "\n# mail, ask Kim\nSMTP_PASSWORD=hunter2-own\nSMTP_KEY=\"-----BEGIN\nhunter2 lines\n-----END\"\n#OLD_PASSWORD=hunter2-old\n";

#[test]
fn own_lines_in_env_come_along_and_are_not_shown() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let path = e.dir().join(".env");
    fs::write(&path, e.read(".env") + OWN).unwrap();
    // Added lines are no edit of ours.
    let out = e.init(&[]);
    assert!(out.text.contains("Nothing to change"), "{}", out.text);
    for port in ["7999", "7998"] {
        let args = ["--sfu-port", port];
        let dry = e.init(&[&args[..], &["--dry-run"]].concat());
        let out = e.init(&args);
        assert!(out.ok, "{}", out.text);
        for text in [&dry.text, &out.text] {
            assert!(!text.contains("hunter2") && !text.contains("Kim"), "{text}");
            assert!(text.contains(&format!("+SFU_PORT={port}")), "{text}");
            assert!(text.contains("SMTP_PASSWORD"), "{text}");
        }
        assert_eq!(e.value("SFU_PORT"), port);
        assert!(
            e.read(".env").contains(OWN.trim_start()),
            "{}",
            e.read(".env")
        );
        assert!(!e.dir().join(".env.new").exists());
        assert!(e.init(&args).text.contains("Nothing to change"));
    }
    // A line put in between, and an edit of ours: a new version next to it, with everything.
    e.edit(
        ".env",
        "SFU_PORT=7998",
        "OTHER_TOKEN=hunter2-other\nSFU_PORT=1",
    );
    let out = e.init(&["--sfu-port", "7997"]);
    assert!(out.ok && !out.text.contains("hunter2"), "{}", out.text);
    let new = e.read(".env.new");
    assert!(new.contains(OWN.trim_start()), "{new}");
    assert!(new.contains("OTHER_TOKEN=hunter2-other\n") && new.contains("\nSFU_PORT=7997\n"));
    fs::rename(e.dir().join(".env.new"), &path).unwrap();
    let out = e.init(&["--sfu-port", "7997"]);
    assert!(out.text.contains("Nothing to change"), "{}", out.text);
}

#[test]
fn env_is_read_as_compose_reads_it() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let secret = e.value("POSTGRES_PASSWORD");
    e.edit(
        ".env",
        "HARMONY_DOMAIN=example.org",
        "HARMONY_DOMAIN=example.org # mine",
    );
    let quoted = "POSTGRES_PASSWORD='with # and \"quotes\"'";
    e.edit(".env", &format!("POSTGRES_PASSWORD={secret}"), quoted);
    let out = e.init(&["--sfu-port", "7999"]);
    assert!(out.ok, "{}", out.text);
    assert!(!out.text.contains("with #"), "{}", out.text);
    assert!(e.read(".env.new").contains(&format!("\n{quoted}\n")));
}

#[test]
fn secrets_written_into_other_files_are_not_shown() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.edit(
        "compose.yaml",
        "      HARMONY_INTERNAL_URL:",
        "      SMTP_PASSWORD: hunter2\n      MAIL: smtp://me:hunter2@mail.example.org\n      HARMONY_INTERNAL_URL:",
    );
    let out = e.init(&["--voice", "direct"]);
    assert!(out.ok && !out.text.contains("hunter2"), "{}", out.text);
    assert!(out.text.contains("SMTP_PASSWORD: <hidden>"), "{}", out.text);
}

#[test]
fn the_override_file_is_never_touched() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let path = e.dir().join("compose.override.yaml");
    fs::write(&path, "services: {}\n").unwrap();
    assert!(e.init(&["--voice", "off"]).ok);
    assert_eq!(fs::read_to_string(path).unwrap(), "services: {}\n");
}

#[test]
fn another_domain_is_refused() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.started();
    let before = snapshot(&e.dir());
    let out = e.init(&["--domain", "other.example"]);
    assert!(!out.ok);
    for part in ["example.org", "other.example", "passkey", "--change-domain"] {
        assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
    }
    assert_eq!(before, snapshot(&e.dir()));
    // Editing the answers in the folder is no way around it.
    e.edit(
        "harmony-deploy.toml",
        "\"example.org\"",
        "\"other.example\"",
    );
    assert!(!e.run(&["--yes"]).ok);
    // Neither is another sign-in name, which the passkeys are bound to.
    assert!(!e.init(&["--auth-host", "id.example.org"]).ok);
    let out = e.init(&["--domain", "other.example", "--change-domain"]);
    assert!(out.ok, "{}", out.text);
    assert_eq!(e.value("AUTH_HOST"), "auth.other.example");
}

#[test]
fn until_the_first_start_everything_can_change() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    for change in [
        ["--domain", "other.example"],
        ["--auth-host", "id.example.org"],
        ["--project", "chat"],
        ["--storage", "volumes"],
    ] {
        let out = e.init(&change);
        assert!(out.ok, "{change:?}: {}", out.text);
    }
    // Whether volumes are there, only the engine could tell, and there is none here.
    let out = e.init(&["--storage", "volumes", "--domain", "third.example"]);
    assert!(
        !out.ok && out.text.contains("third.example"),
        "{}",
        out.text
    );
}

#[test]
fn another_storage_or_project_is_refused() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.started();
    let out = e.init(&["--storage", "volumes"]);
    assert!(!out.ok && out.text.contains("empty"), "{}", out.text);
    assert!(!e.init(&["--project", "chat"]).ok);
}

/// Compose goes by the project name: with the same one, a second server would replace the first.
#[test]
fn a_second_folder_is_a_second_project() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.started();
    let out = e.init(&["--domain", "other.example"]);
    for part in ["--dir", "ports", "voice.subnet"] {
        assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
    }
    let second = e.tmp.path().join("stacks/My Friends.org");
    assert!(e.init_in(&second, &[]).ok);
    let compose = |dir: &Path| fs::read_to_string(dir.join("compose.yaml")).unwrap();
    assert!(compose(&second).contains("\nname: \"my-friends-org\"\n"));
    // A folder keeps the name it was written with, also when it is moved.
    let moved = e.tmp.path().join("stacks/moved");
    fs::rename(&second, &moved).unwrap();
    let out = e.init_in(&moved, &[]);
    assert!(
        out.ok && out.text.contains("Nothing to change"),
        "{}",
        out.text
    );
    fs::remove_file(moved.join("compose.yaml")).unwrap();
    assert!(e.init_in(&moved, &[]).ok);
    assert!(compose(&moved).contains("\nname: \"my-friends-org\"\n"));
    fs::write(moved.join("data/postgres/PG_VERSION"), "17").unwrap();
    assert!(!e.init_in(&moved, &["--project", "moved"]).ok);
}

/// YAML reads `true` and `123` as something else than a name.
#[test]
fn the_project_name_is_a_string() {
    for name in ["true", "123", "null"] {
        let e = Env::new();
        assert!(e.init(&["--project", name]).ok);
        e.started();
        assert!(
            e.read("compose.yaml")
                .contains(&format!("\nname: \"{name}\"\n"))
        );
        // Written by hand without quotes, it is still the same name.
        e.edit("compose.yaml", &format!("\"{name}\""), name);
        let out = e.init(&["--project", name]);
        assert!(out.ok, "{}", out.text);
        assert!(!e.init(&["--project", "chat"]).ok);
    }
}

#[test]
fn a_folder_that_is_not_ours_is_refused() {
    let e = Env::new();
    fs::create_dir_all(e.dir()).unwrap();
    fs::write(e.dir().join("docker-compose.yml"), "services: {}\n").unwrap();
    let out = e.init(&[]);
    assert!(!out.ok && out.text.contains("not empty"), "{}", out.text);
    assert_eq!(fs::read_dir(e.dir()).unwrap().count(), 1);
}

#[test]
fn lost_secrets_are_not_replaced() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    fs::remove_file(e.dir().join(".env")).unwrap();
    let out = e.init(&[]);
    assert!(!out.ok && out.text.contains("backup"), "{}", out.text);
    assert!(!e.dir().join(".env").exists());
}

/// With named volumes nothing in the folder shows that there is data.
#[test]
fn lost_secrets_are_not_replaced_when_only_the_answers_are_left() {
    let e = Env::new();
    let volumes = ["--storage", "volumes"];
    assert!(e.init(&volumes).ok);
    for name in [".env", "compose.yaml"] {
        fs::remove_file(e.dir().join(name)).unwrap();
    }
    let out = e.init(&volumes);
    assert!(!out.ok && out.text.contains("backup"), "{}", out.text);
    // Answers that somebody put there for a new server are none.
    fs::write(e.dir().join("harmony-deploy.toml"), ANSWERS).unwrap();
    assert!(e.run(&["--yes"]).ok);
}

#[test]
fn an_interrupted_first_write_can_be_repeated() {
    let e = Env::new();
    fs::create_dir_all(e.dir()).unwrap();
    fs::write(e.dir().join(".env.harmony-deploy-tmp"), "half").unwrap();
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    assert!(!e.dir().join(".env.harmony-deploy-tmp").exists());
}

#[test]
fn nothing_is_written_over_a_change_made_meanwhile() {
    let e = Env::new();
    let answers = harmony_deploy::answers::Answers::parse(ANSWERS).unwrap();
    let plan = || harmony_deploy::plan::plan(&e.dir(), &answers, Default::default()).unwrap();
    // Two first runs at once would each make secrets.
    let (first, second) = (plan(), plan());
    harmony_deploy::apply::apply(&first).unwrap();
    let before = snapshot(&e.dir());
    let error = harmony_deploy::apply::apply(&second).unwrap_err();
    assert!(error.0.contains("changed"), "{error}");
    assert_eq!(before, snapshot(&e.dir()));
    // An edit made while the question waits.
    fs::remove_file(e.dir().join("config/caddy/run.sh")).unwrap();
    let plan = plan();
    e.edit(".env", "SFU_PORT=7882", "SFU_PORT=1");
    assert!(harmony_deploy::apply::apply(&plan).is_err());
    assert_eq!(e.value("SFU_PORT"), "1");
}

#[test]
fn two_runs_at_once_do_not_mix() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let folder = fs::File::open(e.dir()).unwrap();
    folder.lock().unwrap();
    let before = snapshot(&e.dir());
    let out = e.init(&["--sfu-port", "7999"]);
    assert!(!out.ok && out.text.contains("Another"), "{}", out.text);
    assert_eq!(before, snapshot(&e.dir()));
    drop(folder);
    assert!(e.init(&["--sfu-port", "7999"]).ok);
}

/// An answers file replaces the saved answers, so what was set with a flag goes back.
#[test]
fn answers_that_go_back_to_their_default_are_named() {
    let e = Env::new();
    assert!(
        e.init(&["--allow-invite-signups", "false", "--sfu-port", "7999"])
            .ok
    );
    let out = e.run(&["--yes", "--turn-port", "3479"]);
    assert!(!out.text.contains("goes back"), "{}", out.text);
    let out = e.init(&["--sfu-port", "7999"]);
    for part in [
        "allow_invite_signups goes back",
        "voice.turn_port goes back",
    ] {
        assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
    }
    assert!(!out.text.contains("sfu_port goes back"), "{}", out.text);
}

#[test]
fn another_administrator_gives_a_warning() {
    let e = Env::new();
    assert!(!e.init(&[]).text.contains("another administrator"));
    let out = e.init(&["--admin-email", "typo@example.com"]);
    assert!(
        out.ok && out.text.contains("another administrator"),
        "{}",
        out.text
    );
}

/// The other files are updated, so the folder does not work before the merge.
#[test]
fn a_conflict_says_not_to_start_yet() {
    let e = Env::new();
    assert!(e.init(&["--voice", "off"]).ok);
    e.edit(".env", "HTTP_PORT=80", "HTTP_PORT=81");
    let out = e.init(&[]);
    assert!(out.ok && out.text.contains("Do not start"), "{}", out.text);
    assert!(!out.text.contains("To start it"), "{}", out.text);
}

#[test]
fn a_linked_file_stays_a_link() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let elsewhere = e.tmp.path().join("compose-elsewhere.yaml");
    fs::rename(e.dir().join("compose.yaml"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, e.dir().join("compose.yaml")).unwrap();
    assert!(e.init(&["--voice", "off"]).ok);
    assert!(e.dir().join("compose.yaml").is_symlink());
    assert!(!fs::read_to_string(&elsewhere).unwrap().contains("coturn"));
}

/// These need root, which the toolchain container has.
#[test]
fn owners() {
    let e = Env::new();
    if fs::metadata(e.tmp.path()).unwrap().uid() != 0 {
        eprintln!("not root: skipped");
        return;
    }
    // Run by root, everything belongs to the owner of the folder.
    fs::create_dir_all(e.dir()).unwrap();
    std::os::unix::fs::chown(e.dir(), Some(1234), Some(1235)).unwrap();
    assert!(e.init(&[]).ok);
    for name in [
        ".env",
        "compose.yaml",
        "config/caddy/Caddyfile",
        "data",
        "data/postgres",
    ] {
        let m = fs::metadata(e.dir().join(name)).unwrap();
        assert_eq!((m.uid(), m.gid()), (1234, 1235), "{name}");
    }
    // Somebody else may not read the secrets, and must not get new ones.
    let answers = e.tmp.path().join("answers.toml");
    for path in [e.tmp.path().to_owned(), e.tmp.path().join("stacks")] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let tool = e.tmp.path().join("harmony-deploy");
    fs::copy(env!("CARGO_BIN_EXE_harmony-deploy"), &tool).unwrap();
    let as_other = |dir: &Path| {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(&tool);
        c.args(["init", "--yes", "--answers"]).arg(&answers);
        run(c.arg("--dir").arg(dir).uid(4321).gid(4321))
    };
    let out = as_other(&e.dir());
    assert!(
        !out.ok && out.text.contains("You may not read"),
        "{}",
        out.text
    );
    let out = as_other(&e.tmp.path().join("stacks/mine"));
    assert!(
        !out.ok && out.text.contains("You may not make"),
        "{}",
        out.text
    );
}

#[test]
fn a_moving_image_tag_gives_a_note() {
    let e = Env::new();
    let note = |image: &str| {
        let out = e.init(&["--dry-run", "--image", image]);
        assert!(out.ok, "{}", out.text);
        out.text.contains("moving tag")
    };
    for image in [
        "ghcr.io/x/harmony-server:main",
        "x/server:latest",
        "localhost:5000/server",
    ] {
        assert!(note(image), "{image}");
    }
    let digest = format!("ghcr.io/x/harmony-server:main@sha256:{}", "0a".repeat(32));
    for image in ["ghcr.io/x/harmony-server:0.3.1", &digest] {
        assert!(!note(image), "{image}");
    }
    assert!(!e.init(&["--image", "x/server@sha256:12"]).ok);
    // The default is one, and says so. The other images are exact versions.
    let out = e.init(&[]);
    assert!(out.text.contains("harmony-server:main"), "{}", out.text);
    assert!(out.text.contains("moving tag"), "{}", out.text);
}

#[test]
fn what_the_admin_has_to_know_is_in_the_output() {
    let e = Env::new();
    let docker = e.init(&["--engine", "docker"]).text;
    // An old AAAA record breaks the certificate, and voice breaks when the address changes.
    for part in ["AAAA", "203.0.113.10 changes"] {
        assert!(docker.contains(part), "no {part} in:\n{docker}");
    }
    let podman = e.init(&["--engine", "podman", "--sfu-port", "7999"]).text;
    for part in ["podman-restart.service", "one address"] {
        assert!(podman.contains(part), "no {part} in:\n{podman}");
        assert!(!docker.contains(part), "{docker}");
    }
    let off = e.init(&["--voice", "off"]).text;
    assert!(!off.contains("203.0.113.10 changes"), "{off}");
    // An edit of a mounted file counts only after a restart.
    e.edit("config/caddy/Caddyfile", "404", "403");
    let out = e.init(&["--voice", "off"]).text;
    assert!(out.contains("compose restart caddy"), "{out}");
}

/// In a container without the folder of the host, the files and their secrets would vanish.
#[test]
fn a_container_needs_the_folder() {
    let e = Env::new();
    let in_container = |args: &[&str]| {
        let answers = e.tmp.path().join("answers.toml");
        let mut c = e.command(&["--yes", "--answers", answers.to_str().unwrap()]);
        run(c.args(args).env("HARMONY_DEPLOY_CONTAINER", "1"))
    };
    let out = in_container(&[]);
    assert!(!out.ok && out.text.contains("-v "), "{}", out.text);
    assert!(!e.dir().exists());
    assert!(in_container(&["--dry-run"]).ok);
    let out = in_container(&["--up"]);
    assert!(!out.ok && out.text.contains("without --up"), "{}", out.text);
}

#[test]
fn flags_win_over_environment_over_answers() {
    let e = Env::new();
    let answers = e.tmp.path().join("answers.toml");
    let mut c = e.command(&["--yes", "--sfu-port", "7001", "--answers"]);
    c.arg(answers);
    c.env("HARMONY_DEPLOY_SFU_PORT", "7002");
    c.env("HARMONY_DEPLOY_ADMIN_EMAIL", "env@example.org");
    let out = run(&mut c);
    assert!(out.ok, "{}", out.text);
    assert_eq!(e.value("SFU_PORT"), "7001");
    assert_eq!(e.value("ADMIN_EMAIL"), "env@example.org");
}

#[test]
fn all_problems_are_reported_at_once() {
    let e = Env::new();
    e.answers("domain = \"https://example.org/\"\n[voice]\npublic_ips = [\"nope\"]\n");
    let out = e.init(&[]);
    assert!(!out.ok);
    for part in ["domain", "admin_email", "public_ips"] {
        assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
    }
    e.answers("domian = \"example.org\"\n");
    let out = e.init(&[]);
    assert!(!out.ok && out.text.contains("domian"), "{}", out.text);
}

#[test]
fn without_yes_nothing_is_written_when_nobody_can_answer() {
    let e = Env::new();
    let answers = e.tmp.path().join("answers.toml");
    let out = e.run(&["--non-interactive", "--answers", answers.to_str().unwrap()]);
    assert!(!out.ok && out.text.contains("--yes"), "{}", out.text);
    assert!(!e.dir().exists());
}

#[test]
fn voice_modes() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    let secret = e.value("TURN_SECRET");
    let compose = e.read("compose.yaml");
    assert!(compose.contains("HARMONY_VOICE_TURN_URLS"));
    assert!(
        e.read("config/coturn/turnserver.conf")
            .contains("denied-peer-ip=0.0.0.0-255.255.255.255")
    );
    assert!(e.read("config/caddy/Caddyfile").contains("{$TURN_HOST}"));
    let out = e.init(&["--voice", "off"]);
    assert!(out.ok, "{}", out.text);
    let compose = e.read("compose.yaml");
    assert!(!compose.contains("coturn") && !compose.contains("SFU_PORT"));
    assert!(compose.contains("HARMONY_VOICE: \"false\""));
    // Files that are no longer used stay, and the secret comes back with voice.
    assert!(e.dir().join("config/coturn/turnserver.conf").exists());
    assert!(e.init(&[]).ok);
    assert_eq!(e.value("TURN_SECRET"), secret);
}

/// A stand-in for docker or podman. It notes what it is asked, and answers from the files
/// `<name>.ps` (one "id folder" line per container) and `<name>.created`.
struct Engine {
    path: PathBuf,
}

impl Engine {
    fn new(e: &Env, name: &str) -> Self {
        let path = e.tmp.path().join(name);
        fs::write(
            &path,
            "#!/bin/sh\n\
             echo \"$*\" >> \"$0.log\"\n\
             case \"$*\" in\n\
             'ps -a '*compose.service*) cat \"$0.services\" 2>/dev/null; exit 0;;\n\
             'logs '*) cat \"$0.logs\" 2>/dev/null; exit 0;;\n\
             esac\n\
             case \"$1 $2\" in\n\
             'ps -a') cat \"$0.ps\" 2>/dev/null; exit 0;;\n\
             'volume ls') cat \"$0.volumes\" 2>/dev/null; exit 0;;\n\
             'inspect -f') cat \"$0.created\"; exit 0;;\n\
             esac\n\
             if [ -f \"$0.fails\" ] && echo \"$*\" | grep -q \"$(cat \"$0.fails\")\"; then exit 1; fi\n\
             [ \"$1\" != compose ] || pwd >> \"$0.pwd\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { path }
    }
    fn answer(&self, what: &str, text: &str) {
        fs::write(format!("{}.{what}", self.path.display()), text).unwrap();
    }
    /// One container of the project, from `folder`, made at `created` (seconds since 1970).
    fn running(&self, folder: &Path, created: u64) {
        self.answer("ps", &format!("0123abcd {}\n", folder.display()));
        self.answer("created", &format!("{created}\n"));
    }
    fn up(&self, e: &Env, args: &[&str]) -> Out {
        e.init(&[&["--up", "--engine", self.path.to_str().unwrap()], args].concat())
    }
    /// What it was asked since the last time, without questions.
    fn calls(&self) -> Vec<String> {
        let log = format!("{}.log", self.path.display());
        let calls = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(log);
        calls
            .lines()
            .filter(|l| {
                !["ps ", "volume ls", "inspect ", "image "]
                    .iter()
                    .any(|q| l.starts_with(q))
            })
            .map(str::to_owned)
            .collect()
    }
}

const LONG_AGO: u64 = 1;
const LATER: u64 = 99_999_999_999;

#[test]
fn up_runs_compose_in_the_folder() {
    let e = Env::new();
    let docker = Engine::new(&e, "docker");
    for args in [&[][..], &["--sfu-port", "7999"]] {
        let out = docker.up(&e, args);
        assert!(out.ok, "{}", out.text);
        assert_eq!(docker.calls(), ["compose up -d --remove-orphans"]);
        docker.running(&e.dir(), LONG_AGO);
    }
    let pwd = fs::read_to_string(e.tmp.path().join("docker.pwd")).unwrap();
    assert!(pwd.lines().all(|l| l.ends_with("stacks/harmony")), "{pwd}");
    // The printed command does the same: without the last part, coturn would stay.
    let out = e.init(&["--voice", "off", "--engine", "docker"]);
    assert!(
        out.text.contains("docker compose up -d --remove-orphans\n"),
        "{}",
        out.text
    );
}

/// podman-compose 1.6 removes too much when it replaces the containers of a running stack.
#[test]
fn podman_stops_an_older_stack_first() {
    let e = Env::new();
    let podman = Engine::new(&e, "podman");
    let (check, down, up) = (
        "compose config -q",
        "compose down --remove-orphans",
        "compose up -d",
    );
    assert!(podman.up(&e, &[]).ok);
    assert_eq!(podman.calls(), [up]);
    // Made after the files: nothing to replace.
    podman.running(&e.dir(), LATER);
    assert!(podman.up(&e, &[]).ok);
    assert_eq!(podman.calls(), [up]);
    // Older than the files, also when the files were written by an earlier run.
    podman.running(&e.dir(), LONG_AGO);
    for args in [&["--voice", "off"][..], &["--voice", "off"]] {
        let out = podman.up(&e, args);
        assert!(out.ok, "{}", out.text);
        assert_eq!(podman.calls(), [check, down, up]);
    }
    // An own override file counts too.
    let hour = std::time::Duration::from_secs(3600);
    let now = std::time::SystemTime::now();
    let made = now.duration_since(std::time::UNIX_EPOCH).unwrap() + hour;
    podman.running(&e.dir(), made.as_secs());
    let over = fs::File::create(e.dir().join("compose.override.yaml")).unwrap();
    assert!(podman.up(&e, &["--voice", "off"]).ok);
    assert_eq!(podman.calls(), [up]);
    over.set_modified(now + 2 * hour).unwrap();
    assert!(podman.up(&e, &["--voice", "off"]).ok);
    assert_eq!(podman.calls(), [check, down, up]);
    // The printed steps are the same.
    let out = e.init(&["--engine", "podman"]);
    for part in [down, up] {
        assert!(
            out.text.contains(&format!("podman {part}\n")),
            "{}",
            out.text
        );
    }
}

/// The server that runs stays up when the new one could not start.
#[test]
fn podman_checks_before_it_stops() {
    let e = Env::new();
    let podman = Engine::new(&e, "podman");
    assert!(podman.up(&e, &[]).ok);
    podman.calls();
    podman.running(&e.dir(), LONG_AGO);
    podman.answer("fails", "config -q");
    let out = podman.up(&e, &["--sfu-port", "7999"]);
    assert!(
        !out.ok && out.text.contains("still running"),
        "{}",
        out.text
    );
    // An image that is not here and cannot be fetched.
    podman.answer("fails", "harmony-server");
    let out = podman.up(&e, &["--sfu-port", "7999"]);
    assert!(
        !out.ok && out.text.contains("still running"),
        "{}",
        out.text
    );
    let calls = podman.calls();
    assert!(
        calls
            .iter()
            .any(|c| c == "pull ghcr.io/harmony-federated-chat/harmony-server:main")
    );
    assert!(
        calls
            .iter()
            .all(|c| !c.contains("down") && !c.contains(" up"))
    );
    podman.answer("fails", "nothing");
    let out = podman.up(&e, &["--sfu-port", "7999"]);
    assert!(out.ok, "{}", out.text);
    assert!(!podman.calls().iter().any(|c| c.starts_with("pull")));
}

#[test]
fn up_does_not_replace_the_stack_of_another_folder() {
    for name in ["docker", "podman"] {
        let e = Env::new();
        let engine = Engine::new(&e, name);
        let other = e.tmp.path().join("other/harmony");
        fs::create_dir_all(&other).unwrap();
        engine.running(&other, LONG_AGO);
        let out = engine.up(&e, &[]);
        assert!(!out.ok, "{}", out.text);
        for part in ["other/harmony", "--project"] {
            assert!(out.text.contains(part), "no {part} in:\n{}", out.text);
        }
        assert!(engine.calls().is_empty() && !e.dir().exists());
        // The same folder by another name is the same.
        fs::create_dir_all(e.tmp.path().join("stacks")).unwrap();
        let link = e.tmp.path().join("link");
        std::os::unix::fs::symlink(e.tmp.path().join("stacks"), &link).unwrap();
        engine.running(&link.join("harmony"), LATER);
        assert!(e.init(&[]).ok);
        let out = engine.up(&e, &[]);
        assert!(out.ok, "{}", out.text);
    }
}

#[test]
fn a_new_server_does_not_take_over_old_volumes() {
    let e = Env::new();
    let docker = Engine::new(&e, "docker");
    docker.answer("volumes", "harmony_postgres-data\n");
    let volumes = ["--storage", "volumes"];
    let out = docker.up(&e, &volumes);
    assert!(
        !out.ok && out.text.contains("harmony_postgres-data"),
        "{}",
        out.text
    );
    assert!(docker.calls().is_empty() && !e.dir().exists());
    assert!(e.init(&volumes).ok);
    assert!(docker.up(&e, &volumes).ok);
}

#[test]
fn turn_without_a_certificate_has_no_tls() {
    let e = Env::new();
    e.answers(&format!(
        "{ANSWERS}\n[voice.certificate]\nsource = \"none\"\n"
    ));
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    assert!(!out.text.contains("5349/tcp"), "{}", out.text);
    let compose = e.read("compose.yaml");
    assert!(compose.contains("  coturn:") && compose.contains("turn:${TURN_HOST"));
    assert!(
        !compose.contains("turns:")
            && !compose.contains("turn-cert")
            && !compose.contains("TURNS_PORT")
    );
    assert!(!e.read("config/caddy/Caddyfile").contains("TURN_HOST"));
    e.answers(&format!(
        "{ANSWERS}\n[voice.certificate]\nsource = \"files\"\ncertificate = \"/a\"\nkey = \"/b\"\n"
    ));
    assert!(e.init(&[]).ok);
    let compose = e.read("compose.yaml");
    assert!(compose.contains("turns:") && compose.contains("  turn-certificate:"));
    assert!(!e.read("config/caddy/Caddyfile").contains("TURN_HOST"));
}

#[test]
fn the_administrators_chosen_names() {
    let e = Env::new();
    let out = e.init(&[
        "--admin-username",
        "Kim",
        "--admin-display-name",
        "Kim O'Brien #1",
    ]);
    assert!(out.ok, "{}", out.text);
    assert_eq!(e.value("ADMIN_USERNAME"), "kim");
    assert_eq!(e.value("ADMIN_DISPLAY_NAME"), "\"Kim O'Brien #1\"");
    let compose = e.read("compose.yaml");
    assert!(compose.contains("      ADMIN_USERNAME: ${ADMIN_USERNAME:-}\n"));
    assert!(compose.contains("      ADMIN_DISPLAY_NAME: ${ADMIN_DISPLAY_NAME:-}\n"));
    assert!(
        out.text.contains("Your address: kim@example.org"),
        "{}",
        out.text
    );
    // Before the server has said the name, the email is the sure one.
    let new_link = "compose exec pocket-id /app/pocket-id one-time-access-token admin@example.org";
    assert!(out.text.contains(new_link), "{}", out.text);
    assert!(
        e.read("harmony-deploy.toml")
            .contains("admin_username = \"kim\"")
    );
    let before = snapshot(&e.dir());
    assert!(e.run(&["--yes"]).ok);
    assert_eq!(snapshot(&e.dir()), before);
}

#[test]
fn without_a_chosen_name_the_email_gives_one() {
    let e = Env::new();
    e.answers(&ANSWERS.replace("admin@", "Kim.Larsen+x@"));
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    // A new server is always told one.
    assert_eq!(e.value("ADMIN_USERNAME"), "kim.larsenx");
    assert!(!e.read(".env").contains("ADMIN_DISPLAY_NAME"));
    let address = "Your address: kim.larsenx@example.org";
    assert!(out.text.contains(address), "{}", out.text);
}

#[test]
fn bad_administrator_names_are_refused() {
    let e = Env::new();
    for (flag, value) in [
        ("--admin-username", "kim@example.org"),
        ("--admin-username", "kim larsen"),
        ("--admin-username", "_kim"),
        ("--admin-username", "abcdefghijklmnopqrstuvwxyzabcdefg"),
        ("--admin-display-name", "a $HOME"),
        ("--admin-display-name", "a \"b\""),
        ("--admin-display-name", "a\nADMIN_EMAIL=x"),
        // A no-break space only.
        ("--admin-display-name", "\u{a0}"),
    ] {
        let out = e.init(&[flag, value]);
        let field = flag.trim_start_matches("--").replace('-', "_");
        assert!(
            !out.ok && out.text.contains(&field),
            "{value}: {}",
            out.text
        );
        assert!(!e.dir().exists());
    }
}

/// As if the server had said that its administrator is there.
fn made(e: &Env, username: &str, email: &str) {
    let text = format!("username={username}\nemail={email}\n");
    fs::write(e.dir().join("administrator.txt"), text).unwrap();
}

/// The files as a version from before the names wrote them.
fn as_before_the_names(e: &Env) {
    let ours = |l: &&str| {
        ![
            "ADMIN_USERNAME",
            "ADMIN_DISPLAY_NAME",
            "# The administrator's account",
        ]
        .iter()
        .any(|w| l.contains(w))
    };
    for name in [".env", "compose.yaml"] {
        let text = e.read(name);
        let (_, body) = harmony_deploy::managed::split(&text).unwrap();
        let body: String = body
            .lines()
            .filter(ours)
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(e.dir().join(name), harmony_deploy::managed::wrap(&body)).unwrap();
    }
    let toml = e.read("harmony-deploy.toml");
    let toml: String = toml
        .lines()
        .filter(|l| !l.starts_with("admin_username"))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(e.dir().join("harmony-deploy.toml"), toml).unwrap();
}

#[test]
fn the_names_are_locked_once_the_administrator_is_there() {
    let e = Env::new();
    assert!(e.init(&["--admin-username", "kim"]).ok);
    assert!(e.init(&["--admin-username", "lee"]).ok, "not started yet");
    e.started();
    // Started, and the server has not said that the account is there.
    let out = e.init(&["--admin-username", "mo"]);
    assert!(out.ok, "{}", out.text);
    assert_eq!(e.value("ADMIN_USERNAME"), "mo");
    made(&e, "mo", "admin@example.org");
    let before = snapshot(&e.dir());
    let out = e.init(&["--admin-username", "kim"]);
    assert!(!out.ok, "{}", out.text);
    assert!(
        out.text.contains("Your address cannot be changed"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Pocket ID"), "{}", out.text);
    let out = e.init(&["--admin-display-name", "Kim"]);
    assert!(!out.ok && out.text.contains("Pocket ID"), "{}", out.text);
    assert_eq!(snapshot(&e.dir()), before);
    // Written by hand in capitals, it is still the same.
    e.edit(".env", "ADMIN_USERNAME=mo", "ADMIN_USERNAME=Mo");
    let out = e.init(&["--admin-username", "mo"]);
    assert!(out.ok, "{}", out.text);
}

#[test]
fn a_server_from_before_the_names_is_left_alone() {
    let e = Env::new();
    assert!(e.init(&[]).ok);
    e.started();
    as_before_the_names(&e);
    let before = snapshot(&e.dir());
    let out = e.init(&[]);
    assert!(out.ok, "{}", out.text);
    assert_eq!(snapshot(&e.dir()), before);
    let out = e.init(&["--admin-username", "kim"]);
    assert!(
        !out.ok && out.text.contains("not chosen here"),
        "{}",
        out.text
    );
    assert_eq!(snapshot(&e.dir()), before);
    let out = e.init(&["--allow-invite-signups", "false"]);
    assert!(out.ok, "{}", out.text);
    assert!(!e.read(".env").contains("ADMIN_USERNAME"));
    assert!(
        out.text.contains("username is seen in Pocket ID"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Your address:"), "{}", out.text);
    let new_link = "one-time-access-token admin@example.org";
    assert!(out.text.contains(new_link), "{}", out.text);
}

const LOG_START: &str = "WARN identity provider setup starting\n";

/// An engine whose Harmony has written `log`.
fn server(e: &Env, log: &str) -> Engine {
    let engine = Engine::new(e, "docker");
    let harmony = format!("c1|running|harmony|{}\n", e.dir().display());
    engine.answer("services", &harmony);
    engine.answer("logs", log);
    engine
}

#[test]
fn a_start_without_an_administrator_ends_badly_and_another_name_works() {
    let e = Env::new();
    let why = "cannot create the administrator: the username \"kim\" is taken or reserved";
    let engine = server(&e, &format!("{LOG_START}WARN ADMIN FAILED: {why}\n"));
    let out = engine.up(&e, &["--admin-username", "kim"]);
    assert!(!out.ok, "{}", out.text);
    assert!(out.text.contains(why), "{}", out.text);
    assert!(out.text.contains("--admin-username <name>"), "{}", out.text);
    assert!(!out.text.contains("one-time-access-token"), "{}", out.text);
    assert!(!out.text.contains("Your address"), "{}", out.text);
    assert!(!e.dir().join("administrator.txt").exists());
    e.started();
    engine.answer(
        "logs",
        &format!("{LOG_START}WARN ADMIN READY: username=kim2\n"),
    );
    let out = engine.up(&e, &["--admin-username", "kim2"]);
    assert!(out.ok, "{}", out.text);
    assert!(
        out.text.contains("Your address: kim2@example.org"),
        "{}",
        out.text
    );
    assert!(e.read("administrator.txt").contains("username=kim2\n"));
    let out = engine.up(&e, &["--admin-username", "kim3"]);
    assert!(
        !out.ok && out.text.contains("cannot be changed"),
        "{}",
        out.text
    );
}

#[test]
fn the_name_the_server_made_is_the_one_shown() {
    let e = Env::new();
    let engine = server(
        &e,
        &format!("{LOG_START}WARN ADMIN READY: username=you.x\n"),
    );
    let out = engine.up(&e, &["--admin-username", "kim"]);
    assert!(out.ok, "{}", out.text);
    for said in [
        "You chose the username kim",
        "Your address: you.x@example.org",
        "one-time-access-token you.x",
    ] {
        assert!(out.text.contains(said), "no {said:?} in:\n{}", out.text);
    }
    // Later runs use what the server said.
    e.started();
    let out = e.init(&["--allow-invite-signups", "false"]);
    assert!(
        out.text.contains("Your address: you.x@example.org"),
        "{}",
        out.text
    );
    // Another email: that account is not this one.
    let out = e.init(&["--admin-email", "boss@example.org"]);
    assert!(out.ok, "{}", out.text);
    assert!(!out.text.contains("Your address:"), "{}", out.text);
    let new_link = "one-time-access-token boss@example.org";
    assert!(out.text.contains(new_link), "{}", out.text);
}

#[test]
fn a_server_that_says_nothing_gets_no_guessed_address() {
    let e = Env::new();
    // What an earlier start said does not count.
    let engine = server(&e, &format!("WARN ADMIN READY: username=old\n{LOG_START}"));
    let out = engine.up(&e, &["--admin-username", "kim"]);
    assert!(out.ok, "{}", out.text);
    assert!(
        out.text.contains("username is seen in Pocket ID"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Your address"), "{}", out.text);
    let new_link = "one-time-access-token admin@example.org";
    assert!(out.text.contains(new_link), "{}", out.text);
    assert!(!e.dir().join("administrator.txt").exists());
}
