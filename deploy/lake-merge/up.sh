#!/usr/bin/env bash
# One-click launcher for ProofMesh multi-file Lake merge verifier (Docker Compose).
#
# Run locally from a repo checkout:
#   bash deploy/lake-merge/up.sh
# Or directly on any trusted Linux verifier server:
#   curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/main/deploy/lake-merge/up.sh | bash
set -euo pipefail

RAW_REF="${PM_LAKE_MERGE_REF:-main}"
RAW_BASE="https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/${RAW_REF}/deploy/lake-merge"
INSTALL_DIR="${PM_LAKE_MERGE_DIR:-}"
RUN_ONCE=0
IMAGE_OVERRIDE="${PM_LAKE_MERGE_IMAGE:-}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir)
      INSTALL_DIR="${2:?--dir requires a path}"
      shift 2
      ;;
    --image)
      IMAGE_OVERRIDE="${2:?--image requires an image reference}"
      shift 2
      ;;
    --run-once)
      RUN_ONCE=1
      shift
      ;;
    -h|--help)
      cat <<'EOF'
Usage: up.sh [--dir <install-dir>] [--image <ghcr-image>] [--run-once]

Prepares compose.yml + 0600 .env (auto-sizing jobs/memory from host RAM) and
launches the ProofMesh pm-lake-merge Docker container.
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if ! command -v docker >/dev/null 2>&1; then
  echo "ERROR: docker is required. Install Docker Engine + Compose plugin first." >&2
  exit 1
fi
if ! docker compose version >/dev/null 2>&1; then
  echo "ERROR: 'docker compose' (Compose v2 plugin) is required." >&2
  exit 1
fi

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -z "$INSTALL_DIR" ]]; then
  if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/compose.yml" ]]; then
    INSTALL_DIR="$SCRIPT_DIR"
  else
    INSTALL_DIR="${HOME}/proofmesh-lake-merge"
  fi
fi

mkdir -p "$INSTALL_DIR"
cd "$INSTALL_DIR"

if [[ ! -f compose.yml ]]; then
  echo "Downloading compose.yml and .env.example from ${RAW_BASE} ..."
  curl -fsSL --retry 3 "${RAW_BASE}/compose.yml" -o compose.yml
  curl -fsSL --retry 3 "${RAW_BASE}/.env.example" -o .env.example
fi

detect_defaults() {
  local mem_gib=16
  if [[ -r /proc/meminfo ]]; then
    local mem_kb
    mem_kb="$(awk '/^MemTotal:/ {print $2}' /proc/meminfo)"
    if [[ -n "$mem_kb" && "$mem_kb" -gt 0 ]]; then
      mem_gib=$(( mem_kb / 1024 / 1024 ))
    fi
  fi
  if [[ "$mem_gib" -le 20 ]]; then
    DEFAULT_JOBS=1
    DEFAULT_MEM_MB=8192
  elif [[ "$mem_gib" -le 48 ]]; then
    DEFAULT_JOBS=2
    DEFAULT_MEM_MB=10240
  else
    DEFAULT_JOBS=4
    DEFAULT_MEM_MB=12288
  fi
  echo "Detected ~${mem_gib} GiB RAM -> default PM_MULTI_MERGE_JOBS=${DEFAULT_JOBS}, PM_MULTI_MERGE_MEMORY_MB=${DEFAULT_MEM_MB}"
}

if [[ ! -f .env ]]; then
  detect_defaults
  host_url="${PM_MULTI_MERGE_HOST_URL:-}"
  token="${PM_MULTI_MERGE_TOKEN:-}"
  receipt_key="${PM_MULTI_MERGE_RECEIPT_KEY:-}"
  worker_id="${PM_MULTI_MERGE_WORKER_ID:-lake-merge-$(hostname -s 2>/dev/null || hostname)}"
  jobs="${PM_MULTI_MERGE_JOBS:-$DEFAULT_JOBS}"
  mem_mb="${PM_MULTI_MERGE_MEMORY_MB:-$DEFAULT_MEM_MB}"

  if [[ -z "$host_url" ]]; then
    if [[ -r /dev/tty ]]; then
      printf 'Host URL [http://127.0.0.1:18788]: ' >/dev/tty
      IFS= read -r host_url </dev/tty
    fi
    host_url="${host_url:-http://127.0.0.1:18788}"
  fi
  if [[ -z "$token" ]]; then
    if [[ ! -r /dev/tty ]]; then
      echo "ERROR: PM_MULTI_MERGE_TOKEN not set and no interactive TTY available." >&2
      exit 2
    fi
    printf 'Paste PM_MULTI_MERGE_TOKEN (hidden): ' >/dev/tty
    IFS= read -rs token </dev/tty
    printf '\n' >/dev/tty
  fi
  if [[ -z "$receipt_key" ]]; then
    if [[ ! -r /dev/tty ]]; then
      echo "ERROR: PM_MULTI_MERGE_RECEIPT_KEY not set and no interactive TTY available." >&2
      exit 2
    fi
    printf 'Paste PM_MULTI_MERGE_RECEIPT_KEY (hidden): ' >/dev/tty
    IFS= read -rs receipt_key </dev/tty
    printf '\n' >/dev/tty
  fi

  # Trim surrounding CR/LF/whitespace in case credentials were copy-pasted.
  host_url="$(printf '%s' "$host_url" | tr -d '\r\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  token="$(printf '%s' "$token" | tr -d '\r\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  receipt_key="$(printf '%s' "$receipt_key" | tr -d '\r\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"

  if [[ "${#token}" -lt 32 || "${#receipt_key}" -lt 32 ]]; then
    echo "ERROR: both PM_MULTI_MERGE_TOKEN and PM_MULTI_MERGE_RECEIPT_KEY must be >= 32 characters." >&2
    exit 2
  fi
  if [[ "$token" == "$receipt_key" ]]; then
    echo "ERROR: PM_MULTI_MERGE_TOKEN and PM_MULTI_MERGE_RECEIPT_KEY must be distinct." >&2
    exit 2
  fi

  umask 077
  {
    printf 'PM_MULTI_MERGE_HOST_URL=%s\n' "$host_url"
    printf 'PM_MULTI_MERGE_TOKEN=%s\n' "$token"
    printf 'PM_MULTI_MERGE_RECEIPT_KEY=%s\n' "$receipt_key"
    printf 'PM_MULTI_MERGE_WORKER_ID=%s\n' "$worker_id"
    printf 'PM_MULTI_MERGE_JOBS=%s\n' "$jobs"
    printf 'PM_MULTI_MERGE_LEAN_THREADS=2\n'
    printf 'PM_MULTI_MERGE_MEMORY_MB=%s\n' "$mem_mb"
    printf 'PM_MULTI_MERGE_MODULE_TIMEOUT_SECS=600\n'
    printf 'PM_MULTI_MERGE_POLL_SECS=30\n'
    if [[ -n "$IMAGE_OVERRIDE" ]]; then
      printf 'PM_LAKE_MERGE_IMAGE=%s\n' "$IMAGE_OVERRIDE"
    fi
  } > .env
  chmod 600 .env
  unset token receipt_key
  echo "Wrote ${INSTALL_DIR}/.env (mode 0600)."
else
  chmod 600 .env
  echo "Using existing ${INSTALL_DIR}/.env"
fi

if [[ -n "$IMAGE_OVERRIDE" ]]; then
  export PM_LAKE_MERGE_IMAGE="$IMAGE_OVERRIDE"
fi

echo "Pulling image..."
docker compose pull

if [[ "$RUN_ONCE" -eq 1 ]]; then
  echo "Running single verification cycle (run-once)..."
  docker compose run --rm lake-merge run-once
else
  echo "Starting lake-merge daemon..."
  docker compose up -d
  docker compose ps
  echo "Follow logs with: cd '${INSTALL_DIR}' && docker compose logs -f"
fi
