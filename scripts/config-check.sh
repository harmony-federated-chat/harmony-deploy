#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Docker Compose must accept what harmony-deploy writes, for every kind of stack. Uses the
# docker on this machine, or the docker:cli image with podman. Starts nothing.

set -euo pipefail

cd "$(dirname "$0")/.."
work=$(mktemp -d) n=0
trap 'rm -rf "$work"' EXIT

config() { # folder
    if command -v docker >/dev/null; then
        (cd "$1" && docker compose config "${@:2}")
    else
        podman run --rm --security-opt label=disable -v "$1":/stack:ro -w /stack \
            docker.io/library/docker:cli docker compose config "${@:2}"
    fi
}
files="--turn-certificate /etc/letsencrypt/live/turn.example.org/fullchain.pem --turn-key /etc/letsencrypt/live/turn.example.org/privkey.pem"
for variant in "" "--storage volumes" "--voice direct" "--voice off" "--voice off --storage volumes" \
    "--web-host chat.example.org" \
    "--proxy host --proxy-software nginx" "--proxy host --proxy-software nginx --storage volumes $files" \
    "--proxy container --proxy-network proxy --proxy-software nginx-proxy-manager" \
    "--proxy container --proxy-network proxy --proxy-software traefik --traefik-cert-resolver le --web-host chat.example.org" \
    "--proxy remote --proxy-software haproxy --listen 192.168.1.5 --trusted-proxies 192.168.1.2" \
    "--proxy remote --proxy-software caddy --listen 0.0.0.0 --listen-on-all --trusted-proxies 10.8.0.0/24" \
    "--proxy tunnel --proxy-software cloudflared" "--proxy tunnel --proxy-software pangolin --proxy-network proxy --voice off"; do
    n=$((n + 1))
    dir=$work/stack$n
    # shellcheck disable=SC2086
    dist/harmony-deploy init --dir "$dir" --yes --domain example.org --admin-email a@example.org \
        --public-ips 203.0.113.10 $variant >/dev/null
    config "$dir" --quiet
    echo "ok: docker compose accepts ${variant:-the defaults}"
done
# The Caddyfile with a web name apart from the domain.
"$(command -v docker || command -v podman)" run --rm --security-opt label=disable --env-file "$work/stack6/.env" \
    -v "$work/stack6/config/caddy:/etc/caddy:ro" "$(sed -n 's/^pub const CADDY: &str = "\(.*\)";/\1/p' src/render.rs)" \
    caddy validate --adapter caddyfile --config /etc/caddy/Caddyfile >/dev/null 2>&1 || { echo "FAIL: Caddyfile" >&2; exit 1; }
echo "ok: caddy accepts the Caddyfile with a web name"
sed -i '/^POSTGRES_PASSWORD=/d' "$work/stack1/.env"
if message=$(config "$work/stack1" --quiet 2>&1); then echo "FAIL: a missing secret was accepted" >&2; exit 1; fi
case "$message" in
    *POSTGRES_PASSWORD*) ;;
    *) echo "FAIL: compose stopped for another reason: $message" >&2; exit 1 ;;
esac
echo "ok: a missing secret stops compose"
