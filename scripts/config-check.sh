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
for variant in "" "--storage volumes" "--voice direct" "--voice off" "--voice off --storage volumes"; do
    n=$((n + 1))
    dir=$work/stack$n
    # shellcheck disable=SC2086
    dist/harmony-deploy init --dir "$dir" --yes --domain example.org --admin-email a@example.org \
        --public-ips 203.0.113.10 $variant >/dev/null
    config "$dir" --quiet
    echo "ok: docker compose accepts ${variant:-the defaults}"
done
sed -i '/^POSTGRES_PASSWORD=/d' "$work/stack1/.env"
if message=$(config "$work/stack1" --quiet 2>&1); then echo "FAIL: a missing secret was accepted" >&2; exit 1; fi
case "$message" in
    *POSTGRES_PASSWORD*) ;;
    *) echo "FAIL: compose stopped for another reason: $message" >&2; exit 1 ;;
esac
echo "ok: a missing secret stops compose"
