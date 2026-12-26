// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `--up`: runs docker or podman.

use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harmony_deploy::plan::Plan;
use harmony_deploy::{Error, Result, env_file, render};
use rustix::process::{Pid, Signal, kill_process_group};

use crate::maintain::CANCEL;

pub struct Engine {
    program: String,
}

struct Container {
    id: String,
    /// The folder compose made it from, if the engine knows.
    folder: String,
}

impl Engine {
    /// `program`, or the one that is installed.
    pub fn new(program: Option<String>) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let installed = |name: &&str| std::env::split_paths(&path).any(|d| d.join(name).is_file());
        Self {
            program: program.unwrap_or_else(|| {
                let found = ["docker", "podman"].into_iter().find(installed);
                found.unwrap_or("docker").to_owned()
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.program
    }

    /// podman-compose 1.6 removes the whole stack when it replaces one container with
    /// `up --remove-orphans`, and then waits forever. So older containers have to go first.
    pub fn is_podman(&self) -> bool {
        Path::new(&self.program)
            .file_name()
            .is_some_and(|name| name == "podman")
    }

    /// Compose goes by the project name: `up` would replace the containers of another folder
    /// with the same name, and open its volumes.
    pub fn check_project(&self, plan: &Plan) -> Result<()> {
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
        let dir = real(&plan.dir);
        let other = self
            .containers(&plan.project)?
            .into_iter()
            .find(|c| !c.folder.is_empty() && real(Path::new(&c.folder)) != dir);
        let taken = if let Some(other) = other {
            format!("the containers from {}", other.folder)
        } else {
            let there = if plan.new_volumes.is_empty() {
                String::new()
            } else {
                self.ask(&["volume", "ls", "-q"])?
            };
            match there
                .lines()
                .find(|v| plan.new_volumes.iter().any(|n| n == v))
            {
                Some(volume) => format!("the volume {volume}"),
                None => return Ok(()),
            }
        };
        Err(Error(format!(
            "There is already a stack called {0}: {taken}. Nothing was changed.\n\
             Starting this one would replace it. For a second server, choose another name with \
             --project.\n\
             If you moved the folder, remove the old containers first: {1} compose -p {0} down",
            plan.project, self.program
        )))
    }

    /// Starts the stack, or brings a running one up to date with its files.
    pub fn up(&self, plan: &Plan) -> Result<()> {
        let dir = &plan.dir;
        if !self.is_podman() {
            // Compose cannot change a network that containers with other names are still on.
            if self.has_other_names(plan)? {
                self.check_new_version(dir).map_err(still_running)?;
                return self.replace(dir, &["up", "-d", "--remove-orphans"]);
            }
            return self.compose(dir, &["up", "-d", "--remove-orphans"], true);
        }
        if self.is_older_than_files(plan)? {
            self.check_new_version(dir).map_err(still_running)?;
            return self.replace(dir, &["up", "-d"]);
        }
        self.compose(dir, &["up", "-d"], true)
    }

    /// Between the two the server is away, so nothing stops them.
    fn replace(&self, dir: &Path, up: &[&str]) -> Result<()> {
        self.compose(dir, &["down", "--remove-orphans"], false)?;
        self.compose(dir, up, false)
    }

    /// What can be known before the server is stopped.
    fn check_new_version(&self, dir: &Path) -> Result<()> {
        self.compose(dir, &["config", "-q"], true)?;
        for image in images(dir) {
            let mut there = if self.is_podman() {
                self.command(&["image", "exists", &image])
            } else {
                self.command(&["image", "inspect", &image])
            };
            there.command.stdout(Stdio::null()).stderr(Stdio::null());
            let there = there.command.status().map_err(|e| there.error(&e))?;
            if !there.success() {
                say!("Fetching {image}");
                if !self.command(&["pull", &image]).status(true)?.success() {
                    return Err(Error(format!("Could not fetch {image}.")));
                }
            }
        }
        Ok(())
    }

    fn containers(&self, project: &str) -> Result<Vec<Container>> {
        let list = self.ask(&[
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={project}"),
            "--format",
            "{{.ID}} {{.Label \"com.docker.compose.project.working_dir\"}}",
        ])?;
        Ok(list
            .lines()
            .map(|line| {
                let (id, folder) = line.split_once(' ').unwrap_or((line, ""));
                Container {
                    id: id.to_owned(),
                    folder: folder.trim().to_owned(),
                }
            })
            .collect())
    }

    /// Whether the stack has any containers, running or not.
    pub fn has_containers(&self, plan: &Plan) -> Result<bool> {
        Ok(!self.containers(&plan.project)?.is_empty())
    }

    /// Whether there is a container of a service that had another name with the proxy of before.
    fn has_other_names(&self, plan: &Plan) -> Result<bool> {
        let services = self.ask(&[
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={}", plan.project),
            "--format",
            "{{.Label \"com.docker.compose.service\"}}",
        ])?;
        let shared = format!("{}-server", plan.project);
        Ok(services
            .lines()
            .map(str::trim)
            .any(|s| (s == "harmony" || s == shared) && s != plan.harmony_service))
    }

    /// Whether a container was made before the files were last changed, in this run or before.
    fn is_older_than_files(&self, plan: &Plan) -> Result<bool> {
        let containers = self.containers(&plan.project)?;
        if containers.is_empty() {
            return Ok(false);
        }
        let mut args = vec!["inspect", "-f", "{{.Created.Unix}}"];
        args.extend(containers.iter().map(|c| c.id.as_str()));
        let created = self.ask(&args)?;
        let oldest = created.lines().filter_map(|l| l.trim().parse().ok()).min();
        Ok(oldest.unwrap_or(0) <= newest_change(&plan.dir))
    }

    fn command(&self, args: &[&str]) -> Run {
        let mut command = Command::new(&self.program);
        command.args(args);
        harmony_deploy::ops::only_the_files_count(&mut command);
        Run {
            command,
            program: self.program.clone(),
        }
    }

    /// The output of a question.
    fn ask(&self, args: &[&str]) -> Result<String> {
        let mut run = self.command(args);
        run.command.stderr(Stdio::inherit());
        let out = run.command.output().map_err(|e| run.error(&e))?;
        if !out.status.success() {
            return Err(Error(format!(
                "{} {} failed. Read its message above.",
                self.program, args[0]
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `can_stop`: whether Ctrl-C ends it.
    fn compose(&self, dir: &Path, args: &[&str], can_stop: bool) -> Result<()> {
        say!("Running: {} compose {}", self.program, args.join(" "));
        let mut run = self.command(&["compose"]);
        run.command.args(args).current_dir(dir);
        if run.status(can_stop)?.success() {
            Ok(())
        } else {
            Err(Error(format!(
                "{} compose {} failed. Read its message above, then run again with --up.",
                self.program, args[0]
            )))
        }
    }
}

fn still_running(e: Error) -> Error {
    Error(format!(
        "{e}\nThe files are written, but the server is still running with the old ones."
    ))
}

struct Run {
    command: Command,
    program: String,
}

impl Run {
    /// Runs it in a group of its own: a terminal that goes away does not take it along, and an
    /// output that is closed does not end it. Ctrl-C reaches it through us.
    fn status(&mut self, can_stop: bool) -> Result<ExitStatus> {
        self.command.process_group(0).stdin(Stdio::null());
        let relay = !std::io::stdout().is_terminal() || !std::io::stderr().is_terminal();
        if relay {
            self.command.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        let mut child = self.command.spawn().map_err(|e| self.error(&e))?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        std::thread::scope(|s| {
            s.spawn(|| pass_on(out, std::io::stdout()));
            s.spawn(|| pass_on(err, std::io::stderr()));
            let mut told = false;
            loop {
                if let Some(status) = child.try_wait().map_err(|e| self.error(&e))? {
                    return Ok(status);
                }
                if can_stop && !told && CANCEL.load(Ordering::Relaxed) {
                    told = true;
                    if let Some(pid) = Pid::from_raw(child.id().cast_signed()) {
                        let _ = kill_process_group(pid, Signal::TERM);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    }

    fn error(&self, e: &std::io::Error) -> Error {
        Error(format!(
            "Could not run {}: {e}\nInstall it, or choose another with --engine.",
            self.program
        ))
    }
}

/// Reads all of it, also when nobody wants it any more.
fn pass_on(from: Option<impl Read>, mut to: impl Write) {
    let mut buffer = [0; 4096];
    let Some(mut from) = from else { return };
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        let _ = to.write_all(&buffer[..n]).and_then(|()| to.flush());
    }
}

/// The images in the compose files, as far as they can be read without compose.
fn images(dir: &Path) -> Vec<String> {
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    let env = env_file::parse(&read(render::ENV));
    let files = read(render::COMPOSE) + &read("compose.override.yaml");
    files
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|i| i.trim().trim_matches(['"', '\'']))
        .filter_map(|image| match image {
            "${HARMONY_IMAGE:?}" => env.get("HARMONY_IMAGE").cloned(),
            i if i.contains('$') => None,
            i => Some(i.to_owned()),
        })
        .collect()
}

/// When a file the stack is made from was last changed, in seconds since 1970.
fn newest_change(dir: &Path) -> u64 {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut left: Vec<PathBuf> = [
        render::ENV,
        render::COMPOSE,
        "compose.override.yaml",
        "config",
    ]
    .map(|f| dir.join(f))
    .into();
    while let Some(path) = left.pop() {
        if let Ok(entries) = fs::read_dir(&path) {
            left.extend(entries.flatten().map(|e| e.path()));
        } else if let Ok(changed) = fs::metadata(&path).and_then(|m| m.modified()) {
            newest = newest.max(changed);
        }
    }
    newest.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
