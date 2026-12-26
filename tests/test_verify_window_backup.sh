#!/usr/bin/env bash
# Offline Linux contract tests. No mounted shares, PG servers or root required.
set -euo pipefail
script=$(cd "$(dirname "$0")/.." && pwd)/deploy/production/verify-window-backup.sh
source "$script"

if [[ $# == 0 ]]; then
    tmp=$(mktemp -d /tmp/pm-backup-test.XXXXXXXX)
    trap '[[ $tmp == /tmp/pm-backup-test.???????? ]] && rm -rf -- "$tmp"' EXIT
    for scenario in check ok bad_id service missing local readonly loopback remount low_space wrong_host \
        duplicate old_pg same_instance same_db recovery nonempty source_drift target_drift dump_error invalid_archive \
        bad_copy restore_error bad_summary source_change
    do
        dir=$tmp/$scenario
        mkdir "$dir"
        status=0
        bash "$0" "$scenario" "$dir" > "$dir/output" 2>&1 || status=$?
        if grep -Fq 'SECRET_FIXTURE' "$dir/output"; then
            echo "diagnostics leaked in $scenario" >&2
            exit 1
        fi
        case $scenario in
            check|ok)
                if [[ $status != 0 ]]; then cat "$dir/output"; exit 1; fi ;;
            *)
                if [[ $status == 0 ]]; then echo "unexpected success: $scenario"; exit 1; fi
                [[ ! -e "$dir/local/$(printf 'a%.0s' {1..40})/VERIFIED" ]] ;;
        esac
        case $scenario in
            check|bad_id|service|missing|local|readonly|loopback|remount|low_space|wrong_host|duplicate|old_pg|same_instance|same_db|nonempty|recovery|source_drift)
                [[ ! -e $dir/dumped && ! -e $dir/restore.sql ]] ;;
            dump_error|invalid_archive|bad_copy)
                [[ -e $dir/dumped && ! -e $dir/restore.sql ]] ;;
            restore_error)
                [[ -s $dir/restore.sql ]]
                if grep -q '^COMMIT;' "$dir/restore.sql"; then exit 1; fi ;;
            target_drift|bad_summary|source_change|ok)
                [[ -s $dir/restore.sql ]] ;;
        esac
        if [[ $scenario == duplicate ]]; then
            [[ $(cat "$dir/local/$(printf 'a%.0s' {1..40})/window.dump") == keep ]]
        fi
        echo "ok $scenario"
    done
    exit 0
fi

scenario=$1
dir=$2
base=$dir/base
PM_BACKUP_ROOT=$dir/local
PM_OFFSITE_ROOT=$dir/remote
PM_WINDOW_ID=$(printf 'a%.0s' {1..40})
PM_RESTORE_SERVICE=proofmesh-restore
host_dir=$base/releases/$(printf 'b%.0s' {1..40})
mkdir -p "$host_dir/bin" "$PM_BACKUP_ROOT" "$PM_OFFSITE_ROOT"
ln -s "$host_dir" "$base/host"
PM_OLD_HOST=$base/host/bin/pm-host
printf '#!/bin/sh\nexit 9\n' > "$PM_OLD_HOST"
chmod 700 "$PM_OLD_HOST"
sha256sum "$PM_OLD_HOST" > "$PM_OLD_HOST.sha256"
local_window=$PM_BACKUP_ROOT/$PM_WINDOW_ID
offsite_window=$PM_OFFSITE_ROOT/$PM_WINDOW_ID
fixture_hash=$(printf 'c%.0s' {1..64})
case $scenario in
    bad_id) PM_WINDOW_ID=../escape ;;
    service) PM_RESTORE_SERVICE='restore host=forbidden' ;;
    duplicate) mkdir "$local_window"; printf 'keep\n' > "$local_window/window.dump" ;;
    wrong_host) printf x >> "$PM_OLD_HOST" ;;
esac

# Only the test runner supplies fakes. The installed entry point has no bypass.
trusted() { [[ $1 == "$dir"/* ]]; }
findmnt() {
    case $3 in
        FSTYPE)
            if [[ $4 == -T || $scenario == local ]]; then echo ext4
            elif [[ $scenario == missing ]]; then return 1
            else echo nfs4; fi ;;
        ID)
            if [[ $scenario == remount ]]; then echo 0
            else awk '$1=="mnt_id:"{print $2}' /proc/self/fdinfo/9; fi ;;
        VFS-OPTIONS) if [[ $scenario == readonly ]]; then echo ro; else echo rw; fi ;;
        FS-OPTIONS) echo 'rw,addr=192.0.2.50,vers=4.2' ;;
        *) return 1 ;;
    esac
}
ip() {
    if [[ $scenario == loopback ]]; then echo "local 192.0.2.50 dev lo src 192.0.2.50"
    else echo "192.0.2.50 dev eth0 src 192.0.2.1"; fi
}
df() {
    if [[ $scenario == low_space ]]; then echo 1024; else echo 8000000000; fi
}
pg_dump() {
    if [[ $1 == --version ]]; then echo "pg_dump (PostgreSQL) 16.9"; return; fi
    [[ $* == '-w -Fc --snapshot=00000003-000000CD-1 --dbname=service=proofmesh-production' ]] || return 1
    touch "$dir/dumped"
    echo 'fixture archive'
    if [[ $scenario == dump_error ]]; then echo SECRET_FIXTURE >&2; return 1; fi
}
pg_restore() {
    if [[ $1 == --version ]]; then echo "pg_restore (PostgreSQL) 16.9"; return; fi
    if [[ $1 == --list ]]; then
        [[ $2 -ef $local_window/window.dump && $scenario != invalid_archive ]]
        return
    fi
    [[ $1 == --exit-on-error && $2 == --file=- && $3 -ef $offsite_window/window.dump ]] || return 1
    echo '/* fixture restore */'
    if [[ $scenario == restore_error ]]; then echo SECRET_FIXTURE >&2; return 1; fi
}
sync() {
    if [[ $scenario == bad_copy && -f $offsite_window/window.dump ]]; then
        printf x >> "$offsite_window/window.dump"
    fi
}
psql() {
    if [[ $1 == --version ]]; then
        if [[ $scenario == old_pg ]]; then echo 'psql (PostgreSQL) 15.8'
        else echo 'psql (PostgreSQL) 16.9'; fi
        return
    fi
    local query service id=789 db=restore recovery=f
    service=${!#}
    service=${service#--dbname=service=}
    [[ $* == *'--set=ON_ERROR_STOP=1'* ]] || return 1
    IFS= read -r query
    if [[ $query == 'BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;'* ]]; then
        [[ $service == proofmesh-production && $query == *'search_path TO "app"'*'row_security = off'* ]] || return 1
        local line
        while [[ $query != *';' || $query != *schema_migrations* ]]; do
            IFS= read -r line || return 1
            query+=$line
        done
        [[ $query == *"system_identifier::text"*"= '456'"*"current_database() = 'production'"*pg_export_snapshot* ]] || return 1
        if [[ $scenario == source_drift ]]; then echo "|$fixture_hash"; return; fi
        echo "00000003-000000CD-1|$fixture_hash"
        IFS= read -r line
        [[ $line == 'ROLLBACK;' ]]
        return
    fi
    query+=$(cat)
    if [[ $service == proofmesh-production ]]; then
        [[ $query == "BEGIN READ ONLY;"* ]] || return 1
        id=456
        db=production
    elif [[ $service != proofmesh-restore ]]; then
        return 1
    fi
    case $query in
        *pg_database_size*)
            if [[ $scenario == same_instance ]]; then id=456; fi
            if [[ $scenario == same_db ]]; then db=production; fi
            if [[ $scenario == recovery && $service == proofmesh-production ]]; then recovery=t; fi
            echo "160009|$id|5432|$db|123456|$recovery|app" ;;
        BEGIN\;*)
            [[ $service == proofmesh-restore ]] || return 1
            printf '%s\n' "$query" > "$dir/restore.sql"
            [[ $query == *"system_identifier::text"*"= '789'"*"current_setting('port') = '5432'"* &&
               $query == *"current_database() = 'restore'"*pg_depend*'/* fixture restore */'* &&
               $query == *'search_path TO "app"'*'row_security = off'*schema_migrations*internal_score_events*"$fixture_hash"*'COMMIT;' ]] || return 1
            [[ $scenario != target_drift ]] || return 1 ;;
        *pg_depend*)
            if [[ $scenario == nonempty ]]; then echo f; else echo t; fi ;;
        *schema_migrations*)
            if [[ ( $scenario == bad_summary && $service == proofmesh-restore ) ||
                  ( $scenario == source_change && $service == proofmesh-production && -f $dir/dumped ) ]]; then
                printf 'd%.0s' {1..64}
            else echo "$fixture_hash"; fi ;;
        *) return 1 ;;
    esac
}

if [[ $scenario == check ]]; then
    main --check
    [[ ! -e $local_window && ! -e $offsite_window ]]
else
    main
    [[ -s $local_window/VERIFIED ]]
    cmp "$local_window/window.dump" "$offsite_window/window.dump"
    (cd "$offsite_window" && sha256sum -c window.dump.sha256)
fi
