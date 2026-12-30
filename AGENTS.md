<!--
SPDX-FileCopyrightText: 2026 Harmony contributors
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Installing Harmony for somebody

For AI agents that are asked to install Harmony. If you work on the code of this repository instead, read
[Development](README.md#development); the rest here does not concern you.

The user says **where**: this machine, one you reach over SSH, or a rented server. Everything below runs on that
machine. `harmony-deploy` does the work; do not write compose files or start the containers yourself.
[README.md](README.md) has the details: read the section named in each step when you need it.

## Rules

- **Ask before you change the machine.** Show the plan of step 4 and wait for a yes. Before that, only look.
- **Changes outside the stack's folder need a yes of their own:** installing Docker, firewall rules, DNS records, the
  user's proxy, port forwarding. Do not stop or change what else runs there.
- **Never guess the domain, the username or the public address.** The domain and the username cannot be changed after
  the first start: the domain is in everybody's address, and passkeys are bound to it.
- **Secrets stay on the machine.** Do not print `.env`, a backup, an API token or a password, and do not ask for one in
  the chat: let the user put it in a file that only they can read, and pass the file.
- **The administrator's link is for the user alone.** Whoever opens it first owns the server. Give it to them, do not open
  it, and send it nowhere else.
- **An existing server is not yours to replace.** If the folder has a `harmony-deploy.toml`, run `doctor` and ask what
  they want. Do not run `reset`, `restore`, `recover` or `init --change-domain`, and delete nothing in the folder,
  unless they ask for exactly that.
- When something fails, say what failed. Do not work around a check that refuses.

## 1. Look at the machine

It needs Linux and `docker compose` (v2) or `podman compose`. Find out, without changing anything:

```sh
uname -sm; id -u
docker compose version || podman compose version
docker ps || podman ps                      # may you use it, and what runs already
ss -tulpn                                   # who has ports 80, 443, 3478, 5349 and 7882
ls /opt/harmony /opt/stacks/harmony         # is there a server already
df -h /opt
curl -4 https://icanhazip.com               # the public address
ip -4 addr                                  # does this machine have it, or is there a router in front
```

- Neither Docker nor Podman: tell the user and offer to install one.
- Rootless podman: see [Good to know](README.md#good-to-know) first. It cannot use ports below 1024 as it is, and
  everybody seems to have the same address.

## 2. Ask the user

Ask everything at once, with what you found as the suggestion:

1. **Domain.** The part after `@` in everybody's address: `chat.example.org` gives `kim@chat.example.org`.
2. **Username** of the administrator, the part before `@`, and the **display name**.
3. **Email address** of the administrator.
4. **What has ports 80 and 443?** Only when something does, or when the traffic comes through another machine or a tunnel.
5. **May the machine's public address be known?** Voice needs it and open ports. Without that: `--voice off`.

| What receives the web traffic | Flags |
|---|---|
| Nothing yet | none: the bundled Caddy gets the certificates |
| A proxy installed on this machine | `--proxy host --proxy-software nginx` |
| A proxy in a container here | `--proxy container --proxy-network <its network> --proxy-software traefik` |
| A proxy on another machine | `--proxy remote --listen <this machine> --trusted-proxies <the proxy>` and `--proxy-software` |
| A tunnel | `--proxy tunnel --proxy-software cloudflared` |

Read [The proxy](README.md#the-proxy) for the kind you use. **With `remote`, a firewall has to keep everybody but the
proxy out before the first start**, or a stranger can become the administrator. Pass `--firewall-ready` only when you
have seen that the rules are in place.

## 3. Get harmony-deploy

One static program for Linux. Download it and compare the checksum:

```sh
arch=$(uname -m)       # x86_64 or aarch64
base=https://github.com/harmony-federated-chat/harmony-deploy/releases/latest/download
curl -fLO "$base/harmony-deploy-$arch" && curl -fLO "$base/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
chmod +x "harmony-deploy-$arch" && "./harmony-deploy-$arch" --version
```

Put it in `/usr/local/bin/harmony-deploy` if the user agrees; upgrades and backups need it later.

If there is no download for this kind of processor, build it in a container, with `docker` or `podman`:

```sh
git clone https://github.com/harmony-federated-chat/harmony-deploy.git
cd harmony-deploy
docker build --target build -t harmony-deploy-build .
id=$(docker create harmony-deploy-build)
docker cp "$id":/harmony-deploy ./harmony-deploy-bin
docker rm "$id"
```

## 4. Show the plan

`--dry-run` writes nothing:

```sh
harmony-deploy init --non-interactive --dry-run \
  --domain chat.example.org --admin-email kim@example.org \
  --admin-username kim --admin-display-name "Kim Larsen" \
  --public-ips 203.0.113.10
```

`--public-ips` also takes a name that follows the address (dynamic DNS): better on most home connections, where the
address changes. Add the flags for the proxy. `--dir` chooses another folder, and `harmony-deploy init --help` lists the rest. Tell the
user in a few lines: the folder, the domain and the administrator's address, the DNS records, the ports to open, and
what they have to do themselves. Wait for a yes.

## 5. DNS and ports

The names have to lead to the machine **before** the start, or there are no certificates. Usually these are the domain,
`auth.<domain>` and `turn.<domain>`, as the plan says. Only A records, no AAAA.

- At Cloudflare `harmony-deploy dns` can make them, once step 6 has written the files. It needs an API token for the one
  zone (Zone:Read and DNS:Edit) in a file: `--token-file`. See
  [DNS records at Cloudflare](README.md#dns-records-at-cloudflare).
- Elsewhere the user makes them.
- [Ports](README.md#ports) lists what to open in the firewall, at the provider, and in the router.

Check with `getent ahostsv4 chat.example.org` for each name.

## 6. Install

Write the files: the command of step 4 with `--yes` in the place of `--dry-run`. Then finish step 5 and what
`proxy/steps.txt` in the folder says, if it is there. Start it with the same command and `--up`.

This waits until the server is up and prints the administrator's link. If the link is lost, make a new one from the
stack's folder: `docker compose exec pocket-id /app/pocket-id one-time-access-token <username>`.

## 7. Check

```sh
harmony-deploy doctor --json --dir <folder>
```

Exit code 0 means no problems, 1 means problems, 2 that it could not look. Fix the first problem first and run it again.
`not checked` is not a fault: tell the user how to check it, for example from a phone on mobile data. Without a proxy
in between, `https://chat.example.org/readyz` has to answer.

## 8. Hand over

Tell the user, briefly:

- the administrator's link, that it works once, and that they add a passkey when they open it;
- the web address, and their own address (`kim@chat.example.org`);
- the folder, and that `.env` in it holds secrets they must not lose;
- what is not checked or not done, voice above all;
- that nothing makes backups yet. Offer the nightly [backup](README.md#backup), with a copy on another machine;
- how to [upgrade](README.md#upgrade): `harmony-deploy upgrade`.
