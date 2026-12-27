#!/bin/sh
set -eu

# Prevent crashed Lean children from filling the writable work volume.
ulimit -c 0

cmd="${1:-daemon}"
case "$cmd" in
    -h|--help|help|-V|--version|export|verify|sign|settle)
        exec /opt/proofmesh/pm-lake-merge "$@"
        ;;
    daemon|run-once)
        if [ "$#" -gt 0 ]; then
            shift
        fi
        ;;
    *)
        exec /opt/proofmesh/pm-lake-merge "$@"
        ;;
esac

if [ -z "${PM_MULTI_MERGE_HOST_URL:-}" ]; then
    echo "ERROR: PM_MULTI_MERGE_HOST_URL is required (e.g. http://127.0.0.1:18788)" >&2
    exit 2
fi

lean_bin="${PM_MULTI_MERGE_LEAN_BIN:-/opt/lean/bin/lean}"
work_dir="${PM_MULTI_MERGE_WORK_DIR:-/work}"
sandbox="${PM_MULTI_MERGE_SANDBOX:-direct-unsafe}"
jobs="${PM_MULTI_MERGE_JOBS:-2}"
lean_threads="${PM_MULTI_MERGE_LEAN_THREADS:-2}"
memory_mb="${PM_MULTI_MERGE_MEMORY_MB:-8192}"
min_free_memory_mb="${PM_MULTI_MERGE_MIN_FREE_MEMORY_MB:-3072}"
cache_dir="${PM_MULTI_MERGE_CACHE_DIR:-}"
cache_max_mb="${PM_MULTI_MERGE_CACHE_MAX_MB:-4096}"
module_timeout_secs="${PM_MULTI_MERGE_MODULE_TIMEOUT_SECS:-600}"
poll_secs="${PM_MULTI_MERGE_POLL_SECS:-30}"
worker_id="${PM_MULTI_MERGE_WORKER_ID:-lake-merge-$(hostname)}"

lean_path="${PM_MULTI_MERGE_LEAN_PATH:-}"
if [ -z "$lean_path" ] && [ -s /opt/proofmesh/lake-merge-lean-path ]; then
    lean_path="$(tr -d '\r\n' < /opt/proofmesh/lake-merge-lean-path)"
fi
if [ -z "$lean_path" ]; then
    # Fallback scan for local builds without precomputed LEAN_PATH (read-only safe).
    for d in /project/.lake/build/lib/lean /project/.lake/packages/*/.lake/build/lib/lean /opt/lean/lib/lean; do
        if [ -d "$d" ]; then
            if [ -n "$lean_path" ]; then
                lean_path="${lean_path}:${d}"
            else
                lean_path="$d"
            fi
        fi
    done
fi
if [ -z "$lean_path" ]; then
    echo "ERROR: could not determine LEAN_PATH for /project; set PM_MULTI_MERGE_LEAN_PATH" >&2
    exit 2
fi

toolchain="${PM_MULTI_MERGE_TOOLCHAIN:-}"
if [ -z "$toolchain" ] && [ -r /project/lean-toolchain ]; then
    toolchain="$(tr -d '\r\n' < /project/lean-toolchain)"
fi

baseline_sha="${PM_MULTI_MERGE_BASELINE_MANIFEST_SHA256:-}"
if [ -z "$baseline_sha" ] && [ -r /project/lake-manifest.json ]; then
    baseline_sha="$(sha256sum /project/lake-manifest.json | awk '{print $1}')"
fi

token_file="${PM_MULTI_MERGE_TOKEN_FILE:-}"
if [ -z "$token_file" ] && [ -r /run/secrets/multi_merge_token ]; then
    token_file="/run/secrets/multi_merge_token"
fi

receipt_key_file="${PM_MULTI_MERGE_RECEIPT_KEY_FILE:-}"
if [ -z "$receipt_key_file" ] && [ -r /run/secrets/multi_merge_receipt_key ]; then
    receipt_key_file="/run/secrets/multi_merge_receipt_key"
fi

if [ -z "$token_file" ] && [ -z "${PM_MULTI_MERGE_TOKEN:-}" ]; then
    echo "ERROR: set PM_MULTI_MERGE_TOKEN or mount PM_MULTI_MERGE_TOKEN_FILE / /run/secrets/multi_merge_token" >&2
    exit 2
fi
if [ -z "$receipt_key_file" ] && [ -z "${PM_MULTI_MERGE_RECEIPT_KEY:-}" ]; then
    echo "ERROR: set PM_MULTI_MERGE_RECEIPT_KEY or mount PM_MULTI_MERGE_RECEIPT_KEY_FILE / /run/secrets/multi_merge_receipt_key" >&2
    exit 2
fi

# Build positional argument list cleanly without bash arrays.
extra_count="$#"
set -- \
    "$@" \
    "$cmd" \
    --host-url "$PM_MULTI_MERGE_HOST_URL" \
    --work-dir "$work_dir" \
    --lean-bin "$lean_bin" \
    --lean-path "$lean_path" \
    --sandbox "$sandbox" \
    --jobs "$jobs" \
    --lean-threads "$lean_threads" \
    --memory-mb "$memory_mb" \
    --min-free-memory-mb "$min_free_memory_mb" \
    --cache-max-mb "$cache_max_mb" \
    --module-timeout-secs "$module_timeout_secs" \
    --worker-id "$worker_id"

if [ -n "$cache_dir" ]; then
    set -- "$@" --cache-dir "$cache_dir"
fi

if [ "$cmd" = "daemon" ]; then
    set -- "$@" --poll-secs "$poll_secs"
fi
if [ -n "$toolchain" ]; then
    set -- "$@" --toolchain "$toolchain"
fi
if [ -n "$baseline_sha" ]; then
    set -- "$@" --baseline-manifest-sha256 "$baseline_sha"
fi
if [ -n "$token_file" ]; then
    set -- "$@" --token-file "$token_file"
fi
if [ -n "$receipt_key_file" ]; then
    set -- "$@" --receipt-key-file "$receipt_key_file"
fi
if [ -n "${PM_MULTI_MERGE_ARCHIVE_DIR:-}" ]; then
    set -- "$@" --archive-dir "$PM_MULTI_MERGE_ARCHIVE_DIR"
fi

# Move any caller-supplied extra flags to the end (after the subcommand & defaults).
i=0
while [ "$i" -lt "$extra_count" ]; do
    arg="$1"
    shift
    set -- "$@" "$arg"
    i=$((i + 1))
done

exec /opt/proofmesh/pm-lake-merge "$@"
