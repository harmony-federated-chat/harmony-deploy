#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# The generated proxy snippets, each in the program it is for, in front of a real stack. The same
# stack goes from one kind of proxy to the next. For each: the web client and sign-in through
# their names, WebSocket, and the way to the server from the domain itself. Then a server that
# repeats what it gets takes the place of Harmony and Pocket ID, and shows that large uploads
# arrive, that Pocket ID's setup is closed, and that a visitor cannot make up an address.
#
# Takes ports 80 and 443 and makes networks, so it runs in the throwaway docker of `make
# smoke-proxy`. Environment: HARMONY_IMAGE, SMOKE_PROXY (a choice of the list below).

set -euo pipefail

cd "$(dirname "$0")/.."
[ -f /.dockerenv ] || [ -f /run/.containerenv ] || { echo "run this with: make smoke-proxy" >&2; exit 1; }
CHOICE=${SMOKE_PROXY:-container:nginx-proxy-manager container:traefik container:caddy container:nginx host:nginx host:traefik host:caddy remote:haproxy tunnel:cloudflared}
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
    docker run -d --name proxy --network edge --network-alias "$WEB" -p 80:80 -p 443:443 -p 81:81 -v /data -v /etc/letsencrypt \
        -e INITIAL_ADMIN_EMAIL=a@example.org -e INITIAL_ADMIN_PASSWORD=smoke-proxy-1 "$NPM_IMAGE" >/dev/null
    npm_token=
    wait_until "the web page of Nginx Proxy Manager" npm_api POST tokens --json '{"identity":"a@example.org","secret":"smoke-proxy-1"}'
    npm_token=$(npm_api POST tokens --json '{"identity":"a@example.org","secret":"smoke-proxy-1"}' | json "d['token']")
    cert=$(npm_api POST nginx/certificates --json '{"provider":"other","nice_name":"smoke"}' | json "d['id']")
    npm_api POST "nginx/certificates/$cert/upload" -F "certificate=@$work/cert.pem" -F "certificate_key=@$work/key.pem" >/dev/null
    # Exactly what the printed steps say.
    npm_host "$WEB" "$PROJECT-server" 8080 npm-chat.conf
    npm_host "$AUTH" "$PROJECT-pocket-id" 1411 npm-auth.conf
    npm_host "$DOMAIN" 127.0.0.1 9 npm-domain.conf
}
npm_host() {
    python3 - "$@" "$cert" "$stack/proxy/$4" > "$work/host.json" <<'PY'
import json, sys
name, to, port, _, cert, file = sys.argv[1:]
print(json.dumps({"domain_names": [name], "forward_scheme": "http", "forward_host": to, "forward_port": int(port),
    "allow_websocket_upgrade": True, "caching_enabled": False, "block_exploits": False, "certificate_id": int(cert),
    "ssl_forced": True, "http2_support": True, "advanced_config": open(file).read(), "locations": [], "access_list_id": 0,
    "meta": {}}))
PY
    id=$(npm_api POST nginx/proxy-hosts --json "@$work/host.json" | json "d['id']")
    state=$(npm_api GET "nginx/proxy-hosts/$id" | json "d['meta'].get('nginx_online'), d['meta'].get('nginx_err')")
    case $state in *True*) ;; *) fail "Nginx Proxy Manager does not take $4: $state" ;; esac
}
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

start_proxy() {
    local net=(--network host)
    case $kind in
        container) net=(--network edge --network-alias "$WEB" -p 80:80 -p 443:443) ;;
        remote) net=(--network far --ip 172.31.9.2 -p 80:80 -p 443:443) ;;
    esac
    local run=(docker run -d --name proxy --add-host "$WEB:127.0.0.1" "${net[@]}")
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
            local from=(-v /var/run/docker.sock:/var/run/docker.sock:ro "$TRAEFIK_IMAGE" --providers.docker=true --providers.docker.exposedbydefault=false)
            [ "$kind" = container ] || from=(-v "$stack/proxy:/dynamic:ro" "$TRAEFIK_IMAGE" --providers.file.filename=/dynamic/traefik.yml)
            "${run[@]}" "${from[@]}" --entrypoints.websecure.address=:443 >/dev/null ;;
        haproxy)
            { printf 'defaults\n    log stdout format raw local0\n'; cat "$stack/proxy/haproxy.cfg"; } > "$work/haproxy.cfg"
            "${run[@]}" -v "$work/haproxy.cfg:/usr/local/etc/haproxy/haproxy.cfg:ro" -v "$work/certs:/etc/haproxy/certs:ro" "$HAPROXY_IMAGE" >/dev/null ;;
    esac
}

flags() {
    case $kind in
        container) echo "--proxy container --proxy-network edge" ;;
        remote) echo "--proxy remote --listen 172.17.0.1 --trusted-proxies 172.31.9.2" ;;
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
firewall_check() {
    grep -o 'iptables .*DOCKER-USER.*' "$work/init.log" > "$work/rules.sh"
    [ "$(wc -l < "$work/rules.sh")" = 4 ] || fail "firewall rules"
    from() { docker run --rm --network far --ip "$1" --entrypoint wget "$CADDY_IMAGE" -q -T 5 -O /dev/null "http://172.17.0.1:$2$3"; }
    from 172.31.9.3 8080 /readyz || fail "without the rules another machine should reach the port, or this test shows nothing"
    sh "$work/rules.sh"
    for port in "8080 /readyz" "1411 /healthz"; do
        # shellcheck disable=SC2086
        ! from 172.31.9.3 $port 2>/dev/null || fail "another machine reaches port $port"
        # shellcheck disable=SC2086
        from 172.31.9.2 $port || fail "the firewall rules keep the proxy out: $port"
    done
    echo "ok: $kind:$software: the printed firewall rules let only the proxy in"
}

for entry in $CHOICE; do
    kind=${entry%%:*} software=${entry#*:}
    docker rm -fv proxy echo >/dev/null 2>&1 || true
    extra=(--turn-certificate none)
    if [ "$entry" = host:nginx ]; then
        renew 1
        extra=(--turn-certificate "$work/le/live/turn/fullchain.pem" --turn-key "$work/le/live/turn/privkey.pem")
    fi
    init --up "${extra[@]}" > "$work/init.log" 2>&1 || { tail -30 "$work/init.log" >&2; fail "init"; }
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
    [ "$kind" != remote ] || firewall_check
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

    if [ "$entry" = host:nginx ]; then
        wait_until "TURN over TLS with the certificate from files" turn_has 1
        renew 2
        wait_until "TURN over TLS with the renewed certificate" turn_has 2
        echo "ok: $kind:$software: TURN over TLS with certificate files, also after a renewal"
    fi

    (cd "$stack" && docker compose stop -t 5) >/dev/null 2>&1
    case $kind in
        container) where=(--network edge --network-alias "$PROJECT-server" --network-alias "$PROJECT-pocket-id") ;;
        remote) where=(-p 172.17.0.1:8080:8080 -p 172.17.0.1:1411:1411) ;;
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
    case $software in caddy | nginx | haproxy)
        # Another proxy before this one adds what it sees to what the visitor sent.
        docker rm -f proxy >/dev/null
        HOPS=2 init > "$work/init.log" 2>&1 || fail "init with two proxies"
        start_proxy
        for name in "$WEB" "$AUTH"; do
            wait_until "the echo behind $name and two proxies" is_echo
            xff=$(https -fsS -H "X-Forwarded-For: $FAKE, 198.51.100.7" "https://$name/x" | json "[v for k,v in d['headers'] if k=='x-forwarded-for']")
            case $name:$software:$xff in
                "$AUTH":caddy:*) ;; # Caddy cannot pick one entry; the steps say so.
                "$AUTH":*) [ "$xff" = "['198.51.100.7']" ] || fail "Pocket ID behind two proxies: $xff" ;;
                *) python3 -c "import sys; e=','.join(eval(sys.argv[1])).split(','); assert e[-2].strip()=='198.51.100.7'" "$xff" || fail "Harmony behind two proxies: $xff" ;;
            esac
        done
        echo "ok: $kind:$software: the visitor's address behind two proxies"
    esac
    docker rm -fv echo echo-server echo-pocket-id proxy >/dev/null 2>&1 || true
done
echo "proxy smoke test passed"
