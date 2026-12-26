#!/usr/bin/env bash
# Mandatory force-upgrade of the online unified pm-verifier-server during a
# protected main push. Dispatches ProofMesh-org/ProofMesh-Verifier's own
# deploy-production.yml workflow so Verifier SSH credentials stay strictly
# inside ProofMesh-Verifier's prod-deploy environment (zero SSH keys copied
# into ProofMesh). Fails closed if dispatch credentials are missing or the
# triggered Verifier deploy does not complete with success.
set -euo pipefail
[[ "$GITHUB_REPOSITORY" == ProofMesh-org/ProofMesh && "$GITHUB_REF" == refs/heads/main ]]
[[ "$GITHUB_EVENT_NAME" == push && $(git rev-parse HEAD) == "$GITHUB_SHA" ]]

DISPATCH_TOKEN="${VERIFIER_DISPATCH_TOKEN:-${VERIFIER_APP_TOKEN:-}}"
if [[ -z "$DISPATCH_TOKEN" ]]; then
  cat >&2 <<'EOF'
ERROR: Missing cross-repo Actions dispatch credential for mandatory Verifier force-upgrade.
No SSH key needs to be copied into ProofMesh. Configure ONE of the following:
  1. Add secret VERIFIER_DISPATCH_TOKEN (fine-grained PAT with Actions: Read and write on ProofMesh-org/ProofMesh-Verifier) to the production environment; OR
  2. Grant the existing Release GitHub App (RELEASE_APP_ID) Actions: Read and write on ProofMesh-org/ProofMesh-Verifier.
EOF
  exit 1
fi

verifier_repo="ProofMesh-org/ProofMesh-Verifier"
verifier_workflow="deploy-production.yml"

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

# Verify pinned verifier commit is on ProofMesh-Verifier main before dispatching.
ancestry=$(GH_TOKEN="$DISPATCH_TOKEN" gh api "repos/${verifier_repo}/compare/main...${verifier_sha}" --jq .status)
if [[ "$ancestry" != "identical" && "$ancestry" != "behind" ]]; then
  echo "Refusing Verifier force-upgrade: ${verifier_repo}@${verifier_sha} is not on main (status=${ancestry})" >&2
  exit 1
fi

correlation_id="engine-${GITHUB_RUN_ID:-0}-${GITHUB_RUN_ATTEMPT:-1}-${GITHUB_SHA:0:12}"
echo "Dispatching mandatory Verifier force-upgrade: ${verifier_repo}@${verifier_sha} (correlation_id=${correlation_id})"

require_tip
if ! GH_TOKEN="$DISPATCH_TOKEN" gh api -X POST \
  "repos/${verifier_repo}/actions/workflows/${verifier_workflow}/dispatches" \
  -f ref="main" \
  -f "inputs[target_sha]=${verifier_sha}" \
  -f "inputs[engine_sha]=${GITHUB_SHA}" \
  -f "inputs[correlation_id]=${correlation_id}"; then
  echo "ERROR: Failed to dispatch ${verifier_repo}/${verifier_workflow}. Verify token has Actions: write and ProofMesh-Verifier main has workflow_dispatch inputs." >&2
  exit 1
fi

find_attempts=${VERIFIER_DISCOVER_ATTEMPTS:-24}
find_interval=${VERIFIER_DISCOVER_INTERVAL:-5}
run_id=""
run_url=""
for _ in $(seq 1 "$find_attempts"); do
  found=$(GH_TOKEN="$DISPATCH_TOKEN" gh api \
    "repos/${verifier_repo}/actions/workflows/${verifier_workflow}/runs?event=workflow_dispatch&branch=main&per_page=15" 2>/dev/null \
    | jq -r --arg cid "[${correlation_id}]" \
      '[.workflow_runs[] | select((.display_title // "") | contains($cid))] | .[0] | if . == null then "" else "\(.id)\t\(.html_url)" end' || true)
  if [[ -n "$found" ]]; then
    run_id="${found%%$'\t'*}"
    run_url="${found#*$'\t'}"
    break
  fi
  sleep "$find_interval"
done

if [[ -z "$run_id" ]]; then
  echo "ERROR: Dispatched Verifier workflow run for [${correlation_id}] did not appear within $((find_attempts * find_interval))s." >&2
  exit 1
fi

echo "Triggered Verifier force-upgrade run: ${run_url}"

poll_interval=${VERIFIER_POLL_INTERVAL:-15}
timeout_secs=${VERIFIER_WAIT_TIMEOUT_SECS:-1800}
deadline=$(( $(date +%s) + timeout_secs ))
last_status=""
conclusion=""
while true; do
  if ! state=$(GH_TOKEN="$DISPATCH_TOKEN" gh api "repos/${verifier_repo}/actions/runs/${run_id}" 2>/dev/null \
    | jq -r '"\(.status)\t\(.conclusion // "")"'); then
    if (( $(date +%s) >= deadline )); then
      echo "ERROR: Timed out after ${timeout_secs}s waiting for Verifier force-upgrade run: ${run_url}" >&2
      exit 1
    fi
    echo "Transient API error polling Verifier run ${run_id}; retrying in ${poll_interval}s..." >&2
    sleep "$poll_interval"
    continue
  fi
  status="${state%%$'\t'*}"
  conclusion="${state#*$'\t'}"
  if [[ "$status" != "$last_status" ]]; then
    echo "Verifier run ${run_id} status=${status} (${run_url})"
    if [[ "$status" == "waiting" ]]; then
      echo "::notice::Verifier deploy run is awaiting prod-deploy approval: ${run_url}"
    fi
    last_status="$status"
  fi
  if [[ "$status" == "completed" ]]; then
    break
  fi
  if (( $(date +%s) >= deadline )); then
    echo "ERROR: Timed out after ${timeout_secs}s waiting for Verifier force-upgrade run: ${run_url}" >&2
    exit 1
  fi
  sleep "$poll_interval"
done

if [[ "$conclusion" != "success" ]]; then
  echo "ERROR: Verifier force-upgrade run failed (conclusion=${conclusion}): ${run_url}" >&2
  exit 1
fi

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
echo "Production unified verifier force-upgraded and verified: run=${run_url}, /v1/claim=${claim_code}, /v1/stats=${stats_code}"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    echo "### Production Verifier Force-Upgrade (Cross-Repo Dispatch)"
    echo ""
    echo "- **Mode**: \`force-upgrade\` (mandatory on every production release; Verifier SSH keys remain isolated in \`${verifier_repo}\`)"
    echo "- **Engine commit**: \`${GITHUB_SHA}\`"
    echo "- **Deployed Verifier SHA**: \`${verifier_sha}\`"
    echo "- **Verifier Deploy Run**: [${run_id}](${run_url})"
    echo "- **External smoke**: \`POST /v1/claim -> ${claim_code}\`, \`GET /v1/stats -> ${stats_code}\`"
  } >> "$GITHUB_STEP_SUMMARY"
fi
