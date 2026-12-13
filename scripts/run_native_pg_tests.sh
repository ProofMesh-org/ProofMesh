#!/usr/bin/env bash
# Run on Linux with a disposable PG16 container. Stage compiled programs and synthetic fixture inputs only.
set -euo pipefail
runtime=${CONTAINER_RUNTIME:-docker}
: "${PG_CONTAINER_ID:?set PG_CONTAINER_ID to a disposable PostgreSQL 16 container}"
: "${PROOFMESH_DATABASE_URL:?set the disposable database URL for the shared network namespace}"
export PROOFMESH_DATABASE_URL
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
stage=$work/suite
mkdir -m755 "$stage"

# Use Cargo's artifact paths, including when the target directory is customized.
cargo test --no-run --locked --manifest-path rust/Cargo.toml --message-format=json \
    -p pm-tools -p pm-sqlite-import --test import --test archive_inspect --test archive_drill \
    -p pm-domain -p pm-data -p pm-service -p pm-host -p pm-worker -p pm-executor \
    --test host_sync --test gateway_scan --test gateway_status_evidence --test reconcile_upload_cli \
    --test probe --test event_replay_cli --test archive_capacity_cli \
    --test guard --test verification --test mcp_service --test capacity --test lifecycle --test live_parity --test pg_selfcheck --test pg_verifier_workers_integration \
    --test pg_goldbach_import --test pg_goldbach_intent --test pg_goldbach_receipt --test pg_goldbach_sync \
    --test pg_integration --test pg_account_admin_integration --test pg_planner_settings_integration \
    --test pg_nodes_cas_integration --test pg_queue_integration \
    --test pg_migration_integration --lib --bin pm-host |
    jq -r 'if .reason == "compiler-message" then .message.rendered | stderr | empty
           elif .reason == "compiler-artifact" and .executable and .target.name == "pm-host" and (.profile.test | not) then
             ["host-cli", .executable] | @tsv
           elif .reason == "compiler-artifact" and .executable and
             (.profile.test or .target.name == "check-native-suite" or .target.name == "native-host-smoke" or .target.name == "pm-worker" or .target.name == "pm-sqlite-import" or .target.name == "pm-archive-inspect") then
             [.target.name, .executable] | @tsv else empty end' |
    while IFS=$'\t' read -r target binary; do
        case "$target" in
            check-native-suite|native-host-smoke|host_sync|gateway_scan|gateway_status_evidence|reconcile_upload_cli|probe|pm-worker|host-cli|event_replay_cli|archive_capacity_cli|archive_drill|import|archive_inspect|pm-sqlite-import|pm-archive-inspect|pg_*|guard|verification|mcp_service|capacity|lifecycle|pm_executor|pm_domain|live_parity|pm_worker|pm-host)
                install -m755 "$binary" "$stage/$target" ;;
        esac
    done

for group in anomalies flaps stage-stats waterfalls; do
    install -Dm644 "rust/tools/pm-tools/tests/fixtures/$group/input.jsonl" "$stage/fixtures/$group/input.jsonl"
done
chmod 755 "$stage/fixtures" "$stage/fixtures"/*
install -m755 rust/crates/pm-executor/tests/fixtures/probe-outcomes.sh "$stage/fixtures/"

install -m755 rust/crates/pm-host/tests/fixtures/{catalogue-read,receipt-status,status-evidence}.sh "$stage/fixtures/"

# The shared PG container has no fixed memory ceiling. Exercise this one
# ignored case separately, without the database URL or a network interface.
echo 'Running pm_worker in a 512 MiB cgroup'
report=$("$runtime" run --rm --network=none --memory=512m --read-only --user 65534:65534 \
    --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=64 \
    -v "$stage:/suite:ro,Z" docker.io/library/debian:trixie /bin/bash -euo pipefail -c '
        if command -v python || command -v python3; then exit 1; fi
        /suite/pm_worker --ignored --exact hardware::tests::reports_container_limit_separately_from_host_memory
    ')
printf '%s\n' "$report"
grep -Eq '^test result: ok[.] 1 passed; 0 failed; 0 ignored' <<<"$report"

"$runtime" run --rm --network="container:$PG_CONTAINER_ID" --read-only \
    --tmpfs /tmp:rw,nosuid,nodev,size=128m,mode=1777 --user 65534:65534 \
    --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=256 \
    -e NO_PROXY=localhost,127.0.0.1,::1 -e no_proxy=localhost,127.0.0.1,::1 \
    -e PM_NATIVE_TEST_DIR=/suite -v "$stage:/suite:ro,Z" -e PROOFMESH_DATABASE_URL -e PROOFMESH_REQUIRE_PG_TEST=1 \
    docker.io/library/debian:trixie /bin/bash -euo pipefail -c '
        for interpreter in python python3; do
            if command -v "$interpreter"; then exit 1; fi
        done
        timeout --kill-after=5s 60s /suite/native-host-smoke /suite/host-cli
        timeout --kill-after=10s 15m /suite/check-native-suite
    ' | tee "$work/shared.log"

# Only copy the validated numeric summary into GitHub, never raw test output.
summary=$(tail -n 1 "$work/shared.log")
[[ $summary =~ ^Native\ shared\ suite:\ ([0-9]+)\ groups,\ ([0-9]+)\ passed,\ ([01])\ ignored$ ]]
if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
    {
        echo '### Native tests without Python'
        echo "Host migration and four HTTP contracts passed."
        echo
        echo '| Test environment | Groups | Passed | Ignored |'
        echo '| --- | ---: | ---: | ---: |'
        echo '| Isolated 512 MiB cgroup | 1 | 1 | 0 |'
        echo "| Shared PG16 and loopback | ${BASH_REMATCH[1]} | ${BASH_REMATCH[2]} | ${BASH_REMATCH[3]} |"
        if [[ ${BASH_REMATCH[3]} == 1 ]]; then
            echo
            echo 'The personal Worker process test requires a separate real Lean toolchain.'
        fi
    } >> "$GITHUB_STEP_SUMMARY"
fi
