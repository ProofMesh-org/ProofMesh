#!/bin/sh
set -eu

# The participant image contains the pinned Lean project. Supplying the
# baseline here enables the independent Verifier's data-only remote payload
# path while keeping executable and workspace paths local to this container.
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

export PM_VERIFY_LEAN_MEMORY_MB="${PM_VERIFY_LEAN_MEMORY_MB:-1024}"
exec /opt/proofmesh/pm-worker "$@"
