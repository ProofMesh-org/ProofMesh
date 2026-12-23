#!/usr/bin/env bash
# Run from a verified kit on the dedicated verifier node. No Host credentials
# beyond this queue's own submit token and receipt key. Never load env as shell.
set -euo pipefail
umask 077
[[ $EUID == 0 && ( $# == 3 || ( $# == 4 && $4 == --admit-root-packages ) ) ]] || {
  echo 'Usage: sudo bash install-node.sh SLUG QUEUE_ENV WORKER_ENV [--admit-root-packages]' >&2
  exit 2
}
lane=$1
case "$lane" in
  axioms|l2|build-l1|build-l2|certificate) ;;
  *) echo "Unknown queue" >&2; exit 2;;
esac
queue=$(realpath -e -- "$2")
worker=$(realpath -e -- "$3")
cd "$(dirname "$0")"
sha256sum --check --quiet SHA256SUMS
cfg=/etc/proofmesh-lanes
bin=/opt/proofmesh-lanes/$lane
project=/srv/pm-lean/$lane
units=/etc/systemd/system
user=pm-lean-$lane
install -d -m 0700 /run/proofmesh-lanes
exec 9>/run/proofmesh-lanes/deploy.lock
flock -w 15 9
# Do not silently repurpose a queue or replace its signing key on a retry.
for role in queue worker; do
  src=$worker
  if [[ $role == queue ]]; then src=$queue; fi
  dest="$cfg/$role/$lane.env"
  if [[ -e "$dest" ]] && ! cmp -s "$src" "$dest"; then
    echo "Existing $role configuration differs. Drain and archive before reprovisioning." >&2
    exit 1
  fi
done
# Only generated, unquoted role files are valid. Reject additional settings
# before systemd can interpret them. Keys and values are never logged.
validate_env() {
  local allowed=$1 file=$2
  LC_ALL=C awk -F= -v keys="$allowed" '
    NF != 2 || $1 !~ ("^PM_VERIFY_(" keys ")$") || seen[$1]++ ||
      $2 !~ /^[A-Za-z0-9_.:,+/-]+$/ { exit 1 }
  ' "$file" || { echo "Unexpected service environment entry" >&2; exit 1; }
}
shared='ENVIRONMENT|WORKER_ID|CAPABILITY|WORKER_TOKEN'
validate_env "$shared|SUBMIT_TOKEN|RECEIPT_KEY|BIND|STATE" "$queue"
validate_env "$shared|URL|LEAN_DIR|LEAN_BIN|LAKE_BIN|LEAN_TOOLCHAIN|PROJECT_REVISION|LAKE_MANIFEST_SHA256|LEAN_MEMORY_MB|LEAN_TIMEOUT_SECS|TOOLKIT_BIN|TOOLKIT_REPO|BUILD_MODULES" "$worker"
grep -Fxq "PM_VERIFY_STATE=/var/lib/pm-queue-$lane" "$queue"
grep -Fxq "PM_VERIFY_LEAN_DIR=$project" "$worker"
grep -Eq '^PM_VERIFY_BIND=127\.0\.0\.1:[0-9]{1,5}$' "$queue"
grep -Fxq "PM_VERIFY_URL=http://$(sed -n 's/^PM_VERIFY_BIND=//p' "$queue")" "$worker"
for key in ENVIRONMENT WORKER_ID CAPABILITY WORKER_TOKEN; do
  a=$(grep "^PM_VERIFY_${key}=" "$queue")
  b=$(grep "^PM_VERIFY_${key}=" "$worker")
  [[ $a == "$b" ]] || { echo "Queue/Worker mismatch for $key" >&2; exit 1; }
done
memory=$(sed -n 's/^PM_VERIFY_LEAN_MEMORY_MB=//p' "$worker")
[[ $memory =~ ^[1-9][0-9]{2,4}$ ]] && (( memory >= 256 && memory <= 32768 )) || exit 2
[[ -d $project && $(realpath -e "$project") == "$project" && -f $project/.proofmesh-revision && -f $project/lake-manifest.json ]]
for path in "$project/.workspace.lock" "$project/.lake" "$project/.lake/build" "$project/.lake/packages"; do
  [[ ! -L "$path" ]] || { echo 'Workspace and cache paths must be independent directories' >&2; exit 1; }
done
grep -Fxq "PM_VERIFY_PROJECT_REVISION=$(cat "$project/.proofmesh-revision")" "$worker"
grep -Fxq "PM_VERIFY_LAKE_MANIFEST_SHA256=$(sha256sum "$project/lake-manifest.json" | cut -d ' ' -f 1)" "$worker"
grep -Fxq "PM_VERIFY_LEAN_TOOLCHAIN=$(cat "$project/lean-toolchain")" "$worker"
if ! id "$user" >/dev/null 2>&1; then
  useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "$user"
fi
[[ $(id -u "$user") != 0 && $(id -gn "$user") == "$user" ]]
if [[ ! -e "$project/.workspace.lock" ]]; then
  install -m 0600 -o "$user" -g "$user" /dev/null "$project/.workspace.lock"
fi
install -d -m 0755 /opt/proofmesh-lanes "$bin" "$units/pm-lean@$lane.service.d"
install -d -m 0700 "$cfg" "$cfg/queue" "$cfg/worker"
# Lake asks Git about pinned dependency checkouts. In a read-only baseline
# owned by root, scope trust to the reviewed paths in this unit's mount
# namespace. No wildcard, user-wide or system-wide Git config changes.
gitconfig=$cfg/worker/$lane.gitconfig
if [[ ${4-} == --admit-root-packages ]]; then
  packages=$project/.lake/packages
  [[ -d $packages && ! -L $packages ]] || { echo 'Missing admitted package directory' >&2; exit 1; }
  temp=$(mktemp "$cfg/worker/.gitconfig.XXXXXXXX")
  trap 'rm -f -- "$temp"' EXIT
  if [[ -s /etc/gitconfig ]]; then
    runuser -u "$user" -- test -r /etc/gitconfig || { echo 'Private system Git configuration' >&2; exit 1; }
    cat /etc/gitconfig >> "$temp"
  fi
  printf '\n[safe]\n\tdirectory =\n' >> "$temp"
  for entry in "$packages"/*; do
    [[ -d $entry/.git ]] || continue
    [[ ${entry##*/} =~ ^[A-Za-z0-9_.-]+$ && $(realpath -e "$entry/.git") == "$entry/.git" ]] || exit 1
    for item in "$project" "$project/.lake" "$packages" "$entry" "$entry/.git"; do
      [[ $(stat -c %u "$item") == 0 && -z $(find "$item" -maxdepth 0 -perm /022 -print) ]] || {
        echo 'Require immutable root-managed package checkouts' >&2; exit 1;
      }
    done
    printf '\tdirectory = %s\n' "$entry" >> "$temp"
  done
  chmod 0644 "$temp"
  mv -fT "$temp" "$gitconfig"
fi
install -C -m 0600 "$queue" "$cfg/queue/$lane.env"
install -C -m 0600 "$worker" "$cfg/worker/$lane.env"
install -C -m 0755 bin/pm-verifier-server bin/pm-worker "$bin/"
install -C -m 0644 pm-queue@.service pm-lean@.service "$units/"
{
  echo '[Service]'
  echo "MemoryMax=$(( memory + 512 ))M"
  if [[ ${4-} == --admit-root-packages ]]; then
    echo "BindReadOnlyPaths=$gitconfig:/etc/gitconfig"
  fi
  if [[ "$lane" == build-* ]]; then
    # Only these workers can create build outputs, never replace the sources.
    if [[ ! -d $project/.lake ]]; then install -d -m 0755 "$project/.lake"; fi
    runuser -u "$user" -- test -x "$project/.lake" || { echo 'Inaccessible Lake directory' >&2; exit 1; }
    install -d -m 0750 -o "$user" -g "$user" "$project/.lake/build"
    echo "ReadWritePaths=$project/.lake/build"
  fi
} > "$units/pm-lean@$lane.service.d/50-resources.conf"
systemctl daemon-reload
echo "Installed $lane. After baseline review, start pm-queue@$lane and pm-lean@$lane."
