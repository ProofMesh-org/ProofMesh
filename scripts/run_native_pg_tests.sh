#!/usr/bin/env bash
# Run on Linux with a disposable PG16 container. Stage compiled programs only.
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
cargo build --locked --manifest-path rust/Cargo.toml --message-format=json \
    -p pm-tools --bin check-native-suite --bin native-host-smoke \
    -p pm-host --bin pm-host |
    jq -r 'if .reason == "compiler-message" then .message.rendered | stderr | empty
           elif .reason == "compiler-artifact" and .executable and .target.name == "pm-host" then
             ["host-cli", .executable] | @tsv
           elif .reason == "compiler-artifact" and .executable and
             (.target.name == "check-native-suite" or .target.name == "native-host-smoke") then
             [.target.name, .executable] | @tsv else empty end' |
    while IFS=$'\t' read -r target binary; do
        install -m755 "$binary" "$stage/$target"
    done

cargo test --no-run --locked --manifest-path rust/Cargo.toml --message-format=json \
    -p pm-data -p pm-service \
    --test pg_migration_integration --test pg_integration --test pg_projects \
    --test pg_account_admin_integration --test pg_queue_integration \
    --test pg_admin_retry_recovery \
    --test pg_account --test pg_account_web |
    jq -r 'if .reason == "compiler-message" then .message.rendered | stderr | empty
           elif .reason == "compiler-artifact" and .executable and .profile.test then
             [.target.name, .executable] | @tsv else empty end' |
    while IFS=$'\t' read -r target binary; do
        case "$target" in
            pg_migration_integration|pg_integration|pg_projects|pg_account_admin_integration|pg_queue_integration|pg_admin_retry_recovery|pg_account|pg_account_web)
                install -m755 "$binary" "$stage/$target" ;;
        esac
    done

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
[[ $summary =~ ^Native\ shared\ suite:\ ([0-9]+)\ groups,\ ([0-9]+)\ passed,\ (0)\ ignored$ ]]
if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
    {
        echo '### Native tests without Python'
        echo "Host migration, HTTP smoke, and core PG16 suites passed."
        echo
        echo '| Test environment | Groups | Passed | Ignored |'
        echo '| --- | ---: | ---: | ---: |'
        echo "| Shared PG16 and loopback | ${BASH_REMATCH[1]} | ${BASH_REMATCH[2]} | ${BASH_REMATCH[3]} |"
    } >> "$GITHUB_STEP_SUMMARY"
fi
