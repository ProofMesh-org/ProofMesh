#!/bin/sh
set -eu
install_proofmesh() (
    umask 077
    py=
    for c in python3 python3.14 python3.13 python3.12 python3.11; do
        if command -v "$c" >/dev/null 2>&1 && "$c" -c 'import sys; sys.exit(sys.version_info < (3,11))' 2>/dev/null; then py=$c; break; fi
    done
    [ -n "$py" ] || { echo 'Python 3.11+ required.' >&2; exit 1; }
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
    fetch() {
        rc=0
        if [ -n "$2" ]; then
            curl -fsS --compressed --connect-timeout 10 --max-time "$1" -o "$2" "$3" || rc=$?
        else
            curl -fsS --compressed --connect-timeout 10 --max-time "$1" "$3" || rc=$?
        fi
        if [ "$rc" -eq 0 ]; then return 0; fi
        case "$rc" in
            5|6|7|28|35|52|56)
                if [ -n "${HTTPS_PROXY:-}${https_proxy:-}${HTTP_PROXY:-}${http_proxy:-}${ALL_PROXY:-}${all_proxy:-}" ]; then
                    printf '[ProofMesh] proxy download failed (curl %s), retrying direct...\n' "$rc" >&2
                    if [ -n "$2" ]; then
                        curl -fsS --compressed --noproxy '*' --connect-timeout 10 --max-time "$1" -o "$2" "$3"
                    else
                        curl -fsS --compressed --noproxy '*' --connect-timeout 10 --max-time "$1" "$3"
                    fi
                    return $?
                fi ;;
        esac
        return "$rc"
    }
    fetch 120 "$tmp" "$artifacts/client.pyz"
    digest=$(fetch 30 "" "$artifacts/client.pyz.sha256")
    "$py" -I -c 'import hashlib,sys
with open(sys.argv[1],"rb") as f: hashlib.file_digest(f,"sha256").hexdigest()==sys.argv[2].strip() or sys.exit("client.pyz checksum mismatch")' "$tmp" "$digest"
    if [ ! -t 0 ]; then
        if (: </dev/tty) 2>/dev/null; then exec </dev/tty
        elif [ "$#" -eq 0 ]; then echo 'No terminal. Specify roles, e.g. sh -s -- prover researcher' >&2; exit 2
        fi
    fi
    "$py" -I -X utf8 "$tmp" login --publish --url "$origin" --install "$@"
)
install_proofmesh "$@"
