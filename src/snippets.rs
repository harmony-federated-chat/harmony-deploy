// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a proxy outside the stack needs to be told: files in `proxy/` for its program, and the
//! steps to use them. This tool never changes another program's configuration.
//!
//! Every snippet passes on both names with WebSocket and large uploads, keeps
//! [`crate::proxy::POCKET_ID_CLOSED`] closed, and sends the visitor's address without anything
//! that the visitor made up.

use std::fmt::Write as _;
use std::net::SocketAddr;

use crate::answers::Answers;
use crate::proxy::{Kind, POCKET_ID_CLOSED, Software, closed_pattern};

/// The only path the domain itself has to answer when the server has another web name.
pub const DISCOVERY: &str = "/.well-known/polyproto-core";
pub const STEPS: &str = "proxy/steps.txt";

/// For programs that cannot pick one address from the header.
const POCKET_ID_FIRST: &str = " Let the first proxy replace X-Forwarded-For instead of adding to \
     it, if it can: Pocket ID believes the first address in it (for its limits and its log).";

/// Where Traefik takes HTTPS in.
pub fn entrypoint(a: &Answers) -> &str {
    a.proxy.traefik_entrypoint.as_deref().unwrap_or("websecure")
}

/// The proxy's view of Harmony and Pocket ID, as `name:port`.
fn upstreams(a: &Answers) -> (String, String) {
    let Some(p) = a.proxy.publish() else {
        return (
            format!("{}:8080", a.harmony_service()),
            format!("{}:1411", a.pocket_id_service()),
        );
    };
    let show = |at: SocketAddr| {
        if at.ip().is_unspecified() {
            format!("<address of this machine>:{}", at.port())
        } else {
            at.to_string()
        }
    };
    (show(p.harmony), show(p.pocket_id))
}

/// The files, with their paths in the stack's folder.
pub fn files(a: &Answers) -> Vec<(&'static str, String)> {
    let Some(software) = a.proxy.software.filter(|_| !a.proxy.is_caddy()) else {
        return Vec::new();
    };
    let mut all = match software {
        Software::Caddy => vec![("proxy/Caddyfile", caddy(a))],
        Software::Nginx => {
            let mut all = vec![("proxy/nginx.conf", nginx(a))];
            if a.has_web_host() {
                all.push(("proxy/nginx-domain.conf", nginx_domain(a)));
            }
            all
        }
        Software::NginxProxyManager => {
            let mut all = vec![
                ("proxy/npm-chat.conf", npm(a, false)),
                ("proxy/npm-auth.conf", npm(a, true)),
            ];
            if a.has_web_host() {
                all.push(("proxy/npm-domain.conf", npm_domain(a)));
            }
            all
        }
        // In a container it reads labels, which are in compose.yaml.
        Software::Traefik if a.proxy.shared_network().is_some() => Vec::new(),
        Software::Traefik => vec![("proxy/traefik.yml", traefik(a))],
        Software::Haproxy => vec![("proxy/haproxy.cfg", haproxy(a))],
        Software::Cloudflared => vec![("proxy/cloudflared.yml", cloudflared(a))],
        Software::Pangolin | Software::Other => Vec::new(),
    };
    all.push((STEPS, format!("\n{}", steps(a))));
    all
}

fn caddy(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    // Caddy replaces the header, unless it trusts who connects.
    let pass = |to: &str| {
        if a.proxy.hops() == 1 {
            format!("reverse_proxy {to}")
        } else {
            format!(
                "reverse_proxy {to} {{
		# The proxy before this one. If its address is not a private one, write it here.
		trusted_proxies private_ranges
	}}"
            )
        }
    };
    let mut s = format!(
        "
# Add this to your Caddyfile.
{} {{
	{}
}}

{} {{
	# Before Pocket ID has its administrator, these let anybody become it.
	@setup path {}
	respond @setup 404
	{}
}}
",
        a.web_host(),
        pass(&harmony),
        a.auth_host(),
        POCKET_ID_CLOSED.join(" "),
        pass(&pocket_id),
    );
    if a.has_web_host() {
        let _ = write!(
            s,
            "
# The domain itself only shows where the server is. If you have a site there already, put just
# the handle part in it.
{} {{
	handle {DISCOVERY} {{
		{}
	}}
}}
",
            a.domain,
            pass(&harmony).replace("\n\t", "\n\t\t"),
        );
    }
    s
}

/// The part of nginx that is the same everywhere. `address` is the variable with the address
/// that connects, `to` the target.
fn nginx_pass(a: &Answers, address: &str, to: &str, auth: bool) -> String {
    let forwarded = match a.proxy.hops() {
        1 => address.to_owned(),
        // Pocket ID believes the first entry, so it gets only the right one.
        _ if auth => "$visitor".to_owned(),
        _ => format!("\"$http_x_forwarded_for, {address}\""),
    };
    format!(
        "proxy_pass {to};
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $http_connection;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Forwarded-Host $host;
        # The address itself, without what the visitor sent: that can be made up.
        proxy_set_header X-Forwarded-For {forwarded};
        proxy_set_header X-Real-IP {address};
        proxy_read_timeout 1h;
        proxy_send_timeout 1h;"
    )
}

/// Finds the visitor's address when there is a proxy before this one.
fn nginx_visitor(a: &Answers, address: &str) -> String {
    match a.proxy.hops() {
        1 => String::new(),
        n => format!(
            "    # What the first of your {n} proxies saw.
    set $visitor {address};
    if ($http_x_forwarded_for ~ \"([^, ]+)(?:[, ]+[^, ]+){{{}}} *$\") {{ set $visitor $1; }}
",
            n - 2
        ),
    }
}

fn nginx_closed() -> String {
    format!(
        "    # Before Pocket ID has its administrator, these let anybody become it.
    location ~* ^{} {{ return 404; }}
",
        closed_pattern("/+")
    )
}

fn nginx(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    let shared = a.proxy.shared_network().is_some();
    let server = |name: &str, to: &str, auth: bool| {
        // With a variable nginx also starts when the container is not there, and finds it again
        // when it got another address.
        let (resolver, to) = if shared {
            (
                format!(
                    "    # The name service of docker. With podman: the nameserver in /etc/resolv.conf of the
    # container of nginx.
    resolver 127.0.0.11 valid=10s;
    set $harmony_to {to};
"
                ),
                "http://$harmony_to".to_owned(),
            )
        } else {
            (String::new(), format!("http://{to}"))
        };
        format!(
            "
server {{
    listen 443 ssl;
    server_name {name};
    # Your certificate for this name.
    ssl_certificate /etc/letsencrypt/live/{name}/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/{name}/privkey.pem;
    client_max_body_size 100m;
{resolver}{}{}    location / {{
        {}
    }}
}}
",
            if auth {
                nginx_visitor(a, "$remote_addr")
            } else {
                String::new()
            },
            if auth { nginx_closed() } else { String::new() },
            nginx_pass(a, "$remote_addr", &to, auth),
        )
    };
    format!(
        "
# Put this next to your other sites, for example as /etc/nginx/conf.d/harmony.conf.
server {{
    listen 80;
    server_name {0} {1};
    return 301 https://$host$request_uri;
}}
{2}{3}",
        a.web_host(),
        a.auth_host(),
        server(a.web_host(), &harmony, false),
        server(&a.auth_host(), &pocket_id, true),
    )
}

/// Through the web name, so that it works on whatever machine the domain's site is.
fn nginx_domain(a: &Answers) -> String {
    format!(
        "
# Put this in the server {{ }} of {}: it shows where the Harmony server is.
location = {DISCOVERY} {{
    proxy_pass https://{1};
    proxy_ssl_server_name on;
    proxy_set_header Host {1};
}}
",
        a.domain,
        a.web_host()
    )
}

/// For the Advanced field. A `location /` there replaces the one of Nginx Proxy Manager, and
/// $server and $port are what its form says.
fn npm(a: &Answers, auth: bool) -> String {
    // $remote_addr is no good: Nginx Proxy Manager believes an X-Real-IP from private addresses.
    let address = "$realip_remote_addr";
    let name = if auth {
        a.auth_host()
    } else {
        a.web_host().to_owned()
    };
    format!(
        "
# Nginx Proxy Manager: paste this into the custom nginx configuration of {name}.
    client_max_body_size 100m;
{}{}    location / {{
        {}
    }}
",
        if auth {
            nginx_visitor(a, address)
        } else {
            String::new()
        },
        if auth { nginx_closed() } else { String::new() },
        nginx_pass(a, address, "$forward_scheme://$server:$port", auth),
    )
}

fn npm_domain(a: &Answers) -> String {
    nginx_domain(a).replace(
        "Put this in the server { }",
        "Nginx Proxy Manager: paste this into the custom nginx configuration",
    )
}

/// The rule that leaves out the closed paths, and with them the whole router.
fn traefik(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    let project = &a.project;
    let tls = match &a.proxy.traefik_cert_resolver {
        Some(r) => format!("      tls:\n        certResolver: \"{r}\"\n"),
        None => "      tls: {}\n".to_owned(),
    };
    let mut rule = format!("Host(`{}`)", a.web_host());
    if a.has_web_host() {
        let _ = write!(rule, " || (Host(`{}`) && Path(`{DISCOVERY}`))", a.domain);
    }
    format!(
        "
# For Traefik's file provider: put it in the folder that providers.file.directory names.
http:
  routers:
    {project}-server:
      rule: \"{rule}\"
      entryPoints: [\"{entry}\"]
      service: {project}-server
{tls}    {project}-pocket-id:
      # Before Pocket ID has its administrator, the paths left out let anybody become it.
      rule: \"Host(`{}`) && !PathRegexp(`(?i){}`)\"
      entryPoints: [\"{entry}\"]
      service: {project}-pocket-id
{tls}  services:
    {project}-server:
      loadBalancer:
        servers:
          - url: \"http://{harmony}\"
    {project}-pocket-id:
      loadBalancer:
        servers:
          - url: \"http://{pocket_id}\"
",
        a.auth_host(),
        closed_pattern("(/|%2f)+"),
        entry = entrypoint(a),
    )
}

fn haproxy(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    let (web, auth) = match a.proxy.hops() {
        1 => ("%[src]".to_owned(), "%[src]".to_owned()),
        n => (
            "%[req.fhdr(x-forwarded-for)],%[src]".to_owned(),
            format!("%[req.hdr(x-forwarded-for,-{})]", n - 1),
        ),
    };
    let backend = |name: &str, to: &str, forwarded: &str, closed: &str| {
        format!(
            "
backend harmony_{name}
    timeout connect 5s
    timeout server 120s
    timeout tunnel 1h
{closed}    http-request set-header X-Forwarded-Proto https
    # Replaces what a visitor made up.
    http-request set-header X-Forwarded-For {forwarded}
    server harmony {to}
"
        )
    };
    let closed = format!(
        "    # Before Pocket ID has its administrator, these let anybody become it.
    http-request return status 404 if {{ path,url_dec -m reg -i {} }}
",
        closed_pattern("/+")
    );
    let domain = if a.has_web_host() {
        format!(
            "    # The domain itself shows where the server is.
    use_backend harmony_web if {{ req.hdr(host),field(1,:) -i {} }} {{ path {DISCOVERY} }}
",
            a.domain
        )
    } else {
        String::new()
    };
    format!(
        "
# Add this to haproxy.cfg. If you have a frontend for HTTPS already, put only the lines with
# use_backend in it, and leave this one out.
frontend harmony_https
    mode http
    bind :80
    # A folder with one file per name: the certificate, then its key.
    bind :443 ssl crt /etc/haproxy/certs/ alpn h2,http/1.1
    timeout client 120s
    http-request redirect scheme https code 301 unless {{ ssl_fc }}
    use_backend harmony_web if {{ req.hdr(host),field(1,:) -i {} }}
    use_backend harmony_auth if {{ req.hdr(host),field(1,:) -i {} }}
{domain}{}{}",
        a.web_host(),
        a.auth_host(),
        backend("web", &harmony, &web, "    mode http\n"),
        backend(
            "auth",
            &pocket_id,
            &auth,
            &format!("    mode http\n{closed}")
        ),
    )
}

fn cloudflared(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    let auth = a.auth_host();
    let domain = if a.has_web_host() {
        format!(
            "  - hostname: {}
    path: ^{DISCOVERY}$
    service: http://{harmony}
",
            a.domain
        )
    } else {
        String::new()
    };
    format!(
        "
# For a tunnel with a configuration file: put these rules in its config.yml, in this order,
# before your last rule. For a tunnel made on the web page see steps.txt.
ingress:
  # Before Pocket ID has its administrator, these let anybody become it.
  - hostname: {auth}
    path: (?i){}
    service: http_status:404
  - hostname: {auth}
    service: http://{pocket_id}
  - hostname: {}
    service: http://{harmony}
{domain}  - service: http_status:404
",
        closed_pattern("/+"),
        a.web_host(),
    )
}

/// What to do with the proxy, in order.
pub fn steps(a: &Answers) -> String {
    let (harmony, pocket_id) = upstreams(a);
    let (web, auth) = (a.web_host(), a.auth_host());
    let closed = POCKET_ID_CLOSED.join(", ");
    let mut steps: Vec<String> = Vec::new();
    if let Some(network) = a.proxy.shared_network() {
        steps.push(format!(
            "Your proxy's container must be on the network {network}. If it is not:\n\
             docker network connect {network} <container of the proxy>\n\
             (and add the network to its compose file, or it is gone after an update)."
        ));
    }
    let certificates = "Both names need a certificate in the proxy.";
    let test = |command: &str| format!("Check the configuration and load it: {command}");
    match a.proxy.software {
        Some(Software::NginxProxyManager) => npm_steps(a, &harmony, &pocket_id, &mut steps),
        Some(Software::Caddy) => steps.extend([
            "Copy the text of proxy/Caddyfile into your Caddyfile. Caddy gets the certificates \
             itself."
                .into(),
            test("caddy validate, then caddy reload"),
        ]),
        Some(Software::Nginx) => {
            steps.push(
                "Copy proxy/nginx.conf to your sites, for example /etc/nginx/conf.d/harmony.conf, \
                 and set the paths of the certificates in it."
                    .into(),
            );
            if a.has_web_host() {
                steps.push(format!(
                    "Put the text of proxy/nginx-domain.conf in the site of {}.",
                    a.domain
                ));
            }
            steps.push(test("nginx -t, then nginx -s reload"));
        }
        Some(Software::Traefik) => {
            steps.push(if a.proxy.shared_network().is_some() {
                "Traefik reads the labels in compose.yaml by itself, if its docker provider is on."
                    .into()
            } else {
                "Copy proxy/traefik.yml into the folder of Traefik's file provider.".into()
            });
            steps.push(format!(
                "The labels or the file use the entry point \"{}\"{}. To change that: \
                 --traefik-entrypoint and --traefik-cert-resolver.",
                entrypoint(a),
                match &a.proxy.traefik_cert_resolver {
                    Some(r) => format!(" and the certificate resolver \"{r}\""),
                    None => " and no certificate resolver, so Traefik must have certificates for \
                             both names already"
                        .into(),
                }
            ));
            steps.push(format!(
                "Traefik 3 stops an upload after 60 seconds. For slow connections give it more \
                 time: --entrypoints.{}.transport.respondingtimeouts.readtimeout=600s",
                entrypoint(a)
            ));
        }
        Some(Software::Haproxy) => steps.extend([
            "Copy the text of proxy/haproxy.cfg into your haproxy.cfg. If you have a frontend for \
             HTTPS already, move only the use_backend lines into it."
                .into(),
            certificates.into(),
            test("haproxy -c -f /etc/haproxy/haproxy.cfg, then reload it"),
        ]),
        Some(Software::Cloudflared) => steps.extend([
            "A tunnel with a configuration file: put the rules of proxy/cloudflared.yml in it, in \
             that order, and start cloudflared again."
                .into(),
            format!(
                "A tunnel made on Cloudflare's web page: add these public hostnames, in this \
                 order (the first must stay above the second):\n\
                 {auth}, path (?i){}: type HTTP_STATUS, 404\n\
                 {auth}, no path: type HTTP, {pocket_id}\n\
                 {web}, no path: type HTTP, {harmony}",
                closed_pattern("/+")
            ),
            "Cloudflare refuses uploads above 100 MB on most plans, and it sometimes ends open \
             connections. Harmony connects again by itself."
                .into(),
        ]),
        Some(Software::Pangolin) => steps.extend([
            format!(
                "Make two resources of the type HTTPS in Pangolin:\n\
                 {web} to http://{harmony}\n\
                 {auth} to http://{pocket_id}"
            ),
            "Switch Pangolin's own sign-in off for both: Harmony's programs cannot pass it.".into(),
            format!(
                "Give {auth} rules that block these paths, above all others: {closed}\n\
                 Before Pocket ID has its administrator, they let anybody become it."
            ),
        ]),
        Some(Software::Other) | None => steps.extend([
            format!(
                "Send these names, over HTTPS outside and plain HTTP inside:\n\
                 {web} to http://{harmony}\n\
                 {auth} to http://{pocket_id}"
            ),
            format!(
                "On {auth} answer these paths with 404 (a * is anything, in upper or lower case): \
                 {closed}\n\
                 Before Pocket ID has its administrator, they let anybody become it."
            ),
            "Set X-Forwarded-For to the address that connects. Do not add to what the visitor \
             sent: then anybody can pretend to be somebody else."
                .into(),
            "Keep the Host header, allow WebSocket, allow uploads of 100 MB, and let a silent \
             connection live for more than a minute."
                .into(),
        ]),
    }
    let has_file = matches!(
        a.proxy.software,
        Some(Software::Nginx | Software::NginxProxyManager)
    );
    if a.has_web_host() && !has_file {
        steps.push(format!(
            "https://{}{DISCOVERY} has to show what https://{web}{DISCOVERY} shows. If another \
             machine has that site, pass on this one path from there.",
            a.domain
        ));
    }
    match a.proxy.hops() {
        1 => {}
        n => steps.push(format!(
            "A request passes {n} proxies. The last one must take connections only from the one \
             before it, or anybody can pretend to be somebody else.{}",
            match a.proxy.software {
                Some(Software::Traefik) => format!(
                    " Traefik must trust it: --entrypoints.{}.forwardedheaders.trustedips=<its \
                     address>.{POCKET_ID_FIRST}",
                    entrypoint(a)
                ),
                Some(Software::Caddy) => POCKET_ID_FIRST.to_owned(),
                _ => String::new(),
            }
        )),
    }
    let mut s = String::new();
    for (i, step) in steps.iter().enumerate() {
        let _ = writeln!(s, "{}. {}", i + 1, step.replace('\n', "\n   "));
    }
    s
}

fn npm_steps(a: &Answers, harmony: &str, pocket_id: &str, steps: &mut Vec<String>) {
    if a.proxy.kind == Kind::Host {
        steps.push(
            "127.0.0.1 only works when Nginx Proxy Manager runs with network_mode: host. \
             Otherwise choose --proxy container."
                .into(),
        );
    }
    steps.push("Open its web page and choose Hosts, Proxy Hosts, Add Proxy Host.".into());
    let mut host = |name: &str, to: &str, file: &str| {
        // An address may have colons of its own.
        let (to, port) = to.rsplit_once(':').unwrap_or((to, "80"));
        steps.push(format!(
            "For {name}:\n\
             Details: Domain Names {name}; Scheme http; Forward Hostname / IP {to}; Forward Port \
             {port}. Switch Websockets Support on, and leave Cache Assets and Block Common \
             Exploits off.\n\
             SSL: choose a certificate for {name} or request a new one. Switch Force SSL and \
             HTTP/2 Support on.\n\
             Advanced (the gear in newer versions): paste the text of {file}.\n\
             Save."
        ));
    };
    host(a.web_host(), harmony, "proxy/npm-chat.conf");
    host(&a.auth_host(), pocket_id, "proxy/npm-auth.conf");
    steps.push(format!(
        "Do not leave out the Advanced part of {}: before Pocket ID has its administrator, it \
         keeps closed what lets anybody become it.",
        a.auth_host()
    ));
    if a.has_web_host() {
        steps.push(format!(
            "Paste the text of proxy/npm-domain.conf into the Advanced part of {}, or do the same \
             on the machine that has that site.",
            a.domain
        ));
    }
}
