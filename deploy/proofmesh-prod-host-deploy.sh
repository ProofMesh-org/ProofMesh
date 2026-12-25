#!/usr/bin/env bash
# Forced-command receiver for ProofMesh production Rust pm-host + pm-worker deploys.
# Installed at /usr/local/libexec/proofmesh-prod-host-deploy (root:root, 0755) and invoked
# via a locked-down sudoers wrapper from ~proofmesh-release/.ssh/authorized_keys.
#
# Expected stdin: tar.gz archive from build-host.yml containing:
#   bin/pm-host                      (x86_64 static ELF binary)
#   bin/pm-host.sha256               ("<hex>  bin/pm-host" or "<hex>  pm-host")
#   worker/pm-worker                 (x86_64 static ELF binary)
#   worker/pm-worker.sha256
#   worker/worker-bundle.json
#   proofmesh/schema/sql/manifest.json
set -euo pipefail

PROD_DIR="/opt/proofmesh/production"
RELEASES_DIR="${PROD_DIR}/host-releases"
HOST_LINK="${PROD_DIR}/host"
HOST_PREV_LINK="${PROD_DIR}/host-previous"
LOCK_FILE="${PROD_DIR}/.deploy-host.lock"
DB_ENV="/etc/proofmesh/v3-db.env"
SERVICE_NAME="pm-host.service"
SERVICE_USER="proofmesh"
SERVICE_GROUP="proofmesh"
HEALTH_BIND="${PM_HOST_HEALTH_URL:-http://127.0.0.1:8788}"
KEEP_RELEASES=5
MIN_FREE_KB=$((4 * 1024 * 1024))

sha="${1:-${SSH_ORIGINAL_COMMAND:-}}"
sha="$(printf '%s' "$sha" | tr -d ' \t\r\n' | tr '[:upper:]' '[:lower:]')"
if [[ ! "$sha" =~ ^[0-9a-f]{7,40}$ ]]; then
  echo "Rejected deploy: invalid release SHA '${sha}'" >&2
  exit 1
fi
short_sha="${sha:0:12}"

mkdir -p "$RELEASES_DIR"
exec 9>"$LOCK_FILE"
flock -w 120 9

avail_kb="$(df -Pk "$PROD_DIR" | awk 'NR==2 {print $4}')"
if [[ ! "$avail_kb" =~ ^[0-9]+$ ]] || [ "$avail_kb" -lt "$MIN_FREE_KB" ]; then
  echo "Rejected deploy: insufficient free disk space on ${PROD_DIR} (${avail_kb} KiB < ${MIN_FREE_KB} KiB)" >&2
  exit 1
fi

stage="$(mktemp -d "${RELEASES_DIR}/.host-stage-${short_sha}-XXXXXX")"
cleanup() {
  rm -rf "$stage"
}
trap cleanup EXIT

tar -xzf - -C "$stage" --no-same-owner --no-same-permissions

if find "$stage" -type l | grep -q .; then
  echo "Rejected archive: symbolic links are not allowed" >&2
  exit 1
fi

if [ -e "${stage}/worker/worker.pyz" ]; then
  echo "Rejected archive: retired legacy worker/worker.pyz not allowed" >&2
  exit 1
fi

for req in \
  "bin/pm-host" \
  "bin/pm-host.sha256" \
  "worker/pm-worker" \
  "worker/pm-worker.sha256" \
  "worker/worker-bundle.json" \
  "proofmesh/schema/sql/manifest.json"; do
  if [ ! -f "${stage}/${req}" ] || [ ! -s "${stage}/${req}" ]; then
    echo "Rejected archive: missing or empty ${req}" >&2
    exit 1
  fi
done

expected_bin_sha="$(awk 'NR==1 {print tolower($1)}' "${stage}/bin/pm-host.sha256")"
actual_bin_sha="$(sha256sum "${stage}/bin/pm-host" | awk '{print $1}')"
if [[ ! "$expected_bin_sha" =~ ^[0-9a-f]{64}$ ]] || [ "$expected_bin_sha" != "$actual_bin_sha" ]; then
  echo "Rejected archive: pm-host sha256 mismatch" >&2
  exit 1
fi

expected_worker_sha="$(awk 'NR==1 {print tolower($1)}' "${stage}/worker/pm-worker.sha256")"
actual_worker_sha="$(sha256sum "${stage}/worker/pm-worker" | awk '{print $1}')"
if [[ ! "$expected_worker_sha" =~ ^[0-9a-f]{64}$ ]] || [ "$expected_worker_sha" != "$actual_worker_sha" ]; then
  echo "Rejected archive: pm-worker sha256 mismatch" >&2
  exit 1
fi

chmod 0755 "$stage" "${stage}/bin" "${stage}/bin/pm-host" "${stage}/worker" "${stage}/worker/pm-worker"
chmod -R a+rX "${stage}/worker" "${stage}/proofmesh"
chmod 0644 "${stage}/bin/pm-host.sha256"

echo "==> Pre-switch check: pm-worker self-check..."
worker_ver="$(runuser -u "$SERVICE_USER" -- "${stage}/worker/pm-worker" --version 9>&-)"
echo "    pm-worker version=${worker_ver}"

if [ ! -f "$DB_ENV" ]; then
  echo "Rejected deploy: missing ${DB_ENV}" >&2
  exit 1
fi

echo "==> Pre-switch check: PostgreSQL schema migrations (--check-migrations)..."
(
  set -a
  # shellcheck disable=SC1090
  source "$DB_ENV"
  set +a
  # PROOFMESH_DB_SCHEMA is whitelisted only so the candidate's negative retired-key
  # check can reject it; its value is never consumed as a schema setting. Non-login
  # `runuser -u` already inherits the environment exported after sourcing $DB_ENV
  # (plus the caller's exported environment), and -w applies to --login env clearing
  # rather than full isolation — do not treat -w as complete environment isolation
  # or the sole variable-passing guarantee. This check covers only this loaded and
  # inherited environment, not additional systemd Host EnvironmentFile/drop-ins.
  runuser -u "$SERVICE_USER" \
    -w PROOFMESH_DATABASE_URL,PROOFMESH_DB_SCHEMA,PROOFMESH_RUST_PG_SCHEMA -- \
    "${stage}/bin/pm-host" --check-migrations 9>&-
)

if [ ! -L "$HOST_LINK" ]; then
  echo "Refusing to replace non-symlink ${HOST_LINK}" >&2
  exit 1
fi
prev_dir="$(readlink -e -- "$HOST_LINK" || true)"

ts="$(date -u +%Y%m%dT%H%M%SZ)"
deployed_at="${ts:0:4}-${ts:4:2}-${ts:6:2}T${ts:9:2}:${ts:11:2}:${ts:13:2}Z"

printf 'PROOFMESH_BUILD_COMMIT=%s\n' "$sha" > "${stage}/host.env"
chmod 0644 "${stage}/host.env"
release_version="$(jq -r '.engine_version // ""' "${stage}/worker/worker-bundle.json" 2>/dev/null || true)"
if [ -n "$release_version" ]; then
  printf '{"engine":"%s","version":"%s","deployed_at":"%s","source":"deploy-production-host"}\n' \
    "$sha" "$release_version" "$deployed_at" > "${stage}/release.json"
else
  printf '{"engine":"%s","deployed_at":"%s","source":"deploy-production-host"}\n' \
    "$sha" "$deployed_at" > "${stage}/release.json"
fi
chmod 0644 "${stage}/release.json"

target="${RELEASES_DIR}/${short_sha}-${ts}"
chown -R "root:${SERVICE_GROUP}" "$stage"
mv "$stage" "$target"
chmod 0755 "$target"

echo "==> Switching ${HOST_LINK} -> ${target} (prev: ${prev_dir:-none})"
ln -sfn "$target" "${PROD_DIR}/.host.next"
mv -Tf "${PROD_DIR}/.host.next" "$HOST_LINK"

rollback() {
  echo "ERROR: ${SERVICE_NAME} failed health check; rolling back to ${prev_dir:-none}" >&2
  journalctl -u "$SERVICE_NAME" -n 30 --no-pager >&2 || true
  if [ -n "$prev_dir" ] && [ -d "$prev_dir" ]; then
    ln -sfn "$prev_dir" "${PROD_DIR}/.host.rollback"
    mv -Tf "${PROD_DIR}/.host.rollback" "$HOST_LINK"
    systemctl restart "$SERVICE_NAME" || true
  fi
  rm -rf "$target"
  exit 1
}

echo "==> Restarting ${SERVICE_NAME}..."
if ! systemctl restart "$SERVICE_NAME"; then
  rollback
fi

healthy=0
for _ in $(seq 1 25); do
  if runtime="$(curl -fsS --max-time 3 "${HEALTH_BIND}/api/runtime" 2>/dev/null)" \
     && jq -e --arg sha "$sha" '.database_backend == "postgresql" and ((.commit // "" | ascii_downcase) == $sha)' <<<"$runtime" >/dev/null 2>&1 \
     && curl -fsS --max-time 3 "${HEALTH_BIND}/api/web/bootstrap" >/dev/null 2>&1 \
     && curl -fsS --max-time 3 "${HEALTH_BIND}/api/cluster/live?public=1" >/dev/null 2>&1; then
    healthy=1
    break
  fi
  sleep 1
done

if [ "$healthy" -ne 1 ]; then
  rollback
fi

if [ -n "$prev_dir" ] && [ "$prev_dir" != "$target" ] && [ -d "$prev_dir" ]; then
  ln -sfn "$prev_dir" "${PROD_DIR}/.host-previous.next"
  mv -Tf "${PROD_DIR}/.host-previous.next" "$HOST_PREV_LINK"
fi

curr_real="$(readlink -f "$HOST_LINK" 2>/dev/null || true)"
prev_real="$(readlink -f "$HOST_PREV_LINK" 2>/dev/null || true)"
count=0
while IFS= read -r dir; do
  [ -z "$dir" ] && continue
  count=$((count + 1))
  if [ "$count" -gt "$KEEP_RELEASES" ] && [ "$dir" != "$curr_real" ] && [ "$dir" != "$prev_real" ]; then
    echo "==> Pruning old host release: ${dir}"
    rm -rf "$dir"
  fi
done < <(ls -1dt "${RELEASES_DIR}"/* 2>/dev/null || true)

echo "DEPLOY_OK component=host sha=${sha} release=${target} worker=${worker_ver}"
