#!/usr/bin/env bash
set -euo pipefail

# ProofMesh production Caddy upgrade and rollback tool for issue #1300.
# The release SHA-512 values come from Caddy's v2.11.9 checksums.txt. The
# SHA-256 values come from the official GitHub release asset digests. Both
# digests are checked for every archive, including --archive inputs.

readonly CADDY_VERSION="v2.11.9"
readonly CADDY_RELEASE_BASE="https://github.com/caddyserver/caddy/releases/download/${CADDY_VERSION}"
readonly CADDY_CHECKSUMS_URL="${CADDY_RELEASE_BASE}/caddy_2.11.9_checksums.txt"
readonly DEFAULT_BACKUP_DIR="/opt/proofmesh/production/caddy-backups"
readonly DEFAULT_CADDYFILE="/etc/caddy/Caddyfile"

MODE=""
CADDY_BIN="${CADDY_BIN:-}"
TARGET_BIN=""
CADDYFILE="${CADDYFILE:-$DEFAULT_CADDYFILE}"
BACKUP_DIR="${CADDY_BACKUP_DIR:-$DEFAULT_BACKUP_DIR}"
RESTART_CMD="${CADDY_RESTART_CMD:-systemctl restart caddy.service}"
VERIFY_URL="${CADDY_VERIFY_URL:-}"
POST_CHECK_CMD="${CADDY_POST_CHECK_CMD:-}"
ARCH="${CADDY_ARCH:-}"
ARCHIVE=""
NO_SETCAP=0
AUTO_ROLLBACK=0

TMP_DIR=""
PREVIOUS_BACKUP=""

die() {
    printf 'ERROR: %s\n' "$*" >&2
    exit 1
}

info() {
    printf '%s\n' "$*"
}

usage() {
    cat <<'EOF'
Usage: upgrade-caddy.sh --check [options]
       upgrade-caddy.sh --upgrade [options]
       upgrade-caddy.sh --rollback [options]

Modes:
  --check                 Read-only Caddy and service preflight.
  --upgrade               Validate, back up, atomically replace, restart, verify.
  --rollback              Atomically restore the backup named by previous.

Options:
  --caddy-bin PATH        Installed Caddy binary (default: command lookup or /usr/bin/caddy).
  --caddyfile PATH        Caddyfile (default: /etc/caddy/Caddyfile).
  --backup-dir PATH       Backup directory (default: /opt/proofmesh/production/caddy-backups).
  --restart-cmd COMMAND   Restart command (default: systemctl restart caddy.service).
  --verify-url URL        Run HTTP/1.1, HTTP/2, endpoint, MCP, and asset checks against URL.
  --post-check-cmd CMD    Run an additional post-restart check through bash -c.
  --no-setcap             Do not apply cap_net_bind_service to the live candidate.
  --auto-rollback         Roll back automatically when post-upgrade checks fail.
  --arch ARCH             amd64 or arm64, with optional linux_ prefix.
  --archive PATH          Pre-downloaded official Caddy tarball.
  -h, --help              Show this help.

The CADDY_UPGRADE_TEST_DIGESTS=1 environment is reserved for hermetic tests. It
requires CADDY_UPGRADE_SHA256 and CADDY_UPGRADE_SHA512 and still verifies both
digests exactly. Production invocations use the pinned v2.11.9 digests below.
EOF
}

cleanup() {
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf -- "$TMP_DIR"
    fi
}
trap cleanup EXIT

while (($#)); do
    case "$1" in
        --check|--upgrade|--rollback)
            [[ -z "$MODE" ]] || die "choose exactly one mode"
            MODE="${1#--}"
            shift
            ;;
        --caddy-bin)
            (($# >= 2)) || die "--caddy-bin requires a path"
            CADDY_BIN="$2"
            shift 2
            ;;
        --caddyfile)
            (($# >= 2)) || die "--caddyfile requires a path"
            CADDYFILE="$2"
            shift 2
            ;;
        --backup-dir)
            (($# >= 2)) || die "--backup-dir requires a path"
            BACKUP_DIR="$2"
            shift 2
            ;;
        --restart-cmd)
            (($# >= 2)) || die "--restart-cmd requires a command"
            RESTART_CMD="$2"
            shift 2
            ;;
        --verify-url)
            (($# >= 2)) || die "--verify-url requires a URL"
            VERIFY_URL="$2"
            shift 2
            ;;
        --post-check-cmd)
            (($# >= 2)) || die "--post-check-cmd requires a command"
            POST_CHECK_CMD="$2"
            shift 2
            ;;
        --no-setcap)
            NO_SETCAP=1
            shift
            ;;
        --auto-rollback)
            AUTO_ROLLBACK=1
            shift
            ;;
        --arch)
            (($# >= 2)) || die "--arch requires amd64 or arm64"
            ARCH="$2"
            shift 2
            ;;
        --archive)
            (($# >= 2)) || die "--archive requires a path"
            ARCHIVE="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1"
            ;;
    esac
done

[[ -n "$MODE" ]] || {
    usage >&2
    exit 2
}

if [[ -z "$CADDY_BIN" ]]; then
    CADDY_BIN="$(command -v caddy 2>/dev/null || true)"
    [[ -n "$CADDY_BIN" ]] || CADDY_BIN="/usr/bin/caddy"
fi
TARGET_BIN="$(readlink -f "$CADDY_BIN")" || die "could not resolve Caddy target path: $CADDY_BIN"

case "${ARCH:-$(uname -m)}" in
    amd64|x86_64|linux_amd64)
        ARCH="amd64"
        ;;
    arm64|aarch64|linux_arm64)
        ARCH="arm64"
        ;;
    *)
        die "unsupported architecture '${ARCH:-$(uname -m)}', use --arch amd64 or --arch arm64"
        ;;
esac

archive_name="caddy_2.11.9_linux_${ARCH}.tar.gz"
case "$ARCH" in
    amd64)
        PINNED_SHA256="5b8cb7faf8726a2028ad96a66e54e6e81e8f361bc6175e5d22bbd997cc5177fb"
        PINNED_SHA512="0e85544340290a16ce4bfb76fe7d65e9de1bf3a6e67f5ccfff30b30d27ea4c73e078077b7bf3e58ae60b6b12e44327705287059c775bca5782e8ee85ea7edd75"
        ;;
    arm64)
        PINNED_SHA256="5e377cff994fc9362a6fcf695c53f226cfca3a3ef85bd3a3687cf252d6310165"
        PINNED_SHA512="9e5e76d7888542924de2c25353ae87c5f77e2a22c5b1198633cae13688922282e05383d142599205c88d8d80eee5e967d291214d7abce4835329a191b20dd6e0"
        ;;
esac

EXPECTED_SHA256="$PINNED_SHA256"
EXPECTED_SHA512="$PINNED_SHA512"
if [[ "${CADDY_UPGRADE_TEST_DIGESTS:-0}" == "1" ]]; then
    [[ -n "${CADDY_UPGRADE_SHA256:-}" && -n "${CADDY_UPGRADE_SHA512:-}" ]] || die "test digest mode requires CADDY_UPGRADE_SHA256 and CADDY_UPGRADE_SHA512"
    EXPECTED_SHA256="$CADDY_UPGRADE_SHA256"
    EXPECTED_SHA512="$CADDY_UPGRADE_SHA512"
fi

run_restart() {
    info "Restarting Caddy with: $RESTART_CMD" || return 1
    bash -c "$RESTART_CMD" || {
        info "ERROR: restart command failed: $RESTART_CMD" >&2
        return 1
    }
}

command_version() {
    "$1" version 2>/dev/null | sed -n '1p'
}

version_is_vulnerable() {
    local version="$1"
    local numeric
    numeric="${version#v}"
    numeric="${numeric%%[^0-9.]*}"
    [[ -n "$numeric" ]] || return 1
    [[ "$numeric" != "2.11.7" && "$(printf '%s\n' 2.11.7 "$numeric" | sort -V | head -n1)" == "$numeric" ]]
}

validate_caddyfile() {
    local binary="$1"
    [[ -f "$CADDYFILE" ]] || die "Caddyfile does not exist: $CADDYFILE"
    info "Validating Caddyfile with $binary"
    "$binary" validate --config "$CADDYFILE" --adapter caddyfile
}

show_systemd_state() {
    if ! command -v systemctl >/dev/null 2>&1; then
        info "systemd: unavailable"
        return
    fi
    local active pid started uptime
    active="$(systemctl is-active caddy.service 2>/dev/null || true)"
    pid="$(systemctl show caddy.service --property MainPID --value 2>/dev/null || true)"
    started="$(systemctl show caddy.service --property ActiveEnterTimestamp --value 2>/dev/null || true)"
    uptime="unknown"
    if [[ "$pid" =~ ^[1-9][0-9]*$ && -r "/proc/$pid/stat" ]]; then
        local start_ticks hz boot_seconds start_seconds now_seconds
        start_ticks="$(awk '{print $22}' "/proc/$pid/stat")"
        hz="$(getconf CLK_TCK)"
        boot_seconds="$(awk '$1 == "btime" {print $2}' /proc/stat)"
        now_seconds="$(date +%s)"
        start_seconds=$((boot_seconds + start_ticks / hz))
        uptime="$((now_seconds - start_seconds))s"
    fi
    info "systemd: state=${active:-unknown} pid=${pid:-unknown} active-since=${started:-unknown} uptime=$uptime"
}

check_installed() {
    [[ -x "$TARGET_BIN" ]] || die "Caddy binary is not executable: $CADDY_BIN (target $TARGET_BIN)"
    info "Caddy binary: $CADDY_BIN"
    local version
    version="$(command_version "$TARGET_BIN")"
    [[ -n "$version" ]] || die "could not read Caddy version from $TARGET_BIN"
    info "Caddy version: $version"
    if version_is_vulnerable "$version"; then
        info "VULNERABLE: $version is older than v2.11.7 and is affected by upstream Caddy #8101 (HTTP/2 IdleTimeoutReader panic)."
        return 10
    fi
    info "Caddy version is at least v2.11.7 and is outside the #8101 vulnerable range."
}

check_capabilities() {
    if command -v getcap >/dev/null 2>&1; then
        local caps
        caps="$(getcap -n "$TARGET_BIN" 2>/dev/null || true)"
        info "Caddy capabilities: ${caps:-none}"
    else
        info "Caddy capabilities: getcap unavailable"
    fi
}

run_check() {
    local status=0
    check_installed || status=$?
    check_capabilities
    show_systemd_state
    if ! validate_caddyfile "$TARGET_BIN"; then
        info "Caddyfile validation: failed"
        status=1
    else
        info "Caddyfile validation: passed"
    fi
    return "$status"
}

verify_archive() {
    local archive="$1"
    [[ -f "$archive" ]] || die "archive does not exist: $archive"
    command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"
    command -v sha512sum >/dev/null 2>&1 || die "sha512sum is required"
    local actual_sha256 actual_sha512
    actual_sha256="$(sha256sum "$archive" | awk '{print $1}')"
    actual_sha512="$(sha512sum "$archive" | awk '{print $1}')"
    [[ "$actual_sha256" == "$EXPECTED_SHA256" ]] || die "SHA-256 mismatch for $archive: expected $EXPECTED_SHA256, got $actual_sha256"
    [[ "$actual_sha512" == "$EXPECTED_SHA512" ]] || die "SHA-512 mismatch for $archive: expected $EXPECTED_SHA512, got $actual_sha512"
    info "Verified SHA-256 $actual_sha256"
    info "Verified SHA-512 $actual_sha512"
}

download_archive() {
    local destination="$1"
    command -v curl >/dev/null 2>&1 || die "curl is required when --archive is not provided"
    local checksum_file official_sha512
    checksum_file="$TMP_DIR/checksums.txt"
    curl --fail --silent --show-error --location --output "$checksum_file" "$CADDY_CHECKSUMS_URL"
    official_sha512="$(awk -v name="$archive_name" '$2 == name {print $1; exit}' "$checksum_file")"
    [[ "$official_sha512" == "$PINNED_SHA512" ]] || die "official checksums.txt does not match the pinned SHA-512 for $archive_name"
    curl --fail --silent --show-error --location --output "$destination" "${CADDY_RELEASE_BASE}/${archive_name}"
}

extract_candidate() {
    local archive="$1"
    local extract_dir="$TMP_DIR/extracted"
    mkdir -p "$extract_dir"
    tar -xzf "$archive" -C "$extract_dir"
    local candidate
    candidate="$(find "$extract_dir" -type f -name caddy -print -quit)"
    [[ -n "$candidate" && -x "$candidate" ]] || die "archive does not contain an executable caddy binary"
    printf '%s\n' "$candidate"
}

backup_capabilities() {
    local binary="$1"
    if command -v getcap >/dev/null 2>&1; then
        getcap -n "$binary" 2>/dev/null | sed "s#^$binary ##" || true
    fi
}

apply_capabilities() {
    local binary="$1"
    local capabilities="$2"
    if [[ -n "$capabilities" ]]; then
        command -v setcap >/dev/null 2>&1 || {
            info "ERROR: setcap is required to restore Caddy capabilities" >&2
            return 1
        }
        setcap "$capabilities" "$binary" || {
            info "ERROR: failed to restore Caddy capabilities on $binary" >&2
            return 1
        }
    fi
    return 0
}

make_backup() {
    [[ -f "$TARGET_BIN" ]] || die "cannot back up missing Caddy binary: $CADDY_BIN (target $TARGET_BIN)"
    mkdir -p "$BACKUP_DIR"
    local stamp backup
    stamp="$(date -u +%Y%m%dT%H%M%SZ)"
    backup="$BACKUP_DIR/caddy-$stamp-$$"
    while [[ -e "$backup" ]]; do
        sleep 1
        stamp="$(date -u +%Y%m%dT%H%M%SZ)"
        backup="$BACKUP_DIR/caddy-$stamp-$$"
    done
    mkdir "$backup"
    cp -p -- "$TARGET_BIN" "$backup/caddy"
    chmod --reference="$TARGET_BIN" "$backup/caddy"
    chown --reference="$TARGET_BIN" "$backup/caddy"
    printf '%s\n' "$TARGET_BIN" > "$backup/caddy-bin.path"
    backup_capabilities "$TARGET_BIN" > "$backup/capabilities"
    ln -sfn "$(basename "$backup")" "$BACKUP_DIR/previous"
    PREVIOUS_BACKUP="$backup"
    info "Backed up current Caddy to $backup"
}

install_binary_atomically() {
    local source="$1"
    local reference="$2"
    local stage
    stage="$(mktemp "${TARGET_BIN}.upgrade.XXXXXX")"
    cp -- "$source" "$stage"
    chmod --reference="$TARGET_BIN" "$stage"
    chown --reference="$TARGET_BIN" "$stage"
    if ((NO_SETCAP == 0)) && [[ "$(id -u)" == "0" ]]; then
        command -v setcap >/dev/null 2>&1 || die "setcap is required when running as root, or pass --no-setcap"
        setcap cap_net_bind_service=+ep "$stage"
    fi
    mv -f -- "$stage" "$TARGET_BIN"
}

verify_running_version() {
    local expected="${1:-}"
    local version
    version="$(command_version "$TARGET_BIN")" || return 1
    [[ -n "$version" ]] || {
        info "ERROR: could not read running Caddy version from $CADDY_BIN" >&2
        return 1
    }
    info "Running Caddy version: $version"
    if [[ -n "$expected" ]]; then
        [[ "$version" == "$expected"* ]] || {
            info "ERROR: running Caddy version is not $expected: $version" >&2
            return 1
        }
    fi
}

verify_systemd_process() {
    local unit pid live_exe expected_exe
    if [[ ! "$RESTART_CMD" =~ ^[[:space:]]*systemctl[[:space:]]+restart[[:space:]]+([^[:space:]]+)[[:space:]]*$ ]]; then
        return 0
    fi
    unit="${BASH_REMATCH[1]}"
    command -v systemctl >/dev/null 2>&1 || return 0
    [[ -d /proc ]] || return 0
    pid="$(systemctl show -p MainPID --value "$unit")" || return 1
    [[ "$pid" =~ ^[1-9][0-9]*$ ]] || {
        info "ERROR: systemd unit $unit has no valid MainPID: ${pid:-empty}" >&2
        return 1
    }
    live_exe="$(readlink -f "/proc/$pid/exe")" || return 1
    [[ "$live_exe" != *" (deleted)" ]] || {
        info "ERROR: systemd unit $unit MainPID $pid executable is deleted: $live_exe" >&2
        return 1
    }
    expected_exe="$TARGET_BIN"
    [[ "$live_exe" == "$expected_exe" ]] || {
        info "ERROR: systemd unit $unit MainPID $pid executable mismatch: expected $expected_exe, got $live_exe" >&2
        return 1
    }
    info "systemd unit $unit MainPID $pid executable: $live_exe"
}

run_post_checks() {
    local expected_version="${1:-}"
    verify_running_version "$expected_version" || return 1
    verify_systemd_process || return 1
    if [[ -n "$POST_CHECK_CMD" ]]; then
        info "Running post-check command" || return 1
        CADDY_BIN="$CADDY_BIN" VERIFY_URL="$VERIFY_URL" bash -c "$POST_CHECK_CMD" || {
            info "ERROR: post-check command failed" >&2
            return 1
        }
    fi
    [[ -n "$VERIFY_URL" ]] || return 0
    command -v curl >/dev/null 2>&1 || return 1
    local base="$VERIFY_URL"
    base="${base%/}"
    local body="$TMP_DIR/verify-index.html"
    curl_request() {
        local protocol="$1"
        local path="$2"
        local expected_version="$3"
        local expected_status="$4"
        local output="$5"
        local result status version
        shift 5
        result="$(curl --silent --show-error --max-time 20 "$protocol" "$@" --output "$output" --write-out '%{http_code} %{http_version}' "${base}${path}")" || return 1
        status="${result%% *}"
        version="${result#* }"
        [[ "$status" == "$expected_status" ]] || {
            info "ERROR: $protocol $path returned HTTP $status" >&2
            return 1
        }
        [[ "$version" == "$expected_version" ]] || {
            info "ERROR: $protocol $path negotiated HTTP/$version, expected HTTP/$expected_version" >&2
            return 1
        }
    }
    info "Verifying HTTPS HTTP/1.1 root" || return 1
    curl_request --http1.1 / 1.1 200 "$body" || return 1
    info "Verifying HTTPS HTTP/2 root" || return 1
    curl_request --http2 / 2 200 /dev/null || return 1
    for path in /api/runtime '/api/cluster/live?public=1'; do
        info "Verifying HTTP/2 $path" || return 1
        curl_request --http2 "$path" 2 200 /dev/null || return 1
    done
    info "Verifying read-only MCP initialize" || return 1
    curl_request --http2 /mcp 2 200 /dev/null --header 'Content-Type: application/json' --data '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"proofmesh-caddy-check","version":"1"}}}' || return 1
    local assets asset
    if assets="$(grep -oE '(src|href)=\"(/assets/[^\"]+)' "$body" 2>/dev/null | sed -E 's/^[^=]+=\"//; s/\"$//' | sort -u)"; then
        :
    else
        local asset_status=$?
        [[ "$asset_status" == "1" ]] || return 1
        assets=""
    fi
    while IFS= read -r asset; do
        [[ -n "$asset" ]] || continue
        case "$asset" in
            http://*|https://*) continue ;;
        esac
        info "Verifying static asset $asset" || return 1
        curl_request --http2 "$asset" 2 200 /dev/null || return 1
    done <<< "$assets"
    info "Post-upgrade HTTP/TLS verification passed" || return 1
}

restore_previous_atomically() {
    [[ -L "$BACKUP_DIR/previous" ]] || {
        info "ERROR: missing backup symlink: $BACKUP_DIR/previous" >&2
        return 1
    }
    local previous_dir
    previous_dir="$(readlink -f "$BACKUP_DIR/previous")" || {
        info "ERROR: could not resolve backup symlink: $BACKUP_DIR/previous" >&2
        return 1
    }
    [[ -d "$previous_dir" ]] || {
        info "ERROR: backup target does not exist: $previous_dir" >&2
        return 1
    }
    [[ -f "$previous_dir/caddy" ]] || {
        info "ERROR: backup is missing caddy binary: $previous_dir/caddy" >&2
        return 1
    }
    if [[ -f "$previous_dir/caddy-bin.path" ]]; then
        local recorded_target requested_target
        recorded_target="$(cat "$previous_dir/caddy-bin.path")" || {
            info "ERROR: could not read backed-up Caddy target path" >&2
            return 1
        }
        requested_target="$TARGET_BIN"
        [[ -n "$recorded_target" ]] || {
            info "ERROR: backed-up Caddy target path is empty: $previous_dir/caddy-bin.path" >&2
            return 1
        }
        if [[ "$requested_target" != "$recorded_target" ]]; then
            info "ERROR: Caddy rollback target mismatch: backup records $recorded_target, requested $requested_target" >&2
            return 1
        fi
    fi
    local stage
    stage="$(mktemp "${TARGET_BIN}.rollback.XXXXXX")" || {
        info "ERROR: could not create rollback staging file for $TARGET_BIN" >&2
        return 1
    }
    cp -- "$previous_dir/caddy" "$stage" || {
        info "ERROR: could not copy backed-up Caddy to $stage" >&2
        return 1
    }
    chmod --reference="$previous_dir/caddy" "$stage" || {
        info "ERROR: could not preserve Caddy mode on $stage" >&2
        return 1
    }
    chown --reference="$previous_dir/caddy" "$stage" || {
        info "ERROR: could not preserve Caddy owner on $stage" >&2
        return 1
    }
    local capabilities
    capabilities="$(cat "$previous_dir/capabilities" 2>/dev/null)" || {
        info "ERROR: could not read backed-up Caddy capabilities" >&2
        return 1
    }
    apply_capabilities "$stage" "$capabilities" || return 1
    mv -f -- "$stage" "$TARGET_BIN" || {
        info "ERROR: could not atomically restore Caddy to $TARGET_BIN" >&2
        return 1
    }
    PREVIOUS_BACKUP="$previous_dir"
    info "Restored Caddy from $previous_dir" || return 1
}

rollback_and_verify() {
    restore_previous_atomically || return 1
    run_restart || return 1
    run_post_checks || return 1
}

run_upgrade() {
    [[ -x "$TARGET_BIN" ]] || die "installed Caddy binary is not executable: $CADDY_BIN (target $TARGET_BIN)"
    [[ -f "$CADDYFILE" ]] || die "Caddyfile does not exist: $CADDYFILE"
    TMP_DIR="$(mktemp -d)"
    local archive="$ARCHIVE"
    if [[ -z "$archive" ]]; then
        archive="$TMP_DIR/$archive_name"
        download_archive "$archive"
    fi
    verify_archive "$archive"
    local candidate candidate_version
    candidate="$(extract_candidate "$archive")"
    candidate_version="$(command_version "$candidate")"
    [[ "$candidate_version" == "$CADDY_VERSION"* ]] || die "candidate version is not $CADDY_VERSION: $candidate_version"
    info "Candidate Caddy version: $candidate_version"
    validate_caddyfile "$candidate" || die "candidate Caddyfile validation failed. Live Caddy was not modified."
    make_backup
    install_binary_atomically "$candidate" "$TARGET_BIN"
    run_restart || {
        info "Restart failed. Roll back with: $0 --rollback --caddy-bin '$CADDY_BIN' --caddyfile '$CADDYFILE' --backup-dir '$BACKUP_DIR' --restart-cmd '$RESTART_CMD'"
        return 1
    }
    if ! run_post_checks "$CADDY_VERSION"; then
        info "Post-upgrade verification failed. Roll back with: $0 --rollback --caddy-bin '$CADDY_BIN' --caddyfile '$CADDYFILE' --backup-dir '$BACKUP_DIR' --restart-cmd '$RESTART_CMD'"
        if ((AUTO_ROLLBACK)); then
            info "--auto-rollback is enabled, restoring the previous Caddy binary"
            rollback_and_verify || return 1
            info "Automatic rollback completed"
        fi
        return 1
    fi
    info "Caddy $CADDY_VERSION upgrade completed"
}

run_rollback() {
    [[ -f "$CADDYFILE" ]] || die "Caddyfile does not exist: $CADDYFILE"
    TMP_DIR="$(mktemp -d)"
    rollback_and_verify
    info "Caddy rollback completed"
}

case "$MODE" in
    check)
        run_check
        ;;
    upgrade)
        run_upgrade
        ;;
    rollback)
        run_rollback
        ;;
esac
