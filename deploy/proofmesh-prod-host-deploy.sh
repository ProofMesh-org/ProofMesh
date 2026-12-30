#!/usr/bin/env bash
# Retired legacy forced-command receiver for ProofMesh production Host deploys.
#
# Per DEC-14 Option A (C-049 / BLIND-J5-05), production Host deploys are unified
# onto `.github/workflows/production.yml` and `deploy/production/receive.py`
# (`/usr/local/libexec/proofmesh-production-receive`).
#
# This wrapper fails closed on legacy bare-SHA invocations (exit 2) and ONLY
# forwards validated `receive.py` protocol commands (`status`, `origin-v1 <https-origin>`,
# `host <40hex> <40hex>`, `assets <40hex> <40hex>`) to `PM_PRODUCTION_RECEIVE_BIN`
# so any SSH `authorized_keys` forced-command entry still pointing here safely
# delegates to `receive.py` without extracting tarballs or touching `host-releases/`.
set -euo pipefail

RECEIVE_BIN="${PM_PRODUCTION_RECEIVE_BIN:-/usr/local/libexec/proofmesh-production-receive}"
cmd="${SSH_ORIGINAL_COMMAND:-$*}"
cmd="$(printf '%s' "$cmd" | tr -d '\r\n')"

if [[ "$cmd" == "status" || "$cmd" =~ ^origin-v1[[:space:]]+https://[A-Za-z0-9.-]+(:[0-9]+)?$ ]] \
   || [[ "$cmd" =~ ^(host|assets)[[:space:]]+[a-f0-9]{40}[[:space:]]+[a-f0-9]{40}$ ]]; then
  if [[ ! -x "$RECEIVE_BIN" ]]; then
    echo "Retired deploy receiver: canonical receiver not executable at ${RECEIVE_BIN}" >&2
    exit 2
  fi
  export SSH_ORIGINAL_COMMAND="$cmd"
  exec "$RECEIVE_BIN"
fi

cat >&2 <<'EOF'
Retired deploy receiver: deploy/proofmesh-prod-host-deploy.sh (and deploy-production-host.yml) has been retired.
Production Host deploys must run via .github/workflows/production.yml and deploy/production/receive.py
(SSH commands: "status", "origin-v1 <https-origin>", "host <prev40> <sha40>", or "assets <sha40> <sha40>").
EOF
exit 2
