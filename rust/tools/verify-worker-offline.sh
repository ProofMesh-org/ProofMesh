#!/usr/bin/env bash
# Build on Linux, then run only the compiled HTTP fixtures and PG16 in a fresh container.
set -euo pipefail
cd "$(dirname "$0")/../.."
image=${1:-docker.io/library/postgres:16}
podman image inspect --format '{{.Digest}} {{.Architecture}}' "$image"
binary=$(cargo test --offline --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host \
    --no-run --message-format=json | jq -er -s '
    [.[] | select(.reason == "compiler-artifact" and .target.name == "pm-host" and .profile.test and .executable != null) | .executable]
    | if length == 1 then .[0] else error("expected one pm-host test executable") end')
container=$(podman create --pull=never --network=none --read-only --cap-drop=all \
    --security-opt=no-new-privileges --user postgres --tmpfs /tmp:rw,mode=1777,size=512m \
    --entrypoint /bin/sh "$image" -ec '
    for tool in python python3; do
        if command -v "$tool" >/dev/null; then echo "unexpected interpreter: $tool" >&2; exit 1; fi
    done
    postgres --version | grep "PostgreSQL) 16\."
    umask 077
    password=$(od -An -N24 -tx1 /dev/urandom | tr -d " \n")
    printf "%s\n" "$password" > /tmp/pw
    initdb -D /tmp/db -A scram-sha-256 --pwfile=/tmp/pw --no-locale -E UTF8 >/dev/null
    rm /tmp/pw
    pg_ctl -D /tmp/db -l /tmp/server.log -o "-k /tmp -h 127.0.0.1" -w start
    export PROOFMESH_DATABASE_URL="postgresql://postgres:$password@127.0.0.1/postgres"
    export PROOFMESH_REQUIRE_PG_TEST=1
    /worker-http-tests rust_worker_offline_receipt_pg16 rust_worker_inventory_http_pg16 --test-threads=1 > /tmp/result || { grep "^test .* FAILED" /tmp/result || true; exit 1; }
    cat /tmp/result
    grep -q "rust_worker_offline_receipt_pg16 \.\.\. ok" /tmp/result
    grep -q "rust_worker_inventory_http_pg16 \.\.\. ok" /tmp/result
    pg_ctl -D /tmp/db -m fast -w stop
')
trap 'podman rm --force --volumes "$container" >/dev/null' EXIT
podman cp "$binary" "$container:/worker-http-tests"
podman start --attach "$container"
test "$(podman inspect --format '{{.State.ExitCode}}' "$container")" = 0
