#!/usr/bin/env bash
# Local-only operator action. No service restarts from GitHub or uploaded archives.
set -euo pipefail
umask 077
[[ $EUID == 0 && $# == 2 ]] || { echo 'Usage: sudo bash activate-host.sh HOST_ENV_DIR LANES|off|rollback' >&2; exit 2; }
lanes=$2
case "$lanes" in
  off|rollback) ;;
  *) inputs=$(realpath -e -- "$1");;
esac
cd "$(dirname "$0")"
sha256sum --check --quiet SHA256SUMS
base=http://127.0.0.1:8788
dir=/etc/proofmesh-lanes
dropin=/etc/systemd/system/pm-host.service.d
live=$dir/active.env
last=$dir/previous.env
install -d -m 0700 /run/proofmesh-lanes
exec 9>/run/proofmesh-lanes/deploy.lock
flock -w 15 9
install -d -m 0700 "$dir"
staging=$(mktemp -d "$dir/.activation.XXXXXXXX")
trap 'rm -rf -- "$staging"' EXIT
if [[ -f $live ]]; then
  cp "$live" "$staging/before"
else
  printf 'PM_VERIFY_DELIVERY_LANES=\n' > "$staging/before"
fi
case "$lanes" in
  off) printf 'PM_VERIFY_DELIVERY_LANES=\n' > "$staging/next";;
  rollback) cp "$last" "$staging/next";;
  *)
    # The service still runs with the previous configuration during all GETs.
    bin/verifier-deploy select "$inputs" "$lanes" "$base" "$staging/next"
    ;;
esac
expected=$(sed -n 's/^PM_VERIFY_DELIVERY_LANES=//p' "$staging/next")
bash check_verifier_lanes.sh "$expected" "$base" --validate-only
healthy() {
  local pid
  systemctl is-active --quiet pm-host || return 1
  pid=$(systemctl show --value -p MainPID pm-host) || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  grep -azFxq "PM_VERIFY_DELIVERY_LANES=$expected" "/proc/$pid/environ" || return 1
  if [[ -n "$expected" ]] && grep -aziEq '^PROOFMESH_RUST_BACKGROUND_TASKS=(0|false|no|off)$' "/proc/$pid/environ"; then
    return 1
  fi
  curl --silent --fail --compressed --max-time 5 "$base/api/runtime" |
    jq -e '.database_backend=="postgresql"' >/dev/null
}
if [[ -f $live ]] && cmp -s "$live" "$staging/next" && healthy; then
  bash check_verifier_lanes.sh "$expected" "$base"
  echo 'No change to the running Host.'
  exit 0
fi
mkdir -p "$dropin"
if [[ -e "$dropin/94-delivery-lanes.conf" ]]; then
  cmp -s 94-delivery-lanes.conf "$dropin/94-delivery-lanes.conf" || { echo 'Another drop-in owns this path' >&2; exit 1; }
else
  install -m 0644 94-delivery-lanes.conf "$dropin/"
fi
systemctl daemon-reload
start_candidate() {
  systemctl restart pm-host || return 1
  for _ in {1..24}; do
    if healthy; then
      bash check_verifier_lanes.sh "$expected" "$base" || return 1
      return 0
    fi
    sleep 1
  done
  return 1
}
# Retain the previous file even across an interrupted restart. A failed
# candidate must not consume the operator's prior working rollback target.
if [[ -f $last ]]; then cp "$last" "$staging/older"; fi
mv -fT "$staging/before" "$last"
mv -fT "$staging/next" "$live"
if ! start_candidate; then
  echo 'Lane activation failed, restoring the previous Host environment' >&2
  cp "$last" "$staging/revert"
  mv -fT "$staging/revert" "$live"
  if [[ -f $staging/older ]]; then mv -fT "$staging/older" "$last"; fi
  systemctl restart pm-host
  expected=$(sed -n 's/^PM_VERIFY_DELIVERY_LANES=//p' "$live")
  for _ in {1..24}; do
    if healthy; then echo 'Previous Host configuration restored.' >&2; exit 1; fi
    sleep 1
  done
  echo 'Previous Host did not become healthy. Check pm-host locally.' >&2
  exit 1
fi
echo "Host delivery lanes: ${expected:-off}"
