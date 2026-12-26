#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# `doctor` on a real stack: no problem when all is well, and for each deliberate fault exactly
# the right one. The stack is always removed again.
#
# The names are *.localhost with Caddy's local CA. So that there is something like a public
# address, doctor is told that they resolve to a documentation address, and connections to it
# are sent to the published ports here (hidden options for this test).
#
# Environment: HARMONY_IMAGE (a local server image), ENGINE, DEPLOY_PROJECT, DEPLOY_KEEP=1.

set -euo pipefail

cd "$(dirname "$0")/.."
ENGINE=${ENGINE:-podman}
IMAGE=${HARMONY_IMAGE:-localhost/harmony-server:dev}
TIMEOUT=${DEPLOY_TIMEOUT:-300}
PROJECT=${DEPLOY_PROJECT:-harmony-doctor-smoke}
HTTP_PORT=19680 HTTPS_PORT=19643 SFU_PORT=19682 TURN_PORT=19678 TURNS_PORT=19649
SUBNET=10.213.91.0/24
DOMAIN=doctor.localhost AUTH=auth.doctor.localhost TURN=turn.doctor.localhost
PUBLIC=203.0.113.5
tool=$PWD/dist/harmony-deploy

work=$(mktemp -d /var/tmp/harmony-doctor-smoke.XXXXXX)
stack=$work/stack
fail() { echo "FAIL: $*" >&2; exit 1; }
compose() { (cd "$stack" && NO_COLOR=1 $ENGINE compose "$@"); }

cleanup() {
    status=$?
    trap - EXIT
    if [ -d "$stack" ]; then
        if [ -n "${DEPLOY_KEEP:-}" ]; then
            echo "DEPLOY_KEEP: the stack is left in $stack" >&2
            exit "$status"
        fi
        compose down -v --remove-orphans >/dev/null 2>&1 || true
    fi
    if [ "$(id -u)" -eq 0 ]; then rm -rf "$work"
    elif [ "$ENGINE" = podman ]; then podman unshare rm -rf "$work"
    else sudo rm -rf "$work"; fi
    [ "$status" -eq 0 ] || echo "smoke test failed" >&2
    exit "$status"
}
trap cleanup EXIT

cat > "$work/answers.toml" <<EOT
domain = "$DOMAIN"
admin_email = "admin@example.org"
image = "$IMAGE"
project = "$PROJECT"
[proxy]
kind = "caddy"
http_port = $HTTP_PORT
https_port = $HTTPS_PORT
[voice]
public_ips = ["$PUBLIC"]
sfu_port = $SFU_PORT
turn_port = $TURN_PORT
turns_port = $TURNS_PORT
subnet = "$SUBNET"
EOT
"$tool" init --dir "$stack" --answers "$work/answers.toml" --yes --engine "$ENGINE" --up \
    > "$work/init.log" 2>&1 || { tail -30 "$work/init.log" >&2; fail "init --up"; }

wait_until() { # description, command...
    local what=$1 deadline=$((SECONDS + TIMEOUT))
    shift
    until "$@" >/dev/null 2>&1; do
        [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for $what"
        sleep 2
    done
}
ca() { compose exec -T caddy cat /data/caddy/pki/authorities/local/root.crt > "$work/ca.pem" && [ -s "$work/ca.pem" ]; }
ready() {
    curl -fsS --max-time 5 --cacert "$work/ca.pem" --connect-to "$DOMAIN:443:127.0.0.1:$HTTPS_PORT" \
        "https://$DOMAIN/readyz"
}
certified() { # name, port
    openssl s_client -connect "127.0.0.1:$2" -servername "$1" -verify_hostname "$1" \
        -CAfile "$work/ca.pem" -verify_return_error </dev/null
}
setup_done() { compose logs harmony 2>&1 | grep "identity provider setup done" >/dev/null; }
up() {
    wait_until "Caddy's CA" ca
    wait_until "readyz" ready
    wait_until "the certificate of $AUTH" certified "$AUTH" "$HTTPS_PORT"
    wait_until "the certificate of TURN" certified "$TURN" "$TURNS_PORT"
    wait_until "Pocket ID set up" setup_done
}
up

# The names are resolved as said here; DNS itself is not asked.
options=()
for name in "$DOMAIN" "$AUTH" "$TURN"; do options+=(--resolve "$name=$PUBLIC"); done
options+=(--connect "$PUBLIC:443=127.0.0.1:$HTTPS_PORT" --connect "$PUBLIC:80=127.0.0.1:$HTTP_PORT")
doctor() {
    "$tool" doctor --dir "$stack" --engine "$ENGINE" --ca "$work/ca.pem" "${options[@]}" "$@"
}

# expect NAME "problem ids" [doctor options...]: the exit code and exactly these problems.
expect() {
    local name=$1 want=$2 code=0 got
    shift 2
    doctor --json "$@" > "$work/$name.json" 2> "$work/$name.err" || code=$?
    got=$(python3 -I -c 'import json,sys
print(" ".join(c["id"] for c in json.load(open(sys.argv[1]))["checks"] if c["status"] == "problem"))' \
        "$work/$name.json") || { cat "$work/$name.err" >&2; fail "$name: no report"; }
    if [ "$got" != "$want" ] || [ "$code" -ne "$([ -n "$want" ] && echo 1 || echo 0)" ]; then
        doctor "$@" >&2 || true
        fail "$name: problems '$got' (exit $code), wanted '$want'"
    fi
    echo "ok: $name: ${want:-no problem}"
}
says() { # NAME id status
    python3 -I -c 'import json,sys
for c in json.load(open(sys.argv[1]))["checks"]:
    if c["id"] == sys.argv[2]:
        print("   ", c["status"], c["id"] + ":", c["message"].replace("\n", " | "))
        sys.exit(c["status"] != sys.argv[3])
sys.exit(1)' "$work/$1.json" "$2" "$3" || fail "$1: $2 is not $3"
}

start=$SECONDS
expect healthy ""
echo "    took $((SECONDS - start)) s"
doctor > "$work/healthy.txt" || fail "the text report"
cat "$work/healthy.txt"
for secret in $(sed -n 's/^\(POSTGRES_PASSWORD\|POCKET_ID_ENCRYPTION_KEY\|POCKET_ID_API_KEY\|TURN_SECRET\)=//p' "$stack/.env"); do
    ! grep -qF "$secret" "$work/healthy.txt" || fail "a secret was printed"
done

# Without the way to the public address: a router that cannot send back. No false problem.
options=("${options[@]:0:6}")
start=$SECONDS
expect hairpin ""
echo "    took $((SECONDS - start)) s"
says hairpin web.ready unknown
says hairpin web.setup ok
options+=(--connect "$PUBLIC:443=127.0.0.1:$HTTPS_PORT" --connect "$PUBLIC:80=127.0.0.1:$HTTP_PORT")

# Wrong DNS.
options+=()
saved=("${options[@]}")
options[1]="$DOMAIN=198.51.100.7"
expect wrong-dns "names.domain"
says wrong-dns names.domain problem
options=("${saved[@]}")

# A stopped service.
compose stop pocket-id >/dev/null 2>&1
expect stopped-service "services.pocket-id"
says stopped-service services.pocket-id problem
says stopped-service web.signin unknown
compose start pocket-id >/dev/null 2>&1
wait_until "Pocket ID again" curl -fsS --max-time 5 --cacert "$work/ca.pem" \
    --connect-to "$AUTH:443:127.0.0.1:$HTTPS_PORT" "https://$AUTH/.well-known/openid-configuration"
sleep 35
expect started-again ""

caddyfile=$stack/config/caddy/Caddyfile
cp "$caddyfile" "$work/Caddyfile"
restart_caddy() {
    compose restart caddy >/dev/null 2>&1
    wait_until "Caddy again" ready
    sleep 3
}

# The domain shows another server.
python3 -I - "$caddyfile" <<'EOT'
import sys
p = sys.argv[1]
s = open(p).read()
old = "{$HARMONY_DOMAIN} {\n\treverse_proxy harmony:8080\n}\n"
new = """{$HARMONY_DOMAIN} {
\trespond /.well-known/polyproto-core `{"api":"old.example.org/.p2/core/"}` 200
\treverse_proxy harmony:8080
}
"""
assert old in s
open(p, "w").write(s.replace(old, new))
EOT
restart_caddy
expect wrong-well-known "web.discovery"
says wrong-well-known web.discovery problem

# Pocket ID's setup open to everybody.
grep -v "respond @" "$work/Caddyfile" > "$caddyfile"
! cmp -s "$caddyfile" "$work/Caddyfile" || fail "the Caddyfile has no rule to take out"
restart_caddy
expect open-setup "web.setup"
says open-setup web.setup problem
cp "$work/Caddyfile" "$caddyfile"
restart_caddy

# The TURN port is not published.
cp "$stack/compose.yaml" "$work/compose.yaml"
grep -v ':3478/udp' "$work/compose.yaml" > "$stack/compose.yaml"
compose down >/dev/null 2>&1
compose up -d >/dev/null 2>&1
up
sleep 35
expect closed-turn-port "voice.turn"
says closed-turn-port voice.turn problem

echo "smoke test of doctor passed"
