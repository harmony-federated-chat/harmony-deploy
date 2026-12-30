<!--
SPDX-FileCopyrightText: 2026 Harmony contributors
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# harmony-deploy

Sets up a Harmony server on your own machine: the server with its web client, sign-in
([Pocket ID](https://pocket-id.org)), PostgreSQL, HTTPS (Caddy, or the proxy you have) and voice (coturn). It writes plain compose files
into a folder that you own. It needs no Docker socket, and you can stop using it at any time.
Part of [harmony-federated-chat](https://github.com/harmony-federated-chat).

> **Early.** Setting up works. `harmony-deploy doctor` checks your DNS and, as far as this machine can see it, your
> firewall.

## Set up a server

**With an AI agent** (Claude Code, Codex, opencode and the like): ask it to follow [`AGENTS.md`](AGENTS.md). It looks at the
machine, asks you a few questions, shows its plan and installs after your yes. For example:

```text
Install Harmony on my server (ssh kim@203.0.113.10) with the domain chat.example.org.
Follow https://raw.githubusercontent.com/harmony-federated-chat/harmony-deploy/main/AGENTS.md
```

**By hand:**

You need a Linux machine with `docker compose` or `podman compose`, a domain, and the [ports](#ports) below.
Download the program (or [build it](#development): `make build`), and start it:

```sh
curl -fL -o harmony-deploy "https://github.com/harmony-federated-chat/harmony-deploy/releases/latest/download/harmony-deploy-$(uname -m)"
chmod +x harmony-deploy && sudo mv harmony-deploy /usr/local/bin/
harmony-deploy
```

This starts a [wizard](#the-wizard) that asks at most a few questions, writes the files, starts the server and gives
you the link that makes you its administrator. Everything below is the same without the wizard:

```sh
harmony-deploy init --domain example.org --admin-email you@example.org --public-ips 203.0.113.10
```

This is with the bundled Caddy; see [below](#the-proxy) for a reverse proxy you already have. It shows what it will
write into `/opt/harmony` (`/opt/stacks/harmony` if you have `/opt/stacks`; `--dir` for another) and asks. Then it lists the DNS records to make, the ports to
open and the command to start. Add `--up` to start right away. The first time, this gives the link that makes you the
administrator:

```sh
docker compose logs harmony | grep "ADMIN SETUP"
```

The link is shown once. A new one, from the stack's folder:

```sh
docker compose exec pocket-id /app/pocket-id one-time-access-token <username or email>
```

**The administrator's name.** `--admin-username` is the first part of their address (`kim` gives `kim@example.org`; 1 to
32 letters, digits, `.`, `_`, `-`, with a letter or digit first and last). Without it, it is made from the email.
**The address cannot be changed** after the first sign-in: Pocket ID only changes the name you sign in with.
`--admin-display-name` is what others see (without `"`, `\` or `$`); change it later in Pocket ID: Administration, Users.

`init --up` and the wizard wait for the server to say which name it made. If it made none (the name is taken, say), they
say why, end with an error, and another name can be given. A server image from before this does not say it: the username
is then seen in Pocket ID, and the email address stands for it in the command above. `doctor` checks it too.

`--public-ips` is where the internet reaches your machine (`curl -4 https://icanhazip.com`).

**If that address changes**, as it does on most home connections, give a name that follows it (dynamic DNS):
`--public-ips home.example.net`. The server looks it up again and again. This needs a server image from after
2026-12-26; an older one does not start with a name. In Cloudflare that name must be "DNS only".

- Every answer can also be a `HARMONY_DEPLOY_*` variable or a line in a file: `init --answers answers.toml`, see
  [`examples/answers.toml`](examples/answers.toml). Flags win over variables, variables over the file.
  `harmony-deploy init --help` lists them all.
- `--dry-run` shows everything and writes nothing. `--yes` does not ask. `--non-interactive` stops instead of asking.
- `--storage volumes` uses named volumes instead of `data/`.
- The compose project is named after the folder (`--project`). A second server on the same machine needs another folder,
  other ports and another `voice.subnet`.
- `--voice direct` leaves the TURN server out, `--voice off` all of voice.

## The wizard

It asks for the folder, the domain, your email address, a username, a display name and what has ports 80 and 443 today. It looks at the machine
first (docker or podman, known proxies, the address, who runs your domain's DNS), so the likely answer is chosen already.
When the public address is needed for voice and this machine does not have it itself (it is behind a router), it asks a
DNS server of OpenDNS for it, without telling your domain. Then one page shows everything, and every line can be
changed; "More settings" has the rest. You see the files before they are written. Its screens are in
[`docs/wizard/`](docs/wizard).

- **Fill in answers beforehand:** all flags and `HARMONY_DEPLOY_*` variables of `init` work here too, for example
  `harmony-deploy --domain chat.example.org --proxy host`. They are marked, and can still be changed.
- **It remembers.** Leave with Ctrl-C and go on later. Answers that are not written yet are in
  `~/.local/state/harmony-deploy/wizard.toml`, without secrets. For a server that is there it starts with its answers; changes
  that you have not applied are marked, and can be forgotten. When the files are newer than the changes, the files count.
- **When the connection is lost** it ends too. A reset or start that has begun comes to a safe point first, and the next
  time the wizard tells how it ended.
- **To copy:** everything to do elsewhere (DNS, ports, proxy, firewall) is also in `next-steps.txt` in the stack's
  folder, and the administrator's link stays in the terminal when you finish.
- It needs a terminal of at least 40 x 12, also over SSH. `NO_COLOR=1` turns colours off. In scripts, use `init`.

**What can change later.** Most settings can, some with a consequence that the wizard says first. Once the server has
been started, the domain, the name for sign-in, the administrator's names (once the account is there), the storage and
the name of the stack are fixed. Before the first start everything can change.

### Full reset

```sh
harmony-deploy reset
```

It ends the server and makes room for a new, empty one, for example with another domain. It says what is lost, makes a
[backup](#backup) (`--no-backup` leaves it out; without a running server there can be none) and wants the domain typed
(`--confirm <domain>` in a script). Nothing is deleted: everything but `backups/` and what was put aside earlier goes to
`before-reset-<date>/` in the folder, with `HOW-TO-GO-BACK.txt`. It waits while a restore or an upgrade is
[cut off](#when-it-was-cut-off). If it is cut off while it moves the files (a power cut), `reset-not-finished.txt` in the folder says
how to put them back. Named volumes stay as they are, and the new stack gets another name.

## DNS records at Cloudflare

`harmony-deploy dns --dir <folder>` makes the records that `init` lists, and the wizard offers it when your DNS
is at Cloudflare. It asks where the web names lead (an address, or a name such as that of a proxy elsewhere;
it becomes public) and for an API token with Zone:Read and DNS:Edit for the one zone. The global API key is not
taken. It shows what it would do and writes after a yes.

- Its records have the comment `harmony-deploy`. A record that somebody else made for one of the names is only
  changed, replaced or deleted after a question of its own; `--yes` does not cover it. Other names are not
  touched, also not your own dynamic name: it only says what to do there.
- New records are "DNS only". A TURN record that is proxied is fixed: Cloudflare's proxy carries no UDP.
- The token is kept only if you say so, in `cloudflare-token` in the folder, readable by you alone.
- In scripts: `--target`, `--yes`, and the token in `HARMONY_DEPLOY_CLOUDFLARE_TOKEN` or `--token-file`.

## The proxy

`--proxy` says what receives the web traffic. With every kind but `caddy`, add `--proxy-software` with the program:
`caddy`, `nginx`, `nginx-proxy-manager`, `traefik`, `haproxy` or `other`. What that program needs goes into the folder
`proxy/`, with the steps in `proxy/steps.txt`; `init` prints them too. harmony-deploy never changes your proxy itself.

The snippets do four things. If you write your own, do the same:

- Two names: `chat.example.org` to Harmony (8080) and `auth.chat.example.org` to Pocket ID (1411), over HTTPS, with the
  `Host` header kept.
- WebSocket, uploads of 100 MB, and silent connections that may last longer than a minute.
- `X-Forwarded-For` holds the address that connects, and nothing the visitor sent. Otherwise anybody can pretend to be
  somebody else.
- On the sign-in name, `/setup*`, `/signup/setup*` and `/api/signup/setup*` answer 404. As long as Pocket ID has no
  administrator, they make anybody one.

### The bundled Caddy: `--proxy caddy`

The default. It takes ports 80 and 443 (`--http-port`, `--https-port`) and gets the certificates itself, also the TURN
server's.

### A proxy installed on this machine: `--proxy host`

```sh
harmony-deploy init --domain chat.example.org --admin-email you@example.org --public-ips 203.0.113.10 \
  --proxy host --proxy-software nginx
```

Harmony and Pocket ID listen on `127.0.0.1` only, on ports 8080 and 1411 (`--harmony-port`, `--pocket-id-port`).

### A proxy in a container on this machine: `--proxy container`

```sh
harmony-deploy init ... --proxy container --proxy-network proxy --proxy-software nginx-proxy-manager
```

`--proxy-network` is the network your proxy's container is on; it has to exist. Harmony and Pocket ID join it, and no
web port is published. The database stays out of it. So that the names there are nobody else's, the two services are
called after the project: `harmony-server` and `harmony-pocket-id` for a project called `harmony` (also in
`docker compose logs`). Everything else on that network can reach them past the proxy, so share it only with
containers you trust.

**Nginx Proxy Manager:** `harmony-deploy proxy --dir <folder>` sets it up through its API, and the wizard offers
that at the end. It asks for its address (such as `192.168.1.2:81`), your email and password, shows what it would
make, change or leave alone, and writes only after a yes. It makes the two proxy hosts, the redirection host of
the domain (when the web client has another name), their Advanced texts and SSL settings, and uses a certificate
that is there or asks it for one from Let's Encrypt. Hosts that are not ours are left alone, nothing is deleted,
and the sign-in is not saved. The account has to be an administrator, or see All Items and manage proxy hosts,
redirection hosts and certificates. Run it again after a change: it says when there is nothing to change.
Without questions: `HARMONY_DEPLOY_NPM_URL`, `HARMONY_DEPLOY_NPM_EMAIL`, `HARMONY_DEPLOY_NPM_PASSWORD` (or
`--npm-password-file`) and `--yes`, which accepts the terms of Let's Encrypt for new certificates. An account with
a second factor needs a terminal. HTTP goes without a warning only to private addresses (`--allow-plain-http`).

By hand: make a proxy host for each of the two names, as the steps say, and paste the files
`proxy/npm-chat.conf` and `proxy/npm-auth.conf` into their Advanced parts.

**Traefik** (version 3) needs no file: it reads labels in `compose.yaml`. `--traefik-entrypoint` (default `websecure`) and
`--traefik-cert-resolver` fit them to yours.

### A proxy on another machine: `--proxy remote`

```sh
harmony-deploy init ... --proxy remote --proxy-software haproxy --listen 10.8.0.5 --trusted-proxies 10.8.0.1
```

`--listen` is the address of this machine in your own network or VPN, and `--trusted-proxies` the address your proxy
connects from, both IPv4. All addresses (`0.0.0.0`) are refused without `--listen-on-all`. The traffic between the two is not
encrypted, so use a VPN such as WireGuard when the proxy is elsewhere, for example on a rented server.

Harmony cannot tell your proxy from another machine, so **a firewall must, before the server starts**: at the first
start anybody who reaches the ports can become the administrator. `init` prints the rules. Docker goes past ufw and
firewalld, so there the rules are for its `DOCKER-USER` chain, and you have to load them again after a restart. `--up`
asks whether they are in place, or wants `--firewall-ready`. An IPv6 address is refused, because docker lets IPv6 past
that chain.
The proxy needs a private address (10.x, 192.168.x, 172.16-31.x, 100.64-127.x): from a public one Harmony does not take
the visitors' addresses, and all people share one limit.

### A tunnel: `--proxy tunnel`

```sh
harmony-deploy init ... --proxy tunnel --proxy-software cloudflared
```

The software is `cloudflared`, `pangolin` or `other`. Add `--proxy-network` when the tunnel's program runs in a
container; otherwise it reaches the services on `127.0.0.1`.

**A tunnel carries only the web, not voice.** Voice goes straight to this machine: its [ports](#ports) have to be open
here, `--public-ips` is this machine's own address (which is then no secret), and the TURN name points to it and not to
the tunnel ("DNS only" in Cloudflare). If you cannot open ports, use `--voice off`. Cloudflare also refuses uploads
above 100 MB on most plans, reads all traffic of the web part, and now and then ends open connections; Harmony
connects again.

### More answers for a proxy

- **Another web name.** `--domain example.org --web-host chat.example.org` gives people addresses at `example.org`
  while the server runs on `chat.example.org`. Then `https://example.org/.well-known/polyproto-core` has to be passed
  on to Harmony. The snippets have that part, and you can put it wherever your site is.
- **More proxies in a row**, for example Cloudflare's in front of Nginx Proxy Manager: `--proxy-hops 2`. The last one
  must then take connections only from the one before it. With Traefik, Pocket ID then also needs to know which address
  is the visitor's; the steps say how.
- **TURN over TLS** needs a certificate. Without the bundled Caddy there is none, and people behind the strictest
  firewalls have no voice. If certbot or your proxy keeps one for the TURN name in files, give them:
  `--turn-certificate /etc/letsencrypt/live/turn.example.org/fullchain.pem --turn-key .../privkey.pem`. A small container
  reads them and hands a copy to the TURN server, also after a renewal. The folder must exist before the server starts.
  That container sees the whole folder of the file, and for certbot's `live/` the folder above it, because of the links
  in there: so it can read the keys of your other sites. It has no network. Nginx Proxy Manager keeps its certificates
  as certbot does, in `live/npm-<number>/` in the folder it has as `/etc/letsencrypt`.
- An answer that would have no effect with the chosen kind is refused.

## Backup

```sh
harmony-deploy backup
```

This makes one file in `backups/` in the stack's folder with everything that brings the server back, also on another
machine: the database with messages and uploads, the server's key, accounts and passkeys, `.env`, your answers and your
own compose and env files. The server keeps running. The file is read back before it gets its name, so a file called
`harmony-backup-<date>.tar` is complete.

**It holds all secrets**: whoever has the file has the server. Only you may read it. Keep a copy on another machine; one
on the same disk does not help when the disk breaks.

- `--to /mnt/backup` puts it in another folder, which has to exist.
- `--keep 14` removes this server's older backups in that folder afterwards, except the newest 14. It removes nothing else.
- Not in it: the certificates (Caddy gets new ones), a proxy of your own, and folders you mounted yourself. The output
  names files in the folder that it leaves out.
- `--keep` never removes the new backup. One with a later date, from a time when the clock was wrong, stays too, and the
  output names it.
- It fails when the server's key, the database or Pocket ID's data are not where they should be.
- Somebody who signs up in the seconds between the copy of the database and that of Pocket ID may be only in the second.
  Harmony makes the account again at the next sign-in.
- It needs docker or podman, as the user the server runs as.

Every night, with cron (`crontab -e`):

```
17 3 * * * /usr/local/bin/harmony-deploy backup --dir /opt/harmony --keep 14 >/opt/harmony/backup.log 2>&1 || cat /opt/harmony/backup.log
```

Or with systemd, `/etc/systemd/system/harmony-backup.service` and `harmony-backup.timer`
(`systemctl enable --now harmony-backup.timer`):

```ini
[Service]
Type=oneshot
ExecStart=/usr/local/bin/harmony-deploy backup --dir /opt/harmony --keep 14
```

```ini
[Timer]
OnCalendar=03:17
Persistent=true

[Install]
WantedBy=timers.target
```

## Restore

```sh
harmony-deploy restore harmony-backup-2026-12-26T03-17-00Z.tar --dir /opt/harmony --up
```

On a new machine this needs only harmony-deploy, docker or podman, and the file. The whole file is checked first. Then
the data is unpacked and Harmony and Pocket ID are started with it once, without a network. Only when that works, it
gets its place. The domain stays the same; the folder may have another name.

On another machine, change the DNS records, and tell voice the new address:
`harmony-deploy init --public-ips <address> --up`. Other ports work the same way.

**Over a server that is there**, it asks you to type the domain (`--replace example.org` does that without a question).
What was there is moved aside, not deleted: `data/*.before-<date>`, or volumes with such names, and the files in
`before-restore-<date>/`. In there, `HOW-TO-GO-BACK.txt` has the commands. The output says how to remove it all.
Restoring needs room for the data next to the old one, with named volumes three times.

With a proxy on another machine, the firewall rules have to be there before the server starts: `restore` shows them and
asks (`--firewall-ready` says yes).

**Only restore a file you trust.** A backup says which programs run, and with which rights.

Try it once before you need it, on another machine or in a virtual one.

## Upgrade

```sh
harmony-deploy upgrade                       # the newest of the tag in use
harmony-deploy upgrade --image ghcr.io/harmony-federated-chat/harmony-server:1.2.0
```

It fetches the new image, shows from what to what, and asks (`--yes` does not). Then it closes the server, makes a
[backup](#backup) and starts the new version closed to everybody, while it makes its changes to the database and
sets up Pocket ID.

- **It comes up:** the server opens again.
- **It does not come up:** the old version is put back with the data from before. Nobody could write in between, so
  nothing is lost. Only when somebody started the server by hand in the meantime, nothing goes back by itself.
- **Something goes wrong while it opens:** people may have written, so nothing goes back by itself. The tool stops and
  says what you can run: `harmony-deploy recover --finish` or `--back`.
- **You want to go back later:** `harmony-deploy restore` with the backup from before the upgrade. The server then has
  nothing that people wrote since; that is moved aside, and the output says where.

Before it closes the server, it looks whether there is room for the backup and for the way back, and fetches all images.

## When it was cut off

A restore or an upgrade goes on when your connection drops, or puts everything back. After a power cut or a kill it can
be halfway. Then the wizard and the next `init`, `backup`, `restore`, `upgrade` or `reset` say so first and name what you can do:

```sh
harmony-deploy recover            # what happened, and what you can do
harmony-deploy recover --finish   # bring it to its end
harmony-deploy recover --back     # what was there before comes back
```

Both can be cut off too, and run again. Until then, `docker compose up` refuses to start a server whose data is not
complete.

- **Run one of them first, and do not start the server by hand.** When it was started in between, people may have written
  something, and going back takes that out of the server.
- `--back` never deletes what people wrote. It is moved aside, and the output says where.
- When a new version does not come up in `recover --finish`, nothing goes back by itself. You choose.
- Run it as the same user as before, with `sudo` only if you used it then.

The note about it is `.harmony-deploy-unfinished` in the stack's folder.

A [full reset](#full-reset) that was cut off is different: `reset-not-finished.txt` in the folder says how to put the
files back by hand. Until that is done, nothing else is done in that folder, and `doctor` says so too.

## Versions

A newer harmony-deploy also brings newer versions of Pocket ID, PostgreSQL, Caddy and coturn; `upgrade` takes them along.
A large database may need more time than 15 minutes: `--timeout 60`.

A tag such as `main` moves, so `init --up` and `upgrade` write down the exact version behind it
(`...:main@sha256:...`), and it changes only with `upgrade`. When an image cannot be fetched because its registry wants a
login, the output has the command.

## When something does not work

```sh
harmony-deploy doctor --dir /opt/stacks/harmony
```

`doctor` checks the folder, the containers, the machine, the DNS records, the web side through
your public names, and voice. It starts at the causes, so deal with the first problem first.
It only looks: nothing is changed, and no secrets are printed.

Each result is `ok`, `note` (worth knowing), `PROBLEM`, or `not checked`. The last one means
that it cannot be told from here, not that something is wrong. From your own network it often
cannot be known whether the internet reaches a port: many routers cannot send a machine back to
itself. Check with a phone on mobile data then: open `https://chat.example.org/readyz` and make
a call. The same goes for a rented server that asks itself: its provider's firewall is not in
between. And after your address at home changed, only your router knows the new one. A faked visitor address cannot be tested without a login, so with your own proxy that
is not checked either.

Run it as the user who runs the stack (with `sudo` if that is root), with the program on the
machine itself, not the container image. For a certificate authority of your own, add
`--ca root.pem`. `--json` prints the results for programs. The exit code is 0 without problems,
1 with problems, and 2 when it could not look at all.

It takes about a minute at most. Log lines are shown without secrets, email addresses and IP
addresses, but read the report before you post it: it has your names and your address.

Who it talks to: your own names, the engine, and, to compare the clock, `registry-1.docker.io`,
from which the engine gets the images anyway (the time in its answer; nothing about your server is
sent).

## Files

| In the stack's folder | |
|---|---|
| `compose.yaml` | The stack. |
| `.env` | Settings and **secrets** (mode 0600). Keep a backup: without it the data cannot be opened. Lines you add yourself are kept, and their values are not shown. |
| `harmony-deploy.toml` | Your answers, without secrets. Change them here and run `init` again. |
| `config/` | Configuration of Caddy and coturn. |
| `proxy/` | For a proxy of your own: snippets, and what to do with them. Copies in your proxy do not follow by themselves. |
| `data/` | `postgres`, `harmony` (the server's key and the uploads), `pocket-id`, `caddy` (certificates), `coturn`. |
| `next-steps.txt` | From the wizard: what to do elsewhere, to copy. |
| `started.txt` | Only with named volumes: the server has been started, so its domain is fixed. |
| `backups/` | What `harmony-deploy backup` made. Holds all secrets. |
| `compose.override.yaml` | Yours, for additions such as more Harmony settings. Never touched. With `--proxy container` the services have other names; `init` tells you what to change in it. |

You can run `init` as often as you like. Secrets are made once and kept. Files you edited are left alone: when there is
a new version of one, it goes to `<file>.new` and you see the difference. Nothing is ever deleted. An edit in `config/`
counts after `docker compose restart caddy` (or `coturn`).

Another domain is refused once the server has been started, because it breaks everybody's address and passkeys.

## Ports

Open these in the firewall, and forward them if there is a router in front.

With a proxy of your own, 80 and 443 are the proxy's, and TURN over TLS is only there with a certificate.

| Port | For | Answer |
|---|---|---|
| 80/tcp | Certificates, redirect to HTTPS | `proxy.http_port` |
| 443/tcp, 443/udp | Web client, API and sign-in (UDP: HTTP/3, optional) | `proxy.https_port` |
| 7882/udp, 7882/tcp | Voice and video | `voice.sfu_port` |
| 3478/udp, 3478/tcp | TURN, for people behind strict firewalls | `voice.turn_port` |
| 5349/tcp | TURN over TLS | `voice.turns_port` |

DNS: `example.org`, `auth.example.org` and `turn.example.org`, all to this machine; with a proxy on another machine or a
tunnel, only the TURN name. The TURN server needs no port
range: it relays only to the media server, inside a compose network of their own (`voice.subnet`, 10.213.77.0/24).

Make only A records. The server has no IPv6 yet: an AAAA record breaks the certificate when it points elsewhere, and
when it points to this machine, docker gives all visitors over IPv6 one address (see the next point).

## Good to know

- **Dockge** finds the stack when the folder is in its stacks folder. **Portainer**'s web editor runs the file from
  another place: set `STACK_DIR` to the full path of the folder in the environment.
- **Visitors' addresses**: Harmony and Pocket ID limit wrong or too many requests per address. With rootless podman, and
  with docker over IPv6, everybody seems to come from one address, so one person can use up the limit for all. Use docker
  or podman as root, without AAAA records, for a server on the open internet.
- **Podman**: after a change, run `podman compose down --remove-orphans` and then `podman compose up -d` (`init --up`
  does that). podman-compose cannot always replace the containers of a running stack. Your data stays.
- **Podman after a reboot**: containers only come back when you switch that on once:
  `systemctl --user enable podman-restart.service` and `loginctl enable-linger`, or as root
  `systemctl enable podman-restart.service`. Try a reboot: older versions of podman only start containers with
  `restart: always`, which you can set in `compose.override.yaml`.
- **Docker** needs a current `docker compose` (v2). To change `voice.subnet` later, run `docker compose down` first.
- **Docker with SELinux switched on** does not label the folders itself:
  `sudo chcon -Rt container_file_t /opt/harmony/data /opt/harmony/config`.
- Harmony and its database do not start when a folder in `data/` is missing, for example because a disk is not mounted.
- **Rootless podman** may not use ports below 1024: `sudo sysctl net.ipv4.ip_unprivileged_port_start=80`, and put it in
  `/etc/sysctl.d/` to keep it. The files in `data/` belong to the containers' users; `podman unshare` lets you reach them.
- The server image is `ghcr.io/harmony-federated-chat/harmony-server:main` until there are releases.
  See [Upgrade](#upgrade) for newer versions.
- Sign-in codes by email need a mail server: sign in on `https://auth.example.org` as the administrator and fill in
  Application Configuration, Email.
- As a container: `podman run --rm -it -v /opt/harmony:/out:z <image> init --project harmony ...` with an image
  from `make image`. The folder has to exist. It writes the files; start the server yourself.

## Development

`make smoke-doctor` starts a real stack and runs `doctor` on it, healthy and with one fault at a
time (`scripts/smoke-doctor.sh`).

Only podman is needed; the toolchain is in the `Containerfile`.

```sh
make check          # tests, clippy, formatting
make build          # the static binary: dist/harmony-deploy
make config-check   # docker compose accepts every kind of stack
HARMONY_IMAGE=localhost/harmony-server:dev make smoke   # a real stack on spare ports, removed again
HARMONY_IMAGE=localhost/harmony-server:dev make smoke-docker   # the same with docker compose, inside podman
HARMONY_IMAGE=localhost/harmony-server:dev make smoke-proxy    # every proxy snippet in its own program, inside podman
```

`src/lib.rs` is the engine (answers, plan, apply) without any input or output; `src/main.rs` is the command line.
`src/settings.rs` lists every setting with its words and whether it can change; `src/wizard.rs` is the wizard's logic and
`src/tui/` its screens. New pictures of them: `WIZARD_SCREENS=/src/docs/wizard cargo test --test wizard` in the toolchain.

Licence: AGPL-3.0-or-later; see `LICENSES/`.
