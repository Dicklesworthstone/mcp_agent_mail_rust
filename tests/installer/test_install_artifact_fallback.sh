#!/usr/bin/env bash
#
# Verifies artifact fallback plus the fail-closed release-evidence contract
# shared by the Unix and Windows installers: exact tag identity, checksum and
# Sigstore/Minisign witnesses, exact archive inventory, and exact
# staged/post-install binary versions. The Minisign cases use the real verifier.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
INSTALL_SH="$REPO_ROOT/install.sh"
INSTALL_PS1="$REPO_ROOT/install.ps1"
CI_YML="$REPO_ROOT/.github/workflows/ci.yml"

if [ ! -f "$INSTALL_SH" ] || [ ! -f "$INSTALL_PS1" ] || [ ! -f "$CI_YML" ]; then
    echo "FATAL: installer or CI source not found ($INSTALL_SH, $INSTALL_PS1, or $CI_YML)" >&2
    exit 2
fi

minisign_bin="$(type -P minisign 2>/dev/null || true)"
if [ -z "$minisign_bin" ] || [ ! -x "$minisign_bin" ]; then
    echo "FATAL: real minisign is required for installer release replay regressions (apt install minisign or brew install minisign)" >&2
    exit 2
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo "FATAL: real Cargo metadata is required for source dependency boundary regressions" >&2
    exit 2
fi

ts() { date -u +%Y-%m-%dT%H:%M:%SZ; }
step() { echo "[ARTIFACT_FALLBACK_TEST $(ts)] $*" >&2; }

# Lock tests require a physical path, including when macOS uses /var or /tmp
# aliases for the system temporary directory.
tmp_parent="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)"
tmp="$(mktemp -d "$tmp_parent/mcp-agent-mail-artifact-fallback.XXXXXX")"
cleanup_tmp() {
    if [ "${AM_E2E_KEEP_TMP:-0}" = "1" ] || [ "${AM_E2E_KEEP_TMP:-0}" = "true" ]; then
        step "retaining temporary directory (AM_E2E_KEEP_TMP=1): $tmp"
        return
    fi
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$tmp" <<'PY' || true
import pathlib
import shutil
import sys

path = pathlib.Path(sys.argv[1])
if path.exists() and path.is_dir():
    shutil.rmtree(path)
PY
    else
        step "retaining temporary directory without python cleanup: $tmp"
    fi
}
trap cleanup_tmp EXIT

extract="$tmp/install_artifact_functions.sh"
extract_function() {
    local fn="$1"
    sed -n "/^${fn}() {/,/^}/p" "$INSTALL_SH"
}

{
    echo 'QUIET=0'
    echo 'HAS_GUM=0'
    echo 'NO_GUM=1'
    echo 'VERBOSE=0'
    echo 'VERBOSE_DUMP_LINES=20'
    echo 'LOG_FILE=/tmp/unused-installer-verification-test.log'
    echo 'ISSUES_URL=https://example.invalid/issues'
    echo 'COSIGN_BIN='
    echo 'MINISIGN_TRUST_MIN_VERSION=0.3.31'
    sed -n '/^MINISIGN_PUBLIC_KEY=/p' "$INSTALL_SH"
    sed -n '/^GLIBC_BUILD_MIN_RELEASE=/p;/^GLIBC_BUILD_FLOOR=/p;/^LINUX_LIBC_CHOICE=/p' "$INSTALL_SH"
    echo 'RELEASE_TRUST_MODEL='
    echo 'BINARY_TRANSACTION_ACTIVE_INSTALL_DIR='
    echo 'BINARY_TRANSACTION_RECOVERY_ACTIVE=0'
    echo 'BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED=0'
    echo 'BINARY_TRANSACTION_LAST_ARCHIVE_PATH='
    echo 'SOURCE_INSTALL_RECEIPT_ENABLED=0'
    echo 'SOURCE_INSTALL_RELEASE_TAG='
    echo 'SOURCE_INSTALL_COMMIT='
    echo 'SOURCE_INSTALL_CARGO_LOCK_SHA256='
    echo 'TXN_NONCE='
    echo 'TXN_HAD_SERVER='
    echo 'TXN_HAD_CLI='
    echo 'TXN_OLD_SERVER_HASH='
    echo 'TXN_OLD_CLI_HASH='
    echo 'TXN_NEW_SERVER_HASH='
    echo 'TXN_NEW_CLI_HASH='
    echo 'TXN_SOURCE_RECEIPT_HASH='
    echo 'TXN_METADATA_HASH='
    echo 'TXN_FORWARD_PHASE='
    echo 'TXN_HAS_ROLLBACK_PHASE=0'
    echo 'TXN_TARGET_STATE='
    extract_function info
    extract_function ok
    extract_function warn
    extract_function err
    extract_function error_support_hint
    echo 'verbose() { :; }'
    extract_function establish_release_contract
    extract_function establish_release_trust_model
    extract_function dotted_version_at_least
    extract_function host_glibc_version
    extract_function select_linux_x86_64_target
    extract_function detect_platform
    extract_function capture_command_with_timeout
    extract_function set_artifact_url
    extract_function artifact_url_for_target_ext
    extract_function artifact_url_for_target
    extract_function set_target_artifact_ext
    extract_function set_target_artifact
    extract_function linux_x86_64_gnu_fallback_allowed
    extract_function artifact_url_reachable
    extract_function artifact_target_fallback_allowed
    extract_function select_artifact_for_target_if_available
    extract_function select_current_target_artifact_if_available
    extract_function select_same_target_gzip_artifact
    extract_function select_linux_x86_64_gnu_artifact
    extract_function select_linux_x86_64_gnu_artifact_if_available
    extract_function installer_path_owner_uid
    extract_function installer_directory_identity
    extract_function installer_lock_fd_identity
    extract_function installer_kernel_lock
    extract_function acquire_installer_lock
    extract_function verify_installer_lock_authorities
    extract_function release_installer_lock
    extract_function check_existing_install
    extract_function preflight_checks
    extract_function preflight_destination_checks
    extract_function check_network
    extract_function persist_installer_copy
    extract_function verify_checksum
    extract_function resolve_and_verify_archive_checksum
    extract_function require_safe_cosign
    extract_function verify_sigstore_bundle
    extract_function require_minisign
    extract_function verify_minisign_signed_checksum
    extract_function verify_release_archive
    extract_function verify_archive_members_exact
    extract_function extract_release_archive
    extract_function binary_version_matches_exact
    extract_function verify_release_binaries_exact
    extract_function ensure_real_directory_tree
    extract_function ensure_real_file_target_path
    extract_function file_sha256_hex
    extract_function source_dependency_lock_sha256
    extract_function validate_source_dependency_paths
    extract_function installer_path_mode
    extract_function installer_path_link_count
    extract_function installer_entry_exists
    extract_function validate_installer_owned_regular_file
    extract_function validate_binary_transaction_directory
    extract_function sync_installer_paths_durably
    extract_function move_installer_entry_no_replace
    extract_function write_binary_transaction_file_exclusive
    extract_function validate_binary_transaction_hash
    extract_function binary_transaction_active_path
    extract_function persist_binary_transaction_phase
    extract_function validate_binary_transaction_phase_file
    extract_function validate_binary_transaction_phase_marker
    extract_function validate_binary_transaction_source_receipt
    extract_function write_binary_transaction_source_receipt
    extract_function read_binary_transaction_metadata
    extract_function validate_binary_transaction_inventory_and_phases
    extract_function inspect_binary_transaction_forward_target
    extract_function validate_binary_transaction_forward_window
    extract_function rollback_binary_transaction_target
    extract_function archive_binary_transaction
    extract_function recover_binary_pair_transaction_impl
    extract_function recover_binary_pair_transaction
    extract_function preserve_binary_transaction_original
    extract_function publish_binary_transaction_new
    extract_function prepare_binary_pair_transaction
    extract_function abort_binary_pair_transaction
    extract_function install_binary_pair_transactional
    extract_function handle_binary_transaction_signal
    extract_function cleanup
} >"$extract"

for required in establish_release_contract set_artifact_url check_network \
    select_linux_x86_64_gnu_artifact_if_available verify_release_archive \
    verify_archive_members_exact extract_release_archive verify_release_binaries_exact require_safe_cosign \
    require_minisign verify_minisign_signed_checksum \
    install_binary_pair_transactional recover_binary_pair_transaction \
    validate_binary_transaction_source_receipt \
    installer_path_owner_uid preflight_checks \
    preflight_destination_checks; do
    if ! grep -q "^${required}()" "$extract"; then
        echo "FATAL: could not extract ${required} from install.sh" >&2
        exit 2
    fi
done

mkdir -p "$tmp/bin"
cat >"$tmp/bin/curl" <<'SHIM'
#!/usr/bin/env bash
set -euo pipefail
url="${*: -1}"
printf '%s\n' "$url" >>"${CURL_LOG:?}"
case "$url" in
    *installer-source.sh)
        printf '%s\n' '#!/usr/bin/env bash' '#' '# mcp-agent-mail installer' 'echo persisted-installer'
        exit 0
        ;;
    *invalid-installer.sh)
        printf '%s\n' '<html>not an installer</html>'
        exit 0
        ;;
    *x86_64-unknown-linux-musl.tar.xz)
        exit "${MUSL_XZ_RC:-${MUSL_RC:-22}}"
        ;;
    *x86_64-unknown-linux-musl.tar.gz)
        exit "${MUSL_GZ_RC:-22}"
        ;;
    *x86_64-unknown-linux-gnu.tar.xz)
        exit "${GNU_XZ_RC:-${GNU_RC:-0}}"
        ;;
    *x86_64-unknown-linux-gnu.tar.gz)
        exit "${GNU_GZ_RC:-22}"
        ;;
    *custom.tar.xz)
        exit "${CUSTOM_RC:-22}"
        ;;
    *custom.tar.gz)
        exit "${CUSTOM_RC:-22}"
        ;;
    *)
        exit 0
        ;;
esac
SHIM
chmod +x "$tmp/bin/curl"

cat >"$tmp/bin/cosign" <<'SHIM'
#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "version" ]; then
    if [ "${COSIGN_VERSION_MODE:-normal}" = "hang" ]; then
        sleep 30 &
        wait
    fi
    printf '%s\n' "${COSIGN_VERSION_OUTPUT:-GitVersion: v3.1.3}"
    exit 0
fi
for trust_name in SIGSTORE_ROOT_FILE SIGSTORE_REKOR_PUBLIC_KEY SIGSTORE_CT_LOG_PUBLIC_KEY_FILE; do
    if [ -n "${!trust_name:-}" ]; then
        echo "custom trust environment leaked into cosign: $trust_name" >&2
        exit 43
    fi
done
if [ -n "${COSIGN_LOG:-}" ]; then
    printf '%s\n' "$@" >>"$COSIGN_LOG"
fi

certificate_identity="${COSIGN_CERTIFICATE_IDENTITY:-}"
identity=""
identity_regexp=""
args=("$@")
for ((index = 0; index < ${#args[@]}; index++)); do
    case "${args[$index]}" in
        --certificate-identity)
            index=$((index + 1))
            identity="${args[$index]:-}"
            ;;
        --certificate-identity-regexp)
            index=$((index + 1))
            identity_regexp="${args[$index]:-}"
            ;;
    esac
done

if [ -n "$certificate_identity" ]; then
    if [ -n "$identity" ]; then
        [ "$certificate_identity" = "$identity" ] || exit 42
    elif [ -n "$identity_regexp" ]; then
        [[ "$certificate_identity" =~ $identity_regexp ]] || exit 42
    else
        exit 42
    fi
fi
exit "${COSIGN_VERIFY_RC:-0}"
SHIM
chmod +x "$tmp/bin/cosign"

run_case() {
    local name="$1"
    shift
    local curl_log="$tmp/${name}.curl.log"
    : >"$curl_log"
    MUSL_RC="${MUSL_RC:-}" GNU_RC="${GNU_RC:-}" CUSTOM_RC="${CUSTOM_RC:-}" \
        CURL_LOG="$curl_log" PATH="$tmp/bin:$PATH" "$@" >"$tmp/${name}.out" 2>&1
    cat "$tmp/${name}.out"
}

step "scenario A: missing MUSL but reachable GNU switches without warning"
output_a=$(
    MUSL_XZ_RC=22 MUSL_GZ_RC=22 GNU_XZ_RC=22 GNU_GZ_RC=0 run_case scenario_a bash -c "
        source '$extract'
        OWNER=Dicklesworthstone
        REPO=mcp_agent_mail_rust
        VERSION=v0.2.51
        FROM_SOURCE=0
        OFFLINE=0
        ARTIFACT_URL=''
        TARGET=x86_64-unknown-linux-musl
        set_artifact_url
        check_network
        printf 'TARGET=%s\nURL=%s\n' \"\$TARGET\" \"\$URL\"
    "
)

if ! grep -q 'TARGET=x86_64-unknown-linux-gnu' <<<"$output_a"; then
    echo "FAIL: expected check_network to switch TARGET to GNU" >&2
    echo "$output_a" >&2
    exit 1
fi
if ! grep -q 'URL=.*x86_64-unknown-linux-gnu.tar.gz' <<<"$output_a"; then
    echo "FAIL: expected check_network to select the GNU .tar.gz artifact" >&2
    echo "$output_a" >&2
    exit 1
fi
if grep -q 'Network check failed' <<<"$output_a"; then
    echo "FAIL: GNU fallback should avoid the network warning" >&2
    echo "$output_a" >&2
    exit 1
fi
if ! grep -q 'x86_64-unknown-linux-musl.tar.xz' "$tmp/scenario_a.curl.log"; then
    echo "FAIL: scenario A did not probe the preferred MUSL artifact" >&2
    exit 1
fi
if ! grep -q 'x86_64-unknown-linux-gnu.tar.gz' "$tmp/scenario_a.curl.log"; then
    echo "FAIL: scenario A did not probe the GNU gzip fallback artifact" >&2
    exit 1
fi

step "scenario B: reachable MUSL keeps MUSL target and does not probe GNU"
output_b=$(
    MUSL_XZ_RC=0 GNU_XZ_RC=0 GNU_GZ_RC=0 run_case scenario_b bash -c "
        source '$extract'
        OWNER=Dicklesworthstone
        REPO=mcp_agent_mail_rust
        VERSION=v0.2.51
        FROM_SOURCE=0
        OFFLINE=0
        ARTIFACT_URL=''
        TARGET=x86_64-unknown-linux-musl
        set_artifact_url
        check_network
        printf 'TARGET=%s\nURL=%s\n' \"\$TARGET\" \"\$URL\"
    "
)

if ! grep -q 'TARGET=x86_64-unknown-linux-musl' <<<"$output_b"; then
    echo "FAIL: reachable MUSL artifact should keep the MUSL target" >&2
    echo "$output_b" >&2
    exit 1
fi
if grep -q 'x86_64-unknown-linux-gnu.tar.xz' "$tmp/scenario_b.curl.log"; then
    echo "FAIL: scenario B unexpectedly probed GNU when MUSL was reachable" >&2
    exit 1
fi
if grep -q 'x86_64-unknown-linux-gnu.tar.gz' "$tmp/scenario_b.curl.log"; then
    echo "FAIL: scenario B unexpectedly probed GNU gzip when MUSL was reachable" >&2
    exit 1
fi

step "scenario C: same-target .tar.gz is preferred before switching target"
output_c=$(
    MUSL_XZ_RC=22 MUSL_GZ_RC=0 GNU_XZ_RC=0 GNU_GZ_RC=0 run_case scenario_c bash -c "
        source '$extract'
        OWNER=Dicklesworthstone
        REPO=mcp_agent_mail_rust
        VERSION=v0.3.6
        FROM_SOURCE=0
        OFFLINE=0
        ARTIFACT_URL=''
        TARGET=x86_64-unknown-linux-musl
        set_artifact_url
        check_network
        printf 'TARGET=%s\nURL=%s\n' \"\$TARGET\" \"\$URL\"
    "
)

if ! grep -q 'TARGET=x86_64-unknown-linux-musl' <<<"$output_c"; then
    echo "FAIL: same-target gzip fallback should keep the MUSL target" >&2
    echo "$output_c" >&2
    exit 1
fi
if ! grep -q 'URL=.*x86_64-unknown-linux-musl.tar.gz' <<<"$output_c"; then
    echo "FAIL: expected same-target .tar.gz artifact" >&2
    echo "$output_c" >&2
    exit 1
fi
if grep -q 'x86_64-unknown-linux-gnu' "$tmp/scenario_c.curl.log"; then
    echo "FAIL: same-target gzip fallback should not probe GNU" >&2
    exit 1
fi

step "scenario D: explicit ARTIFACT_URL never falls back"
output_d=$(
    CUSTOM_RC=22 run_case scenario_d bash -c "
        source '$extract'
        OWNER=Dicklesworthstone
        REPO=mcp_agent_mail_rust
        VERSION=v0.2.51
        FROM_SOURCE=0
        OFFLINE=0
        ARTIFACT_URL='https://example.invalid/custom.tar.xz'
        TARGET=x86_64-unknown-linux-musl
        set_artifact_url
        check_network
        printf 'TARGET=%s\nURL=%s\n' \"\$TARGET\" \"\$URL\"
    "
)

if ! grep -q 'Network check failed for https://example.invalid/custom.tar.xz' <<<"$output_d"; then
    echo "FAIL: explicit artifact URL failure should still warn" >&2
    echo "$output_d" >&2
    exit 1
fi
if grep -q 'x86_64-unknown-linux-gnu.tar.xz' "$tmp/scenario_d.curl.log"; then
    echo "FAIL: explicit artifact URL should not probe GNU fallback" >&2
    exit 1
fi
if grep -q 'x86_64-unknown-linux-gnu.tar.gz' "$tmp/scenario_d.curl.log"; then
    echo "FAIL: explicit artifact URL should not probe GNU gzip fallback" >&2
    exit 1
fi

step "scenario E: kernel lock release preserves stale PID evidence and its directory"
lock_dir="$tmp/mcp-agent-mail-install.lock.d"
mkdir "$lock_dir"
echo 999999 >"$lock_dir/pid"
bash -c 'source "$1"; acquire_installer_lock "$2" initial && release_installer_lock initial' \
    -- "$extract" "$lock_dir"
if [ ! -d "$lock_dir" ] || [ "$(cat "$lock_dir/pid")" != 999999 ]; then
    echo "FAIL: kernel lock acquisition/release changed stale PID evidence" >&2
    exit 1
fi

lock_victim_dir="$tmp/installer-lock-victim"
lock_victim_expected="$tmp/installer-lock-victim.expected"
symlink_lock_dir="$tmp/symlink-installer.lock.d"
mkdir "$lock_victim_dir"
printf '%s\n' 'victim-pid-bytes-must-survive' >"$lock_victim_dir/pid"
printf '%s\n' 'victim-pid-bytes-must-survive' >"$lock_victim_expected"
ln -s "$lock_victim_dir" "$symlink_lock_dir"
if bash -c 'source "$1"; acquire_installer_lock "$2" initial' -- "$extract" "$symlink_lock_dir"; then
    echo "FAIL: symlinked installer lock was accepted for acquisition" >&2
    exit 1
fi
if [ ! -L "$symlink_lock_dir" ]; then
    echo "FAIL: symlinked installer lock itself was removed" >&2
    exit 1
fi
if [ ! -d "$lock_victim_dir" ] || ! cmp -s "$lock_victim_expected" "$lock_victim_dir/pid"; then
    echo "FAIL: refused lock acquisition modified the victim directory" >&2
    exit 1
fi

changed_owner_lock_dir="$tmp/changed-owner-installer.lock.d"
mkdir "$changed_owner_lock_dir"
printf '%s\n' '222222' >"$changed_owner_lock_dir/pid"
bash -c 'source "$1"; acquire_installer_lock "$2" initial && release_installer_lock initial' \
    -- "$extract" "$changed_owner_lock_dir"
if [ ! -d "$changed_owner_lock_dir" ] || [ "$(cat "$changed_owner_lock_dir/pid")" != '222222' ]; then
    echo "FAIL: kernel lock release failed to preserve unrelated PID evidence" >&2
    exit 1
fi

# shellcheck disable=SC2016 # grep patterns intentionally match literal shell source.
if grep -q 'rm -rf "${LOCK_DIR' "$INSTALL_SH" || grep -q 'rm -rf "$LOCK_DIR' "$INSTALL_SH"; then
    echo "FAIL: installer lock cleanup must not use rm -rf" >&2
    exit 1
fi

step "scenario E2: exit cleanup preserves status without re-entering ERR"
cleanup_probe="$tmp/cleanup-exit-status.sh"
{
    printf '%s\n' '#!/usr/bin/env bash' 'set -Eeuo pipefail'
    printf '%s\n' 'BINARY_TRANSACTION_ACTIVE_INSTALL_DIR=' \
        'BINARY_TRANSACTION_RECOVERY_ACTIVE=0' \
        'BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED=0' \
        'TMP=' 'LOCKED=0' 'INSTALLER_EXIT_SUCCESS=1'
    printf '%s\n' 'dump_verbose_tail() { :; }' \
        'err() { :; }' \
        'trap '\''exit 97'\'' ERR'
    extract_function release_installer_lock
    extract_function cleanup
    printf '%s\n' 'trap cleanup EXIT' 'exit "${PROBE_RC:?}"'
} >"$cleanup_probe"
chmod 755 "$cleanup_probe"
if PROBE_RC=23 "$cleanup_probe"; then
    echo "FAIL: cleanup changed a deliberate failure into success" >&2
    exit 1
else
    cleanup_probe_rc=$?
fi
if [ "$cleanup_probe_rc" -ne 23 ]; then
    echo "FAIL: cleanup re-entered ERR or changed exit 23 to $cleanup_probe_rc" >&2
    exit 1
fi
PROBE_RC=0 "$cleanup_probe" \
    || { echo "FAIL: cleanup changed a successful exit" >&2; exit 1; }

grep -Fq 'verbose "install:complete rc=0"' "$INSTALL_SH" \
    || { echo "FAIL: installer does not explicitly mark successful completion" >&2; exit 1; }
[ "$(tail -n 1 "$INSTALL_SH")" = 'exit 0' ] \
    || { echo "FAIL: installer does not explicitly exit zero after successful completion" >&2; exit 1; }

step "scenario F: dry-run preserves install state and --force skips installed probes"
dry_run_dest="$tmp/dry-run-dest/nested"
dry_run_skip_marker="$tmp/dry-run-python-migration-skipped"
dry_run_log="$tmp/dry-run-installer.log"
dry_run_log_expected="$tmp/dry-run-installer.expected"
printf '%s\n' 'pre-existing-log-must-not-be-truncated' >"$dry_run_log"
printf '%s\n' 'pre-existing-log-must-not-be-truncated' >"$dry_run_log_expected"
if ! HOME="$tmp/dry-run-home" AM_OFFLINE=1 \
    LOG_FILE="$dry_run_log" \
    PYTHON_MIGRATION_SKIP_MARKER="$dry_run_skip_marker" \
    bash "$INSTALL_SH" --version v9.9.9 --dest "$dry_run_dest" --force \
        --no-migrate --no-easy --no-gum --dry-run >"$tmp/dry-run.out" 2>&1; then
    echo "FAIL: installer dry-run did not exit successfully" >&2
    cat "$tmp/dry-run.out" >&2
    exit 1
fi
if [ -e "$dry_run_dest" ] || [ -L "$dry_run_dest" ]; then
    echo "FAIL: installer dry-run created its destination" >&2
    exit 1
fi
if [ -e "$dry_run_skip_marker" ] || [ -L "$dry_run_skip_marker" ]; then
    echo "FAIL: installer dry-run persisted Python migration state" >&2
    exit 1
fi
if ! cmp -s "$dry_run_log_expected" "$dry_run_log"; then
    echo "FAIL: installer dry-run created or truncated its persistent diagnostic log" >&2
    exit 1
fi
if ! grep -q 'Dry run complete' "$tmp/dry-run.out"; then
    echo "FAIL: installer dry-run did not report completion" >&2
    exit 1
fi

uninstall_dry_dest="$tmp/uninstall-dry-run-dest"
mkdir "$uninstall_dry_dest"
for binary in am mcp-agent-mail; do
    printf '%s\n' "preserve-$binary" >"$uninstall_dry_dest/$binary"
    printf '%s\n' "preserve-$binary" >"$tmp/uninstall-dry-run-$binary.expected"
    chmod +x "$uninstall_dry_dest/$binary"
done
if HOME="$tmp/uninstall-dry-run-home" LOG_FILE="$tmp/uninstall-dry-run.log" \
    bash "$INSTALL_SH" --uninstall --dry-run --dest "$uninstall_dry_dest" --no-gum \
        >"$tmp/uninstall-dry-run.out" 2>&1; then
    echo "FAIL: unsupported uninstall dry-run was accepted" >&2
    exit 1
fi
for binary in am mcp-agent-mail; do
    if ! cmp -s "$tmp/uninstall-dry-run-$binary.expected" "$uninstall_dry_dest/$binary"; then
        echo "FAIL: uninstall dry-run modified $binary" >&2
        exit 1
    fi
done
if ! grep -q 'refusing to uninstall' "$tmp/uninstall-dry-run.out"; then
    echo "FAIL: uninstall dry-run rejection was not actionable" >&2
    cat "$tmp/uninstall-dry-run.out" >&2
    exit 1
fi

force_probe_dir="$tmp/force-probe-dest"
force_probe_marker="$tmp/force-probe.marker"
mkdir -p "$force_probe_dir"
for binary in am mcp-agent-mail; do
    cat >"$force_probe_dir/$binary" <<'SHIM'
#!/usr/bin/env bash
printf '%s\n' "$0" >>"${PROBE_MARKER:?}"
printf '%s\n' "unexpected installed binary probe"
SHIM
    chmod +x "$force_probe_dir/$binary"
done

PROBE_MARKER="$force_probe_marker" bash -c "
    source '$extract'
    check_disk_space() { :; }
    check_write_permissions() { :; }
    check_network() { :; }
    check_git_version_known_bad() { :; }
    DEST='$force_probe_dir'
    BIN_CLI=am
    BIN_SERVER=mcp-agent-mail
    FORCE_INSTALL=1
    preflight_checks
"
if [ -e "$force_probe_marker" ]; then
    echo "FAIL: --force executed an installed binary during preflight" >&2
    exit 1
fi

PROBE_MARKER="$force_probe_marker" bash -c "
    source '$extract'
    check_disk_space() { :; }
    check_write_permissions() { :; }
    check_network() { :; }
    check_git_version_known_bad() { :; }
    DEST='$force_probe_dir'
    BIN_CLI=am
    BIN_SERVER=mcp-agent-mail
    FORCE_INSTALL=0
    preflight_checks
"
if [ "$(wc -l <"$force_probe_marker" | tr -d '[:space:]')" != "2" ]; then
    echo "FAIL: non-forced preflight did not execute both installed-binary probes" >&2
    exit 1
fi

step "scenario G: piped installer persistence is complete-or-untouched"
piped_home="$tmp/piped-home"
mkdir -p "$piped_home"
{
    printf '%s\n' \
        'OFFLINE=0' \
        'INSTALL_SCRIPT_URL=https://example.invalid/installer-source.sh' \
        'verbose() { :; }'
    extract_function persist_installer_copy
    # shellcheck disable=SC2016 # generated script must expand this variable at runtime.
    printf '%s\n' 'persist_installer_copy' 'printf "%s\n" "$SAVED_INSTALLER_PATH"'
} | HOME="$piped_home" CURL_LOG="$tmp/scenario_f.curl.log" PATH="$tmp/bin:$PATH" \
    bash >"$tmp/scenario_f.out"

saved_installer="$piped_home/.local/share/mcp-agent-mail/install.sh"
if [ ! -x "$saved_installer" ]; then
    echo "FAIL: piped install did not persist an executable installer" >&2
    exit 1
fi
if ! grep -q '^echo persisted-installer$' "$saved_installer"; then
    echo "FAIL: persisted installer did not contain the complete fetched payload" >&2
    exit 1
fi
if ! grep -Fxq "$saved_installer" "$tmp/scenario_f.out"; then
    echo "FAIL: persisted installer path was not reported" >&2
    exit 1
fi

printf '%s\n' 'known-good-installer' >"$saved_installer"
{
    printf '%s\n' \
        'OFFLINE=0' \
        'INSTALL_SCRIPT_URL=https://example.invalid/custom.tar.xz' \
        'verbose() { :; }'
    extract_function persist_installer_copy
    printf '%s\n' 'persist_installer_copy'
} | HOME="$piped_home" CURL_LOG="$tmp/scenario_f_failed.curl.log" CUSTOM_RC=22 \
    PATH="$tmp/bin:$PATH" bash
if [ "$(cat "$saved_installer")" != "known-good-installer" ]; then
    echo "FAIL: failed installer fetch modified the existing saved copy" >&2
    exit 1
fi

{
    printf '%s\n' \
        'OFFLINE=0' \
        'INSTALL_SCRIPT_URL=https://example.invalid/invalid-installer.sh' \
        'verbose() { :; }'
    extract_function persist_installer_copy
    printf '%s\n' 'persist_installer_copy'
} | HOME="$piped_home" CURL_LOG="$tmp/scenario_f_invalid.curl.log" \
    PATH="$tmp/bin:$PATH" bash
if [ "$(cat "$saved_installer")" != "known-good-installer" ]; then
    echo "FAIL: invalid successful response modified the existing saved copy" >&2
    exit 1
fi

step "scenario H: release archive verification is fail-closed and precedes extraction"
verification_harness="$tmp/verification_harness.sh"
cat >"$verification_harness" <<'HARNESS'
#!/usr/bin/env bash
set -euo pipefail
source "${EXTRACT:?}"

TMP="${CASE_TMP:?}"
CHECKSUM="${CHECKSUM_OVERRIDE:-}"
CHECKSUM_URL=""
SIGSTORE_BUNDLE_URL=""
COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'
# These witness cases exercise the legacy Sigstore path; modern minisign is
# covered by the real signed release installer and updater checks.
VERSION="${REQUESTED_VERSION:-v0.3.30}"
establish_release_contract

download_to_file() {
    local _url="$1"
    local destination="$2"
    local label="$3"
    case "$label" in
        sha256sums-download)
            [ "${WITNESS_MODE:-valid}" = "missing_checksum" ] && return 1
            printf '%s  %s\n' "${ARCHIVE_SHA256:?}" "${ARTIFACT_NAME:?}" >"$destination"
            ;;
        checksum-download)
            return 1
            ;;
        sigstore-bundle)
            case "${WITNESS_MODE:-valid}" in
                missing_bundle) return 1 ;;
                empty_bundle) : >"$destination" ;;
                malformed_bundle) printf '%s\n' '{' >"$destination" ;;
                *) printf '%s\n' '{"mediaType":"application/vnd.dev.sigstore.bundle.v0.3+json"}' >"$destination" ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

case "${ACTION:-archive}" in
    archive)
        verify_release_archive "${ARCHIVE_FILE:?}" "${ARTIFACT_URL:?}" "${ARTIFACT_NAME:?}"
        ;;
    checksum_only)
        verify_checksum "${ARCHIVE_FILE:?}" "${ARCHIVE_SHA256:?}"
        ;;
    sigstore_only)
        verify_sigstore_bundle "${ARCHIVE_FILE:?}" "${ARTIFACT_URL:?}"
        ;;
    *)
        echo "unknown verification action: ${ACTION}" >&2
        exit 2
        ;;
esac
HARNESS
chmod +x "$verification_harness"

archive_name="mcp-agent-mail-x86_64-unknown-linux-gnu.tar.xz"
archive_file="$tmp/$archive_name"
printf '%s\n' 'installer verification fixture' >"$archive_file"
if command -v sha256sum >/dev/null 2>&1; then
    archive_sha256=$(sha256sum "$archive_file" | awk '{print $1}')
else
    archive_sha256=$(shasum -a 256 "$archive_file" | awk '{print $1}')
fi
artifact_url="https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/download/v0.3.30/$archive_name"

run_verification_case() {
    local name="$1"
    shift
    local case_tmp="$tmp/$name"
    mkdir -p "$case_tmp"
    EXTRACT="$extract" CASE_TMP="$case_tmp" ARCHIVE_FILE="$archive_file" \
        ARCHIVE_SHA256="$archive_sha256" ARTIFACT_NAME="$archive_name" \
        ARTIFACT_URL="$artifact_url" COSIGN_LOG="$tmp/$name.cosign.log" \
        CHECKSUM_OVERRIDE="${CHECKSUM_OVERRIDE:-}" WITNESS_MODE="${WITNESS_MODE:-valid}" \
        REQUESTED_VERSION="${REQUESTED_VERSION:-v0.3.30}" \
        COSIGN_VERSION_MODE="${COSIGN_VERSION_MODE:-normal}" \
        COSIGN_VERSION_OUTPUT="${COSIGN_VERSION_OUTPUT:-GitVersion: v3.1.3}" \
        COSIGN_CERTIFICATE_IDENTITY="${COSIGN_CERTIFICATE_IDENTITY:-https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v0.3.30}" \
        COSIGN_VERIFY_RC="${COSIGN_VERIFY_RC:-0}" \
        SIGSTORE_ROOT_FILE="${SIGSTORE_ROOT_FILE:-}" \
        SIGSTORE_REKOR_PUBLIC_KEY="${SIGSTORE_REKOR_PUBLIC_KEY:-}" \
        SIGSTORE_CT_LOG_PUBLIC_KEY_FILE="${SIGSTORE_CT_LOG_PUBLIC_KEY_FILE:-}" \
        PATH="$tmp/bin:$PATH" "$@" "$verification_harness" \
        >"$tmp/$name.out" 2>&1
}

if WITNESS_MODE=missing_checksum run_verification_case verify_missing_checksum bash; then
    echo "FAIL: missing checksum witness must abort archive verification" >&2
    exit 1
fi
if [ -s "$tmp/verify_missing_checksum.cosign.log" ]; then
    echo "FAIL: signature verification ran after checksum witness failure" >&2
    exit 1
fi
if ! grep -q 'No SHA256 checksum witness is available' "$tmp/verify_missing_checksum.out"; then
    echo "FAIL: missing checksum failure was not actionable" >&2
    cat "$tmp/verify_missing_checksum.out" >&2
    exit 1
fi

if CHECKSUM_OVERRIDE='not-a-sha256-digest' WITNESS_MODE=valid \
    run_verification_case verify_invalid_checksum bash; then
    echo "FAIL: malformed checksum witness must abort archive verification" >&2
    exit 1
fi
if [ -s "$tmp/verify_invalid_checksum.cosign.log" ]; then
    echo "FAIL: signature verification ran after malformed checksum failure" >&2
    exit 1
fi
if ! grep -q 'Invalid SHA256 checksum witness' "$tmp/verify_invalid_checksum.out"; then
    echo "FAIL: malformed checksum witness failure was not actionable" >&2
    cat "$tmp/verify_invalid_checksum.out" >&2
    exit 1
fi

mkdir -p "$tmp/no-tools" "$tmp/verify_no_sha"
if EXTRACT="$extract" CASE_TMP="$tmp/verify_no_sha" ARCHIVE_FILE="$archive_file" \
    ARCHIVE_SHA256="$archive_sha256" ARTIFACT_NAME="$archive_name" \
    ARTIFACT_URL="$artifact_url" ACTION=checksum_only PATH="$tmp/no-tools" \
    /bin/bash "$verification_harness" >"$tmp/verify_no_sha.out" 2>&1; then
    echo "FAIL: missing SHA256 implementation must abort verification" >&2
    exit 1
fi
if ! grep -q 'No SHA256 implementation found' "$tmp/verify_no_sha.out"; then
    echo "FAIL: missing SHA256 implementation failure was not actionable" >&2
    exit 1
fi

for bundle_mode in missing_bundle empty_bundle; do
    if CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE="$bundle_mode" \
        run_verification_case "verify_$bundle_mode" bash; then
        echo "FAIL: $bundle_mode must abort archive verification" >&2
        exit 1
    fi
done

mkdir -p "$tmp/verify_no_cosign"
if EXTRACT="$extract" CASE_TMP="$tmp/verify_no_cosign" ARCHIVE_FILE="$archive_file" \
    ARCHIVE_SHA256="$archive_sha256" ARTIFACT_NAME="$archive_name" \
    ARTIFACT_URL="$artifact_url" ACTION=sigstore_only PATH="$tmp/no-tools" \
    /bin/bash "$verification_harness" >"$tmp/verify_no_cosign.out" 2>&1; then
    echo "FAIL: missing cosign must abort signature verification" >&2
    exit 1
fi
if ! grep -q 'cosign is required' "$tmp/verify_no_cosign.out"; then
    echo "FAIL: missing cosign failure was not actionable" >&2
    exit 1
fi

if CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE=valid COSIGN_VERSION_MODE=hang \
    run_verification_case verify_hanging_cosign bash; then
    echo "FAIL: a hanging cosign version probe must abort signature verification" >&2
    exit 1
fi
if ! grep -q 'bounded probe' "$tmp/verify_hanging_cosign.out"; then
    echo "FAIL: hanging cosign rejection was not actionable" >&2
    cat "$tmp/verify_hanging_cosign.out" >&2
    exit 1
fi
if [ -s "$tmp/verify_hanging_cosign.cosign.log" ]; then
    echo "FAIL: verify-blob ran after the cosign version probe timed out" >&2
    exit 1
fi

for unsafe_version_case in \
    'v3_1_2|GitVersion: v3.1.2' \
    'v2_6_5|GitVersion: v2.6.5' \
    'v4_0_0|GitVersion: v4.0.0' \
    'prerelease|GitVersion: v3.1.3-rc.1' \
    'multiple|GitVersion: v3.1.3
GitVersion: v3.2.0' \
    'malformed|cosign version 3.1.3'; do
    unsafe_name="${unsafe_version_case%%|*}"
    unsafe_output="${unsafe_version_case#*|}"
    if CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE=valid \
        COSIGN_VERSION_OUTPUT="$unsafe_output" \
        run_verification_case "verify_unsafe_cosign_$unsafe_name" bash; then
        echo "FAIL: unsafe or ambiguous cosign version was accepted: $unsafe_name" >&2
        exit 1
    fi
    if ! grep -Eq 'Unsafe or unsupported cosign version|Could not parse exactly one stable GitVersion' \
        "$tmp/verify_unsafe_cosign_$unsafe_name.out"; then
        echo "FAIL: cosign rejection was not actionable: $unsafe_name" >&2
        cat "$tmp/verify_unsafe_cosign_$unsafe_name.out" >&2
        exit 1
    fi
done

for safe_version in 'GitVersion: v3.1.3' 'GitVersion: v3.99.0'; do
    safe_name="${safe_version##*v}"
    safe_name="${safe_name//./_}"
    CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE=valid \
        COSIGN_VERSION_OUTPUT="$safe_version" \
        run_verification_case "verify_safe_cosign_$safe_name" bash
done

# The shim exits 43 if any custom trust setting reaches it. Success therefore
# proves the installer clears all three overrides for the verifier subprocess.
CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE=valid \
    SIGSTORE_ROOT_FILE="$tmp/attacker-root.json" \
    SIGSTORE_REKOR_PUBLIC_KEY="$tmp/attacker-rekor.pub" \
    SIGSTORE_CT_LOG_PUBLIC_KEY_FILE="$tmp/attacker-ctfe.pub" \
    run_verification_case verify_trust_isolation bash

for failure_mode in malformed_bundle invalid_signature; do
    witness_mode=valid
    [ "$failure_mode" = "malformed_bundle" ] && witness_mode=malformed_bundle
    if CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE="$witness_mode" COSIGN_VERIFY_RC=41 \
        run_verification_case "verify_$failure_mode" bash; then
        echo "FAIL: $failure_mode must abort archive verification" >&2
        exit 1
    fi
    if ! grep -q 'Sigstore verification failed' "$tmp/verify_$failure_mode.out"; then
        echo "FAIL: $failure_mode did not surface the Sigstore verification failure" >&2
        exit 1
    fi
done

: >"$tmp/verify_success.cosign.log"
CHECKSUM_OVERRIDE='' WITNESS_MODE=valid COSIGN_VERIFY_RC=0 run_verification_case verify_success bash
expected_cosign_log="$tmp/verify_success.cosign.expected"
printf '%s\n' \
    'verify-blob' \
    '--new-bundle-format' \
    '--bundle' \
    "$tmp/verify_success/release.sigstore.json" \
    '--certificate-identity' \
    'https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v0.3.30' \
    '--certificate-oidc-issuer' \
    'https://token.actions.githubusercontent.com' \
    "$archive_file" >"$expected_cosign_log"
if ! cmp -s "$expected_cosign_log" "$tmp/verify_success.cosign.log"; then
    echo "FAIL: cosign was not invoked with the exact release identity/issuer contract" >&2
    diff -u "$expected_cosign_log" "$tmp/verify_success.cosign.log" >&2 || true
    exit 1
fi

step "scenario I: release tags normalize narrowly and another tag cannot authenticate"
contract_output=$(EXTRACT="$extract" REQUESTED_VERSION='9.9.9-rc.1' bash -c '
    set -euo pipefail
    source "$EXTRACT"
    VERSION="$REQUESTED_VERSION"
    establish_release_contract
    printf "%s\n%s\n%s\n" "$VERSION" "$EXPECTED_RELEASE_VERSION" "$COSIGN_IDENTITY"
')
expected_contract_output=$(printf '%s\n' \
    'v9.9.9-rc.1' \
    '9.9.9-rc.1' \
    'https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v9.9.9-rc.1')
if [ "$contract_output" != "$expected_contract_output" ]; then
    echo "FAIL: Unix release contract did not canonicalize the exact requested tag" >&2
    printf 'Expected:\n%s\nObserved:\n%s\n' "$expected_contract_output" "$contract_output" >&2
    exit 1
fi
for invalid_version in 'v9.9.9+build' 'release-v9.9.9' 'v9.9.9/../../other'; do
    if EXTRACT="$extract" REQUESTED_VERSION="$invalid_version" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        VERSION="$REQUESTED_VERSION"
        establish_release_contract
    '; then
        echo "FAIL: invalid release version was accepted: $invalid_version" >&2
        exit 1
    fi
done

if CHECKSUM_OVERRIDE="$archive_sha256" WITNESS_MODE=valid COSIGN_VERIFY_RC=0 \
    COSIGN_CERTIFICATE_IDENTITY='https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v0.3.29' \
    run_verification_case verify_wrong_tag bash; then
    echo "FAIL: a valid older-tag certificate must not authenticate v0.3.30" >&2
    exit 1
fi
if ! grep -q 'Sigstore verification failed' "$tmp/verify_wrong_tag.out"; then
    echo "FAIL: wrong-tag replay did not surface an actionable Sigstore failure" >&2
    cat "$tmp/verify_wrong_tag.out" >&2
    exit 1
fi

no_verify_line=$(grep -nF 'if [ "$NO_VERIFY" -eq 1 ]; then' "$INSTALL_SH" | tail -1 | cut -d: -f1)
verify_call_line=$(grep -nFx '  elif ! verify_release_archive "$TMP/$TAR" "$URL" "$TAR"; then' "$INSTALL_SH" | cut -d: -f1)
members_line=$(grep -nF 'verify_archive_members_exact "$TMP/$TAR"' "$INSTALL_SH" | cut -d: -f1)
extract_line=$(grep -nF 'extract_release_archive "$TMP/$TAR" "$EXTRACT_DIR"' "$INSTALL_SH" | cut -d: -f1)
verify_gate_end_line=$(awk -v first="$verify_call_line" -v last="$members_line" \
    'NR > first && NR < last && $0 ~ /^[[:space:]]*fi[[:space:]]*$/ { line = NR } END { print line }' "$INSTALL_SH")
verify_gate_fi_count=$(awk -v first="$verify_call_line" -v last="$members_line" \
    'NR > first && NR < last && $0 ~ /^[[:space:]]*fi[[:space:]]*$/ { count++ } END { print count + 0 }' "$INSTALL_SH")
if ! grep -Fxq 'NO_VERIFY=0' "$INSTALL_SH" || \
    ! grep -Fq -- '--no-verify) NO_VERIFY=1; shift;;' "$INSTALL_SH" || \
    ! grep -Fxq '  elif ! verify_release_archive "$TMP/$TAR" "$URL" "$TAR"; then' "$INSTALL_SH"; then
    echo "FAIL: Unix archive verification must default on and require an explicit --no-verify escape" >&2
    exit 1
fi
if [ -z "$no_verify_line" ] || [ -z "$verify_call_line" ] || [ -z "$verify_gate_end_line" ] || \
    [ "$verify_gate_fi_count" -ne 1 ] || [ -z "$members_line" ] || [ -z "$extract_line" ] || \
    [ "$no_verify_line" -ge "$verify_call_line" ] || \
    [ "$verify_call_line" -ge "$verify_gate_end_line" ] || [ "$verify_gate_end_line" -ge "$members_line" ] || \
    [ "$members_line" -ge "$extract_line" ]; then
    echo "FAIL: Unix cryptographic and member gates must be explicit and precede extraction" >&2
    exit 1
fi

step "scenario J: archive inventory and staged versions are exact before replacement"
member_root="$tmp/archive-member-fixtures"
mkdir -p "$member_root/exact" "$member_root/extra" "$member_root/nested/bundle" \
    "$member_root/missing" "$member_root/symlink"

make_version_fixture() {
    local path="$1"
    local output="$2"
    printf '#!/usr/bin/env bash\nprintf "%%s\\n" %q\n' "$output" >"$path"
    chmod +x "$path"
}

make_version_fixture "$member_root/exact/am" 'am 9.9.9'
make_version_fixture "$member_root/exact/mcp-agent-mail" 'mcp-agent-mail 9.9.9'
cp "$member_root/exact/am" "$member_root/extra/am"
cp "$member_root/exact/mcp-agent-mail" "$member_root/extra/mcp-agent-mail"
printf '%s\n' unexpected >"$member_root/extra/README.txt"
cp "$member_root/exact/am" "$member_root/nested/bundle/am"
cp "$member_root/exact/mcp-agent-mail" "$member_root/nested/bundle/mcp-agent-mail"
cp "$member_root/exact/am" "$member_root/missing/am"
cp "$member_root/exact/am" "$member_root/symlink/am"
ln -s "$member_root/exact/mcp-agent-mail" "$member_root/symlink/mcp-agent-mail"

tar -cf "$member_root/exact.tar" -C "$member_root/exact" am mcp-agent-mail
tar -cf "$member_root/extra.tar" -C "$member_root/extra" am mcp-agent-mail README.txt
tar -cf "$member_root/nested.tar" -C "$member_root/nested" bundle/am bundle/mcp-agent-mail
tar -cf "$member_root/missing.tar" -C "$member_root/missing" am
tar -cf "$member_root/symlink.tar" -C "$member_root/symlink" am mcp-agent-mail
printf '%s\n' documentation >"$member_root/exact/README.md"
printf '%s\n' license >"$member_root/exact/LICENSE"
tar -cf "$member_root/documented.tar" -C "$member_root/exact" am mcp-agent-mail README.md LICENSE
tar -cf "$member_root/readme-only.tar" -C "$member_root/exact" am mcp-agent-mail README.md
tar -cf "$member_root/duplicate-doc.tar" -C "$member_root/exact" am mcp-agent-mail README.md README.md
tar -cf "$member_root/duplicate-binary.tar" -C "$member_root/exact" am mcp-agent-mail am
ln -s "$member_root/exact/README.md" "$member_root/symlink/README.md"
tar -cf "$member_root/symlink-doc.tar" -C "$member_root/exact" am mcp-agent-mail -C "$member_root/symlink" README.md

run_member_case() {
    local archive="$1"
    EXTRACT="$extract" CASE_TMP="$member_root" ARCHIVE_FILE="$archive" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        TMP="$CASE_TMP"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        verify_archive_members_exact "$ARCHIVE_FILE"
    '
}

run_member_case "$member_root/exact.tar"
run_member_case "$member_root/documented.tar"
run_member_case "$member_root/readme-only.tar"
for bad_archive in extra nested missing symlink duplicate-doc duplicate-binary symlink-doc; do
    if run_member_case "$member_root/$bad_archive.tar"; then
        echo "FAIL: $bad_archive archive inventory must be rejected" >&2
        exit 1
    fi
done

version_root="$tmp/version-fixtures"
mkdir -p "$version_root/good" "$version_root/wrong-cli" "$version_root/wrong-server" \
    "$version_root/extra-lines" "$version_root/nul-byte"
make_version_fixture "$version_root/good/am" 'am 9.9.9'
make_version_fixture "$version_root/good/mcp-agent-mail" 'mcp-agent-mail 9.9.9'
make_version_fixture "$version_root/wrong-cli/am" 'am 9.9.8'
make_version_fixture "$version_root/wrong-cli/mcp-agent-mail" 'mcp-agent-mail 9.9.9'
make_version_fixture "$version_root/wrong-server/am" 'am 9.9.9'
make_version_fixture "$version_root/wrong-server/mcp-agent-mail" 'mcp-agent-mail 9.9.8'
printf '#!/usr/bin/env bash\nprintf "am 9.9.9\\n\\n"\n' >"$version_root/extra-lines/am"
chmod +x "$version_root/extra-lines/am"
make_version_fixture "$version_root/extra-lines/mcp-agent-mail" 'mcp-agent-mail 9.9.9'
printf '#!/usr/bin/env bash\nprintf "am 9.9.9\\0"\n' >"$version_root/nul-byte/am"
chmod +x "$version_root/nul-byte/am"
make_version_fixture "$version_root/nul-byte/mcp-agent-mail" 'mcp-agent-mail 9.9.9'

run_version_case() {
    local fixture_dir="$1"
    EXTRACT="$extract" CASE_TMP="$version_root" FIXTURE_DIR="$fixture_dir" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        TMP="$CASE_TMP"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        VERSION=v9.9.9
        EXPECTED_RELEASE_VERSION=9.9.9
        verify_release_binaries_exact "$FIXTURE_DIR/mcp-agent-mail" "$FIXTURE_DIR/am" "Staged"
    '
}

run_version_case "$version_root/good"
for bad_versions in wrong-cli wrong-server extra-lines nul-byte; do
    if run_version_case "$version_root/$bad_versions"; then
        echo "FAIL: $bad_versions fixture must be rejected before replacement" >&2
        exit 1
    fi
done

step "scenario J2: real Minisign binds every supported signed comment to the exact requested release"
minisign_root="$tmp/minisign-fixtures"
published_manifest_dir="$REPO_ROOT/crates/mcp-agent-mail-cli/tests/fixtures/release_signing/v0.3.32"
minisign_artifact_name='mcp-agent-mail-x86_64-unknown-linux-gnu.tar.gz'
mkdir -p "$minisign_root/old" "$minisign_root/cases"
make_version_fixture "$minisign_root/old/am" 'am 9.9.8'
make_version_fixture "$minisign_root/old/mcp-agent-mail" 'mcp-agent-mail 9.9.8'

# This control uses the maintainer key extracted from the installer and the
# untouched published fixture. A replay rejection must not pass just because
# the fixture or its cryptographic signature is invalid.
pinned_minisign_key=$(EXTRACT="$extract" bash -c 'source "$EXTRACT"; printf "%s" "$MINISIGN_PUBLIC_KEY"')
"$minisign_bin" -Vm "$published_manifest_dir/SHA256SUMS" \
    -x "$published_manifest_dir/SHA256SUMS.minisig" -P "$pinned_minisign_key" \
    >"$minisign_root/published-signature.out" 2>&1
"$minisign_bin" -G -W -p "$minisign_root/test.pub" -s "$minisign_root/test.key" \
    >"$minisign_root/key-generation.out" 2>&1
fixture_minisign_key=$(sed -n '2p' "$minisign_root/test.pub")

for fixture_version in 9.9.9 9.9.9-rc.1; do
    payload_dir="$minisign_root/payload-$fixture_version"
    mkdir -p "$payload_dir"
    make_version_fixture "$payload_dir/am" "am $fixture_version"
    make_version_fixture "$payload_dir/mcp-agent-mail" "mcp-agent-mail $fixture_version"
    tar -czf "$payload_dir/$minisign_artifact_name" -C "$payload_dir" am mcp-agent-mail
done
stable_minisign_archive="$minisign_root/payload-9.9.9/$minisign_artifact_name"
prerelease_minisign_archive="$minisign_root/payload-9.9.9-rc.1/$minisign_artifact_name"

sign_minisign_fixture() {
    local fixture_name="$1" archive="$2" trusted_comment="$3"
    local fixture_dir="$minisign_root/$fixture_name" digest
    mkdir -p "$fixture_dir"
    digest=$(EXTRACT="$extract" ARCHIVE_FILE="$archive" bash -c '
        source "$EXTRACT"
        file_sha256_hex "$ARCHIVE_FILE"
    ')
    printf '%s  %s\n' "$digest" "$minisign_artifact_name" >"$fixture_dir/SHA256SUMS"
    "$minisign_bin" -Sm "$fixture_dir/SHA256SUMS" -s "$minisign_root/test.key" \
        -t "$trusted_comment" >"$fixture_dir/signing.out" 2>&1
}

minisign_harness="$minisign_root/verify-and-install.sh"
cat >"$minisign_harness" <<'MINISIGN_HARNESS'
#!/usr/bin/env bash
set -euo pipefail
source "${EXTRACT:?}"
TMP="${CASE_TMP:?}/downloads"
BIN_CLI=am
BIN_SERVER=mcp-agent-mail
CHECKSUM=""
CHECKSUM_URL=""
SIGSTORE_BUNDLE_URL=""
VERSION="${REQUESTED_VERSION:?}"
establish_release_contract
if [ -n "${FIXTURE_PUBLIC_KEY:-}" ]; then
    MINISIGN_PUBLIC_KEY="$FIXTURE_PUBLIC_KEY"
fi

# Only transport is replaced. The production Minisign verifier, checksum,
# member/version gates, and durable pair replacement all execute unchanged.
download_to_file() {
    case "$3" in
        sha256sums-download) cp "$MANIFEST_DIR/SHA256SUMS" "$2" ;;
        minisig-download) cp "$MANIFEST_DIR/SHA256SUMS.minisig" "$2" ;;
        *) echo "Unexpected download: $1 ($3)" >&2; return 1 ;;
    esac
}
verbose() {
    case "$1" in
        verify_checksum:start*) printf '%s\n' checksum >>"$STAGE_LOG" ;;
    esac
}

verify_release_archive "$ARCHIVE_FILE" \
    "https://example.invalid/releases/download/$VERSION/$ARTIFACT_NAME" "$ARTIFACT_NAME"
verify_archive_members_exact "$ARCHIVE_FILE"
printf '%s\n' extraction >>"$STAGE_LOG"
mkdir -p "$CASE_TMP/staged"
extract_release_archive "$ARCHIVE_FILE" "$CASE_TMP/staged"
verify_release_binaries_exact "$CASE_TMP/staged/$BIN_SERVER" "$CASE_TMP/staged/$BIN_CLI" Staged
printf '%s\n' replacement >>"$STAGE_LOG"
install_binary_pair_transactional \
    "$CASE_TMP/staged/$BIN_SERVER" "$CASE_TMP/staged/$BIN_CLI" "$CASE_TMP/installed"
MINISIGN_HARNESS

run_minisign_case() {
    local requested_version="$2" manifest_dir="$3" archive="$4"
    local public_key="${5:-}" case_dir="$minisign_root/cases/$1"
    mkdir -p "$case_dir/downloads" "$case_dir/installed"
    cp "$minisign_root/old/am" "$case_dir/installed/am"
    cp "$minisign_root/old/mcp-agent-mail" "$case_dir/installed/mcp-agent-mail"
    : >"$case_dir/stages"
    EXTRACT="$extract" CASE_TMP="$case_dir" REQUESTED_VERSION="$requested_version" \
        MANIFEST_DIR="$manifest_dir" ARCHIVE_FILE="$archive" \
        ARTIFACT_NAME="$minisign_artifact_name" FIXTURE_PUBLIC_KEY="$public_key" \
        STAGE_LOG="$case_dir/stages" bash "$minisign_harness" >"$case_dir/output" 2>&1
}

assert_minisign_rejected_before_checksum() {
    local case_name="$1" expected_error="$2" case_dir="$minisign_root/cases/$1"
    if ! grep -Fq "$expected_error" "$case_dir/output" || [ -s "$case_dir/stages" ] || \
        ! cmp -s "$minisign_root/old/am" "$case_dir/installed/am" || \
        ! cmp -s "$minisign_root/old/mcp-agent-mail" "$case_dir/installed/mcp-agent-mail"; then
        echo "FAIL: $case_name must reject before checksum, extraction, or replacement and preserve both installed binaries" >&2
        cat "$case_dir/output" "$case_dir/stages" >&2
        exit 1
    fi
}

# The old release payload is deliberately absent: the authenticated identity
# must reject the genuine replay before even consulting archive bytes.
if run_minisign_case published-replay v0.3.33 "$published_manifest_dir" \
    "$minisign_root/replayed-archive-not-downloaded.tar.gz"; then
    echo "FAIL: genuine v0.3.32 signature authenticated a request for v0.3.33" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum published-replay 'does not identify the requested release'

fixture_commit='0123456789abcdef0123456789abcdef01234567'
sign_minisign_fixture exact-manifest "$stable_minisign_archive" 'mcp_agent_mail_rust v9.9.9 SHA256SUMS'
sign_minisign_fixture exact-commit "$stable_minisign_archive" "mcp_agent_mail_rust v9.9.9 $fixture_commit"
sign_minisign_fixture exact-source "$stable_minisign_archive" "mcp_agent_mail_rust v9.9.9 source $fixture_commit SHA256SUMS"
sign_minisign_fixture exact-prerelease "$prerelease_minisign_archive" 'mcp_agent_mail_rust v9.9.9-rc.1 SHA256SUMS'
expected_minisign_stages=$(printf '%s\n' checksum extraction replacement)
for valid_comment in exact-manifest exact-commit exact-source exact-prerelease; do
    fixture_version=9.9.9
    if [ "$valid_comment" = exact-prerelease ]; then fixture_version=9.9.9-rc.1; fi
    payload_dir="$minisign_root/payload-$fixture_version"
    if ! run_minisign_case "$valid_comment" "$fixture_version" "$minisign_root/$valid_comment" \
        "$payload_dir/$minisign_artifact_name" "$fixture_minisign_key"; then
        echo "FAIL: valid $valid_comment did not authenticate and install its exact release" >&2
        cat "$minisign_root/cases/$valid_comment/output" >&2
        exit 1
    fi
    if [ "$(cat "$minisign_root/cases/$valid_comment/stages")" != "$expected_minisign_stages" ] || \
        ! cmp -s "$payload_dir/am" "$minisign_root/cases/$valid_comment/installed/am" || \
        ! cmp -s "$payload_dir/mcp-agent-mail" "$minisign_root/cases/$valid_comment/installed/mcp-agent-mail"; then
        echo "FAIL: $valid_comment did not execute checksum, extraction, and replacement in order" >&2
        exit 1
    fi
done

# A valid signature and release identity cannot make duplicate archive
# checksums unambiguous.
archive_digest=$(cut -d' ' -f1 "$minisign_root/exact-manifest/SHA256SUMS")
while IFS='|' read -r checksum_case additional_row; do
    fixture_dir="$minisign_root/$checksum_case"
    mkdir -p "$fixture_dir"
    printf '%s\n' "$archive_digest  $minisign_artifact_name" "$additional_row" \
        >"$fixture_dir/SHA256SUMS"
    "$minisign_bin" -Sm "$fixture_dir/SHA256SUMS" -s "$minisign_root/test.key" \
        -t 'mcp_agent_mail_rust v9.9.9 SHA256SUMS' >"$fixture_dir/signing.out" 2>&1
    if run_minisign_case "$checksum_case" v9.9.9 "$fixture_dir" \
        "$stable_minisign_archive" "$fixture_minisign_key"; then
        echo "FAIL: authenticated $checksum_case reached installation" >&2
        exit 1
    fi
    assert_minisign_rejected_before_checksum "$checksum_case" 'multiple checksums for'
done <<CHECKSUM_CASES
duplicate-digest|$archive_digest  $minisign_artifact_name
duplicate-aliased-conflict|$(printf '%064d' 0) *./$minisign_artifact_name
duplicate-malformed-digest|invalid  ./$minisign_artifact_name
CHECKSUM_CASES

fixture_dir="$minisign_root/unique-binary-relative"
mkdir -p "$fixture_dir"
printf '%s\r\n' "$archive_digest  $minisign_artifact_name.minisig" \
    "$archive_digest *./$minisign_artifact_name" >"$fixture_dir/SHA256SUMS"
"$minisign_bin" -Sm "$fixture_dir/SHA256SUMS" -s "$minisign_root/test.key" \
    -t 'mcp_agent_mail_rust v9.9.9 SHA256SUMS' >"$fixture_dir/signing.out" 2>&1
run_minisign_case unique-binary-relative v9.9.9 "$fixture_dir" \
    "$stable_minisign_archive" "$fixture_minisign_key"
if [ "$(cat "$minisign_root/cases/unique-binary-relative/stages")" != "$expected_minisign_stages" ]; then
    echo "FAIL: a unique signed binary relative entry did not reach installation" >&2
    exit 1
fi

# Every negative below is freshly signed with a real key. The signature is
# valid; only the authenticated release/comment grammar makes it unacceptable.
while IFS='|' read -r invalid_comment trusted_comment; do
    sign_minisign_fixture "$invalid_comment" "$stable_minisign_archive" "$trusted_comment"
    if run_minisign_case "$invalid_comment" v9.9.9 "$minisign_root/$invalid_comment" \
        "$stable_minisign_archive" "$fixture_minisign_key"; then
        echo "FAIL: authenticated $invalid_comment was accepted for v9.9.9" >&2
        exit 1
    fi
    assert_minisign_rejected_before_checksum "$invalid_comment" 'does not identify the requested release'
done <<COMMENT_CASES
wrong-tag|mcp_agent_mail_rust v9.9.8 SHA256SUMS
tag-prefix|mcp_agent_mail_rust v9.9.90 SHA256SUMS
unexpected-prerelease|mcp_agent_mail_rust v9.9.9-rc.1 SHA256SUMS
extra-manifest-field|mcp_agent_mail_rust v9.9.9 SHA256SUMS extra
short-commit|mcp_agent_mail_rust v9.9.9 ${fixture_commit%?}
long-commit|mcp_agent_mail_rust v9.9.9 ${fixture_commit}8
extra-commit-field|mcp_agent_mail_rust v9.9.9 $fixture_commit extra
short-source-commit|mcp_agent_mail_rust v9.9.9 source ${fixture_commit%?} SHA256SUMS
long-source-commit|mcp_agent_mail_rust v9.9.9 source ${fixture_commit}8 SHA256SUMS
extra-source-field|mcp_agent_mail_rust v9.9.9 source $fixture_commit SHA256SUMS extra
COMMENT_CASES

if run_minisign_case prerelease-replay v9.9.9-rc.2 "$minisign_root/exact-prerelease" \
    "$prerelease_minisign_archive" "$fixture_minisign_key"; then
    echo "FAIL: signed rc.1 authenticated a request for rc.2" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum prerelease-replay 'does not identify the requested release'

mkdir -p "$minisign_root/tampered-comment"
cp "$published_manifest_dir/SHA256SUMS" "$minisign_root/tampered-comment/SHA256SUMS"
sed '3s/v0\.3\.32/v0.3.33/' "$published_manifest_dir/SHA256SUMS.minisig" \
    >"$minisign_root/tampered-comment/SHA256SUMS.minisig"
if run_minisign_case tampered-comment v0.3.33 "$minisign_root/tampered-comment" \
    "$minisign_root/replayed-archive-not-downloaded.tar.gz"; then
    echo "FAIL: rewriting the signed comment bypassed cryptographic verification" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum tampered-comment 'Minisign verification FAILED'

mkdir -p "$minisign_root/missing-minisig"
cp "$minisign_root/exact-manifest/SHA256SUMS" "$minisign_root/missing-minisig/SHA256SUMS"
if run_minisign_case missing-minisig v9.9.9 "$minisign_root/missing-minisig" \
    "$stable_minisign_archive" "$fixture_minisign_key"; then
    echo "FAIL: missing SHA256SUMS.minisig was accepted" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum missing-minisig 'Release manifest signature not found'

mkdir -p "$minisign_root/empty-minisig"
cp "$minisign_root/exact-manifest/SHA256SUMS" "$minisign_root/empty-minisig/SHA256SUMS"
: >"$minisign_root/empty-minisig/SHA256SUMS.minisig"
if run_minisign_case empty-minisig v9.9.9 "$minisign_root/empty-minisig" \
    "$stable_minisign_archive" "$fixture_minisign_key"; then
    echo "FAIL: empty SHA256SUMS.minisig was accepted" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum empty-minisig 'Release manifest signature not found'

mkdir -p "$minisign_root/tampered-manifest"
printf '0000000000000000000000000000000000000000000000000000000000000000  %s\n' \
    "$minisign_artifact_name" >"$minisign_root/tampered-manifest/SHA256SUMS"
cp "$minisign_root/exact-manifest/SHA256SUMS.minisig" \
    "$minisign_root/tampered-manifest/SHA256SUMS.minisig"
if run_minisign_case tampered-manifest v9.9.9 "$minisign_root/tampered-manifest" \
    "$stable_minisign_archive" "$fixture_minisign_key"; then
    echo "FAIL: tampered SHA256SUMS body bypassed cryptographic verification" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum tampered-manifest 'Minisign verification FAILED'

if run_minisign_case untrusted-signer v9.9.9 "$minisign_root/exact-manifest" \
    "$stable_minisign_archive"; then
    echo "FAIL: signature from an untrusted minisign key was accepted by the pinned release key" >&2
    exit 1
fi
assert_minisign_rejected_before_checksum untrusted-signer 'Minisign verification FAILED'

run_transaction_authority_cases() {
    local authority_root="$tmp/transaction-authority-fixtures"
    local scenario="" operation="" mode="" case_dir="" failed=0
    mkdir -p "$authority_root/source"
    make_version_fixture "$authority_root/source/am" 'am 9.9.9'
    make_version_fixture "$authority_root/source/mcp-agent-mail" 'mcp-agent-mail 9.9.9'

    for scenario in prepare:unchanged publish:unchanged move:unchanged write:unchanged \
        prepare:replaced publish:replaced move:replaced write:replaced prepare-copy:replaced; do
        operation="${scenario%:*}"
        mode="${scenario#*:}"
        case_dir="$authority_root/${operation}-${mode}"
        mkdir "$case_dir"
        if EXTRACT="$extract" SOURCE_DIR="$authority_root/source" CASE_DIR="$case_dir" \
            OPERATION="$operation" AUTHORITY_MODE="$mode" bash -c '
            set -euo pipefail
            source "$EXTRACT"
            BIN_CLI=am
            BIN_SERVER=mcp-agent-mail
            DEST="$CASE_DIR/destination"
            mkdir "$DEST"
            printf "%s\n" preserved-destination >"$DEST/sentinel"
            case "$OPERATION" in
                publish)
                    mkdir -m 700 "$DEST/journal"
                    cp "$SOURCE_DIR/mcp-agent-mail" "$DEST/journal/new-server"
                    chmod 600 "$DEST/journal/new-server"
                    ;;
                move) printf "%s\n" preserved-source >"$DEST/move-source" ;;
            esac

            acquire_installer_lock "$DEST" destination
            trap "release_installer_lock destination || true" EXIT
            # A real second acquisition must conflict with the retained lock.
            if bash -c '\''source "$1"; acquire_installer_lock "$2" destination'\'' \
                -- "$EXTRACT" "$DEST" 7<&- 8<&- >"$CASE_DIR/contender.log" 2>&1; then
                echo "FAIL: test owner did not hold an exclusive destination lock" >&2
                exit 1
            fi

            record_tree() {
                local root="$1" entry=""
                find "$root" -print | LC_ALL=C sort | while IFS= read -r entry; do
                    if [ -d "$entry" ]; then
                        printf "directory %s %s\n" "${entry#"$root"}" "$(installer_path_mode "$entry")"
                    elif [ -f "$entry" ] && [ ! -L "$entry" ]; then
                        printf "file %s %s %s\n" "${entry#"$root"}" \
                            "$(installer_path_mode "$entry")" "$(file_sha256_hex "$entry")"
                    else
                        echo "FAIL: unexpected authority fixture entry: $entry" >&2
                        return 1
                    fi
                done
            }

            replace_destination() {
                command mv "$DEST" "$CASE_DIR/held-destination" || return 1
                command mkdir "$DEST" || return 1
                printf "%s\n" preserved-destination >"$DEST/sentinel"
                case "$OPERATION" in
                    publish)
                        command mkdir -m 700 "$DEST/journal" || return 1
                        command cp "$SOURCE_DIR/mcp-agent-mail" "$DEST/journal/new-server" || return 1
                        command chmod 600 "$DEST/journal/new-server" || return 1
                        ;;
                    move) printf "%s\n" preserved-source >"$DEST/move-source" ;;
                    prepare-copy)
                        # The first copy holds an already-open output in the
                        # original inode. Its sibling must not enter this new
                        # destination when that first copy finishes.
                        command mkdir -m 700 "$preparing" || return 1
                        printf "%s\n" replacement-server >"$preparing/new-server"
                        command chmod 600 "$preparing/new-server" || return 1
                        ;;
                esac
                record_tree "$DEST" >"$CASE_DIR/replacement.before" || return 1
                record_tree "$CASE_DIR/held-destination" >"$CASE_DIR/held.before"
            }

            if [ "$OPERATION" = prepare-copy ]; then
                cat() {
                    command cat "$@" || return $?
                    if [ "${1:-}" = "$SOURCE_DIR/mcp-agent-mail" ]; then
                        replace_destination
                    fi
                }
            elif [ "$AUTHORITY_MODE" = replaced ]; then
                replace_destination
            fi

            rc=0
            case "$OPERATION" in
                prepare|prepare-copy)
                    prepare_binary_pair_transaction \
                        "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$DEST" || rc=$?
                    ;;
                publish)
                    expected_hash=$(file_sha256_hex "$SOURCE_DIR/mcp-agent-mail")
                    publish_binary_transaction_new "$DEST/journal" "$DEST" \
                        server mcp-agent-mail "$expected_hash" || rc=$?
                    ;;
                move)
                    move_installer_entry_no_replace "$DEST/move-source" \
                        "$DEST/move-target" "authority test move" || rc=$?
                    ;;
                write)
                    printf "%s\n" receipt-payload \
                        | write_binary_transaction_file_exclusive "$DEST/receipt" 600 || rc=$?
                    ;;
            esac

            if [ "$AUTHORITY_MODE" = replaced ]; then
                [ -f "$CASE_DIR/replacement.before" ] || {
                    echo "FAIL: destination replacement did not actually run" >&2
                    exit 1
                }
                [ "$(installer_lock_fd_identity 8)" = "$DESTINATION_LOCK_IDENTITY" ]
                record_tree "$DEST" >"$CASE_DIR/replacement.after"
                record_tree "$CASE_DIR/held-destination" >"$CASE_DIR/held.after"
                if [ "$rc" -eq 0 ] || \
                    ! cmp -s "$CASE_DIR/replacement.before" "$CASE_DIR/replacement.after" || \
                    ! cmp -s "$CASE_DIR/held.before" "$CASE_DIR/held.after"; then
                    echo "FAIL: $OPERATION accepted lost authority or changed preserved files (rc=$rc)" >&2
                    diff -u "$CASE_DIR/replacement.before" "$CASE_DIR/replacement.after" || true
                    diff -u "$CASE_DIR/held.before" "$CASE_DIR/held.after" || true
                    exit 1
                fi
            else
                [ "$rc" -eq 0 ]
                verify_installer_lock_authorities
                [ "$(command cat "$DEST/sentinel")" = preserved-destination ]
                case "$OPERATION" in
                    prepare)
                        journal=$(binary_transaction_active_path "$DEST")
                        cmp -s "$SOURCE_DIR/mcp-agent-mail" "$journal/new-server"
                        cmp -s "$SOURCE_DIR/am" "$journal/new-cli"
                        [ -f "$journal/phase.00-prepared" ]
                        ;;
                    publish)
                        cmp -s "$SOURCE_DIR/mcp-agent-mail" "$DEST/mcp-agent-mail"
                        [ "$(installer_path_mode "$DEST/mcp-agent-mail")" = 755 ]
                        [ ! -e "$DEST/journal/new-server" ]
                        ;;
                    move)
                        [ "$(command cat "$DEST/move-target")" = preserved-source ]
                        [ ! -e "$DEST/move-source" ]
                        ;;
                    write)
                        [ "$(command cat "$DEST/receipt")" = receipt-payload ]
                        [ "$(installer_path_mode "$DEST/receipt")" = 600 ]
                        ;;
                esac
            fi
        ' >"$case_dir/result.log" 2>&1; then
            step "transaction authority $scenario: passed"
        else
            step "transaction authority $scenario: FAILED"
            cat "$case_dir/result.log" >&2
            failed=1
        fi
    done
    return "$failed"
}

step "scenario J3: real held destination authority fences every binary mutation"
run_transaction_authority_cases

step "scenario K: Unix pair journal converges old-old or new-new across every durable phase"
transaction_root="$tmp/transaction-fixtures"
mkdir -p "$transaction_root/old" "$transaction_root/new" \
    "$transaction_root/wrong" "$transaction_root/cases"
make_version_fixture "$transaction_root/old/am" 'am 9.9.8'
make_version_fixture "$transaction_root/old/mcp-agent-mail" 'mcp-agent-mail 9.9.8'
make_version_fixture "$transaction_root/new/am" 'am 9.9.9'
make_version_fixture "$transaction_root/new/mcp-agent-mail" 'mcp-agent-mail 9.9.9'
make_version_fixture "$transaction_root/wrong/am" 'am 9.9.9'
make_version_fixture "$transaction_root/wrong/mcp-agent-mail" 'mcp-agent-mail 9.9.8'

run_transaction_interrupt() {
    local source_dir="$1"
    local install_dir="$2"
    local phase="$3"
    EXTRACT="$extract" SOURCE_DIR="$source_dir" INSTALL_DIR="$install_dir" \
        INTERRUPT_PHASE="$phase" bash -c '
            set -uo pipefail
            source "$EXTRACT"
            BIN_CLI=am
            BIN_SERVER=mcp-agent-mail
            VERSION=v9.9.9
            EXPECTED_RELEASE_VERSION=9.9.9
            set +e
            install_binary_pair_transactional \
                "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" \
                "$INSTALL_DIR" "$INTERRUPT_PHASE"
            rc=$?
            [ "$rc" -eq 97 ]
        '
}

run_transaction_recovery() {
    local install_dir="$1"
    local phase="${2:-}"
    EXTRACT="$extract" INSTALL_DIR="$install_dir" RECOVERY_PHASE="$phase" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        recover_binary_pair_transaction "$INSTALL_DIR" "$RECOVERY_PHASE"
    '
}

assert_old_pair() {
    local install_dir="$1"
    cmp -s "$transaction_root/old/am" "$install_dir/am" && \
        cmp -s "$transaction_root/old/mcp-agent-mail" "$install_dir/mcp-agent-mail"
}

assert_new_pair() {
    local install_dir="$1"
    cmp -s "$transaction_root/new/am" "$install_dir/am" && \
        cmp -s "$transaction_root/new/mcp-agent-mail" "$install_dir/mcp-agent-mail"
}

rewrite_active_transaction_as_schema1() {
    local install_dir="$1"
    local trailing_without_newline="${2:-}"
    local journal="$install_dir/.mcp-agent-mail-install-transaction.active"
    local metadata_retained="$install_dir/metadata.schema2.retained"
    local witness_retained="$install_dir/metadata.sha256.schema2.retained"
    local marker="" phase="" marker_retained="" metadata_hash=""

    mv "$journal/metadata" "$metadata_retained"
    mv "$journal/metadata.sha256" "$witness_retained"
    {
        printf 'schema=1\n'
        sed -n '2,8p' "$metadata_retained"
    } >"$journal/metadata"
    if [ -n "$trailing_without_newline" ]; then
        printf '%s' "$trailing_without_newline" >>"$journal/metadata"
    fi
    chmod 600 "$journal/metadata"
    metadata_hash=$(EXTRACT="$extract" SOURCE_PATH="$journal/metadata" bash -c '
        source "$EXTRACT"
        file_sha256_hex "$SOURCE_PATH"
    ')
    printf '%s\n' "$metadata_hash" >"$journal/metadata.sha256"
    chmod 600 "$journal/metadata.sha256"

    for marker in "$journal"/phase.*; do
        phase="${marker##*/phase.}"
        marker_retained="$install_dir/phase.${phase}.schema2.retained"
        mv "$marker" "$marker_retained"
        printf 'phase=%s\nmetadata_sha256=%s\n' "$phase" "$metadata_hash" >"$marker"
        chmod 600 "$marker"
    done
}

transaction_interruptions=(
    prepared
    preserve-server preserve-server-moved
    preserve-cli preserve-cli-moved
    publish-server publish-server-moved
    publish-cli publish-cli-moved
    commit-ready
)

for install_kind in upgrade fresh; do
    for phase in "${transaction_interruptions[@]}"; do
        install_dir="$transaction_root/cases/${install_kind}-${phase}"
        mkdir -p "$install_dir"
        if [ "$install_kind" = "upgrade" ]; then
            cp "$transaction_root/old/am" "$install_dir/am"
            cp "$transaction_root/old/mcp-agent-mail" "$install_dir/mcp-agent-mail"
        fi
        run_transaction_interrupt "$transaction_root/new" "$install_dir" "$phase"
        active_journal="$install_dir/.mcp-agent-mail-install-transaction.active"
        if [ ! -d "$active_journal" ] || [ -L "$active_journal" ]; then
            echo "FAIL: $install_kind/$phase did not retain a real active journal" >&2
            exit 1
        fi
        run_transaction_recovery "$install_dir"
        if [ -e "$active_journal" ] || [ -L "$active_journal" ]; then
            echo "FAIL: $install_kind/$phase recovery did not archive the active journal" >&2
            exit 1
        fi
        if [ "$phase" = "commit-ready" ]; then
            if ! assert_new_pair "$install_dir"; then
                echo "FAIL: $install_kind/$phase did not converge to new-new" >&2
                exit 1
            fi
            expected_outcome=committed
        else
            if [ "$install_kind" = "upgrade" ]; then
                if ! assert_old_pair "$install_dir"; then
                    echo "FAIL: $install_kind/$phase did not converge to old-old" >&2
                    exit 1
                fi
            elif [ -e "$install_dir/am" ] || [ -L "$install_dir/am" ] || \
                 [ -e "$install_dir/mcp-agent-mail" ] || [ -L "$install_dir/mcp-agent-mail" ]; then
                echo "FAIL: fresh/$phase rollback did not restore absent-absent" >&2
                exit 1
            fi
            expected_outcome=rolled-back
        fi
        history_count=$(find "$install_dir" -maxdepth 1 \
            -name ".mcp-agent-mail-install-transaction.${expected_outcome}.*" | wc -l | tr -d '[:space:]')
        if [ "$history_count" -ne 1 ]; then
            echo "FAIL: $install_kind/$phase did not retain exactly one $expected_outcome journal" >&2
            exit 1
        fi
        # Recovery is idempotent once the authority has moved to history.
        run_transaction_recovery "$install_dir"
    done
done

# The public pre-receipt installer can leave a schema-1 authority during a
# crash. A later schema-2 installer must recover that exact journal rather
# than strand the prior or committed pair. The superseded fixture bytes stay
# outside the active authority for inspection; nothing is deleted.
for phase in prepared commit-ready; do
    schema1_dir="$transaction_root/cases/schema1-${phase}"
    mkdir -p "$schema1_dir"
    cp "$transaction_root/old/am" "$schema1_dir/am"
    cp "$transaction_root/old/mcp-agent-mail" "$schema1_dir/mcp-agent-mail"
    run_transaction_interrupt "$transaction_root/new" "$schema1_dir" "$phase"
    rewrite_active_transaction_as_schema1 "$schema1_dir"
    run_transaction_recovery "$schema1_dir"
    if [ "$phase" = "commit-ready" ]; then
        assert_new_pair "$schema1_dir" || {
            echo "FAIL: schema-1 commit-ready recovery did not converge to new-new" >&2
            exit 1
        }
    else
        assert_old_pair "$schema1_dir" || {
            echo "FAIL: schema-1 prepared recovery did not converge to old-old" >&2
            exit 1
        }
    fi
done

schema1_extra_dir="$transaction_root/cases/schema1-extra-field"
mkdir -p "$schema1_extra_dir"
cp "$transaction_root/old/am" "$schema1_extra_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$schema1_extra_dir/mcp-agent-mail"
run_transaction_interrupt "$transaction_root/new" "$schema1_extra_dir" prepared
rewrite_active_transaction_as_schema1 "$schema1_extra_dir" 'source_receipt_sha256=absent'
if run_transaction_recovery "$schema1_extra_dir"; then
    echo "FAIL: schema-1 recovery accepted a trailing field without a newline" >&2
    exit 1
fi
if [ ! -d "$schema1_extra_dir/.mcp-agent-mail-install-transaction.active" ]; then
    echo "FAIL: malformed schema-1 recovery did not retain the active authority" >&2
    exit 1
fi

normal_dir="$transaction_root/cases/normal"
mkdir -p "$normal_dir"
cp "$transaction_root/old/am" "$normal_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$normal_dir/mcp-agent-mail"
EXTRACT="$extract" SOURCE_DIR="$transaction_root/new" INSTALL_DIR="$normal_dir" bash -c '
    set -euo pipefail
    source "$EXTRACT"
    BIN_CLI=am
    BIN_SERVER=mcp-agent-mail
    VERSION=v9.9.9
    EXPECTED_RELEASE_VERSION=9.9.9
    install_binary_pair_transactional "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$INSTALL_DIR"
'
assert_new_pair "$normal_dir" || { echo "FAIL: normal transaction did not commit new-new" >&2; exit 1; }
if find "$normal_dir" -maxdepth 2 -name 'source-receipt*' | grep -q .; then
    echo "FAIL: release-archive transaction unexpectedly claimed source provenance" >&2
    exit 1
fi

source_lock_root="$transaction_root/cases/source-lock"
mkdir -p "$source_lock_root/valid"
cp "$REPO_ROOT/Cargo.lock" "$source_lock_root/valid/Cargo.lock"
source_lock_hash=$(EXTRACT="$extract" SOURCE_ROOT="$source_lock_root/valid" bash -c '
    set -euo pipefail
    source "$EXTRACT"
    source_dependency_lock_sha256 "$SOURCE_ROOT"
')
if command -v sha256sum >/dev/null 2>&1; then
    expected_lock_hash=$(sha256sum "$REPO_ROOT/Cargo.lock" | awk '{print $1}')
else
    expected_lock_hash=$(shasum -a 256 "$REPO_ROOT/Cargo.lock" | awk '{print $1}')
fi
[ "$source_lock_hash" = "$expected_lock_hash" ] || {
    echo "FAIL: source dependency digest does not bind the actual Cargo.lock bytes" >&2
    exit 1
}
for invalid_lock in missing empty symlink; do
    mkdir -p "$source_lock_root/$invalid_lock"
    case "$invalid_lock" in
        empty) : >"$source_lock_root/$invalid_lock/Cargo.lock" ;;
        symlink) ln -s "$REPO_ROOT/Cargo.lock" "$source_lock_root/$invalid_lock/Cargo.lock" ;;
    esac
    if EXTRACT="$extract" SOURCE_ROOT="$source_lock_root/$invalid_lock" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        source_dependency_lock_sha256 "$SOURCE_ROOT"
    '; then
        echo "FAIL: source dependency digest accepted a $invalid_lock lockfile" >&2
        exit 1
    fi
done

source_paths_root="$transaction_root/cases/source-paths space-ü"
for parser in python perl; do
    parser_dir="$source_paths_root/parser-$parser"
    mkdir -p "$parser_dir"
    case "$parser" in
        python) ln -s "$(type -P python3)" "$parser_dir/python3" ;;
        perl) ln -s "$(type -P perl)" "$parser_dir/perl" ;;
    esac
done
for shape in internal external symlink; do
    source_root="$source_paths_root/$shape"
    dependency_root="$source_root/dependency"
    dependency_path=dependency
    if [ "$shape" != internal ]; then
        dependency_root="$source_root-sibling"
        dependency_path="../$shape-sibling"
    fi
    mkdir -p "$source_root/src" "$dependency_root/src"
    if [ "$shape" = symlink ]; then
        ln -s "$dependency_root" "$source_root/dependency"
        dependency_path=dependency
    fi
    printf '[package]\nname = "source_path_fixture"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\nexclude = ["dependency"]\n[dependencies]\nsource_path_dep = { path = "%s" }\n' \
        "$dependency_path" >"$source_root/Cargo.toml"
    printf '[package]\nname = "source_path_dep"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n' \
        >"$dependency_root/Cargo.toml"
    printf 'pub fn fixture() {}\n' >"$source_root/src/lib.rs"
    printf 'pub fn dependency() {}\n' >"$dependency_root/src/lib.rs"
    cargo generate-lockfile --offline --manifest-path "$source_root/Cargo.toml"
    cargo metadata --locked --offline --format-version 1 \
        --manifest-path "$source_root/Cargo.toml" >"$source_root/metadata.json"
    for parser in python perl; do
        accepted=0
        if PATH="$source_paths_root/parser-$parser" EXTRACT="$extract" \
            SOURCE_ROOT="$source_root" METADATA="$source_root/metadata.json" "$BASH" -c '
                set -euo pipefail
                source "$EXTRACT"
                validate_source_dependency_paths "$SOURCE_ROOT" "$METADATA"
            '; then accepted=1; fi
        if { [ "$shape" = internal ] && [ "$accepted" -ne 1 ]; } || \
            { [ "$shape" != internal ] && [ "$accepted" -ne 0 ]; }; then
            echo "FAIL: $parser dependency verification returned $accepted for $shape real Cargo graph" >&2
            exit 1
        fi
    done
done
for malformed in missing-packages empty-packages; do
    case "$malformed" in
        missing-packages) printf '{}\n' >"$source_paths_root/$malformed.json" ;;
        empty-packages) printf '{"packages":[]}\n' >"$source_paths_root/$malformed.json" ;;
    esac
    for parser in python perl; do
        if PATH="$source_paths_root/parser-$parser" EXTRACT="$extract" \
            SOURCE_ROOT="$source_paths_root/internal" METADATA="$source_paths_root/$malformed.json" "$BASH" -c '
                set -euo pipefail
                source "$EXTRACT"
                validate_source_dependency_paths "$SOURCE_ROOT" "$METADATA"
            '; then
            echo "FAIL: $parser accepted $malformed dependency metadata" >&2
            exit 1
        fi
    done
done

source_receipt_dir="$transaction_root/cases/source-receipt"
source_receipt_archive_path_file="$transaction_root/cases/source-receipt-archive-path"
mkdir -p "$source_receipt_dir"
cp "$transaction_root/old/am" "$source_receipt_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$source_receipt_dir/mcp-agent-mail"
EXTRACT="$extract" SOURCE_DIR="$transaction_root/new" INSTALL_DIR="$source_receipt_dir" \
    SOURCE_LOCK_HASH="$source_lock_hash" ARCHIVE_PATH_FILE="$source_receipt_archive_path_file" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        VERSION=v9.9.9
        EXPECTED_RELEASE_VERSION=9.9.9
        SOURCE_INSTALL_RECEIPT_ENABLED=1
        SOURCE_INSTALL_RELEASE_TAG=v9.9.9
        SOURCE_INSTALL_COMMIT=1111111111111111111111111111111111111111
        SOURCE_INSTALL_CARGO_LOCK_SHA256="$SOURCE_LOCK_HASH"
        install_binary_pair_transactional "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$INSTALL_DIR"
        validate_binary_transaction_source_receipt "$BINARY_TRANSACTION_LAST_ARCHIVE_PATH"
        printf "%s\n" "$BINARY_TRANSACTION_LAST_ARCHIVE_PATH" >"$ARCHIVE_PATH_FILE"
    '
assert_new_pair "$source_receipt_dir" || {
    echo "FAIL: source receipt transaction did not commit new-new" >&2
    exit 1
}
source_receipt_archive=$(cat "$source_receipt_archive_path_file")
case "$source_receipt_archive" in
    "$source_receipt_dir"/.mcp-agent-mail-install-transaction.committed.*) ;;
    *) echo "FAIL: source receipt did not resolve to committed transaction history" >&2; exit 1 ;;
esac
source_server_hash=$(EXTRACT="$extract" SOURCE_PATH="$transaction_root/new/mcp-agent-mail" bash -c '
    source "$EXTRACT"
    file_sha256_hex "$SOURCE_PATH"
')
source_cli_hash=$(EXTRACT="$extract" SOURCE_PATH="$transaction_root/new/am" bash -c '
    source "$EXTRACT"
    file_sha256_hex "$SOURCE_PATH"
')
source_receipt_expected="$transaction_root/cases/source-receipt.expected"
printf '%s\n' \
    'schema=2' \
    'install_method=exact-tag-source' \
    'release_tag=v9.9.9' \
    'source_commit=1111111111111111111111111111111111111111' \
    "cargo_lock_sha256=$source_lock_hash" \
    "server_sha256=$source_server_hash" \
    "cli_sha256=$source_cli_hash" >"$source_receipt_expected"
if ! cmp -s "$source_receipt_expected" "$source_receipt_archive/source-receipt"; then
    echo "FAIL: committed source receipt did not bind the exact tag, source, lockfile, and pair hashes" >&2
    exit 1
fi

for malformed_receipt in invalid-lock obsolete-schema; do
    malformed_dir="$transaction_root/cases/source-receipt-$malformed_receipt"
    mkdir -p "$malformed_dir"
    case "$malformed_receipt" in
        invalid-lock)
            sed 's/^cargo_lock_sha256=.*/cargo_lock_sha256=invalid/' \
                "$source_receipt_archive/source-receipt" >"$malformed_dir/source-receipt" ;;
        obsolete-schema)
            sed 's/^schema=2$/schema=1/' \
                "$source_receipt_archive/source-receipt" >"$malformed_dir/source-receipt" ;;
    esac
    malformed_hash=$(EXTRACT="$extract" SOURCE_PATH="$malformed_dir/source-receipt" bash -c '
        source "$EXTRACT"
        file_sha256_hex "$SOURCE_PATH"
    ')
    printf '%s\n' "$malformed_hash" >"$malformed_dir/source-receipt.sha256"
    chmod 600 "$malformed_dir/source-receipt" "$malformed_dir/source-receipt.sha256"
    if EXTRACT="$extract" RECEIPT_DIR="$malformed_dir" RECEIPT_HASH="$malformed_hash" \
        SERVER_HASH="$source_server_hash" CLI_HASH="$source_cli_hash" bash -c '
            set -euo pipefail
            source "$EXTRACT"
            TXN_SOURCE_RECEIPT_HASH="$RECEIPT_HASH"
            TXN_NEW_SERVER_HASH="$SERVER_HASH"
            TXN_NEW_CLI_HASH="$CLI_HASH"
            validate_binary_transaction_source_receipt "$RECEIPT_DIR"
        '; then
        echo "FAIL: source receipt accepted $malformed_receipt with a valid hash witness" >&2
        exit 1
    fi
done

source_receipt_extra_dir="$transaction_root/cases/source-receipt-extra-field"
mkdir -p "$source_receipt_extra_dir"
cp "$source_receipt_archive/source-receipt" "$source_receipt_extra_dir/source-receipt"
printf 'trailing-data' >>"$source_receipt_extra_dir/source-receipt"
source_receipt_extra_hash=$(
    EXTRACT="$extract" SOURCE_PATH="$source_receipt_extra_dir/source-receipt" bash -c '
        source "$EXTRACT"
        file_sha256_hex "$SOURCE_PATH"
    '
)
printf '%s\n' "$source_receipt_extra_hash" >"$source_receipt_extra_dir/source-receipt.sha256"
chmod 600 "$source_receipt_extra_dir/source-receipt" \
    "$source_receipt_extra_dir/source-receipt.sha256"
if EXTRACT="$extract" RECEIPT_DIR="$source_receipt_extra_dir" \
    RECEIPT_HASH="$source_receipt_extra_hash" SERVER_HASH="$source_server_hash" \
    CLI_HASH="$source_cli_hash" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        TXN_SOURCE_RECEIPT_HASH="$RECEIPT_HASH"
        TXN_NEW_SERVER_HASH="$SERVER_HASH"
        TXN_NEW_CLI_HASH="$CLI_HASH"
        validate_binary_transaction_source_receipt "$RECEIPT_DIR"
    '; then
    echo "FAIL: source receipt validation accepted a trailing field without a newline" >&2
    exit 1
fi

source_receipt_corrupt_dir="$transaction_root/cases/source-receipt-corrupt"
mkdir -p "$source_receipt_corrupt_dir"
cp "$transaction_root/old/am" "$source_receipt_corrupt_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$source_receipt_corrupt_dir/mcp-agent-mail"
if EXTRACT="$extract" SOURCE_DIR="$transaction_root/new" INSTALL_DIR="$source_receipt_corrupt_dir" \
    SOURCE_LOCK_HASH="$source_lock_hash" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        VERSION=v9.9.9
        EXPECTED_RELEASE_VERSION=9.9.9
        SOURCE_INSTALL_RECEIPT_ENABLED=1
        SOURCE_INSTALL_RELEASE_TAG=v9.9.9
        SOURCE_INSTALL_COMMIT=1111111111111111111111111111111111111111
        SOURCE_INSTALL_CARGO_LOCK_SHA256="$SOURCE_LOCK_HASH"
        install_binary_pair_transactional \
            "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$INSTALL_DIR" prepared
    '; then
    echo "FAIL: source receipt interruption fixture unexpectedly committed" >&2
    exit 1
fi
printf 'tampered\n' >>"$source_receipt_corrupt_dir/.mcp-agent-mail-install-transaction.active/source-receipt"
source_receipt_corrupt_hash=$(
    EXTRACT="$extract" \
        SOURCE_PATH="$source_receipt_corrupt_dir/.mcp-agent-mail-install-transaction.active/source-receipt" \
        bash -c '
            source "$EXTRACT"
            file_sha256_hex "$SOURCE_PATH"
        '
)
printf '%s\n' "$source_receipt_corrupt_hash" \
    >"$source_receipt_corrupt_dir/.mcp-agent-mail-install-transaction.active/source-receipt.sha256"
if run_transaction_recovery "$source_receipt_corrupt_dir"; then
    echo "FAIL: recovery accepted a rehashed source receipt that no longer matched transaction metadata" >&2
    exit 1
fi
if [ ! -d "$source_receipt_corrupt_dir/.mcp-agent-mail-install-transaction.active" ]; then
    echo "FAIL: ambiguous source receipt recovery did not retain the active authority" >&2
    exit 1
fi

source_receipt_missing_dir="$transaction_root/cases/source-receipt-missing"
mkdir -p "$source_receipt_missing_dir"
cp "$transaction_root/old/am" "$source_receipt_missing_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$source_receipt_missing_dir/mcp-agent-mail"
if EXTRACT="$extract" SOURCE_DIR="$transaction_root/new" INSTALL_DIR="$source_receipt_missing_dir" \
    SOURCE_LOCK_HASH="$source_lock_hash" bash -c '
        set -euo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        VERSION=v9.9.9
        EXPECTED_RELEASE_VERSION=9.9.9
        SOURCE_INSTALL_RECEIPT_ENABLED=1
        SOURCE_INSTALL_RELEASE_TAG=v9.9.9
        SOURCE_INSTALL_COMMIT=1111111111111111111111111111111111111111
        SOURCE_INSTALL_CARGO_LOCK_SHA256="$SOURCE_LOCK_HASH"
        install_binary_pair_transactional \
            "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$INSTALL_DIR" prepared
    '; then
    echo "FAIL: missing source receipt interruption fixture unexpectedly committed" >&2
    exit 1
fi
mv "$source_receipt_missing_dir/.mcp-agent-mail-install-transaction.active/source-receipt" \
    "$source_receipt_missing_dir/source-receipt.retained"
mv "$source_receipt_missing_dir/.mcp-agent-mail-install-transaction.active/source-receipt.sha256" \
    "$source_receipt_missing_dir/source-receipt.sha256.retained"
if run_transaction_recovery "$source_receipt_missing_dir"; then
    echo "FAIL: recovery accepted missing source receipt files despite the metadata binding" >&2
    exit 1
fi
if [ ! -d "$source_receipt_missing_dir/.mcp-agent-mail-install-transaction.active" ]; then
    echo "FAIL: missing source receipt recovery did not retain the active authority" >&2
    exit 1
fi

# Exercise the production TERM and EXIT traps after a real persisted mutation
# window. The signal path must preserve its conventional 128+signal exit code,
# recover while the installer lock would still be held, and leave exactly one
# retained rollback history journal.
signal_dir="$transaction_root/cases/signal-term"
signal_log="$transaction_root/cases/signal-term.log"
mkdir -p "$signal_dir"
cp "$transaction_root/old/am" "$signal_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$signal_dir/mcp-agent-mail"
signal_rc=0
EXTRACT="$extract" SOURCE_DIR="$transaction_root/new" INSTALL_DIR="$signal_dir" \
    bash -c '
        set -uo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        VERSION=v9.9.9
        EXPECTED_RELEASE_VERSION=9.9.9
        TMP=""
        LOCKED=0
        dump_verbose_tail() { :; }
        trap cleanup EXIT
        trap "handle_binary_transaction_signal TERM 143" TERM
        set +e
        install_binary_pair_transactional \
            "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" \
            "$INSTALL_DIR" publish-server-moved
        rc=$?
        set -e
        [ "$rc" -eq 97 ]
        [ -d "$(binary_transaction_active_path "$INSTALL_DIR")" ]
        kill -TERM "$$"
        exit 99
    ' >"$signal_log" 2>&1 || signal_rc=$?
if [ "$signal_rc" -ne 143 ]; then
    echo "FAIL: TERM transaction subprocess exited $signal_rc instead of 143" >&2
    cat "$signal_log" >&2
    exit 1
fi
assert_old_pair "$signal_dir" || {
    echo "FAIL: TERM recovery did not converge the mutated pair to old-old" >&2
    exit 1
}
if [ -e "$signal_dir/.mcp-agent-mail-install-transaction.active" ] || \
   [ -L "$signal_dir/.mcp-agent-mail-install-transaction.active" ]; then
    echo "FAIL: TERM recovery retained active authority after successful rollback" >&2
    exit 1
fi
signal_history_count=$(find "$signal_dir" -maxdepth 1 \
    -name '.mcp-agent-mail-install-transaction.rolled-back.*' | wc -l | tr -d '[:space:]')
if [ "$signal_history_count" -ne 1 ]; then
    echo "FAIL: TERM recovery did not retain exactly one rollback history journal" >&2
    exit 1
fi
if grep -Fq 'Exit-time binary transaction recovery failed closed' "$signal_log"; then
    echo "FAIL: EXIT trap retried recovery after TERM signal handling" >&2
    exit 1
fi

# A corrupt authority makes the real signal-time recovery fail. This is the
# causal guard test: the TERM handler reports the failure once, preserves exit
# 143 and active evidence, and the EXIT trap must not make a second attempt.
signal_corrupt_dir="$transaction_root/cases/signal-term-corrupt"
signal_corrupt_log="$transaction_root/cases/signal-term-corrupt.log"
mkdir -p "$signal_corrupt_dir"
cp "$transaction_root/old/am" "$signal_corrupt_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$signal_corrupt_dir/mcp-agent-mail"
run_transaction_interrupt "$transaction_root/new" "$signal_corrupt_dir" prepared
printf 'tampered\n' >>"$signal_corrupt_dir/.mcp-agent-mail-install-transaction.active/metadata"
signal_corrupt_rc=0
EXTRACT="$extract" INSTALL_DIR="$signal_corrupt_dir" bash -c '
    set -uo pipefail
    source "$EXTRACT"
    BIN_CLI=am
    BIN_SERVER=mcp-agent-mail
    TMP=""
    LOCKED=0
    BINARY_TRANSACTION_ACTIVE_INSTALL_DIR="$INSTALL_DIR"
    dump_verbose_tail() { :; }
    trap cleanup EXIT
    trap "handle_binary_transaction_signal TERM 143" TERM
    kill -TERM "$$"
    exit 99
' >"$signal_corrupt_log" 2>&1 || signal_corrupt_rc=$?
if [ "$signal_corrupt_rc" -ne 143 ]; then
    echo "FAIL: corrupt TERM subprocess exited $signal_corrupt_rc instead of 143" >&2
    cat "$signal_corrupt_log" >&2
    exit 1
fi
signal_mismatch_count=$(grep -cF 'Binary transaction metadata hash witness does not match' \
    "$signal_corrupt_log" || true)
if [ "$signal_mismatch_count" -ne 1 ] || \
   ! grep -Fq 'Recovery after TERM failed closed; the active journal was retained.' \
       "$signal_corrupt_log" || \
   grep -Fq 'Exit-time binary transaction recovery failed closed' "$signal_corrupt_log"; then
    echo "FAIL: corrupt TERM recovery was retried or reported ambiguously" >&2
    cat "$signal_corrupt_log" >&2
    exit 1
fi
assert_old_pair "$signal_corrupt_dir" || {
    echo "FAIL: corrupt TERM recovery modified the old pair" >&2
    exit 1
}
[ -d "$signal_corrupt_dir/.mcp-agent-mail-install-transaction.active" ] || {
    echo "FAIL: corrupt TERM recovery did not retain active evidence" >&2
    exit 1
}

wrong_dir="$transaction_root/cases/wrong-version"
mkdir -p "$wrong_dir"
cp "$transaction_root/new/am" "$wrong_dir/am"
cp "$transaction_root/new/mcp-agent-mail" "$wrong_dir/mcp-agent-mail"
if EXTRACT="$extract" SOURCE_DIR="$transaction_root/wrong" INSTALL_DIR="$wrong_dir" bash -c '
    set -euo pipefail
    source "$EXTRACT"
    BIN_CLI=am
    BIN_SERVER=mcp-agent-mail
    VERSION=v9.9.9
    EXPECTED_RELEASE_VERSION=9.9.9
    install_binary_pair_transactional "$SOURCE_DIR/mcp-agent-mail" "$SOURCE_DIR/am" "$INSTALL_DIR"
'; then
    echo "FAIL: installed version mismatch must abort the pair transaction" >&2
    exit 1
fi
assert_new_pair "$wrong_dir" || { echo "FAIL: version failure did not restore the prior pair" >&2; exit 1; }

for marker_fault in partial publish-boundary; do
    marker_dir="$transaction_root/cases/marker-${marker_fault}"
    mkdir -p "$marker_dir"
    cp "$transaction_root/old/am" "$marker_dir/am"
    cp "$transaction_root/old/mcp-agent-mail" "$marker_dir/mcp-agent-mail"
    run_transaction_interrupt "$transaction_root/new" "$marker_dir" prepared
    marker_mode=1
    expected_rc=97
    if [ "$marker_fault" = "publish-boundary" ]; then marker_mode=2; expected_rc=98; fi
    EXTRACT="$extract" INSTALL_DIR="$marker_dir" MARKER_MODE="$marker_mode" EXPECTED_RC="$expected_rc" bash -c '
        set -uo pipefail
        source "$EXTRACT"
        BIN_CLI=am
        BIN_SERVER=mcp-agent-mail
        journal=$(binary_transaction_active_path "$INSTALL_DIR")
        read_binary_transaction_metadata "$journal" || exit 1
        set +e
        persist_binary_transaction_phase "$journal" 10-preserve-server "$MARKER_MODE"
        rc=$?
        [ "$rc" -eq "$EXPECTED_RC" ]
    '
    if [ -e "$marker_dir/.mcp-agent-mail-install-transaction.active/phase.10-preserve-server" ]; then
        echo "FAIL: $marker_fault marker became authoritative before atomic publication" >&2
        exit 1
    fi
    run_transaction_recovery "$marker_dir"
    assert_old_pair "$marker_dir" || { echo "FAIL: $marker_fault marker recovery changed old-old" >&2; exit 1; }
done

rollback_dir="$transaction_root/cases/rollback-interrupt"
mkdir -p "$rollback_dir"
cp "$transaction_root/old/am" "$rollback_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$rollback_dir/mcp-agent-mail"
run_transaction_interrupt "$transaction_root/new" "$rollback_dir" publish-server-moved
if run_transaction_recovery "$rollback_dir" rollback-ready; then
    echo "FAIL: rollback phase injection must interrupt recovery" >&2
    exit 1
fi
run_transaction_recovery "$rollback_dir"
assert_old_pair "$rollback_dir" || { echo "FAIL: interrupted rollback did not resume to old-old" >&2; exit 1; }
run_transaction_recovery "$rollback_dir"

corrupt_dir="$transaction_root/cases/corrupt-journal"
mkdir -p "$corrupt_dir"
cp "$transaction_root/old/am" "$corrupt_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$corrupt_dir/mcp-agent-mail"
run_transaction_interrupt "$transaction_root/new" "$corrupt_dir" prepared
printf 'tampered\n' >>"$corrupt_dir/.mcp-agent-mail-install-transaction.active/metadata"
if run_transaction_recovery "$corrupt_dir"; then
    echo "FAIL: corrupted journal metadata must fail closed" >&2
    exit 1
fi
assert_old_pair "$corrupt_dir" || { echo "FAIL: corrupted journal recovery modified old binaries" >&2; exit 1; }
[ -d "$corrupt_dir/.mcp-agent-mail-install-transaction.active" ] || {
    echo "FAIL: corrupted active journal was not retained" >&2; exit 1;
}

unexpected_dir="$transaction_root/cases/unexpected-destination"
mkdir -p "$unexpected_dir"
cp "$transaction_root/old/am" "$unexpected_dir/am"
cp "$transaction_root/old/mcp-agent-mail" "$unexpected_dir/mcp-agent-mail"
run_transaction_interrupt "$transaction_root/new" "$unexpected_dir" publish-server
printf 'user-modified-server' >"$unexpected_dir/mcp-agent-mail"
if run_transaction_recovery "$unexpected_dir"; then
    echo "FAIL: unexpected destination bytes must fail closed" >&2
    exit 1
fi
if [ "$(cat "$unexpected_dir/mcp-agent-mail")" != "user-modified-server" ]; then
    echo "FAIL: recovery clobbered unexpected destination bytes" >&2
    exit 1
fi
[ -d "$unexpected_dir/.mcp-agent-mail-install-transaction.active" ] || {
    echo "FAIL: ambiguous active journal was not retained" >&2; exit 1;
}

staged_version_line=$(grep -nF 'verify_release_binaries_exact "$SERVER_BIN" "$CLI_BIN" "Staged"' "$INSTALL_SH" | cut -d: -f1)
replace_line=$(grep -nF 'install_binary_pair_transactional "$SERVER_BIN" "$CLI_BIN" "$DEST"' "$INSTALL_SH" | cut -d: -f1)
transaction_start_line=$(grep -nF 'install_binary_pair_transactional() {' "$INSTALL_SH" | cut -d: -f1)
transaction_end_line=$(awk -v first="$transaction_start_line" 'NR > first && $0 == "}" { print NR; exit }' "$INSTALL_SH")
installed_version_line=$(grep -nF '! verify_release_binaries_exact "$install_dir/$BIN_SERVER" "$install_dir/$BIN_CLI" "Installed"' "$INSTALL_SH" | cut -d: -f1)
if [ -z "$staged_version_line" ] || [ -z "$replace_line" ] || \
    [ -z "$transaction_start_line" ] || [ -z "$transaction_end_line" ] || \
    [ -z "$installed_version_line" ] || [ "$staged_version_line" -ge "$replace_line" ] || \
    [ "$installed_version_line" -le "$transaction_start_line" ] || \
    [ "$installed_version_line" -ge "$transaction_end_line" ]; then
    echo "FAIL: Unix exact staged/installed version checks do not enclose the pair transaction" >&2
    exit 1
fi
if grep -Fq 'atomic_install "$SERVER_BIN"' "$INSTALL_SH"; then
    echo "FAIL: Unix main flow still performs independent per-binary replacement" >&2
    exit 1
fi

for source_control in \
    'fetch --quiet --depth 1 origin "refs/tags/${release_tag}"' \
    'source_lock_hash=$(source_dependency_lock_sha256 "$TMP/src")' \
    'built_lock_hash=$(source_dependency_lock_sha256 "$TMP/src")' \
    '[ "$built_lock_hash" != "$source_lock_hash" ]' \
    'cargo metadata --locked --format-version 1' \
    'validate_source_dependency_paths "$TMP/src" "$TMP/source-metadata.json"' \
    'CARGO_TARGET_DIR="$source_target_dir"' \
    'cargo build --locked --release -p mcp-agent-mail -p mcp-agent-mail-cli' \
    'The installer will not silently substitute a source build.'; do
    if ! grep -Fq "$source_control" "$INSTALL_SH"; then
        echo "FAIL: exact-tag source-build control missing: $source_control" >&2
        exit 1
    fi
done
if grep -Eq 'checkout_pinned_dependency|release_dependency_pin|frankensearch-rel-0332' "$INSTALL_SH"; then
    echo "FAIL: source installation still provisions unused sibling checkouts" >&2
    exit 1
fi
if grep -Fq 'binary-download:fallback_to_source' "$INSTALL_SH"; then
    echo "FAIL: release archive failure still silently changes into a source build" >&2
    exit 1
fi
if [ "$(grep -cF 'FROM_SOURCE=1' "$INSTALL_SH")" -ne 1 ] || \
    ! grep -Fq -- '--from-source) FROM_SOURCE=1; shift;;' "$INSTALL_SH"; then
    echo "FAIL: source execution can be enabled without the explicit --from-source option" >&2
    exit 1
fi
if grep -Fq 'resolve_version:fallback_default' "$INSTALL_SH" || \
    grep -Fq 'defaulting to $VERSION' "$INSTALL_SH"; then
    echo "FAIL: latest-release resolution still fails open to a hard-coded version" >&2
    exit 1
fi

step "scenario L: PowerShell installer statically enforces the same exact-release contract"
if ! grep -Fq 'COSIGN_IDENTITY="https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/${VERSION}"' "$INSTALL_SH" || \
    ! grep -Fq 'CertificateIdentity = "https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/$normalizedTag"' "$INSTALL_PS1"; then
    echo "FAIL: installers do not derive the certificate identity from the exact normalized tag" >&2
    exit 1
fi
if grep -Fq 'refs/tags/.+$' "$INSTALL_SH" || grep -Fq 'refs/tags/.+$' "$INSTALL_PS1" || \
    grep -Fq -- '--certificate-identity-regexp' "$INSTALL_SH" || \
    grep -Fq -- '--certificate-identity-regexp' "$INSTALL_PS1"; then
    echo "FAIL: broad cross-tag certificate identity matching remains in an installer" >&2
    exit 1
fi
if ! grep -Fq "COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'" "$INSTALL_SH" || \
    ! grep -Fq "\$CosignOidcIssuer = 'https://token.actions.githubusercontent.com'" "$INSTALL_PS1"; then
    echo "FAIL: installers do not share the exact GitHub Actions OIDC issuer" >&2
    exit 1
fi

ps_gate_line=$(grep -nF 'if ($ShouldVerifyArchive) {' "$INSTALL_PS1" | cut -d: -f1)
ps_sigstore_line=$(grep -nF 'Verify-SigstoreBundle -FilePath $zipPath' "$INSTALL_PS1" | cut -d: -f1)
ps_members_line=$(grep -nF 'Assert-ExactArchiveMembers -ArchivePath $zipPath' "$INSTALL_PS1" | cut -d: -f1)
ps_extract_line=$(grep -nF 'Expand-Archive -LiteralPath $zipPath' "$INSTALL_PS1" | cut -d: -f1)
ps_gate_end_line=$(awk -v first="$ps_sigstore_line" -v last="$ps_members_line" \
    'NR > first && NR < last && $0 == "    }" { line = NR } END { print line }' "$INSTALL_PS1")
ps_staged_version_line=$(grep -nF 'Assert-ExactBinaryVersion -BinaryPath $amSource -ExpectedOutput "am $requestedNormalized" -Phase "Staged"' "$INSTALL_PS1" | cut -d: -f1)
ps_replace_line=$(grep -nF '    Install-BinariesAtomically `' "$INSTALL_PS1" | cut -d: -f1)
ps_post_version_line=$(grep -nF 'Verify-Install -InstallDir $VerifiedInstallDir -ExpectedVersion $requestedNormalized' "$INSTALL_PS1" | cut -d: -f1)
ps_callback_line=$(grep -nF '& $PostInstallVerifier $InstallDir' "$INSTALL_PS1" | cut -d: -f1)
ps_commit_line=$(grep -nF 'Write-BinaryTransactionPhase -Journal $journal -Phase "50-commit-ready"' "$INSTALL_PS1" | cut -d: -f1)
ps_archive_line=$(grep -nF 'Archive-BinaryTransaction -Journal $journal -InstallDir $InstallDir -Outcome "committed"' "$INSTALL_PS1" | tail -1 | cut -d: -f1)
if ! grep -Fq '$ShouldVerifyArchive = if ($NoVerify) { $false } else { $true }' "$INSTALL_PS1"; then
    echo "FAIL: PowerShell archive verification must default on and require an explicit -NoVerify escape" >&2
    exit 1
fi
if [ -z "$ps_gate_line" ] || [ -z "$ps_sigstore_line" ] || [ -z "$ps_gate_end_line" ] || \
    [ -z "$ps_members_line" ] || [ -z "$ps_extract_line" ] || \
    [ "$ps_gate_line" -ge "$ps_sigstore_line" ] || [ "$ps_sigstore_line" -ge "$ps_gate_end_line" ] || \
    [ "$ps_gate_end_line" -ge "$ps_members_line" ] || [ "$ps_members_line" -ge "$ps_extract_line" ]; then
    echo "FAIL: PowerShell cryptographic and member gates must precede Expand-Archive" >&2
    exit 1
fi
if [ -z "$ps_staged_version_line" ] || [ -z "$ps_replace_line" ] || \
    [ -z "$ps_post_version_line" ] || [ -z "$ps_callback_line" ] || \
    [ -z "$ps_commit_line" ] || [ -z "$ps_archive_line" ] || \
    [ "$ps_staged_version_line" -ge "$ps_post_version_line" ] || \
    [ "$ps_post_version_line" -ge "$ps_replace_line" ] || \
    [ "$ps_callback_line" -ge "$ps_commit_line" ] || \
    [ "$ps_commit_line" -ge "$ps_archive_line" ]; then
    echo "FAIL: PowerShell post-install verification must precede commit-ready and retained-history archival" >&2
    exit 1
fi
if ! grep -Fq 'AM_E2E_INSTALL_PS1_REQUIRE_PWSH: "1"' "$CI_YML" || \
    ! grep -Fq 'target/debug/am e2e run --keep-tmp --project . install_ps1' "$CI_YML"; then
    echo "FAIL: Windows CI must require a real PowerShell runtime and preserve installer E2E evidence" >&2
    exit 1
fi
for required_text in \
    'Get-Command Get-FileHash -ErrorAction SilentlyContinue' \
    'Get-Command cosign -CommandType Application -ErrorAction SilentlyContinue' \
    '[System.Threading.Tasks.Task]::WaitAll($ioTasks, $remaining)' \
    'Stop-VersionProbeProcessTree -Process $process' \
    'require >=v3.1.3 and <v4.0.0' \
    '"--new-bundle-format"' \
    '"SIGSTORE_ROOT_FILE"' \
    '"SIGSTORE_REKOR_PUBLIC_KEY"' \
    '"SIGSTORE_CT_LOG_PUBLIC_KEY_FILE"' \
    'ConvertFrom-Json -ErrorAction Stop' \
    '"--certificate-identity", $CosignIdentity' \
    "'^v?(?<version>[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z][0-9A-Za-z.-]*)?)$'" \
    '$CosignIdentity = $releaseContract.CertificateIdentity' \
    '$entries.Count -ge 2 -and $entries.Count -le 4' \
    'Sort-Object -Unique -CaseSensitive' \
    '$versions.Count -ne 1' \
    'Assert-ExactBinaryVersion -BinaryPath $serverSource -ExpectedOutput "mcp-agent-mail $requestedNormalized" -Phase "Staged"' \
    'Assert-ExactBinaryVersion -BinaryPath $serverExe -ExpectedOutput "mcp-agent-mail $ExpectedVersion" -Phase "Post-install"' \
    '$installerMutex = Enter-InstallerMutex -InstallDir $Dest' \
    '"Global\mcp-agent-mail-install-$digest"' \
    '[McpAgentMailInstallerNativeMethods]::MoveFileExW($Source, $Destination, [uint32]0x8)' \
    'MOVEFILE_REPLACE_EXISTING is' \
    'Recover-BinaryPairTransaction -InstallDir $Dest' \
    '-Phase "50-commit-ready"' \
    '-PostInstallVerifier $postInstallVerifier' \
    'Installed binary bytes differ from the verified staged pair.' \
    'Archive-member and exact-version checks remain mandatory.' \
    'UNSAFE: archive checksum and signature verification skipped (-NoVerify)' \
    'malicious bytes can run arbitrary code.'; do
    if ! grep -Fq -- "$required_text" "$INSTALL_PS1"; then
        echo "FAIL: PowerShell fail-closed control missing: $required_text" >&2
        exit 1
    fi
done

unix_pair_block=$(sed -n '/^install_binary_pair_transactional() {/,/^}/p' "$INSTALL_SH")
if grep -Eq '(^|[[:space:]])rm([[:space:]]|$)' <<<"$unix_pair_block"; then
    echo "FAIL: Unix binary pair path still deletes transaction evidence" >&2
    exit 1
fi
ps_pair_start=$(grep -nF 'function Install-BinariesAtomically {' "$INSTALL_PS1" | cut -d: -f1)
ps_pair_end=$(awk -v first="$ps_pair_start" 'NR > first && $0 == "}" { print NR; exit }' "$INSTALL_PS1")
if [ -z "$ps_pair_start" ] || [ -z "$ps_pair_end" ] || \
   sed -n "${ps_pair_start},${ps_pair_end}p" "$INSTALL_PS1" | grep -Fq 'Remove-Item'; then
    echo "FAIL: PowerShell binary pair path still deletes transaction evidence" >&2
    exit 1
fi

# GH#394: detect_platform selects aarch64-apple-darwin on Apple Silicon even when
# invoked inside a Rosetta 2 shell (uname -m == x86_64, hw.optional.arm64 == 1),
# while keeping x86_64-apple-darwin on Intel Macs (hw.optional.arm64 == 0).
step "GH#394 Rosetta Apple Silicon vs Intel macOS platform detection"
(
    # shellcheck disable=SC1090
    source "$extract"
    FROM_SOURCE=0
    ARTIFACT_URL=""
    uname() {
        case "${1:-}" in
            -s) echo "Darwin" ;;
            -m) echo "x86_64" ;;
            *) command uname "$@" ;;
        esac
    }
    sysctl() {
        if [ "${1:-}" = "-n" ] && [ "${2:-}" = "hw.optional.arm64" ]; then
            echo "1"
            return 0
        fi
        return 1
    }
    detect_platform
    [ "$ARCH" = "aarch64" ] || { echo "FAIL: Rosetta Apple Silicon expected ARCH=aarch64, got $ARCH" >&2; exit 1; }
    [ "$TARGET" = "aarch64-apple-darwin" ] || { echo "FAIL: Rosetta Apple Silicon expected TARGET=aarch64-apple-darwin, got $TARGET" >&2; exit 1; }

    sysctl() {
        if [ "${1:-}" = "-n" ] && [ "${2:-}" = "hw.optional.arm64" ]; then
            echo "0"
            return 0
        fi
        return 1
    }
    detect_platform
    [ "$ARCH" = "x86_64" ] || { echo "FAIL: Intel Mac expected ARCH=x86_64, got $ARCH" >&2; exit 1; }
    [ "$TARGET" = "x86_64-apple-darwin" ] || { echo "FAIL: Intel Mac expected TARGET=x86_64-apple-darwin, got $TARGET" >&2; exit 1; }
)

# br-xl1pw: Linux x86_64 gets the faster glibc build only where it runs: a
# release built against glibc 2.28 (v0.3.31 and later) on a host whose glibc is
# 2.28 or newer. Alpine (musl), older glibc, an unreadable version and older
# releases keep the static musl build; AM_INSTALL_LINUX_LIBC overrides.
step "br-xl1pw Linux x86_64 glibc or musl build selection"
# shellcheck disable=SC2034,SC2329 # the sourced installer functions call these mocks and read these variables.
(
    # shellcheck disable=SC1090
    source "$extract"
    FROM_SOURCE=0
    ARTIFACT_URL=""
    LINUX_LIBC_CHOICE=auto
    OWNER=Dicklesworthstone
    REPO=mcp_agent_mail_rust
    host_arch="x86_64"
    host_getconf=""
    host_ldd=""
    uname() {
        case "${1:-}" in
            -s) echo "Linux" ;;
            -m) echo "$host_arch" ;;
            *) command uname "$@" ;;
        esac
    }
    getconf() {
        [ "${1:-}" = "GNU_LIBC_VERSION" ] && [ -n "$host_getconf" ] || return 1
        printf '%s\n' "$host_getconf"
    }
    ldd() {
        [ "${1:-}" = "--version" ] && [ -n "$host_ldd" ] || return 1
        printf '%s\n' "$host_ldd"
    }
    expect_target() {
        local label="$1" release="$2" expected="$3"
        EXPECTED_RELEASE_VERSION="$release"
        VERSION="v$release"
        if ! detect_platform >/dev/null 2>&1; then
            echo "FAIL: $label: detect_platform failed" >&2
            exit 1
        fi
        if [ "$TARGET" != "$expected" ]; then
            echo "FAIL: $label: expected TARGET=$expected, got $TARGET" >&2
            exit 1
        fi
    }
    gnu=x86_64-unknown-linux-gnu
    musl=x86_64-unknown-linux-musl

    host_getconf="glibc 2.39"
    expect_target "glibc 2.39 host" 0.3.41 "$gnu"
    set_artifact_url
    case "$URL" in
        */v0.3.41/mcp-agent-mail-x86_64-unknown-linux-gnu.tar.xz) ;;
        *) echo "FAIL: glibc host artifact URL is $URL" >&2; exit 1 ;;
    esac
    host_getconf="glibc 2.28"
    expect_target "glibc 2.28 host (the floor itself)" 0.3.41 "$gnu"
    host_getconf="glibc 2.27"
    expect_target "glibc 2.27 host" 0.3.41 "$musl"
    host_getconf="glibc 2.3"
    expect_target "glibc 2.3 host (numeric, not text, comparison)" 0.3.41 "$musl"
    host_getconf="glibc 2.39"
    expect_target "first release built against glibc 2.28" 0.3.31 "$gnu"
    expect_target "prerelease of a qualifying release" 0.3.42-rc.1 "$gnu"
    expect_target "later major release" 1.0.0 "$gnu"
    expect_target "release whose glibc build needs glibc 2.39" 0.3.30 "$musl"
    expect_target "older release" 0.2.51 "$musl"

    host_getconf=""
    host_ldd="ldd (Ubuntu GLIBC 2.39-0ubuntu8.3) 2.39"
    expect_target "ldd-only glibc 2.39 host" 0.3.41 "$gnu"
    host_ldd="ldd (GNU libc) 2.17"
    expect_target "ldd-only glibc 2.17 host" 0.3.41 "$musl"
    host_ldd="musl libc (x86_64)"
    expect_target "Alpine (musl ldd)" 0.3.41 "$musl"
    host_ldd="ldd (uClibc) 2.39"
    expect_target "a version from a libc that is not glibc" 0.3.41 "$musl"
    host_ldd=""
    expect_target "no glibc version available" 0.3.41 "$musl"

    host_getconf="glibc 2.39"
    for choice in musl gnu bogus; do
        # The extract carries install.sh's own LINUX_LIBC_CHOICE line, so
        # sourcing it again reads the override exactly as the installer does.
        AM_INSTALL_LINUX_LIBC="$choice"
        # shellcheck disable=SC1090
        source "$extract"
        case "$choice" in
            musl) expect_target "AM_INSTALL_LINUX_LIBC=musl on a glibc host" 0.3.41 "$musl" ;;
            gnu)
                host_getconf=""
                expect_target "AM_INSTALL_LINUX_LIBC=gnu without glibc" 0.3.41 "$gnu"
                host_getconf="glibc 2.39"
                ;;
            bogus)
                EXPECTED_RELEASE_VERSION=0.3.41
                if bogus_output=$(detect_platform 2>&1); then
                    echo "FAIL: AM_INSTALL_LINUX_LIBC=bogus was accepted" >&2
                    exit 1
                fi
                case "$bogus_output" in
                    *"Invalid AM_INSTALL_LINUX_LIBC=bogus"*) ;;
                    *) echo "FAIL: AM_INSTALL_LINUX_LIBC=bogus error: $bogus_output" >&2; exit 1 ;;
                esac
                ;;
        esac
    done
    LINUX_LIBC_CHOICE=auto

    host_arch="aarch64"
    expect_target "Linux aarch64 with glibc" 0.3.41 aarch64-unknown-linux-gnu
    host_getconf=""
    expect_target "Linux aarch64 without a glibc version" 0.3.41 aarch64-unknown-linux-gnu
)

# GH#352: without minisign the installer stops, so its hint must name a route
# that works. Ubuntu 22.04 and Debian 10 have no minisign package; the old
# "Debian/Ubuntu: apt install minisign" sent those users to a failing command.
step "GH#352 missing minisign hint names a working install route"
no_minisign_path="$tmp/no-minisign-path"
mkdir -p "$no_minisign_path"
# shellcheck disable=SC2016 # the child shell must expand $EXTRACT itself.
if minisign_hint=$(PATH="$no_minisign_path" EXTRACT="$extract" "$BASH" -c \
    'source "$EXTRACT"; require_minisign' 2>&1); then
    echo "FAIL: require_minisign succeeded without minisign on PATH" >&2
    exit 1
fi
for expected in 'minisign is required to verify release authenticity' \
    'brew install minisign' 'Debian 12+ and Ubuntu 24.04+: apt install minisign' \
    'Ubuntu 22.04, Debian 10' 'https://github.com/jedisct1/minisign/releases' '--no-verify'; do
    case "$minisign_hint" in
        *"$expected"*) ;;
        *)
            echo "FAIL: missing-minisign hint lacks '$expected':" >&2
            printf '%s\n' "$minisign_hint" >&2
            exit 1
            ;;
    esac
done
case "$minisign_hint" in
    *'Debian/Ubuntu: apt install minisign'*)
        echo "FAIL: missing-minisign hint still offers apt for every Debian/Ubuntu release" >&2
        exit 1
        ;;
esac

step "ALL SCENARIOS PASSED"
