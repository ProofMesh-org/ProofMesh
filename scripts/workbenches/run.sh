#!/usr/bin/env bash
# stdout is the shareable JSON record. Keep build, database and test logs separate.
set -euo pipefail
exec 3>&1 1>&2
cd "$(dirname "$0")/../.."
if (( $# > 1 )) || [[ ${1:-} != "" && $1 != --fetch ]]; then
    echo "usage: bash scripts/workbenches/run.sh [--fetch]"
    exit 2
fi
mode=${1:-local}
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
fixtures=rust/crates/pm-host/tests/fixtures
scenario="$fixtures/bench-scenario.json"
pm=$(git rev-parse --verify HEAD)
dirty=false
[[ -z $(git status --porcelain -- rust proofmesh/schema scripts/workbenches .github/workflows/project-workbenches.yml) ]] || dirty=true
echo "PM candidate $pm"
unset PROOFMESH_DATABASE_URL DATABASE_URL PGHOST PGPORT PGUSER PGDATABASE PGPASSWORD PGSERVICE
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$tmp/target}"
[[ $CARGO_TARGET_DIR == /* ]] || { echo "Use an absolute CARGO_TARGET_DIR"; exit 2; }

snapshot() {
    local key=$1 repo=ProofMesh-Bench-$2 rev src
    rev=$(jq -er --arg key "$key" '.commits[$key] | select(test("^[a-f0-9]{40}$"))' "$scenario")
    src="../$repo"
    if [[ $mode == --fetch ]]; then
        src="$tmp/git-$key"
        git init --bare --quiet "$src"
        GIT_TERMINAL_PROMPT=0 git -C "$src" -c credential.helper= fetch --no-tags --depth=1 \
            "https://github.com/ProofMesh-org/$repo.git" "$rev"
    fi
    echo "$repo $rev"
    mkdir "$tmp/$key"
    git -C "$src" -c core.autocrlf=false archive "$rev" | tar -xf - -C "$tmp/$key"
    cmp "$tmp/$key/bench.json" "$fixtures/bench-$key.json" || {
        echo "$repo bench.json differs from the PM fixture"
        exit 1
    }
}
snapshot 725 725
snapshot lean4 Lean4

# Build both independent benches before the disposable database exists.
cargo build --locked --manifest-path "$tmp/725/rust/Cargo.toml" -p pm-parity-lab --bin pm-parity-lab
cargo build --locked --manifest-path "$tmp/lean4/Cargo.toml" --lib
cargo test --locked --manifest-path "$tmp/lean4/Cargo.toml" --test planning \
    -- --format pretty --color never | tee "$tmp/lean.log"
rustc --edition=2021 scripts/workbenches/plan.rs \
    --extern bench_lean4="$CARGO_TARGET_DIR/debug/libbench_lean4.rlib" -o "$tmp/plan"
cp "$CARGO_TARGET_DIR/debug/pm-parity-lab" "$tmp/probe"

# Compile both PM contracts with the same features. No database is needed at build time.
cargo test --locked --manifest-path rust/Cargo.toml --no-run --message-format=json-render-diagnostics \
    -p pm-data --test pg_projects -p pm-host --test project_workbenches > "$tmp/build.jsonl"
binary() {
    jq -esr --arg name "$1" '
        map(select(.reason == "compiler-artifact" and .target.name == $name and .executable))
        | if length == 1 then .[0].executable else error("Missing or ambiguous test: " + $name) end
    ' "$tmp/build.jsonl"
}
pg=$(binary pg_projects)
http=$(binary project_workbenches)
export PM_WORKBENCH_TEST_DIR="$tmp"
TMPDIR=/tmp pg_virtualenv -v 16 -t bash -euo pipefail -s -- "$pg" "$http" <<'PG'
export PROOFMESH_DATABASE_URL="postgresql://${PGUSER}:${PGPASSWORD}@127.0.0.1:${PGPORT}/${PGDATABASE:-postgres}"
export PROOFMESH_REQUIRE_PG_TEST=1
"$1" --format pretty --color never | tee "$PM_WORKBENCH_TEST_DIR/pg.log"
"$2" --format pretty --color never --include-ignored --test-threads=1 | tee "$PM_WORKBENCH_TEST_DIR/http.log"
PG

# A skipped or filtered suite must never produce a passing artifact.
for suite in pg http lean; do
    awk '/^test result: ok\. [1-9][0-9]* passed; 0 failed; 0 ignored; 0 measured; 0 filtered out/ {
        print $4; found++
    } END {exit found != 1}' "$tmp/$suite.log" > "$tmp/$suite.count" || {
        echo "Incomplete $suite suite"
        exit 1
    }
done
jq -eS --arg pm "$pm" --argjson dirty "$dirty" --slurpfile scenario "$scenario" \
    --argjson pg "$(cat "$tmp/pg.count")" --argjson http "$(cat "$tmp/http.count")" \
    --argjson planning "$(cat "$tmp/lean.count")" \
    '. + {commits: ($scenario[0].commits + {pm: $pm}), pm_dirty: $dirty, tests: {$pg, $http, $planning}}' \
    "$tmp/result.json" >&3
