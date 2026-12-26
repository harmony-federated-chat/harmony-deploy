// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `harmony-deploy init` for every kind of proxy.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use harmony_deploy::proxy::POCKET_ID_CLOSED;
use tempfile::TempDir;

struct Env {
    tmp: TempDir,
}

struct Out {
    ok: bool,
    text: String,
}

impl Env {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
        }
    }
    fn dir(&self) -> PathBuf {
        self.tmp.path().join("chat")
    }
    /// A run with the needed answers and these flags, separated by spaces.
    fn init(&self, flags: &str) -> Out {
        self.run(&format!(
            "--domain chat.example.org --admin-email admin@example.org --public-ips 203.0.113.10 {flags}"
        ))
    }
    fn run(&self, flags: &str) -> Out {
        let out = Command::new(env!("CARGO_BIN_EXE_harmony-deploy"))
            .args(["init", "--yes", "--dir"])
            .arg(self.dir())
            .args(flags.split_whitespace())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Out {
            ok: out.status.success(),
            text: String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        }
    }
    fn good(&self, flags: &str) -> String {
        let out = self.init(flags);
        assert!(out.ok, "{flags}: {}", out.text);
        out.text
    }
    fn bad(&self, flags: &str, says: &str) {
        let out = self.init(flags);
        assert!(
            !out.ok && out.text.contains(says),
            "{flags}: {says:?} is not in: {}",
            out.text
        );
        assert!(!self.dir().exists(), "{flags}");
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
    fn has(&self, name: &str) -> bool {
        self.dir().join(name).exists()
    }
}

fn service(compose: &str, name: &str) -> String {
    let start = compose
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("no service {name}"));
    compose[start + 1..]
        .lines()
        .enumerate()
        .take_while(|(i, l)| *i == 0 || l.is_empty() || l.starts_with("    "))
        .fold(String::new(), |s, (_, l)| s + l + "\n")
}

const HOST: &str = "--proxy host --proxy-software nginx";
const CONTAINER: &str =
    "--proxy container --proxy-network proxy --proxy-software nginx-proxy-manager";
const REMOTE: &str =
    "--proxy remote --proxy-software haproxy --listen 192.168.1.5 --trusted-proxies 192.168.1.2";
const TUNNEL: &str = "--proxy tunnel --proxy-software cloudflared";

#[test]
fn a_proxy_on_the_machine_gets_local_ports() {
    let e = Env::new();
    let text = e.good(HOST);
    let compose = e.read("compose.yaml");
    assert!(!compose.to_lowercase().contains("caddy") && !e.has("config/caddy"));
    assert!(service(&compose, "harmony").contains("\"${HARMONY_LISTEN:?}:8080/tcp\""));
    assert!(service(&compose, "pocket-id").contains("\"${POCKET_ID_LISTEN:?}:1411/tcp\""));
    let env = e.read(".env");
    assert!(env.contains("\nHARMONY_LISTEN=127.0.0.1:8080\n"));
    assert!(env.contains("\nPOCKET_ID_LISTEN=127.0.0.1:1411\n"));
    assert!(!env.contains("HTTP_PORT"));
    let nginx = e.read("proxy/nginx.conf");
    assert!(nginx.contains("proxy_pass http://127.0.0.1:8080;"));
    assert!(nginx.contains("proxy_pass http://127.0.0.1:1411;"));
    // The certificate default follows the proxy.
    assert!(!compose.contains("TURNS_PORT"));
    assert!(text.contains("TURN over TLS"), "{text}");
    assert!(!text.contains("443/tcp"), "{text}");
    assert!(e.good(HOST).contains("Nothing to change"));

    e.good("--proxy host --proxy-software caddy --harmony-port 8081 --pocket-id-port 8082");
    assert!(e.read(".env").contains("HARMONY_LISTEN=127.0.0.1:8081"));
    assert!(e.read("proxy/Caddyfile").contains("127.0.0.1:8082"));
}

#[test]
fn a_proxy_in_a_container_shares_a_network() {
    let e = Env::new();
    let text = e.good(CONTAINER);
    let compose = e.read("compose.yaml");
    assert!(
        compose.contains("\n  proxy:\n    external: true\n    name: ${PROXY_NETWORK:?}\n"),
        "{compose}"
    );
    // The names on the shared network are only this stack's.
    let harmony = service(&compose, "chat-server");
    let pocket_id = service(&compose, "chat-pocket-id");
    let postgres = service(&compose, "postgres");
    assert!(harmony.contains("\n      proxy:\n") && pocket_id.contains("\n      proxy:\n"));
    assert!(!postgres.contains("proxy:"), "{postgres}");
    assert!(!compose.contains("\n  harmony:\n") && !compose.contains("\n  pocket-id:\n"));
    assert!(harmony.contains("@chat-postgres:5432/"), "{harmony}");
    assert!(postgres.contains("- chat-postgres\n"));
    assert!(harmony.contains("http://chat-pocket-id:1411"));
    assert!(harmony.contains("http://chat-server:8080"));
    assert!(harmony.contains("      chat-pocket-id:\n        condition: service_healthy"));
    // Nothing but voice is published, and there is one way out.
    assert!(!compose.contains(":8080/tcp\"") && !compose.contains(":1411/tcp\""));
    assert!(compose.contains("\n  web:\n    internal: true\n"));
    assert!(!compose.contains("traefik"));
    assert!(text.contains("logs chat-server | grep"), "{text}");

    // Every step for the web page.
    for step in [
        "Hosts",
        "Proxy Hosts",
        "Add Proxy Host",
        "chat.example.org",
        "auth.chat.example.org",
        "chat-server",
        "8080",
        "chat-pocket-id",
        "1411",
        "Websockets Support",
        "SSL",
        "Force SSL",
        "Advanced",
        "docker network connect proxy",
    ] {
        assert!(text.contains(step), "{step}: {text}");
    }
    let web = e.read("proxy/npm-chat.conf");
    let auth = e.read("proxy/npm-auth.conf");
    assert!(web.contains("location / {") && auth.contains("location / {"));
    assert!(auth.contains("return 404"));
    assert!(e.good(CONTAINER).contains("Nothing to change"));
}

#[test]
fn traefik_reads_labels() {
    let e = Env::new();
    let flags = "--proxy container --proxy-network edge --proxy-software traefik";
    e.good(flags);
    let compose = e.read("compose.yaml");
    let harmony = service(&compose, "chat-server");
    for l in [
        "traefik.enable: \"true\"",
        "traefik.docker.network: ${PROXY_NETWORK:?}",
        "traefik.http.routers.chat-server.rule: \"Host(`${WEB_HOST:?}`)\"",
        "traefik.http.routers.chat-server.entrypoints: \"websecure\"",
        "traefik.http.routers.chat-server.tls: \"true\"",
        "traefik.http.services.chat-server.loadbalancer.server.port: \"8080\"",
    ] {
        assert!(harmony.contains(l), "{l}: {harmony}");
    }
    assert!(!harmony.contains("certresolver"));
    let pocket_id = service(&compose, "chat-pocket-id");
    assert!(
        pocket_id.contains("!PathRegexp(") && pocket_id.contains("\"1411\""),
        "{pocket_id}"
    );
    assert!(!service(&compose, "postgres").contains("traefik"));
    e.good(&format!(
        "{flags} --traefik-entrypoint https --traefik-cert-resolver letsencrypt"
    ));
    let compose = e.read("compose.yaml");
    assert!(compose.contains("chat-server.tls.certresolver: \"letsencrypt\""));
    assert!(compose.contains("chat-pocket-id.entrypoints: \"https\""));

    // Elsewhere it gets a file.
    let e = Env::new();
    e.good("--proxy host --proxy-software traefik");
    assert!(!e.read("compose.yaml").contains("traefik"));
    assert!(
        e.read("proxy/traefik.yml")
            .contains("http://127.0.0.1:8080")
    );
}

#[test]
fn a_proxy_elsewhere_gets_one_address_and_a_firewall_rule() {
    let e = Env::new();
    let text = e.good(&format!("{REMOTE} --engine docker"));
    let env = e.read(".env");
    assert!(env.contains("HARMONY_LISTEN=192.168.1.5:8080\nPOCKET_ID_LISTEN=192.168.1.5:1411\n"));
    assert!(
        e.read("proxy/haproxy.cfg")
            .contains("server harmony 192.168.1.5:8080")
    );
    for s in [
        "DOCKER-USER",
        "-s 192.168.1.2 ",
        "--ctorigdstport 8080",
        "--ctorigdstport 1411",
    ] {
        assert!(text.contains(s), "{s}: {text}");
    }
    assert!(text.contains("not encrypted"), "{text}");
    let podman = e
        .run("--change-domain --harmony-port 8081 --engine podman")
        .text;
    assert!(!podman.contains("DOCKER-USER"), "{podman}");
    assert!(podman.contains("192.168.1.2"), "{podman}");

    let base = "--proxy remote --proxy-software nginx --trusted-proxies 192.168.1.2";
    let e = Env::new();
    e.bad(base, "proxy.listen");
    for all in ["0.0.0.0", "::"] {
        e.bad(&format!("{base} --listen {all}"), "--listen-on-all");
    }
    e.bad(&format!("{base} --listen 127.0.0.1"), "\"host\"");
    e.bad(
        "--proxy remote --proxy-software nginx --listen 192.168.1.5",
        "proxy.trusted_proxies",
    );
    for wrong in ["x", "192.168.1.2/33", "0.0.0.0/0"] {
        e.bad(
            &format!("--proxy remote --proxy-software nginx --listen 192.168.1.5 --trusted-proxies {wrong}"),
            "proxy.trusted_proxies",
        );
    }
    // Harmony believes the header only from a private address.
    let text = e.good(
        "--proxy remote --proxy-software nginx --listen 0.0.0.0 --listen-on-all --trusted-proxies 9.9.9.9",
    );
    assert!(text.contains("one visitor"), "{text}");
    assert!(e.read(".env").contains("HARMONY_LISTEN=0.0.0.0:8080"));
    assert!(
        e.read("proxy/nginx.conf")
            .contains("http://<address of this machine>:8080")
    );
}

#[test]
fn a_tunnel_carries_only_the_web() {
    let e = Env::new();
    let text = e.good(TUNNEL);
    for s in [
        "only the web",
        "DNS only",
        "7882/udp",
        "--voice off",
        "100 MB",
    ] {
        assert!(text.contains(s), "{s}: {text}");
    }
    let snippet = e.read("proxy/cloudflared.yml");
    assert!(snippet.contains("http_status:404") && snippet.contains("http://127.0.0.1:8080"));
    // Cloudflare adds to a header the visitor sent, and Pocket ID would believe the first entry.
    assert!(
        e.read("compose.yaml")
            .contains("TRUSTED_PLATFORM: CF-Connecting-IP")
    );
    let e = Env::new();
    let text = e.good("--proxy tunnel --proxy-software cloudflared --voice off");
    assert!(!text.contains("7882") && !text.contains("turn."), "{text}");

    let e = Env::new();
    e.good("--proxy tunnel --proxy-software pangolin --proxy-network tunnel");
    let compose = e.read("compose.yaml");
    assert!(compose.contains("\n  chat-server:\n") && !compose.contains("TRUSTED_PLATFORM"));
    assert!(
        e.read("proxy/steps.txt")
            .contains("http://chat-server:8080")
    );
}

#[test]
fn what_has_no_effect_is_refused() {
    let e = Env::new();
    for (flags, field) in [
        ("--proxy-network x", "proxy.network"),
        ("--proxy-software nginx", "proxy.software"),
        ("--harmony-port 8081", "proxy.harmony_port"),
        ("--proxy-hops 2", "proxy.hops"),
        ("--listen 10.0.0.1", "proxy.listen"),
        (
            "--proxy host --proxy-software nginx --http-port 81",
            "proxy.http_port",
        ),
        (
            "--proxy host --proxy-software nginx --https-port 444",
            "proxy.https_port",
        ),
        (
            "--proxy host --proxy-software nginx --trusted-proxies 10.0.0.1",
            "proxy.trusted_proxies",
        ),
        (
            "--proxy host --proxy-software nginx --proxy-network x",
            "proxy.network",
        ),
        (
            "--proxy host --proxy-software nginx --traefik-entrypoint x",
            "proxy.traefik_entrypoint",
        ),
        (
            "--proxy container --proxy-software caddy --proxy-network x --pocket-id-port 81",
            "proxy.pocket_id_port",
        ),
        ("--proxy container --proxy-software caddy", "proxy.network"),
        ("--proxy container --proxy-network x", "proxy.software"),
        (
            "--proxy host --proxy-software cloudflared",
            "proxy.software",
        ),
        ("--proxy tunnel --proxy-software nginx", "proxy.software"),
        (
            "--proxy host --proxy-software nginx --proxy-hops 0",
            "proxy.hops",
        ),
        (
            "--proxy host --proxy-software nginx --turn-certificate caddy",
            "voice.certificate",
        ),
        ("--turn-key /k", "--turn-certificate"),
        ("--turn-certificate /c", "--turn-key"),
        ("--voice off --turn-certificate none", "voice.certificate"),
        (
            "--proxy container --proxy-software caddy --proxy-network a$b",
            "proxy.network",
        ),
    ] {
        e.bad(flags, field);
    }
}

#[test]
fn another_kind_forgets_the_answers_of_the_old_one() {
    let e = Env::new();
    e.good("--https-port 8443");
    let secrets = e.read(".env");
    e.good(CONTAINER);
    assert!(!e.read("harmony-deploy.toml").contains("8443"));
    let key = |env: &str| {
        env.lines()
            .find(|l| l.starts_with("POSTGRES_PASSWORD="))
            .unwrap()
            .to_owned()
    };
    assert_eq!(key(&e.read(".env")), key(&secrets));
    // The saved answers are enough.
    assert!(e.run("").text.contains("Nothing to change"));
    e.good("--proxy caddy");
    let compose = e.read("compose.yaml");
    assert!(compose.contains("\n  caddy:\n") && compose.contains("TURNS_PORT"));
}

#[test]
fn a_folder_of_the_first_version_stays_as_it_is() {
    let e = Env::new();
    e.good("");
    let new = e.read("harmony-deploy.toml");
    assert!(new.contains("http_port = 80\nhttps_port = 443\n"), "{new}");
    // The first version always wrote where the certificate comes from.
    let old = new.trim_end().to_owned() + "\n\n[voice.certificate]\nsource = \"caddy\"\n";
    fs::write(e.dir().join("harmony-deploy.toml"), &old).unwrap();
    let out = e.run("");
    assert!(out.text.contains("Nothing to change"), "{}", out.text);
    assert_eq!(e.read("harmony-deploy.toml"), old);
    let out = e.run(HOST);
    assert!(out.ok, "{}", out.text);
}

#[test]
fn certificate_files_reach_the_turn_server() {
    let e = Env::new();
    let live = "/etc/letsencrypt/live/turn.chat.example.org";
    let text = e.good(&format!(
        "{HOST} --turn-certificate {live}/fullchain.pem --turn-key {live}/privkey.pem"
    ));
    let compose = e.read("compose.yaml");
    let copy = service(&compose, "turn-certificate");
    // Links in live/ point into archive/.
    assert!(copy.contains("source: \"/etc/letsencrypt\"\n"), "{copy}");
    assert!(
        e.read("config/turn-certificate/run.sh")
            .contains("live/turn.chat.example.org/privkey.pem")
    );
    assert!(copy.contains("network_mode: none") && copy.contains("read_only: true"));
    // They are not our files, so they get no other label.
    assert!(copy.contains(
        "/from/key\n        read_only: true\n        bind: { create_host_path: false }\n"
    ));
    assert!(compose.contains("turns:${TURN_HOST:?}"));
    assert!(text.contains("5349/tcp"));
    assert!(text.contains(&format!("{live}/privkey.pem")), "{text}");
    e.good(&format!("{HOST} --turn-certificate none"));
    assert!(!e.read("compose.yaml").contains("turn-certificate"));
    let e = Env::new();
    e.bad(
        &format!("{HOST} --turn-certificate certs/a.pem --turn-key /k.pem"),
        "voice.certificate",
    );
}

#[test]
fn a_web_name_apart_from_the_domain() {
    let e = Env::new();
    let text = e.good("--web-host web.example.org");
    let compose = e.read("compose.yaml");
    assert!(compose.contains("HARMONY_PUBLIC_URL: https://${WEB_HOST:?}"));
    assert!(e.read(".env").contains("\nWEB_HOST=web.example.org\n"));
    let caddy = e.read("config/caddy/Caddyfile");
    assert!(caddy.contains("{$WEB_HOST} {") && caddy.contains("/.well-known/polyproto-core"));
    assert!(text.contains("web.example.org"), "{text}");
    assert!(text.contains("/.well-known/polyproto-core"), "{text}");

    for (software, file) in [
        ("nginx", "nginx-domain.conf"),
        ("caddy", "Caddyfile"),
        ("haproxy", "haproxy.cfg"),
        ("traefik", "traefik.yml"),
        ("nginx-proxy-manager", "npm-domain.conf"),
    ] {
        let e = Env::new();
        e.good(&format!(
            "--proxy host --proxy-software {software} --web-host web.example.org"
        ));
        let s = e.read(&format!("proxy/{file}"));
        assert!(s.contains("/.well-known/polyproto-core"), "{software}: {s}");
        assert!(e.read("proxy/steps.txt").contains("chat.example.org"));
    }
    let e = Env::new();
    e.good("");
    assert!(!e.read(".env").contains("WEB_HOST"));
    let e = Env::new();
    e.bad("--web-host auth.chat.example.org", "auth_host");
    e.bad("--web-host https://x.org", "web_host");
}

/// The first visitor of an open path becomes the administrator.
#[test]
fn pocket_ids_setup_is_closed_in_every_snippet() {
    for (kind, software, file) in [
        ("host", "nginx", "nginx.conf"),
        ("host", "nginx-proxy-manager", "npm-auth.conf"),
        ("host", "caddy", "Caddyfile"),
        ("host", "traefik", "traefik.yml"),
        ("host", "haproxy", "haproxy.cfg"),
        ("host", "other", "steps.txt"),
        ("tunnel", "cloudflared", "cloudflared.yml"),
        ("tunnel", "pangolin", "steps.txt"),
        ("tunnel", "other", "steps.txt"),
    ] {
        let e = Env::new();
        e.good(&format!("--proxy {kind} --proxy-software {software}"));
        let s = e.read(&format!("proxy/{file}"));
        for path in POCKET_ID_CLOSED {
            let plain = path.trim_end_matches('*');
            let regex = |sep: &str| plain[1..].replace('/', sep);
            assert!(
                s.contains(plain) || ["/+", "(/|%2f)+"].iter().any(|sep| s.contains(&regex(sep))),
                "{software}: {path}: {s}"
            );
        }
    }
}

#[test]
fn more_proxies_in_a_row() {
    let e = Env::new();
    let text = e.good(&format!("{CONTAINER} --proxy-hops 2"));
    assert!(
        e.read("compose.yaml")
            .contains("HARMONY_TRUSTED_PROXY_HOPS: \"2\"")
    );
    assert!(text.contains("2 proxies"), "{text}");
    assert!(
        e.read("proxy/npm-chat.conf")
            .contains("$http_x_forwarded_for")
    );
    e.good(CONTAINER);
    assert!(
        e.read("compose.yaml")
            .contains("HARMONY_TRUSTED_PROXY_HOPS: \"2\"")
    );
    e.good(&format!("{CONTAINER} --proxy-hops 1"));
    let web = e.read("proxy/npm-chat.conf");
    assert!(!web.contains("$http_x_forwarded_for") && !web.contains("$proxy_add_x_forwarded_for"));
}

#[test]
fn a_name_for_a_changing_address() {
    let e = Env::new();
    let flags = "--domain chat.example.org --admin-email admin@example.org";
    let out = e.run(&format!("{flags} --public-ips Home.example.net"));
    assert!(out.ok, "{}", out.text);
    assert!(e.read(".env").contains("\nPUBLIC_IPS=home.example.net\n"));
    assert!(!out.text.contains("run init again"), "{}", out.text);
    let e = Env::new();
    let out = e.run(&format!("{flags} --public-ips http://x.org"));
    assert!(!out.ok && out.text.contains("voice.public_ips"));
}
