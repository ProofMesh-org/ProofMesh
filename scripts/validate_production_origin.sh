#!/usr/bin/env bash
# The public production origin is supplied by the organization Actions variable.
set -euo pipefail
origin="${PROOFMESH_PRODUCTION_ORIGIN:-}"
if [[ ! "$origin" =~ ^https://([A-Za-z0-9.-]+)(:([0-9]{1,5}))?$ ]]; then
  echo "ERROR: PROOFMESH_PRODUCTION_ORIGIN must be a bare HTTPS DNS origin" >&2
  exit 1
fi
host="${BASH_REMATCH[1]}"
port="${BASH_REMATCH[3]}"
label='[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?'
if [[ ! "$host" =~ ^${label}(\.${label})+$ ]]; then
  echo "ERROR: PROOFMESH_PRODUCTION_ORIGIN must have at least two valid DNS labels" >&2
  exit 1
fi
if [[ -n "$port" ]] && (( 10#$port < 1 || 10#$port > 65535 )); then
  echo "ERROR: PROOFMESH_PRODUCTION_ORIGIN port is out of range" >&2
  exit 1
fi
