#!/usr/bin/env bash
# Mandatory force-upgrade of the online unified pm-verifier-server during a
# protected main push. Reuses the already-built, already-verified static musl
# binary from production-host-verifier-lanes (zero duplicate Rust build) and
# fails closed if verifier SSH credentials are not configured.
set -euo pipefail
[[ "$GITHUB_REPOSITORY" == ProofMesh-org/ProofMesh && "$GITHUB_REF" == refs/heads/main ]]
[[ "$GITHUB_EVENT_NAME" == push && $(git rev-parse HEAD) == "$GITHUB_SHA" ]]

: "${VERIFIER_DEPLOY_KEY:?Missing VERIFIER_PRODUCTION_SSH_KEY in production environment (mandatory Verifier force-upgrade)}"
: "${VERIFIER_KNOWN_HOSTS:?Missing VERIFIER_PRODUCTION_SSH_KNOWN_HOSTS or PRODUCTION_SSH_KNOWN_HOSTS}"
: "${VERIFIER_DEPLOY_HOST:?Missing VERIFIER_PRODUCTION_HOST or PRODUCTION_HOST}"
: "${VERIFIER_DEPLOY_USER:?Missing VERIFIER_PRODUCTION_USER in production environment (mandatory Verifier force-upgrade)}"
[[ "$VERIFIER_DEPLOY_USER" =~ ^[a-z_][a-z0-9_-]*$ && "$VERIFIER_DEPLOY_HOST" =~ ^[a-zA-Z0-9][a-zA-Z0-9.-]*$ ]]

work=$(mktemp -d "${RUNNER_TEMP:?}/verifier-release.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
umask 077
printf '%s\n' "$VERIFIER_DEPLOY_KEY" | tr -d '\r' > "$work/key"
printf '%s\n' "$VERIFIER_KNOWN_HOSTS" | tr -d '\r' > "$work/hosts"
unset VERIFIER_DEPLOY_KEY VERIFIER_KNOWN_HOSTS
umask 022

ssh_opts=(
  -i "$work/key"
  -o BatchMode=yes
  -o IdentitiesOnly=yes
  -o StrictHostKeyChecking=yes
  -o UserKnownHostsFile="$work/hosts"
  -o ConnectTimeout=15
  -o ServerAliveInterval=15
  -o ServerAliveCountMax=4
  -o TCPKeepAlive=yes
  -o Compression=no
  -p "${VERIFIER_DEPLOY_PORT:-22}"
)

require_tip() {
  test "$(gh api "repos/$GITHUB_REPOSITORY/commits/main" --jq .sha)" = "$GITHUB_SHA"
}

require_tip

verifier_sha=$(jq -er '.verifier | select(test("^[0-9a-f]{40}$"))' deploy/production/release.json)
wb_verifier_sha=$(jq -er '.verifier.commit | select(test("^[0-9a-f]{40}$"))' tests/cross_repo/workbenches-v1.json)
[[ "$verifier_sha" == "$wb_verifier_sha" ]]

kit=candidate/production-host-verifier-lanes/pm-verifier-lanes-linux-amd64.tar.gz
(cd "$(dirname "$kit")" && sha256sum -c pm-verifier-lanes-linux-amd64.tar.gz.sha256)
tar -xOf "$kit" ./bundle.json | jq -e --arg engine "$GITHUB_SHA" --arg verifier "$verifier_sha" \
  '.engine == $engine and .verifier == $verifier'

stage="$work/verifier-stage"
mkdir -p "$stage/bin"
tar -xzf "$kit" -C "$stage" --no-same-owner --no-same-permissions ./bin/pm-verifier-server
if [ ! -f "$stage/bin/pm-verifier-server" ] || [ -L "$stage/bin/pm-verifier-server" ]; then
  echo "Rejected lanes kit: missing regular bin/pm-verifier-server" >&2
  exit 1
fi
chmod 0755 "$stage/bin/pm-verifier-server"
if readelf -l "$stage/bin/pm-verifier-server" 2>/dev/null | grep -q 'Requesting program interpreter'; then
  echo "Rejected pm-verifier-server: expected a static ELF executable" >&2
  exit 1
fi
(cd "$stage" && sha256sum bin/pm-verifier-server > bin/pm-verifier-server.sha256)
archive="$work/pm-verifier-release.tar.gz"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -czf "$archive" -C "$stage" bin

# Best-effort audit query only; never skips deployment (mandatory force-upgrade).
previous_sha=$(ssh "${ssh_opts[@]}" "$VERIFIER_DEPLOY_USER@$VERIFIER_DEPLOY_HOST" status 2>/dev/null | tr -d '\r\n' || true)
if [[ ! "$previous_sha" =~ ^([0-9a-f]{40}|none)$ ]]; then
  previous_sha="unknown"
fi
echo "Force-upgrading production pm-verifier-server: ${previous_sha} -> ${verifier_sha}"

require_tip
for attempt in 1 2; do
  if ssh "${ssh_opts[@]}" "$VERIFIER_DEPLOY_USER@$VERIFIER_DEPLOY_HOST" "$verifier_sha" < "$archive"; then
    break
  fi
  if [ "$attempt" -lt 2 ]; then
    echo "Verifier SSH deploy attempt ${attempt} failed; retrying in 10s..." >&2
    sleep 10
  else
    exit 1
  fi
done

base="${PRODUCTION_HEALTH_BASE:-https://proofmesh.goldbach.tech}"
base="${base%/}"
claim_code=$(curl -sS --compressed -o /dev/null -w '%{http_code}' --max-time 15 -X POST "${base}/v1/claim")
if [ "$claim_code" != "401" ]; then
  echo "Expected 401 from anonymous POST /v1/claim, got ${claim_code}" >&2
  exit 1
fi
stats_code=$(curl -sS --compressed -o /dev/null -w '%{http_code}' --max-time 15 "${base}/v1/stats")
if [ "$stats_code" != "404" ]; then
  echo "Expected 404 from public GET /v1/stats, got ${stats_code}" >&2
  exit 1
fi
echo "Production unified verifier force-upgraded and verified: /v1/claim=${claim_code}, /v1/stats=${stats_code}"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    echo "### Production Verifier Force-Upgrade"
    echo ""
    echo "- **Mode**: \`force-upgrade\` (mandatory on every production release)"
    echo "- **Engine commit**: \`${GITHUB_SHA}\`"
    echo "- **Previous Verifier SHA**: \`${previous_sha}\`"
    echo "- **Deployed Verifier SHA**: \`${verifier_sha}\`"
    echo "- **External smoke**: \`POST /v1/claim -> ${claim_code}\`, \`GET /v1/stats -> ${stats_code}\`"
  } >> "$GITHUB_STEP_SUMMARY"
fi
