// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The command line of harmony-deploy.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use harmony_deploy::administrator::Said;
use harmony_deploy::answers::{Answers, Certificate, Storage, VoiceMode};
use harmony_deploy::plan::{Allow, plan, saved_answers};
use harmony_deploy::proxy::{Kind, Proxy, Software};
use harmony_deploy::{Error, Result, apply::apply, local, net, render, report};

mod dns_cmd;
mod doctor_cmd;

/// `println!` that nobody has to read: when the terminal or the pipe is gone, the work goes on.
macro_rules! say {
    ($($text:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($text)*);
    }};
}

mod engine;
mod launch;
mod maintain;
mod proxy_cmd;

/// Where a stack goes without `--dir`. An existing one stays where it is, also when somebody
/// makes `/opt/stacks` (the folder of Dockge) later.
fn default_dir(opt: &Path) -> PathBuf {
    let own = opt.join("harmony");
    if opt.join("stacks").is_dir() && !own.join(harmony_deploy::answers::FILE).exists() {
        opt.join("stacks/harmony")
    } else {
        own
    }
}

/// Sets up a Harmony server. It writes plain compose files that you own.
#[derive(Parser)]
#[command(
    version,
    after_help = "Without a command it starts a wizard that asks for everything. The answers of `init` can be \
                  given to it as flags and variables too, for example: harmony-deploy --domain \
                  chat.example.org"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write the files of a server into a folder, or bring them up to date. Safe to run again.
    Init(Box<Init>),
    Backup(maintain::Backup),
    Restore(maintain::Restore),
    Upgrade(maintain::Upgrade),
    Reset(maintain::Reset),
    /// Finds out why the server does not work, and says what to do. Changes nothing.
    Doctor(doctor_cmd::Doctor),
    Recover(maintain::Recover),
    Proxy(Box<proxy_cmd::Proxy>),
    Dns(dns_cmd::Dns),
}

#[derive(Args)]
struct Init {
    /// A file with the answers, see examples/answers.toml. Without it, the answers saved in the
    /// folder are used. Flags and HARMONY_DEPLOY_* variables win over both.
    #[arg(long, value_name = "FILE", env = "HARMONY_DEPLOY_ANSWERS")]
    answers: Option<PathBuf>,
    /// Show what would be written, and write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Write without asking.
    #[arg(long, short)]
    yes: bool,
    /// Never ask: stop when a question would be needed.
    #[arg(long)]
    non_interactive: bool,
    /// Start the server afterwards (runs `compose up -d`).
    #[arg(long)]
    up: bool,
    /// The program for --up. Default: docker if it is installed, or else podman.
    #[arg(long, env = "HARMONY_DEPLOY_ENGINE")]
    engine: Option<String>,
    /// Allow another domain or sign-in name on an existing server. This breaks everybody's
    /// address and passkeys.
    #[arg(long)]
    change_domain: bool,
    /// With --up and a proxy on another machine: the firewall rules that init prints are in place
    #[arg(long)]
    firewall_ready: bool,
    #[command(flatten)]
    given: Given,
}

/// The answers as flags and variables.
#[derive(Args, Clone)]
#[command(next_help_heading = "Answers")]
struct Given {
    /// The folder of the stack [default: /opt/harmony, or /opt/stacks/harmony if /opt/stacks exists]
    #[arg(long, env = "HARMONY_DEPLOY_DIR")]
    dir: Option<PathBuf>,
    /// The name people will use, for example example.org
    #[arg(long, env = "HARMONY_DEPLOY_DOMAIN")]
    domain: Option<String>,
    /// The email address of the first administrator
    #[arg(long, env = "HARMONY_DEPLOY_ADMIN_EMAIL")]
    admin_email: Option<String>,
    /// The administrator's username, the part before @ in their address [default: from the email]
    #[arg(long, env = "HARMONY_DEPLOY_ADMIN_USERNAME")]
    admin_username: Option<String>,
    /// The administrator's display name
    #[arg(long, env = "HARMONY_DEPLOY_ADMIN_DISPLAY_NAME")]
    admin_display_name: Option<String>,
    /// The name sign-in runs on [default: auth.<domain>]
    #[arg(long, env = "HARMONY_DEPLOY_AUTH_HOST")]
    auth_host: Option<String>,
    /// The server image
    #[arg(long, env = "HARMONY_DEPLOY_IMAGE")]
    image: Option<String>,
    /// The compose project name [default: the name of the folder]
    #[arg(long, env = "HARMONY_DEPLOY_PROJECT")]
    project: Option<String>,
    /// Where the data lives: data/ in the folder, or named volumes [default: bind]
    #[arg(long, env = "HARMONY_DEPLOY_STORAGE")]
    storage: Option<StorageArg>,
    /// May invite links create accounts? [default: true]
    #[arg(long, env = "HARMONY_DEPLOY_ALLOW_INVITE_SIGNUPS")]
    allow_invite_signups: Option<bool>,
    /// The name the web client and the API run on, when it is not the domain itself
    #[arg(long, env = "HARMONY_DEPLOY_WEB_HOST")]
    web_host: Option<String>,
    /// What receives the web traffic: the bundled Caddy, or a proxy you have [default: caddy]
    #[arg(long, env = "HARMONY_DEPLOY_PROXY")]
    proxy: Option<ProxyArg>,
    /// The program of your proxy, for its snippets
    #[arg(long, env = "HARMONY_DEPLOY_PROXY_SOFTWARE")]
    proxy_software: Option<SoftwareArg>,
    /// The existing container network your proxy is on (kinds container and tunnel)
    #[arg(long, env = "HARMONY_DEPLOY_PROXY_NETWORK")]
    proxy_network: Option<String>,
    /// How many proxies a request passes, for example 2 with a cloud proxy in front [default: 1]
    #[arg(long, env = "HARMONY_DEPLOY_PROXY_HOPS")]
    proxy_hops: Option<u8>,
    /// The port your proxy reaches Harmony at [default: 8080]
    #[arg(long, env = "HARMONY_DEPLOY_HARMONY_PORT")]
    harmony_port: Option<u16>,
    /// The port your proxy reaches Pocket ID at [default: 1411]
    #[arg(long, env = "HARMONY_DEPLOY_POCKET_ID_PORT")]
    pocket_id_port: Option<u16>,
    /// The address of this machine that a proxy on another machine reaches (kind remote)
    #[arg(long, env = "HARMONY_DEPLOY_LISTEN")]
    listen: Option<std::net::IpAddr>,
    /// Allow --listen 0.0.0.0 or ::, every address of this machine
    #[arg(long, env = "HARMONY_DEPLOY_LISTEN_ON_ALL", num_args = 0..=1, default_missing_value = "true")]
    listen_on_all: Option<bool>,
    /// The addresses your proxy connects from (kind remote); several with commas
    #[arg(long, env = "HARMONY_DEPLOY_TRUSTED_PROXIES", value_delimiter = ',')]
    trusted_proxies: Option<Vec<String>>,
    /// Traefik's entry point for HTTPS [default: websecure]
    #[arg(long, env = "HARMONY_DEPLOY_TRAEFIK_ENTRYPOINT")]
    traefik_entrypoint: Option<String>,
    /// Traefik's certificate resolver [default: none, Traefik has the certificates]
    #[arg(long, env = "HARMONY_DEPLOY_TRAEFIK_CERT_RESOLVER")]
    traefik_cert_resolver: Option<String>,
    /// The bundled Caddy's port for HTTP [default: 80]
    #[arg(long, env = "HARMONY_DEPLOY_HTTP_PORT")]
    http_port: Option<u16>,
    /// The bundled Caddy's port for HTTPS [default: 443]
    #[arg(long, env = "HARMONY_DEPLOY_HTTPS_PORT")]
    https_port: Option<u16>,
    /// Voice with the bundled TURN server, without TURN, or no voice [default: coturn]
    #[arg(long, env = "HARMONY_DEPLOY_VOICE")]
    voice: Option<VoiceArg>,
    /// Public IPv4 address of this machine for voice, or a name that has it; several with commas
    #[arg(long, env = "HARMONY_DEPLOY_PUBLIC_IPS", value_delimiter = ',')]
    public_ips: Option<Vec<String>>,
    /// Voice and video, UDP and TCP [default: 7882]
    #[arg(long, env = "HARMONY_DEPLOY_SFU_PORT")]
    sfu_port: Option<u16>,
    /// The TURN server's name [default: turn.<domain>]
    #[arg(long, env = "HARMONY_DEPLOY_TURN_HOST")]
    turn_host: Option<String>,
    /// TURN, UDP and TCP [default: 3478]
    #[arg(long, env = "HARMONY_DEPLOY_TURN_PORT")]
    turn_port: Option<u16>,
    /// TURN over TLS [default: 5349]
    #[arg(long, env = "HARMONY_DEPLOY_TURNS_PORT")]
    turns_port: Option<u16>,
    /// The TURN server's certificate: "caddy" (the bundled one), "none", or the full path of a
    /// file with the whole chain, which needs --turn-key too [default: caddy with that proxy]
    #[arg(
        long,
        env = "HARMONY_DEPLOY_TURN_CERTIFICATE",
        value_name = "caddy|none|FILE"
    )]
    turn_certificate: Option<String>,
    /// The file with the key of that certificate
    #[arg(long, env = "HARMONY_DEPLOY_TURN_KEY", value_name = "FILE")]
    turn_key: Option<PathBuf>,
    /// The compose network with coturn, a private /24 [default: 10.213.77.0/24]
    #[arg(long, env = "HARMONY_DEPLOY_SUBNET")]
    subnet: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum StorageArg {
    Bind,
    Volumes,
}

#[derive(Clone, Copy, ValueEnum)]
enum VoiceArg {
    Coturn,
    Direct,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
enum ProxyArg {
    /// The bundled one
    Caddy,
    /// Installed on this machine
    Host,
    /// In a container on this machine
    Container,
    /// On another machine
    Remote,
    /// A tunnel, such as Cloudflare Tunnel or Pangolin
    Tunnel,
}

#[derive(Clone, Copy, ValueEnum)]
enum SoftwareArg {
    Caddy,
    Nginx,
    #[value(alias = "npm")]
    NginxProxyManager,
    Traefik,
    Haproxy,
    Cloudflared,
    Pangolin,
    Other,
}

impl Given {
    /// Refuses flags that would change nothing. [`Proxy::problems`] does it for the proxy's.
    fn check(&self, a: &Answers) -> Result<()> {
        let voice = "voice is off";
        let coturn = "there is no TURN server without --voice coturn";
        let turns = "TURN over TLS is off: it needs a certificate (--turn-certificate)";
        let caddy = "voice.certificate can only be \"caddy\" with the bundled Caddy";
        let asks_caddy = self.turn_certificate.as_deref() == Some("caddy");
        for (flag, given, why, has_effect) in [
            ("--sfu-port", self.sfu_port.is_some(), voice, a.has_voice()),
            (
                "--turn-host",
                self.turn_host.is_some(),
                coturn,
                a.has_coturn(),
            ),
            (
                "--turn-port",
                self.turn_port.is_some(),
                coturn,
                a.has_coturn(),
            ),
            ("--subnet", self.subnet.is_some(), coturn, a.has_coturn()),
            (
                "--turn-certificate (voice.certificate)",
                self.turn_certificate.is_some(),
                coturn,
                a.has_coturn(),
            ),
            ("--turn-certificate", asks_caddy, caddy, a.proxy.is_caddy()),
            (
                "--turns-port",
                self.turns_port.is_some(),
                turns,
                a.has_turns(),
            ),
        ] {
            if given && !has_effect {
                return Err(Error(format!("{flag} has no effect: {why}.")));
            }
        }
        Ok(())
    }

    /// `None` when neither flag is there.
    fn certificate(&self) -> Result<Option<Certificate>> {
        match (self.turn_certificate.as_deref(), &self.turn_key) {
            (None, None) => Ok(None),
            (Some("caddy"), None) => Ok(Some(Certificate::Caddy)),
            (Some("none"), None) => Ok(Some(Certificate::None)),
            (Some("caddy" | "none") | None, Some(_)) => Err(Error(
                "--turn-key is for a certificate in a file: give that with --turn-certificate."
                    .into(),
            )),
            (Some(_), None) => Err(Error(
                "--turn-certificate with a file also needs the file with its key: --turn-key."
                    .into(),
            )),
            (Some(certificate), Some(key)) => Ok(Some(Certificate::Files {
                certificate: certificate.into(),
                key: key.clone(),
            })),
        }
    }

    fn put_into(self, a: &mut Answers) -> Result<()> {
        let given = self.clone();
        fn set<T>(to: &mut T, from: Option<T>) {
            if let Some(v) = from {
                *to = v;
            }
        }
        set(&mut a.domain, self.domain);
        set(&mut a.admin_email, self.admin_email);
        set(&mut a.admin_username, self.admin_username.map(Some));
        set(&mut a.admin_display_name, self.admin_display_name.map(Some));
        a.auth_host = self.auth_host.or(a.auth_host.take());
        set(&mut a.image, self.image);
        set(&mut a.project, self.project);
        let storage = self.storage.map(|s| match s {
            StorageArg::Bind => Storage::Bind,
            StorageArg::Volumes => Storage::Volumes,
        });
        set(&mut a.storage, storage);
        set(&mut a.allow_invite_signups, self.allow_invite_signups);
        a.web_host = self.web_host.or(a.web_host.take());
        given.clone().put_proxy(&mut a.proxy);
        let mode = self.voice.map(|v| match v {
            VoiceArg::Coturn => VoiceMode::Coturn,
            VoiceArg::Direct => VoiceMode::Direct,
            VoiceArg::Off => VoiceMode::Off,
        });
        set(&mut a.voice.mode, mode);
        if let Some(c) = given.certificate()? {
            a.voice.certificate = Some(c);
        }
        given.check(a)?;
        set(&mut a.voice.public_ips, self.public_ips);
        set(&mut a.voice.sfu_port, self.sfu_port);
        a.voice.turn_host = self.turn_host.or(a.voice.turn_host.take());
        set(&mut a.voice.turn_port, self.turn_port);
        set(&mut a.voice.turns_port, self.turns_port);
        set(&mut a.voice.subnet, self.subnet);
        Ok(())
    }

    /// Another kind starts with its own defaults, not with the ports of the old one.
    fn put_proxy(self, p: &mut Proxy) {
        fn set<T>(to: &mut Option<T>, from: Option<T>) {
            if from.is_some() {
                *to = from;
            }
        }
        let kind = self.proxy.map(|k| match k {
            ProxyArg::Caddy => Kind::Caddy,
            ProxyArg::Host => Kind::Host,
            ProxyArg::Container => Kind::Container,
            ProxyArg::Remote => Kind::Remote,
            ProxyArg::Tunnel => Kind::Tunnel,
        });
        if let Some(kind) = kind.filter(|k| *k != p.kind) {
            *p = Proxy::new(kind);
        }
        let software = self.proxy_software.map(|s| match s {
            SoftwareArg::Caddy => Software::Caddy,
            SoftwareArg::Nginx => Software::Nginx,
            SoftwareArg::NginxProxyManager => Software::NginxProxyManager,
            SoftwareArg::Traefik => Software::Traefik,
            SoftwareArg::Haproxy => Software::Haproxy,
            SoftwareArg::Cloudflared => Software::Cloudflared,
            SoftwareArg::Pangolin => Software::Pangolin,
            SoftwareArg::Other => Software::Other,
        });
        if software.is_some_and(|s| s != Software::Traefik) {
            p.traefik_entrypoint = None;
            p.traefik_cert_resolver = None;
        }
        if self.proxy_network.is_some() && p.kind == Kind::Tunnel {
            // It takes the place of the ports.
            p.harmony_port = None;
            p.pocket_id_port = None;
        }
        set(&mut p.software, software);
        set(&mut p.network, self.proxy_network);
        set(&mut p.hops, self.proxy_hops);
        set(&mut p.harmony_port, self.harmony_port);
        set(&mut p.pocket_id_port, self.pocket_id_port);
        set(&mut p.listen, self.listen);
        if let Some(all) = self.listen_on_all {
            p.listen_on_all = all;
        }
        if let Some(t) = self.trusted_proxies {
            p.trusted_proxies = t;
        }
        set(&mut p.traefik_entrypoint, self.traefik_entrypoint);
        set(&mut p.traefik_cert_resolver, self.traefik_cert_resolver);
        set(&mut p.http_port, self.http_port);
        set(&mut p.https_port, self.https_port);
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let done = if launch::is_for_wizard(&args) {
        launch::run()
    } else {
        match Cli::parse().command {
            Cmd::Init(init) => run(*init),
            Cmd::Backup(args) => maintain::backup(args),
            Cmd::Restore(args) => maintain::restore(args),
            Cmd::Upgrade(args) => maintain::upgrade(args),
            Cmd::Reset(args) => maintain::reset(args),
            // It has exit codes of its own.
            Cmd::Doctor(args) => {
                return doctor_cmd::command(args, default_dir(Path::new("/opt")));
            }
            Cmd::Recover(args) => maintain::recover(args),
            Cmd::Proxy(args) => proxy_cmd::proxy(*args),
            Cmd::Dns(args) => dns_cmd::dns(args),
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // The terminal may be gone.
            let _ = writeln!(std::io::stderr(), "{e}");
            ExitCode::FAILURE
        }
    }
}

fn show(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn run(mut init: Init) -> Result<()> {
    let from_file = init.answers.as_deref().map(Answers::load).transpose()?;
    let dir = init
        .given
        .dir
        .take()
        .or_else(|| from_file.as_ref()?.dir.clone())
        .unwrap_or_else(|| default_dir(Path::new("/opt")));
    let dir = std::path::absolute(&dir).map_err(|e| Error(format!("{}: {e}", dir.display())))?;
    let mut answers = match from_file {
        Some(a) => a,
        None => saved_answers(&dir)?.unwrap_or_default(),
    };
    let in_container = std::env::var_os("HARMONY_DEPLOY_CONTAINER").is_some();
    if in_container {
        check_container(&init, &dir)?;
    }
    if !init.dry_run {
        maintain::settle_for_init(&dir, init.engine.as_deref())?;
    }
    init.given.put_into(&mut answers)?;
    answers.normalize();
    // The project gets its name from the folder, and that name is only known outside.
    if in_container
        && answers.project.is_empty()
        && net::is_mount(&dir)
        && !dir.join(render::COMPOSE).exists()
        && !init.dry_run
    {
        return Err(Error(
            "Give the stack a name with --project, for example the name of its folder. Two servers \
             on one machine need two names."
                .into(),
        ));
    }
    if answers.has_voice()
        && answers.voice.public_ips.is_empty()
        && let Some(ip) = net::public_ip()
    {
        say!("Using {ip}, the address of this machine, as the public address for voice.");
        answers.voice.public_ips.push(ip.to_string());
    }

    let moving = answers.image.clone();
    answers.image = maintain::pin(&dir, &moving, init.up, init.engine.as_deref())?;
    if init.up && answers.image != moving {
        say!("The version is {}.", answers.image);
    }
    let allow = Allow {
        change_domain: init.change_domain,
        no_volumes: !in_container && maintain::no_volumes(&dir, init.engine.as_deref()),
    };
    let person = !init.yes
        && !init.non_interactive
        && !init.dry_run
        && !in_container
        && std::io::stdin().is_terminal();
    let hint = |e: Error| match person && !answers.problems().is_empty() {
        true => Error(format!(
            "{e}\nTo be asked for the answers, run harmony-deploy without a command: that starts a \
             wizard. It takes the same flags."
        )),
        false => e,
    };
    let mut plan = plan(&dir, &answers, allow).map_err(hint)?;
    // In a container these are other files and addresses.
    if !in_container {
        plan.warnings.extend(local::warnings(&answers));
    }
    let plan = plan;
    if init.firewall_ready && plan.firewall.is_none() {
        return Err(Error(
            "--firewall-ready has no effect: it is for a proxy on another machine (--proxy remote)."
                .into(),
        ));
    }
    show(&(report::changes(&plan) + &report::warnings(&plan)));
    if init.dry_run {
        say!(
            "\n{}\nDry run: nothing was written.",
            report::network(&plan)
        );
        return Ok(());
    }

    let given = init.engine.as_deref();
    let (program, unclear) = maintain::engine_for(&dir, &plan.project, given, !init.up);
    let flag = harmony_deploy::ops::engine_flag(given, &program);
    // Before anything is written.
    let unclear = match unclear {
        Some(u) if init.up => return Err(u.error),
        // Without an engine there is nothing to tell apart, as in a container of our own.
        unclear => unclear.filter(|_| harmony_deploy::ops::has_engine()),
    };
    let engine = engine::Engine::new(program);
    if init.up {
        engine.check_project(&plan)?;
    }
    let changed = plan.has_changes();
    if changed {
        if !init.yes {
            confirm(init.non_interactive)?;
        }
        apply(&plan)?;
        say!("Written.");
    }
    show(&report::conflicts(&plan));
    let mut said = None;
    if init.up {
        if plan.conflicts().next().is_some() {
            return Err(Error(
                "Not started: merge the .new files first, then run again.".into(),
            ));
        }
        if let Some(folder) = local::missing_certificate_folder(&answers) {
            return Err(Error(format!(
                "Not started: {} is not there, and the server does not start without it. Get the \
                 certificate first, or run again with --turn-certificate none.",
                folder.display()
            )));
        }
        if let Some(f) = &plan.firewall
            && !init.firewall_ready
            && (f.changed || !engine.has_containers(&plan)?)
        {
            show(&format!("\n{}", report::firewall(f, engine.is_podman())));
            if !ask("Are these rules in place? [y/N] ", init.non_interactive)?.unwrap_or(false) {
                return Err(Error(format!(
                    "Not started. When the rules are in place, run again with --up --firewall-ready\
                     {flag}."
                )));
            }
        }
        maintain::listen()?;
        let fresh = !engine.has_containers(&plan)?;
        engine.up(&plan)?;
        maintain::started(&dir, engine.name());
        said = Some(maintain::administrator(&plan, engine.name(), fresh)?);
    }
    if changed || init.up {
        show(&format!(
            "\n{}\n{}",
            report::network(&plan),
            report::next_steps(
                &plan,
                &report::Start {
                    engine: engine.name(),
                    podman: engine.is_podman(),
                    done: init.up,
                    in_container,
                    unclear: unclear.as_ref().map(|u| u.reason.as_str()),
                    said: said.as_ref(),
                }
            )
        ));
    }
    if matches!(said, Some(Said::Failed(_))) {
        return Err(Error(
            "The server runs, but it has no administrator: see above.".into(),
        ));
    }
    Ok(())
}

/// What only goes wrong in a container: it sees neither the engine nor the folder of the host.
fn check_container(init: &Init, dir: &Path) -> Result<()> {
    if init.up {
        return Err(Error(
            "In a container harmony-deploy cannot start the server. Run it without --up, and use \
             the command it prints."
                .into(),
        ));
    }
    if init.dry_run {
        return Ok(());
    }
    if !net::is_mounted(dir) {
        return Err(Error(format!(
            "{0} is inside this container, so the files and their secrets would vanish with it. \
             Nothing was written.\n\
             Mount the folder of the stack: -v <its folder on this machine>:{0}",
            dir.display()
        )));
    }
    Ok(())
}

fn confirm(non_interactive: bool) -> Result<()> {
    match ask("Write these files? [y/N] ", non_interactive)? {
        Some(true) => Ok(()),
        Some(false) => Err(Error("Nothing was written.".into())),
        None => Err(Error(
            "Nothing was written. Add --yes to write these files without a question.".into(),
        )),
    }
}

/// `None` when nobody can answer.
fn ask(question: &str, non_interactive: bool) -> Result<Option<bool>> {
    if non_interactive || !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let line = maintain::read_answer(question)?;
    Ok(Some(matches!(
        line.trim().to_lowercase().as_str(),
        "y" | "yes"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_folder() {
        let opt = tempfile::TempDir::new().unwrap();
        let opt = opt.path();
        assert_eq!(default_dir(opt), opt.join("harmony"));
        std::fs::create_dir(opt.join("stacks")).unwrap();
        assert_eq!(default_dir(opt), opt.join("stacks/harmony"));
        // A stack that is there already is not left for a new one.
        std::fs::create_dir(opt.join("harmony")).unwrap();
        std::fs::write(opt.join("harmony/harmony-deploy.toml"), "").unwrap();
        assert_eq!(default_dir(opt), opt.join("harmony"));
    }
}
