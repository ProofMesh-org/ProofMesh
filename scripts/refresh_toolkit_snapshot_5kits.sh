#!/usr/bin/env bash
# Refresh and verify the five-kit Toolkit Schema v2 snapshot (#725 R5-6).
#
# Fetches the toolkit main branch, checks that all five merged parity kits
# (#777, #780, #781, #786, #787) exist at that exact commit, builds the
# snapshot with the production `toolkit_snapshot` example and verifies it
# through the production `toolkit_snapshot_health` example (5/5 exact-id hits
# with only_importable=true and zero non-kit / research_reference /
# literature_caveated / barrier_warning leakage).
#
# Usage:
#   scripts/refresh_toolkit_snapshot_5kits.sh [OUT.json] [EXPECTED_REVISION]
#
# Environment:
#   TOOLKIT_DIR     local toolkit checkout (default ../goldbach-grh-circle-toolkit)
#   TOOLKIT_REMOTE  git remote to fetch (default upstream)
#   TOOLKIT_BRANCH  toolkit branch (default main)
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TOOLKIT_DIR=${TOOLKIT_DIR:-"$REPO_ROOT/../goldbach-grh-circle-toolkit"}
TOOLKIT_REMOTE=${TOOLKIT_REMOTE:-upstream}
TOOLKIT_BRANCH=${TOOLKIT_BRANCH:-main}
SOURCE_REPO=${SOURCE_REPO:-https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit}
OUT=${1:-"$REPO_ROOT/../toolkit-catalog.json"}
EXPECTED_REVISION=${2:-}

KITS=(
  VaughanHeathBrownKitCore
  LargeSieveDispersionKitCore
  ReflectedCorrelationKitCore
  HeathBrownIdentityKitCore
  VaughanLargeSieveBridgeKitCore
)

if ! git -C "$TOOLKIT_DIR" rev-parse --git-dir >/dev/null 2>&1; then
  echo "error: TOOLKIT_DIR '$TOOLKIT_DIR' is not a git checkout" >&2
  exit 1
fi

git -C "$TOOLKIT_DIR" fetch "$TOOLKIT_REMOTE" "$TOOLKIT_BRANCH"
revision=$(git -C "$TOOLKIT_DIR" rev-parse "$TOOLKIT_REMOTE/$TOOLKIT_BRANCH^{commit}")
if [[ -n "$EXPECTED_REVISION" && "$revision" != "$EXPECTED_REVISION" ]]; then
  echo "error: toolkit $TOOLKIT_REMOTE/$TOOLKIT_BRANCH is $revision, expected $EXPECTED_REVISION" >&2
  exit 1
fi

for kit in "${KITS[@]}"; do
  if ! git -C "$TOOLKIT_DIR" cat-file -e "$revision:docs/catalog.d/$kit.json" 2>/dev/null; then
    echo "error: $revision has no catalog shard for $kit" >&2
    exit 1
  fi
  if ! git -C "$TOOLKIT_DIR" cat-file -e "$revision:lean/GoldbachCircleToolkit/$kit.lean" 2>/dev/null; then
    echo "error: $revision has no Lean module for $kit" >&2
    exit 1
  fi
done
echo "five kits present at $revision"

mkdir -p "$(dirname "$OUT")"
cargo run --locked --manifest-path "$REPO_ROOT/rust/Cargo.toml" -p pm-service --example toolkit_snapshot -- \
  --toolkit-dir "$TOOLKIT_DIR" \
  --revision "$revision" \
  --source-repo "$SOURCE_REPO" \
  --out "$OUT"

HEALTH_OUT="${OUT%.json}_health.json"
cargo run --locked --manifest-path "$REPO_ROOT/rust/Cargo.toml" -p pm-service --example toolkit_snapshot_health -- \
  --snapshot "$OUT" \
  --expected-revision "$revision" \
  --out "$HEALTH_OUT"

echo "snapshot:      $OUT"
echo "health report: $HEALTH_OUT"
echo "revision:      $revision"
