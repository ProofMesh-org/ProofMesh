#!/usr/bin/env bash
# Read-only anonymous smoke matrix for ProofMesh staging (ProofMesh#1006).
# Uses only bash, curl, jq, and standard POSIX utilities (no Python dependency).
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/staging_smoke.sh

Read-only anonymous smoke check matrix for ProofMesh staging.

Environment variables:
  STAGING_HEALTH_BASE              Base URL (or PROOFMESH_STAGING_ORIGIN)
  EXPECTED_INSTALLER_CHANNEL      Optional channel; verifies bootstrap origin and channel
  EXPECTED_SHA                     Optional 7-40 hex commit SHA; when set, asserts
                                   /api/runtime and /api/web/bootstrap report .commit == EXPECTED_SHA
  STAGING_SMOKE_RETRIES            Attempts per probe (default: 3)
  STAGING_SMOKE_RETRY_DELAY        Seconds between retries (default: 3)
  STAGING_SMOKE_TIMEOUT            Per-request curl timeout in seconds (default: 15)
  STAGING_REQUIRE_PUBLIC_PROJECTS  Set to 1 to fail when /api/v4/projects returns 0 items (default: 0)
EOF
}

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
  usage
  exit 0
fi

for bin in curl jq grep sed tr mktemp; do
  if ! command -v "$bin" >/dev/null 2>&1; then
    echo "ERROR: required command '${bin}' not found in PATH" >&2
    exit 2
  fi
done

BASE="${STAGING_HEALTH_BASE:-${PROOFMESH_STAGING_ORIGIN:-}}"
: "${BASE:?set PROOFMESH_STAGING_ORIGIN or STAGING_HEALTH_BASE}"
BASE="${BASE%/}"
EXPECTED_SHA="$(printf '%s' "${EXPECTED_SHA:-}" | tr -d ' \t\r\n' | tr '[:upper:]' '[:lower:]')"
RETRIES="${STAGING_SMOKE_RETRIES:-3}"
RETRY_DELAY="${STAGING_SMOKE_RETRY_DELAY:-3}"
TIMEOUT="${STAGING_SMOKE_TIMEOUT:-15}"
REQUIRE_PUBLIC_PROJECTS="${STAGING_REQUIRE_PUBLIC_PROJECTS:-0}"

if [ -n "$EXPECTED_SHA" ] && [[ ! "$EXPECTED_SHA" =~ ^[0-9a-f]{7,40}$ ]]; then
  echo "ERROR: invalid EXPECTED_SHA '${EXPECTED_SHA}' (expected 7-40 hex characters)" >&2
  exit 2
fi
if [[ ! "$RETRIES" =~ ^[1-9][0-9]*$ ]]; then
  echo "ERROR: invalid STAGING_SMOKE_RETRIES '${RETRIES}' (expected positive integer)" >&2
  exit 2
fi
if [[ ! "$RETRY_DELAY" =~ ^[0-9]+$ ]]; then
  echo "ERROR: invalid STAGING_SMOKE_RETRY_DELAY '${RETRY_DELAY}' (expected non-negative integer)" >&2
  exit 2
fi
if [[ ! "$TIMEOUT" =~ ^[1-9][0-9]*$ ]]; then
  echo "ERROR: invalid STAGING_SMOKE_TIMEOUT '${TIMEOUT}' (expected positive integer)" >&2
  exit 2
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf -- "$TMP_DIR"' EXIT
HEADERS_FILE="${TMP_DIR}/headers"
BODY_FILE="${TMP_DIR}/body"

HTTP_CODE=""
CHECK_ERR=""
CHECK_DETAIL=""
CHECK_WARN=""
HOME_ASSET=""
PROJECTS_ASSET=""

passed=0
failed=0

body_snippet() {
  head -c 240 "$BODY_FILE" | tr '\r\n' '  '
}

fetch_http() {
  local method="$1"
  local path="$2"
  shift 2
  : > "$HEADERS_FILE"
  : > "$BODY_FILE"
  local err_file="${TMP_DIR}/curl.err"
  : > "$err_file"
  if ! HTTP_CODE="$(curl -sS --compressed --max-time "$TIMEOUT" -X "$method" \
      -D "$HEADERS_FILE" -o "$BODY_FILE" -w '%{http_code}' \
      "$@" "${BASE}${path}" 2>"$err_file")"; then
    local err_msg
    err_msg="$(head -c 200 "$err_file" | tr '\r\n' '  ')"
    CHECK_ERR="curl failed for ${method} ${path}: ${err_msg}"
    return 1
  fi
  return 0
}

has_header_regex() {
  local pattern="$1"
  tr -d '\r' < "$HEADERS_FILE" | grep -iqE "$pattern"
}

extract_module_asset() {
  local tag asset
  tag="$(grep -ioE '<script[^>]*>' "$BODY_FILE" \
    | grep -iE 'type=["'\'']module["'\'']' \
    | grep -iE 'src=["'\'']/assets/[^"'\''> ]+\.js(\?[^"'\''> ]*)?["'\'']' \
    | head -n 1 || true)"
  if [ -z "$tag" ]; then
    return 1
  fi
  asset="$(printf '%s\n' "$tag" \
    | grep -ioE 'src=["'\'']/assets/[^"'\''> ]+\.js(\?[^"'\''> ]*)?["'\'']' \
    | head -n 1 \
    | sed -E 's/^[Ss][Rr][Cc]=["'\''](.*)["'\'']$/\1/')"
  if [ -z "$asset" ]; then
    return 1
  fi
  printf '%s\n' "$asset"
}

run_check() {
  local label="$1"
  local fn="$2"
  shift 2
  local attempt
  for (( attempt = 1; attempt <= RETRIES; attempt++ )); do
    CHECK_ERR=""
    CHECK_DETAIL=""
    CHECK_WARN=""
    if "$fn" "$@"; then
      if [ -n "$CHECK_DETAIL" ]; then
        echo "[PASS] ${label} (${CHECK_DETAIL})"
      else
        echo "[PASS] ${label}"
      fi
      if [ -n "$CHECK_WARN" ]; then
        echo "::warning::${CHECK_WARN}"
      fi
      passed=$((passed + 1))
      return 0
    fi
    if [ "$attempt" -lt "$RETRIES" ]; then
      echo "[RETRY ${attempt}/${RETRIES}] ${label}: ${CHECK_ERR}" >&2
      if [ "$RETRY_DELAY" -gt 0 ]; then
        sleep "$RETRY_DELAY"
      fi
    fi
  done
  echo "[FAIL] ${label}: ${CHECK_ERR}" >&2
  failed=$((failed + 1))
  return 0
}

# --- Group 1: Anonymous 200 JSON ---

check_runtime() {
  fetch_http GET "/api/runtime" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e '.api_mode == "headless" and (.capabilities | type == "array" and length > 0)' "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="unexpected /api/runtime JSON payload (expected api_mode=headless and non-empty capabilities): $(body_snippet)"
    return 1
  fi
  local actual_sha cap_count
  actual_sha="$(jq -r '.commit // ""' "$BODY_FILE")"
  cap_count="$(jq -r '.capabilities | length' "$BODY_FILE")"
  if [ -n "$EXPECTED_SHA" ] && [ "$actual_sha" != "$EXPECTED_SHA" ]; then
    CHECK_ERR="expected .commit=${EXPECTED_SHA}, got '${actual_sha}'"
    return 1
  fi
  CHECK_DETAIL="200, api_mode=headless, capabilities=${cap_count}, commit=${actual_sha:-<none>}"
}

check_web_bootstrap() {
  fetch_http GET "/api/web/bootstrap" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e '(.capabilities | type == "array")' "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="unexpected /api/web/bootstrap JSON payload (expected array .capabilities): $(body_snippet)"
    return 1
  fi
  local actual_sha cap_count
  actual_sha="$(jq -r '.commit // ""' "$BODY_FILE")"
  cap_count="$(jq -r '.capabilities | length' "$BODY_FILE")"
  if [ -n "$EXPECTED_SHA" ] && [ "$actual_sha" != "$EXPECTED_SHA" ]; then
    CHECK_ERR="expected .commit=${EXPECTED_SHA}, got '${actual_sha}'"
    return 1
  fi
  if [ -n "${EXPECTED_INSTALLER_CHANNEL:-}" ] && ! jq -e --arg origin "$BASE" --arg channel "$EXPECTED_INSTALLER_CHANNEL" '.installer_origin == $origin and .installer_channel == $channel' "$BODY_FILE" >/dev/null; then
    CHECK_ERR="bootstrap installer origin/channel do not match the expected staging configuration"
    return 1
  fi
  CHECK_DETAIL="200, capabilities=${cap_count}, commit=${actual_sha:-<none>}"
}

check_cluster_live() {
  fetch_http GET "/api/cluster/live?public=1" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e '(.online | type == "object") and (.leaderboards | type == "object")' "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="unexpected /api/cluster/live?public=1 JSON payload (missing .online or .leaderboards): $(body_snippet)"
    return 1
  fi
  local online_workers
  online_workers="$(jq -r '.online.verifiers.online_workers // "unknown"' "$BODY_FILE")"
  CHECK_DETAIL="200, online_workers=${online_workers}"
}

check_json_200() {
  local path="$1"
  fetch_http GET "$path" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e . "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="expected valid JSON body, got: $(body_snippet)"
    return 1
  fi
  CHECK_DETAIL="200 JSON"
}

check_v4_projects() {
  fetch_http GET "/api/v4/projects" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e 'type == "object" and (.items | type == "array") and has("next_after")' "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="expected JSON with array .items and next_after key, got: $(body_snippet)"
    return 1
  fi
  local count
  count="$(jq -r '.items | length' "$BODY_FILE")"
  if [ "$count" -eq 0 ]; then
    if [ "$REQUIRE_PUBLIC_PROJECTS" = "1" ]; then
      CHECK_ERR="/api/v4/projects returned 0 public projects and STAGING_REQUIRE_PUBLIC_PROJECTS=1"
      return 1
    fi
    CHECK_WARN="Staging /api/v4/projects returned 0 public projects (set STAGING_REQUIRE_PUBLIC_PROJECTS=1 to fail)"
  fi
  CHECK_DETAIL="200, items=${count}"
}

# --- Group 2: Anonymous 401 ---

check_status_401() {
  local path="$1"
  fetch_http GET "$path" || return 1
  if [ "$HTTP_CODE" != "401" ]; then
    local extra=""
    if [ "$HTTP_CODE" = "404" ] && grep -q 'route_not_taken_over' "$BODY_FILE" 2>/dev/null; then
      extra=" [route_not_taken_over regression]"
    fi
    CHECK_ERR="expected HTTP 401, got ${HTTP_CODE}${extra} (body: $(body_snippet))"
    return 1
  fi
  CHECK_DETAIL="401"
}

check_mcp_401() {
  fetch_http POST "/mcp" -H 'Content-Type: application/json' --data '{}' || return 1
  if [ "$HTTP_CODE" != "401" ]; then
    CHECK_ERR="expected HTTP 401, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! has_header_regex '^www-authenticate:[[:space:]]*.+'; then
    CHECK_ERR="HTTP 401 missing non-empty WWW-Authenticate header"
    return 1
  fi
  CHECK_DETAIL="401 with WWW-Authenticate"
}

# --- Group 3: Anonymous 404 (no SPA fallback leak) ---

check_unknown_api_404() {
  fetch_http GET "/api/unknown-smoke-check" || return 1
  if [ "$HTTP_CODE" != "404" ]; then
    CHECK_ERR="expected HTTP 404, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! jq -e '.error == "route_not_taken_over"' "$BODY_FILE" >/dev/null 2>&1; then
    CHECK_ERR="expected JSON {\"error\":\"route_not_taken_over\"}, got: $(body_snippet)"
    return 1
  fi
  CHECK_DETAIL="404 JSON route_not_taken_over"
}

check_strict_404() {
  local path="$1"
  fetch_http GET "$path" || return 1
  if [ "$HTTP_CODE" != "404" ]; then
    CHECK_ERR="expected HTTP 404 (must not leak SPA 200 HTML), got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  CHECK_DETAIL="404"
}

# --- Group 4: Frontend SPA entrypoint ---

check_spa_route() {
  local path="$1"
  local var_name="$2"
  fetch_http GET "$path" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  if ! has_header_regex '^content-type:[[:space:]]*text/html([[:space:];]|$)'; then
    CHECK_ERR="expected Content-Type text/html"
    return 1
  fi
  if ! grep -iq '<!doctype html' "$BODY_FILE"; then
    CHECK_ERR="HTML response missing <!doctype html>: $(body_snippet)"
    return 1
  fi
  local asset
  if ! asset="$(extract_module_asset)"; then
    CHECK_ERR="HTML response missing <script type=\"module\" ... src=\"/assets/...js\"> entry bundle"
    return 1
  fi
  printf -v "$var_name" '%s' "$asset"
  CHECK_DETAIL="200 text/html, entry=${asset}"
}

check_js_asset() {
  local asset_path="$1"
  if [ -z "$asset_path" ]; then
    CHECK_ERR="no /assets/*.js entry bundle was extracted from SPA HTML"
    return 1
  fi
  fetch_http GET "$asset_path" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200 for ${asset_path}, got ${HTTP_CODE}"
    return 1
  fi
  if [ ! -s "$BODY_FILE" ]; then
    CHECK_ERR="JS asset ${asset_path} returned empty body"
    return 1
  fi
  if ! has_header_regex '^content-type:[[:space:]]*(application|text)/(x-)?(java|ecma)script([[:space:];]|$)'; then
    CHECK_ERR="JS asset ${asset_path} did not return a JavaScript Content-Type"
    return 1
  fi
  local bytes
  bytes="$(wc -c < "$BODY_FILE" | tr -d ' \t')"
  CHECK_DETAIL="200 JS, ${bytes} bytes"
}

check_release_txt() {
  fetch_http GET "/release.txt" || return 1
  if [ "$HTTP_CODE" != "200" ]; then
    CHECK_ERR="expected HTTP 200, got ${HTTP_CODE} (body: $(body_snippet))"
    return 1
  fi
  local val
  val="$(tr -d ' \t\r\n' < "$BODY_FILE")"
  if [[ ! "$val" =~ ^[0-9a-f]{7,40}$ ]]; then
    CHECK_ERR="expected 7-40 lowercase hex SHA in /release.txt, got '${val}'"
    return 1
  fi
  CHECK_DETAIL="200, web_release=${val}"
}

echo "==> ProofMesh Staging Smoke Matrix: ${BASE}"
if [ -n "$EXPECTED_SHA" ]; then
  echo "    expected_sha=${EXPECTED_SHA} retries=${RETRIES} timeout=${TIMEOUT}s"
else
  echo "    expected_sha=<any> retries=${RETRIES} timeout=${TIMEOUT}s"
fi

# 1. Anonymous 200 JSON
run_check "GET /api/runtime" check_runtime
run_check "GET /api/web/bootstrap" check_web_bootstrap
run_check "GET /api/cluster/live?public=1" check_cluster_live
run_check "GET /api/site-notices" check_json_200 "/api/site-notices"
run_check "GET /api/models/tiers" check_json_200 "/api/models/tiers"
run_check "GET /api/v4/projects" check_v4_projects

# 2. Anonymous 401 (credential wall & #1003 guard)
run_check "GET /api/health (401)" check_status_401 "/api/health"
run_check "GET /api/tasks (401)" check_status_401 "/api/tasks"
run_check "GET /api/leaderboard (401)" check_status_401 "/api/leaderboard"
run_check "GET /api/admin/overview (401, #1003 guard)" check_status_401 "/api/admin/overview"
run_check "POST /mcp (401 + WWW-Authenticate)" check_mcp_401

# 3. Anonymous 404 (no SPA fallback leak)
run_check "GET /api/unknown-smoke-check (404 JSON)" check_unknown_api_404
run_check "GET /openapi.json (404)" check_strict_404 "/openapi.json"
run_check "GET /docs (404)" check_strict_404 "/docs"

# 4. Frontend SPA entrypoint
run_check "GET / (SPA HTML)" check_spa_route "/" HOME_ASSET
run_check "GET /projects (SPA HTML)" check_spa_route "/projects" PROJECTS_ASSET
run_check "GET ${HOME_ASSET:-/assets/*.js} (SPA JS bundle)" check_js_asset "$HOME_ASSET"
if [ -n "$PROJECTS_ASSET" ] && [ "$PROJECTS_ASSET" != "$HOME_ASSET" ]; then
  run_check "GET ${PROJECTS_ASSET} (/projects JS bundle)" check_js_asset "$PROJECTS_ASSET"
fi
run_check "GET /release.txt" check_release_txt

echo "==> Staging smoke summary (${BASE}): ${passed} passed, ${failed} failed"
if [ "$failed" -ne 0 ]; then
  exit 1
fi
