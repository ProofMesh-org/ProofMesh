#!/bin/bash -p
# Install separately as root. The caller owns the deployment lock, writer freeze
# and stopped Host. --check makes no files and runs only read-only SQL.
set +x
set -euo pipefail
set -C
umask 077
export PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root LC_ALL=C
for key in "${!PG@}"; do unset "$key"; done
export PGCONNECT_TIMEOUT=10
base=/opt/proofmesh/production
production=proofmesh-production
reserve=$((4 * 1024 ** 3))

fail() { printf 'Window backup failed: %s\n' "$1" >&2; exit 1; }

# Entire canonical chain must be root-controlled, not merely the last directory.
trusted() {
    local path=$1 uid mode
    while :; do
        read -r uid mode < <(stat -c '%u %a' -- "$path")
        [[ $uid == 0 ]] && (( (8#$mode & 0022) == 0 )) || fail "untrusted path"
        [[ $path != / ]] || break
        path=$(dirname -- "$path")
    done
}

check_host() {
    local host expected actual
    host=$(realpath -e -- "$PM_OLD_HOST")
    [[ ( $PM_OLD_HOST == "$base/host/bin/pm-host" || $PM_OLD_HOST == "$host" ) &&
       $host =~ ^$base/releases/[a-f0-9]{40}/bin/pm-host$ &&
       $host == "$(realpath -e -- "$base/host/bin/pm-host")" &&
       -f $host && -x $host && -f $host.sha256 && ! -L $host.sha256 ]] || fail "old Host path"
    trusted "$host"
    trusted "$host.sha256"
    read -r expected _ < "$host.sha256"
    actual=$(sha256sum < "$host")
    [[ $expected =~ ^[a-f0-9]{64}$ && $expected == ${actual%% *} ]] || fail "old Host digest"
    old_digest=$expected
}

check_root() {
    local path=$1
    [[ $path =~ ^/[a-zA-Z0-9_./-]+$ && -d $path && -w $path &&
       $path == "$(realpath -e -- "$path")" && $(stat -c %a -- "$path") == 700 ]] ||
        fail "backup directory must be canonical and private"
    trusted "$path"
    [[ ! -e $path/$PM_WINDOW_ID && ! -L $path/$PM_WINDOW_ID ]] || fail "window already exists"
}

check_mount() {
    local kind opts peer route mount_id
    case $(findmnt -nr -o FSTYPE -T "$PM_BACKUP_ROOT") in
        ext[234]|xfs|btrfs|zfs) ;;
        *) fail "local backup filesystem" ;;
    esac
    # -M requires the configured path itself to be a mounted filesystem.
    kind=$(findmnt -nr -o FSTYPE -M "$PM_OFFSITE_ROOT") || fail "missing offsite mount"
    [[ $kind =~ ^(nfs|nfs4|cifs)$ ]] || fail "offsite filesystem"
    [[ ,$(findmnt -nr -o VFS-OPTIONS -M "$PM_OFFSITE_ROOT"), == *,rw,* ]] || fail "read-only offsite mount"
    opts=$(findmnt -nr -o FS-OPTIONS -M "$PM_OFFSITE_ROOT")
    [[ ,$opts, =~ ,addr=([0-9a-fA-F:.]+), ]] || fail "missing network peer"
    peer=${BASH_REMATCH[1]}
    route=$(ip -o route get "$peer")
    [[ $route != local\ * && $route == *" dev "* && $route != *" dev lo "* ]] ||
        fail "offsite peer is local or unreachable"
    mount_id=$(findmnt -nr -o ID -M "$PM_OFFSITE_ROOT")
    [[ $mount_id =~ ^[0-9]+$ && $mount_id == "$(awk '$1=="mnt_id:"{print $2}' /proc/self/fdinfo/9)" ]] ||
        fail "offsite mount changed"
}

# Service files and credentials belong to root. No password prompts, startup
# files, shell-supplied DSNs, SQL diagnostics or database output in release logs.
sql() {
    psql -X -qAtw --set=ON_ERROR_STOP=1 --dbname="service=$1" 2>/dev/null
}

# Each service must point directly at one server. No failover pool or load balancer.
identity_sql="SELECT current_setting('server_version_num'),
    (SELECT system_identifier FROM pg_catalog.pg_control_system()),
    current_setting('port'), current_database(), pg_catalog.pg_database_size(current_database()),
    pg_catalog.pg_is_in_recovery(), current_schema()"

# A newly created template0 database has only system namespaces, the empty
# public schema and the built-in plpgsql extension. Reject other sessions too.
empty_sql="NOT EXISTS (SELECT FROM pg_catalog.pg_namespace
    WHERE nspname !~ '^pg_' AND nspname NOT IN ('public','information_schema'))
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n
        ON c.relnamespace = n.oid WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema')
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend WHERE objid >= 16384)
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_extension WHERE extname <> 'plpgsql')
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_largeobject_metadata)
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_prepared_xacts WHERE database = current_database())
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_stat_activity
        WHERE datname = current_database() AND pid <> pg_backend_pid())"

identity() {
    local result
    result=$(sql "$1" <<< "BEGIN READ ONLY; $identity_sql; COMMIT;")
    [[ $result =~ ^16[0-9]{4}\|[1-9][0-9]{0,19}\|[1-9][0-9]{0,4}\|[A-Za-z_][A-Za-z0-9_-]{0,62}\|[1-9][0-9]{0,17}\|f\|([A-Za-z_][A-Za-z0-9_-]{0,62})?$ ]] ||
        fail "unverified PostgreSQL 16 primary identity"
    printf '%s\n' "$result"
}

server_guard() {
    printf '%s' "current_setting('server_version_num')::int / 10000 = 16
        AND NOT pg_catalog.pg_is_in_recovery()
        AND (SELECT system_identifier::text FROM pg_catalog.pg_control_system()) = '$1'
        AND current_setting('port') = '$2' AND current_database() = '$3'"
}

check_databases() {
    local src dst source_id source_port source_db target_id target_port target_db schema
    src=$(identity "$production")
    dst=$(identity "$PM_RESTORE_SERVICE")
    IFS='|' read -r _ source_id source_port source_db source_size _ schema <<< "$src"
    IFS='|' read -r _ target_id target_port target_db _ <<< "$dst"
    # Different machines commonly both use 5432. Compare cluster IDs, not just sockets.
    [[ $source_id != "$target_id" && $source_db != "$target_db" && $source_port -le 65535 &&
       $target_port -le 65535 &&
       ! $target_db =~ ^(template[01]|postgres)$ ]] || fail "restore target not isolated"
    [[ -n $schema && $schema != pg_* && $schema != information_schema ]] || fail "invalid source schema"
    # Bind every count to exactly the active source schema. A missing relation
    # must not silently resolve in public, nor may an RLS policy hide rows.
    summary_setup="SET LOCAL search_path TO \"$schema\"; SET LOCAL row_security = off;"
    source_guard="$(server_guard "$source_id" "$source_port" "$source_db") AND current_schema() = '$schema'"
    restored_guard="$(server_guard "$target_id" "$target_port" "$target_db") AND current_schema() = '$schema'"
    target_guard="$(server_guard "$target_id" "$target_port" "$target_db") AND $empty_sql"
    [[ $(sql "$PM_RESTORE_SERVICE" <<< "BEGIN READ ONLY; SELECT ($target_guard); COMMIT;") == t ]] ||
        fail "restore database must be empty and exclusive"
}

check_space() {
    local available
    available=$(df --output=avail -B1 -- "$1" | tail -1 | tr -d ' ')
    [[ $available =~ ^[0-9]{1,18}$ ]] && (( available > source_size + reserve )) ||
        fail "insufficient backup space"
}

# Stable JSONB encoding, full ordered ledger including baseline zero, plus
# core row counts. Compare inside the restore transaction before committing.
summary_sql="SELECT pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to(
    jsonb_build_object('schema', current_schema(), 'ledger',
        (SELECT jsonb_agg(jsonb_build_array(version,name,checksum) ORDER BY version)
         FROM schema_migrations)"
for table in tasks nodes node_edges github_members member_tokens submission_receipts \
    pm_projects pm_work_items pm_deliveries pm_knowledge_entries internal_score_events external_verification_jobs
do
    summary_sql+=", '$table', (SELECT count(*) FROM $table)"
done
summary_sql+=")::text, 'UTF8')), 'hex') WHERE EXISTS (SELECT FROM schema_migrations WHERE version=0)"

archive_sha() {
    local result
    result=$(sha256sum < "$1")
    printf '%s\n' "${result%% *}"
}

restore_stream() {
    # Keep the guard and the restore on the *same connection*. Only send COMMIT
    # after pg_restore emitted the entire archive and its readback still matches.
    printf 'BEGIN;\nSELECT 1 / ((%s) IS TRUE)::int;\n' "$target_guard"
    pg_restore --exit-on-error --file=- "$offsite/window.dump" 2>/dev/null || return 1
    [[ $(archive_sha "$offsite/window.dump") == "$digest" ]] || return 1
    printf '\n%s\nSELECT 1 / ((%s AND (%s) = %s) IS TRUE)::int;\nCOMMIT;\n' \
        "$summary_setup" "$restored_guard" "$summary_sql" "'$snapshot'"
}

dump_snapshot() {
    # Hold the checked read-only session open until pg_dump finishes importing
    # its exported snapshot. A different server or database cannot import it.
    coproc EXPORTER { sql "$production"; }
    local exporter=$EXPORTER_PID input=${EXPORTER[1]} output=${EXPORTER[0]} token
    printf '%s\n' "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; $summary_setup
        SELECT CASE WHEN $source_guard THEN pg_catalog.pg_export_snapshot() END, ($summary_sql);" >&"$input"
    IFS='|' read -r -t 600 token snapshot <&"$output" || fail "exporting source snapshot"
    [[ $token =~ ^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{8}-[0-9]+$ &&
       $snapshot =~ ^[a-f0-9]{64}$ ]] || fail "source identity, ledger or counts"
    pg_dump -w -Fc --snapshot="$token" --dbname="service=$production" > "$local_dir/window.dump" 2>/dev/null ||
        fail "pg_dump"
    printf 'ROLLBACK;\n' >&"$input"
    exec {input}>&-
    wait "$exporter" || fail "source snapshot session"
}

backup() {
    local snapshot digest
    mkdir -m 0700 -- "$local_dir" "$offsite"
    # Partial windows survive every failure for operator review. Never overwrite.
    dump_snapshot
    [[ -s $local_dir/window.dump ]] || fail "empty archive"
    sync "$local_dir/window.dump" "$local_dir" /proc/self/fd/8
    pg_restore --list "$local_dir/window.dump" >/dev/null 2>/dev/null || fail "archive catalogue"
    digest=$(archive_sha "$local_dir/window.dump")
    [[ $digest =~ ^[a-f0-9]{64}$ ]] || fail "archive digest"
    printf '%s  window.dump\n' "$digest" > "$local_dir/window.dump.sha256"
    cat "$local_dir/window.dump" > "$offsite/window.dump"
    cat "$local_dir/window.dump.sha256" > "$offsite/window.dump.sha256"
    sync "$local_dir/window.dump.sha256" "$local_dir" "$offsite/window.dump" \
        "$offsite/window.dump.sha256" "$offsite" /proc/self/fd/9
    cmp -s "$local_dir/window.dump.sha256" "$offsite/window.dump.sha256" || fail "offsite checksum file"
    [[ $(archive_sha "$offsite/window.dump") == "$digest" ]] || fail "offsite digest"
    check_mount
    restore_stream | sql "$PM_RESTORE_SERVICE" >/dev/null || fail "isolated restore or comparison"
    [[ $(sql "$PM_RESTORE_SERVICE" <<< "BEGIN READ ONLY; $summary_setup SELECT ($summary_sql) WHERE $restored_guard; COMMIT;") == "$snapshot" ]] ||
        fail "restored ledger and row counts"
    [[ $(sql "$production" <<< "BEGIN READ ONLY; $summary_setup SELECT ($summary_sql) WHERE $source_guard; COMMIT;") == "$snapshot" ]] ||
        fail "source changed during freeze"
    check_mount
    printf 'window=%s\nold_host=%s\narchive=%s\nsummary=%s\n' \
        "$PM_WINDOW_ID" "$old_digest" "$digest" "$snapshot" > "$local_dir/VERIFIED"
    sync "$local_dir/VERIFIED" "$local_dir"
    printf 'Window backup and isolated restore verified.\n'
}

main() {
    [[ $# == 0 || ( $# == 1 && ${1-} == --check ) ]] || fail "unsupported option"
    [[ ${PM_WINDOW_ID-} =~ ^[0-9a-f]{40}$ && ${PM_RESTORE_SERVICE-} =~ ^[a-zA-Z0-9_-]{1,64}$ &&
       $PM_RESTORE_SERVICE != "$production" ]] || fail "window or service"
    check_host
    check_root "$PM_BACKUP_ROOT"
    check_root "$PM_OFFSITE_ROOT"
    # Open the directories before checking the mount. Never fall through to a
    # local directory if the network mount disappears mid-backup.
    exec 8< "$PM_BACKUP_ROOT" 9< "$PM_OFFSITE_ROOT"
    local local_dir=/proc/self/fd/8/$PM_WINDOW_ID offsite=/proc/self/fd/9/$PM_WINDOW_ID
    check_mount
    local tool
    for tool in psql pg_dump pg_restore; do
        [[ $("$tool" --version) == "$tool (PostgreSQL) 16."* ]] || fail "PG16 client tools required"
    done
    check_databases
    check_space /proc/self/fd/8
    check_space /proc/self/fd/9
    if [[ ${1-} == --check ]]; then
        printf 'Window configuration and restore target preflight passed.\n'
        return
    fi
    backup
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    [[ $EUID == 0 ]] || fail "requires the installed root helper"
    installed=/usr/local/libexec/proofmesh-window/verify-window-backup.sh
    [[ $0 == "$installed" && $(realpath -e -- "$0") == "$installed" ]] || fail "not the installed helper"
    trusted "$installed"
    cd /
    main "$@"
fi
