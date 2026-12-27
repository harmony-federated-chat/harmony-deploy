// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The generated files. Values live in `.env` and `compose.yaml` refers to them, so a changed
//! answer rarely changes a file that somebody may have edited, and Dockge and Portainer show
//! the settings as variables.

use std::fmt::Write as _;
use std::path::Path;

use crate::answers::{Answers, Certificate, Storage};
use crate::managed::hash;
use crate::proxy::{POCKET_ID_CLOSED, Software, closed_pattern};
use crate::secrets::Secrets;
use crate::snippets;

/// Third-party images, always an exact version: an upgrade is a new harmony-deploy.
pub const CADDY: &str = "docker.io/library/caddy:2.11.9";
pub const POSTGRES: &str = "docker.io/library/postgres:17.12";
pub const POCKET_ID: &str = "ghcr.io/pocket-id/pocket-id:v2.19.3";
pub const COTURN: &str = "docker.io/coturn/coturn:4.19.2";

pub const ENV: &str = ".env";
pub const COMPOSE: &str = "compose.yaml";

/// The settings in `.env` that this tool writes. Everybody may see them; the secrets are in
/// [`crate::secrets::ALL`].
pub const SETTINGS: [&str; 18] = [
    "HARMONY_DOMAIN",
    "WEB_HOST",
    "AUTH_HOST",
    "ADMIN_EMAIL",
    "ADMIN_USERNAME",
    "ADMIN_DISPLAY_NAME",
    "HARMONY_IMAGE",
    "ALLOW_INVITE_SIGNUPS",
    "HTTP_PORT",
    "HTTPS_PORT",
    "HARMONY_LISTEN",
    "POCKET_ID_LISTEN",
    "PROXY_NETWORK",
    "PUBLIC_IPS",
    "SFU_PORT",
    "TURN_HOST",
    "TURN_PORT",
    "TURNS_PORT",
];
/// Set by the administrator when the stack needs it.
pub const STACK_DIR: &str = "STACK_DIR";

/// One generated file: its path in the folder and its text without the header.
pub struct Generated {
    pub path: &'static str,
    pub body: String,
    /// Holds secrets: mode 0600.
    pub secret: bool,
}

/// All files, `.env` first: the others are worth nothing without the secrets.
pub fn files(a: &Answers, secrets: &Secrets) -> Vec<Generated> {
    let plain = |path, body| Generated {
        path,
        body,
        secret: false,
    };
    let mut all = vec![Generated {
        path: ENV,
        body: env(a, secrets),
        secret: true,
    }];
    let mut config = Vec::new();
    if a.proxy.is_caddy() {
        config.push(plain("config/caddy/Caddyfile", caddyfile(a)));
        if a.caddy_gives_certificate() {
            config.push(plain("config/caddy/run.sh", CADDY_RUN.to_owned()));
        }
    }
    if a.has_coturn() {
        config.push(plain(
            "config/coturn/turnserver.conf",
            TURNSERVER_CONF.to_owned(),
        ));
        config.push(plain("config/coturn/run.sh", COTURN_RUN.to_owned()));
    }
    if let Certificate::Files { certificate, key } = a.certificate()
        && a.has_turns()
    {
        config.push(plain(
            "config/turn-certificate/run.sh",
            copy_certificate_run(certificate, key),
        ));
    }
    let compose = compose(a, &config);
    all.extend(config);
    all.push(plain(COMPOSE, compose));
    all.extend(
        snippets::files(a)
            .into_iter()
            .map(|(path, body)| plain(path, body)),
    );
    all
}

/// The data without which it is another server.
pub const SERVER_DATA: [&str; 3] = ["data/postgres", "data/harmony", "data/pocket-id"];

/// Every data folder or volume the stack uses.
fn stores(a: &Answers) -> Vec<&'static str> {
    let mut all = SERVER_DATA.to_vec();
    if a.proxy.is_caddy() {
        all.push("data/caddy");
    }
    if a.has_turns() {
        all.push("data/coturn");
    }
    all
}

/// The folders under `data/` with bind mounts.
pub fn data_dirs(a: &Answers) -> Vec<&'static str> {
    match a.storage {
        Storage::Bind => stores(a),
        Storage::Volumes => Vec::new(),
    }
}

/// The names compose may give the named volumes of a stack called `project`, whatever its
/// answers are. Another stack's can begin the same way, so nothing goes by the beginning.
pub(crate) fn volume_names(project: &str) -> [String; 5] {
    ["postgres", "harmony", "pocket-id", "caddy", "coturn"].map(|s| format!("{project}_{s}-data"))
}

/// What a restore makes next to a folder or a volume of data.
#[derive(Clone, Copy)]
pub(crate) enum DataCopy {
    /// What it is about to put there.
    New,
    /// What was there.
    Before,
    /// What was restored, after a way back.
    Restored,
}

/// The name of such a copy of `real`. Volumes have no dot before the date of what is kept.
pub(crate) fn copy_name(real: &str, volume: bool, copy: DataCopy, stamp: &str) -> String {
    let dot = if volume { '-' } else { '.' };
    match copy {
        DataCopy::New => format!("{real}.new-{stamp}"),
        DataCopy::Before => format!("{real}{dot}before-{stamp}"),
        DataCopy::Restored => format!("{real}{dot}restored-{stamp}"),
    }
}

/// Whether `name` is a volume of the stack, or a copy that a restore made of one.
pub(crate) fn is_volume_of(project: &str, name: &str) -> bool {
    volume_names(project).iter().any(|volume| {
        name.strip_prefix(volume.as_str()).is_some_and(|rest| {
            rest.is_empty()
                || [DataCopy::New, DataCopy::Before, DataCopy::Restored]
                    .iter()
                    .any(|copy| rest.starts_with(&copy_name("", true, *copy, "")))
        })
    })
}

/// The names compose gives the named volumes.
pub fn volumes(a: &Answers) -> Vec<String> {
    match a.storage {
        Storage::Bind => Vec::new(),
        Storage::Volumes => stores(a)
            .iter()
            .map(|s| format!("{}_{}-data", a.project, s.trim_start_matches("data/")))
            .collect(),
    }
}

fn env(a: &Answers, secrets: &Secrets) -> String {
    let mut s = format!(
        "# Settings and SECRETS of this Harmony server. Keep a backup of this file: without the
# secrets the data cannot be opened. To change a setting, run harmony-deploy again.

HARMONY_DOMAIN={}
# Sign-in (Pocket ID). Passkeys are bound to this name: it must not change.
AUTH_HOST={}
ADMIN_EMAIL={}
HARMONY_IMAGE={}
ALLOW_INVITE_SIGNUPS={}
",
        a.domain,
        a.auth_host(),
        a.admin_email,
        a.image,
        a.allow_invite_signups,
    );
    if a.admin_username.is_some() || a.admin_display_name.is_some() {
        s += "# The administrator's account is made with these at the first start, and not \
              changed after.\n";
    }
    if let Some(name) = &a.admin_username {
        let _ = writeln!(s, "ADMIN_USERNAME={name}");
    }
    if let Some(name) = &a.admin_display_name {
        // Quoted: spaces, # and ' stay what they are.
        let _ = writeln!(s, "ADMIN_DISPLAY_NAME=\"{name}\"");
    }
    if a.has_web_host() || a.proxy.is_traefik() {
        s += &format!(
            "# The web client and the API run on this name.\nWEB_HOST={}\n",
            a.web_host()
        );
    }
    if a.proxy.is_caddy() {
        for (name, (_, port)) in ["HTTP_PORT", "HTTPS_PORT"].iter().zip(a.proxy.host_ports()) {
            s += &format!("{name}={port}\n");
        }
    }
    if let Some(p) = a.proxy.publish() {
        s += &format!(
            "# Where your proxy reaches Harmony and Pocket ID. Nobody else may.
HARMONY_LISTEN={}
POCKET_ID_LISTEN={}
",
            p.harmony, p.pocket_id
        );
    }
    if let Some(network) = a.proxy.shared_network() {
        s += &format!(
            "# The existing network of your proxy's container.\nPROXY_NETWORK={network}\n"
        );
    }
    if a.has_voice() {
        s += &format!(
            "
# Voice. PUBLIC_IPS: where people on the internet reach this machine.
PUBLIC_IPS={}
SFU_PORT={}
",
            a.voice.public_ips.join(","),
            a.voice.sfu_port
        );
    }
    if a.has_coturn() {
        s += &format!(
            "TURN_HOST={}\nTURN_PORT={}\n",
            a.turn_host(),
            a.voice.turn_port
        );
    }
    if a.has_turns() {
        s += &format!("TURNS_PORT={}\n", a.voice.turns_port);
    }
    s += "
# If your tool starts this stack from another place (Portainer's web editor does), add a line
# with the full path of its folder at the end: STACK_DIR=/path/of/this/folder

# Secrets, made once.
";
    for kind in &crate::secrets::ALL {
        s += &format!("{}={}\n", kind.key, secrets.get(kind.key));
    }
    s
}

fn caddyfile(a: &Answers) -> String {
    let mut s = if a.has_web_host() {
        CADDYFILE.replacen(
            "{$HARMONY_DOMAIN} {\n\treverse_proxy harmony:8080\n}\n",
            "{$WEB_HOST} {
	reverse_proxy harmony:8080
}

# The domain itself only shows where the server is.
{$HARMONY_DOMAIN} {
	handle /.well-known/polyproto-core {
		reverse_proxy harmony:8080
	}
	handle {
		redir https://{$WEB_HOST}{uri}
	}
}
",
            1,
        )
    } else {
        CADDYFILE.to_owned()
    }
    .replace("CLOSED", &POCKET_ID_CLOSED.join(" "));
    let others = [a.domain.clone(), a.auth_host(), a.web_host().to_owned()];
    if a.caddy_gives_certificate() && !others.contains(&a.turn_host()) {
        s += "
# Only here to get a certificate for the TURN server.
{$TURN_HOST} {
	respond \"This name is for voice calls.\" 404
}
";
    }
    s
}

const CADDYFILE: &str = "
# Automatic HTTPS. The names come from .env; the certificates from Let's Encrypt.
{
	email {$ADMIN_EMAIL}
}

{$HARMONY_DOMAIN} {
	reverse_proxy harmony:8080
}

{$AUTH_HOST} {
	# Before Pocket ID has its administrator, these let anybody become it. Harmony sets it up
	# from the inside.
	@setup path CLOSED
	respond @setup 404
	reverse_proxy pocket-id:1411
}
";

/// Caddy has the certificates; coturn may see only its own. So Caddy's container hands that
/// one over, in one file so that the certificate and the key always belong together.
const CADDY_RUN: &str = r#"
# Starts Caddy, and gives the TURN server a copy of its certificate, also after each renewal.
copy_certificate() {
    crt=$(ls -t /data/caddy/certificates/*/"$TURN_HOST/$TURN_HOST.crt" 2>/dev/null | head -n 1)
    [ -n "$crt" ] && [ -s "${crt%.crt}.key" ] || return 1
    (umask 077 && cat "$crt" "${crt%.crt}.key" > /turn-cert/.new) || return 1
    if cmp -s /turn-cert/.new /turn-cert/turn.pem; then
        rm -f /turn-cert/.new
    else
        # 65534: the user of the coturn image.
        chown 65534:65534 /turn-cert/.new && mv /turn-cert/.new /turn-cert/turn.pem
        echo "gave the TURN server a new certificate"
    fi
}
# The folder may be root's own; the TURN server must be able to look into it.
chmod 755 /turn-cert
while :; do
    if copy_certificate; then sleep 60; else sleep 5; fi
done &
exec caddy run --config /etc/caddy/Caddyfile --adapter caddyfile
"#;

/// Somebody else has the certificate, in files only root may read. This container has nothing
/// but them, and hands them over as Caddy's does.
fn copy_certificate_run(certificate: &Path, key: &Path) -> String {
    format!(
        r#"
# Gives the TURN server a copy of your certificate, also after each renewal.
certificate="{}"
key="{}"
copy_certificate() {{
    [ -s "$certificate" ] && [ -s "$key" ] || return 1
    (umask 077 && {{ cat "$certificate" && echo && cat "$key"; }} > /turn-cert/.new) || return 1
    # In the middle of a renewal the two may not belong together.
    [ "$(openssl x509 -in "$certificate" -noout -pubkey)" = "$(openssl pkey -in "$key" -pubout)" ] || return 1
    if cmp -s /turn-cert/.new /turn-cert/turn.pem; then
        rm -f /turn-cert/.new
    else
        # 65534: the user of the coturn image.
        chown 65534:65534 /turn-cert/.new && mv /turn-cert/.new /turn-cert/turn.pem
        echo "gave the TURN server a new certificate"
    fi
}}
trap 'exit 0' TERM INT
# The folder may be root's own; the TURN server must be able to look into it.
chmod 755 /turn-cert
told=
while :; do
    if copy_certificate; then
        told= wait=60
    else
        [ -n "$told" ] || echo "cannot read a certificate and its key in $certificate and $key"
        told=yes wait=5
    fi
    sleep "$wait" &
    wait $!
done
"#,
        in_container(certificate, "certificate"),
        in_container(key, "key")
    )
}

/// The folder to mount for a file. certbot's `live/` holds links into `archive/` next to it.
pub fn certificate_root(file: &Path) -> &Path {
    file.ancestors()
        .find(|d| d.file_name().is_some_and(|n| n == "live"))
        .and_then(Path::parent)
        .or_else(|| file.parent())
        .expect("a full path of a file")
}

fn in_container(file: &Path, name: &str) -> String {
    let rest = file.strip_prefix(certificate_root(file)).unwrap_or(file);
    format!("/from/{name}/{}", rest.display())
}

/// No relay address or ports to publish: the media server is the only peer, and it is reached
/// over the voice network.
const TURNSERVER_CONF: &str = "
# The TURN server, for people whose network blocks a direct voice connection. It relays only to
# Harmony's media server (run.sh adds that address, the secret and the certificate).
listening-port=3478
tls-listening-port=5349
use-auth-secret
fingerprint
stale-nonce=600
no-tcp-relay
no-multicast-peers
denied-peer-ip=0.0.0.0-255.255.255.255
denied-peer-ip=::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff
# Per credential, which lasts an hour: each join makes several, and lost ones linger.
user-quota=100
total-quota=1200
log-file=stdout
simple-log
pidfile=/tmp/turnserver.pid
";

/// Whoever provides the certificate puts it at `/turn-cert/turn.pem` (certificate, then key).
const COTURN_RUN: &str = r#"
# Starts the TURN server. Without a certificate in /turn-cert it runs without TLS; a new one is
# loaded without interrupting calls.
umask 077
cert=/turn-cert/turn.pem
conf=/tmp/turnserver.conf
{
    cat /etc/harmony-coturn/turnserver.conf
    echo "realm=$TURN_HOST"
    echo "static-auth-secret=$TURN_SECRET"
    echo "allowed-peer-ip=$SFU_IP"
    # This container's address on the network with the media server.
    echo "relay-ip=$RELAY_IP"
} > "$conf" || exit 1
unset TURN_SECRET

start() {
    if [ -s "$cert" ]; then
        cp "$cert" /tmp/turn.pem
        tls=yes
        turnserver -c "$conf" --cert=/tmp/turn.pem --pkey=/tmp/turn.pem &
    else
        echo "no certificate: starting without TLS"
        tls=no
        turnserver -c "$conf" --no-tls &
    fi
    server=$!
}
trap 'kill "$server"; wait "$server"; exit 0' TERM INT
start
while kill -0 "$server" 2>/dev/null; do
    sleep 5 &
    wait $!
    if [ -s "$cert" ] && ! cmp -s "$cert" /tmp/turn.pem; then
        if [ "$tls" = yes ]; then
            cp "$cert" /tmp/turn.pem
            echo "loading the new certificate"
            kill -USR2 "$server"
        else
            kill "$server"
            wait "$server"
            start
        fi
    fi
done
echo "the TURN server stopped"
exit 1
"#;

/// The mount of a data folder or volume.
fn mount(a: &Answers, name: &str, target: &str, read_only: bool) -> String {
    match a.storage {
        Storage::Bind => bind(&format!("data/{name}"), target, read_only),
        Storage::Volumes => format!("      - {name}-data:{target}{}\n", when(read_only, ":ro")),
    }
}

/// The mount of something in the stack's folder. Compose must not make it when it is missing,
/// for example because a disk is not there: the server would start empty, with a new key.
fn bind(source: &str, target: &str, read_only: bool) -> String {
    format!(
        "      - type: bind
        source: ${{STACK_DIR:-.}}/{source}
        target: {target}
{}        bind: {{ create_host_path: false, selinux: z }}
",
        when(read_only, "        read_only: true\n")
    )
}

/// Takes all rights of root away except `caps`, for good.
fn hardening(caps: &[&str]) -> String {
    format!(
        "    cap_drop: [ALL]
    cap_add: [{}]
    security_opt: [\"no-new-privileges:true\"]
",
        caps.join(", ")
    )
}

/// For an entrypoint that starts as root, gives the data to its own user and becomes that one.
const TO_OWN_USER: [&str; 5] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETGID", "SETUID"];

/// `text` if `yes`, for optional lines.
fn when(yes: bool, text: &str) -> &str {
    if yes { text } else { "" }
}

fn compose(a: &Answers, config: &[Generated]) -> String {
    let mut s = format!(
        "
# Harmony (server and web client), Pocket ID (sign-in), PostgreSQL{}{}.
# Start it with `docker compose up -d` or `podman compose up -d`. The settings are in .env.
# Put changes and additions of your own in compose.override.yaml: harmony-deploy never
# touches that file.
name: \"{}\"

services:
",
        when(a.has_coturn(), ", coturn (TURN)"),
        when(a.proxy.is_caddy(), ", Caddy (HTTPS)"),
        a.project,
    );
    // Compose does not see that a mounted file changed; with its hash in a label it does, and
    // makes a new container.
    let config_hash = |dir: &str| {
        let all: String = config
            .iter()
            .filter(|f| f.path.starts_with(dir))
            .map(|f| f.body.as_str())
            .collect();
        hash(&all)[..12].to_owned()
    };
    let mut services = Vec::new();
    if a.proxy.is_caddy() {
        services.push(caddy_service(a, &config_hash("config/caddy/")));
    }
    if let Certificate::Files { certificate, key } = a.certificate()
        && a.has_turns()
    {
        let hash = config_hash("config/turn-certificate/");
        services.push(certificate_service(a, certificate, key, &hash));
    }
    services.push(harmony_service(a));
    services.push(postgres_service(a));
    services.push(pocket_id_service(a));
    if a.has_coturn() {
        services.push(coturn_service(a, &config_hash("config/coturn/")));
    }
    s += &services.join("\n");
    s += "
# Each container reaches only what it needs. The internal ones have no way out.
networks:
  web:
";
    if a.proxy.shared_network().is_some() {
        // One way out, so that replies never leave by another one than the question came in.
        s += "    internal: true
  # Your proxy's network, and the way to the internet.
  proxy:
    external: true
    name: ${PROXY_NETWORK:?}
";
    }
    s += "  db:
    internal: true
";
    if a.has_coturn() {
        // Internal, so that everything else Harmony sends and receives goes over `web`.
        s += &format!(
            "  # The TURN server's way to the internet, and its way to the media server.
  turn:
  voice:
    internal: true
    ipam:
      config:
        - subnet: {}
",
            a.voice.subnet,
        );
    }
    if a.storage == Storage::Volumes {
        s += "\nvolumes:\n";
        for store in stores(a) {
            s += &format!("  {}-data:\n", store.trim_start_matches("data/"));
        }
    }
    s
}

fn caddy_service(a: &Answers, config_hash: &str) -> String {
    let turn = a.caddy_gives_certificate();
    let turn_cert = mount(a, "coturn", "/turn-cert", false);
    // It runs as root, and the data folder may belong to somebody else. CHOWN and FOWNER are
    // for the TURN server's copy of the certificate.
    let caps: &[_] = if turn {
        &["CHOWN", "DAC_OVERRIDE", "FOWNER", "NET_BIND_SERVICE"]
    } else {
        &["DAC_OVERRIDE", "NET_BIND_SERVICE"]
    };
    format!(
        "  caddy:
    image: {CADDY}
    restart: unless-stopped
{}{}    ports:
      - \"${{HTTP_PORT:?}}:80/tcp\"
      - \"${{HTTPS_PORT:?}}:443/tcp\"
      - \"${{HTTPS_PORT:?}}:443/udp\"
    environment:
      HARMONY_DOMAIN: ${{HARMONY_DOMAIN:?}}
      AUTH_HOST: ${{AUTH_HOST:?}}
      ADMIN_EMAIL: ${{ADMIN_EMAIL:?}}
{}{}    labels:
{NOT_FOR_TRAEFIK}      org.harmony.config: \"{config_hash}\"
    volumes:
{}{}{}    networks:
      web:
        # Containers that use the public names reach Caddy directly, without a detour
        # through the public address.
        aliases:
          - ${{HARMONY_DOMAIN:?}}
          - ${{AUTH_HOST:?}}
{}",
        when(turn, "    entrypoint: [\"sh\", \"/etc/caddy/run.sh\"]\n"),
        hardening(caps),
        when(a.has_web_host(), "      WEB_HOST: ${WEB_HOST:?}\n"),
        when(turn, "      TURN_HOST: ${TURN_HOST:?}\n"),
        bind("config/caddy", "/etc/caddy", true),
        mount(a, "caddy", "/data", false),
        when(turn, &turn_cert),
        when(a.has_web_host(), "          - ${WEB_HOST:?}\n"),
    )
}

/// Uses the TURN server's image, which has a shell and openssl.
fn certificate_service(a: &Answers, certificate: &Path, key: &Path, config_hash: &str) -> String {
    let from = |file, name| {
        format!(
            "      - type: bind
        source: \"{}\"
        target: /from/{name}
        read_only: true
        bind: {{ create_host_path: false }}
",
            certificate_root(file).display()
        )
    };
    format!(
        "  # Copies your certificate for the TURN server. The files are not ours, so they are only
  # read, and keep their labels where SELinux is on.
  turn-certificate:
    image: {COTURN}
    restart: unless-stopped
    user: \"0:0\"
    entrypoint: [\"sh\", \"/etc/turn-certificate/run.sh\"]
    cap_drop: [ALL]
    cap_add: [CHOWN, DAC_OVERRIDE, FOWNER]
    security_opt: [\"no-new-privileges:true\", \"label=disable\"]
    network_mode: none
    read_only: true
    tmpfs:
      - /var/lib/coturn
    labels:
{NOT_FOR_TRAEFIK}      org.harmony.config: \"{config_hash}\"
    volumes:
{}{}{}{}",
        bind("config/turn-certificate", "/etc/turn-certificate", true),
        from(certificate, "certificate"),
        from(key, "key"),
        mount(a, "coturn", "/turn-cert", false),
    )
}

/// Traefik publishes every container it finds, unless told otherwise, and past our rules.
const NOT_FOR_TRAEFIK: &str = "      traefik.enable: \"false\"\n";

/// What Traefik reads from a container on its network. `rule` is in backticks, as Traefik wants.
fn traefik_labels(a: &Answers, service: &str, rule: &str, port: u16) -> String {
    if !a.proxy.is_traefik() || a.proxy.shared_network().is_none() {
        return format!("    labels:\n{NOT_FOR_TRAEFIK}");
    }
    let router = format!("traefik.http.routers.{service}");
    let resolver = a.proxy.traefik_cert_resolver.as_ref();
    format!(
        "    labels:
      traefik.enable: \"true\"
      traefik.docker.network: ${{PROXY_NETWORK:?}}
      {router}.rule: \"{rule}\"
      {router}.entrypoints: \"{}\"
      {router}.tls: \"true\"
{}      traefik.http.services.{service}.loadbalancer.server.port: \"{port}\"
",
        snippets::entrypoint(a),
        resolver.map_or(String::new(), |r| format!(
            "      {router}.tls.certresolver: \"{r}\"\n"
        )),
    )
}

fn harmony_service(a: &Answers) -> String {
    let service = a.harmony_service();
    let pocket_id = a.pocket_id_service();
    let mut s = format!("  {service}:\n");
    s += "    image: ${HARMONY_IMAGE:?}
    restart: unless-stopped
    # Root only to give the data folder to the image's own user, then the server runs as that.
    user: \"0:0\"
    entrypoint:
      - sh
      - -c
      - >-
        find /var/lib/harmony ! -user harmony -exec chown harmony:harmony {} + &&
        exec setpriv --reuid=harmony --regid=harmony --init-groups --no-new-privs harmony-server
";
    s += &hardening(&TO_OWN_USER);
    s += &format!(
        "    environment:
      HARMONY_DOMAIN: ${{HARMONY_DOMAIN:?}}
      HARMONY_PUBLIC_URL: https://${{{}:?}}
      HARMONY_DATABASE_URL: postgres://harmony:${{POSTGRES_PASSWORD:?}}@{}:5432/harmony
",
        if a.has_web_host() {
            "WEB_HOST"
        } else {
            "HARMONY_DOMAIN"
        },
        a.postgres_name(),
    );
    s += "      ADMIN_EMAIL: ${ADMIN_EMAIL:?}\n";
    // Only when they are chosen: a stack from before stays as it is.
    for (key, value) in [
        ("ADMIN_USERNAME", &a.admin_username),
        ("ADMIN_DISPLAY_NAME", &a.admin_display_name),
    ] {
        if value.is_some() {
            let _ = writeln!(s, "      {key}: ${{{key}:-}}");
        }
    }
    s += "      HARMONY_ALLOW_INVITE_SIGNUPS: \"${ALLOW_INVITE_SIGNUPS:?}\"
      HARMONY_OIDC_DISCOVERY_URL: https://${AUTH_HOST:?}/.well-known/openid-configuration
      HARMONY_POCKET_ID_PUBLIC_URL: https://${AUTH_HOST:?}
      HARMONY_POCKET_ID_API_KEY: ${POCKET_ID_API_KEY:?}
      # Harmony and Pocket ID reach each other over the compose network.
";
    s += &format!(
        "      HARMONY_POCKET_ID_URL: http://{pocket_id}:1411
      HARMONY_INTERNAL_URL: http://{service}:8080
      # {} in front: its X-Forwarded-For tells who a request is from.
      HARMONY_TRUSTED_PROXY_HOPS: \"{}\"
",
        match a.proxy.hops() {
            1 => "One proxy".to_owned(),
            n => format!("{n} proxies"),
        },
        a.proxy.hops(),
    );
    if !a.require_passkey {
        s += "      HARMONY_REQUIRE_PASSKEY: \"false\"\n";
    }
    if !a.has_voice() {
        s += "      HARMONY_VOICE: \"false\"\n";
    } else if a.has_coturn() {
        s += &format!(
            "      HARMONY_VOICE_MEDIA_PORT: \"${{SFU_PORT:?}}\"
      # The second address is for coturn, which is on the same network.
      HARMONY_VOICE_PUBLIC_IPS: \"${{PUBLIC_IPS:?}},{}\"
      HARMONY_VOICE_TURN_URLS: \"turn:${{TURN_HOST:?}}:${{TURN_PORT:?}}?transport=udp,turn:${{TURN_HOST:?}}:${{TURN_PORT:?}}?transport=tcp{}\"
      HARMONY_VOICE_TURN_SECRET: ${{TURN_SECRET:?}}
",
            a.sfu_ip(),
            when(a.has_turns(), ",turns:${TURN_HOST:?}:${TURNS_PORT:?}?transport=tcp"),
        );
    } else {
        s += "      HARMONY_VOICE_MEDIA_PORT: \"${SFU_PORT:?}\"
      HARMONY_VOICE_PUBLIC_IPS: \"${PUBLIC_IPS:?}\"
";
    }
    let mut ports = Vec::new();
    if a.proxy.publish().is_some() {
        ports.push("${HARMONY_LISTEN:?}:8080/tcp".to_owned());
    }
    if a.has_voice() {
        // The media server tells clients its port: the same inside and outside.
        ports.push("${SFU_PORT:?}:${SFU_PORT:?}/udp".to_owned());
        ports.push("${SFU_PORT:?}:${SFU_PORT:?}/tcp".to_owned());
    }
    s += &port_list(&ports);
    let mut rule = "Host(`${WEB_HOST:?}`)".to_owned();
    if a.has_web_host() {
        rule += " || (Host(`${HARMONY_DOMAIN:?}`) && Path(`/.well-known/polyproto-core`))";
    }
    s += &traefik_labels(a, &service, &rule, 8080);
    s += &format!(
        "    volumes:
      # The key of this server (server-key.pem). Back it up.
{}",
        mount(a, "harmony", "/var/lib/harmony", false)
    );
    s += "    networks:\n      web:\n";
    s += when(a.proxy.shared_network().is_some(), "      proxy:\n");
    s += "      db:\n";
    if a.has_coturn() {
        s += &format!(
            "      voice:
        # Fixed: the only address coturn may relay to.
        ipv4_address: {}
",
            a.sfu_ip()
        );
    }
    s + &format!(
        "    depends_on:
      postgres:
        condition: service_healthy
      {pocket_id}:
        condition: service_healthy
    healthcheck:
      test: [\"CMD\", \"harmony-server\", \"healthcheck\"]
      interval: 10s
      timeout: 5s
      retries: 6
      start_period: 30s
"
    )
}

fn port_list(ports: &[String]) -> String {
    if ports.is_empty() {
        return String::new();
    }
    let lines: String = ports.iter().map(|p| format!("      - \"{p}\"\n")).collect();
    format!("    ports:\n{lines}")
}

fn postgres_service(a: &Answers) -> String {
    format!(
        "  postgres:
    image: {POSTGRES}
    restart: unless-stopped
{}    environment:
      POSTGRES_USER: harmony
      POSTGRES_PASSWORD: ${{POSTGRES_PASSWORD:?}}
      POSTGRES_DB: harmony
    labels:
{NOT_FOR_TRAEFIK}    volumes:
{}    networks:
      db:
{}    healthcheck:
      test: [\"CMD-SHELL\", \"pg_isready -U harmony -d harmony\"]
      interval: 5s
      timeout: 5s
      retries: 10
      # The first start makes the database; on a slow disk that takes a while.
      start_period: 120s
",
        hardening(&TO_OWN_USER),
        mount(a, "postgres", "/var/lib/postgresql/data", false),
        // Another stack on the shared network may have a `postgres` too.
        when(
            a.proxy.shared_network().is_some(),
            &format!("        aliases:\n          - {}\n", a.postgres_name())
        ),
    )
}

fn pocket_id_service(a: &Answers) -> String {
    let service = a.pocket_id_service();
    let shared = a.proxy.shared_network().is_some();
    let ports: Vec<_> = a
        .proxy
        .publish()
        .map(|_| "${POCKET_ID_LISTEN:?}:1411/tcp".to_owned())
        .into_iter()
        .collect();
    // Not at the beginning only: Traefik does not clean every path as Pocket ID does.
    let rule = format!(
        "Host(`${{AUTH_HOST:?}}`) && !PathRegexp(`(?i){}`)",
        closed_pattern("(/|%2f)+")
    );
    let cloudflare = a.proxy.software == Some(Software::Cloudflared);
    format!(
        "  {service}:
    image: {POCKET_ID}
    restart: unless-stopped
{}    environment:
      APP_URL: https://${{AUTH_HOST:?}}
      ENCRYPTION_KEY: ${{POCKET_ID_ENCRYPTION_KEY:?}}
      # Lets Harmony set Pocket ID up.
      STATIC_API_KEY: ${{POCKET_ID_API_KEY:?}}
      # The proxy sets the X-Forwarded-* headers.
      TRUST_PROXY: \"true\"
{}      ANALYTICS_DISABLED: \"true\"
{}{}    volumes:
{}    networks:
      web:
{}    healthcheck:
      test: [\"CMD\", \"/app/pocket-id\", \"healthcheck\"]
      interval: 10s
      timeout: 5s
      retries: 6
      start_period: 120s
",
        hardening(&TO_OWN_USER),
        when(
            cloudflare,
            "      # Cloudflare adds to an X-Forwarded-For that a visitor made up; this one it replaces.
      TRUSTED_PLATFORM: CF-Connecting-IP
"
        ),
        port_list(&ports),
        traefik_labels(a, &service, &rule, 1411),
        mount(a, "pocket-id", "/app/data", false),
        when(shared, "      proxy:\n"),
    )
}

fn coturn_service(a: &Answers, config_hash: &str) -> String {
    let turns = a.has_turns();
    let cert = mount(a, "coturn", "/turn-cert", true);
    format!(
        "  coturn:
    image: {COTURN}
    restart: unless-stopped
    entrypoint: [\"sh\", \"/etc/harmony-coturn/run.sh\"]
{}    read_only: true
    # The second is a volume the image declares: without this each new container leaves one behind.
    tmpfs:
      - /tmp
      - /var/lib/coturn
    ports:
      - \"${{TURN_PORT:?}}:3478/udp\"
      - \"${{TURN_PORT:?}}:3478/tcp\"
{}    environment:
      TURN_HOST: ${{TURN_HOST:?}}
      TURN_SECRET: ${{TURN_SECRET:?}}
      SFU_IP: {}
      RELAY_IP: {}
    labels:
{NOT_FOR_TRAEFIK}      org.harmony.config: \"{config_hash}\"
    volumes:
{}{}    networks:
      turn:
      voice:
        ipv4_address: {}
    healthcheck:
      test: [\"CMD\", \"turnutils_stunclient\", \"-p\", \"3478\", \"127.0.0.1\"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 10s
",
        // Its program file asks for this right, and does not start without it.
        hardening(&["NET_BIND_SERVICE"]),
        when(turns, "      - \"${TURNS_PORT:?}:5349/tcp\"\n"),
        a.sfu_ip(),
        a.relay_ip(),
        bind("config/coturn", "/etc/harmony-coturn", true),
        when(turns, &cert),
        a.relay_ip(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{Kind, Proxy};

    /// Only test setups switch it off; a stack from before stays as it is.
    #[test]
    fn the_passkey_requirement_is_written_only_when_switched_off() {
        let mut a = Answers::default();
        assert!(!harmony_service(&a).contains("HARMONY_REQUIRE_PASSKEY"));
        assert!(!a.to_file().contains("require_passkey"));
        a = toml::from_str("require_passkey = false").unwrap();
        assert!(harmony_service(&a).contains("      HARMONY_REQUIRE_PASSKEY: \"false\"\n"));
    }

    /// A variable that is not in the lists would be taken for the administrator's own.
    #[test]
    fn every_line_of_env_is_known() {
        let secrets = Secrets::from_env(&[], false).unwrap();
        let mut web = Answers {
            web_host: Some("web.example.org".into()),
            ..Answers::default()
        };
        let mut all = env(&web, &secrets);
        web.proxy = Proxy::new(Kind::Host);
        web.admin_username = Some("kim".into());
        web.admin_display_name = Some("Kim".into());
        all += &env(&web, &secrets);
        web.proxy = Proxy::new(Kind::Container);
        web.proxy.network = Some("proxy".into());
        all += &env(&web, &secrets);
        for e in crate::env_file::entries(&all) {
            assert!(
                SETTINGS.contains(&&*e.key) || crate::secrets::ALL.iter().any(|k| k.key == e.key),
                "{}",
                e.key
            );
        }
        for key in SETTINGS {
            assert!(all.contains(&format!("\n{key}=")), "{key}");
        }
    }

    #[test]
    fn certbots_links_stay_inside_the_mount() {
        let live = Path::new("/etc/letsencrypt/live/example.org/fullchain.pem");
        assert_eq!(certificate_root(live), Path::new("/etc/letsencrypt"));
        assert_eq!(
            in_container(live, "certificate"),
            "/from/certificate/live/example.org/fullchain.pem"
        );
        let plain = Path::new("/srv/certs/example.key");
        assert_eq!(certificate_root(plain), Path::new("/srv/certs"));
        assert_eq!(in_container(plain, "key"), "/from/key/example.key");
    }
}
