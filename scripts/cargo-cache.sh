#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: Apache-2.0 OR MIT
#
# Runs a command that builds into a cargo cache volume (the Makefiles do, for every cargo step):
#   scripts/cargo-cache.sh VOLUME NAME=DIR... -- COMMAND...
# - One at a time per volume: a lock is held while the command runs.
# - Keeps the volume bounded: cargo never removes old artifacts, so a volume of CACHE_MAX_GB
#   (default 30) or more is removed first, unless a container is using it.
# - Every worktree is mounted at the same path and cargo goes by file times, so after another
#   checkout built here it would silently reuse that one's build. The volume notes which DIR built
#   last as NAME; when it is not this one, the sources are touched. While a container that does not
#   take the lock uses the volume for another checkout, it waits.
# Environment: PODMAN, IMAGE (any image with sh and du), CACHE_MAX_GB, CACHE_WAIT (seconds to wait
# for the volume, default 3600).
set -euo pipefail
PODMAN=${PODMAN:-$(command -v podman >/dev/null 2>&1 && echo podman || echo distrobox-host-exec podman)}
IMAGE=${IMAGE:-localhost/harmony-dev}
vol=${1:?volume}; shift
max=${CACHE_MAX_GB:-30}
wait=${CACHE_WAIT:-3600}

notes=()
while [ $# -gt 0 ] && [ "$1" != -- ]; do
    dir=$(cd "${1#*=}" && pwd -P)
    notes+=("${1%%=*}=$dir"); shift
done
[ "${1:-}" = -- ] && shift && [ $# -gt 0 ] || { echo "cargo-cache: no command" >&2; exit 2; }
# A step inside a step that already holds this volume.
[ "${HARMONY_CACHE_HELD:-}" != "$vol" ] || exec "$@"

# Podman must not inherit the lock: a process it leaves behind would hold it for ever.
pod() { $PODMAN "$@" 9>&-; }
deadline=$((SECONDS + wait))
if command -v flock >/dev/null 2>&1; then
    locks=${XDG_RUNTIME_DIR:-$HOME/.cache}/harmony-locks
    mkdir -p "$locks"
    exec 9>"$locks/cargo-$vol"
    if ! flock -n 9; then
        echo "cargo cache $vol: waiting for another build to finish" >&2
        flock -w "$wait" 9 || { echo "cargo cache $vol: still in use after $wait s, giving up" >&2; exit 1; }
    fi
else
    echo "warning: no flock: don't build from two checkouts at once" >&2
fi

# Prints the size in GB, then the folders whose note is another; with "write", notes them.
note() {
    pod run --rm --security-opt label=disable -v "$vol":/c "$IMAGE" sh -ec '
        mode=$1; shift
        echo $(($(du -sk /c | cut -f1) / 1048576))
        mkdir -p /c/.harmony-built-from
        for n in "$@"; do
            f=/c/.harmony-built-from/${n%%=*} dir=${n#*=}
            [ "$(cat "$f" 2>/dev/null)" = "$dir" ] && continue
            echo "$dir"
            [ "$mode" != write ] || echo "$dir" >"$f"
        done' sh "$1" "${notes[@]}"
}

while :; do
    out=$(note read)
    users=$(pod ps -q --filter "volume=$vol")
    { [ -n "$users" ] && [[ $out == *$'\n'* ]]; } || break
    if [ "$SECONDS" -ge "$deadline" ]; then
        echo "cargo cache $vol: a container ($(echo $users)) is using it for another checkout, giving up after $wait s" >&2
        exit 1
    fi
    echo "cargo cache $vol: waiting for a container that uses it for another checkout" >&2
    sleep 10
done

gb=${out%%$'\n'*}
if [ "$gb" -ge "$max" ]; then
    if [ -z "$users" ] && pod volume rm "$vol" >/dev/null; then
        echo "cargo cache $vol: $gb GB, removed (limit $max GB)"
        out=$(note read)
    else
        echo "cargo cache $vol: $gb GB, over $max GB but in use: kept" >&2
    fi
fi
if [[ $out == *$'\n'* ]]; then
    # Touch first, note after: a touch that fails must be tried again next time.
    while IFS= read -r dir; do
        echo "cargo cache $vol: last built from another checkout, touching the sources of $dir"
        (
            cd "$dir" || exit 1
            paths=()
            for p in Cargo.toml build.rs crates interop vendor src tests examples; do
                [ ! -e "$p" ] || paths+=("$p")
            done
            [ ${#paths[@]} -gt 0 ] && find "${paths[@]}" -type f -print0 | xargs -0 -r touch
        ) || { echo "cargo cache $vol: could not touch the sources of $dir" >&2; exit 1; }
    done < <(tail -n +2 <<<"$out")
    note write >/dev/null
fi

rc=0
HARMONY_CACHE_HELD=$vol "$@" 9>&- || rc=$?
exit "$rc"
