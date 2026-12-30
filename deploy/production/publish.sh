#!/usr/bin/env bash
# Only protected main push jobs may invoke this script.
# Phases:
#   host     - assemble candidate, build/verify GHCR image, cut over Host + verifier lanes, emit receipt
#   channels - verify Host is live on GITHUB_SHA, push v3-dist, verify Raw CDN, cut over assets/web
#   release  - zero-SSH GitHub Release creation/upload/publication + download byte-parity verification
#   all      - run host, channels, and release sequentially (default)
set -euo pipefail

PHASE="${1:-all}"
case "$PHASE" in
  all|host|channels|release) ;;
  *) echo "Unsupported publish phase: $PHASE (expected: all|host|channels|release)" >&2; exit 2 ;;
esac

[[ "$GITHUB_REPOSITORY" == ProofMesh-org/ProofMesh && "$GITHUB_REF" == refs/heads/main ]]
[[ "$GITHUB_EVENT_NAME" == push && $(git rev-parse HEAD) == "$GITHUB_SHA" ]]
bash scripts/validate_production_origin.sh
live="$PROOFMESH_PRODUCTION_ORIGIN"

work=$(mktemp -d "$RUNNER_TEMP/release.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

init_ssh() {
  : "${DEPLOY_KEY:?}" "${KNOWN_HOSTS:?}" "${DEPLOY_HOST:?}" "${DEPLOY_USER:?}"
  [[ "$DEPLOY_USER" =~ ^[a-z_][a-z0-9_-]*$ && "$DEPLOY_HOST" =~ ^[a-zA-Z0-9][a-zA-Z0-9.-]*$ ]]
  umask 077
  printf '%s\n' "$DEPLOY_KEY" > "$work/key"
  printf '%s\n' "$KNOWN_HOSTS" > "$work/hosts"
  unset DEPLOY_KEY KNOWN_HOSTS
  umask 022
}

remote() {
  ssh -i "$work/key" -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile="$work/hosts" -o ConnectTimeout=15 -o ServerAliveInterval=15 \
    -p "${DEPLOY_PORT:-22}" "$DEPLOY_USER@$DEPLOY_HOST" "$@"
}

require_tip() {
  test "$(gh api "repos/$GITHUB_REPOSITORY/commits/main" --jq .sha)" = "$GITHUB_SHA"
}

client_repo=https://github.com/ProofMesh-org/proofmesh-client.git
channel=refs/heads/v3-dist
init_client_git() {
  : "${CLIENT_TOKEN:?}"
  umask 077
  cat > "$work/askpass" <<'EOF'
#!/bin/sh
printf '%s\n' "$CLIENT_TOKEN"
EOF
  chmod 700 "$work/askpass"
  umask 022
  git init --quiet --bare "$work/client.git"
}

client_git() {
  GIT_ASKPASS="$work/askpass" GIT_TERMINAL_PROMPT=0 git -C "$stage/client" \
    -c credential.username=x-access-token -c credential.helper= "$@"
}

prepare_client() (
  export GIT_AUTHOR_DATE="$commit_date" GIT_COMMITTER_DATE="$commit_date"
  export GIT_DIR="$work/client.git" GIT_WORK_TREE="$stage/client"
  client_git add -- .
  tree=$(client_git write-tree)
  parent=()
  published=$(client_git ls-remote "$client_repo" "$channel")
  if [[ -n "$published" ]]; then
    client_git fetch -q --depth=1 "$client_repo" "$channel"
    if [[ $(client_git rev-parse 'FETCH_HEAD^{tree}') == "$tree" ]]; then
      client_git rev-parse FETCH_HEAD
      exit 0
    fi
    parent=(-p FETCH_HEAD)
  fi
  client_git -c user.name=github-actions -c user.email=github-actions@users.noreply.github.com \
    commit-tree "$tree" "${parent[@]}" -m "Client $(jq -r .client deploy/production/release.json) for Engine $GITHUB_SHA"
)

stage="$work/release"
mkdir "$stage"
archive=candidate/production-host/pm-host-release.tar.gz
kit=candidate/production-host-verifier-lanes/pm-verifier-lanes-linux-amd64.tar.gz
receipt_in="${PUBLISH_RECEIPT_IN:-candidate/production-publish-receipt}"

if [[ "$PHASE" == all || "$PHASE" == host ]]; then
init_ssh
init_client_git
require_tip
test "$(remote origin-v1 "$live")" = "production-origin-v1"
previous=$(remote status)
[[ "$previous" =~ ^[a-f0-9]{40}$ ]]
git merge-base --is-ancestor "$previous" "$GITHUB_SHA"

# Assemble from the same artifacts tested by both native runners.
expected_lanes=${EXPECTED_VERIFY_LANES:-}
bash scripts/check_verifier_lanes.sh "$expected_lanes" "$live" --validate-only
(cd "$(dirname "$kit")" && sha256sum -c pm-verifier-lanes-linux-amd64.tar.gz.sha256)
tar -xOf "$kit" ./bundle.json | jq -e --arg engine "$GITHUB_SHA" \
  --arg verifier "$(jq -er .verifier.commit tests/cross_repo/workbenches-v1.json)" \
  '.engine == $engine and .verifier == $verifier'
tar -xzf "$archive" -C "$stage" --no-same-owner --no-same-permissions ./bin ./worker
if find "$stage" -type l | grep -q .; then
  echo "Rejected archive: symbolic links are not allowed" >&2
  exit 1
fi
tar -xOf "$kit" ./bin/pm-worker | cmp - "$stage/worker/pm-worker"
tar -xOf "$archive" ./proofmesh/schema/sql/manifest.json > "$stage/manifest.json"
cp -R candidate/production-web "$stage/web"
mv "$stage/web/web-manifest.json" "$stage/web/web-sha256.txt" "$stage/"
mkdir "$stage/client"
cp candidate/production-client/{client.pyz,client.pyz.sha256,client-bundle.json,install.sh,install.ps1} "$stage/client/"
mkdir -p "$stage/web/client/v3"
cp candidate/production-client/hosted/{client.pyz,client.pyz.sha256,client-bundle.json,install.sh,install.ps1} "$stage/web/client/v3/"
for f in client-bundle.json install.sh install.ps1; do
  sha256sum "$stage/web/client/v3/$f" | awk '{print $1}' > "$stage/web/client/v3/$f.sha256"
done
cmp deploy/verifier/compose.yml candidate/production-client/compose.yml
jq -e --arg sha "$GITHUB_SHA" --arg v "$VERSION" \
  '.engine_commit == $sha and .engine_version == $v' "$stage/worker/worker-bundle.json"

# Prepare a fast-forward update from a clean index before touching the host.
commit_date=$(git show -s --format=%cI HEAD)
client_commit=$(prepare_client)

# Recheck with the publisher's view before building. A concurrent publish or a
# retry must never overwrite an existing tag, even when the plan saw it missing.
source deploy/production/image.sh
if [[ "$NEW_IMAGE" == true ]]; then
  expected_digest=$(image_digest "$IMAGE")
  if [[ "$expected_digest" == missing ]]; then
    [[ "$previous" != "$GITHUB_SHA" ]]
    mkdir -p "$work/docker-worker/amd64" "$work/docker-worker/arm64"
    install -m 0755 "$stage/worker/pm-worker" "$work/docker-worker/amd64/pm-worker"
    install -m 0755 candidate/production-worker-arm64/pm-worker "$work/docker-worker/arm64/pm-worker"
    install -m 0555 deploy/verifier/participant-entrypoint.sh "$work/docker-worker/participant-entrypoint.sh"
    project_rev=$(jq -er '.goldbach_baseline.commit | select(test("^[0-9a-f]{40}$"))' deploy/production/release.json)
    require_tip
    docker buildx build --network=none --platform linux/amd64,linux/arm64 \
      --build-arg "PROJECT_REVISION=$project_rev" \
      --label "org.opencontainers.image.revision=$GITHUB_SHA" \
      --metadata-file "$work/build.json" \
      -f deploy/verifier/Dockerfile -t "$IMAGE" --push "$work/docker-worker"
    expected_digest=$(jq -er '."containerimage.digest"' "$work/build.json")
  fi
else
  [[ "$NEW_IMAGE" == false ]]
  expected_digest=${IMAGE_DIGEST:?}
fi
mkdir "$work/anonymous"
digest=$(DOCKER_CONFIG="$work/anonymous" image_digest "$IMAGE")
[[ "$digest" =~ ^sha256:[a-f0-9]{64}$ && "$digest" == "$expected_digest" ]] || {
  echo "Public digest no longer matches the verified image for $IMAGE" >&2
  exit 1
}
revision=$(DOCKER_CONFIG="$work/anonymous" image_revision "$IMAGE" "$digest")
[[ "$NEW_IMAGE" == false || "$revision" == "$GITHUB_SHA" ]]
jq --arg engine "$GITHUB_SHA" --arg version "$VERSION" --arg image "$IMAGE" --arg digest "$digest" \
  --arg client_version "$(jq -er .client_version "$stage/client/client-bundle.json")" \
  --arg web_sha256 "$(sha256sum "$stage/web-sha256.txt" | cut -d' ' -f1)" \
  --arg production_origin "$PROOFMESH_PRODUCTION_ORIGIN" \
  --arg channel "$client_commit" '. + {$engine,$version,$image,$digest,$client_version,$web_sha256,$channel,$production_origin}' \
  deploy/production/release.json > "$stage/release.json"

require_tip
tar -czf - -C "$stage" . | remote host "$previous" "$GITHUB_SHA"
# The receiver verifies the running executable, loopback and public APIs before returning.
curl -fsS --compressed --max-time 15 "$live/api/web/bootstrap" | jq -e --arg origin "$live" --arg sha "$GITHUB_SHA" '.commit == $sha and .installer_origin == $origin and .installer_channel == "stable"' >/dev/null
bash scripts/check_verifier_lanes.sh "$expected_lanes" "$live"

if [[ -n "${PUBLISH_RECEIPT_DIR:-}" ]]; then
  mkdir -p "$PUBLISH_RECEIPT_DIR"
  cp "$stage/release.json" "$PUBLISH_RECEIPT_DIR/release.json"
  printf '%s\n' "$client_commit" > "$PUBLISH_RECEIPT_DIR/client-commit.txt"
  printf '%s\n' "$commit_date" > "$PUBLISH_RECEIPT_DIR/commit-date.txt"
fi
fi

if [[ "$PHASE" == all || "$PHASE" == channels ]]; then
  if [[ "$PHASE" == channels ]]; then
    init_ssh
    init_client_git
    require_tip
    test "$(remote origin-v1 "$live")" = "production-origin-v1"
    jq -e --arg origin "$live" '.production_origin == $origin' "$receipt_in/release.json" >/dev/null
    live_host=$(remote status)
    if [[ "$live_host" != "$GITHUB_SHA" ]]; then
      echo "Refusing channels publish: live Host is ${live_host}, expected ${GITHUB_SHA}" >&2
      exit 1
    fi
    mkdir -p "$stage/client"
    cp candidate/production-client/{client.pyz,client.pyz.sha256,client-bundle.json,install.sh,install.ps1} "$stage/client/"
    expected_client_commit=$(tr -d '\r\n' < "$receipt_in/client-commit.txt")
    commit_date=$(tr -d '\r\n' < "$receipt_in/commit-date.txt")
    [[ "$expected_client_commit" =~ ^[a-f0-9]{40}$ ]]
    client_commit=$(prepare_client)
    if [[ "$client_commit" != "$expected_client_commit" ]]; then
      echo "Refusing channels publish: v3-dist commit mismatch (${client_commit} != ${expected_client_commit})" >&2
      exit 1
    fi
  fi

  require_tip
  GIT_DIR="$work/client.git" client_git push "$client_repo" "$client_commit:$channel"
  base=https://raw.githubusercontent.com/ProofMesh-org/proofmesh-client/v3-dist
  cdn_attempts=${CDN_POLL_ATTEMPTS:-21}
  cdn_interval=${CDN_POLL_INTERVAL:-15}
  for attempt in $(seq 1 "$cdn_attempts"); do
    ready=true
    for file in "$stage"/client/*; do
      if ! curl -fsS --max-time 20 "$base/${file##*/}" | cmp -s - "$file"; then
        ready=false
        break
      fi
    done
    if "$ready"; then break; fi
    sleep "$cdn_interval"
  done
  "$ready"
  require_tip
  remote assets "$GITHUB_SHA" "$GITHUB_SHA"
fi

if [[ "$PHASE" == all || "$PHASE" == release ]]; then
  require_tip
  if [[ "$PHASE" == release ]]; then
    jq -e --arg engine "$GITHUB_SHA" --arg version "$VERSION" --arg origin "$live" \
      '.engine == $engine and .version == $version and .production_origin == $origin' "$receipt_in/release.json"
    cp "$receipt_in/release.json" "$stage/release.json"
    (cd "$(dirname "$kit")" && sha256sum -c pm-verifier-lanes-linux-amd64.tar.gz.sha256)
    tar -xzf "$archive" -C "$stage" --no-same-owner --no-same-permissions ./worker
    if find "$stage/worker" -type l | grep -q .; then
      echo "Rejected archive: symbolic links are not allowed" >&2
      exit 1
    fi
    jq -e --arg sha "$GITHUB_SHA" --arg v "$VERSION" \
      '.engine_commit == $sha and .engine_version == $v' "$stage/worker/worker-bundle.json"
  fi

  tag="v$VERSION"
  if ! gh release view "$tag" >/dev/null 2>&1; then
    gh release create "$tag" --target "$GITHUB_SHA" --draft --generate-notes --title "ProofMesh $VERSION"
  fi
  if [[ $(gh release view "$tag" --json isDraft --jq .isDraft) == true ]]; then
    test "$(gh release view "$tag" --json targetCommitish --jq .targetCommitish)" = "$GITHUB_SHA"
    cp "$archive" "$work/proofmesh-engine-$VERSION-linux-amd64.tar.gz"
    gh release upload "$tag" "$work/proofmesh-engine-$VERSION-linux-amd64.tar.gz" \
      "$kit" "$kit.sha256" \
      "$stage"/worker/{pm-worker,pm-worker.sha256,worker-bundle.json} "$stage/release.json" --clobber
    gh release edit "$tag" --draft=false --latest
  fi
  test "$(gh api "repos/$GITHUB_REPOSITORY/commits/$tag" --jq .sha)" = "$GITHUB_SHA"
  test "$(gh api "repos/$GITHUB_REPOSITORY/releases/latest" --jq .tag_name)" = "$tag"
  gh release download "$tag" --pattern release.json --output - | cmp - "$stage/release.json"
  gh release download "$tag" --pattern "${kit##*/}" --output - | cmp - "$kit"
  gh release download "$tag" --pattern "${kit##*/}.sha256" --output - | cmp - "$kit.sha256"
  cat "$stage/release.json" >> "$GITHUB_STEP_SUMMARY"
fi
