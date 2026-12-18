#!/usr/bin/env bash
# Refresh and verify the nine-kit Toolkit Schema v2 snapshot (#725 R5-6/R6).
#
# Fetches toolkit main, checks that all nine merged parity kits exist at that
# exact commit, builds and validates a *candidate* snapshot with the production
# loader/health example, and only then atomically replaces OUT.  The previously
# healthy snapshot is kept at OUT.prev and can be restored with --rollback.
#
# Usage:
#   scripts/refresh_toolkit_snapshot.sh [OUT.json] [EXPECTED_REVISION]
#   scripts/refresh_toolkit_snapshot.sh --rollback [OUT.json] [EXPECTED_REVISION]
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

KITS=(
  VaughanHeathBrownKitCore
  LargeSieveDispersionKitCore
  ReflectedCorrelationKitCore
  VaughanLargeSieveBridgeKitCore
  HeathBrownIdentityKitCore
  HarmanBuchstabSieveKitCore
  TrilinearBilinearDispersionKitCore
  BombieriVinogradovLevelKitCore
  SiegelWalfiszMajorArcKitCore
)

ROLLBACK=0
POSITIONAL=()
for arg in "$@"; do
  case "$arg" in
    --rollback) ROLLBACK=1 ;;
    -h|--help)
      sed -n '2,18p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      POSITIONAL+=("$arg")
      ;;
  esac
done

OUT=${POSITIONAL[0]:-"$REPO_ROOT/../toolkit-catalog.json"}
EXPECTED_REVISION=${POSITIONAL[1]:-}
BACKUP="${OUT}.prev"
HEALTH_OUT="${OUT%.json}_health.json"
OUT_DIR=$(dirname "$OUT")
# Every invocation gets its own temporary paths. Two cron/manual runs that
# overlap must never overwrite or delete each other's candidates/backups.
TMP_RUN_ID="$$.$(date +%s%N 2>/dev/null || date +%s).${RANDOM:-0}"
CANDIDATE="${OUT}.candidate.${TMP_RUN_ID}"
HEALTH_CANDIDATE="${HEALTH_OUT}.candidate.${TMP_RUN_ID}"
BACKUP_TMP="${BACKUP}.tmp.${TMP_RUN_ID}"

cleanup() {
  rm -f -- "$CANDIDATE" "$HEALTH_CANDIDATE" "$BACKUP_TMP"
}
trap cleanup EXIT

run_health() {
  local snapshot=$1
  local revision=$2
  local health_out=$3
  cargo run --locked --manifest-path "$REPO_ROOT/rust/Cargo.toml" \
    -p pm-service --example toolkit_snapshot_health -- \
    --snapshot "$snapshot" --expected-revision "$revision" --out "$health_out"
}

if [[ "$ROLLBACK" == "1" ]]; then
  if [[ ! -f "$BACKUP" ]]; then
    echo "error: no previous healthy snapshot at $BACKUP" >&2
    exit 1
  fi
  if [[ -z "$EXPECTED_REVISION" ]]; then
    EXPECTED_REVISION=$(grep -o '"revision":"[0-9a-f]*"' "$BACKUP" | head -n 1 | cut -d'"' -f4 || true)
  fi
  if [[ ${#EXPECTED_REVISION} -ne 40 ]]; then
    echo "error: --rollback needs EXPECTED_REVISION or a readable revision in $BACKUP" >&2
    exit 1
  fi
  mkdir -p "$OUT_DIR"
  cp -p -- "$BACKUP" "$CANDIDATE"
  run_health "$CANDIDATE" "$EXPECTED_REVISION" "$HEALTH_CANDIDATE"
  mv -f -- "$CANDIDATE" "$OUT"
  mv -f -- "$HEALTH_CANDIDATE" "$HEALTH_OUT"
  echo "rolled back:  $OUT"
  echo "health report: $HEALTH_OUT"
  echo "revision:     $EXPECTED_REVISION"
  exit 0
fi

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
echo "nine kits present at $revision"

mkdir -p "$OUT_DIR"

# Build into a candidate path first.  The production loader validates the
# candidate during generation, and the health check must pass before OUT is
# touched, so a corrupt or partial snapshot can never replace the good one.
cargo run --locked --manifest-path "$REPO_ROOT/rust/Cargo.toml" \
  -p pm-service --example toolkit_snapshot -- \
  --toolkit-dir "$TOOLKIT_DIR" \
  --revision "$revision" \
  --source-repo "$SOURCE_REPO" \
  --out "$CANDIDATE"

run_health "$CANDIDATE" "$revision" "$HEALTH_CANDIDATE"

if [[ -f "$OUT" ]]; then
  cp -p -- "$OUT" "$BACKUP_TMP"
  mv -f -- "$BACKUP_TMP" "$BACKUP"
fi
mv -f -- "$CANDIDATE" "$OUT"
mv -f -- "$HEALTH_CANDIDATE" "$HEALTH_OUT"

echo "snapshot:      $OUT"
echo "health report: $HEALTH_OUT"
echo "previous:      $BACKUP"
echo "revision:      $revision"
