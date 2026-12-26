#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# scripts/smoke.sh with docker compose, on a machine that only has podman: in a throwaway
# privileged container with a docker of its own. Nothing is published, and all of it is removed
# again. Environment: HARMONY_IMAGE (a local server image), SMOKE_STORAGE, SMOKE_SCRIPT (another
# script to run there) with SMOKE_IMAGES (what else it needs) and SMOKE_PROXY.

set -euo pipefail

cd "$(dirname "$0")/.."
DIND=docker.io/library/docker:29.9.3-dind
IMAGE=${HARMONY_IMAGE:-localhost/harmony-server:dev}
name=harmony-deploy-docker-$$
trap 'podman rm -f -v "$name" >/dev/null 2>&1 || true' EXIT

podman run -d --privileged --name "$name" --tmpfs /var/tmp -v "$PWD":/src:ro --security-opt label=disable \
    "$DIND" >/dev/null
deadline=$((SECONDS + 60))
until podman exec "$name" docker info >/dev/null 2>&1; do
    if [ "$SECONDS" -ge "$deadline" ]; then
        podman logs --tail 20 "$name" >&2
        echo "docker does not start inside podman" >&2
        exit 1
    fi
    sleep 1
done
podman exec "$name" docker version --format 'docker {{.Server.Version}}'
podman exec "$name" docker compose version
podman exec "$name" apk add -q bash curl python3 openssl findutils coreutils
mapfile -t images < <(sed -n 's/^pub const [A-Z_]*: &str = "\(.*[/].*:.*\)";/\1/p' src/render.rs)
# shellcheck disable=SC2206
images+=(${SMOKE_IMAGES:-})
for image in "$IMAGE" "${images[@]}"; do
    podman image exists "$image" || podman pull -q "$image" >/dev/null
    podman save "$image" | podman exec -i "$name" docker load
done
if [ -n "${FED_PROBE:-}" ]; then podman cp "$FED_PROBE" "$name":/fed_probe; fi
podman exec ${FED_PROBE:+-e FED_PROBE=/fed_probe} -e ENGINE=docker -e HARMONY_IMAGE="$IMAGE" -e SMOKE_STORAGE="${SMOKE_STORAGE:-bind}" \
    -e HARMONY_NEW="${HARMONY_NEW:-$IMAGE}" -e SMOKE_PROXY="${SMOKE_PROXY:-}" "$name" bash "/src/${SMOKE_SCRIPT:-scripts/smoke.sh}"
