#!/usr/bin/env bash
# Run at repository root after assembling the normal Host archive.
set -euo pipefail
host_bin=${1:?host tool directory}
server=${2:?pinned queue server}
worker=${3:?already stripped release worker}
out=${4:?artifact directory}
[[ "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ ]]
pin=$(jq -er '.verifier.commit | select(test("^[0-9a-f]{40}$"))' tests/cross_repo/workbenches-v1.json)
[[ $(git -C independent-verifier rev-parse HEAD) == "$pin" ]]
src=deploy/verifier-lanes
kit=$(mktemp -d)
trap 'rm -rf -- "$kit"' EXIT
mkdir -p "$out" "$kit/bin"
install -m 0755 "$worker" "$kit/bin/pm-worker"
install -m 0755 "$server" "$kit/bin/pm-verifier-server"
install -m 0755 "$host_bin"/{verifier-deploy,verifier-shadow,pm-lake-merge} "$kit/bin/"
strip --strip-all "$kit"/bin/{pm-verifier-server,verifier-deploy,verifier-shadow,pm-lake-merge}
for binary in "$kit"/bin/*; do
  if readelf -l "$binary" | grep 'Requesting program interpreter' >/dev/null; then
    echo "Expected a static executable: $binary" >&2
    exit 1
  fi
done
# Explicit allowlist. Never collect env files, state, or an operator's key file.
install -m 0644 "$src"/{profile.example.json,pm-queue@.service,pm-lean@.service,94-delivery-lanes.conf,README.md} "$kit/"
install -m 0755 "$src"/{install-node.sh,activate-host.sh} scripts/check_verifier_lanes.sh "$kit/"
install -m 0644 deploy/lean4-delivery.example.json "$kit/"
jq -n --arg engine "$GITHUB_SHA" --arg verifier "$pin" \
  '{engine:$engine,verifier:$verifier,platform:"linux-amd64",schema_version:1}' > "$kit/bundle.json"
"$kit/bin/verifier-deploy" --help >/dev/null
"$kit/bin/pm-lake-merge" --help >/dev/null
(cd "$kit" && sha256sum -- bin/* *.json *.sh *.service *.conf README.md > SHA256SUMS && sha256sum -c SHA256SUMS)
# Pin file metadata so a rebuild of identical inputs produces the same archive.
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
    -czf "$out/pm-verifier-lanes-linux-amd64.tar.gz" -C "$kit" .
(cd "$out" && sha256sum pm-verifier-lanes-linux-amd64.tar.gz > pm-verifier-lanes-linux-amd64.tar.gz.sha256)
