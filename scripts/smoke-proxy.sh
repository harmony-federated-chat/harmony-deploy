#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# The generated proxy snippets, each in the program it is for, in front of a real stack. The same
# stack goes from one kind of proxy to the next. For each: the web client and sign-in through
# their names, WebSocket, and the way to the server from the domain itself. The stack keeps running
# when the kind changes, as it does for somebody who changes it; it starts with the bundled Caddy.
# Then a server that
# repeats what it gets takes the place of Harmony and Pocket ID, and shows that large uploads
# arrive, that Pocket ID's setup is closed, and that a visitor cannot make up an address.
#
# Takes ports 80 and 443 and makes networks, so it runs in the throwaway docker of `make
# smoke-proxy`. Environment: HARMONY_IMAGE, SMOKE_PROXY (a choice of the list below).

set -euo pipefail

cd "$(dirname "$0")/.."
[ -f /.dockerenv ] || [ -f /run/.containerenv ] || { echo "run this with: make smoke-proxy" >&2; exit 1; }
CHOICE=${SMOKE_PROXY:-container:nginx-proxy-manager container:traefik container:caddy container:nginx host:nginx host:traefik host:caddy remote:haproxy remote:nginx-proxy-manager all:haproxy container:nginx tunnel:cloudflared}
NPM_IMAGE=docker.io/jc21/nginx-proxy-manager:latest
TRAEFIK_IMAGE=docker.io/library/traefik:v3.6
HAPROXY_IMAGE=docker.io/library/haproxy:3.2-alpine
NGINX_IMAGE=docker.io/library/nginx:1.27-alpine
ECHO_IMAGE=docker.io/library/python:3.13-slim
CLOUDFLARED_IMAGE=docker.io/cloudflare/cloudflared:latest
CADDY_IMAGE=$(sed -n 's/^pub const CADDY: &str = "\(.*\)";/\1/p' src/render.rs)
DOMAIN=deploy.test WEB=chat.deploy.test AUTH=auth.deploy.test
GATEWAY=/.p2/core/v1/gateway
FAKE=203.0.113.99
PROJECT=smokeproxy
work=$(mktemp -d /var/tmp/harmony-deploy-proxy.XXXXXX)
stack=$work/$PROJECT
fail() { echo "FAIL: $kind:$software: $*" >&2; docker logs --tail 20 proxy >&2 || true; exit 1; }
wait_until() { # description, command...
    local what=$1 deadline=$((SECONDS + 240))
    shift
    until "$@" >/dev/null 2>&1; do
        [ "$SECONDS" -lt "$deadline" ] || fail "timed out waiting for $what"
        sleep 1
    done
}
kind=setup software=
docker network create edge >/dev/null
docker network create --subnet 172.31.9.0/24 far >/dev/null

mkdir "$work/certs"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=$DOMAIN" \
    -addext "subjectAltName=DNS:$DOMAIN,DNS:*.$DOMAIN" -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
cat "$work/cert.pem" "$work/key.pem" > "$work/certs/all.pem"
chmod -R a+rX "$work"
for name in "$DOMAIN" "$WEB" "$AUTH"; do
    mkdir -p "$work/live/$name"
    cp "$work/cert.pem" "$work/live/$name/fullchain.pem"
    cp "$work/key.pem" "$work/live/$name/privkey.pem"
done
cat > "$work/echo.py" <<'PY'
import http.server, json, threading
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        n = 0
        left = int(self.headers.get("Content-Length") or 0)
        while left:
            got = len(self.rfile.read(min(left, 1 << 20)))
            if not got: break
            n += got; left -= got
        body = json.dumps({"echo": True, "path": self.path, "bytes": n, "peer": self.client_address[0],
                           "headers": [[k.lower(), v] for k, v in self.headers.items()]}).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers()
        self.wfile.write(body)
    do_POST = do_GET
    def log_message(self, *a): pass
for port in (8080, 1411):
    threading.Thread(target=http.server.ThreadingHTTPServer(("", port), H).serve_forever).start()
PY

at=127.0.0.1
https() {
    curl -k --max-time 60 --connect-to "::$at:" "$@"
}
npm_api() { # method, path, curl arguments...
    curl -fsS --max-time 60 -X "$1" "http://$at:81/api/$2" ${npm_token:+-H "Authorization: Bearer $npm_token"} "${@:3}"
}
start_npm() {
    "${run[@]}" -p 81:81 -v /data -v /etc/letsencrypt \
        -e INITIAL_ADMIN_EMAIL=a@example.org -e INITIAL_ADMIN_PASSWORD=smoke-proxy-1 "$NPM_IMAGE" >/dev/null
    npm_token=
    wait_until "the web page of Nginx Proxy Manager" npm_api POST tokens --json '{"identity":"a@example.org","secret":"smoke-proxy-1"}'
    npm_token=$(npm_api POST tokens --json '{"identity":"a@example.org","secret":"smoke-proxy-1"}' | json "d['token']")
    # A certificate for the domain, and a wildcard for the names under it: no Let's Encrypt here.
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=*.$DOMAIN" \
        -addext "subjectAltName=DNS:*.$DOMAIN" -keyout "$work/wild-key.pem" -out "$work/wild.pem" 2>/dev/null
    npm_certificate "$work/cert.pem" "$work/key.pem"
    npm_certificate "$work/wild.pem" "$work/wild-key.pem"
    local to=()
    [ "$kind" != all ] || to=(--forward-to 172.17.0.1)
    printf 'smoke-proxy-1\n' > "$work/npm-password"
    set_up() {
        dist/harmony-deploy proxy --dir "$stack" --yes --npm-url "http://$at:81" --npm-email a@example.org \
            --npm-password-file "$work/npm-password" "${to[@]}"
    }
    set_up > "$work/npm.log" 2>&1 || { cat "$work/npm.log" >&2; fail "harmony-deploy proxy"; }
    set_up > "$work/npm.log" 2>&1 && grep "Nothing to change" "$work/npm.log" >/dev/null ||
        { cat "$work/npm.log" >&2; fail "a second run finds something to change"; }
    # Edited as the web page does it, which sends meta back as it got it: the host stays ours.
    local id meta
    id=$(npm_api GET nginx/proxy-hosts | json "[h['id'] for h in d if '$WEB' in h['domain_names']][0]")
    meta=$(npm_api GET "nginx/proxy-hosts/$id" | json "json.dumps(d['meta'])")
    npm_api PUT "nginx/proxy-hosts/$id" --json "{\"forward_port\": 9, \"meta\": $meta}" >/dev/null
    set_up > "$work/npm.log" 2>&1 && grep "changed .*forward port" "$work/npm.log" >/dev/null ||
        { cat "$work/npm.log" >&2; fail "an edited host of ours is not changed back"; }
    echo "ok: $kind:$software: made by harmony-deploy proxy, nothing to change after, an edit is put back"
}
npm_certificate() { # certificate, key
    local id
    id=$(npm_api POST nginx/certificates --json '{"provider":"other","nice_name":"smoke"}' | json "d['id']")
    npm_api POST "nginx/certificates/$id/upload" -F "certificate=@$1" -F "certificate_key=@$2" >/dev/null
}
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

start_proxy() {
    local net=(--network host)
    case $kind in
        container) net=(--network edge -p 80:80 -p 443:443) ;;
        remote | all) net=(--network far --ip 172.31.9.2 -p 80:80 -p 443:443) ;;
    esac
    local run=(docker run -d --name proxy "${net[@]}")
    case $software in
        nginx-proxy-manager) start_npm ;;
        nginx)
            { cat "$stack/proxy/nginx.conf"; echo "server { listen 443 ssl; server_name $DOMAIN;
                ssl_certificate /etc/letsencrypt/live/$DOMAIN/fullchain.pem; ssl_certificate_key /etc/letsencrypt/live/$DOMAIN/privkey.pem;"
              cat "$stack/proxy/nginx-domain.conf"; echo "}"; } > "$work/nginx.conf"
            "${run[@]}" -v "$work/nginx.conf:/etc/nginx/conf.d/default.conf:ro" -v "$work/live:/etc/letsencrypt/live:ro" "$NGINX_IMAGE" >/dev/null ;;
        caddy)
            { printf '{\n\tlocal_certs\n}\n'; cat "$stack/proxy/Caddyfile"; } > "$work/Caddyfile"
            "${run[@]}" -v "$work/Caddyfile:/etc/caddy/Caddyfile:ro" "$CADDY_IMAGE" >/dev/null ;;
        traefik)
            local from=(-v /var/run/docker.sock:/var/run/docker.sock:ro "$TRAEFIK_IMAGE" --providers.docker=true)
            [ "$kind" = container ] || from=(-v "$stack/proxy:/dynamic:ro" "${from[@]}" --providers.file.filename=/dynamic/traefik.yml)
            [ -z "${HOPS:-}" ] || from+=(--entrypoints.websecure.forwardedheaders.trustedips=0.0.0.0/0)
            # Traefik's own default publishes every container that does not say no.
            "${run[@]}" "${from[@]}" --entrypoints.web.address=:80 --entrypoints.websecure.address=:443 >/dev/null ;;
        haproxy)
            { printf 'defaults\n    log stdout format raw local0\n'; sed 's/<address of this machine>/172.17.0.1/' "$stack/proxy/haproxy.cfg"; } > "$work/haproxy.cfg"
            "${run[@]}" -v "$work/haproxy.cfg:/usr/local/etc/haproxy/haproxy.cfg:ro" -v "$work/certs:/etc/haproxy/certs:ro" "$HAPROXY_IMAGE" >/dev/null ;;
    esac
}

flags() {
    case $kind in
        container) echo "--proxy container --proxy-network edge" ;;
        remote) echo "--proxy remote --listen 172.17.0.1 --trusted-proxies 172.31.9.2" ;;
        all) echo "--proxy remote --listen 0.0.0.0 --listen-on-all --trusted-proxies 172.31.9.2" ;;
        *) echo "--proxy $kind" ;;
    esac
}
init() {
    # shellcheck disable=SC2046
    dist/harmony-deploy init --dir "$stack" --yes --engine docker --domain "$DOMAIN" --web-host "$WEB" \
        --admin-email admin@example.org --image "$HARMONY_IMAGE" --public-ips 127.0.0.1 $(flags) --proxy-software "$software" --proxy-hops "${HOPS:-1}" "$@"
}
# A certificate as certbot keeps it, with links, for the TURN server.
renew() { # number
    mkdir -p "$work/le/archive/turn" "$work/le/live/turn"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=turn.$DOMAIN/serialNumber=$1" \
        -keyout "$work/le/archive/turn/privkey$1.pem" -out "$work/le/archive/turn/fullchain$1.pem" 2>/dev/null
    chmod 600 "$work/le/archive/turn/privkey$1.pem"
    for f in privkey fullchain; do ln -sf "../../archive/turn/$f$1.pem" "$work/le/live/turn/$f.pem"; done
}
turn_has() { openssl s_client -connect 127.0.0.1:5349 </dev/null 2>/dev/null | openssl x509 -noout -subject | grep "serialNumber *= *$1" >/dev/null; }
from() { # address, port and path, what for
    docker run --rm --network far --ip "$1" --entrypoint wget "$CADDY_IMAGE" -q -T 5 -O /dev/null "http://172.17.0.1:$2" 2>/dev/null
}
only_the_proxy() {
    for to in 8080/readyz 1411/healthz; do
        ! from 172.31.9.3 "$to" || fail "another machine reaches $to"
        wait_until "the proxy at $to" from 172.31.9.2 "$to"
    done
}
# As the steps say: the rules first, then the start.
start_behind_firewall() {
    # A stack that runs has its rules already: with the same ones it is not held back, and with
    # another address the old ones would still be there. So it goes first.
    (cd "$stack" && docker compose down) >/dev/null 2>&1
    iptables -F DOCKER-USER
    if init --up "$@" > "$work/init.log" 2>&1; then fail "it started without the firewall"; fi
    grep -- "--firewall-ready" "$work/init.log" >/dev/null || { tail "$work/init.log" >&2; fail "init"; }
    ! from 172.31.9.3 8080/readyz || fail "the port is open before the rules"
    grep -o 'iptables -I DOCKER-USER .*' "$work/init.log" > "$work/rules.sh"
    [ "$(wc -l < "$work/rules.sh")" = 4 ] || fail "firewall rules"
    sh -e "$work/rules.sh"
    init --up --firewall-ready "$@" > "$work/init.log" 2>&1 || return 1
    only_the_proxy
    # Without them it would get through, or this shows nothing.
    iptables -F DOCKER-USER
    from 172.31.9.3 8080/readyz || fail "the firewall test shows nothing"
    sh -e "$work/rules.sh"
    only_the_proxy
    echo "ok: $kind:$software: the printed firewall rules let only the proxy in, and it does not start before them"
}

kind=caddy software=caddy
dist/harmony-deploy init --dir "$stack" --yes --engine docker --domain "$DOMAIN" --web-host "$WEB" \
    --admin-email admin@example.org --image "$HARMONY_IMAGE" --public-ips 127.0.0.1 --up > "$work/init.log" 2>&1 ||
    { tail -30 "$work/init.log" >&2; fail "the bundled Caddy"; }
echo "ok: started with the bundled Caddy"

for entry in $CHOICE; do
    kind=${entry%%:*} software=${entry#*:}
    docker rm -fv proxy echo >/dev/null 2>&1 || true
    extra=(--turn-certificate none)
    if [ "$entry" = host:nginx ]; then
        renew 1
        extra=(--turn-certificate "$work/le/live/turn/fullchain.pem" --turn-key "$work/le/live/turn/privkey.pem")
    fi
    start=(init --up)
    case $kind in remote | all) start=(start_behind_firewall) ;; esac
    "${start[@]}" "${extra[@]}" > "$work/start.log" || { tail -30 "$work/init.log" "$work/start.log" >&2; fail "init"; }
    grep "^ok" "$work/start.log" || true
    if [ "$software" = cloudflared ]; then
        # Without an account: the program itself says which rule a request gets.
        rule() { docker run --rm -v "$stack/proxy:/p:ro" "$CLOUDFLARED_IMAGE" tunnel --config /p/cloudflared.yml ingress rule "$1" 2>&1; }
        for path in /setup /signup/setup /api/signup/setup /API//signup/setup/x /api/signup/%73etup; do
            rule "https://$AUTH$path" | grep http_status:404 >/dev/null || fail "$path is open"
        done
        rule "https://$AUTH/authorize" | grep 127.0.0.1:1411 >/dev/null || fail "sign-in"
        rule "https://$WEB/" | grep 127.0.0.1:8080 >/dev/null || fail "web client"
        rule "https://$DOMAIN/.well-known/polyproto-core" | grep 127.0.0.1:8080 >/dev/null || fail "discovery"
        rule "https://$DOMAIN/" | grep http_status:404 >/dev/null || fail "the domain itself"
        echo "ok: $kind:$software: the rules (no tunnel was made)"
        continue
    fi
    start_proxy
    wait_until "https://$WEB/readyz" https -fsS "https://$WEB/readyz"
    https -fsS "https://$WEB/" | grep Harmony >/dev/null || fail "no web client"
    wait_until "Pocket ID" https -fsS "https://$AUTH/.well-known/openid-configuration"
    [ "$(https -fsS "https://$AUTH/.well-known/openid-configuration" | json "d['issuer']")" = "https://$AUTH" ] || fail "issuer"
    https -fsS "https://$AUTH/login" | grep -i "<html" >/dev/null || fail "no sign-in page"
    wait_until "discovery on the domain" https -fsS "https://$DOMAIN/.well-known/polyproto-core"
    https -fsS "https://$DOMAIN/.well-known/polyproto-core" | grep "\"$WEB/.p2/core/\"" >/dev/null || fail "discovery"
    status=$(https --http1.1 -s -o /dev/null -w '%{http_code}' --max-time 5 -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
        -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' "https://$WEB$GATEWAY" || true)
    [ "$status" = 101 ] || fail "WebSocket: $status"
    echo "ok: $kind:$software: web client, sign-in, WebSocket, and the way from the domain"

    if [ "$software" = traefik ]; then
        # The names Traefik makes up for containers it finds. It has read them: our own work.
        for name in harmony pocket-id postgres coturn "$PROJECT-server" "$PROJECT-pocket-id"; do
            for scheme in http https; do
                code=$(curl -k -s --max-time 10 -o /dev/null -w '%{http_code}' -H "Host: $name-$PROJECT" "$scheme://$at/api/signup/setup" || true)
                [ "$code" = 404 ] || fail "Traefik publishes $name on its own: $code"
            done
        done
        echo "ok: $kind:$software: nothing is published past our rules"
    fi
    if [ "$entry" = host:nginx ]; then
        wait_until "TURN over TLS with the certificate from files" turn_has 1
        renew 2
        wait_until "TURN over TLS with the renewed certificate" turn_has 2
        echo "ok: $kind:$software: TURN over TLS with certificate files, also after a renewal"
    fi

    (cd "$stack" && docker compose stop -t 5) >/dev/null 2>&1
    case $kind in
        container) where=(--network edge --network-alias "$PROJECT-server" --network-alias "$PROJECT-pocket-id") ;;
        remote | all) where=(-p 172.17.0.1:8080:8080 -p 172.17.0.1:1411:1411) ;;
        *) where=(-p 127.0.0.1:8080:8080 -p 127.0.0.1:1411:1411) ;;
    esac
    docker run -d --name echo "${where[@]}" -v "$work/echo.py:/echo.py:ro" "$ECHO_IMAGE" python3 -u /echo.py >/dev/null
    # Traefik's labels are gone with the containers, so the copy carries them.
    if [ "$entry" = container:traefik ]; then
        docker rm -f echo >/dev/null
        for s in server pocket-id; do
            docker inspect "$(cd "$stack" && docker compose ps -aq "$PROJECT-$s")" --format '{{json .Config.Labels}}' |
                json "'\n'.join(k+'='+v for k,v in d.items() if k.startswith('traefik'))" > "$work/labels-$s"
            docker run -d --name "echo-$s" --network edge --label-file "$work/labels-$s" -v "$work/echo.py:/echo.py:ro" "$ECHO_IMAGE" python3 -u /echo.py >/dev/null
        done
    fi
    for name in "$WEB" "$AUTH"; do
        is_echo() { https -fsS "https://$name/x" | grep '"echo"' >/dev/null; }
        wait_until "the echo behind $name" is_echo
        https -fsS -H "X-Forwarded-For: $FAKE" -H "X-Real-IP: $FAKE" -H "X-Forwarded-Proto: http" -H "Forwarded: for=$FAKE" "https://$name/x" > "$work/echo.json"
        python3 - "$name" "$FAKE" "$work/echo.json" <<'PY' || fail "forwarded headers of $name: $(cat "$work/echo.json")"
import ipaddress, json, sys
name, fake, file = sys.argv[1:]
h = json.load(open(file))["headers"]
get = lambda k: [v for n, v in h if n == k]
assert get("host") == [name], "host"
xff = get("x-forwarded-for")
assert len(xff) == 1 and fake not in xff[0], "x-forwarded-for"
ipaddress.ip_address(xff[0])
assert get("x-forwarded-proto") == ["https"], "x-forwarded-proto"
PY
    done
    head -c 31457280 /dev/zero > "$work/large"
    [ "$(https -fsS --data-binary "@$work/large" "https://$WEB/upload" | json "d['bytes']")" = 31457280 ] || fail "a large upload"
    for path in /setup /setup/ /signup/setup /api/signup/setup /api/signup/setup/ //api//signup/setup /API/signup/setup \
        /api/signup/%73etup /api%2Fsignup%2fsetup /x/../api/signup/setup; do
        code=$(https -s --path-as-is -o "$work/closed" -w '%{http_code}' -d '{}' "https://$AUTH$path")
        # A program that refuses such a path altogether is fine too.
        case $code in 404 | 400) ;; *) fail "$path answers $code: $(head -c 300 "$work/closed")" ;; esac
    done
    echo "ok: $kind:$software: a large upload arrives, a made-up address does not, Pocket ID's setup is closed"
    case $software in caddy | nginx | haproxy | nginx-proxy-manager | traefik)
        # Another proxy before this one adds what it sees to what the visitor sent.
        docker rm -f proxy >/dev/null
        HOPS=2 init > "$work/init.log" 2>&1 || fail "init with two proxies"
        HOPS=2 start_proxy
        for name in "$WEB" "$AUTH"; do
            wait_until "the echo behind $name and two proxies" is_echo
            xff=$(https -fsS -H "X-Forwarded-For: $FAKE, 198.51.100.7" "https://$name/x" | json "[v for k,v in d['headers'] if k=='x-forwarded-for']")
            case $name:$software:$xff in
                "$AUTH":traefik:*) ;; # It cannot pick one entry; the steps say so.
                "$AUTH":*) [ "$xff" = "['198.51.100.7']" ] || fail "Pocket ID behind two proxies: $xff" ;;
                *) python3 -c "import sys; e=','.join(eval(sys.argv[1])).split(','); assert e[-2].strip()=='198.51.100.7'" "$xff" || fail "Harmony behind two proxies: $xff" ;;
            esac
        done
        echo "ok: $kind:$software: the visitor's address behind two proxies"
    esac
    docker rm -fv echo echo-server echo-pocket-id proxy >/dev/null 2>&1 || true
    # The next kind finds it running.
    (cd "$stack" && docker compose up -d) > "$work/up.log" 2>&1 || { tail "$work/up.log" >&2; fail "starting it again"; }
done
echo "proxy smoke test passed"
