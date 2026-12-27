#!/usr/bin/env bash
# Forced-command receiver for ProofMesh Rust pm-host + pm-worker staging deploys.
# Installed at /usr/local/libexec/proofmesh-host-deploy (root:root, 0755) and invoked
# via a locked-down sudoers wrapper from ~proofmesh-deploy/.ssh/authorized_keys.
#
# Expected stdin: tar.gz archive containing:
#   bin/pm-host                 (x86_64 static ELF binary)
#   bin/pm-host.sha256          ("<hex>  bin/pm-host" or "<hex>  pm-host")
#   worker/pm-worker            (x86_64 static ELF binary)
#   worker/pm-worker.sha256
#   worker/worker-bundle.json
set -euo pipefail

BASE_DIR="/opt/proofmesh"
BIN_DIR="${BASE_DIR}/bin"
WORKER_RELEASES_DIR="${BASE_DIR}/worker/releases"
LOCK_FILE="${BASE_DIR}/.deploy-host.lock"
SERVER_ENV="/etc/proofmesh/server.env"
HOST_ENV="/etc/proofmesh/pm-host.env"
SERVICE_NAME="pm-host.service"
SERVICE_USER="proofmesh"
SERVICE_GROUP="proofmesh"
HEALTH_BIND="${PM_HOST_HEALTH_URL:-http://127.0.0.1:8788}"
KEEP_RELEASES=5
MIN_FREE_KB="${PM_DEPLOY_MIN_FREE_KB:-$((2 * 1024 * 1024))}"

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

# The root-installed receiver is updated independently of the uploaded binaries.
receiver_sha256="$(sha256sum < "${BASH_SOURCE[0]}" | awk '{print $1}')"
echo "STAGING_RECEIVER sha256=$receiver_sha256 release=$sha"

avail_kb="$(df -Pk "$BASE_DIR" | awk 'NR==2 {print $4}')"
if [[ ! "$avail_kb" =~ ^[0-9]+$ ]] || [ "$avail_kb" -lt "$MIN_FREE_KB" ]; then
  echo "Rejected deploy: insufficient free disk space on ${BASE_DIR} (${avail_kb} KiB < ${MIN_FREE_KB} KiB)" >&2
  exit 1
fi

stage="$(mktemp -d "${BASE_DIR}/.host-stage-${short_sha}-XXXXXX")"
resume_before_ddl=0
migration_pending=0
partial=""
cleanup() {
  local status=$?
  set +e
  if (( migration_pending )); then
    systemctl stop "$SERVICE_NAME" || echo "CRITICAL: confirm Host is stopped" >&2
    echo "Migration recovery required. Keep writers paused and review $snapshot and $pending." >&2
  elif (( resume_before_ddl )); then
    systemctl start "$SERVICE_NAME" || echo "Could not restart pre-migration Host" >&2
  fi
  if [[ -n "$partial" ]]; then
    rm -f -- "$partial"
  fi
  rm -rf "$stage"
  exit "$status"
}
trap cleanup EXIT

python3 -c '
import sys
import tarfile
from pathlib import Path

dest = Path(sys.argv[1]).resolve(strict=True)
MAX_BYTES = 512 * 1024 * 1024
MAX_ENTRIES = 10_000
ALLOWED_EXACT = {"bin/pm-host", "bin/pm-host.sha256"}
ALLOWED_PREFIXES = ("worker/", "proofmesh/schema/")
remaining = MAX_BYTES

try:
    with tarfile.open(fileobj=sys.stdin.buffer, mode="r|gz") as ar:
        for count, item in enumerate(ar, 1):
            if count > MAX_ENTRIES:
                raise SystemExit("Rejected archive: too many entries")
            raw = item.name
            while raw.startswith("./"):
                raw = raw[2:]
            if not raw or raw == ".":
                continue
            rel = Path(raw)
            if rel.is_absolute() or ".." in rel.parts:
                raise SystemExit(f"Rejected archive: unsafe path {item.name!r}")
            if item.isdir():
                continue
            if not item.isfile() or item.issym() or item.islnk() or item.size < 0:
                raise SystemExit(f"Rejected archive: non-regular entry {item.name!r}")
            s = rel.as_posix()
            if s not in ALLOWED_EXACT and not s.startswith(ALLOWED_PREFIXES):
                raise SystemExit(f"Rejected archive: unexpected entry {s!r}")
            remaining -= item.size
            if remaining < 0:
                raise SystemExit("Rejected archive: exceeds 512 MiB limit")
            target = (dest / rel).resolve(strict=False)
            if not target.is_relative_to(dest):
                raise SystemExit(f"Rejected archive: escaping path {item.name!r}")
            target.parent.mkdir(parents=True, exist_ok=True)
            src = ar.extractfile(item)
            if src is None:
                raise SystemExit("Rejected archive: unreadable entry")
            copied = 0
            with target.open("xb") as out:
                while chunk := src.read(1024 * 1024):
                    copied += len(chunk)
                    if copied > item.size:
                        raise SystemExit("Rejected archive: size mismatch")
                    out.write(chunk)
except (tarfile.TarError, OSError) as exc:
    raise SystemExit(f"Rejected archive: {exc}")
' "$stage"

if find "$stage" \( -type l -o ! \( -type d -o -type f \) \) | grep -q .; then
  echo "Rejected archive: symbolic links or special files are not allowed" >&2
  exit 1
fi

# 1. Verify release archive contents and SHA-256 digests.
if [ -e "${stage}/worker/worker.pyz" ] || [ -L "${stage}/worker/worker.pyz" ]; then
  echo "Rejected archive: retired legacy worker/worker.pyz not allowed" >&2
  exit 1
fi

for req in "bin/pm-host" "bin/pm-host.sha256" "worker/pm-worker" "worker/pm-worker.sha256" "worker/worker-bundle.json"; do
  if [ ! -f "${stage}/${req}" ]; then
    echo "Rejected archive: missing ${req}" >&2
    exit 1
  fi
  if [ -L "${stage}/${req}" ]; then
    echo "Rejected archive: symlink not allowed at ${req}" >&2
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

chmod 0755 "$stage" "${stage}/bin" "${stage}/bin/pm-host"
chmod 0644 "${stage}/bin/pm-host.sha256"
find "${stage}/worker" -type d -exec chmod 0755 {} +
find "${stage}/worker" -type f -exec chmod 0644 {} +
chmod 0755 "${stage}/worker/pm-worker"
if [ -d "${stage}/proofmesh" ] && [ ! -L "${stage}/proofmesh" ]; then
  find "${stage}/proofmesh" -type d -exec chmod 0755 {} +
  find "${stage}/proofmesh" -type f -exec chmod 0644 {} +
fi

echo "==> Pre-switch check: pm-worker self-check..."
# Even --version executes the staged binary. Drop privileges and close the deploy lock.
worker_ver="$(runuser -u "$SERVICE_USER" -- "${stage}/worker/pm-worker" --version 9>&-)"
echo "    pm-worker version=${worker_ver}"

# 2. Run the ledger check after validating the managed link and before switching.
ts="$(date -u +%Y%m%dT%H%M%SZ)"
deployed_at="${ts:0:4}-${ts:4:2}-${ts:6:2}T${ts:9:2}:${ts:11:2}:${ts:13:2}Z"
# readlink -f also succeeds for a missing last component on first install.
live_bin="${BIN_DIR}/pm-host"
release_file="${BIN_DIR}/pm-host.release"
prev_release_backup="${stage}/prev-pm-host.release"
if [ -f "$release_file" ]; then
  cp -p "$release_file" "$prev_release_backup"
fi
prev_bin=""
if [[ -L "$live_bin" ]]; then
  prev_bin="$(readlink -e -- "$live_bin" || true)"
elif [[ -e "$live_bin" ]]; then
  echo "Refusing to replace non-symlink $live_bin" >&2
  exit 1
fi

# Only local, one-shot approval for this exact upload permits downtime and DDL. SSH accepts SHA only.
window="$BASE_DIR/.host-migration-window"
pending="$BASE_DIR/.host-migration-pending"
if [[ -e "$pending" || -L "$pending" ]]; then
  echo "Migration recovery pending. Follow docs/host-rollback.md before another deploy." >&2
  exit 1
fi
if [[ ! -f "$SERVER_ENV" || ! -f "$HOST_ENV" ]]; then
  echo "Missing Host environment files for migration checks" >&2
  exit 1
fi
host_command() {
  su -s /bin/bash "$SERVICE_USER" -c "set -ea; source '$SERVER_ENV'; source '$HOST_ENV'; exec '$stage/bin/pm-host' $1" 9>&-
}

if [[ -e "$window" || -L "$window" ]]; then
  if [[ ! -f "$window" || -L "$window" || ! -O "$window" || "$(<"$window")" != "$sha" ]] \
      || (( (8#$(stat -c '%a' "$window") & 022) != 0 )); then
    echo "Invalid local migration window or release SHA mismatch" >&2
    exit 1
  fi

  # Keep dumps outside the disposable upload and inaccessible to the uploader.
  backups="$BASE_DIR/backups"
  if [[ ! -e "$backups" ]]; then
    mkdir -m 0700 "$backups"
  fi
  if [[ -L "$backups" || ! -O "$backups" || "$(stat -c '%a' "$backups")" != 700 ]]; then
    echo "Expected a private receiver-owned backup directory" >&2
    exit 1
  fi
  partial="$(mktemp "$backups/$sha-XXXXXXXX.partial")"
  snapshot="${partial%.partial}.dump"
  was_active=0
  if systemctl is-active --quiet "$SERVICE_NAME"; then
    was_active=1
  fi
  systemctl stop "$SERVICE_NAME"
  resume_before_ddl=$was_active
  # A local libpq service avoids passing the Host DSN through argv or SSH.
  runuser -u "$SERVICE_USER" -- pg_dump --dbname=service=proofmesh-staging \
    --format=custom --no-password --lock-wait-timeout=5s 9>&- >"$partial"
  test -s "$partial"
  runuser -u "$SERVICE_USER" -- pg_restore --list 9>&- <"$partial" >/dev/null
  mv -T "$partial" "$snapshot"
  partial=""
  printf '%s\n' "$prev_bin" >"$snapshot.previous"
  if [[ -f "$prev_release_backup" ]]; then
    cp -p "$prev_release_backup" "$snapshot.release"
  fi
  echo "==> Verified pre-migration archive catalog: $snapshot"

  # From here until all smoke checks pass, never boot an old Host against
  # potentially committed DDL, even on an interrupted or ambiguous result.
  mv -T "$window" "$pending"
  migration_pending=1
  echo "STAGING_MIGRATION mode=approved"
  host_command --migrate
else
  echo "STAGING_MIGRATION mode=check-only"
fi
host_command --check-migrations

# 3. Install binary and worker artifacts after validating the database.
target_bin="${BIN_DIR}/pm-host-${short_sha}-${ts}"
install -o root -g "$SERVICE_GROUP" -m 0755 "${stage}/bin/pm-host" "$target_bin"

worker_target="${WORKER_RELEASES_DIR}/${short_sha}-${ts}"
mkdir -p "$worker_target"
install -o root -g "$SERVICE_GROUP" -m 0755 "${stage}/worker/pm-worker" "${worker_target}/pm-worker"
install -o root -g "$SERVICE_GROUP" -m 0644 "${stage}/worker/pm-worker.sha256" "${worker_target}/pm-worker.sha256"
install -o root -g "$SERVICE_GROUP" -m 0644 "${stage}/worker/worker-bundle.json" "${worker_target}/worker-bundle.json"
chown -R root:"$SERVICE_GROUP" "$worker_target"
chmod 0755 "$worker_target"

echo "==> Switching ${BIN_DIR}/pm-host -> ${target_bin} (prev: ${prev_bin:-none})"
printf 'sha=%s\ndeployed_at=%s\nbinary=%s\nworker=%s\n' "$sha" "$deployed_at" "$target_bin" "$worker_target" > "${BIN_DIR}/.pm-host.release.next"
chmod 0644 "${BIN_DIR}/.pm-host.release.next"
mv -Tf "${BIN_DIR}/.pm-host.release.next" "$release_file"
ln -sfn "$target_bin" "${BIN_DIR}/.pm-host.next"
mv -Tf "${BIN_DIR}/.pm-host.next" "${BIN_DIR}/pm-host"

# 4. Restart and verify loopback health. Binary rollback is safe only without DDL.
echo "==> Restarting ${SERVICE_NAME}..."
rollback() {
  if (( migration_pending )); then
    echo "Host failed after migration. Binary-only rollback is unsafe." >&2
    exit 1
  fi
  echo "ERROR: ${SERVICE_NAME} failed health check; rolling back to ${prev_bin:-none}" >&2
  journalctl -u "$SERVICE_NAME" -n 30 --no-pager >&2 || true
  if [ -f "$prev_release_backup" ]; then
    cp -p "$prev_release_backup" "${BIN_DIR}/.pm-host.release.rollback"
    chmod 0644 "${BIN_DIR}/.pm-host.release.rollback"
    mv -Tf "${BIN_DIR}/.pm-host.release.rollback" "$release_file"
  else
    rm -f -- "$release_file"
  fi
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

# Commit worker symlink and previous-binary marker only after pm-host passes health check.
ln -sfn "$worker_target" "${BASE_DIR}/worker/.current.next"
mv -Tf "${BASE_DIR}/worker/.current.next" "${BASE_DIR}/worker/current"

if [ -n "$prev_bin" ] && [ "$prev_bin" != "$target_bin" ] && [ -x "$prev_bin" ]; then
  ln -sfn "$prev_bin" "${BIN_DIR}/.pm-host.prev.next"
  mv -Tf "${BIN_DIR}/.pm-host.prev.next" "${BIN_DIR}/pm-host.previous"
fi

if (( migration_pending )); then
  mv -T "$pending" "$snapshot.completed"
  resume_before_ddl=0
  migration_pending=0
fi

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
