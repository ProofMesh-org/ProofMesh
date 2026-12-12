#!/bin/sh
set -eu
install_proofmesh() (
    umask 077
    python3 -c 'import sys; sys.exit(sys.version_info < (3,11))' || { echo 'Python 3.11+ required.' >&2; exit 1; }
    origin='__ORIGIN__'
    artifacts=$origin
    case "$origin" in
        __*) origin=https://proofmesh.dwknowledge.cloud
             artifacts=https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist ;;
    esac
    dir="$HOME/.local/share/ProofMesh/v3-dev"
    mkdir -p "$dir"
    tmp=$(mktemp "$dir/.client-XXXXXXXX")
    trap 'rm -f "$tmp"' EXIT
    curl -fsS --max-time 120 -o "$tmp" "$artifacts/client.pyz"
    digest=$(curl -fsS --max-time 30 "$artifacts/client.pyz.sha256")
    python3 -I -c 'import hashlib,sys
with open(sys.argv[1],"rb") as f:
    if hashlib.file_digest(f,"sha256").hexdigest() != sys.argv[2].strip():
        sys.exit("client.pyz checksum mismatch")' "$tmp" "$digest"
    if [ ! -t 0 ]; then
        if (: </dev/tty) 2>/dev/null; then
            exec </dev/tty
        elif [ "$#" -eq 0 ]; then
            echo 'No terminal. Specify roles, e.g. sh -s -- prover researcher' >&2
            exit 2
        fi
    fi
    python3 -I -X utf8 "$tmp" login --publish --url "$origin" --install "$@"
)
install_proofmesh "$@"
