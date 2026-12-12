#!/usr/bin/env bash
# Run on Linux with a disposable PG16 container. Only compiled tests enter the runner.
set -euo pipefail
runtime=${CONTAINER_RUNTIME:-docker}
: "${PG_CONTAINER_ID:?set PG_CONTAINER_ID to a disposable PostgreSQL 16 container}"
: "${PROOFMESH_DATABASE_URL:?set the disposable database URL for the shared network namespace}"
export PROOFMESH_DATABASE_URL
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
chmod 755 "$stage"

# Use Cargo's artifact paths, including when the target directory is customized.
cargo test --no-run --locked --manifest-path rust/Cargo.toml --message-format=json \
    -p pm-data -p pm-service -p pm-host -p pm-worker -p pm-executor \
    --test capacity --test lifecycle --test live_parity --test pg_selfcheck --test pg_verifier_workers_integration \
    --test pg_goldbach_import --test pg_goldbach_intent --test pg_goldbach_receipt --test pg_goldbach_sync \
    --test pg_integration --test pg_account_admin_integration --test pg_planner_settings_integration \
    --test pg_nodes_cas_integration --test pg_queue_integration \
    --test pg_migration_integration --lib --bin pm-host |
    jq -r 'if .reason == "compiler-message" then .message.rendered | stderr | empty
           elif .reason == "compiler-artifact" and .profile.test and .executable then
             [.target.name, .executable] | @tsv else empty end' |
    while IFS=$'\t' read -r target binary; do
        case "$target" in
            pg_*|capacity|lifecycle|pm_executor|live_parity|pm_worker|pm-host)
                install -m755 "$binary" "$stage/$target" ;;
        esac
    done

"$runtime" run --rm --network="container:$PG_CONTAINER_ID" --read-only \
    --tmpfs /tmp:rw,nosuid,nodev,size=128m,mode=1777 --user 65534:65534 \
    --cap-drop=ALL --security-opt=no-new-privileges --pids-limit=256 \
    -v "$stage:/suite:ro,Z" -e PROOFMESH_DATABASE_URL -e PROOFMESH_REQUIRE_PG_TEST=1 \
    docker.io/library/debian:trixie /bin/bash -euo pipefail -c '
        for interpreter in python python3; do
            if command -v "$interpreter"; then exit 1; fi
        done
        check() {
            local binary=$1
            shift
            echo "Running $binary $*"
            "/suite/$binary" --test-threads=1 "$@" | tee /tmp/report
            grep -Eq "test result: ok[.] [1-9][0-9]* passed" /tmp/report
        }
        check capacity
        check lifecycle successful_launcher_stops_redirected_child
        check pm_executor workspace_tests::
        check pm_worker hardware::tests::
        check pm_worker inventory::tests::
        check pm_executor settings::tests::
        check live_parity
        check pg_migration_integration
        check pg_goldbach_import
        check pg_goldbach_intent
        check pg_goldbach_receipt
        check pg_goldbach_sync
        check pg_integration
        check pg_account_admin_integration
        check pg_planner_settings_integration
        check pg_nodes_cas_integration
        check pg_queue_integration
        check pm-host prover_disconnect_returns_committed_stop_while_notices_are_locked
        check pg_selfcheck
        check pg_verifier_workers_integration
        check pm_worker lease::
        check pm-host tests::worker_http::rust_worker_
        check pm_worker transport::recovery_tests::
    '
