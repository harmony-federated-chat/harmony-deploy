// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Runs docker or podman without a word on the screen: what they say comes back in the error.
//! Secrets are given in the environment, never on the command line.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use super::{Context, Stack};
use crate::answers::{self, Storage};
use crate::{Error, Result, managed, render};

/// Something that hangs must not hang forever.
pub(crate) const LIMIT: Duration = Duration::from_secs(600);
pub(crate) const TOO_LONG: &str = "did not end in time";

pub(crate) struct Engine<'a> {
    program: String,
    cancel: Option<&'a AtomicBool>,
    hidden: Vec<String>,
}

/// An engine that did not say what it has, while no other one is known to have the server.
pub(crate) struct Refused {
    pub program: String,
    /// In its own words.
    pub why: Error,
    /// The other ones that are installed.
    others: Vec<String>,
}

impl Refused {
    pub fn advice(&self) -> Error {
        let Some(other) = self.others.first() else {
            return Error(self.why.0.clone());
        };
        Error(format!(
            "{}\n{program} and {other} are both installed, and it cannot be told whether {program} \
             runs this server. Nothing was changed.\nSolve that first, for example run this as the \
             user who runs the server, or with sudo. If the server is run with {other}, say so with \
             --engine {other}.",
            self.why,
            program = self.program,
        ))
    }
}

/// Whether harmony-deploy's files are in `dir`, or what it leaves when it is cut off.
pub(crate) fn has_server(dir: &Path) -> bool {
    let ours = |name: &str| {
        let text = crate::plan::read(&dir.join(name));
        text.map_or(true, |t| t.is_some_and(|t| managed::is_ours(&t)))
    };
    [answers::FILE, super::unfinished::FILE]
        .iter()
        .any(|f| dir.join(f).symlink_metadata().is_ok())
        || ours(render::COMPOSE)
        || ours(render::ENV)
}

/// The names of the programs that are installed.
pub(crate) fn installed() -> Vec<&'static str> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let there = |name: &&str| std::env::split_paths(&path).any(|d| d.join(name).is_file());
    ["docker", "podman"].into_iter().filter(there).collect()
}

pub(crate) struct Container {
    pub id: String,
    pub running: bool,
    pub service: String,
    /// The folder compose made it from, if the engine knows.
    pub folder: String,
}

impl Container {
    pub fn is_from(&self, dir: &Path) -> bool {
        is_from(&self.folder, dir)
    }
}

/// Whether compose made a container from `dir`, as far as `folder`, its label, tells.
pub(crate) fn is_from(folder: &str, dir: &Path) -> bool {
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    folder.is_empty() || real(Path::new(folder)) == real(dir)
}

/// What a program says, if it ends well and within `limit`: for a look around the machine.
pub(crate) fn ask_within(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let engine = Engine {
        program: program.to_owned(),
        cancel: None,
        hidden: Vec::new(),
    };
    engine.call(args).limit(limit).output().ok()
}

impl<'a> Engine<'a> {
    pub fn named(cx: &Context<'a>, program: &str) -> Self {
        Self::new(cx, cx.engine.unwrap_or(program))
    }

    fn new(cx: &Context<'a>, program: &str) -> Self {
        Self {
            program: program.to_owned(),
            cancel: Some(cx.cancel),
            hidden: Vec::new(),
        }
    }

    /// The one that was asked for, and all that are installed.
    pub fn all(cx: &Context<'a>) -> Vec<Self> {
        let installed = installed()
            .into_iter()
            .filter(|name| Some(*name) != cx.engine);
        let all = cx.engine.into_iter().chain(installed);
        all.map(|name| Self::new(cx, name)).collect()
    }

    /// The engine to use for the stack called `project` in `dir`. When several are installed: the
    /// one that has the stack's containers, or else the one with its volumes. When none has it and
    /// one did not say what it has, a server that is there stops here, and a new folder takes the
    /// first that answers.
    pub fn with_project(cx: &Context<'a>, dir: &Path, project: &str) -> Result<Self> {
        Self::choose(cx, dir, project, LIMIT).map_err(|refused| refused.advice())
    }

    /// The same, but each engine has only `limit` to say what it has, and the one that did not
    /// is given by itself.
    pub fn choose(
        cx: &Context<'a>,
        dir: &Path,
        project: &str,
        limit: Duration,
    ) -> std::result::Result<Self, Box<Refused>> {
        if let Some(program) = cx.engine {
            return Ok(Self::new(cx, program));
        }
        let mut installed = Self::all(cx);
        let mut best = 0;
        if installed.len() > 1 {
            let lists: Vec<_> = installed.iter().map(|e| e.list(project, limit)).collect();
            let containers = |here: bool| {
                lists.iter().position(|l| {
                    l.as_ref()
                        .is_ok_and(|l| l.iter().any(|c| !here || c.is_from(dir)))
                })
            };
            best = if let Some(found) = containers(true) {
                found
            } else {
                // Volumes of this name are not those of a server that keeps its data in the folder.
                let bind = matches!(Stack::find(dir), Ok(Some(s)) if s.storage == Storage::Bind);
                let volumes: Vec<_> = installed
                    .iter()
                    .zip(&lists)
                    .map(|(e, list)| match list {
                        Ok(_) if !bind => e.volumes_of(project, limit),
                        _ => Ok(false),
                    })
                    .collect();
                let with_volumes = volumes.iter().position(|v| matches!(v, Ok(true)));
                let failed = lists
                    .iter()
                    .zip(&volumes)
                    .enumerate()
                    .find_map(|(i, both)| {
                        let why = both.0.as_ref().err().or(both.1.as_ref().err())?;
                        Some((i, why.0.clone()))
                    });
                match failed {
                    None => containers(false).or(with_volumes).unwrap_or(0),
                    Some((i, why)) => match with_volumes {
                        Some(found) => found,
                        None if has_server(dir) => {
                            let program = installed.remove(i).program;
                            return Err(Box::new(Refused {
                                program,
                                why: Error(why),
                                others: installed.into_iter().map(|e| e.program).collect(),
                            }));
                        }
                        None => containers(false)
                            .or_else(|| lists.iter().position(Result::is_ok))
                            .unwrap_or(0),
                    },
                }
            };
        }
        installed.into_iter().nth(best).ok_or_else(|| {
            Box::new(Refused {
                program: "docker".into(),
                why: Error(
                    "Neither docker nor podman is installed here. If you have it somewhere else, \
                     give its path with --engine."
                        .into(),
                ),
                others: Vec::new(),
            })
        })
    }

    pub fn name(&self) -> &str {
        &self.program
    }

    pub fn is_podman(&self) -> bool {
        Path::new(&self.program)
            .file_name()
            .is_some_and(|name| name == "podman")
    }

    /// What tells it from the engine of another user or another machine.
    pub fn place(&self) -> Result<String> {
        let what = if self.is_podman() {
            "{{.Store.GraphRoot}}"
        } else {
            "{{.ID}}"
        };
        let said = self.ask(&["info", "--format", what])?;
        // Docker's client also answers when it does not reach the engine.
        if said.trim().is_empty() {
            return Err(Error(format!(
                "{} info does not say which engine this is.",
                self.name()
            )));
        }
        Ok(said.trim().to_owned())
    }

    pub fn hide(&mut self, secrets: Vec<String>) {
        self.hidden.extend(secrets);
    }

    /// The same one, for what has to be done also after somebody pressed Ctrl-C.
    pub fn to_the_end(&self) -> Engine<'static> {
        Engine {
            program: self.program.clone(),
            cancel: None,
            hidden: self.hidden.clone(),
        }
    }

    pub fn call(&self, args: &[&str]) -> Call<'_> {
        let mut command = Command::new(&self.program);
        command.args(args).env("NO_COLOR", "1");
        super::only_the_files_count(&mut command);
        Call {
            engine: self,
            what: args.iter().take(2).copied().collect::<Vec<_>>().join(" "),
            command,
            limit: Some(LIMIT),
        }
    }

    pub fn ask(&self, args: &[&str]) -> Result<String> {
        self.call(args).output()
    }

    pub fn compose(&self, dir: &Path, args: &[&str]) -> Call<'_> {
        let mut all = vec!["compose"];
        all.extend(args);
        self.call(&all).folder(dir)
    }

    pub fn containers(&self, project: &str) -> Result<Vec<Container>> {
        self.list(project, LIMIT)
    }

    fn list(&self, project: &str, limit: Duration) -> Result<Vec<Container>> {
        let list = self.call(&[
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={project}"),
            "--format",
            "{{.ID}}|{{.State}}|{{.Label \"com.docker.compose.service\"}}|\
             {{.Label \"com.docker.compose.project.working_dir\"}}",
        ]);
        let list = list.limit(limit).output()?;
        Ok(list
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(4, '|').map(|p| p.trim().to_owned());
                Some(Container {
                    id: parts.next().filter(|id| !id.is_empty())?,
                    running: parts.next()? == "running",
                    service: parts.next()?,
                    folder: parts.next()?,
                })
            })
            .collect())
    }

    /// The environment of a container, as `KEY=value`.
    pub fn variables(&self, container: &str) -> Result<Vec<String>> {
        let format = "{{range .Config.Env}}{{println .}}{{end}}";
        let text = self.ask(&["container", "inspect", "-f", format, container])?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    pub fn has_volume(&self, name: &str) -> Result<bool> {
        Ok(self
            .ask(&["volume", "ls", "-q"])?
            .lines()
            .any(|v| v == name))
    }

    /// Whether there are volumes that compose made for this stack.
    pub fn has_volumes_of(&self, project: &str) -> Result<bool> {
        self.volumes_of(project, LIMIT)
    }

    fn volumes_of(&self, project: &str, limit: Duration) -> Result<bool> {
        let names = render::volume_names(project);
        let all = self.call(&["volume", "ls", "-q"]).limit(limit).output()?;
        Ok(all.lines().any(|v| names.iter().any(|n| n == v.trim())))
    }

    pub fn has_image(&self, name: &str) -> bool {
        self.ask(&["image", "inspect", "-f", "{{.Id}}", name])
            .is_ok()
    }

    /// Where a container that may end at once writes its log. In the journal, the default of many
    /// machines, its last words get lost.
    pub fn log_driver(&self) -> &'static str {
        if self.is_podman() {
            "k8s-file"
        } else {
            "json-file"
        }
    }

    /// The last lines a container wrote.
    pub fn log(&self, container: &str) -> String {
        self.last_lines(container, "15")
    }

    pub fn last_lines(&self, container: &str, lines: &str) -> String {
        let mut out = Vec::new();
        let call = self.call(&["logs", "--tail", lines, container]);
        let said = call.run(&mut io::empty(), &mut out).unwrap_or_default();
        let mut text = String::from_utf8_lossy(&out).into_owned() + &said;
        for secret in &self.hidden {
            text = text.replace(secret.as_str(), "***");
        }
        text.lines().map(|l| format!("  {l}\n")).collect()
    }

    /// Fetches an image. An image of a private registry says how to log in.
    pub fn pull(&self, image: &str) -> Result<()> {
        // It shows how far it is, on its own terms: a slow line may take long.
        let Err(e) = self.call(&["pull", "-q", image]).no_limit().output() else {
            return Ok(());
        };
        let text = e.0.to_lowercase();
        let login = [
            "unauthorized",
            "denied",
            "authentication required",
            "403",
            "401",
        ];
        if login.iter().any(|w| text.contains(w)) {
            let registry = registry(image);
            return Err(Error(format!(
                "Could not fetch {image}: {registry} wants a login, or the image does not exist.\n\
                 Log in as the user you run harmony-deploy with, then run it again:\n  \
                 {} login {registry}\n{}",
                self.program, e.0
            )));
        }
        Err(Error(format!("Could not fetch {image}.\n{}", e.0)))
    }

    /// Starts to remove what it holds when it goes out of scope.
    pub fn temporary(&self) -> Temporary {
        Temporary {
            engine: self.to_the_end(),
            name: Self::temporary_name(),
        }
    }

    fn temporary_name() -> String {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        format!("harmony-deploy-{}-{number}", std::process::id())
    }

    /// Runs a shell script as root in a container of its own, without a network. It gets `args`
    /// as `$1`, `$2`, ...
    pub fn script(&self, image: &str, mounts: &[String], script: &str, args: &[&str]) -> Script {
        let name = Self::temporary_name();
        self.script_called(&name, image, mounts, script, args)
    }

    pub fn script_called(
        &self,
        name: &str,
        image: &str,
        mounts: &[String],
        script: &str,
        args: &[&str],
    ) -> Script {
        let temporary = Temporary {
            engine: self.to_the_end(),
            name: name.to_owned(),
        };
        let mut all: Vec<String> = [
            "run",
            "--rm",
            "-i",
            "--name",
            &temporary.name,
            "--network",
            "none",
            "--user",
            "0:0",
            "--security-opt",
            "label=disable",
        ]
        .map(str::to_owned)
        .into();
        all.extend(mounts.iter().cloned());
        all.extend(["--entrypoint", "sh", image, "-c", script, "sh"].map(str::to_owned));
        all.extend(args.iter().map(|a| (*a).to_owned()));
        Script {
            args: all,
            _temporary: temporary,
        }
    }
}

/// `ghcr.io` in `ghcr.io/x/y:tag`
fn registry(image: &str) -> &str {
    match image.split_once('/') {
        Some((host, _)) if host.contains(['.', ':']) || host == "localhost" => host,
        _ => "docker.io",
    }
}

pub(crate) fn mount(source: &str, target: &str, read_only: bool) -> String {
    let kind = if source.starts_with('/') {
        "bind"
    } else {
        "volume"
    };
    let ro = if read_only { ",readonly" } else { "" };
    format!("--mount=type={kind},source={source},target={target}{ro}")
}

pub(crate) struct Script {
    args: Vec<String>,
    _temporary: Temporary,
}

impl Script {
    pub fn on<'e>(&self, engine: &'e Engine) -> Call<'e> {
        let args: Vec<_> = self.args.iter().map(String::as_str).collect();
        engine.call(&args).no_limit()
    }
}

/// A container of ours that is removed at the end, also after an error.
pub(crate) struct Temporary {
    engine: Engine<'static>,
    pub name: String,
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = self.engine.ask(&["rm", "-f", &self.name]);
    }
}

pub(crate) struct Call<'e> {
    engine: &'e Engine<'e>,
    what: String,
    command: Command,
    limit: Option<Duration>,
}

impl Call<'_> {
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.command.env(key, value);
        self
    }
    pub fn folder(mut self, dir: &Path) -> Self {
        self.command.current_dir(dir);
        self
    }
    pub fn limit(mut self, limit: Duration) -> Self {
        self.limit = Some(limit);
        self
    }
    pub fn no_limit(mut self) -> Self {
        self.limit = None;
        self
    }

    pub fn output(self) -> Result<String> {
        let mut out = Vec::new();
        self.run(&mut io::empty(), &mut out)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Gives it `input`, and puts what it writes into `output`. Returns what it said besides.
    pub fn run(mut self, input: &mut (dyn Read + Send), output: &mut dyn Write) -> Result<String> {
        if self.cancelled() {
            return Err(Error("Stopped.".into()));
        }
        // A group of its own: Ctrl-C reaches only us, and we decide what is stopped when.
        self.command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let program = &self.engine.program;
        let mut child = self.command.spawn().map_err(|e| {
            Error(format!(
                "Could not run {program}: {e}\nInstall it, or choose another with --engine."
            ))
        })?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let started = Instant::now();
        let child = Mutex::new(child);
        let ended = AtomicBool::new(false);
        let (copied, status, said, why) = std::thread::scope(|s| {
            let watcher = s.spawn(|| self.watch(&child, &ended, started));
            let said = s.spawn(move || last_part(stderr));
            // What does not want all of it closes the pipe: its exit code says if that is wrong.
            // What we could not read is always wrong.
            let fed = s.spawn(move || {
                let mut stdin = stdin?;
                copy(input, &mut stdin)
                    .err()
                    .filter(|(reading, _)| *reading)
            });
            let copied = stdout.map_or(Ok(()), |mut out| {
                copy(&mut out, output).map_err(|(_, e)| {
                    // Not read on: it must not wait for us.
                    signal(&child, Signal::TERM);
                    e
                })
            });
            let status = loop {
                let status = child
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .try_wait();
                match status {
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    other => break other,
                }
            };
            ended.store(true, Ordering::Relaxed);
            let fed = fed.join().ok().flatten();
            let copied = copied.and(fed.map_or(Ok(()), |(_, e)| Err(e)));
            let said = said.join().unwrap_or_default();
            (copied, status, said, watcher.join().ok().flatten())
        });
        if let Some(why) = why {
            return Err(Error(why));
        }
        copied.map_err(|e| Error(e.to_string()))?;
        let mut said = without_colours(&said);
        for secret in &self.engine.hidden {
            said = said.replace(secret.as_str(), "***");
        }
        if status.is_ok_and(|s| s.is_some_and(|s| s.success())) {
            return Ok(said);
        }
        let lines: Vec<_> = said.lines().filter(|l| !l.trim().is_empty()).collect();
        let lines: String = lines[lines.len().saturating_sub(12)..]
            .iter()
            .map(|l| format!("  {l}\n"))
            .collect();
        Err(Error(format!(
            "{program} {} failed:\n{}",
            self.what,
            lines.trim_end()
        )))
    }

    fn cancelled(&self) -> bool {
        self.engine
            .cancel
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }

    /// Stops the program when somebody wants that, or when it takes too long.
    fn watch(&self, child: &Mutex<Child>, ended: &AtomicBool, started: Instant) -> Option<String> {
        let mut why: Option<(String, Instant)> = None;
        while !ended.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            match &why {
                Some((_, since)) if since.elapsed() > Duration::from_secs(10) => {
                    signal(child, Signal::KILL);
                }
                Some(_) => {}
                None => {
                    let text = if self.cancelled() {
                        "Stopped.".to_owned()
                    } else if self.limit.is_some_and(|l| started.elapsed() > l) {
                        let program = &self.engine.program;
                        format!("{program} {} {TOO_LONG}.", self.what)
                    } else {
                        continue;
                    };
                    signal(child, Signal::TERM);
                    why = Some((text, Instant::now()));
                }
            }
        }
        why.map(|(text, _)| text)
    }
}

/// Without the codes for a terminal, which some programs write also when there is none.
fn without_colours(text: &str) -> String {
    let mut parts = text.split('\u{1b}');
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        plain += match part.strip_prefix('[') {
            Some(code) => code
                .find(|c: char| ('@'..='~').contains(&c))
                .map_or("", |end| &code[end + 1..]),
            None => part,
        };
    }
    plain
}

/// To the program and what it started. Not when it has ended: its number may be another's.
fn signal(child: &Mutex<Child>, signal: Signal) {
    let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
    if matches!(child.try_wait(), Ok(None))
        && let Some(pid) = Pid::from_raw(child.id().cast_signed())
    {
        let _ = kill_process_group(pid, signal);
    }
}

/// The error says whether it was the reading that failed.
fn copy(from: &mut dyn Read, to: &mut dyn Write) -> std::result::Result<(), (bool, io::Error)> {
    let mut buffer = vec![0; 128 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return to.flush().map_err(|e| (false, e)),
            Ok(n) => to.write_all(&buffer[..n]).map_err(|e| (false, e))?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err((true, e)),
        }
    }
}

/// Reads everything and keeps the end.
fn last_part(from: Option<impl Read>) -> String {
    let mut kept = Vec::new();
    let mut buffer = [0; 4096];
    let Some(mut from) = from else {
        return String::new();
    };
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        kept.extend_from_slice(&buffer[..n]);
        if kept.len() > 64 * 1024 {
            kept.drain(..kept.len() - 32 * 1024);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(cancel: Option<&AtomicBool>) -> Engine<'_> {
        Engine {
            program: "sh".into(),
            cancel,
            hidden: vec!["geheim".into()],
        }
    }

    #[test]
    fn errors_say_what_it_said_without_secrets() {
        let e = sh(None);
        assert_eq!(e.ask(&["-c", "echo hi"]).unwrap(), "hi\n");
        let e = e.ask(&["-c", "echo bad geheim word >&2; exit 3"]);
        let text = e.unwrap_err().0;
        assert!(text.contains("bad *** word"), "{text}");
    }

    #[test]
    fn plain_text() {
        let text = "\u{1b}[4m>>>> \u{1b}[0mError: \u{1b}[1;31mno\u{1b}[m\n";
        assert_eq!(without_colours(text), ">>>> Error: no\n");
    }

    #[test]
    fn both_ways_at_once() {
        let input = vec![7u8; 3_000_000];
        let mut out = Vec::new();
        let e = sh(None);
        e.call(&["-c", "cat"]).run(&mut &*input, &mut out).unwrap();
        assert!(out == input);
        // It does not read what it gets.
        let mut out = Vec::new();
        e.call(&["-c", "true"]).run(&mut &*input, &mut out).unwrap();
    }

    #[test]
    fn stops_what_hangs_with_its_children() {
        let begin = Instant::now();
        let call = sh(None);
        let e = call
            .call(&["-c", "sleep 60 | sleep 60"])
            .limit(Duration::from_millis(200))
            .output();
        assert!(e.unwrap_err().0.contains("did not end in time"));
        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                cancel.store(true, Ordering::Relaxed);
            });
            let e = sh(Some(&cancel)).ask(&["-c", "sleep 60"]);
            assert_eq!(e.unwrap_err().0, "Stopped.");
        });
        assert!(begin.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn registries() {
        for (image, host) in [
            ("ghcr.io/a/b:main", "ghcr.io"),
            ("localhost:5000/b", "localhost:5000"),
            ("a/b", "docker.io"),
            ("b", "docker.io"),
        ] {
            assert_eq!(registry(image), host);
        }
    }
}
