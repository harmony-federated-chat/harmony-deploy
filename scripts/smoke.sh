#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# End-to-end test: harmony-deploy writes a stack into an empty folder and starts it. The
# administrator signs in over HTTPS (Caddy's local CA, *.localhost names), the TURN server takes
# the credentials Harmony gives and relays only to the media server, and a second run and a
# restart change nothing. The stack is always removed again.
#
# Environment: HARMONY_IMAGE (a local server image), SMOKE_STORAGE (bind or volumes), ENGINE,
# DEPLOY_KEEP=1 (leave it running), FED_PROBE (the core's `fed_probe` example, a client that can
# sign; without it /ice-servers itself is not called, and the TURN credentials are made from the
# secret as Harmony makes them). The ports and the network are its own.

set -euo pipefail

cd "$(dirname "$0")/.."
ENGINE=${ENGINE:-podman}
IMAGE=${HARMONY_IMAGE:-localhost/harmony-server:dev}
STORAGE=${SMOKE_STORAGE:-bind}
TIMEOUT=${DEPLOY_TIMEOUT:-240}
PROJECT=${DEPLOY_PROJECT:-harmony-deploy-smoke}
HTTP_PORT=19580 HTTPS_PORT=19543 SFU_PORT=19582 TURN_PORT=19578 TURNS_PORT=19549
SUBNET=10.213.78.0/24 SFU_IP=10.213.78.10
DOMAIN=deploy.localhost AUTH=auth.deploy.localhost TURN=turn.deploy.localhost
COTURN_IMAGE=$(sed -n 's/^pub const COTURN: &str = "\(.*\)";/\1/p' src/render.rs)
tool=$PWD/dist/harmony-deploy

work=$(mktemp -d /var/tmp/harmony-deploy-smoke.XXXXXX)
stack=$work/stacks/harmony
fail() { echo "FAIL: $*" >&2; exit 1; }
compose() { (cd "$stack" && NO_COLOR=1 $ENGINE compose "$@"); }

cleanup() {
    status=$?
    trap - EXIT
    if [ -d "$stack" ]; then
        [ "$status" -eq 0 ] || compose logs --tail 30 >&2 || true
        if [ -n "${DEPLOY_KEEP:-}" ]; then
            echo "DEPLOY_KEEP: the stack is left in $stack" >&2
            exit "$status"
        fi
        compose down -v --remove-orphans >/dev/null 2>&1 || true
    fi
    # The data belongs to the users of the containers.
    if [ "$(id -u)" -eq 0 ]; then rm -rf "$work"
    elif [ "$ENGINE" = podman ]; then podman unshare rm -rf "$work"
    else sudo rm -rf "$work"; fi
    [ "$status" -eq 0 ] || echo "smoke test failed" >&2
    exit "$status"
}
trap cleanup EXIT

cat > "$work/answers.toml" <<EOT2
domain = "$DOMAIN"
admin_email = "admin@example.org"
image = "$IMAGE"
project = "$PROJECT"
storage = "$STORAGE"
# The scripted sign-ins use one-time links, so nobody has a passkey.
require_passkey = false
[proxy]
kind = "caddy"
http_port = $HTTP_PORT
https_port = $HTTPS_PORT
[voice]
public_ips = ["127.0.0.1"]
sfu_port = $SFU_PORT
turn_port = $TURN_PORT
turns_port = $TURNS_PORT
subnet = "$SUBNET"
EOT2
init() { "$tool" init --dir "$stack" --answers "$work/answers.toml" --yes --engine "$ENGINE" "$@"; }

init > "$work/init.log" 2>&1 || { cat "$work/init.log" >&2; fail "init"; }
https() {
    curl --max-time 10 --cacert "$work/ca.pem" \
        --connect-to "$DOMAIN:443:127.0.0.1:$HTTPS_PORT" --connect-to "$AUTH:443:127.0.0.1:$HTTPS_PORT" \
        --connect-to "$DOMAIN:80:127.0.0.1:$HTTP_PORT" "$@"
}
wait_until() { # description, command...
    local what=$1 deadline=$((SECONDS + TIMEOUT))
    shift
    until "$@" >/dev/null 2>&1; do
        [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for $what"
        sleep 2
    done
    echo "ok: $what"
}
caddy_ca() { compose exec -T caddy cat /data/caddy/pki/authorities/local/root.crt > "$work/ca.pem" && [ -s "$work/ca.pem" ]; }
# Pocket ID makes whoever posts to its setup path the administrator, as long as it has none.
intruder='{"username":"intruder","email":"intruder@example.org","firstName":"In","lastName":"Truder"}'
closed_outside() {
    for path in /setup /setup/ /signup/setup /api/signup/setup /api/signup/setup/ //api//signup/setup /API/signup/setup /api/signup/%73etup /api%2Fsignup%2Fsetup /x/../api/signup/setup; do
        code=$(https -s --path-as-is -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' -d "$intruder" "https://$AUTH$path")
        [ "$code" = 404 ] || fail "$path answers $code from outside, $1"
    done
    echo "ok: Pocket ID's setup is closed from outside, $1"
}
setup_inside() { # body: the status of the setup path over the inner network
    { compose exec -T caddy wget -S -O /dev/null --header 'Content-Type: application/json' \
        --post-data "$1" http://pocket-id:1411/api/signup/setup 2>&1 || true; } | sed -n '/HTTP\/1.1 /{s|.*HTTP/1.1 \([0-9]*\).*|\1|p;q}'
}

# The time before Harmony has made its administrator: Pocket ID is there, Harmony is not.
compose up -d pocket-id caddy > "$work/before.log" 2>&1 || { tail -20 "$work/before.log" >&2; fail "starting Pocket ID and Caddy"; }
wait_until "Caddy made its local CA" caddy_ca
wait_until "Pocket ID without an administrator" https -fsS "https://$AUTH/.well-known/openid-configuration"
[ "$(setup_inside '{}')" = 400 ] || fail "Pocket ID's setup was expected to be open inside: $(setup_inside '{}')"
closed_outside "before there is an administrator"
compose down >/dev/null 2>&1

init --up >> "$work/init.log" 2>&1 || { cat "$work/init.log" >&2; fail "init --up"; }
echo "ok: harmony-deploy wrote the stack and started it ($STORAGE)"
for key in POSTGRES_PASSWORD POCKET_ID_ENCRYPTION_KEY POCKET_ID_API_KEY TURN_SECRET; do
    ! grep -qF "$(sed -n "s/^$key=//p" "$stack/.env")" "$work/init.log" || fail "$key was printed"
done

json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
harmony_log() { compose logs harmony 2>&1; }
setup_done() { harmony_log | grep "identity provider setup done" >/dev/null; }
check_up() {
    wait_until "https://$DOMAIN/readyz over verified TLS" https -fsS "https://$DOMAIN/readyz"
    https -fsS "https://$DOMAIN/" | grep -q Harmony || fail "no web client"
    wait_until "Pocket ID on https://$AUTH" https -fsS "https://$AUTH/.well-known/openid-configuration"
    [ "$(https -fsS "https://$AUTH/.well-known/openid-configuration" | json "d['issuer']")" = "https://$AUTH" ] || fail "issuer"
    wait_until "Harmony set Pocket ID up" setup_done
}

wait_until "Caddy is up" caddy_ca
check_up
closed_outside "after Harmony made the administrator"
code=$(setup_inside "$intruder")
case "$code" in 4*) echo "ok: Pocket ID closed its setup by itself ($code)" ;; *) fail "Pocket ID's setup is still open inside: $code" ;; esac
[ "$(https -s -o /dev/null -w '%{http_code}' "http://$DOMAIN/")" = 308 ] || fail "no redirect to HTTPS"
user=$(compose exec -T harmony sh -c 'for p in /proc/[0-9]*; do if [ "$(cat "$p/comm" 2>/dev/null)" = harmony-server ]; then stat -c %U "$p"; fi; done' | head -1)
[ "$(echo "$user" | tr -d '\r')" = harmony ] || fail "the server runs as '$user'"
echo "ok: HTTP redirects, and the server does not run as root"

# Containers reach only what they need.
reach() { compose exec -T "$1" sh -c "$2" >/dev/null 2>&1; }
reach caddy 'wget -q -T 3 -O /dev/null http://harmony:8080/readyz' || fail "Caddy does not reach Harmony"
! reach caddy 'nc -z -w 3 postgres 5432' || fail "Caddy reaches the database"
bash_tcp() { reach coturn "exec timeout 3 bash -c '</dev/tcp/$1/$2'"; }
bash_tcp "$SFU_IP" "$SFU_PORT" || fail "the TURN server does not reach the media server"
for to in "postgres 5432" "pocket-id 1411"; do
    # shellcheck disable=SC2086
    ! bash_tcp $to || fail "the TURN server reaches $to"
done
echo "ok: Caddy and the TURN server do not reach the database, nor the TURN server Pocket ID"

# The administrator's first sign-in: the setup link gives a Pocket ID session, and the OIDC flow
# through Harmony ends with a session token.
link=$(harmony_log | sed -n "s|.*ADMIN SETUP: open \(https://$AUTH/lc/[A-Za-z0-9]*\).*|\1|p" | head -1)
[ -n "$link" ] || fail "no admin setup link in the log"
jar=$work/cookies
https -fsS -c "$jar" -X POST "https://$AUTH/api/one-time-access-token/${link##*/}" >/dev/null
base=https://$DOMAIN
redirect=http://127.0.0.1:59871/callback
location() { https -s -o /dev/null -w '%{redirect_url}' "$@"; }
verifier=$(python3 -c "import secrets; print(secrets.token_urlsafe(32))")
challenge=$(python3 -c "import base64,hashlib,sys; print(base64.urlsafe_b64encode(hashlib.sha256(sys.argv[1].encode()).digest()).rstrip(b'=').decode())" "$verifier")
idp=$(location "$base/.p2/core/v1/auth/authorize?response_type=code&redirect_uri=$redirect&state=deploy&code_challenge=$challenge&code_challenge_method=S256&client_hint=deploy")
callback=$(location -b "$jar" "$idp")
back=$(location "$callback")
case "$back" in "$redirect?code="*"&state=deploy") ;; *) fail "the sign-in did not return to the client" ;; esac
code=$(python3 -c "import sys,urllib.parse as u; print(u.parse_qs(u.urlsplit(sys.argv[1]).query)['code'][0])" "$back")
token=$(https -fsS -X POST "$base/.p2/core/v1/auth/token" \
    --data-urlencode grant_type=authorization_code --data-urlencode "code=$code" \
    --data-urlencode "redirect_uri=$redirect" --data-urlencode "code_verifier=$verifier" | json "d['access_token']")
api() { https -s -H "Authorization: Bearer $token" "$@"; }
[ "$(api -o /dev/null -w '%{http_code}' "$base/.p2/harmony-admin/v0/admin/users")" = 200 ] || fail "no administrator rights"
echo "ok: the administrator signed in over HTTPS"

# TURN, through the published ports. /ice-servers wants a session with an ID certificate.
urls=$(compose exec -T harmony printenv HARMONY_VOICE_TURN_URLS | tr -d '\r')
[ "$urls" = "turn:$TURN:$TURN_PORT?transport=udp,turn:$TURN:$TURN_PORT?transport=tcp,turns:$TURN:$TURNS_PORT?transport=tcp" ] \
    || fail "TURN URLs: $urls"
if [ -n "${FED_PROBE:-}" ]; then
    name=$(api "$base/.p2/harmony-admin/v0/admin/users" | json "[u.get('local_name') or u.get('username') for u in (d.get('users') or d.get('items'))][0]")
    mkdir "$work/probe"
    "$ENGINE" run --rm --network "${PROJECT}_web" --security-opt label=disable -v "$work":/work \
        -v "$FED_PROBE":/fed_probe:ro localhost/harmony-deploy-toolchain /fed_probe --ca /work/ca.pem \
        enroll --server "$base" --fid "$name@$DOMAIN" --hsat "$token" --dir /work/probe >/dev/null
    api "$base/.p2/harmony-voice/v0/ice-servers" > "$work/ice.json"
    [ "$(json "','.join(d['ice_servers'][0]['urls'])" < "$work/ice.json")" = "$urls" ] || fail "/ice-servers"
    turn_user=$(json "d['ice_servers'][0]['username']" < "$work/ice.json")
    turn_pass=$(json "d['ice_servers'][0]['credential']" < "$work/ice.json")
    echo "ok: /ice-servers gives the TURN server and credentials"
else
    turn_user=$(($(date +%s) + 3600)):0123456789abcdef
    turn_pass=$(printf '%s' "$turn_user" | openssl dgst -sha1 -hmac "$(sed -n 's/^TURN_SECRET=//p' "$stack/.env")" -binary | base64)
    echo "note: no FED_PROBE, so /ice-servers was not called"
fi
uclient() {
    timeout 40 "$ENGINE" run --rm --network host --tmpfs /var/lib/coturn --entrypoint turnutils_uclient "$COTURN_IMAGE" "$@" 127.0.0.1 2>&1 || true
}
expect() { # description, pattern that must (or with ! must not) be there, uclient arguments...
    local what=$1 want=$2 pattern=$3 out
    shift 3
    out=$(uclient "$@")
    if echo "$out" | grep -qE "$pattern"; then found=yes; else found=no; fi
    [ "$found" = "$want" ] || { echo "$out" | tail -15 >&2; fail "$what"; }
    echo "ok: $what"
}
good=(-u "$turn_user" -w "$turn_pass" -n 1)
for how in "udp -p $TURN_PORT" "tcp -t -p $TURN_PORT" "tls -t -S -p $TURNS_PORT"; do
    read -r name args <<< "$how"
    # shellcheck disable=SC2086
    expect "TURN over $name: a relay to the media server" yes 'start_mclient: tot_send_bytes|allocate.*success' $args "${good[@]}" -e "$SFU_IP"
done
expect "TURN allows the media server" no '403|Forbidden IP|Cannot complete Allocation' -p "$TURN_PORT" "${good[@]}" -e "$SFU_IP"
expect "TURN refuses a wrong password" yes 'Cannot complete Allocation|401|Unauthorized' -p "$TURN_PORT" -u "$turn_user" -w wrong -n 1 -e "$SFU_IP"
for peer in 127.0.0.1 10.213.78.1 192.168.1.10 8.8.8.8; do
    expect "TURN refuses to relay to $peer" yes '403|Forbidden IP' -p "$TURN_PORT" "${good[@]}" -e "$peer"
done

compose exec -T coturn turnutils_stunclient -p 3478 127.0.0.1 >/dev/null 2>&1 || fail "coturn's health check"
! compose logs coturn 2>&1 | grep -i "bad configuration" || fail "coturn does not know an option"

serial() {
    openssl s_client -connect "127.0.0.1:$TURNS_PORT" -servername "$TURN" -verify_hostname "$TURN" \
        -CAfile "$work/ca.pem" -verify_return_error </dev/null 2>/dev/null | openssl x509 -noout -serial
}
before=$(serial) || fail "TURN over TLS has no valid certificate"
# A renewal: Caddy gets a new certificate, and the running TURN server takes it over.
compose exec -T caddy sh -c "rm -r /data/caddy/certificates/local/$TURN"
compose restart caddy >/dev/null 2>&1
renewed() { now=$(serial) && [ -n "$now" ] && [ "$now" != "$before" ]; }
wait_until "the TURN server serves the renewed certificate" renewed
compose logs coturn 2>&1 | grep "loading the new certificate" >/dev/null || fail "coturn was restarted instead of reloaded"

find_state() { (cd "$stack" && find . -maxdepth 3 -path ./data -prune -o -type f -printf '%p %T@ ' -exec sha256sum {} \; | sort); }
state=$(find_state)
init > "$work/again.log" 2>&1 || fail "the second run"
grep -q "Nothing to change" "$work/again.log" || { cat "$work/again.log" >&2; fail "the second run changed something"; }
[ "$(find_state)" = "$state" ] || fail "the second run changed a file"
echo "ok: a second run changes nothing"

compose down >/dev/null 2>&1
if [ "$STORAGE" = bind ]; then
    # A disk that is not mounted: compose must not make an empty folder and start a new server.
    mv "$stack/data/harmony" "$stack/data/away"
    compose up -d >/dev/null 2>&1 || true
    [ ! -e "$stack/data/harmony" ] || fail "compose made the missing data folder"
    [ -z "$("$ENGINE" ps -q --filter "label=com.docker.compose.project=$PROJECT" --filter "label=com.docker.compose.service=harmony")" ] || fail "Harmony runs without its data"
    compose down >/dev/null 2>&1 || true
    mv "$stack/data/away" "$stack/data/harmony"
    echo "ok: without its data folder the server does not start"
fi
init --up > "$work/up.log" 2>&1 || { cat "$work/up.log" >&2; fail "the second start"; }
wait_until "Caddy is back" caddy_ca
check_up
[ "$(api "$base/.p2/core/v1/sessions" | json "len(d['sessions'])")" = 1 ] || fail "the session is gone"
echo "ok: the data and the session survived a restart"

# A changed answer reaches the running stack.
init --up --public-ips 127.0.0.2 > "$work/up.log" 2>&1 || { cat "$work/up.log" >&2; fail "init --up on a running stack"; }
[ "$(compose exec -T harmony printenv HARMONY_VOICE_PUBLIC_IPS | tr -d '\r')" = "127.0.0.2,$SFU_IP" ] || fail "the new address is not used"
check_up
[ "$(api "$base/.p2/core/v1/sessions" | json "len(d['sessions'])")" = 1 ] || fail "the session is gone after a change"
echo "ok: a changed answer reaches the running stack"

# Voice off: the TURN server goes, also when it runs from older files. Then on again.
containers() { "$ENGINE" ps -a --filter "label=com.docker.compose.project=$PROJECT" --format '{{.Names}}'; }
containers | grep coturn >/dev/null || fail "no TURN server before the change"
init --voice off > "$work/up.log" 2>&1 || { cat "$work/up.log" >&2; fail "init --voice off"; }
init --voice off --up > "$work/up.log" 2>&1 || { cat "$work/up.log" >&2; fail "init --voice off --up"; }
! containers | grep coturn || fail "the TURN server is still there"
! (exec 3<> "/dev/tcp/127.0.0.1/$TURN_PORT") 2>/dev/null || fail "the TURN port is still open"
check_up
init --up > "$work/up.log" 2>&1 || { cat "$work/up.log" >&2; fail "voice on again"; }
check_up
turn_back() { [ -n "$(serial)" ]; }
wait_until "the TURN server is back" turn_back
expect "TURN after voice was off" yes 'start_mclient: tot_send_bytes|allocate.*success' -p "$TURN_PORT" "${good[@]}" -e "$SFU_IP"
[ "$(api "$base/.p2/core/v1/sessions" | json "len(d['sessions'])")" = 1 ] || fail "the session is gone after voice was off"
echo "ok: voice off and on again"

# Another folder with the same project name would replace this stack.
if "$tool" init --dir "$work/second" --answers "$work/answers.toml" --yes --engine "$ENGINE" --up > "$work/up.log" 2>&1; then
    fail "a second folder took over the project"
fi
grep -q "already a stack called" "$work/up.log" || { cat "$work/up.log" >&2; fail "the second folder"; }
https -fsS "https://$DOMAIN/readyz" >/dev/null || fail "the stack is gone"
echo "ok: another folder does not replace the stack"
echo "smoke test passed"
