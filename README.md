<!--
SPDX-FileCopyrightText: 2026 Harmony contributors
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# harmony-deploy

Sets up a Harmony server on your own machine: the server with its web client, sign-in
([Pocket ID](https://pocket-id.org)), PostgreSQL, HTTPS (Caddy) and voice (coturn). It writes plain compose files
into a folder that you own. It needs no Docker socket, and you can stop using it at any time.
Part of [harmony-federated-chat](https://github.com/harmony-federated-chat).

> **Early.** Setting up works. Upgrades, backups, a check of your DNS and firewall, and running behind a reverse
> proxy you already have are not built yet.

## Set up a server

You need a Linux machine with `docker compose` or `podman compose`, a domain, and the [ports](#ports) below.

```sh
harmony-deploy init --domain example.org --admin-email you@example.org --public-ips 203.0.113.10
```

It shows what it will write into `/opt/stacks/harmony` and asks. Then it lists the DNS records to make, the ports to
open and the command to start. Add `--up` to start right away. The first time, this gives the link that makes you the
administrator:

```sh
docker compose logs harmony | grep "ADMIN SETUP"
```

`--public-ips` is where the internet reaches your machine (`curl -4 https://icanhazip.com`). When it changes, run
`init` again with the new one.

- Every answer can also be a `HARMONY_DEPLOY_*` variable or a line in a file: `init --answers answers.toml`, see
  [`examples/answers.toml`](examples/answers.toml). Flags win over variables, variables over the file.
  `harmony-deploy init --help` lists them all.
- `--dry-run` shows everything and writes nothing. `--yes` does not ask. `--non-interactive` stops instead of asking.
- `--storage volumes` uses named volumes instead of `data/`.
- `--voice direct` leaves the TURN server out, `--voice off` all of voice.

## Files

| In `/opt/stacks/harmony` | |
|---|---|
| `compose.yaml` | The stack. |
| `.env` | Settings and **secrets** (mode 0600). Keep a backup: without it the data cannot be opened. |
| `harmony-deploy.toml` | Your answers, without secrets. Change them here and run `init` again. |
| `config/` | Configuration of Caddy and coturn. |
| `data/` | `postgres`, `harmony` (the server's key), `pocket-id`, `caddy` (certificates), `coturn`. |
| `compose.override.yaml` | Yours, for additions such as more Harmony settings. Never touched. |

You can run `init` as often as you like. Secrets are made once and kept. Files you edited are left alone: when there is
a new version of one, it goes to `<file>.new` and you see the difference. Nothing is ever deleted.

Another domain is refused, because it breaks everybody's address and passkeys.

## Ports

Open these in the firewall, and forward them if there is a router in front.

| Port | For | Answer |
|---|---|---|
| 80/tcp | Certificates, redirect to HTTPS | `proxy.http_port` |
| 443/tcp, 443/udp | Web client, API and sign-in (UDP: HTTP/3, optional) | `proxy.https_port` |
| 7882/udp, 7882/tcp | Voice and video | `voice.sfu_port` |
| 3478/udp, 3478/tcp | TURN, for people behind strict firewalls | `voice.turn_port` |
| 5349/tcp | TURN over TLS | `voice.turns_port` |

DNS: `example.org`, `auth.example.org` and `turn.example.org`, all to this machine. The TURN server needs no port
range: it relays only to the media server, inside the compose network (`voice.subnet`, 10.213.77.0/24).

## Good to know

- **Dockge** finds the stack when the folder is in its stacks folder. **Portainer**'s web editor runs the file from
  another place: set `STACK_DIR` to the full path of the folder in the environment.
- **Podman**: after a change, run `podman compose down` and then `podman compose up -d` (`init --up` does that).
  podman-compose cannot always replace the containers of a running stack. Your data stays.
- **Rootless podman** may not use ports below 1024: `sudo sysctl net.ipv4.ip_unprivileged_port_start=80`, and put it in
  `/etc/sysctl.d/` to keep it. The files in `data/` belong to the containers' users; `podman unshare` lets you reach them.
- The server image is `ghcr.io/harmony-federated-chat/harmony-server:main` until there are releases (`--image`). While
  it is private, log in first: `docker login ghcr.io`.
- Sign-in codes by email need a mail server: sign in on `https://auth.example.org` as the administrator and fill in
  Application Configuration, Email.
- As a container: `podman run --rm -it -v /opt/stacks/harmony:/out:z <image> init ...` with an image from `make image`.

## Development

Only podman is needed; the toolchain is in the `Containerfile`.

```sh
make check          # tests, clippy, formatting
make build          # the static binary: dist/harmony-deploy
make config-check   # docker compose accepts every kind of stack
HARMONY_IMAGE=localhost/harmony-server:dev make smoke   # a real stack on spare ports, removed again
```

`src/lib.rs` is the engine (answers, plan, apply) without any input or output; `src/main.rs` is the command line.

Licence: AGPL-3.0-or-later; see `LICENSES/`.
