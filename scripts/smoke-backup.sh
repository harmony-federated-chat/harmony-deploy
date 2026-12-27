#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# End-to-end test of backup, restore and upgrade with a real stack: an account, a community and an
# upload are still there after everything was wiped and restored into another folder, after a
# restore over a running server, after an upgrade, and after one to an image that cannot start.
# The stack and its volumes are always removed again.
#
# Environment: HARMONY_IMAGE (a local server image) and HARMONY_NEW (a newer one), SMOKE_STORAGE
# (bind or volumes), SMOKE_KILL=0 (do not kill it at each step), SMOKE_KIND=container (a proxy in a
# container of its own instead of the bundled Caddy), ENGINE, FED_PROBE (needed: the core's `fed_probe` example, a client that can
# sign, because only a session with a certificate may write), DEPLOY_KEEP=1 (leave it running).

set -euo pipefail

cd "$(dirname "$0")/.."
ENGINE=${ENGINE:-podman}
OLD=${HARMONY_IMAGE:-localhost/harmony-server:dev}
NEW=${HARMONY_NEW:-$OLD}
# Otherwise compose takes it instead of the one in .env.
unset HARMONY_IMAGE
STORAGE=${SMOKE_STORAGE:-bind}
TIMEOUT=${DEPLOY_TIMEOUT:-300}
FED_PROBE=${FED_PROBE:?build it in the core: cargo build -p harmony-client --example fed_probe}
PROJECT=harmony-deploy-backup
KIND=${SMOKE_KIND:-caddy}
HARMONY=harmony
[ "$KIND" = caddy ] || HARMONY=$PROJECT-server
EDGE=$PROJECT-edge
CADDY=$(sed -n 's/^pub const CADDY: &str = "\(.*\)";/\1/p' src/render.rs)
HTTP_PORT=19680 HTTPS_PORT=19643
DOMAIN=backup.localhost AUTH=auth.backup.localhost
# Names of our own: they move, and are removed at the end.
MADE=localhost/harmony-deploy-backup
MOVING=localhost/harmony-deploy-backup:moving BROKEN=localhost/harmony-deploy-backup:broken
NO_SIGN_IN=localhost/harmony-deploy-backup:no-sign-in
POSTGRES=$(sed -n 's/^pub const POSTGRES: &str = "\(.*\)";/\1/p' src/render.rs)
tool=$PWD/dist/harmony-deploy

work=$(mktemp -d /var/tmp/harmony-deploy-backup.XXXXXX)
stack=$work/first
fail() { echo "FAIL: $*" >&2; exit 1; }
compose() { (cd "$stack" && NO_COLOR=1 $ENGINE compose "$@"); }
as_root() {
    if [ "$(id -u)" -eq 0 ]; then "$@"
    elif [ "$ENGINE" = podman ]; then podman unshare "$@"
    else sudo "$@"; fi
}
volumes() { "$ENGINE" volume ls -q | grep "^${PROJECT}_" || true; }
cleanup() {
    status=$?
    trap - EXIT
    if [ "$status" -ne 0 ]; then
        tail -n 30 "$work"/*.log >&2 || true
        compose logs --tail 10 "$HARMONY" 2>&1 | cut -c1-250 >&2 || true
    fi
    if [ -n "${DEPLOY_KEEP:-}" ]; then echo "DEPLOY_KEEP: left in $work" >&2; exit "$status"; fi
    compose down -v --remove-orphans >/dev/null 2>&1 || true
    if [ "$KIND" = container ]; then
        "$ENGINE" rm -f "$PROJECT-proxy" >/dev/null 2>&1 || true
        "$ENGINE" network rm "$EDGE" >/dev/null 2>&1 || true
    fi
    for v in $(volumes); do "$ENGINE" volume rm "$v" >/dev/null 2>&1 || true; done
    "$ENGINE" rmi "$MOVING" "$BROKEN" "$NO_SIGN_IN" "$MADE":{1,2,3,4,5} >/dev/null 2>&1 || true
    as_root rm -rf "$work"
    [ "$status" -eq 0 ] || echo "backup smoke test failed" >&2
    exit "$status"
}
trap cleanup EXIT
run() { # name, arguments...: a run that works
    local log=$work/$1.log
    shift
    "$tool" "$@" --engine "$ENGINE" > "$log" 2>&1 || fail "$*"
    ! grep -qF "$(sed -n 's/^POSTGRES_PASSWORD=//p' "$stack/.env")" "$log" || fail "a secret was printed"
}
https() {
    curl --max-time 10 --cacert "$work/ca.pem" --connect-to "$DOMAIN:443:127.0.0.1:$HTTPS_PORT" \
        --connect-to "$AUTH:443:127.0.0.1:$HTTPS_PORT" "$@"
}
wait_until() { # description, command...
    local what=$1 deadline=$((SECONDS + TIMEOUT))
    shift
    until "$@" >/dev/null 2>&1; do
        [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for $what"
        sleep 2
    done
}
in_caddy() { if [ "$KIND" = caddy ]; then compose exec -T caddy "$@"; else "$ENGINE" exec "$PROJECT-proxy" "$@"; fi; }
caddy_ca() { in_caddy cat /data/caddy/pki/authorities/local/root.crt > "$work/ca.pem" && [ -s "$work/ca.pem" ]; }
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
up() {
    wait_until "Caddy" caddy_ca
    wait_until "Harmony" https -fsS "https://$DOMAIN/readyz"
    wait_until "Pocket ID" https -fsS "https://$AUTH/.well-known/openid-configuration"
}

"$ENGINE" tag "$OLD" "$MOVING"
mkdir "$work/broken"
printf 'FROM %s\nUSER root\nRUN rm /usr/local/bin/harmony-server\n' "$OLD" > "$work/broken/Containerfile"
"$ENGINE" build -q -t "$BROKEN" -f "$work/broken/Containerfile" "$work/broken" >/dev/null
# It reaches Pocket ID, which refuses it.
printf '#!/bin/sh\nHARMONY_POCKET_ID_API_KEY=0123456789abcdef0123456789abcdef exec /usr/local/bin/real "$@"\n' > "$work/broken/wrong-key"
printf 'FROM %s\nUSER root\nRUN mv /usr/local/bin/harmony-server /usr/local/bin/real\nCOPY --chmod=755 wrong-key /usr/local/bin/harmony-server\nUSER harmony\n' "$NEW" > "$work/broken/Containerfile"
"$ENGINE" build -q -t "$NO_SIGN_IN" -f "$work/broken/Containerfile" "$work/broken" >/dev/null
ports=(--http-port "$HTTP_PORT" --https-port "$HTTPS_PORT") network=${PROJECT}_web
if [ "$KIND" = container ]; then
    ports=(--proxy container --proxy-network "$EDGE" --proxy-software caddy) network=$EDGE
    "$ENGINE" network create "$EDGE" >/dev/null
fi
# The scripted sign-ins use one-time links, so nobody has a passkey.
echo "require_passkey = false" > "$work/answers.toml"
run init init --dir "$stack" --answers "$work/answers.toml" --yes --up --domain "$DOMAIN" --admin-email admin@example.org --image "$MOVING" \
    --project "$PROJECT" --storage "$STORAGE" "${ports[@]}" --voice off
if [ "$KIND" = container ]; then
    { printf '{\n\tlocal_certs\n}\n'; cat "$stack/proxy/Caddyfile"; } > "$work/Caddyfile"
    "$ENGINE" run -d --name "$PROJECT-proxy" --network "$EDGE" --network-alias "$DOMAIN" --network-alias "$AUTH" \
        --security-opt label=disable -p "127.0.0.1:$HTTPS_PORT:443" -v "$work/Caddyfile":/etc/caddy/Caddyfile:ro "$CADDY" >/dev/null
fi
up
setup_link() { link=$(compose logs "$HARMONY" 2>&1 | sed -n "s|.*ADMIN SETUP: open \(https://$AUTH/lc/[A-Za-z0-9]*\).*|\1|p" | head -1); [ -n "$link" ]; }
wait_until "the setup link" setup_link

# The administrator signs in, makes a community and uploads something.
jar=$work/cookies base=https://$DOMAIN redirect=http://127.0.0.1:59871/callback
https -fsS -c "$jar" -X POST "https://$AUTH/api/one-time-access-token/${link##*/}" >/dev/null
location() { https -s -o /dev/null -w '%{redirect_url}' "$@"; }
sign_in() { # Pocket ID knows the browser by its cookies, and Harmony gives a new session
    local verifier challenge back code
    verifier=$(python3 -c "import secrets; print(secrets.token_urlsafe(32))")
    challenge=$(python3 -c "import base64,hashlib,sys; print(base64.urlsafe_b64encode(hashlib.sha256(sys.argv[1].encode()).digest()).rstrip(b'=').decode())" "$verifier")
    back=$(location "$base/.p2/core/v1/auth/authorize?response_type=code&redirect_uri=$redirect&state=x&code_challenge=$challenge&code_challenge_method=S256&client_hint=deploy")
    back=$(location -b "$jar" "$back")
    back=$(location "$back")
    code=$(python3 -c "import sys,urllib.parse as u; print(u.parse_qs(u.urlsplit(sys.argv[1]).query)['code'][0])" "$back") || return 1
    https -fsS -X POST "$base/.p2/core/v1/auth/token" --data-urlencode grant_type=authorization_code \
        --data-urlencode "code=$code" --data-urlencode "redirect_uri=$redirect" \
        --data-urlencode "code_verifier=$verifier" | json "d['access_token']"
}
token=$(sign_in)
chat=$base/.p2/harmony-chat/v0
api() { https -fsS -H "Authorization: Bearer $token" -H 'Content-Type: application/json' "$@"; }
name=$(api "$base/.p2/harmony-admin/v0/admin/users" | json "[u.get('local_name') or u.get('username') for u in (d.get('users') or d.get('items'))][0]")
mkdir "$work/probe"
"$ENGINE" run --rm --network "$network" --security-opt label=disable -v "$work":/work \
    -v "$FED_PROBE":/fed_probe:ro --entrypoint /fed_probe "$POSTGRES" --ca /work/ca.pem \
    enroll --server "$base" --fid "$name@$DOMAIN" --hsat "$token" --dir /work/probe >/dev/null || fail "enrolling the session"
made=$(api -X POST "$chat/communities" -d '{"name":"Before"}')
community=$(echo "$made" | json "d['community']['id']")
channel=$(echo "$made" | json "[c['id'] for c in d['channels'] if c.get('kind', c.get('type')) == 'text'][0]") \
    || fail "no text channel in: $made"
head -c 3000000 /dev/urandom > "$work/upload"
sum=$(python3 -c "import base64,hashlib,sys; print(base64.urlsafe_b64encode(hashlib.sha256(open(sys.argv[1],'rb').read()).digest()).rstrip(b'=').decode())" "$work/upload")
upload=$(api -X POST "$chat/channels/$channel/attachments" -d "{\"size\":3000000,\"sha256\":\"$sum\"}" | json "d['id']")
https -fsS -X PUT -H "Authorization: Bearer $token" -H 'Content-Type: application/octet-stream' \
    --data-binary @"$work/upload" "$chat/attachments/$upload/content"
in_harmony() { compose exec -T "$HARMONY" sha256sum "$1" | cut -c1-64; }
server_key() { in_harmony /var/lib/harmony/server-key.pem; }
version() { in_harmony /usr/local/bin/harmony-server; }
key=$(server_key)
communities() { api "$chat/communities" | json "len(next(v for v in d.values() if isinstance(v, list)))"; }
has_all() { # when
    api "$chat/communities" | grep -q '"Before"' || fail "the community $community is gone $1"
    api "$chat/attachments/$upload/content" | cmp - "$work/upload" || fail "the upload is gone $1"
    [ "$(server_key)" = "$key" ] || fail "the server's key is another $1"
    [ -n "$(sign_in)" ] || fail "nobody can sign in $1"
    echo "ok: account, sign-in, content and key are the same $1"
}
has_all "before the backup"

run backup backup --dir "$stack" --keep 3
file=$(ls "$stack"/backups/harmony-backup-*.tar)
[ "$(stat -c %a "$file")" = 600 ] || fail "the backup is not private"
https -fsS "$base/readyz" >/dev/null || fail "the server stopped for the backup"
mv "$file" "$work/"
file=$work/${file##*/}
echo "ok: a backup of a running server"

# Everything is gone, and comes back in a folder with another name.
compose down -v --remove-orphans >/dev/null 2>&1
as_root rm -rf "$stack"
[ -z "$(volumes)" ] || fail "volumes are left: $(volumes)"
stack=$work/another
run restore restore "$file" --dir "$stack" --up
up
has_all "after everything was wiped and restored"

# Over a running server: what came later is moved aside, and can come back.
api -X POST "$chat/communities" -d '{"name":"Later"}' >/dev/null
later=$(communities)
if "$tool" restore "$file" --dir "$stack" --engine "$ENGINE" > "$work/refused.log" 2>&1 </dev/null; then
    fail "it did not ask"
fi
run over restore "$file" --dir "$stack" --replace "$DOMAIN"
up
has_all "after a restore over a running server"
[ "$(communities)" = $((later - 1)) ] || fail "the later community is still there"
sed -n '/^  cd /,$p' "$stack"/before-restore-*/HOW-TO-GO-BACK.txt > "$work/back.sh"
bash -e "$work/back.sh" > "$work/back.log" 2>&1 || fail "the way back"
up
[ "$(communities)" = "$later" ] || fail "the way back did not bring the later community"
has_all "after going back by hand"

# The tag stands for a new version now.
before=$(version)
"$ENGINE" tag "$NEW" "$MOVING"
run upgrade upgrade --dir "$stack" --yes
up
has_all "after an upgrade"
now=$(version)
if [ "$OLD" != "$NEW" ] && [ "$before" = "$now" ]; then fail "the old version still runs"; fi
[ "$(communities)" = "$later" ] || fail "the upgrade lost something"

# An image that cannot start.
if "$tool" upgrade --dir "$stack" --yes --image "$BROKEN" --engine "$ENGINE" > "$work/broken.log" 2>&1; then
    fail "a broken version was accepted"
fi
grep -q "old version is running again" "$work/broken.log" || fail "the old version is not back"
up
has_all "after a failed upgrade"
[ "$(communities)" = "$later" ] || fail "the failed upgrade lost something"
[ "$(version)" = "$now" ] || fail "another version runs"

# One that starts, but cannot set up Pocket ID.
if "$tool" upgrade --dir "$stack" --yes --image "$NO_SIGN_IN" --engine "$ENGINE" > "$work/no-sign-in.log" 2>&1; then
    fail "a version that does not get on with Pocket ID was accepted"
fi
grep -q "identity provider setup failed: Pocket ID answered 40" "$work/no-sign-in.log" || fail "it did not reach Pocket ID"
grep -q "old version is running again" "$work/no-sign-in.log" || fail "the old version is not back"
up
has_all "after a version without sign-in"
[ "$(version)" = "$now" ] || fail "another version runs"

# An older one, which cannot read the database.
if [ "$OLD" != "$NEW" ]; then
    if "$tool" upgrade --dir "$stack" --yes --image "$OLD" --engine "$ENGINE" > "$work/older.log" 2>&1; then
        echo "note: the old version reads the new database"
    else
        grep -q "is older than the version in use" "$work/older.log" || fail "the older version"
        up
        has_all "after an attempt to go to an older version"
    fi
fi
# Killed (-9) at each step, as by a power cut. The engine is asked through a program that kills
# harmony-deploy before the call whose text has $KILL_AT in it, the n-th time.
mkdir "$work/bin"
engine_name=$(basename "$ENGINE")
real_engine=$(command -v "$ENGINE")
cat > "$work/bin/$engine_name" <<END
#!/usr/bin/env bash
if [ -n "\${KILL_AT:-}" ] && [[ "\$*" == *"\$KILL_AT"* ]]; then
    echo x >> "$work/seen"
    if [ "\$(wc -l < "$work/seen")" -eq "\$KILL_NTH" ]; then kill -9 "\$PPID"; exit 1; fi
fi
exec "$real_engine" "\$@"
END
chmod +x "$work/bin/$engine_name"
cut_off() { # finish or back, a text in the call, the n-th, arguments...
    local way=$1 at=$2 nth=$3 what=$4 now
    shift 3
    : > "$work/seen"
    if KILL_AT=$at KILL_NTH=$nth "$tool" "$@" --engine "$work/bin/$engine_name" > "$work/killed.log" 2>&1; then
        fail "$what was not killed at '$at' $nth"
    fi
    [ -e "$stack/.harmony-deploy-unfinished" ] || fail "no note after the kill at '$at' $nth"
    if [ "$what" = restore ]; then
        # Somebody starts it by hand: it has all data, or it does not start.
        if compose up -d > "$work/by-hand.log" 2>&1; then
            up
            has_all "after a start by hand, killed at '$at' $nth"
        fi
    fi
    if "$tool" backup --dir "$stack" --engine "$ENGINE" > "$work/other.log" 2>&1 </dev/null; then
        echo "note: only the start was missing"
    else
        grep -q "recover --$way" "$work/other.log" || way=back
        run recover recover --"$way" --dir "$stack"
    fi
    [ ! -e "$stack/.harmony-deploy-unfinished" ] || fail "the note is left"
    up
    has_all "after a kill at '$at' $nth of $what, then $way"
    now=$(communities)
    if [ "$what" = upgrade ]; then [ "$now" = "$later" ] || fail "something is lost"; fi
}
if [ "${SMOKE_KILL:-1}" != 0 ]; then
    run last backup --dir "$stack" --to "$work"
    last=$(sed -n 's/^Backup made: \(.*\) (.*/\1/p' "$work/last.log")
    # Other images with the same version in them, so that there is something to upgrade to.
    n=0
    for step in "finish|pg_dump|1" "finish|trial.yaml|1" "back|StartedAt}} {{.RestartCount|2" "back|compose up|1" "finish|compose up|1"; do
        IFS='|' read -r way at nth <<< "$step"
        n=$((n + 1))
        printf 'FROM %s\nLABEL n=%s\n' "$NEW" "$n" > "$work/broken/Containerfile"
        "$ENGINE" build -q -t "$MADE:$n" -f "$work/broken/Containerfile" "$work/broken" >/dev/null
        cut_off "$way" "$at" "$nth" upgrade --dir "$stack" --yes --image "$MADE:$n"
    done
    steps=("back|compose down|1" "finish|compose up|1" "back|compose up|1")
    if [ "$STORAGE" = volumes ]; then
        for nth in 1 2 3 4 5 6; do steps+=("back|harmony-deploy-copy|$((nth * 2))" "finish|harmony-deploy-copy|$((nth * 2))"); done
    fi
    for step in "${steps[@]}"; do
        IFS='|' read -r way at nth <<< "$step"
        cut_off "$way" "$at" "$nth" restore "$last" --dir "$stack" --replace "$DOMAIN"
    done
fi
if "$ENGINE" ps -a --format '{{.Names}}' | grep '^harmony-deploy-[0-9]*-[0-9]*$'; then fail "containers of ours are left"; fi
echo "backup smoke test passed ($ENGINE, $STORAGE)"
