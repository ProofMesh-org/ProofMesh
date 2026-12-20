#!/usr/bin/env bash
# Forced-command receiver for ProofMesh Rust pm-host + Worker staging deploys.
# Installed at /usr/local/libexec/proofmesh-host-deploy (root:root, 0755) and invoked
# via a locked-down sudoers wrapper from ~proofmesh-deploy/.ssh/authorized_keys.
#
# Expected stdin: tar.gz archive containing:
#   bin/pm-host                 (x86_64 static ELF binary)
#   bin/pm-host.sha256          ("<hex>  bin/pm-host" or "<hex>  pm-host")
#   worker/worker-bundle.json
#   plus exactly one worker payload pair:
#     - native Rust: worker/pm-worker + worker/pm-worker.sha256
#     - legacy Py:   worker/worker.pyz + worker/worker.pyz.sha256
set -euo pipefail

BASE_DIR="/opt/proofmesh"
BIN_DIR="${BASE_DIR}/bin"
WORKER_RELEASES_DIR="${BASE_DIR}/worker/releases"
LOCK_FILE="${BASE_DIR}/.deploy-host.lock"
VENV_PYTHON="${BASE_DIR}/venv/bin/python"
SERVER_ENV="/etc/proofmesh/server.env"
HOST_ENV="/etc/proofmesh/pm-host.env"
SERVICE_NAME="pm-host.service"
SERVICE_USER="proofmesh"
SERVICE_GROUP="proofmesh"
HEALTH_BIND="${PM_HOST_HEALTH_URL:-http://127.0.0.1:8788}"
KEEP_RELEASES=5

sha="${1:-${SSH_ORIGINAL_COMMAND:-}}"
sha="$(printf '%s' "$sha" | tr -d ' \t\r\n')"
if [[ ! "$sha" =~ ^[0-9a-fA-F]{7,40}$ ]]; then
  echo "Rejected deploy: invalid release SHA '${sha}'" >&2
  exit 1
fi
short_sha="${sha:0:12}"

mkdir -p "$BIN_DIR" "$WORKER_RELEASES_DIR"
exec 9>"$LOCK_FILE"
flock -w 120 9

stage="$(mktemp -d "${BASE_DIR}/.host-stage-${short_sha}-XXXXXX")"
cleanup() {
  rm -rf "$stage"
}
trap cleanup EXIT

tar -xzf - -C "$stage" --no-same-owner --no-same-permissions

# 1. Verify release archive contents and SHA-256 digests.
for req in "bin/pm-host" "bin/pm-host.sha256" "worker/worker-bundle.json"; do
  if [ ! -f "${stage}/${req}" ]; then
    echo "Rejected archive: missing ${req}" >&2
    exit 1
  fi
done

has_native_worker=0
has_legacy_worker=0
[ -f "${stage}/worker/pm-worker" ] && has_native_worker=1
[ -f "${stage}/worker/worker.pyz" ] && has_legacy_worker=1
if [ "$has_native_worker" -eq 1 ] && [ "$has_legacy_worker" -eq 1 ]; then
  echo "Rejected archive: ambiguous worker artifacts (both pm-worker and worker.pyz present)" >&2
  exit 1
elif [ "$has_native_worker" -eq 1 ]; then
  worker_kind="pm-worker"
elif [ "$has_legacy_worker" -eq 1 ]; then
  worker_kind="worker.pyz"
else
  echo "Rejected archive: missing worker/pm-worker or worker/worker.pyz" >&2
  exit 1
fi

if [ ! -f "${stage}/worker/${worker_kind}.sha256" ]; then
  echo "Rejected archive: missing worker/${worker_kind}.sha256" >&2
  exit 1
fi

for regular in "bin/pm-host" "bin/pm-host.sha256" "worker/${worker_kind}" "worker/${worker_kind}.sha256" "worker/worker-bundle.json"; do
  if [ -L "${stage}/${regular}" ]; then
    echo "Rejected archive: symlink not allowed at ${regular}" >&2
    exit 1
  fi
done

expected_bin_sha="$(awk 'NR==1 {print tolower($1)}' "${stage}/bin/pm-host.sha256")"
actual_bin_sha="$(sha256sum "${stage}/bin/pm-host" | awk '{print $1}')"
if [[ ! "$expected_bin_sha" =~ ^[0-9a-f]{64}$ ]] || [ "$expected_bin_sha" != "$actual_bin_sha" ]; then
  echo "Rejected archive: pm-host sha256 mismatch" >&2
  exit 1
fi

expected_worker_sha="$(awk 'NR==1 {print tolower($1)}' "${stage}/worker/${worker_kind}.sha256")"
actual_worker_sha="$(sha256sum "${stage}/worker/${worker_kind}" | awk '{print $1}')"
if [[ ! "$expected_worker_sha" =~ ^[0-9a-f]{64}$ ]] || [ "$expected_worker_sha" != "$actual_worker_sha" ]; then
  echo "Rejected archive: ${worker_kind} sha256 mismatch" >&2
  exit 1
fi

chmod 0755 "${stage}/bin/pm-host"
chmod -R a+rX "${stage}/worker"
if [ "$worker_kind" = "pm-worker" ]; then
  chmod 0755 "${stage}/worker/pm-worker"
fi
if [ -d "${stage}/proofmesh" ]; then
  chmod -R a+rX "${stage}/proofmesh"
fi
chmod 0755 "$stage"

echo "==> Pre-switch check: ${worker_kind} self-check..."
# Even --version executes the staged artifact. Drop privileges and close the deploy lock.
if [ "$worker_kind" = "pm-worker" ]; then
  worker_ver="$(runuser -u "$SERVICE_USER" -- "${stage}/worker/pm-worker" --version 9>&-)"
else
  worker_ver="$(runuser -u "$SERVICE_USER" -- "$VENV_PYTHON" -I "${stage}/worker/worker.pyz" --version 9>&-)"
fi
echo "    ${worker_kind} version=${worker_ver}"

# 2. Run idempotent PostgreSQL 16 schema/migrations with the staged pm-host binary
# before switching the live symlink. This replaces the former Python `db-init`.
echo "==> Pre-switch check: PostgreSQL 16 schema/migrations (pm-host --migrate)..."
if [ ! -f "$SERVER_ENV" ]; then
  echo "Missing ${SERVER_ENV}; cannot run schema migrations" >&2
  exit 1
fi
su -s /bin/bash "$SERVICE_USER" -c "set -ea; source '${SERVER_ENV}'; source '${HOST_ENV}'; exec '${stage}/bin/pm-host' --migrate"

# 3. Install binary and worker artifacts atomically (never touch /opt/proofmesh/current fallback).
ts="$(date -u +%Y%m%dT%H%M%SZ)"
# readlink -f also succeeds for a missing last component on first install.
live_bin="${BIN_DIR}/pm-host"
prev_bin=""
if [[ -L "$live_bin" ]]; then
  prev_bin="$(readlink -e -- "$live_bin" || true)"
elif [[ -e "$live_bin" ]]; then
  echo "Refusing to replace non-symlink $live_bin" >&2
  exit 1
fi
target_bin="${BIN_DIR}/pm-host-${short_sha}-${ts}"
install -o root -g "$SERVICE_GROUP" -m 0755 "${stage}/bin/pm-host" "$target_bin"

worker_target="${WORKER_RELEASES_DIR}/${short_sha}-${ts}"
mkdir -p "$worker_target"
worker_mode="0644"
if [ "$worker_kind" = "pm-worker" ]; then
  worker_mode="0755"
fi
install -o root -g "$SERVICE_GROUP" -m "$worker_mode" "${stage}/worker/${worker_kind}" "${worker_target}/${worker_kind}"
install -o root -g "$SERVICE_GROUP" -m 0644 "${stage}/worker/${worker_kind}.sha256" "${worker_target}/${worker_kind}.sha256"
install -o root -g "$SERVICE_GROUP" -m 0644 "${stage}/worker/worker-bundle.json" "${worker_target}/worker-bundle.json"
chown -R root:"$SERVICE_GROUP" "$worker_target"
chmod 0755 "$worker_target"

echo "==> Switching ${BIN_DIR}/pm-host -> ${target_bin} (prev: ${prev_bin:-none})"
ln -sfn "$target_bin" "${BIN_DIR}/.pm-host.next"
mv -Tf "${BIN_DIR}/.pm-host.next" "${BIN_DIR}/pm-host"

# 4. Restart pm-host.service and verify loopback health, rolling back automatically on failure.
echo "==> Restarting ${SERVICE_NAME}..."
rollback() {
  echo "ERROR: ${SERVICE_NAME} failed health check; rolling back to ${prev_bin:-none}" >&2
  journalctl -u "$SERVICE_NAME" -n 30 --no-pager >&2 || true
  if [ -n "$prev_bin" ] && [ -x "$prev_bin" ]; then
    ln -sfn "$prev_bin" "${BIN_DIR}/.pm-host.rollback"
    mv -Tf "${BIN_DIR}/.pm-host.rollback" "${BIN_DIR}/pm-host"
    systemctl restart "$SERVICE_NAME" || true
  elif [[ -L "$live_bin" && "$(readlink -- "$live_bin")" == "$target_bin" ]]; then
    # Only unlink the candidate installed by this invocation.
    rm -f -- "$live_bin"
  fi
  rm -f "$target_bin"
  rm -rf "$worker_target"
  exit 1
}

if ! systemctl restart "$SERVICE_NAME"; then
  rollback
fi

healthy=0
for _ in $(seq 1 20); do
  if curl -fsS --max-time 3 "${HEALTH_BIND}/api/runtime" >/dev/null 2>&1 \
     && curl -fsS --max-time 3 "${HEALTH_BIND}/api/cluster/live?public=1" >/dev/null 2>&1; then
    healthy=1
    break
  fi
  sleep 1
done

if [ "$healthy" -ne 1 ]; then
  rollback
fi

# Commit worker symlink and release markers only after pm-host passes health check.
ln -sfn "$worker_target" "${BASE_DIR}/worker/.current.next"
mv -Tf "${BASE_DIR}/worker/.current.next" "${BASE_DIR}/worker/current"

if [ -n "$prev_bin" ] && [ "$prev_bin" != "$target_bin" ] && [ -x "$prev_bin" ]; then
  ln -sfn "$prev_bin" "${BIN_DIR}/.pm-host.prev.next"
  mv -Tf "${BIN_DIR}/.pm-host.prev.next" "${BIN_DIR}/pm-host.previous"
fi
printf 'sha=%s\ndeployed_at=%s\nbinary=%s\nworker=%s\n' "$sha" "$ts" "$target_bin" "$worker_target" > "${BIN_DIR}/pm-host.release"
chmod 0644 "${BIN_DIR}/pm-host.release"

# 5. Prune old binaries and worker releases while protecting current & previous.
curr_bin="$(readlink -f "${BIN_DIR}/pm-host" 2>/dev/null || true)"
prev_bin_real="$(readlink -f "${BIN_DIR}/pm-host.previous" 2>/dev/null || true)"
count=0
while IFS= read -r bin_file; do
  [ -z "$bin_file" ] && continue
  count=$((count + 1))
  if [ "$count" -gt "$KEEP_RELEASES" ] && [ "$bin_file" != "$curr_bin" ] && [ "$bin_file" != "$prev_bin_real" ]; then
    echo "==> Pruning old binary: ${bin_file}"
    rm -f "$bin_file"
  fi
done < <(ls -1t "${BIN_DIR}"/pm-host-* 2>/dev/null || true)

curr_worker="$(readlink -f "${BASE_DIR}/worker/current" 2>/dev/null || true)"
count=0
while IFS= read -r dir; do
  [ -z "$dir" ] && continue
  count=$((count + 1))
  if [ "$count" -gt "$KEEP_RELEASES" ] && [ "$dir" != "$curr_worker" ]; then
    echo "==> Pruning old worker release: ${dir}"
    rm -rf "$dir"
  fi
done < <(ls -1dt "${WORKER_RELEASES_DIR}"/* 2>/dev/null || true)

echo "DEPLOY_OK sha=${sha} binary=${target_bin} worker=${worker_ver}"
