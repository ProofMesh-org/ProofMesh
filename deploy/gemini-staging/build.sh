#!/usr/bin/env bash
# Run from deploy/gemini-staging with Node 24 and Docker on Linux.
set -euo pipefail
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
npm ci --ignore-scripts --no-fund --no-audit
npm test
archive="${RUNNER_TEMP:-$stage}/gemini.tar.gz"
tar -czf "$archive" gateway.mjs smoke.mjs node_modules
mkdir -p "$stage/rootfs/srv/gemini" "$stage/secrets"
tar -xzf "$archive" -C "$stage/rootfs/srv/gemini"
export GEMINI_IMAGE=pm-staging/gemini:ci
docker build --network=none -t "$GEMINI_IMAGE" -f Dockerfile "$stage"
cp compose.yaml "$stage/"
export ORIGIN=https://gateway.invalid
cat >"$stage/gateway.env" <<ENV
ORIGIN=$ORIGIN
PUBLIC_CLIENT=1
CLIENT_ID=ci
REDIRECT_URI=https://oauth-redirect.googleusercontent.com/r/test
ENABLE_PROVER=1
ENV
compose=(docker compose -p "gemini-ci-$$" -f "$stage/compose.yaml")
trap '"${compose[@]}" down; rm -rf "$stage"' EXIT
"${compose[@]}" up --wait --wait-timeout 45
node smoke.mjs
