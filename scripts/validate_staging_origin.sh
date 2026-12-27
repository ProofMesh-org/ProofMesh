#!/usr/bin/env bash
# The public staging origin is supplied by the organization Actions variable.
set -euo pipefail
origin="${PROOFMESH_STAGING_ORIGIN:-}"
if [[ ! "$origin" =~ ^https://([A-Za-z0-9.-]+)(:([0-9]{1,5}))?$ ]]; then
  echo "ERROR: PROOFMESH_STAGING_ORIGIN must be a bare HTTPS origin (no path or trailing slash)" >&2
  exit 1
fi
port="${BASH_REMATCH[3]}"
if [[ -n "$port" ]] && (( 10#$port < 1 || 10#$port > 65535 )); then
  echo "ERROR: PROOFMESH_STAGING_ORIGIN port is out of range" >&2
  exit 1
fi
