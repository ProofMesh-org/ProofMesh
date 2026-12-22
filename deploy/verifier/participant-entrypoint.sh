#!/bin/sh
set -eu

# Keep repeated Lean crashes from filling the container's writable layer.
# Both limits are inherited by pm-worker and its children, including under docker run.
ulimit -c 0

# The participant image contains the pinned Lean project. Supplying the
# baseline here enables the independent Verifier's data-only remote payload
# path while keeping executable and workspace paths local to this container.
# When PM_VERIFY_PLANS is set (volunteer draft worker using local plan files),
# do not export PM_VERIFY_LEAN_* defaults so pm-worker stays strictly in
# local-plan mode and never falls back to POST /v1/payload.
if [ -z "${PM_VERIFY_PLANS:-}" ]; then
    export PM_VERIFY_LEAN_BIN="${PM_VERIFY_LEAN_BIN:-/opt/lean/bin/lean}"
    export PM_VERIFY_LAKE_BIN="${PM_VERIFY_LAKE_BIN:-/opt/lean/bin/lake}"
    export PM_VERIFY_LEAN_DIR="${PM_VERIFY_LEAN_DIR:-/project}"
    export PM_VERIFY_LEAN_TOOLCHAIN="${PM_VERIFY_LEAN_TOOLCHAIN:-$(cat /project/lean-toolchain)}"

    if [ -z "${PM_VERIFY_LAKE_MANIFEST_SHA256:-}" ]; then
        PM_VERIFY_LAKE_MANIFEST_SHA256="$(sha256sum /project/lake-manifest.json | awk '{print $1}')"
        export PM_VERIFY_LAKE_MANIFEST_SHA256
    fi

    if [ -z "${PM_VERIFY_PROJECT_REVISION:-}" ]; then
        PM_VERIFY_PROJECT_REVISION="$(sha256sum /project/lake-manifest.json | awk '{print substr($1, 1, 40)}')"
        export PM_VERIFY_PROJECT_REVISION
    fi

    export PM_VERIFY_LEAN_MEMORY_MB="${PM_VERIFY_LEAN_MEMORY_MB:-8192}"
fi
exec /opt/proofmesh/pm-worker "$@"
