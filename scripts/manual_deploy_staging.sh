#!/usr/bin/env bash
# Fast manual staging deploy helper for ProofMesh.
# Downloads a built pm-host-staging-release artifact from GitHub Actions (or uses
# a local .tar.gz), streams it over SSH to proofmesh-host-deploy, and runs
# scripts/staging_smoke.sh with EXPECTED_SHA verification.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

REPO="${GITHUB_REPO:-ProofMesh-org/ProofMesh}"
BRANCH="${STAGING_BRANCH:-dev}"
WORKFLOW="${STAGING_WORKFLOW:-deploy-staging.yml}"
ARTIFACT_NAME="${STAGING_ARTIFACT_NAME:-pm-host-staging-release}"
SSH_TARGET="${SSH_TARGET:-proofmesh-staging}"
STAGING_HEALTH_BASE="${STAGING_HEALTH_BASE:-${PROOFMESH_STAGING_ORIGIN:-}}"
STAGING_SMOKE_RETRIES="${STAGING_SMOKE_RETRIES:-4}"

RUN_ID=""
ARCHIVE=""
SHA=""
SKIP_SMOKE=0
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: scripts/manual_deploy_staging.sh [OPTIONS]

Deploy a built ProofMesh staging release archive over SSH and immediately run
scripts/staging_smoke.sh with EXPECTED_SHA verification.

Source modes (mutually exclusive):
  (default)                      Auto-pick the latest Deploy Staging run on dev
                                 that has a live pm-host-staging-release artifact
  --run-id <id>                  Download pm-host-staging-release from a specific
                                 GitHub Actions run ID
  --archive <path> --sha <sha>   Deploy a local pm-host-release.tar.gz directly

Options:
  --sha <sha>                    Override commit SHA (7-40 hex; required with --archive)
  --target <ssh-target>          SSH host alias or user@host (default: $SSH_TARGET or proofmesh-staging)
  --repo <owner/repo>            GitHub repository (default: ProofMesh-org/ProofMesh)
  --branch <branch>              Branch for auto-pick (default: dev)
  --artifact <name>              Artifact name (default: pm-host-staging-release)
  --base-url <url>               Staging base URL for smoke check
                                 (or PROOFMESH_STAGING_ORIGIN)
  --skip-smoke                   Skip post-deploy scripts/staging_smoke.sh
  --dry-run                      Resolve artifact/SHA and print planned command without SSH
  -h, --help                     Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --run-id)
      [ "$#" -ge 2 ] || { echo "ERROR: --run-id requires a value" >&2; exit 2; }
      RUN_ID="$2"
      shift 2
      ;;
    --archive)
      [ "$#" -ge 2 ] || { echo "ERROR: --archive requires a value" >&2; exit 2; }
      ARCHIVE="$2"
      shift 2
      ;;
    --sha)
      [ "$#" -ge 2 ] || { echo "ERROR: --sha requires a value" >&2; exit 2; }
      SHA="$2"
      shift 2
      ;;
    --target)
      [ "$#" -ge 2 ] || { echo "ERROR: --target requires a value" >&2; exit 2; }
      SSH_TARGET="$2"
      shift 2
      ;;
    --repo)
      [ "$#" -ge 2 ] || { echo "ERROR: --repo requires a value" >&2; exit 2; }
      REPO="$2"
      shift 2
      ;;
    --branch)
      [ "$#" -ge 2 ] || { echo "ERROR: --branch requires a value" >&2; exit 2; }
      BRANCH="$2"
      shift 2
      ;;
    --artifact)
      [ "$#" -ge 2 ] || { echo "ERROR: --artifact requires a value" >&2; exit 2; }
      ARTIFACT_NAME="$2"
      shift 2
      ;;
    --base-url)
      [ "$#" -ge 2 ] || { echo "ERROR: --base-url requires a value" >&2; exit 2; }
      STAGING_HEALTH_BASE="$2"
      shift 2
      ;;
    --skip-smoke)
      SKIP_SMOKE=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument '$1'" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [ "$SKIP_SMOKE" -eq 0 ]; then
  : "${STAGING_HEALTH_BASE:?set PROOFMESH_STAGING_ORIGIN or --base-url}"
fi

if [[ ! "$ARTIFACT_NAME" =~ ^[A-Za-z0-9._-]+$ ]]; then
  echo "ERROR: invalid --artifact name '${ARTIFACT_NAME}'" >&2
  exit 2
fi

if [ -n "$RUN_ID" ] && [ -n "$ARCHIVE" ]; then
  echo "ERROR: --run-id and --archive cannot be used together" >&2
  exit 2
fi

if [ -n "$ARCHIVE" ]; then
  if [ ! -f "$ARCHIVE" ]; then
    echo "ERROR: local archive not found: ${ARCHIVE}" >&2
    exit 1
  fi
  if [ -z "$SHA" ]; then
    echo "ERROR: --sha <sha> is required when using --archive" >&2
    exit 2
  fi
fi

if [ "$DRY_RUN" -eq 0 ]; then
  command -v ssh >/dev/null 2>&1 || { echo "ERROR: 'ssh' not found in PATH" >&2; exit 2; }
fi

TMP_DIR=""
cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf -- "$TMP_DIR"
  fi
}
trap cleanup EXIT

if [ -z "$ARCHIVE" ]; then
  command -v gh >/dev/null 2>&1 || { echo "ERROR: 'gh' CLI not found in PATH (required without --archive)" >&2; exit 2; }

  if [ -z "$RUN_ID" ]; then
    echo "==> Searching latest '${WORKFLOW}' run on ${REPO}@${BRANCH} with live '${ARTIFACT_NAME}' artifact..."
    runs_tsv="$(gh run list \
      --repo "$REPO" \
      --workflow "$WORKFLOW" \
      --branch "$BRANCH" \
      --limit 20 \
      --json databaseId,headSha,status,conclusion,createdAt \
      --jq '.[] | [.databaseId, .headSha, .status, (.conclusion // ""), .createdAt] | @tsv' \
      | tr -d '\r')"

    if [ -z "$runs_tsv" ]; then
      echo "ERROR: no '${WORKFLOW}' runs found on ${REPO}@${BRANCH}" >&2
      exit 1
    fi

    while IFS=$'\t' read -r cand_id cand_sha cand_status cand_conclusion cand_created; do
      [ -z "$cand_id" ] && continue
      art_id="$(gh api "repos/${REPO}/actions/runs/${cand_id}/artifacts" \
        --jq ".artifacts[] | select(.name == \"${ARTIFACT_NAME}\" and (.expired | not)) | .id" \
        | tr -d '\r' | head -n 1 || true)"
      if [ -n "$art_id" ]; then
        RUN_ID="$cand_id"
        if [ -z "$SHA" ]; then
          SHA="$cand_sha"
        fi
        echo "    selected run_id=${RUN_ID} sha=${SHA} status=${cand_status} conclusion=${cand_conclusion:-none} created=${cand_created}"
        break
      fi
    done <<< "$runs_tsv"

    if [ -z "$RUN_ID" ]; then
      echo "ERROR: no recent '${WORKFLOW}' run on ${REPO}@${BRANCH} has an unexpired '${ARTIFACT_NAME}' artifact" >&2
      exit 1
    fi
  else
    if [[ ! "$RUN_ID" =~ ^[0-9]+$ ]]; then
      echo "ERROR: invalid --run-id '${RUN_ID}' (expected numeric workflow run ID)" >&2
      exit 2
    fi
    if [ -z "$SHA" ]; then
      SHA="$(gh run view "$RUN_ID" --repo "$REPO" --json headSha --jq '.headSha' | tr -d '\r')"
    fi
    echo "==> Using GitHub Actions run_id=${RUN_ID} sha=${SHA} (${REPO})"
  fi

  if [ "$DRY_RUN" -eq 0 ]; then
    TMP_DIR="$(mktemp -d)"
    echo "==> Downloading artifact '${ARTIFACT_NAME}' from run ${RUN_ID}..."
    gh run download "$RUN_ID" --repo "$REPO" --name "$ARTIFACT_NAME" --dir "$TMP_DIR"
    if [ -f "${TMP_DIR}/pm-host-release.tar.gz" ]; then
      ARCHIVE="${TMP_DIR}/pm-host-release.tar.gz"
    else
      ARCHIVE="$(find "$TMP_DIR" -maxdepth 2 -type f -name '*.tar.gz' | head -n 1 || true)"
    fi
    if [ -z "$ARCHIVE" ] || [ ! -f "$ARCHIVE" ]; then
      echo "ERROR: downloaded artifact '${ARTIFACT_NAME}' did not contain a .tar.gz archive" >&2
      exit 1
    fi
  fi
fi

sha="$(printf '%s' "$SHA" | tr -d ' \t\r\n' | tr '[:upper:]' '[:lower:]')"
if [[ ! "$sha" =~ ^[0-9a-f]{7,40}$ ]]; then
  echo "ERROR: invalid commit SHA '${sha}' (expected 7-40 hex characters)" >&2
  exit 2
fi

if [ "$DRY_RUN" -eq 1 ]; then
  echo "[DRY-RUN] target=${SSH_TARGET} sha=${sha} run_id=${RUN_ID:-none} archive=${ARCHIVE:-<download:${ARTIFACT_NAME}>}"
  echo "[DRY-RUN] ssh -o Compression=no \"${SSH_TARGET}\" \"/usr/local/libexec/proofmesh-host-deploy ${sha}\" < \"${ARCHIVE:-pm-host-release.tar.gz}\""
  if [ "$SKIP_SMOKE" -eq 0 ]; then
    echo "[DRY-RUN] STAGING_HEALTH_BASE=${STAGING_HEALTH_BASE} EXPECTED_SHA=${sha} bash \"${SCRIPT_DIR}/staging_smoke.sh\""
  fi
  exit 0
fi

archive="$ARCHIVE"
archive_bytes="$(wc -c < "$archive" | tr -d ' \t')"
archive_mib="$(awk -v b="$archive_bytes" 'BEGIN { printf "%.2f", b / 1048576 }')"

echo "==> Streaming ${archive} (${archive_bytes} bytes / ${archive_mib} MiB) -> ${SSH_TARGET} (sha=${sha})..."
start_ts="$(date +%s)"
ssh \
  -o Compression=no \
  -o ServerAliveInterval=15 \
  -o ServerAliveCountMax=4 \
  -o TCPKeepAlive=yes \
  "$SSH_TARGET" \
  "/usr/local/libexec/proofmesh-host-deploy ${sha}" < "$archive"
elapsed="$(( $(date +%s) - start_ts ))"
if [ "$elapsed" -gt 0 ]; then
  rate_kib="$(awk -v b="$archive_bytes" -v s="$elapsed" 'BEGIN { printf "%.1f", (b / 1024) / s }')"
  echo "==> SSH deploy completed in ${elapsed}s (${archive_bytes} bytes, avg ${rate_kib} KiB/s)"
else
  echo "==> SSH deploy completed in <1s (${archive_bytes} bytes)"
fi

if [ "$SKIP_SMOKE" -eq 1 ]; then
  echo "==> Skipping staging_smoke.sh (--skip-smoke)"
  exit 0
fi

echo "==> Running post-deploy staging smoke check (EXPECTED_SHA=${sha})..."
STAGING_HEALTH_BASE="$STAGING_HEALTH_BASE" \
EXPECTED_SHA="$sha" \
STAGING_SMOKE_RETRIES="$STAGING_SMOKE_RETRIES" \
  bash "${SCRIPT_DIR}/staging_smoke.sh"
