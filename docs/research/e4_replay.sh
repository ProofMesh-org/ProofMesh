#!/usr/bin/env bash
# Run from the repository root with cached Cargo.lock dependencies.
set -euo pipefail
out=${1:-$(mktemp -d "${TMPDIR:-/tmp}/e4-evidence.XXXXXXXX")}
mkdir -p "$out"
if [[ -n $(ls -A "$out") ]]; then
    echo 'Choose an empty evidence directory' >&2
    exit 1
fi
echo "Evidence directory $out"
batch=contracts/closeout/e4_retrieval_batch.json
retrieve() {
    cargo run --locked --offline --quiet --manifest-path rust/Cargo.toml -p pm-tools \
        --bin closeout-retrieval -- "$batch" "$@"
}
config=contracts/closeout/e4_eval_config.json
holdout=contracts/closeout/e4_holdout.json
probe() {
    cargo run --locked --offline --quiet --manifest-path rust/Cargo.toml -p pm-parity-daemon \
        --bin closeout-probe -- --config "$config" \
        --holdout "$holdout" "$@"
}

retrieve --save-index "$out/index.json" >"$out/batch.json"
retrieve --save-index "$out/index.json" >"$out/batch-repeat.json"
cmp "$out/batch.json" "$out/batch-repeat.json"
retrieve --index "$out/index.json" --save-index "$out/reimport.json" >"$out/incremental.json"
cmp "$out/index.json" "$out/reimport.json"
printf '{' >"$out/broken.index"
retrieve --index "$out/broken.index" >"$out/corrupt.json"
jq -e 'all(.gaps[]; .coverage_status=="corrupt_index" and .gap_suggestion_status=="blocked")' "$out/corrupt.json" >/dev/null
jq -e '.summary.coverage_counts == {"matched":1,"sample_corpus":2,"genuine_zero_hit":1,"unavailable":1} and
    .summary.dedup_dropped_count > 0 and .gaps[0].matched_count == 1 and
    all(.gaps[].hits[]; .direct_import==false and .material_class=="research_reference")' "$out/batch.json" >/dev/null

for dir in "$out/run" "$out/repeat"; do
    probe --archive-dir "$dir" >"$dir.json"
    probe --verify-archive "$dir" >"$dir.receipt.json"
    jq -e '.reverification_verdict=="verified" and all(.checks[]; .==true)' "$dir.receipt.json" >/dev/null
    jq -e '.same_round_count==true and .feedback_off.round_count==.feedback_on.round_count and .feedback_off.round_count==2 and .feedback_off.feedback_enabled==false and .feedback_on.feedback_enabled==true and .feedback_off.seed==.feedback_on.seed and .feedback_off.budget==.feedback_on.budget and .candidate_sets_differ==true' "$dir/ablation.json" >/dev/null
    (cd "$dir" && jq -r '.files|to_entries[]|"\(.value)  \(.key)"' archive_manifest.json | tr -d '\r' | sha256sum --check)
done
diff -r "$out/run" "$out/repeat"
cp -R "$out/run" "$out/tampered"
jq '.metrics.probe.rough_control_verdict="tampered"' "$out/run/report.json" >"$out/tampered/report.json"
if probe --verify-archive "$out/tampered" >"$out/mismatch.json"; then
    echo 'Unexpected acceptance of a modified report' >&2
    exit 1
fi
jq -e '.reverification_verdict=="mismatch" and .checks.metrics==false and .checks.report_sha256==false' "$out/mismatch.json" >/dev/null
for reason in cancelled timeout budget_exceeded; do
    options=()
    case "$reason" in
        cancelled) touch "$out/stop"; options=(--cancel-file "$out/stop") ;;
        timeout) jq '.max_seconds=0' "$config" >"$out/timeout.json" ;;
        budget_exceeded) jq '.budget.max_calls=1' "$config" >"$out/budget_exceeded.json" ;;
    esac
    if [[ "$reason" != cancelled ]]; then
        config="$out/$reason.json"
    fi
    if probe --archive-dir "$out/$reason" ${options[@]+"${options[@]}"} >"$out/$reason.manifest.json"; then
        exit 1
    fi
    jq -e --arg reason "$reason" '.stop_reason==$reason' "$out/$reason/archive_manifest.json" >/dev/null
    config=contracts/closeout/e4_eval_config.json
done
jq -e '.summary.calls==1 and .summary.actual_totals.tokens==30' "$out/budget_exceeded/usage.json" >/dev/null
jq '.sample.even_n[0]+=2' "$holdout" >"$out/modified.json"
if holdout="$out/modified.json" probe --archive-dir "$out/invalid" 2>"$out/freeze.log"; then
    exit 1
fi
grep -q holdout_integrity_mismatch "$out/freeze.log"
jq '{summary,index_sha256,input_sha256,output_sha256}' "$out/batch.json"
jq '{input_sha256,output_sha256,report_sha256,holdout_manifest_sha256,reverification_verdict}' "$out/run.receipt.json"
