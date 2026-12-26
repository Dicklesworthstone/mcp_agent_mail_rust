#!/usr/bin/env bash
#
# mcp-agent-mail installer
#
# One-liner install (with cache buster):
#   curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/mcp_agent_mail_rust/main/install.sh?$(date +%s)" | bash
#
# Or without cache buster:
#   curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/mcp_agent_mail_rust/main/install.sh | bash
#
# Options:
#   --version vX.Y.Z   Install specific version (default: latest)
#   --dest DIR         Install to DIR (default: ~/.local/bin)
#   --system           Install to /usr/local/bin (requires sudo)
#   --easy-mode        Auto-update PATH in shell rc files
#   --no-easy          Do not auto-update PATH, even for piped installs
#   --verify           Run an additional self-test after install
#   --from-source      Build from source instead of downloading binary
#   --quiet            Suppress non-error output
#   --verbose          Enable detailed installer diagnostics
#   --no-gum           Disable gum formatting even if available
#   --no-verify        UNSAFE: downloaded code executes without cryptographic verification
#   --offline          Skip network preflight checks
#   --force            Reinstall without probing the already-installed version
#   --migrate          Force Python->Rust migration/displacement when Python install detected
#   --no-migrate       Skip and remember Python->Rust migration/displacement
#   --no-service       Do not install/modify/restart any background service
#   --uninstall        Remove installed binaries/configuration helpers
#   --yes              Non-interactive mode (skip all confirmations)
#   --purge            With --uninstall, also delete data directories/database
#   --dry-run          Preview what the installer would do without making changes
#   --preview          Alias for --dry-run
#
set -Eeuo pipefail
umask 022
# lastpipe stays off (GH#342). With lastpipe and no job control, Bash records the
# pipeline's last element through append_process(), which half-links the job's
# process list while SIGCHLD is unblocked. A pipeline child exiting in that window
# crashed a fresh ACFS install with SIGSEGV (exit 139) in a `$(a | b | head -1)`
# substitution. No pipeline in this script ends in a builtin that would need it.

VERSION="${VERSION:-}"
OWNER="${OWNER:-Dicklesworthstone}"
REPO="${REPO:-mcp_agent_mail_rust}"
ISSUES_URL="${ISSUES_URL:-https://github.com/${OWNER}/${REPO}/issues}"
INSTALL_SCRIPT_URL="${INSTALL_SCRIPT_URL:-https://raw.githubusercontent.com/${OWNER}/${REPO}/main/install.sh}"
DEST_DEFAULT="$HOME/.local/bin"
DEST="${DEST:-$DEST_DEFAULT}"
EASY=0
QUIET=0
VERBOSE=0
VERIFY=0
FROM_SOURCE=0
CHECKSUM="${CHECKSUM:-}"
CHECKSUM_URL="${CHECKSUM_URL:-}"
SIGSTORE_BUNDLE_URL="${SIGSTORE_BUNDLE_URL:-}"
COSIGN_IDENTITY=""
COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'
COSIGN_BIN=""
# Trust-model boundary. Releases at or above this core version are built and
# published by the maintainer's own release infrastructure (dsr), not GitHub
# Actions, so the Actions-workflow Sigstore identity used by older releases can
# no longer be minted. Those releases are instead authenticated fail-closed by
# a minisign signature over the SHA256SUMS manifest, made with a key the
# maintainer controls (the same signing key used by the frankensqlite/dsr
# release line). Older releases keep the original Sigstore/cosign path.
MINISIGN_TRUST_MIN_VERSION='0.3.31'
# Minisign signing epoch 2 public key.
#   key id:  1BBD79B28BF718D0
#   SHA-256: b72b704e17a786308623d43471a046c52d663ce5d5c58c512790952455bdfb78
MINISIGN_PUBLIC_KEY='RWTQGPeLsnm9G7VFdFWkkcRi3wJK/PqsYxWC+oLNN74W9IjBxRU1Xu70'
MINISIGN_BIN=""
# "minisign" for releases >= MINISIGN_TRUST_MIN_VERSION, "sigstore" for older
# releases. Set by establish_release_contract.
RELEASE_TRUST_MODEL=""
EXPECTED_RELEASE_VERSION=""
# On Linux x86_64 the glibc build of the same code serves more requests per
# second than the static musl build: 13% more first contacts on 16 cores and 27
# to 58% more on 8 virtual cores (br-xl1pw). Releases from GLIBC_BUILD_MIN_RELEASE
# on build it against glibc GLIBC_BUILD_FLOOR: that is the newest GLIBC symbol
# version their `am` and `mcp-agent-mail` need. Older releases' glibc builds
# need glibc 2.39, so the installer keeps the musl build for them.
GLIBC_BUILD_MIN_RELEASE='0.3.31'
GLIBC_BUILD_FLOOR='2.28'
# auto: the glibc build where the host's glibc is at least GLIBC_BUILD_FLOOR,
# otherwise the static musl build. gnu or musl chooses one explicitly.
LINUX_LIBC_CHOICE="${AM_INSTALL_LINUX_LIBC:-auto}"
ARTIFACT_URL="${ARTIFACT_URL:-}"
# A private directory within the destination carries the per-user kernel lock.
# An explicit override adds an auxiliary lock; TMPDIR never selects authority.
LOCK_FILE="${AM_INSTALL_LOCK_FILE:-}"
SYSTEM=0
NO_GUM=0
NO_VERIFY=0
FORCE_INSTALL=0
FORCE_MIGRATE=0
FORCE_NO_MIGRATE=0
UNINSTALL=0
NO_SERVICE=0
ASSUME_YES=0
PURGE=0
DRY_RUN=0
OFFLINE="${AM_OFFLINE:-0}"
VERBOSE_DUMP_LINES=20
LOG_FILE="${LOG_FILE:-/tmp/am-install-$(date -u +%Y%m%dT%H%M%SZ)-$$.log}"
LOG_INITIALIZED=0
ERROR_TAIL_EMITTED=0
# `${1+"$@"}` (not bare `"$@"`) keeps this safe on bash 3.2 (stock macOS):
# pre-4.4 bash treats an argument-less `"$@"` expansion as an unbound
# variable under `set -u`, which would abort a plain `curl ... | bash` run.
ORIGINAL_ARGS=(${1+"$@"})
UNINSTALL_SUMMARY=()
REMOTE_HTTP_PROBE_DETAIL=""

# T2.1: Auto-enable easy-mode for pipe installs (stdin is not a terminal)
# Also auto-enable in CI environments.
if [ ! -t 0 ] || [ "${CI:-}" = "true" ] || [ -n "${GITHUB_ACTIONS:-}" ] || [ -n "${GITLAB_CI:-}" ] || [ -n "${JENKINS_URL:-}" ]; then
  EASY=1
fi

# Binary names in this project
BIN_SERVER="mcp-agent-mail"
BIN_CLI="am"

# Detect gum for fancy output (https://github.com/charmbracelet/gum)
HAS_GUM=0
if command -v gum &> /dev/null && [ -t 1 ]; then
  HAS_GUM=1
fi

# Logging functions with optional gum formatting
log() { [ "$QUIET" -eq 1 ] && return 0; echo -e "$@"; }

info() {
  [ "$QUIET" -eq 1 ] && return 0
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style --foreground 39 -- "-> $*"
  else
    echo -e "\033[0;34m->\033[0m $*"
  fi
}

ok() {
  [ "$QUIET" -eq 1 ] && return 0
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style --foreground 42 "ok $*"
  else
    echo -e "\033[0;32mok\033[0m $*"
  fi
}

warn() {
  [ "$QUIET" -eq 1 ] && return 0
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style --foreground 214 "!! $*"
  else
    echo -e "\033[1;33m!!\033[0m $*"
  fi
}

err() {
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style --foreground 196 "ERR $*"
  else
    echo -e "\033[0;31mERR\033[0m $*"
  fi
}

error_usage_hint() {
  err "Run './install.sh --help' for full option details."
  err "Example: ./install.sh --version vX.Y.Z --dest \"\$HOME/.local/bin\""
}

error_support_hint() {
  err "Try re-running with --verbose for detailed diagnostics."
  err "Inspect the log with: tail -n ${VERBOSE_DUMP_LINES} \"${LOG_FILE}\""
  err "If this persists, report at ${ISSUES_URL} and include log: ${LOG_FILE}"
}

init_verbose_log() {
  [ "$LOG_INITIALIZED" -eq 1 ] && return 0
  local log_dir
  log_dir=$(dirname "$LOG_FILE")
  mkdir -p "$log_dir" 2>/dev/null || true
  if ! : > "$LOG_FILE" 2>/dev/null; then
    LOG_FILE="/tmp/am-install-$(date -u +%Y%m%dT%H%M%SZ)-$$.log"
    : > "$LOG_FILE" 2>/dev/null || return 0
  fi
  LOG_INITIALIZED=1
  printf '%s [VERBOSE] initialized pid=%s shell=%s\n' \
    "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    "$$" \
    "${SHELL:-unknown}" >> "$LOG_FILE" || true
}

verbose() {
  # A dry-run must not create or truncate even the persistent diagnostic log.
  # Verbose previews still surface diagnostics on stdout.
  if [ "${DRY_RUN:-0}" -eq 1 ]; then
    if [ "$VERBOSE" -eq 1 ] && [ "$QUIET" -eq 0 ]; then
      echo "[VERBOSE] $*"
    fi
    return 0
  fi
  init_verbose_log
  local ts msg
  ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  msg="$*"
  if [ "$LOG_INITIALIZED" -eq 1 ]; then
    printf '%s [VERBOSE] %s\n' "$ts" "$msg" >> "$LOG_FILE" || true
  fi
  if [ "$VERBOSE" -eq 1 ] && [ "$QUIET" -eq 0 ]; then
    echo "[VERBOSE] $msg"
  fi
}

dump_verbose_tail() {
  [ "$ERROR_TAIL_EMITTED" -eq 1 ] && return 0
  ERROR_TAIL_EMITTED=1
  [ "$LOG_INITIALIZED" -eq 1 ] || return 0
  [ -f "$LOG_FILE" ] || return 0
  err "Verbose log: $LOG_FILE"
  if [ "$VERBOSE" -eq 0 ]; then
    err "Last ${VERBOSE_DUMP_LINES} verbose log lines:"
    tail -n "$VERBOSE_DUMP_LINES" "$LOG_FILE" >&2 || true
  fi
}

on_error() {
  local exit_code=$?
  local line_no="${1:-unknown}"
  trap - ERR
  if [ "$exit_code" -ne 0 ]; then
    err "Installer failed (exit ${exit_code}) at line ${line_no}"
    err "Unexpected installer error."
    error_support_hint
    dump_verbose_tail
  fi
  exit "$exit_code"
}

early_exit_dump() {
  local rc=$?
  trap - ERR
  # Bash 3.2 can report zero to EXIT after a fatal nounset expansion.
  # Only an explicit successful completion may authorize a zero exit.
  if [ "$rc" -eq 0 ] && [ "${INSTALLER_EXIT_SUCCESS:-0}" -ne 1 ]; then
    rc=1
  fi
  if [ "$rc" -ne 0 ]; then
    dump_verbose_tail
  fi
  return "$rc"
}

download_to_file() {
  local url="$1"
  local out="$2"
  local label="${3:-download}"
  local start_ts end_ts duration_s size_bytes rc=0
  start_ts=$(date +%s)
  verbose "${label}:start url=${url} out=${out}"
  if [ "$VERBOSE" -eq 1 ] && [ "$QUIET" -eq 0 ]; then
    curl -fL --progress-bar "$url" -o "$out" || rc=$?
  else
    curl -fsSL "$url" -o "$out" 2>/dev/null || rc=$?
  fi
  end_ts=$(date +%s)
  duration_s=$((end_ts - start_ts))
  if [ "$rc" -ne 0 ]; then
    # curl may leave behind an empty/partial file on failure — clean it up
    rm -f "$out" 2>/dev/null || true
    verbose "${label}:failed rc=${rc} duration_s=${duration_s}"
    return "$rc"
  fi
  size_bytes=$(wc -c < "$out" 2>/dev/null || echo 0)
  verbose "${label}:done bytes=${size_bytes} duration_s=${duration_s} out=${out}"
}

# Spinner wrapper for long operations
run_with_spinner() {
  local title="$1"
  shift
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ] && [ "$QUIET" -eq 0 ]; then
    gum spin --spinner dot --title "$title" -- "$@"
  else
    info "$title"
    "$@"
  fi
}

path_in_list() {
  local needle="$1"
  shift
  local item
  for item in "$@"; do
    [ "$item" = "$needle" ] && return 0
  done
  return 1
}

# Draw a box around text with automatic width calculation
draw_box() {
  local color="$1"
  shift
  local lines=("$@")
  local max_width=0
  local esc
  esc=$(printf '\033')
  local strip_ansi_sed="s/${esc}\\[[0-9;]*m//g"

  for line in "${lines[@]}"; do
    local stripped
    stripped=$(printf '%b' "$line" | LC_ALL=C sed "$strip_ansi_sed")
    local len=${#stripped}
    if [ "$len" -gt "$max_width" ]; then
      max_width=$len
    fi
  done

  local inner_width=$((max_width + 4))
  local border=""
  for ((i=0; i<inner_width; i++)); do
    border+="="
  done

  printf "\033[%sm+%s+\033[0m\n" "$color" "$border"

  for line in "${lines[@]}"; do
    local stripped
    stripped=$(printf '%b' "$line" | LC_ALL=C sed "$strip_ansi_sed")
    local len=${#stripped}
    local padding=$((max_width - len))
    local pad_str=""
    for ((i=0; i<padding; i++)); do
      pad_str+=" "
    done
    printf "\033[%sm|\033[0m  %b%s  \033[%sm|\033[0m\n" "$color" "$line" "$pad_str" "$color"
  done

  printf "\033[%sm+%s+\033[0m\n" "$color" "$border"
}

resolve_version() {
  verbose "resolve_version:start preset=${VERSION:-<unset>}"
  if [ -n "$VERSION" ]; then return 0; fi

  info "Resolving latest version..."
  local latest_url="https://api.github.com/repos/${OWNER}/${REPO}/releases/latest"
  local tag
  if ! tag=$(curl -fsSL -H "Accept: application/vnd.github.v3+json" "$latest_url" 2>/dev/null | grep -o '"tag_name": *"[^"]*"' | head -n 1 | sed -E 's/.*"([^"]*)"$/\1/'); then
    tag=""
  fi
  case "$tag" in v[0-9]*|[0-9]*) ;; *) tag="" ;; esac

  if [ -n "$tag" ]; then
    VERSION="$tag"
    verbose "resolve_version:github_latest tag=${VERSION}"
    info "Resolved latest version: $VERSION"
  else
    # Try redirect-based resolution as fallback
    local redirect_url="https://github.com/${OWNER}/${REPO}/releases/latest"
    if tag=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$redirect_url" 2>/dev/null | sed -E 's|.*/tag/||'); then
      if [ -n "$tag" ] && [[ "$tag" =~ ^v[0-9] ]] && [[ "$tag" != *"/"* ]]; then
        VERSION="$tag"
        verbose "resolve_version:redirect_latest tag=${VERSION}"
        info "Resolved latest version via redirect: $VERSION"
        return 0
      fi
    fi

    err "Could not resolve the latest published GitHub release."
    err "Check network/API access or pass an exact --version vX.Y.Z."
    return 1
  fi
  verbose "resolve_version:done resolved=${VERSION}"
}

# Canonicalize the requested release into the exact tag/version contract used
# by dist.yml. Build metadata is intentionally rejected because published tags
# do not admit it. For legacy releases the Sigstore certificate identity is a
# literal, not a cross-tag regular expression, so a valid bundle from another
# release cannot authenticate the requested archive. The trust model for the
# requested release (minisign vs legacy Sigstore) is also fixed here.
establish_release_contract() {
  local requested="$VERSION"
  local release_pattern='^v?([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.-]*)?)$'
  local LC_ALL=C

  if [[ ! "$requested" =~ $release_pattern ]]; then
    err "Invalid release version: ${requested:-<empty>}"
    err "Expected vX.Y.Z or vX.Y.Z-prerelease (a leading v is optional)."
    return 1
  fi

  EXPECTED_RELEASE_VERSION="${BASH_REMATCH[1]}"
  VERSION="v${EXPECTED_RELEASE_VERSION}"
  COSIGN_IDENTITY="https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/${VERSION}"
  establish_release_trust_model
  verbose "release_contract:tag=${VERSION} version=${EXPECTED_RELEASE_VERSION} trust=${RELEASE_TRUST_MODEL} identity=${COSIGN_IDENTITY}"
}

# Decide which authenticity witness this release must present. The version
# match in establish_release_contract guarantees a numeric X.Y.Z core, so the
# arithmetic comparison below is well-defined. Pre-releases share the trust
# model of their core version.
establish_release_trust_model() {
  local core="${EXPECTED_RELEASE_VERSION%%-*}"
  local maj=0 min=0 pat=0 fmaj=0 fmin=0 fpat=0
  IFS=. read -r maj min pat <<< "$core"
  IFS=. read -r fmaj fmin fpat <<< "$MINISIGN_TRUST_MIN_VERSION"
  if [ "$maj" -gt "$fmaj" ] || \
     { [ "$maj" -eq "$fmaj" ] && [ "$min" -gt "$fmin" ]; } || \
     { [ "$maj" -eq "$fmaj" ] && [ "$min" -eq "$fmin" ] && [ "$pat" -ge "$fpat" ]; }; then
    RELEASE_TRUST_MODEL="minisign"
  else
    RELEASE_TRUST_MODEL="sigstore"
  fi
}

# True when the dotted version $1 is at least $2. Components compare as numbers
# (2.3 is older than 2.28); missing components count as 0.
dotted_version_at_least() {
  local have="$1" want="$2" i h w
  local -a have_parts want_parts
  [[ "$have" =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 1
  [[ "$want" =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 1
  IFS=. read -r -a have_parts <<< "$have"
  IFS=. read -r -a want_parts <<< "$want"
  for i in 0 1 2; do
    h=$((10#${have_parts[i]:-0}))
    w=$((10#${want_parts[i]:-0}))
    if [ "$h" -gt "$w" ]; then
      return 0
    fi
    if [ "$h" -lt "$w" ]; then
      return 1
    fi
  done
  return 0
}

# Print the host's glibc version (for example 2.39). Fails when the host has no
# glibc (Alpine and other musl systems) or does not report one. Reads
# `getconf GNU_LIBC_VERSION`, then the first line of `ldd --version`; neither
# loads a program.
host_glibc_version() {
  local out=""
  if command -v getconf >/dev/null 2>&1 && out=$(getconf GNU_LIBC_VERSION 2>/dev/null) &&
     [[ "$out" =~ ^glibc[[:space:]]+([0-9]+\.[0-9]+) ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
    return 0
  fi
  if command -v ldd >/dev/null 2>&1; then
    out=$(ldd --version 2>&1 </dev/null || true)
    out="${out%%$'\n'*}"
    if [[ "$out" =~ (GLIBC|GNU[[:space:]]libc).*[[:space:]]([0-9]+\.[0-9]+)[[:space:]]*$ ]]; then
      printf '%s\n' "${BASH_REMATCH[2]}"
      return 0
    fi
  fi
  return 1
}

# Choose the Linux x86_64 build. The static musl build runs on every x86_64
# Linux. The glibc build is faster and is chosen when the release is
# GLIBC_BUILD_MIN_RELEASE or newer and the host's glibc is at least
# GLIBC_BUILD_FLOOR; a host whose glibc cannot be read gets musl. If the musl
# asset is missing (older tags only shipped gnu), the download step falls back
# to the gnu artifact.
select_linux_x86_64_target() {
  local glibc=""
  case "$LINUX_LIBC_CHOICE" in
    musl)
      TARGET="x86_64-unknown-linux-musl"
      verbose "linux_libc:musl requested by AM_INSTALL_LINUX_LIBC"
      return 0
      ;;
    gnu)
      TARGET="x86_64-unknown-linux-gnu"
      verbose "linux_libc:gnu requested by AM_INSTALL_LINUX_LIBC"
      return 0
      ;;
    auto|"") ;;
    *)
      err "Invalid AM_INSTALL_LINUX_LIBC=${LINUX_LIBC_CHOICE}; use auto, gnu or musl."
      return 1
      ;;
  esac
  TARGET="x86_64-unknown-linux-musl"
  if ! dotted_version_at_least "${EXPECTED_RELEASE_VERSION%%-*}" "$GLIBC_BUILD_MIN_RELEASE"; then
    verbose "linux_libc:musl release ${EXPECTED_RELEASE_VERSION:-<unset>} has no glibc ${GLIBC_BUILD_FLOOR} build"
    return 0
  fi
  if ! glibc=$(host_glibc_version); then
    verbose "linux_libc:musl host glibc version not found"
    return 0
  fi
  if ! dotted_version_at_least "$glibc" "$GLIBC_BUILD_FLOOR"; then
    verbose "linux_libc:musl host glibc ${glibc} is older than ${GLIBC_BUILD_FLOOR}"
    return 0
  fi
  TARGET="x86_64-unknown-linux-gnu"
  info "Using the glibc build (host glibc ${glibc}); AM_INSTALL_LINUX_LIBC=musl selects the static build"
}

detect_platform() {
  OS=$(uname -s | tr '[:upper:]' '[:lower:]')
  ARCH=$(uname -m)
  verbose "detect_platform:raw os=${OS} arch=${ARCH}"
  case "$ARCH" in
    x86_64|amd64) ARCH="x86_64" ;;
    arm64|aarch64) ARCH="aarch64" ;;
    *) warn "Unknown arch $ARCH, using as-is" ;;
  esac
  # GH#394: Under Rosetta 2 on Apple Silicon, `uname -m` reports x86_64 even
  # though the host CPU is ARM64. Prefer the native aarch64 release binary
  # whenever macOS reports Apple Silicon hardware.
  if [ "$OS" = "darwin" ] && [ "$ARCH" = "x86_64" ] && command -v sysctl >/dev/null 2>&1; then
    local is_apple_silicon
    is_apple_silicon="$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)"
    if [ "$is_apple_silicon" = "1" ]; then
      verbose "detect_platform:rosetta_override detected Apple Silicon hardware (hw.optional.arm64=1); preferring aarch64"
      ARCH="aarch64"
    fi
  fi

  TARGET=""
  # Linux x86_64 chooses between the glibc and the static musl build; see
  # select_linux_x86_64_target.
  case "${OS}-${ARCH}" in
    linux-x86_64) select_linux_x86_64_target || return 1 ;;
    linux-aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
    darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
    darwin-aarch64) TARGET="aarch64-apple-darwin" ;;
    *) :;;
  esac

  if [ -z "$TARGET" ] && [ "$FROM_SOURCE" -eq 0 ] && [ -z "$ARTIFACT_URL" ]; then
    err "No prebuilt artifact is defined for ${OS}/${ARCH}."
    err "The installer will not execute a source build unless --from-source is explicit."
    return 1
  fi
  verbose "detect_platform:normalized os=${OS} arch=${ARCH} target=${TARGET:-<none>} from_source=${FROM_SOURCE}"
}

set_artifact_url() {
  TAR=""
  URL=""
  verbose "set_artifact_url:start artifact_url=${ARTIFACT_URL:-<unset>} target=${TARGET:-<none>} from_source=${FROM_SOURCE}"
  if [ "$FROM_SOURCE" -eq 0 ]; then
    if [ -n "$ARTIFACT_URL" ]; then
      TAR=$(basename "$ARTIFACT_URL")
      URL="$ARTIFACT_URL"
    elif [ -n "$TARGET" ]; then
      set_target_artifact "$TARGET"
    else
      err "No prebuilt artifact is defined for ${OS}/${ARCH}."
      err "Pass --from-source explicitly to authorize a source build."
      return 1
    fi
  fi
  verbose "set_artifact_url:done tar=${TAR:-<none>} url=${URL:-<none>} from_source=${FROM_SOURCE}"
}

artifact_url_for_target_ext() {
  local target="$1"
  local ext="$2"
  printf 'https://github.com/%s/%s/releases/download/%s/mcp-agent-mail-%s.%s' \
    "$OWNER" "$REPO" "$VERSION" "$target" "$ext"
}

artifact_url_for_target() {
  artifact_url_for_target_ext "$1" "tar.xz"
}

set_target_artifact_ext() {
  TARGET="$1"
  local ext="$2"
  TAR="mcp-agent-mail-${TARGET}.${ext}"
  URL="$(artifact_url_for_target_ext "$TARGET" "$ext")"
}

set_target_artifact() {
  set_target_artifact_ext "$1" "tar.xz"
}

linux_x86_64_gnu_fallback_allowed() {
  [ "$TARGET" = "x86_64-unknown-linux-musl" ] && [ -z "${ARTIFACT_URL:-}" ]
}

artifact_url_reachable() {
  local url="$1"
  curl -fsSI --connect-timeout 3 --max-time 5 -o /dev/null "$url" 2>/dev/null
}

artifact_target_fallback_allowed() {
  [ -n "${TARGET:-}" ] && [ -z "${ARTIFACT_URL:-}" ]
}

select_artifact_for_target_if_available() {
  local target="$1"
  local ext url
  for ext in tar.xz tar.gz; do
    url="$(artifact_url_for_target_ext "$target" "$ext")"
    artifact_url_reachable "$url" || continue
    set_target_artifact_ext "$target" "$ext"
    return 0
  done
  return 1
}

select_current_target_artifact_if_available() {
  artifact_target_fallback_allowed || return 1
  select_artifact_for_target_if_available "$TARGET"
}

select_same_target_gzip_artifact() {
  artifact_target_fallback_allowed || return 1
  case "${TAR:-}" in
    *.tar.xz)
      set_target_artifact_ext "$TARGET" "tar.gz"
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

select_linux_x86_64_gnu_artifact() {
  set_target_artifact "x86_64-unknown-linux-gnu"
}

select_linux_x86_64_gnu_artifact_if_available() {
  linux_x86_64_gnu_fallback_allowed || return 1
  select_artifact_for_target_if_available "x86_64-unknown-linux-gnu"
}

check_disk_space() {
  local min_kb=20480  # 20MB minimum for binaries alone
  local path="$DEST"
  if [ ! -d "$path" ]; then
    path=$(dirname "$path")
  fi
  if command -v df >/dev/null 2>&1; then
    local avail_kb
    avail_kb=$(df -Pk "$path" | awk 'NR==2 {print $4}')
    if [ -n "$avail_kb" ] && [ "$avail_kb" -lt "$min_kb" ]; then
      err "Insufficient disk space in $path (need at least 20MB, have $(( avail_kb / 1024 ))MB)"
      err "Free disk space or choose a different install directory with --dest."
      exit 1
    fi
    # Also check the storage root where the database lives (may be different partition)
    local storage_dir="${STORAGE_ROOT:-$HOME/.mcp_agent_mail_git_mailbox_repo}"
    if [ -d "$storage_dir" ]; then
      local storage_avail_kb
      storage_avail_kb=$(df -Pk "$storage_dir" | awk 'NR==2 {print $4}')
      if [ -n "$storage_avail_kb" ] && [ "$storage_avail_kb" -lt 102400 ]; then
        warn "Low disk space in $storage_dir ($(( storage_avail_kb / 1024 ))MB free)."
        warn "Database migration requires ~200-500MB of free space."
        warn "Old backup files may be using space under ${storage_dir}; review database backup patterns before removing anything manually."
      fi
    fi
  else
    warn "df not found; skipping disk space check"
  fi
}

# Helper: check if there is sufficient space to copy a file to a destination directory
check_copy_disk_space() {
  local src_path="$1"
  local dest_dir="$2"
  local multiplier="${3:-2}"
  command -v df >/dev/null 2>&1 || return 0
  command -v du >/dev/null 2>&1 || return 0
  local src_kb dest_avail_kb
  src_kb=$(du -k "$src_path" 2>/dev/null | awk '{print $1}')
  dest_avail_kb=$(df -Pk "$dest_dir" 2>/dev/null | awk 'NR==2 {print $4}')
  if [ -z "$src_kb" ] || [ -z "$dest_avail_kb" ]; then
    return 0  # Cannot determine sizes; assume OK
  fi
  local needed_kb=$(( src_kb * multiplier ))
  if [ "$dest_avail_kb" -lt "$needed_kb" ]; then
    return 1
  fi
  return 0
}

check_write_permissions() {
  if [ ! -d "$DEST" ]; then
    if ! mkdir -p "$DEST" 2>/dev/null; then
      err "Cannot create $DEST (insufficient permissions)"
      err "Try running with sudo or choose a writable --dest"
      exit 1
    fi
  fi
  if [ ! -w "$DEST" ]; then
    err "No write permission to $DEST"
    err "Try running with sudo or choose a writable --dest"
    exit 1
  fi
}

capture_command_with_timeout() {
  local timeout_secs="$1"
  shift

  CAPTURED_CMD_OUTPUT=""
  CAPTURED_CMD_OUTPUT_EXACT=""
  CAPTURED_CMD_OUTPUT_LOSSLESS=1
  CAPTURED_CMD_STATUS=0

  # A discovered Python may only be a developer-tools shim. Select a working
  # runner before launching the command; never retry the command after an
  # adapter has started it, even if its completion receipt is missing.
  local native_runner="" runner_probe=""
  if command -v python3 >/dev/null 2>&1 && \
     runner_probe=$(python3 -c 'import os, signal, subprocess, time; os.killpg; signal.SIGKILL; subprocess.Popen; time.monotonic(); print("AM_INSTALLER_BOUNDED_RUNNER")' 7<&- 8<&- 2>/dev/null) && \
     [ "$runner_probe" = AM_INSTALLER_BOUNDED_RUNNER ]; then
    native_runner=python3
  elif command -v perl >/dev/null 2>&1 && \
       runner_probe=$(perl -MConfig -MPOSIX=:sys_wait_h,setsid,_exit -MTime::HiRes=clock_gettime,CLOCK_MONOTONIC,sleep -MErrno=EINTR -e '
         die "Native fork is required\n" unless $Config{d_fork} eq "define";
         my $now = clock_gettime(CLOCK_MONOTONIC);
         die "A monotonic clock is required\n" unless defined($now) && $now >= 0;
         print "AM_INSTALLER_BOUNDED_RUNNER\n";
       ' 7<&- 8<&- 2>/dev/null) && \
       [ "$runner_probe" = AM_INSTALLER_BOUNDED_RUNNER ]; then
    native_runner=perl
  fi

  if [ -n "$native_runner" ]; then
    local output_file status_file tmp_root rc raw_status_size=""
    tmp_root="${TMP:-/tmp}"
    output_file=$(mktemp "${tmp_root%/}/am-install-capture.XXXXXX") || return 1
    status_file=$(mktemp "${tmp_root%/}/am-install-status.XXXXXX") || {
      rm -f "$output_file" 2>/dev/null || true
      return 1
    }

    # Probes and the processes they launch must not keep installation locks
    # alive after this installer exits or is killed.
    if [ "$native_runner" = python3 ]; then
      if python3 - "$timeout_secs" "$output_file" "$status_file" "$@" 7<&- 8<&- <<'PY'
import subprocess
import sys
import time

timeout_secs = float(sys.argv[1])
output_path = sys.argv[2]
status_path = sys.argv[3]
cmd = sys.argv[4:]

with open(output_path, "wb") as output_handle:
    proc = subprocess.Popen(
        cmd,
        stdout=output_handle,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )

    deadline = time.monotonic() + timeout_secs
    timed_out = False
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            break
        time.sleep(0.05)

    if proc.poll() is None:
        timed_out = True
        try:
            import os
            import signal
            os.killpg(proc.pid, signal.SIGKILL)
        except (OSError, ProcessLookupError):
            proc.kill()
        try:
            proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=1)

return_code = proc.returncode
if timed_out:
    shell_status = 124
elif return_code is None:
    shell_status = 125
elif return_code < 0:
    # subprocess uses negative values for signal termination; Bash `return`
    # accepts only 0..255, so translate to the conventional 128 + signal.
    shell_status = min(255, 128 - return_code)
else:
    shell_status = min(255, return_code)

with open(status_path, "w", encoding="utf-8") as handle:
    handle.write(str(shell_status))

sys.exit(shell_status)
PY
      then rc=0; else rc=$?; fi
    else
      if perl - "$timeout_secs" "$output_file" "$status_file" "$@" 7<&- 8<&- <<'PERL'
    use strict;
    use warnings;
    use POSIX qw(:sys_wait_h setsid _exit);
    use Time::HiRes qw(clock_gettime CLOCK_MONOTONIC sleep);
    use Errno qw(EINTR);

    my ($timeout, $output_path, $status_path, @command) = @ARGV;
    die "Invalid command deadline\n" unless defined($timeout) &&
        $timeout =~ /\A(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)\z/ && @command;
    sub monotonic_time {
        my $now = eval { clock_gettime(CLOCK_MONOTONIC) };
        return defined($now) && $now >= 0 ? $now : undef;
    }
    my $start = monotonic_time();
    die "A monotonic clock is required\n" unless defined($start);
    my $deadline = $start + $timeout;
    pipe(my $launch_reader, my $launch_writer) or die "Cannot create launch gate: $!\n";
    $SIG{CHLD} = "DEFAULT";
    my $pid = fork();
    die "Cannot fork command: $!\n" unless defined($pid);
    if ($pid == 0) {
        close $launch_reader;
        my $session = setsid();
        _exit(125) unless defined($session) && $session >= 0;
        open STDOUT, ">", $output_path or _exit(125);
        open STDERR, ">&", \*STDOUT or _exit(125);
        # A successful write proves that setsid preceded the parent's closing
        # the gate. If the deadline won, never exec or create descendants.
        my $written = syswrite($launch_writer, "1", 1);
        close $launch_writer;
        _exit(125) unless defined($written) && $written == 1;
        exec { $command[0] } @command or _exit(127);
    }
    close $launch_writer;
    my ($shell_status, $wait_status);
    while (1) {
        my $waited = waitpid($pid, WNOHANG);
        if ($waited == $pid) { $wait_status = $?; last; }
        if ($waited < 0) {
            next if $! == EINTR;
            $shell_status = 125;
            last;
        }
        my $now = monotonic_time();
        if (!defined($now) || $now >= $deadline) {
            $shell_status = defined($now) ? 124 : 125;
            # Keep the PID unreaped until both kills complete. Closing the
            # gate first prevents a delayed setsid/exec from escaping killpg.
            close $launch_reader;
            kill "KILL", -$pid;
            kill "KILL", $pid;
            # Reaping is bounded even if the clock or a kernel task is stuck.
            for (1 .. 100) {
                my $reaped = waitpid($pid, WNOHANG);
                last if $reaped == $pid || ($reaped < 0 && $! != EINTR);
                sleep(0.01);
            }
            last;
        }
        sleep(0.05);
    }
    close $launch_reader if defined(fileno($launch_reader));
    if (!defined($shell_status)) {
        $shell_status = WIFEXITED($wait_status) ? WEXITSTATUS($wait_status) :
            WIFSIGNALED($wait_status) ? 128 + WTERMSIG($wait_status) : 125;
    }
    open my $status, ">", $status_path or die "Cannot record command status: $!\n";
    print {$status} $shell_status or die "Cannot write command status: $!\n";
    close $status or die "Cannot finish command status: $!\n";
    exit($shell_status);
PERL
      then rc=0; else rc=$?; fi
    fi

    if [ -f "$output_file" ]; then
      # Command substitution normally strips every trailing newline. Preserve
      # exact bytes behind a non-newline sentinel so version identity checks
      # can accept one normal LF while rejecting extra blank lines. Bash cannot
      # store NUL bytes, so compare byte counts and fail exact-output checks if
      # command substitution discarded any bytes.
      local raw_output_size captured_output_size
      CAPTURED_CMD_OUTPUT_EXACT=$(cat "$output_file"; printf '\034')
      CAPTURED_CMD_OUTPUT_EXACT="${CAPTURED_CMD_OUTPUT_EXACT%$'\034'}"
      CAPTURED_CMD_OUTPUT=$(cat "$output_file")
      raw_output_size=$(LC_ALL=C wc -c <"$output_file" 2>/dev/null | tr -d '[:space:]') || raw_output_size=""
      captured_output_size=$(printf '%s' "$CAPTURED_CMD_OUTPUT_EXACT" | LC_ALL=C wc -c 2>/dev/null | tr -d '[:space:]') || captured_output_size=""
      if [ -z "$raw_output_size" ] || [ "$raw_output_size" != "$captured_output_size" ]; then
        CAPTURED_CMD_OUTPUT_LOSSLESS=0
      fi
    fi
    CAPTURED_CMD_STATUS=""
    if [ -f "$status_file" ]; then
      CAPTURED_CMD_STATUS=$(cat "$status_file") || CAPTURED_CMD_STATUS=""
      raw_status_size=$(LC_ALL=C wc -c <"$status_file" 2>/dev/null | tr -d '[:space:]') || raw_status_size=""
    fi
    rm -f "$output_file" "$status_file" 2>/dev/null || true

    if [[ ! "$CAPTURED_CMD_STATUS" =~ ^[0-9]{1,3}$ ]] || \
       [ "$raw_status_size" != "${#CAPTURED_CMD_STATUS}" ] || \
       [ "$CAPTURED_CMD_STATUS" -gt 255 ] || [ "$CAPTURED_CMD_STATUS" -ne "$rc" ]; then
      CAPTURED_CMD_STATUS=125
    fi
    return "$CAPTURED_CMD_STATUS"
  fi

  # Never turn a bounded probe into an unbounded one merely because Python is
  # unusable. Require GNU's process-group timeout behavior: an executable named
  # timeout may be uutils, whose older versions leave descendants alive. Ubuntu
  # also installs GNU as gnutimeout; Homebrew uses gtimeout on macOS.
  local timeout_bin="" timeout_candidate="" timeout_version=""
  for timeout_candidate in timeout gtimeout gnutimeout; do
    if command -v "$timeout_candidate" >/dev/null 2>&1 && \
       timeout_version=$("$timeout_candidate" --version 7<&- 8<&- 2>/dev/null); then
      case "$timeout_version" in
        'timeout (GNU coreutils) '*|'gtimeout (GNU coreutils) '*|'gnutimeout (GNU coreutils) '*)
          timeout_bin="$timeout_candidate"
          break
          ;;
      esac
    fi
  done
  if [ -z "$timeout_bin" ]; then
    CAPTURED_CMD_OUTPUT="No bounded command runner is available (requires working Python 3, Perl, or GNU timeout/gtimeout/gnutimeout)."
    CAPTURED_CMD_OUTPUT_EXACT="$CAPTURED_CMD_OUTPUT"
    CAPTURED_CMD_OUTPUT_LOSSLESS=1
    CAPTURED_CMD_STATUS=125
    return 125
  fi

  local fallback_output_file fallback_rc raw_output_size captured_output_size
  fallback_output_file=$(mktemp "${TMP:-/tmp}/am-install-capture.XXXXXX") || return 1
  if "$timeout_bin" --signal=KILL "$timeout_secs" "$@" 7<&- 8<&- >"$fallback_output_file" 2>&1; then
    fallback_rc=0
  else
    fallback_rc=$?
  fi
  CAPTURED_CMD_OUTPUT_EXACT=$(cat "$fallback_output_file"; printf '\034')
  CAPTURED_CMD_OUTPUT_EXACT="${CAPTURED_CMD_OUTPUT_EXACT%$'\034'}"
  CAPTURED_CMD_OUTPUT=$(cat "$fallback_output_file")
  raw_output_size=$(LC_ALL=C wc -c <"$fallback_output_file" 2>/dev/null | tr -d '[:space:]') || raw_output_size=""
  captured_output_size=$(printf '%s' "$CAPTURED_CMD_OUTPUT_EXACT" | LC_ALL=C wc -c 2>/dev/null | tr -d '[:space:]') || captured_output_size=""
  if [ -z "$raw_output_size" ] || [ "$raw_output_size" != "$captured_output_size" ]; then
    CAPTURED_CMD_OUTPUT_LOSSLESS=0
  fi
  rm -f "$fallback_output_file" 2>/dev/null || true
  CAPTURED_CMD_STATUS="$fallback_rc"
  return "$CAPTURED_CMD_STATUS"
}

check_existing_install() {
  verbose "check_existing_install:start dest=${DEST}"
  if [ -x "$DEST/$BIN_CLI" ]; then
    local current
    if capture_command_with_timeout 3 "$DEST/$BIN_CLI" --version; then
      current=$(printf '%s\n' "$CAPTURED_CMD_OUTPUT" | head -1)
    else
      current=$(printf '%s\n' "$CAPTURED_CMD_OUTPUT" | head -1)
      if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
        verbose "check_existing_install:am timeout path=${DEST}/$BIN_CLI"
      fi
    fi
    if [ -n "$current" ]; then
      info "Existing am detected: $current"
      verbose "check_existing_install:am version=${current}"
    fi
  fi
  if [ -x "$DEST/$BIN_SERVER" ]; then
    local current
    if capture_command_with_timeout 3 "$DEST/$BIN_SERVER" --version; then
      current=$(printf '%s\n' "$CAPTURED_CMD_OUTPUT" | head -1)
    else
      current=$(printf '%s\n' "$CAPTURED_CMD_OUTPUT" | head -1)
      if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
        verbose "check_existing_install:server timeout path=${DEST}/$BIN_SERVER"
      fi
    fi
    if [ -n "$current" ]; then
      info "Existing mcp-agent-mail detected: $current"
      verbose "check_existing_install:mcp-agent-mail version=${current}"
    fi
  fi
  verbose "check_existing_install:done"
}

check_network() {
  if [ "$OFFLINE" -eq 1 ]; then
    info "Offline mode enabled; skipping network preflight"
    return 0
  fi
  if [ "$FROM_SOURCE" -eq 1 ]; then
    return 0
  fi
  if [ -z "$URL" ]; then
    return 0
  fi
  if ! command -v curl >/dev/null 2>&1; then
    warn "curl not found; skipping network check"
    return 0
  fi
  if artifact_url_reachable "$URL"; then
    return 0
  fi
  if select_current_target_artifact_if_available; then
    info "Selected ${TAR} for $VERSION"
    verbose "network:same_target_extension_fallback version=${VERSION} url=${URL}"
    return 0
  fi
  if select_linux_x86_64_gnu_artifact_if_available; then
    info "Selected gnu artifact for $VERSION (preferred musl build is not published)"
    verbose "network:musl_fallback_to_gnu version=${VERSION} url=${URL}"
    return 0
  fi
  warn "Network check failed for $URL"
  warn "Continuing; download may fail"
}

# ── Python installation detection (T1.1, T1.2, T1.3) ──────────────────────

# Result variables set by detect_python_*
PYTHON_ALIAS_FOUND=0
PYTHON_ALIAS_FILE=""
PYTHON_ALIAS_LINE=0
PYTHON_ALIAS_CONTENT=""
PYTHON_ALIAS_KIND=""
PYTHON_ALIAS_HAS_MARKERS=0
PYTHON_BINARY_FOUND=0
PYTHON_BINARY_PATH=""
PYTHON_CLONE_FOUND=0
PYTHON_CLONE_PATH=""
PYTHON_VENV_PATH=""
PYTHON_PID=""
PYTHON_DETECTED=0
PYTHON_DB_FOUND=0
PYTHON_DB_PATH=""
PYTHON_DB_MIGRATED_PATH=""
PYTHON_DB_FORMAT=""
MIGRATED_BEARER_TOKEN=""
RUST_DB_PATH=""
PYTHON_ALIAS_DISPLACED_COUNT=0
PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE=1
LEGACY_LAUNCHER_SHIM_COUNT=0
MAC_DIRECT_EXEC_COMPAT_MODE=0
MAC_DIRECT_EXEC_COMPAT_REASON=""
MAC_DIRECT_EXEC_COMPAT_LAUNCHER=""
CAPTURED_CMD_OUTPUT=""
CAPTURED_CMD_STATUS=0
PYTHON_MIGRATION_MARKER="${PYTHON_MIGRATION_MARKER:-$HOME/.config/mcp-agent-mail/.python-migration-complete}"
PYTHON_MIGRATION_SKIP_MARKER="${PYTHON_MIGRATION_SKIP_MARKER:-$HOME/.config/mcp-agent-mail/.python-migration-skipped}"

write_python_migration_skip_marker() {
  local reason="${1:-unspecified}"
  if mkdir -p "$(dirname "$PYTHON_MIGRATION_SKIP_MARKER")" 2>/dev/null && \
     printf 'skipped_at=%s\nreason=%s\ninstaller_version=%s\n' \
       "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
       "$reason" \
       "${VERSION:-unknown}" \
       > "$PYTHON_MIGRATION_SKIP_MARKER" 2>/dev/null; then
    verbose "python_migration_skip_marker:written path=${PYTHON_MIGRATION_SKIP_MARKER} reason=${reason}"
  else
    warn "Could not save Python→Rust migration skip marker at: $PYTHON_MIGRATION_SKIP_MARKER"
    warn "Future installer runs may ask about the migration again."
  fi
}

path_resolves_to_installed_am() {
  local candidate="$1"
  [ -n "$candidate" ] || return 1

  local dest_real candidate_real
  dest_real=$(readlink -f "$DEST/$BIN_CLI" 2>/dev/null || printf '%s\n' "$DEST/$BIN_CLI")
  candidate_real=$(readlink -f "$candidate" 2>/dev/null || printf '%s\n' "$candidate")

  [ "$candidate_real" = "$dest_real" ]
}

# T1.1: Detect Python am alias in shell rc files
detect_python_alias() {
  PYTHON_ALIAS_FOUND=0
  PYTHON_ALIAS_FILE=""
  PYTHON_ALIAS_LINE=0
  PYTHON_ALIAS_CONTENT=""
  PYTHON_ALIAS_KIND=""
  PYTHON_ALIAS_HAS_MARKERS=0

  local rc_files=(
    "$HOME/.zshrc"
    "$HOME/.zprofile"
    "$HOME/.zshenv"
    "$HOME/.zlogin"
    "$HOME/.bashrc"
    "$HOME/.bash_profile"
    "$HOME/.profile"
    "$HOME/.aliases"
    "$HOME/.zsh_aliases"
    "$HOME/.config/zsh/.zshrc"
    "$HOME/.config/zsh/aliases.zsh"
  )
  # Fish uses different syntax; check config.fish too
  local fish_config="$HOME/.config/fish/config.fish"
  if [ -f "$fish_config" ]; then
    rc_files+=("$fish_config")
  fi
  if [ -d "$HOME/.config/fish/conf.d" ]; then
    while IFS= read -r fish_file; do
      [ -n "$fish_file" ] && rc_files+=("$fish_file")
    done < <(find "$HOME/.config/fish/conf.d" -maxdepth 1 -type f -name "*.fish" 2>/dev/null | sort || true)
  fi

  # Follow source/. directives in primary rc files to find aliases in sourced configs
  # This catches ACFS (~/.acfs/zsh/acfs.zshrc) and similar framework-managed configs
  local sourced_files=()
  for rc in "${rc_files[@]}"; do
    [ -f "$rc" ] || continue
    while IFS= read -r sourced; do
      # Resolve $HOME and ~ in source paths
      sourced="${sourced/\$HOME/$HOME}"
      sourced="${sourced/#\~/$HOME}"
      # Remove surrounding quotes
      sourced="${sourced#\"}"
      sourced="${sourced%\"}"
      sourced="${sourced#\'}"
      sourced="${sourced%\'}"
      if [ -f "$sourced" ] && ! path_in_list "$sourced" "${rc_files[@]}"; then
        sourced_files+=("$sourced")
      fi
    done < <(grep -oE '^\s*(source|\.)\s+"?[^"#]+"?' "$rc" 2>/dev/null | sed -E 's/^\s*(source|\.)\s+//' | sed 's/#.*//' | sed 's/[[:space:]]*$//' || true)
  done
  # Bash 3.2 (the stock macOS shell) treats an empty array expansion as an
  # unbound variable under `set -u`. Guard the expansion explicitly so the
  # normal no-sourced-files path remains portable.
  if ((${#sourced_files[@]} > 0)); then
    rc_files+=("${sourced_files[@]}")
  fi

  # Also directly check ACFS paths (common agent framework that defines am alias)
  local acfs_zshrc="$HOME/.acfs/zsh/acfs.zshrc"
  if [ -f "$acfs_zshrc" ] && ! path_in_list "$acfs_zshrc" "${rc_files[@]}"; then
    rc_files+=("$acfs_zshrc")
  fi
  local acfs_bashrc="$HOME/.acfs/bash/acfs.bashrc"
  if [ -f "$acfs_bashrc" ] && ! path_in_list "$acfs_bashrc" "${rc_files[@]}"; then
    rc_files+=("$acfs_bashrc")
  fi

  for rc in "${rc_files[@]}"; do
    [ -f "$rc" ] || continue

    # Check for marker block: "# >>> MCP Agent Mail alias" ... "# <<< MCP Agent Mail alias"
    # Only treat as active if the block still contains a live alias/function line.
    if grep -q '# >>> MCP Agent Mail' "$rc" 2>/dev/null; then
      local marker_line
      marker_line=$(grep -n '# >>> MCP Agent Mail' "$rc" | head -1 | cut -d: -f1)
      local marker_payload
      marker_payload=$(sed -n '/# >>> MCP Agent Mail/,/# <<< MCP Agent Mail/p' "$rc")
      local active_entry
      active_entry=$(printf '%s\n' "$marker_payload" | grep -E "^[[:space:]]*(alias am=|alias am |function am($|[[:space:](])|am[[:space:]]*\\(\\))" | head -1 || true)

      if [ -n "$active_entry" ]; then
        PYTHON_ALIAS_FOUND=1
        PYTHON_ALIAS_FILE="$rc"
        PYTHON_ALIAS_HAS_MARKERS=1
        PYTHON_ALIAS_LINE="$marker_line"
        PYTHON_ALIAS_CONTENT="$active_entry"
        if echo "$active_entry" | grep -qE "^[[:space:]]*(function am($|[[:space:](])|am[[:space:]]*\\(\\))"; then
          PYTHON_ALIAS_KIND="function"
        else
          PYTHON_ALIAS_KIND="alias"
        fi
        verbose "detect_python_alias:found file=${PYTHON_ALIAS_FILE} line=${PYTHON_ALIAS_LINE} kind=${PYTHON_ALIAS_KIND} markers=1"
        return 0
      fi
    fi

    # Check for bare "alias am=" (bash/zsh) or "alias am " (fish) outside markers
    local alias_line=""
    alias_line=$(grep -n -E "^[[:space:]]*(alias am=|alias am )" "$rc" 2>/dev/null | grep -iv "disabled\|#.*alias am" | head -1 || true)
    if [ -n "$alias_line" ]; then
      # Skip commented-out aliases
      local line_content
      line_content=$(echo "$alias_line" | cut -d: -f2-)
      if echo "$line_content" | grep -q "^[[:space:]]*#"; then
        continue
      fi
      PYTHON_ALIAS_FOUND=1
      PYTHON_ALIAS_FILE="$rc"
      PYTHON_ALIAS_LINE=$(echo "$alias_line" | cut -d: -f1)
      PYTHON_ALIAS_CONTENT="$line_content"
      PYTHON_ALIAS_KIND="alias"
      PYTHON_ALIAS_HAS_MARKERS=0
      verbose "detect_python_alias:found file=${PYTHON_ALIAS_FILE} line=${PYTHON_ALIAS_LINE} kind=${PYTHON_ALIAS_KIND} markers=0"
      return 0
    fi

    # Check for function definition: "function am()" or "am()" (bash/zsh)
    # Or "function am" (fish)
    local func_line=""
    func_line=$(grep -n -E "^[[:space:]]*(function am($|[[:space:](])|am[[:space:]]*\(\))" "$rc" 2>/dev/null | grep -v "^[[:space:]]*#" | head -1 || true)
    if [ -n "$func_line" ]; then
      local line_content
      line_content=$(echo "$func_line" | cut -d: -f2-)
      if ! echo "$line_content" | grep -q "^[[:space:]]*#"; then
        PYTHON_ALIAS_FOUND=1
        PYTHON_ALIAS_FILE="$rc"
        PYTHON_ALIAS_LINE=$(echo "$func_line" | cut -d: -f1)
        PYTHON_ALIAS_CONTENT="$line_content"
        PYTHON_ALIAS_KIND="function"
        PYTHON_ALIAS_HAS_MARKERS=0
        verbose "detect_python_alias:found file=${PYTHON_ALIAS_FILE} line=${PYTHON_ALIAS_LINE} kind=${PYTHON_ALIAS_KIND} markers=0"
        return 0
      fi
    fi
  done
  verbose "detect_python_alias:not_found"
}

python_alias_entry_body() {
  [ "$PYTHON_ALIAS_FOUND" -eq 1 ] || return 1
  [ -n "${PYTHON_ALIAS_FILE:-}" ] || return 1
  [ -f "$PYTHON_ALIAS_FILE" ] || return 1

  if [ "$PYTHON_ALIAS_HAS_MARKERS" -eq 1 ]; then
    sed -n '/# >>> MCP Agent Mail/,/# <<< MCP Agent Mail/p' "$PYTHON_ALIAS_FILE" 2>/dev/null || true
    return 0
  fi

  if [ "${PYTHON_ALIAS_KIND:-alias}" = "function" ] && [ "${PYTHON_ALIAS_LINE:-0}" -gt 0 ]; then
    sed -n "${PYTHON_ALIAS_LINE},$((PYTHON_ALIAS_LINE + 20))p" "$PYTHON_ALIAS_FILE" 2>/dev/null || true
    return 0
  fi

  printf '%s\n' "${PYTHON_ALIAS_CONTENT:-}"
}

python_alias_targets_rewritable_helper() {
  [ "$PYTHON_CLONE_FOUND" -eq 1 ] || return 1
  [ -n "${PYTHON_CLONE_PATH:-}" ] || return 1

  local alias_body=""
  local expected_helper="${PYTHON_CLONE_PATH%/}/scripts/run_server_with_token.sh"
  local helper_path=""
  local clone_path=""

  alias_body="$(python_alias_entry_body 2>/dev/null || true)"
  [ -z "$alias_body" ] && alias_body="${PYTHON_ALIAS_CONTENT:-}"
  [ -n "$alias_body" ] || return 1

  helper_path=$(printf '%s\n' "$alias_body" | sed -n "s|.*['\"]\{0,1\}\([^\"'[:space:]]*/scripts/run_server_with_token\\.sh\).*|\1|p" | tail -1)
  helper_path="${helper_path/#\~/$HOME}"
  if [ -n "$helper_path" ] && [ "${helper_path%/}" = "${expected_helper%/}" ]; then
    return 0
  fi

  clone_path=$(printf '%s\n' "$alias_body" | sed -n "s/.*cd [\"']*\([^\"';&|]*\)[\"']*.*/\1/p" | tail -1)
  clone_path="${clone_path/#\~/$HOME}"
  if [ -n "$clone_path" ] && [ "${clone_path%/}" = "${PYTHON_CLONE_PATH%/}" ]; then
    printf '%s\n' "$alias_body" | grep -Eq '(^|[[:space:];&|])(\./)?scripts/run_server_with_token\.sh([[:space:];&|)"'"'"'$]|$)'
    return $?
  fi

  return 1
}

# T1.2: Detect Python am binary/script in PATH
detect_python_binary() {
  PYTHON_BINARY_FOUND=0
  PYTHON_BINARY_PATH=""

  # Check for am binaries/scripts in PATH that are NOT the Rust binary
  local all_am
  all_am=$(which -a am 2>/dev/null || true)
  [ -z "$all_am" ] && return 0

  while IFS= read -r am_path; do
    [ -z "$am_path" ] && continue
    # Skip our own install destination
    [ "$am_path" = "$DEST/$BIN_CLI" ] && continue
    [ "$am_path" = "$DEST/am" ] && continue

    # Check if it's a Python-related am
    if [ -L "$am_path" ]; then
      local link_target
      link_target=$(readlink -f "$am_path" 2>/dev/null || readlink "$am_path" 2>/dev/null || true)
      if path_resolves_to_installed_am "$link_target"; then
        verbose "detect_python_binary:skip_rust_symlink path=${am_path} target=${link_target}"
        continue
      fi
      if echo "$link_target" | grep -qiE '(^|/)(python[0-9.]*|venv|\.venv|virtualenv|site-packages)(/|$)|/\.local/lib/python'; then
        PYTHON_BINARY_FOUND=1
        PYTHON_BINARY_PATH="$am_path"
        verbose "detect_python_binary:found symlink_path=${PYTHON_BINARY_PATH}"
        return 0
      fi
    fi

    # Check shebang/content for Python references, but only for text files.
    # Reading compiled binaries into command substitution can emit warnings
    # like "ignored null byte in input" on macOS bash.
    if [ -f "$am_path" ] && [ -r "$am_path" ]; then
      if LC_ALL=C grep -Iq . "$am_path" 2>/dev/null; then
        if head -5 "$am_path" 2>/dev/null | LC_ALL=C grep -qiE "python|#!/.*python"; then
          PYTHON_BINARY_FOUND=1
          PYTHON_BINARY_PATH="$am_path"
          verbose "detect_python_binary:found script_path=${PYTHON_BINARY_PATH}"
          return 0
        fi
      else
        verbose "detect_python_binary:skip_binary path=${am_path}"
      fi
    fi

    # Check if it's in a Python virtualenv or site-packages directory
    if echo "$am_path" | grep -qiE "venv|virtualenv|site-packages|\.local/lib/python"; then
      PYTHON_BINARY_FOUND=1
      PYTHON_BINARY_PATH="$am_path"
      verbose "detect_python_binary:found pythonish_path=${PYTHON_BINARY_PATH}"
      return 0
    fi
  done <<< "$all_am"

  # Also check for python -m mcp_agent_mail availability.
  #
  # Run the probe from `/` so CWD-on-sys.path can't let an unrelated directory
  # (notably the Rust install at $HOME/mcp_agent_mail/) spoof the import via a
  # PEP 420 implicit namespace package. Also require `__file__` — only real,
  # initialized packages set it; namespace packages do not. (#128)
  if command -v python3 >/dev/null 2>&1 && \
     (cd / && python3 -c "import mcp_agent_mail, sys; sys.exit(0 if getattr(mcp_agent_mail, '__file__', None) else 1)") 2>/dev/null; then
    PYTHON_BINARY_FOUND=1
    PYTHON_BINARY_PATH="python3 -m mcp_agent_mail"
    verbose "detect_python_binary:found importable=${PYTHON_BINARY_PATH}"
  elif command -v python >/dev/null 2>&1 && \
       (cd / && python -c "import mcp_agent_mail, sys; sys.exit(0 if getattr(mcp_agent_mail, '__file__', None) else 1)") 2>/dev/null; then
    PYTHON_BINARY_FOUND=1
    PYTHON_BINARY_PATH="python -m mcp_agent_mail"
    verbose "detect_python_binary:found importable=${PYTHON_BINARY_PATH}"
  fi
  if [ "$PYTHON_BINARY_FOUND" -eq 0 ]; then verbose "detect_python_binary:not_found"; fi
}

# Internal FrankenSQLite-backed DB helpers. These intentionally route through
# the freshly installed `am` binary so installer repair logic uses the same
# runtime stack as the shipped product.
installed_am_db_query_scalar() {
  local db_path="$1"
  local sql="$2"
  local cli_bin="${DEST:-}/${BIN_CLI:-am}"

  [ -x "$cli_bin" ] || return 1
  "$cli_bin" tooling db-query --db "$db_path" --sql "$sql" --first 7<&- 8<&-
}

installed_am_db_exec() {
  local db_path="$1"
  local sql="${2:-}"
  local cli_bin="${DEST:-}/${BIN_CLI:-am}"

  [ -x "$cli_bin" ] || return 1
  if [ -n "$sql" ]; then
    "$cli_bin" tooling db-exec --db "$db_path" --sql "$sql" 7<&- 8<&- >/dev/null
  else
    "$cli_bin" tooling db-exec --db "$db_path" 7<&- 8<&- >/dev/null
  fi
}

installed_am_db_backup() {
  local db_path="$1"
  local output_path="$2"
  local cli_bin="${DEST:-}/${BIN_CLI:-am}"

  [ -x "$cli_bin" ] || return 1
  "$cli_bin" tooling db-backup --db "$db_path" --output "$output_path" 7<&- 8<&- >/dev/null
}

# Copy a SQLite database as a consistent snapshot.
# Prefer the FrankenSQLite-backed CLI helper so WAL content is checkpointed
# before copying and the snapshot is coherent.
copy_sqlite_snapshot() {
  local src_db="$1"
  local dest_db="$2"

  rm -f "$dest_db" "${dest_db}-wal" "${dest_db}-shm" 2>/dev/null || true

  if installed_am_db_backup "$src_db" "$dest_db"; then
    return 0
  fi

  warn "FrankenSQLite backup helper unavailable; copying DB file and sidecars directly"
  cp -p "$src_db" "$dest_db"
  [ -f "${src_db}-wal" ] && cp -p "${src_db}-wal" "${dest_db}-wal"
  [ -f "${src_db}-shm" ] && cp -p "${src_db}-shm" "${dest_db}-shm"
}

count_matching_backup_files() {
  local prefix="$1"
  local dir
  local base
  dir=$(dirname "$prefix")
  base=$(basename "$prefix")
  find "$dir" -maxdepth 1 -type f -name "${base}*" 2>/dev/null | wc -l | tr -d ' '
}

extract_migrate_check_format() {
  local output="$1"
  printf "%s\n" "$output" | sed -n 's/^Database format: //p' | head -1
}

strip_wrapping_quotes() {
  local value="${1:-}"
  value="${value%\"}"
  value="${value#\"}"
  value="${value%\'}"
  value="${value#\'}"
  printf '%s\n' "$value"
}

trim_ascii_whitespace() {
  local value="${1:-}"
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  printf '%s\n' "$value"
}

parse_env_assignment_rhs() {
  local raw
  raw=$(trim_ascii_whitespace "${1:-}")

  local out=""
  local quote=""
  local prev=""
  local char=""
  local i=0
  local raw_len=${#raw}

  while [ "$i" -lt "$raw_len" ]; do
    char="${raw:$i:1}"
    if [ -n "$quote" ]; then
      out="${out}${char}"
      if [ "$char" = "$quote" ]; then
        quote=""
      fi
    else
      if [ "$char" = '"' ] || [ "$char" = "'" ]; then
        quote="$char"
        out="${out}${char}"
      elif [ "$char" = "#" ]; then
        if [ -z "$prev" ] || [[ "$prev" =~ [[:space:]] ]]; then
          break
        fi
        out="${out}${char}"
      else
        out="${out}${char}"
      fi
    fi
    prev="$char"
    i=$((i + 1))
  done

  out=$(trim_ascii_whitespace "$out")
  strip_wrapping_quotes "$out"
}

read_env_assignment_value() {
  local file="$1"
  local key="$2"
  local value=""

  [ -f "$file" ] || return 0
  value=$(grep -E "^[[:space:]]*(export[[:space:]]+)?${key}[[:space:]]*=" "$file" 2>/dev/null | tail -1 | sed -E "s/^[[:space:]]*(export[[:space:]]+)?${key}[[:space:]]*=[[:space:]]*//" || true)
  [ -n "$value" ] || return 0
  parse_env_assignment_rhs "$value"
}

# Match the Rust CLI's canonical config.env resolution exactly. Keeping this
# in one helper prevents the installer, migration, and launchd repair paths
# from silently reading $HOME/.config while `am setup` writes under XDG.
rust_config_env_path() {
  local config_home="${XDG_CONFIG_HOME:-}"
  case "$config_home" in
    /*) ;;
    "") ;;
    *)
      verbose "rust_config_env_path:ignore_relative_xdg value=${config_home}"
      config_home=""
      ;;
  esac
  if [ -z "$config_home" ]; then
    case "${HOME:-}" in
      /*) config_home="${HOME}/.config" ;;
      *)
        warn "Cannot resolve an absolute config.env path: HOME is unset or relative."
        return 1
        ;;
    esac
  fi
  printf '%s' "${config_home}/mcp-agent-mail/config.env"
}

python_db_format_needs_import() {
  local format="$1"
  case "$format" in
    TEXT\ timestamps\ \(*|mixed\ format\ \(*) return 0 ;;
    *) return 1 ;;
  esac
}

probe_database_format_with_sqlite() {
  local db_path="$1"
  local saw_integer=0
  local saw_text=0
  local saw_rows=0
  local text_tables=""
  local table=""
  local column=""
  local type_str=""
  local row_present=""
  local type_query=""
  local row_query=""

  [ -f "$db_path" ] || return 1
  installed_am_db_query_scalar "$db_path" "SELECT 1;" >/dev/null 2>&1 || return 1

  while IFS=: read -r table column; do
    installed_am_db_query_scalar "$db_path" "SELECT 1 FROM sqlite_master WHERE type='table' AND name='${table}' LIMIT 1;" >/dev/null 2>&1 || continue
    installed_am_db_query_scalar "$db_path" "SELECT 1 FROM pragma_table_info('${table}') WHERE name='${column}' LIMIT 1;" >/dev/null 2>&1 || continue

    row_query="SELECT 1 FROM ${table} LIMIT 1;"
    row_present=$(installed_am_db_query_scalar "$db_path" "$row_query" 2>/dev/null || true)
    [ -n "$row_present" ] && saw_rows=1

    type_query="SELECT typeof(${column}) FROM ${table} WHERE ${column} IS NOT NULL LIMIT 1;"
    type_str=$(installed_am_db_query_scalar "$db_path" "$type_query" 2>/dev/null || true)
    case "$type_str" in
      integer|real)
        saw_integer=1
        ;;
      text)
        saw_text=1
        case ",${text_tables}," in
          *",${table},"*) ;;
          *) text_tables="${text_tables}${text_tables:+, }${table}" ;;
        esac
        ;;
      *)
        ;;
    esac
  done <<'EOF'
projects:created_at
products:created_at
product_project_links:created_at
agents:inception_ts
agents:last_active_ts
messages:created_ts
message_recipients:read_ts
message_recipients:ack_ts
file_reservations:created_ts
file_reservations:expires_ts
file_reservations:released_ts
agent_links:created_ts
agent_links:updated_ts
agent_links:expires_ts
project_sibling_suggestions:created_ts
project_sibling_suggestions:evaluated_ts
project_sibling_suggestions:confirmed_ts
project_sibling_suggestions:dismissed_ts
EOF

  if [ "$saw_text" -eq 1 ] && [ "$saw_integer" -eq 0 ]; then
    PYTHON_DB_FORMAT="TEXT timestamps (installer fallback, needs migration)"
    return 0
  fi
  if [ "$saw_text" -eq 1 ] && [ "$saw_integer" -eq 1 ]; then
    PYTHON_DB_FORMAT="mixed format (TEXT in: ${text_tables})"
    return 0
  fi
  if [ "$saw_integer" -eq 1 ]; then
    PYTHON_DB_FORMAT="i64 microseconds (installer fallback)"
    return 0
  fi
  if [ "$saw_rows" -eq 1 ]; then
    PYTHON_DB_FORMAT="unknown format: existing rows without readable timestamp columns"
    return 0
  fi

  return 1
}

probe_database_format_with_installed_am() {
  local db_path="$1"
  local cli_bin="${DEST}/${BIN_CLI}"
  local output="" fallback_output="" cli_format=""
  PYTHON_DB_FORMAT=""

  [ -x "$cli_bin" ] || return 1

  if capture_command_with_timeout 5 env AM_INTERFACE_MODE=cli DATABASE_URL="sqlite:///$db_path" "$cli_bin" migrate --check; then
    output="$CAPTURED_CMD_OUTPUT"
  else
    output="$CAPTURED_CMD_OUTPUT"
    verbose "db_probe:primary_nonzero db=${db_path}"
    if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
      verbose "db_probe:primary_timeout db=${db_path}"
    fi
  fi
  PYTHON_DB_FORMAT=$(extract_migrate_check_format "$output")

  if [ -z "$PYTHON_DB_FORMAT" ]; then
    if capture_command_with_timeout 5 env AM_INTERFACE_MODE=cli DATABASE_URL="sqlite+aiosqlite:///$db_path" "$cli_bin" migrate --check; then
      fallback_output="$CAPTURED_CMD_OUTPUT"
    else
      fallback_output="$CAPTURED_CMD_OUTPUT"
      verbose "db_probe:fallback_nonzero db=${db_path}"
      if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
        verbose "db_probe:fallback_timeout db=${db_path}"
      fi
    fi
    if [ -n "$fallback_output" ]; then
      if [ -n "$output" ]; then
        output="${output}"$'\n'"${fallback_output}"
      else
        output="$fallback_output"
      fi
    fi
    PYTHON_DB_FORMAT=$(extract_migrate_check_format "$fallback_output")
  fi

  cli_format="$PYTHON_DB_FORMAT"

  if [ -n "$cli_format" ] && [ "${cli_format#empty database (}" = "$cli_format" ]; then
    verbose "db_probe:format db=${db_path} format=${PYTHON_DB_FORMAT}"
    return 0
  fi

  if probe_database_format_with_sqlite "$db_path"; then
    if [ -n "$cli_format" ] && [ "$cli_format" != "$PYTHON_DB_FORMAT" ]; then
      verbose "db_probe:sqlite_override db=${db_path} cli_format=${cli_format} sqlite_format=${PYTHON_DB_FORMAT}"
    else
      verbose "db_probe:sqlite_format db=${db_path} format=${PYTHON_DB_FORMAT}"
    fi
    return 0
  fi

  if [ -n "$cli_format" ]; then
    PYTHON_DB_FORMAT="$cli_format"
    verbose "db_probe:format db=${db_path} format=${PYTHON_DB_FORMAT}"
    return 0
  fi

  while IFS= read -r line; do
    [ -n "$line" ] && verbose "db_probe:output ${line}"
  done <<< "$output"
  return 1
}

# T1.3: Detect Python virtualenv and git clone
detect_python_installation() {
  verbose "detect_python_installation:start"
  PYTHON_CLONE_FOUND=0
  PYTHON_CLONE_PATH=""
  PYTHON_VENV_PATH=""
  PYTHON_PID=""

  # Check common clone locations
  local candidates=(
    "$HOME/mcp_agent_mail"
    "$HOME/mcp-agent-mail"
    "$HOME/projects/mcp_agent_mail"
    "$HOME/code/mcp_agent_mail"
  )

  # If we found an alias, extract the path from it
  if [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && [ -n "$PYTHON_ALIAS_CONTENT" ]; then
    local alias_payload
    alias_payload="$(python_alias_entry_body 2>/dev/null || true)"
    [ -z "$alias_payload" ] && alias_payload="$PYTHON_ALIAS_CONTENT"
    local alias_path
    # Extract path from patterns like: alias am='cd "/path/to/dir" && ...'
    alias_path=$(printf '%s\n' "$alias_payload" | sed -n "s/.*cd [\"']*\([^\"'&]*\)[\"']*.*/\1/p" | head -1)
    [ -n "$alias_path" ] && candidates+=("$alias_path")
    # Also try: alias am='cd /path/to/dir && ...'
    alias_path=$(printf '%s\n' "$alias_payload" | sed -n 's/.*cd \([^ &"'"'"']*\).*/\1/p' | head -1)
    [ -n "$alias_path" ] && candidates+=("$alias_path")
    # If the helper path itself is referenced directly, infer the clone root from it.
    alias_path=$(printf '%s\n' "$alias_payload" | sed -n "s|.*['\"]\{0,1\}\([^\"'[:space:]]*/scripts/run_server_with_token\\.sh\).*|\1|p" | head -1)
    if [ -n "$alias_path" ]; then
      candidates+=("$(dirname "$(dirname "$alias_path")")")
    fi
  fi

  for dir in "${candidates[@]}"; do
    # Expand ~ if present
    dir="${dir/#\~/$HOME}"
    [ -d "$dir" ] || continue

    # Check for Python mcp_agent_mail markers
    if [ -f "$dir/pyproject.toml" ] && grep -q "mcp.agent.mail\|mcp_agent_mail" "$dir/pyproject.toml" 2>/dev/null; then
      PYTHON_CLONE_FOUND=1
      PYTHON_CLONE_PATH="$dir"
      # Check for virtualenv
      if [ -d "$dir/.venv" ]; then
        PYTHON_VENV_PATH="$dir/.venv"
      elif [ -d "$dir/venv" ]; then
        PYTHON_VENV_PATH="$dir/venv"
      fi
      break
    fi

    # Also check for src/mcp_agent_mail/ (source package layout)
    if [ -d "$dir/src/mcp_agent_mail" ]; then
      PYTHON_CLONE_FOUND=1
      PYTHON_CLONE_PATH="$dir"
      [ -d "$dir/.venv" ] && PYTHON_VENV_PATH="$dir/.venv"
      [ -d "$dir/venv" ] && PYTHON_VENV_PATH="$dir/venv"
      break
    fi
  done

  # Check for running Python server processes
  local pids
  pids=$(pgrep -f "mcp_agent_mail\|mcp.agent.mail" 2>/dev/null | head -5 || true)
  if [ -n "$pids" ]; then
    # Filter to actual Python processes
    while IFS= read -r pid; do
      [ -z "$pid" ] && continue
      local cmdline
      cmdline=$(ps -p "$pid" -o command= 2>/dev/null || true)
      if echo "$cmdline" | grep -qiE "python|uvicorn"; then
        PYTHON_PID="$pid"
        break
      fi
    done <<< "$pids"
  fi

  # Set overall detection flag
  if [ "$PYTHON_ALIAS_FOUND" -eq 1 ] || [ "$PYTHON_BINARY_FOUND" -eq 1 ] || [ "$PYTHON_CLONE_FOUND" -eq 1 ]; then
    PYTHON_DETECTED=1
  fi
  verbose "detect_python_installation:done clone_found=${PYTHON_CLONE_FOUND} clone=${PYTHON_CLONE_PATH:-<none>} venv=${PYTHON_VENV_PATH:-<none>} pid=${PYTHON_PID:-<none>}"
}

# Run all Python detection in sequence
detect_python() {
  verbose "detect_python:start"
  detect_python_alias
  detect_python_binary
  detect_python_installation

  if [ "$PYTHON_DETECTED" -eq 1 ]; then
    info "Existing Python mcp-agent-mail detected"
    [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && info "  Alias: $PYTHON_ALIAS_FILE:$PYTHON_ALIAS_LINE"
    [ "$PYTHON_BINARY_FOUND" -eq 1 ] && info "  Binary: $PYTHON_BINARY_PATH"
    [ "$PYTHON_CLONE_FOUND" -eq 1 ] && info "  Clone: $PYTHON_CLONE_PATH"
    [ -n "$PYTHON_VENV_PATH" ] && info "  Venv: $PYTHON_VENV_PATH"
    [ -n "$PYTHON_PID" ] && info "  Running PID: $PYTHON_PID"
  fi
  verbose "detect_python:done detected=${PYTHON_DETECTED} alias=${PYTHON_ALIAS_FOUND} binary=${PYTHON_BINARY_FOUND} clone=${PYTHON_CLONE_FOUND} pid=${PYTHON_PID:-<none>}"
}

# T1.4: Displace Python alias (comment out with backup)
displace_single_python_alias() {
  [ "$PYTHON_ALIAS_FOUND" -eq 0 ] && return 0

  local rc="$PYTHON_ALIAS_FILE"
  [ -z "$rc" ] && return 0
  [ -f "$rc" ] || return 0
  if [ ! -r "$rc" ]; then
    warn "Cannot read shell config file: $rc"
    return 1
  fi
  if [ ! -w "$rc" ]; then
    warn "Cannot modify shell config file (not writable): $rc"
    return 1
  fi
  local rc_dir
  rc_dir=$(dirname "$rc")
  if [ ! -w "$rc_dir" ]; then
    warn "Cannot write alongside shell config file (directory not writable): $rc_dir"
    return 1
  fi

  # Create timestamped backup
  local timestamp
  timestamp=$(date +%Y%m%d_%H%M%S)
  local backup="${rc}.bak.mcp-agent-mail-${timestamp}-${RANDOM}"
  if ! cp -p "$rc" "$backup"; then
    warn "Failed to create backup before modifying alias file: $backup"
    return 1
  fi
  verbose "displace_python_alias:backup rc=${rc} backup=${backup}"
  info "Backed up $rc -> $backup"

  # Write to a temp file, then atomic rename
  local tmpfile="${rc}.tmp.mcp-agent-mail.$$"

  if [ "$PYTHON_ALIAS_HAS_MARKERS" -eq 1 ]; then
    # Replace the marker block with a commented-out version
    awk -v dest="$DEST" -v date="$(date -u +%Y-%m-%dT%H:%M:%SZ)" '
      /# >>> MCP Agent Mail/ { in_block=1; print "# >>> MCP Agent Mail alias (DISABLED by Rust installer on " date ")"; next }
      /# <<< MCP Agent Mail/ { in_block=0; print "# Rust binary installed at: " dest "/am"; print "# To restore Python version: uncomment the alias line(s) above"; print "# <<< MCP Agent Mail alias (DISABLED)"; next }
      in_block && /^[^#]/ { print "# " $0; next }
      { print }
    ' "$rc" > "$tmpfile"
  else
    # Comment out the bare alias line or function block
    local line_num="$PYTHON_ALIAS_LINE"
    if [ "${PYTHON_ALIAS_KIND:-alias}" = "function" ]; then
      awk -v line="$line_num" -v dest="$DEST" '
        function brace_delta(str,    opens, closes, tmp) {
          tmp=str
          opens=gsub(/\{/, "{", tmp)
          tmp=str
          closes=gsub(/\}/, "}", tmp)
          return opens - closes
        }
        NR < line { print; next }
        NR == line {
          print "# Disabled by mcp-agent-mail Rust installer: " $0
          print "# Rust binary at: " dest "/am"
          in_block=1
          is_fish = ($0 ~ /^[[:space:]]*function am([[:space:]]|$)/ && $0 !~ /\(/ && $0 !~ /\{/)
          if (!is_fish) {
            saw_open = ($0 ~ /\{/)
            depth = brace_delta($0)
            if (saw_open && depth <= 0) {
              in_block=0
            }
          }
          next
        }
        in_block {
          print "# Disabled by mcp-agent-mail Rust installer: " $0
          if (is_fish) {
            if ($0 ~ /^[[:space:]]*end([[:space:]]|$)/) {
              in_block=0
            }
          } else {
            if ($0 ~ /\{/) {
              saw_open=1
            }
            depth += brace_delta($0)
            if (saw_open && depth <= 0) {
              in_block=0
            }
          }
          next
        }
        { print }
      ' "$rc" > "$tmpfile"
    else
      awk -v line="$line_num" -v dest="$DEST" '
        NR == line { print "# Disabled by mcp-agent-mail Rust installer: " $0; print "# Rust binary at: " dest "/am"; next }
        { print }
      ' "$rc" > "$tmpfile"
    fi
  fi

  # Verify the temp file is valid (non-empty, at least as many lines as original)
  local orig_lines new_lines
  orig_lines=$(wc -l < "$rc")
  new_lines=$(wc -l < "$tmpfile")
  if [ "$new_lines" -lt "$orig_lines" ]; then
    warn "Displacement produced fewer lines ($new_lines < $orig_lines); aborting rc modification"
    rm -f "$tmpfile"
    return 1
  fi

  # Preserve original permissions
  chmod --reference="$rc" "$tmpfile" 2>/dev/null || chmod "$(stat -f '%A' "$rc" 2>/dev/null || echo 644)" "$tmpfile" 2>/dev/null || true

  # Atomic rename
  if ! mv "$tmpfile" "$rc"; then
    warn "Failed to atomically replace shell config file: $rc"
    rm -f "$tmpfile" 2>/dev/null || true
    return 1
  fi
  if command -v diff >/dev/null 2>&1; then
    local diff_out
    diff_out=$(diff -u "$backup" "$rc" 2>/dev/null || true)
    if [ -n "$diff_out" ]; then
      while IFS= read -r line; do
        verbose "displace_python_alias:diff ${line}"
      done <<< "$diff_out"
    fi
  fi
  ok "Python alias disabled in $rc"
  ok "Backup at $backup"
}

displace_python_alias() {
  local pass=0
  local max_passes=32
  local displaced=0

  PYTHON_ALIAS_DISPLACED_COUNT=0
  PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE=1

  while [ "$pass" -lt "$max_passes" ]; do
    detect_python_alias
    [ "$PYTHON_ALIAS_FOUND" -eq 1 ] || break

    if ! python_alias_targets_rewritable_helper; then
      PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE=0
    fi

    if ! displace_single_python_alias; then
      warn "Failed to disable one of the detected 'am' alias/function entries."
      break
    fi

    displaced=$((displaced + 1))
    pass=$((pass + 1))
  done

  PYTHON_ALIAS_DISPLACED_COUNT="$displaced"

  detect_python_alias
  if [ "$PYTHON_ALIAS_FOUND" -eq 1 ]; then
    warn "Could not fully disable all 'am' alias/function definitions."
    warn "Remaining entry: ${PYTHON_ALIAS_FILE}:${PYTHON_ALIAS_LINE}"
    return 1
  fi

  if [ "$PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE" -eq 1 ] && \
     { [ "$PYTHON_CLONE_FOUND" -ne 1 ] || [ -z "${PYTHON_CLONE_PATH:-}" ]; }; then
    PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE=0
  fi

  if [ "$PYTHON_ALIAS_DISPLACED_COUNT" -gt 0 ] && [ "$PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE" -eq 0 ]; then
    warn "If this shell already loaded an old 'am' alias/function, clear it now:"
    warn "  unalias am 2>/dev/null || true"
    warn "  unset -f am 2>/dev/null || true"
    warn "  hash -r 2>/dev/null || true"
  fi

  return 0
}

# Displace a legacy am launcher binary/script that appears earlier in PATH
# than the freshly installed Rust binary. This is especially important when a
# Python virtualenv prepends its own `am` script.
displace_python_binary() {
  local candidates=()
  local seen=""
  local displaced_count=0

  if [ "$PYTHON_BINARY_FOUND" -eq 1 ] && [ -n "$PYTHON_BINARY_PATH" ]; then
    case "$PYTHON_BINARY_PATH" in
      python\ *|python3\ *|*"-m mcp_agent_mail"*)
        verbose "displace_python_binary:skip non-file launcher=${PYTHON_BINARY_PATH}"
        ;;
      *)
        candidates+=("$PYTHON_BINARY_PATH")
        ;;
    esac
  fi
  if [ -n "${PYTHON_VENV_PATH:-}" ]; then
    candidates+=("$PYTHON_VENV_PATH/bin/am")
  fi
  if [ "$PYTHON_CLONE_FOUND" -eq 1 ] && [ -n "${PYTHON_CLONE_PATH:-}" ]; then
    candidates+=("$PYTHON_CLONE_PATH/.venv/bin/am")
    candidates+=("$PYTHON_CLONE_PATH/venv/bin/am")
  fi

  # Empty-array expansion aborts under `set -u` on bash 3.2, and candidates
  # is only populated when a legacy Python launcher was detected.
  if [ "${#candidates[@]}" -eq 0 ]; then
    verbose "displace_python_binary:no_candidates"
    return 0
  fi

  local bin_path
  for bin_path in "${candidates[@]}"; do
    [ -n "$bin_path" ] || continue
    case "$seen" in
      *"|$bin_path|"*) continue;;
    esac
    seen="${seen}|${bin_path}|"

    [ "$bin_path" = "$DEST/$BIN_CLI" ] && continue
    [ "$bin_path" = "$DEST/am" ] && continue
    [ -e "$bin_path" ] || continue

    local bin_dir
    bin_dir=$(dirname "$bin_path")
    if [ ! -w "$bin_dir" ] || [ ! -w "$bin_path" ]; then
      warn "Cannot displace legacy am launcher (not writable): $bin_path"
      return 1
    fi

    local timestamp backup tmpfile
    timestamp=$(date +%Y%m%d_%H%M%S)
    backup="${bin_path}.bak.mcp-agent-mail-${timestamp}-${RANDOM}"
    if ! cp -p "$bin_path" "$backup"; then
      warn "Failed to backup legacy am launcher before displacement: $bin_path"
      return 1
    fi

    tmpfile="${bin_path}.tmp.mcp-agent-mail.$$"
    cat > "$tmpfile" <<EOF
#!/usr/bin/env bash
exec "$DEST/$BIN_CLI" "\$@"
EOF
    chmod 0755 "$tmpfile"
    if ! mv "$tmpfile" "$bin_path"; then
      warn "Failed to replace legacy am launcher at: $bin_path"
      rm -f "$tmpfile" 2>/dev/null || true
      return 1
    fi

    ok "Legacy am launcher displaced at $bin_path"
    ok "Backup at $backup"
    displaced_count=$((displaced_count + 1))
  done

  if [ "$displaced_count" -eq 0 ]; then
    verbose "displace_python_binary:no_displacements"
  fi
}

install_legacy_launcher_takeover_shims() {
  LEGACY_LAUNCHER_SHIM_COUNT=0

  [ "$PYTHON_CLONE_FOUND" -eq 1 ] || return 0
  [ -n "${PYTHON_CLONE_PATH:-}" ] || return 0

  local helper_path="${PYTHON_CLONE_PATH}/scripts/run_server_with_token.sh"
  local helper_dir
  helper_dir=$(dirname "$helper_path")

  if [ ! -d "$helper_dir" ]; then
    if ! mkdir -p "$helper_dir"; then
      warn "Failed to create legacy helper directory for current-shell takeover: $helper_dir"
      return 1
    fi
  fi

  if [ -e "$helper_path" ] && [ ! -w "$helper_path" ]; then
    warn "Cannot replace legacy helper launcher (not writable): $helper_path"
    return 1
  fi
  if [ ! -w "$helper_dir" ]; then
    warn "Cannot write legacy helper launcher directory: $helper_dir"
    return 1
  fi

  local timestamp
  timestamp=$(date +%Y%m%d_%H%M%S)
  local backup=""
  if [ -f "$helper_path" ]; then
    backup="${helper_path}.bak.mcp-agent-mail-${timestamp}-${RANDOM}"
    if ! cp -p "$helper_path" "$backup"; then
      warn "Failed to backup legacy helper launcher before takeover: $helper_path"
      return 1
    fi
    info "Backed up legacy helper $helper_path -> $backup"
  fi

  local tmpfile="${helper_path}.tmp.mcp-agent-mail.$$"
cat > "$tmpfile" <<EOF
#!/usr/bin/env bash
set -euo pipefail

AM_RUST_BIN="${DEST}/${BIN_CLI}"
AM_HOME_CONFIG_HOME=""
case "\${HOME:-}" in
  /*) AM_HOME_CONFIG_HOME="\${HOME}/.config" ;;
esac
AM_XDG_CONFIG_HOME="\${XDG_CONFIG_HOME:-}"
case "\$AM_XDG_CONFIG_HOME" in
  /*) ;;
  *)
    if [ -n "\$AM_HOME_CONFIG_HOME" ]; then
      AM_XDG_CONFIG_HOME="\$AM_HOME_CONFIG_HOME"
    else
        printf '%s\n' "Cannot resolve an absolute Agent Mail config.env path." >&2
        exit 1
    fi
    ;;
esac
AM_RUST_ENV_FILE_DEFAULT="\${AM_XDG_CONFIG_HOME}/mcp-agent-mail/config.env"
AM_RUST_ENV_FILE="\${AM_RUST_ENV_FILE:-\$AM_RUST_ENV_FILE_DEFAULT}"
if [ ! -f "\$AM_RUST_ENV_FILE" ] && [ -f "\${AM_XDG_CONFIG_HOME}/mcp-agent-mail/.env" ]; then
  AM_RUST_ENV_FILE="\${AM_XDG_CONFIG_HOME}/mcp-agent-mail/.env"
fi
if [ ! -f "\$AM_RUST_ENV_FILE" ] && [ -n "\$AM_HOME_CONFIG_HOME" ] && [ -f "\${AM_HOME_CONFIG_HOME}/mcp-agent-mail/config.env" ]; then
  AM_RUST_ENV_FILE="\${AM_HOME_CONFIG_HOME}/mcp-agent-mail/config.env"
fi
if [ ! -f "\$AM_RUST_ENV_FILE" ] && [ -n "\$AM_HOME_CONFIG_HOME" ] && [ -f "\${AM_HOME_CONFIG_HOME}/mcp-agent-mail/.env" ]; then
  AM_RUST_ENV_FILE="\${AM_HOME_CONFIG_HOME}/mcp-agent-mail/.env"
fi

trim_ascii_whitespace() {
  local value="\${1:-}"
  value="\${value#\"\${value%%[![:space:]]*}\"}"
  value="\${value%\"\${value##*[![:space:]]}\"}"
  printf '%s\n' "\$value"
}

load_env_key() {
  local key="\$1"
  [ -f "\$AM_RUST_ENV_FILE" ] || return 0

  local raw
  raw=\$(grep -E "^[[:space:]]*(export[[:space:]]+)?\${key}[[:space:]]*=" "\$AM_RUST_ENV_FILE" 2>/dev/null | tail -1 | sed -E "s/^[[:space:]]*(export[[:space:]]+)?\${key}[[:space:]]*=[[:space:]]*//" || true)
  [ -n "\$raw" ] || return 0

  raw=\$(trim_ascii_whitespace "\$raw")
  local parsed="" quote="" prev="" char=""
  local raw_len=\${#raw}
  local i=0
  while [ "\$i" -lt "\$raw_len" ]; do
    char="\${raw:\$i:1}"
    if [ -n "\$quote" ]; then
      parsed="\${parsed}\${char}"
      if [ "\$char" = "\$quote" ]; then
        quote=""
      fi
    else
      if [ "\$char" = '"' ] || [ "\$char" = "'" ]; then
        quote="\$char"
        parsed="\${parsed}\${char}"
      elif [ "\$char" = "#" ]; then
        if [ -z "\$prev" ] || [[ "\$prev" =~ [[:space:]] ]]; then
          break
        fi
        parsed="\${parsed}\${char}"
      else
        parsed="\${parsed}\${char}"
      fi
    fi
    prev="\$char"
    i=\$((i + 1))
  done

  raw=\$(trim_ascii_whitespace "\$parsed")
  raw="\${raw%\"}"
  raw="\${raw#\"}"
  raw="\${raw%\\'}"
  raw="\${raw#\\'}"
  export "\${key}=\${raw}"
}

for key in DATABASE_URL STORAGE_ROOT HTTP_HOST HTTP_PORT HTTP_PATH HTTP_BEARER_TOKEN TUI_ENABLED LLM_ENABLED LLM_DEFAULT_MODEL WORKTREES_ENABLED; do
  load_env_key "\$key"
done

if [ ! -x "\$AM_RUST_BIN" ]; then
  echo "mcp-agent-mail Rust CLI not found at \$AM_RUST_BIN" >&2
  exit 1
fi

exec "\$AM_RUST_BIN" "\$@"
EOF
  chmod 0755 "$tmpfile"
  if ! mv "$tmpfile" "$helper_path"; then
    warn "Failed to install legacy helper takeover shim at: $helper_path"
    rm -f "$tmpfile" 2>/dev/null || true
    return 1
  fi

  ok "Legacy helper now hands off to Rust at $helper_path"
  [ -n "$backup" ] && ok "Backup at $backup"
  LEGACY_LAUNCHER_SHIM_COUNT=1
  return 0
}

# T1.5: Stop running Python server processes
stop_python_server() {
  # Stop any Python systemd user service for mcp_agent_mail first
  # (cron-launched or systemd-managed Python servers will respawn if not disabled)
  # GH#243: scratch/non-default installs and --no-service must not touch
  # systemd units at all, including legacy Python ones.
  if service_management_allowed; then
    local py_service_names=("mcp-agent-mail-python" "mcp_agent_mail" "agent-mail-python")
    for svc in "${py_service_names[@]}"; do
      if systemctl --user is-active "$svc" &>/dev/null 2>&1; then
        info "Stopping Python systemd service: $svc"
        systemctl --user stop "$svc" 2>/dev/null || true
        systemctl --user disable "$svc" 2>/dev/null || true
      fi
    done
  else
    info "Skipping Python systemd service stop/disable: ${SERVICE_MANAGEMENT_SKIP_REASON}"
  fi

  # Also remove any crontab entries that start the Python server
  if command -v crontab &>/dev/null; then
    local cron_before cron_after
    cron_before=$(crontab -l 2>/dev/null || true)
    if echo "$cron_before" | grep -qE "mcp_agent_mail.*serve|run_server_with_token"; then
      cron_after=$(echo "$cron_before" | grep -vE "mcp_agent_mail.*serve|run_server_with_token")
      echo "$cron_after" | crontab - 2>/dev/null || true
      ok "Removed Python mcp_agent_mail crontab entries"
    fi
  fi

  # Kill all Python mcp_agent_mail processes, not just the single detected PID
  local killed_any=0
  local all_py_pids
  all_py_pids=$(pgrep -f "mcp_agent_mail|mcp.agent.mail" 2>/dev/null || true)
  if [ -n "$all_py_pids" ]; then
    while IFS= read -r pid; do
      [ -z "$pid" ] && continue
      local cmdline
      cmdline=$(ps -p "$pid" -o command= 2>/dev/null || true)
      if echo "$cmdline" | grep -qiE "python|uvicorn"; then
        info "Stopping Python mcp-agent-mail process (PID $pid)"
        kill "$pid" 2>/dev/null || true
        killed_any=1
      fi
    done <<< "$all_py_pids"

    if [ "$killed_any" -eq 1 ]; then
      # Wait up to 5 seconds for graceful shutdown
      local waited=0
      while [ "$waited" -lt 5 ]; do
        local still_running=0
        while IFS= read -r pid; do
          [ -z "$pid" ] && continue
          local cmdline
          cmdline=$(ps -p "$pid" -o command= 2>/dev/null || true)
          if echo "$cmdline" | grep -qiE "python|uvicorn" && kill -0 "$pid" 2>/dev/null; then
            still_running=1
            break
          fi
        done <<< "$all_py_pids"
        [ "$still_running" -eq 0 ] && break
        sleep 1
        waited=$((waited + 1))
      done

      # Force-kill any survivors
      while IFS= read -r pid; do
        [ -z "$pid" ] && continue
        if kill -0 "$pid" 2>/dev/null; then
          local cmdline
          cmdline=$(ps -p "$pid" -o command= 2>/dev/null || true)
          if echo "$cmdline" | grep -qiE "python|uvicorn"; then
            warn "Force-killing Python server (PID $pid)"
            kill -9 "$pid" 2>/dev/null || true
          fi
        fi
      done <<< "$all_py_pids"
    fi
  fi

  # Also handle the single detected PID if it wasn't caught above
  if [ -n "$PYTHON_PID" ] && kill -0 "$PYTHON_PID" 2>/dev/null; then
    info "Stopping Python mcp-agent-mail server (PID $PYTHON_PID)"
    kill "$PYTHON_PID" 2>/dev/null || true
    killed_any=1
    local waited=0
    while [ "$waited" -lt 5 ] && kill -0 "$PYTHON_PID" 2>/dev/null; do
      sleep 1
      waited=$((waited + 1))
    done
    if kill -0 "$PYTHON_PID" 2>/dev/null; then
      warn "Python server did not stop gracefully; sending SIGKILL"
      kill -9 "$PYTHON_PID" 2>/dev/null || true
      sleep 1
    fi
  fi

  # Verify port 8765 is free (only check for Python processes, never kill Rust)
  if command -v ss &>/dev/null; then
    local port_holder
    port_holder=$(ss -tlnp 2>/dev/null | grep ":8765 " || true)
    if echo "$port_holder" | grep -qiE "python|uvicorn"; then
      local holder_pid
      holder_pid=$(echo "$port_holder" | grep -oE 'pid=[0-9]+' | head -1 | cut -d= -f2)
      if [ -n "$holder_pid" ]; then
        warn "Port 8765 still held by Python process (PID $holder_pid); force-killing"
        kill -9 "$holder_pid" 2>/dev/null || true
        killed_any=1
        sleep 1
      fi
    fi
  fi

  if [ "${killed_any:-0}" -eq 1 ]; then
    ok "Python server stopped"
  else
    verbose "stop_python_server:no_python_processes_found"
  fi
}

# T5.2: Resolve database path differences between Python and Rust
# Python stores DB at clone_dir/storage.sqlite3 (via cd in alias)
# Rust resolves via DATABASE_URL (default: ./storage.sqlite3 relative to CWD)
# or STORAGE_ROOT (default: ~/.mcp_agent_mail_git_mailbox_repo)
resolve_database_path() {
  PYTHON_DB_FOUND=0
  PYTHON_DB_PATH=""
  PYTHON_DB_FORMAT=""
  RUST_STORAGE_ROOT="${STORAGE_ROOT:-$HOME/.mcp_agent_mail_git_mailbox_repo}"
  RUST_DB_PATH=""

  # If a Rust config already exists, prefer its DB/storage target so import
  # lands where `am` will actually read after installation.
  local rust_env
  rust_env="$(rust_config_env_path)"
  if [ -f "$rust_env" ]; then
    local cfg_db_url cfg_db_path cfg_storage_root
    cfg_db_url=$(read_env_assignment_value "$rust_env" "DATABASE_URL")
    if [ -n "$cfg_db_url" ]; then
      cfg_db_path=$(echo "$cfg_db_url" | sed -n 's|^sqlite[^:]*:///||p')
      cfg_db_path="${cfg_db_path/#\~/$HOME}"
      if [ -n "$cfg_db_path" ] && [ "$cfg_db_path" != ":memory:" ] && [ "$cfg_db_path" != "/:memory:" ]; then
        case "$cfg_db_path" in
          /*) RUST_DB_PATH="$cfg_db_path";;
        esac
      fi
    fi
    if [ -z "$RUST_DB_PATH" ]; then
      cfg_storage_root=$(read_env_assignment_value "$rust_env" "STORAGE_ROOT")
      if [ -n "$cfg_storage_root" ]; then
        cfg_storage_root="${cfg_storage_root/#\~/$HOME}"
        case "$cfg_storage_root" in
          /*) RUST_STORAGE_ROOT="$cfg_storage_root";;
        esac
      fi
    fi
  fi
  [ -z "$RUST_DB_PATH" ] && RUST_DB_PATH="$RUST_STORAGE_ROOT/storage.sqlite3"
  RUST_STORAGE_ROOT="$(dirname "$RUST_DB_PATH")"

  # Candidate paths where Python might have stored the database
  local candidates=()

  # 1. Check the Python clone directory (most common)
  if [ "$PYTHON_CLONE_FOUND" -eq 1 ] && [ -n "$PYTHON_CLONE_PATH" ]; then
    candidates+=("$PYTHON_CLONE_PATH/storage.sqlite3")
    candidates+=("$PYTHON_CLONE_PATH/db/storage.sqlite3")
  fi

  # 2. Common Python default locations
  candidates+=(
    "$HOME/mcp_agent_mail/storage.sqlite3"
    "$HOME/mcp-agent-mail/storage.sqlite3"
    "$HOME/projects/mcp_agent_mail/storage.sqlite3"
    "$HOME/code/mcp_agent_mail/storage.sqlite3"
  )

  # 3. Check CWD (Python might have been started from a project dir)
  candidates+=("./storage.sqlite3")

  # 4. Extract path from DATABASE_URL env var if set
  if [ -n "${DATABASE_URL:-}" ]; then
    local url_path
    # Strip protocol prefix: sqlite+aiosqlite:///./path -> ./path
    url_path=$(echo "$DATABASE_URL" | sed -n 's|^sqlite[^:]*:///||p')
    [ -n "$url_path" ] && candidates+=("$url_path")
  fi

  # 5. Check .env files in common locations for DATABASE_URL
  local env_files=(
    "$HOME/mcp_agent_mail/.env"
    "$HOME/mcp-agent-mail/.env"
    "$HOME/.mcp_agent_mail/.env"
    "$HOME/.env"
  )
  [ "$PYTHON_CLONE_FOUND" -eq 1 ] && [ -n "$PYTHON_CLONE_PATH" ] && env_files+=("$PYTHON_CLONE_PATH/.env")

  for env_file in "${env_files[@]}"; do
    if [ -f "$env_file" ]; then
      local db_url
      db_url=$(read_env_assignment_value "$env_file" "DATABASE_URL")
      if [ -n "$db_url" ]; then
        local env_path
        env_path=$(echo "$db_url" | sed -n 's|^sqlite[^:]*:///||p')
        [ -n "$env_path" ] && candidates+=("$env_path")
      fi
    fi
  done

  # Deduplicate and check each candidate
  local seen=""
  for candidate in "${candidates[@]}"; do
    # Expand ~ if present
    candidate="${candidate/#\~/$HOME}"
    # Skip if already checked
    case "$seen" in
      *"|$candidate|"*) continue;;
    esac
    seen="${seen}|${candidate}|"

    if [ -f "$candidate" ] && [ -s "$candidate" ]; then
      # Verify it's actually a SQLite file
      local magic
      magic=$(head -c 16 "$candidate" 2>/dev/null | strings 2>/dev/null | head -1)
      if echo "$magic" | grep -q "SQLite format"; then
        if ! probe_database_format_with_installed_am "$candidate"; then
          warn "Skipping automatic database import from $candidate because the installed Rust CLI could not determine its timestamp format safely."
          continue
        fi
        case "$PYTHON_DB_FORMAT" in
          TEXT\ timestamps\ \(*|mixed\ format\ \(*|i64\ microseconds\ \(*)
            PYTHON_DB_FOUND=1
            PYTHON_DB_PATH="$candidate"
            break
            ;;
          empty\ database\ \(*)
            verbose "resolve_database_path:skip_non_migratable candidate=${candidate} format=${PYTHON_DB_FORMAT}"
            ;;
          *)
            warn "Skipping automatic database import from $candidate because the detected format is '${PYTHON_DB_FORMAT}'."
            ;;
        esac
      fi
    fi
  done

  if [ "$PYTHON_DB_FOUND" -eq 0 ]; then
    if [ "$PYTHON_DETECTED" -eq 1 ]; then
      info "No legacy Python database snapshot found for automatic takeover"
    fi
    return 0
  fi

  info "Found Python database at: $PYTHON_DB_PATH"
  info "Detected database format: $PYTHON_DB_FORMAT"

  # Determine if the DB is already in the Rust storage root
  local rust_db="$RUST_DB_PATH"
  local abs_python_db
  abs_python_db=$(cd "$(dirname "$PYTHON_DB_PATH")" 2>/dev/null && echo "$(pwd)/$(basename "$PYTHON_DB_PATH")")
  local abs_rust_db
  abs_rust_db=$(cd "$(dirname "$rust_db")" 2>/dev/null && echo "$(pwd)/$(basename "$rust_db")" 2>/dev/null || echo "$rust_db")

  if [ "$abs_python_db" = "$abs_rust_db" ]; then
    if python_db_format_needs_import "$PYTHON_DB_FORMAT"; then
      info "Legacy Python database is already at the Rust storage location"
      export DATABASE_URL="sqlite+aiosqlite:///$rust_db"
      PYTHON_DB_MIGRATED_PATH="$rust_db"
    else
      info "Database at the Rust storage location does not require migration"
    fi
    return 0
  fi

  # Copy the Python DB to the Rust storage root (don't move — safer)
  mkdir -p "$RUST_STORAGE_ROOT"

  if [ -f "$rust_db" ] && [ -s "$rust_db" ]; then
    # CRITICAL: Before overwriting the Rust DB, check if it is already in i64
    # (integer) timestamp format. If so, the migration was already done on a
    # previous run and we must NOT overwrite the live Rust database with the
    # stale Python snapshot — that would lose all data added since migration.
    local rust_db_format_check=""
    local _saved_python_db_format="$PYTHON_DB_FORMAT"
    if probe_database_format_with_sqlite "$rust_db" 2>/dev/null; then
      rust_db_format_check="$PYTHON_DB_FORMAT"
    elif probe_database_format_with_installed_am "$rust_db" 2>/dev/null; then
      rust_db_format_check="$PYTHON_DB_FORMAT"
    fi
    # Restore PYTHON_DB_FORMAT — the probes above clobber this global
    PYTHON_DB_FORMAT="$_saved_python_db_format"
    verbose "resolve_database_path:rust_db_format format='${rust_db_format_check}'"

    case "$rust_db_format_check" in
      i64\ microseconds\ *)
        info "Rust database already contains i64 timestamps — migration was already completed."
        info "Skipping Python database import to preserve existing Rust data."
        # Write the migration marker if it doesn't exist yet (retroactive)
        if [ ! -f "${PYTHON_MIGRATION_MARKER:-$HOME/.config/mcp-agent-mail/.python-migration-complete}" ]; then
          local _marker="${PYTHON_MIGRATION_MARKER:-$HOME/.config/mcp-agent-mail/.python-migration-complete}"
          mkdir -p "$(dirname "$_marker")" 2>/dev/null || true
          printf 'migrated_at=%s\nrust_db=%s\nnote=retroactive marker from resolve_database_path\n' \
            "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$rust_db" \
            > "$_marker" 2>/dev/null || true
        fi
        return 0
        ;;
      TEXT\ timestamps\ *|mixed\ format\ *)
        # Rust DB has TEXT timestamps — it needs migration, proceed with overwrite
        verbose "resolve_database_path:rust_db_needs_migration format='${rust_db_format_check}'"
        ;;
      "")
        # Could not determine Rust DB format (corrupt or locked).
        # SAFE DEFAULT: do NOT overwrite a database we can't read — it may contain
        # valuable data that just needs repair. Let `am doctor` handle recovery.
        warn "Cannot determine format of existing Rust database at $rust_db"
        warn "Skipping Python database import to avoid overwriting potentially recoverable data."
        warn "Run 'am doctor repair' or 'am doctor reconstruct' to fix the database."
        return 0
        ;;
      *)
        # Unknown format — also don't overwrite
        warn "Unexpected Rust database format: ${rust_db_format_check}"
        warn "Skipping Python database import to preserve existing data."
        return 0
        ;;
    esac

    # Check disk space before creating backup + copy (need ~3x the DB size)
    local python_db_size_kb=0
    local rust_db_size_kb=0
    if command -v du >/dev/null 2>&1; then
      python_db_size_kb=$(du -k "$PYTHON_DB_PATH" 2>/dev/null | awk '{print $1}')
      rust_db_size_kb=$(du -k "$rust_db" 2>/dev/null | awk '{print $1}')
    fi
    local needed_kb=$(( (python_db_size_kb + rust_db_size_kb) * 3 ))
    if [ "$needed_kb" -gt 0 ] && command -v df >/dev/null 2>&1; then
      local avail_kb
      avail_kb=$(df -Pk "$RUST_STORAGE_ROOT" 2>/dev/null | awk 'NR==2 {print $4}')
      if [ -n "$avail_kb" ] && [ "$avail_kb" -lt "$needed_kb" ]; then
        local needed_mb=$(( needed_kb / 1024 ))
        local avail_mb=$(( avail_kb / 1024 ))
        warn "Insufficient disk space for database migration."
        warn "  Need ~${needed_mb}MB, have ${avail_mb}MB free."
        warn "  Free disk space and re-run the installer."
        warn "Skipping database import to avoid filling disk."
        return 0
      fi
    fi

    # Cap backup count: don't create more than 3 pre-python-import backups
    local existing_import_backups=0
    existing_import_backups=$(count_matching_backup_files "${rust_db}.pre-python-import-")
    if [ "$existing_import_backups" -ge 3 ]; then
      warn "Already ${existing_import_backups} pre-python-import backups exist. Skipping backup creation."
      warn "Old backup files match ${rust_db}.pre-python-import-*; review them before removing anything manually."
    else
      local rust_backup_ts rust_backup
      rust_backup_ts=$(date -u +%Y%m%dT%H%M%SZ)
      rust_backup="${rust_db}.pre-python-import-${rust_backup_ts}"
      copy_sqlite_snapshot "$rust_db" "$rust_backup"
      ok "Backed up existing Rust database to $rust_backup"
    fi

    copy_sqlite_snapshot "$PYTHON_DB_PATH" "$rust_db"
    ok "Replaced Rust database with Python snapshot at $rust_db"
    export DATABASE_URL="sqlite+aiosqlite:///$rust_db"
    PYTHON_DB_MIGRATED_PATH="$rust_db"
    return 0
  fi

  # Check disk space before copying (need ~2x the Python DB size)
  local python_db_size_kb=0
  if command -v du >/dev/null 2>&1; then
    python_db_size_kb=$(du -k "$PYTHON_DB_PATH" 2>/dev/null | awk '{print $1}')
  fi
  local needed_kb=$(( python_db_size_kb * 2 ))
  if [ "$needed_kb" -gt 0 ] && command -v df >/dev/null 2>&1; then
    local avail_kb
    avail_kb=$(df -Pk "$RUST_STORAGE_ROOT" 2>/dev/null | awk 'NR==2 {print $4}')
    if [ -n "$avail_kb" ] && [ "$avail_kb" -lt "$needed_kb" ]; then
      local needed_mb=$(( needed_kb / 1024 ))
      local avail_mb=$(( avail_kb / 1024 ))
      warn "Insufficient disk space for database copy (need ~${needed_mb}MB, have ${avail_mb}MB)."
      warn "Skipping database import."
      return 0
    fi
  fi

  copy_sqlite_snapshot "$PYTHON_DB_PATH" "$rust_db"
  ok "Copied Python database to $rust_db"

  # Set DATABASE_URL so Rust binary finds it
  export DATABASE_URL="sqlite+aiosqlite:///$rust_db"
  PYTHON_DB_MIGRATED_PATH="$rust_db"
}

# T5.3: Migrate .env configuration from Python to Rust
# Python .env may live in clone dir or storage root. Rust reads the same
# env vars but DATABASE_URL format differs (no aiosqlite prefix).
git_authority_probe() (
  # Discovery-affecting Git variables belong to the caller's repository, not
  # to this destination-path authority check. Leaving them set can hide a
  # target worktree/bare repository or redirect the probe to unrelated state.
  unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_CEILING_DIRECTORIES \
    GIT_DISCOVERY_ACROSS_FILESYSTEM GIT_PREFIX
  LC_ALL=C command git "$@"
)

git_worktree_root_for_path() {
  local candidate="$1"
  local cursor="$candidate"
  local root="" bare=""

  [ -n "$candidate" ] || return 2
  command -v git >/dev/null 2>&1 || return 2

  # Git needs an existing directory. Walk to the deepest existing ancestor so
  # a not-yet-created config below HOME still inherits that ancestor's worktree
  # authority. A dangling/non-directory leaf is governed by its parent.
  while [ ! -e "$cursor" ] && [ ! -L "$cursor" ]; do
    local parent
    parent=$(dirname "$cursor")
    [ "$parent" != "$cursor" ] || break
    cursor="$parent"
  done
  if [ ! -d "$cursor" ]; then
    cursor=$(dirname "$cursor")
  fi
  [ -d "$cursor" ] && [ -r "$cursor" ] && [ -x "$cursor" ] || return 2

  if root=$(git_authority_probe -C "$cursor" rev-parse --show-toplevel 2>/dev/null || exit "$?"); then
    [ -n "$root" ] && [ -d "$root" ] || return 2
    printf '%s' "$root"
    return 0
  fi

  # A bare repository is also an unsafe destination for token material even
  # though it has no worktree root.
  bare=$(git_authority_probe -C "$cursor" rev-parse --is-bare-repository 2>/dev/null || true)
  if [ "$bare" = "true" ]; then
    return 2
  fi

  # A failed Git probe is an ordinary "not in a worktree" only when no parent
  # advertises Git metadata. If metadata exists but Git could not resolve it
  # (for example because of ownership or permissions), authority is
  # indeterminate and secret migration must stop.
  local parent
  while :; do
    if [ -e "$cursor/.git" ] || [ -L "$cursor/.git" ]; then
      return 2
    fi
    parent=$(dirname "$cursor")
    [ "$parent" != "$cursor" ] || break
    cursor="$parent"
  done
  return 1
}

token_env_targets_outside_git_worktrees() {
  local canonical_env="$1"
  local compatibility_env="$2"
  local target
  local worktree_root
  local worktree_rc

  for target in "$canonical_env" "$compatibility_env"; do
    if worktree_root=$(git_worktree_root_for_path "$target" || exit "$?"); then
      warn "Refusing to write a token-bearing env file inside a Git worktree: $target"
      warn "Destination worktree: $worktree_root"
      warn "Move HOME/config outside every checkout, then rerun the installer; no env migration bytes were written."
      return 1
    else
      worktree_rc=$?
    fi
    if [ "$worktree_rc" -ne 1 ]; then
      warn "Cannot establish Git authority for token-bearing env target: $target"
      return 1
    fi
  done
  return 0
}

# Return a mutation-sensitive identity for a regular, non-symlink file. The
# checksum closes the same-size/same-mtime gap left by metadata alone; callers
# compare the identity immediately before and after a copy or atomic replace.
private_file_identity() {
  local path="$1"
  local metadata
  local checksum

  [ -f "$path" ] && [ ! -L "$path" ] || return 1
  if metadata=$(stat -f '%d:%i:%z:%m:%c:%l' "$path" 2>/dev/null); then
    :
  elif metadata=$(stat -c '%d:%i:%s:%Y:%Z:%h' "$path" 2>/dev/null); then
    :
  else
    return 1
  fi
  checksum=$(cksum < "$path") || return 1
  printf '%s:%s' "$metadata" "$checksum"
}

private_file_link_count() {
  local path="$1"
  local links
  # Branch, never concatenate: on GNU coreutils the BSD probe prints a
  # filesystem-status block to stdout and still exits nonzero (its format
  # word is parsed as a missing operand), so an `A || B` capture would yield
  # a multi-line value that can never equal a single link count.
  if links=$(stat -f '%l' "$path" 2>/dev/null); then
    printf '%s' "$links"
  elif links=$(stat -c '%h' "$path" 2>/dev/null); then
    printf '%s' "$links"
  else
    return 1
  fi
}

# Return one no-follow stat identity only for a mode-0600 regular file with a
# single link. Including device and inode lets the atomic writer prove that the
# file published by rename is the exact tempfile it validated beforehand. Both
# BSD and GNU stat inspect the directory entry itself unless explicitly asked
# to dereference it, so a swapped symlink fails the type check instead of being
# followed.
private_file_security_identity() {
  local path="$1"
  local metadata

  if metadata=$(LC_ALL=C stat -f '%d:%i:%Lp:%l:%HT' "$path" 2>/dev/null); then
    case "$metadata" in
      *:600:1:Regular\ File)
        printf '%s:regular' "${metadata%:*}"
        return 0
        ;;
    esac
  elif metadata=$(LC_ALL=C stat -c '%d:%i:%a:%h:%F' "$path" 2>/dev/null); then
    case "$metadata" in
      *:600:1:regular*file)
        # GNU stat distinguishes an empty regular file from a non-empty one in
        # %F. Normalize that descriptive suffix after validating the type so
        # writing content does not spuriously look like an inode change.
        printf '%s:regular' "${metadata%:*}"
        return 0
        ;;
    esac
  fi
  return 1
}

ensure_private_file_target_path() {
  local path="$1"
  local label="$2"
  local previous_umask
  local rc

  previous_umask=$(umask)
  umask 077
  if ensure_real_file_target_path "$path" "$label"; then
    rc=0
  else
    rc=$?
  fi
  umask "$previous_umask"
  return "$rc"
}

# Create a mode-0600, same-directory temporary file with an unpredictable
# name, verify that neither it nor the destination changed underneath us, and
# atomically rename it into place. Failure leaves the private temporary file
# for diagnosis; this installer never deletes it.
write_private_file_atomic() {
  local path="$1"
  local label="$2"
  local previous_umask
  local target_existed=0
  local target_identity=""
  local current_identity=""
  local tmpfile=""
  local tmp_security_identity=""
  local published_security_identity=""

  ensure_private_file_target_path "$path" "$label" || return 1
  if [ -e "$path" ] || [ -L "$path" ]; then
    target_existed=1
    target_identity=$(private_file_identity "$path") || {
      warn "$label is not a stable regular file; refusing to replace it: $path"
      return 1
    }
  fi

  previous_umask=$(umask)
  umask 077
  tmpfile=$(mktemp "${path}.tmp.mcp-agent-mail.XXXXXX") || {
    umask "$previous_umask"
    warn "Could not create a private temporary file for $label: $path"
    return 1
  }
  tmp_security_identity=$(private_file_security_identity "$tmpfile") || {
    umask "$previous_umask"
    warn "Private temporary-file validation failed for $label: $tmpfile"
    return 1
  }
  if ! command cat > "$tmpfile"; then
    umask "$previous_umask"
    warn "Could not write private temporary file for $label: $tmpfile"
    return 1
  fi
  sync "$tmpfile" 2>/dev/null || sync 2>/dev/null || true

  if ! ensure_private_file_target_path "$path" "$label"; then
    umask "$previous_umask"
    return 1
  fi
  if [ "$target_existed" -eq 1 ]; then
    current_identity=$(private_file_identity "$path") || {
      umask "$previous_umask"
      warn "$label changed type before replacement; refusing to continue: $path"
      return 1
    }
    if [ "$current_identity" != "$target_identity" ]; then
      umask "$previous_umask"
      warn "$label changed while its replacement was prepared; refusing to clobber it: $path"
      return 1
    fi
  elif [ -e "$path" ] || [ -L "$path" ]; then
    umask "$previous_umask"
    warn "$label appeared while its replacement was prepared; refusing to clobber it: $path"
    return 1
  fi
  current_identity=$(private_file_security_identity "$tmpfile") || {
    umask "$previous_umask"
    warn "Private temporary file changed before replacement: $tmpfile"
    return 1
  }
  if [ "$current_identity" != "$tmp_security_identity" ]; then
    umask "$previous_umask"
    warn "Private temporary file identity changed before replacement: $tmpfile"
    return 1
  fi
  if ! mv -f "$tmpfile" "$path"; then
    umask "$previous_umask"
    warn "Could not atomically replace $label: $path"
    return 1
  fi
  published_security_identity=$(private_file_security_identity "$path") || {
    umask "$previous_umask"
    warn "Published $label is not a mode-600, single-link regular file: $path"
    return 1
  }
  if [ "$published_security_identity" != "$tmp_security_identity" ]; then
    umask "$previous_umask"
    warn "Published $label is not the validated private temporary file: $path"
    return 1
  fi
  umask "$previous_umask"
  return 0
}

PRIVATE_BACKUP_PATH=""
backup_envfile_if_present() {
  local path="$1"
  local label="$2"
  local previous_umask
  local before_identity
  local after_identity
  local backup

  PRIVATE_BACKUP_PATH=""
  [ -e "$path" ] || [ -L "$path" ] || return 0
  ensure_private_file_target_path "$path" "$label" || return 1
  before_identity=$(private_file_identity "$path") || {
    warn "$label is not a stable regular file; refusing to back it up: $path"
    return 1
  }

  previous_umask=$(umask)
  umask 077
  backup=$(mktemp "${path}.bak.mcp-agent-mail.XXXXXX") || {
    umask "$previous_umask"
    warn "Could not create a private backup for $label: $path"
    return 1
  }
  if ! chmod 600 "$backup" \
    || [ -L "$backup" ] \
    || [ ! -f "$backup" ] \
    || [ "$(private_file_link_count "$backup")" != "1" ]; then
    umask "$previous_umask"
    warn "Private backup validation failed for $label: $backup"
    return 1
  fi
  if ! command cat "$path" > "$backup"; then
    umask "$previous_umask"
    warn "Could not back up $label: $path"
    return 1
  fi
  sync "$backup" 2>/dev/null || sync 2>/dev/null || true
  after_identity=$(private_file_identity "$path") || {
    umask "$previous_umask"
    warn "$label changed type while it was backed up: $path"
    return 1
  }
  if [ "$after_identity" != "$before_identity" ] \
    || ! cmp -s "$path" "$backup"; then
    umask "$previous_umask"
    warn "$label changed while it was backed up; refusing to continue: $path"
    return 1
  fi
  umask "$previous_umask"
  PRIVATE_BACKUP_PATH="$backup"
  info "Backed up $path -> $backup"
  return 0
}

migrate_env_config() {
  [ -z "${RUST_STORAGE_ROOT:-}" ] && RUST_STORAGE_ROOT="${STORAGE_ROOT:-$HOME/.mcp_agent_mail_git_mailbox_repo}"
  [ -z "${RUST_DB_PATH:-}" ] && RUST_DB_PATH="$RUST_STORAGE_ROOT/storage.sqlite3"

  # Find Python .env file
  local env_file=""
  local candidates=()
  [ "$PYTHON_CLONE_FOUND" -eq 1 ] && [ -n "$PYTHON_CLONE_PATH" ] && candidates+=("$PYTHON_CLONE_PATH/.env")
  candidates+=(
    "$HOME/mcp_agent_mail/.env"
    "$HOME/mcp-agent-mail/.env"
    "$HOME/.mcp_agent_mail/.env"
  )

  for f in "${candidates[@]}"; do
    if [ -f "$f" ]; then
      env_file="$f"
      break
    fi
  done

  # Rust config location
  local rust_env
  rust_env="$(rust_config_env_path)"
  local rust_config_dir
  rust_config_dir="$(dirname "$rust_env")"
  local rust_env_compat="$rust_config_dir/.env"
  # This check precedes directory creation, backups, temp files, and both
  # final writes. Every artifact produced below is a sibling of one of these
  # two targets, so proving both outside every Git worktree keeps the entire
  # token-bearing generation outside Git. Unknown authority fails closed.
  token_env_targets_outside_git_worktrees "$rust_env" "$rust_env_compat" || return 1
  ensure_private_file_target_path "$rust_env" "canonical Rust config env" || return 1
  ensure_private_file_target_path "$rust_env_compat" "compatibility Rust env mirror" || return 1

  local source_env=""
  local source_env_identity=""
  local source_content=""
  local rust_env_read_path="$rust_env"
  local updating_existing=0
  local legacy_http_bearer_token="${MIGRATED_BEARER_TOKEN:-}"
  if [ -f "$rust_env" ]; then
    source_env="$rust_env"
    updating_existing=1
  elif [ -f "$rust_env_compat" ]; then
    source_env="$rust_env_compat"
    updating_existing=1
  elif [ -n "$env_file" ]; then
    source_env="$env_file"
  fi

  if [ "$updating_existing" -eq 1 ]; then
    backup_envfile_if_present "$rust_env" "canonical Rust config env" || return 1
    if [ -n "$PRIVATE_BACKUP_PATH" ]; then
      rust_env_read_path="$PRIVATE_BACKUP_PATH"
      if [ "$source_env" = "$rust_env" ]; then
        source_env="$PRIVATE_BACKUP_PATH"
      fi
    fi
    if [ "$rust_env_compat" != "$rust_env" ]; then
      backup_envfile_if_present "$rust_env_compat" "compatibility Rust env mirror" || return 1
      if [ -n "$PRIVATE_BACKUP_PATH" ] && [ "$source_env" = "$rust_env_compat" ]; then
        source_env="$PRIVATE_BACKUP_PATH"
      fi
    fi
    info "Updating Rust config at $rust_env to adopt legacy Python data paths"
  elif [ -n "$env_file" ]; then
    info "Migrating Python .env config into $rust_env"
  else
    info "Writing Rust config at $rust_env with adopted legacy data paths"
  fi

  if [ -n "$env_file" ]; then
    info "Found Python .env at: $env_file"
    source_env_identity=$(private_file_identity "$env_file") || {
      warn "Legacy Python env input is not a stable regular file: $env_file"
      return 1
    }
    if [ -z "$legacy_http_bearer_token" ]; then
      legacy_http_bearer_token=$(read_env_assignment_value "$env_file" "HTTP_BEARER_TOKEN")
    fi
    if [ "$(private_file_identity "$env_file")" != "$source_env_identity" ]; then
      warn "Legacy Python env input changed while it was read: $env_file"
      return 1
    fi
  fi
  if [ -f "$rust_env_read_path" ] && [ -z "$legacy_http_bearer_token" ]; then
    legacy_http_bearer_token=$(read_env_assignment_value "$rust_env_read_path" "HTTP_BEARER_TOKEN")
  fi
  if [ -n "$source_env" ] && [ -z "$legacy_http_bearer_token" ]; then
    legacy_http_bearer_token=$(read_env_assignment_value "$source_env" "HTTP_BEARER_TOKEN")
  fi
  MIGRATED_BEARER_TOKEN="$legacy_http_bearer_token"

  if [ -n "$source_env" ]; then
    source_env_identity=$(private_file_identity "$source_env") || {
      warn "Env migration input is not a stable regular file: $source_env"
      return 1
    }
    source_content=$(command cat "$source_env") || return 1
    if [ "$(private_file_identity "$source_env")" != "$source_env_identity" ]; then
      warn "Env migration input changed while it was read: $source_env"
      return 1
    fi
  fi

  # Python-only vars are skipped; non-Python settings are preserved so operator
  # additions survive the migration.
  local skip_pattern="^(SQLALCHEMY_|ALEMBIC_|UVICORN_|ASYNC_)"
  local seen_database_url=0
  local seen_storage_root=0
  local seen_http_bearer_token=0

  local migrated_content
  migrated_content="$({
    if [ "$updating_existing" -eq 1 ]; then
      echo "# Updated by Rust installer to adopt legacy Python data paths"
    elif [ -n "$env_file" ]; then
      echo "# Migrated from Python .env: $env_file"
    else
      echo "# Created by Rust installer during Python takeover"
    fi
    echo "# Update date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo ""

    while IFS= read -r line || [ -n "$line" ]; do
      # Skip comments and empty lines
      if printf '%s\n' "$line" | grep -qE '^[[:space:]]*(#|$)'; then
        echo "$line"
        continue
      fi

      local raw_key key val
      raw_key="${line%%=*}"
      key=$(printf '%s\n' "$raw_key" | sed -E 's/^[[:space:]]*(export[[:space:]]+)?//; s/[[:space:]]+$//')
      val="${line#*=}"

      # Skip Python-specific vars
      if echo "$key" | grep -qE "$skip_pattern"; then
        echo "# Skipped (Python-only): $line"
        continue
      fi

      # Transform DATABASE_URL: strip aiosqlite prefix, resolve path
      if [ "$key" = "DATABASE_URL" ]; then
        seen_database_url=1
        echo "DATABASE_URL=sqlite:///$RUST_DB_PATH"
        continue
      fi

      if [ "$key" = "STORAGE_ROOT" ]; then
        seen_storage_root=1
        echo "STORAGE_ROOT=$RUST_STORAGE_ROOT"
        continue
      fi

      if [ "$key" = "HTTP_BEARER_TOKEN" ]; then
        seen_http_bearer_token=1
        if [ -n "${legacy_http_bearer_token:-}" ]; then
          echo "HTTP_BEARER_TOKEN=$legacy_http_bearer_token"
        else
          echo "HTTP_BEARER_TOKEN=$val"
        fi
        continue
      fi

      # Pass through compatible vars as-is
      echo "$line"
    done <<< "$source_content"

    if [ "$seen_database_url" -eq 0 ]; then
      echo "DATABASE_URL=sqlite:///$RUST_DB_PATH"
    fi
    if [ "$seen_storage_root" -eq 0 ]; then
      echo "STORAGE_ROOT=$RUST_STORAGE_ROOT"
    fi
    if [ "$seen_http_bearer_token" -eq 0 ] && [ -n "${legacy_http_bearer_token:-}" ]; then
      echo "HTTP_BEARER_TOKEN=$legacy_http_bearer_token"
    fi
  })"
  migrated_content+=$'\n'

  if ! printf '%s' "$migrated_content" \
    | write_private_file_atomic "$rust_env" "canonical Rust config env"; then
    return 1
  fi
  if ! printf '%s' "$migrated_content" \
    | write_private_file_atomic "$rust_env_compat" "compatibility Rust env mirror"; then
    return 1
  fi
  if [ "$updating_existing" -eq 1 ]; then
    ok "Updated Rust config at $rust_env"
  else
    ok "Wrote Rust config to $rust_env"
  fi
  ok "Synced compatibility env mirror to $rust_env_compat"
}

resolve_migrated_bearer_token() {
  if [ -n "${MIGRATED_BEARER_TOKEN:-}" ]; then
    printf '%s' "$MIGRATED_BEARER_TOKEN"
    return 0
  fi

  local rust_env
  rust_env="$(rust_config_env_path)"
  if [ -f "$rust_env" ]; then
    local token
    token=$(read_env_assignment_value "$rust_env" "HTTP_BEARER_TOKEN")
    printf '%s' "$token"
    return 0
  fi

  printf ''
}

# Return one lowercase SHA-256 digest and nothing else. Release installation
# uses this both before and after replacement so a same-version but byte-different
# executable cannot satisfy the exact-artifact contract.
file_sha256_hex() {
  local file="$1"
  local digest=""

  [ -f "$file" ] && [ ! -L "$file" ] || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    digest=$(sha256sum "$file" 2>/dev/null | awk '{print $1}') || return 1
  elif command -v shasum >/dev/null 2>&1; then
    digest=$(shasum -a 256 "$file" 2>/dev/null | awk '{print $1}') || return 1
  else
    return 1
  fi
  [[ "$digest" =~ ^[A-Fa-f0-9]{64}$ ]] || return 1
  printf '%s' "$digest" | tr '[:upper:]' '[:lower:]'
}

# A pair install is a small write-ahead transaction. Its fixed active directory
# is the only recovery authority; unique preparing/history directories are
# retained evidence and are never treated as live state. All journal metadata
# is immutable and all phase markers are append-only, so no journal write needs
# to replace or delete an earlier entry.
BINARY_TRANSACTION_ACTIVE_INSTALL_DIR=""
BINARY_TRANSACTION_RECOVERY_ACTIVE=0
BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED=0
BINARY_TRANSACTION_LAST_ARCHIVE_PATH=""
SOURCE_INSTALL_RECEIPT_ENABLED=0
SOURCE_INSTALL_RELEASE_TAG=""
SOURCE_INSTALL_COMMIT=""
SOURCE_INSTALL_CARGO_LOCK_SHA256=""
TXN_NONCE=""
TXN_HAD_SERVER=""
TXN_HAD_CLI=""
TXN_OLD_SERVER_HASH=""
TXN_OLD_CLI_HASH=""
TXN_NEW_SERVER_HASH=""
TXN_NEW_CLI_HASH=""
TXN_SOURCE_RECEIPT_HASH=""
TXN_METADATA_HASH=""
TXN_FORWARD_PHASE=""
TXN_HAS_ROLLBACK_PHASE=0
TXN_TARGET_STATE=""

installer_path_mode() {
  local path="$1"
  local mode=""
  # Guard inside the substitution: Bash 3.2 otherwise invokes inherited ERR
  # for the expected GNU-stat failure before the BSD fallback can run.
  mode=$(stat -c '%a' -- "$path" 2>/dev/null || exit "$?") \
    || mode=$(stat -f '%Lp' "$path" 2>/dev/null || exit "$?") \
    || return 1
  [[ "$mode" =~ ^[0-7]+$ ]] || return 1
  printf '%s' "$mode"
}

installer_path_link_count() {
  local path="$1"
  local count=""
  count=$(stat -c '%h' -- "$path" 2>/dev/null || exit "$?") \
    || count=$(stat -f '%l' "$path" 2>/dev/null || exit "$?") \
    || return 1
  [[ "$count" =~ ^[0-9]+$ ]] || return 1
  printf '%s' "$count"
}

installer_entry_exists() {
  [ -e "$1" ] || [ -L "$1" ]
}

# Extract a verified release archive into the private staging directory.
# --no-same-owner: tar running as root (containers, Dockerfile RUN, CI) would
# otherwise keep the uid/gid recorded in the archive (the build host's user),
# and the staged-file ownership check below would then refuse every binary
# (GH#339). GNU tar and bsdtar both accept the flag.
extract_release_archive() {
  local archive="$1"
  local dest="$2"
  tar --no-same-owner -xf "$archive" -C "$dest"
}

validate_installer_owned_regular_file() {
  local path="$1"
  local label="$2"
  local required_mode="${3:-}"
  local owner="" current_uid="" links="" mode=""

  [ -f "$path" ] && [ ! -L "$path" ] || {
    err "$label is not a non-symlink regular file: $path"
    return 1
  }
  current_uid=$(id -u 2>/dev/null) || return 1
  owner=$(installer_path_owner_uid "$path") || return 1
  links=$(installer_path_link_count "$path") || return 1
  if [ "$owner" != "$current_uid" ] || [ "$links" != "1" ]; then
    err "$label has unsafe ownership or link count: $path"
    return 1
  fi
  if [ -n "$required_mode" ]; then
    mode=$(installer_path_mode "$path") || return 1
    if [ "$mode" != "$required_mode" ]; then
      err "$label has mode $mode; expected $required_mode: $path"
      return 1
    fi
  fi
}

validate_binary_transaction_directory() {
  local path="$1"
  local owner="" current_uid="" mode=""
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  [ -d "$path" ] && [ ! -L "$path" ] || {
    err "Binary transaction authority is not a non-symlink directory: $path"
    return 1
  }
  current_uid=$(id -u 2>/dev/null) || return 1
  owner=$(installer_path_owner_uid "$path") || return 1
  mode=$(installer_path_mode "$path") || return 1
  # No link-count constraint for directories: directories cannot be
  # hardlinked, and st_nlink semantics for them are filesystem-defined
  # (ext4/XFS report 2 + subdirectories, btrfs always reports 1, APFS
  # reports 2 + every child entry), so any fixed expectation rejects valid
  # transaction directories on some supported filesystem. Ownership, private
  # mode, and the non-symlink check above carry the actual guarantees.
  if [ "$owner" != "$current_uid" ] || [ "$mode" != "700" ]; then
    err "Binary transaction authority has unsafe owner or mode: $path"
    return 1
  fi
}

# GNU sync accepts paths and fsyncs them. BSD sync accepts no operands, so the
# fallback is a filesystem-wide durability barrier. Failure of both forms is
# fatal: a transaction never advances on a best-effort flush.
sync_installer_paths_durably() {
  command -v sync >/dev/null 2>&1 || {
    err "The sync utility is required for durable binary installation."
    return 1
  }
  if [ "$#" -gt 0 ] && sync "$@" 2>/dev/null; then
    return 0
  fi
  sync >/dev/null 2>&1
}

move_installer_entry_no_replace() {
  local source="$1"
  local destination="$2"
  local label="$3"
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  installer_entry_exists "$source" || {
    err "$label source is missing: $source"
    return 1
  }
  if installer_entry_exists "$destination"; then
    err "$label destination already exists: $destination"
    return 1
  fi
  # Both GNU and BSD mv support -n. It may report success when it skips an
  # occupied target, so the postconditions are authoritative.
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  mv -n "$source" "$destination" 2>/dev/null || return 1
  if installer_entry_exists "$source" || ! installer_entry_exists "$destination"; then
    err "$label was not moved without replacement."
    return 1
  fi
}

write_binary_transaction_file_exclusive() {
  local destination="$1"
  local mode="$2"
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  if installer_entry_exists "$destination"; then
    err "Refusing to replace binary transaction entry: $destination"
    return 1
  fi
  if ! (
    umask 077
    set -o noclobber
    if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
      verify_installer_lock_authorities || exit 1
    fi
    exec 9>"$destination" || exit 1
    cat >&9
  ); then
    err "Could not create binary transaction entry exclusively: $destination"
    return 1
  fi
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  chmod "$mode" "$destination" || return 1
  validate_installer_owned_regular_file "$destination" "Binary transaction entry" "$mode" || return 1
  sync_installer_paths_durably "$destination" "$(dirname "$destination")"
}

validate_binary_transaction_hash() {
  local path="$1"
  local expected="$2"
  local label="$3"
  local actual=""
  validate_installer_owned_regular_file "$path" "$label" || return 1
  actual=$(file_sha256_hex "$path" 2>/dev/null || true)
  if [ "$actual" != "$expected" ]; then
    err "$label hash changed (expected $expected, got ${actual:-unavailable}): $path"
    return 1
  fi
}

binary_transaction_active_path() {
  printf '%s/.mcp-agent-mail-install-transaction.active' "${1%/}"
}

persist_binary_transaction_phase() {
  local journal="$1"
  local phase="$2"
  local partial_before_publish_for_test="${3:-0}"
  local marker="$journal/phase.$phase"
  local pending=""
  case "$phase" in
    00-prepared|10-preserve-server|20-preserve-cli|30-publish-server|40-publish-cli|45-rollback|50-commit-ready) ;;
    *) err "Unknown binary transaction phase: $phase"; return 1 ;;
  esac
  if [ "${journal##*/}" = ".mcp-agent-mail-install-transaction.active" ]; then
    pending="$(dirname "$journal")/.mcp-agent-mail-install-transaction.phase.${TXN_NONCE}.${phase}.preparing.$$.$RANDOM.$RANDOM"
    if [ "$partial_before_publish_for_test" = "1" ]; then
      printf 'phase=%s\nmetadata_sha' "$phase" \
        | write_binary_transaction_file_exclusive "$pending" 600 || return 1
      warn "Injected interruption with a partial non-authoritative phase marker."
      return 97
    fi
    printf 'phase=%s\nmetadata_sha256=%s\n' "$phase" "$TXN_METADATA_HASH" \
      | write_binary_transaction_file_exclusive "$pending" 600 || return 1
    if [ "$partial_before_publish_for_test" = "2" ]; then
      warn "Injected interruption at the phase-marker publication boundary."
      return 98
    fi
    validate_binary_transaction_phase_file "$pending" "$phase" || return 1
    move_installer_entry_no_replace "$pending" "$marker" "Publish binary transaction phase $phase" || return 1
    sync_installer_paths_durably "$marker" "$journal" "$(dirname "$journal")" || return 1
    validate_binary_transaction_phase_file "$marker" "$phase"
    return $?
  fi
  # phase 00 is built inside a non-authoritative preparing directory; the
  # directory itself is published atomically only after this file is durable.
  printf 'phase=%s\nmetadata_sha256=%s\n' "$phase" "$TXN_METADATA_HASH" \
    | write_binary_transaction_file_exclusive "$marker" 600
}

validate_binary_transaction_phase_file() {
  local marker="$1"
  local phase="$2"
  local first="" second="" extra="" line_count=""
  validate_installer_owned_regular_file "$marker" "Binary transaction phase marker" 600 || return 1
  IFS= read -r first <"$marker" || return 1
  second=$(sed -n '2p' "$marker") || return 1
  extra=$(sed -n '3p' "$marker") || return 1
  line_count=$(wc -l <"$marker" 2>/dev/null | tr -d '[:space:]') || return 1
  if [ "$first" != "phase=$phase" ] || \
     [ "$second" != "metadata_sha256=$TXN_METADATA_HASH" ] || \
     [ -n "$extra" ] || [ "$line_count" != "2" ]; then
    err "Binary transaction phase marker is malformed: $marker"
    return 1
  fi
}

validate_binary_transaction_phase_marker() {
  local journal="$1"
  local phase="$2"
  validate_binary_transaction_phase_file "$journal/phase.$phase" "$phase"
}

validate_binary_transaction_source_receipt() {
  local journal="$1"
  local receipt="$journal/source-receipt"
  local witness_file="$journal/source-receipt.sha256"
  local witness="" extra="" actual="" witness_lines=""
  local l1="" l2="" l3="" l4="" l5="" l6="" l7="" l8=""
  local release_tag="" source_commit="" lock_hash="" server_hash="" cli_hash=""

  if [ "$TXN_SOURCE_RECEIPT_HASH" = "absent" ] && \
     ! installer_entry_exists "$receipt" && ! installer_entry_exists "$witness_file"; then
    return 0
  fi
  [[ "$TXN_SOURCE_RECEIPT_HASH" =~ ^[a-f0-9]{64}$ ]] || {
    err "Binary transaction source receipt authority is inconsistent with metadata: $journal"
    return 1
  }
  if ! installer_entry_exists "$receipt" || ! installer_entry_exists "$witness_file"; then
    err "Binary transaction source receipt is incomplete: $journal"
    return 1
  fi
  validate_installer_owned_regular_file "$receipt" "Binary transaction source receipt" 600 || return 1
  validate_installer_owned_regular_file "$witness_file" \
    "Binary transaction source receipt witness" 600 || return 1
  IFS= read -r witness <"$witness_file" || return 1
  extra=$(sed -n '2p' "$witness_file") || return 1
  witness_lines=$(wc -l <"$witness_file" 2>/dev/null | tr -d '[:space:]') || return 1
  [ "$witness" = "$TXN_SOURCE_RECEIPT_HASH" ] && [ -z "$extra" ] && \
    [ "$witness_lines" = "1" ] || {
    err "Binary transaction source receipt witness is malformed: $witness_file"
    return 1
  }
  actual=$(file_sha256_hex "$receipt" 2>/dev/null || true)
  if [ "$actual" != "$witness" ]; then
    err "Binary transaction source receipt hash witness does not match: $receipt"
    return 1
  fi

  {
    IFS= read -r l1 || return 1
    IFS= read -r l2 || return 1
    IFS= read -r l3 || return 1
    IFS= read -r l4 || return 1
    IFS= read -r l5 || return 1
    IFS= read -r l6 || return 1
    IFS= read -r l7 || return 1
    if IFS= read -r l8 || [ -n "$l8" ]; then return 1; fi
  } <"$receipt"
  [ "$l1" = "schema=2" ] || return 1
  [ "$l2" = "install_method=exact-tag-source" ] || return 1
  case "$l3" in release_tag=*) release_tag="${l3#release_tag=}" ;; *) return 1 ;; esac
  case "$l4" in source_commit=*) source_commit="${l4#source_commit=}" ;; *) return 1 ;; esac
  case "$l5" in cargo_lock_sha256=*) lock_hash="${l5#cargo_lock_sha256=}" ;; *) return 1 ;; esac
  case "$l6" in server_sha256=*) server_hash="${l6#server_sha256=}" ;; *) return 1 ;; esac
  case "$l7" in cli_sha256=*) cli_hash="${l7#cli_sha256=}" ;; *) return 1 ;; esac

  [[ "$release_tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.-]*)?$ ]] || return 1
  [[ "$source_commit" =~ ^[a-f0-9]{40}$ ]] || return 1
  [[ "$lock_hash" =~ ^[a-f0-9]{64}$ ]] || return 1
  [ "$server_hash" = "$TXN_NEW_SERVER_HASH" ] || return 1
  [ "$cli_hash" = "$TXN_NEW_CLI_HASH" ] || return 1
}

write_binary_transaction_source_receipt() {
  local journal="$1"
  local receipt=""
  local witness=""

  [ "$SOURCE_INSTALL_RECEIPT_ENABLED" -eq 1 ] || return 0
  [[ "$SOURCE_INSTALL_RELEASE_TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.-]*)?$ ]] || return 1
  [[ "$SOURCE_INSTALL_COMMIT" =~ ^[a-f0-9]{40}$ ]] || return 1
  [[ "$SOURCE_INSTALL_CARGO_LOCK_SHA256" =~ ^[a-f0-9]{64}$ ]] || return 1

  receipt="schema=2
install_method=exact-tag-source
release_tag=$SOURCE_INSTALL_RELEASE_TAG
source_commit=$SOURCE_INSTALL_COMMIT
cargo_lock_sha256=$SOURCE_INSTALL_CARGO_LOCK_SHA256
server_sha256=$TXN_NEW_SERVER_HASH
cli_sha256=$TXN_NEW_CLI_HASH"
  printf '%s\n' "$receipt" \
    | write_binary_transaction_file_exclusive "$journal/source-receipt" 600 || return 1
  witness=$(file_sha256_hex "$journal/source-receipt") || return 1
  TXN_SOURCE_RECEIPT_HASH="$witness"
  printf '%s\n' "$witness" \
    | write_binary_transaction_file_exclusive "$journal/source-receipt.sha256" 600 || return 1
  validate_binary_transaction_source_receipt "$journal"
}

read_binary_transaction_metadata() {
  local journal="$1"
  local metadata="$journal/metadata"
  local witness_file="$journal/metadata.sha256"
  local witness="" extra="" actual="" witness_lines=""
  local l1="" l2="" l3="" l4="" l5="" l6="" l7="" l8="" l9="" l10=""

  validate_binary_transaction_directory "$journal" || return 1
  validate_installer_owned_regular_file "$metadata" "Binary transaction metadata" 600 || return 1
  validate_installer_owned_regular_file "$witness_file" "Binary transaction metadata witness" 600 || return 1
  IFS= read -r witness <"$witness_file" || return 1
  extra=$(sed -n '2p' "$witness_file") || return 1
  witness_lines=$(wc -l <"$witness_file" 2>/dev/null | tr -d '[:space:]') || return 1
  [[ "$witness" =~ ^[a-f0-9]{64}$ ]] && [ -z "$extra" ] && [ "$witness_lines" = "1" ] || {
    err "Binary transaction metadata witness is malformed: $witness_file"
    return 1
  }
  actual=$(file_sha256_hex "$metadata" 2>/dev/null || true)
  if [ "$actual" != "$witness" ]; then
    err "Binary transaction metadata hash witness does not match: $metadata"
    return 1
  fi

  {
    IFS= read -r l1 || return 1
    IFS= read -r l2 || return 1
    IFS= read -r l3 || return 1
    IFS= read -r l4 || return 1
    IFS= read -r l5 || return 1
    IFS= read -r l6 || return 1
    IFS= read -r l7 || return 1
    IFS= read -r l8 || return 1
    case "$l1" in
      schema=1)
        # Schema 1 is accepted only as crash-recovery authority written by
        # the immediately preceding public installer. New transactions are
        # always schema 2 and bind an explicit receipt-presence decision.
        if IFS= read -r l9 || [ -n "$l9" ]; then return 1; fi
        TXN_SOURCE_RECEIPT_HASH=absent
        ;;
      schema=2)
        IFS= read -r l9 || return 1
        if IFS= read -r l10 || [ -n "$l10" ]; then return 1; fi
        ;;
      *) return 1 ;;
    esac
  } <"$metadata"
  case "$l2" in nonce=*) TXN_NONCE="${l2#nonce=}" ;; *) return 1 ;; esac
  case "$l3" in had_server=*) TXN_HAD_SERVER="${l3#had_server=}" ;; *) return 1 ;; esac
  case "$l4" in old_server_sha256=*) TXN_OLD_SERVER_HASH="${l4#old_server_sha256=}" ;; *) return 1 ;; esac
  case "$l5" in had_cli=*) TXN_HAD_CLI="${l5#had_cli=}" ;; *) return 1 ;; esac
  case "$l6" in old_cli_sha256=*) TXN_OLD_CLI_HASH="${l6#old_cli_sha256=}" ;; *) return 1 ;; esac
  case "$l7" in new_server_sha256=*) TXN_NEW_SERVER_HASH="${l7#new_server_sha256=}" ;; *) return 1 ;; esac
  case "$l8" in new_cli_sha256=*) TXN_NEW_CLI_HASH="${l8#new_cli_sha256=}" ;; *) return 1 ;; esac
  if [ "$l1" = "schema=2" ]; then
    case "$l9" in source_receipt_sha256=*) TXN_SOURCE_RECEIPT_HASH="${l9#source_receipt_sha256=}" ;; *) return 1 ;; esac
  fi

  [[ "$TXN_NONCE" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$ ]] || return 1
  case "$TXN_HAD_SERVER:$TXN_OLD_SERVER_HASH" in
    0:absent) ;;
    1:*) [[ "$TXN_OLD_SERVER_HASH" =~ ^[a-f0-9]{64}$ ]] || return 1 ;;
    *) return 1 ;;
  esac
  case "$TXN_HAD_CLI:$TXN_OLD_CLI_HASH" in
    0:absent) ;;
    1:*) [[ "$TXN_OLD_CLI_HASH" =~ ^[a-f0-9]{64}$ ]] || return 1 ;;
    *) return 1 ;;
  esac
  [[ "$TXN_NEW_SERVER_HASH" =~ ^[a-f0-9]{64}$ ]] || return 1
  [[ "$TXN_NEW_CLI_HASH" =~ ^[a-f0-9]{64}$ ]] || return 1
  [ "$TXN_SOURCE_RECEIPT_HASH" = "absent" ] || \
    [[ "$TXN_SOURCE_RECEIPT_HASH" =~ ^[a-f0-9]{64}$ ]] || return 1
  TXN_METADATA_HASH="$witness"
}

validate_binary_transaction_inventory_and_phases() {
  local journal="$1"
  local entry="" name="" phase="" missing_phase=0 inventory_complete=0
  local forward_phases=(
    00-prepared 10-preserve-server 20-preserve-cli
    30-publish-server 40-publish-cli 50-commit-ready
  )

  while IFS= read -r -d '' entry; do
    if [ "$entry" = "__MCP_AGENT_MAIL_INVENTORY_COMPLETE__" ]; then
      inventory_complete=1
      continue
    fi
    name="${entry##*/}"
    case "$name" in
      metadata|metadata.sha256|source-receipt|source-receipt.sha256|new-server|new-cli|old-server|old-cli|rollback-new-server|rollback-new-cli|\
      phase.00-prepared|phase.10-preserve-server|phase.20-preserve-cli|\
      phase.30-publish-server|phase.40-publish-cli|phase.45-rollback|phase.50-commit-ready) ;;
      *) err "Unexpected entry in binary transaction authority: $entry"; return 1 ;;
    esac
  done < <(
    if find "$journal" -mindepth 1 -maxdepth 1 -print0 2>/dev/null; then
      printf '__MCP_AGENT_MAIL_INVENTORY_COMPLETE__\0'
    fi
  )
  if [ "$inventory_complete" -ne 1 ]; then
    err "Could not enumerate the complete binary transaction inventory."
    return 1
  fi

  TXN_FORWARD_PHASE=""
  for phase in "${forward_phases[@]}"; do
    if installer_entry_exists "$journal/phase.$phase"; then
      if [ "$missing_phase" -eq 1 ]; then
        err "Binary transaction phase sequence has a gap before $phase."
        return 1
      fi
      validate_binary_transaction_phase_marker "$journal" "$phase" || return 1
      TXN_FORWARD_PHASE="$phase"
    else
      missing_phase=1
    fi
  done
  [ -n "$TXN_FORWARD_PHASE" ] || {
    err "Binary transaction has no prepared phase marker."
    return 1
  }

  TXN_HAS_ROLLBACK_PHASE=0
  if installer_entry_exists "$journal/phase.45-rollback"; then
    validate_binary_transaction_phase_marker "$journal" "45-rollback" || return 1
    TXN_HAS_ROLLBACK_PHASE=1
  fi
  if [ "$TXN_HAS_ROLLBACK_PHASE" -eq 1 ] && [ "$TXN_FORWARD_PHASE" = "50-commit-ready" ]; then
    err "Binary transaction contains both rollback and commit-ready markers."
    return 1
  fi
}

inspect_binary_transaction_forward_target() {
  local journal="$1"
  local dest="$2"
  local stem="$3"
  local had_original="$4"
  local old_hash="$5"
  local new_hash="$6"
  local staged="$journal/new-$stem"
  local backup="$journal/old-$stem"
  local quarantined="$journal/rollback-new-$stem"
  local dest_hash=""

  if installer_entry_exists "$quarantined"; then
    err "Rollback residue exists without a rollback phase: $quarantined"
    return 1
  fi
  if installer_entry_exists "$staged"; then
    validate_binary_transaction_hash "$staged" "${new_hash}" "Staged $stem binary" || return 1
  fi
  if installer_entry_exists "$backup"; then
    [ "$had_original" = "1" ] || return 1
    validate_binary_transaction_hash "$backup" "$old_hash" "Preserved $stem binary" || return 1
  fi
  if installer_entry_exists "$dest"; then
    validate_installer_owned_regular_file "$dest" "$stem install target" || return 1
    dest_hash=$(file_sha256_hex "$dest" 2>/dev/null || true)
  fi

  if installer_entry_exists "$staged"; then
    if installer_entry_exists "$backup"; then
      installer_entry_exists "$dest" && return 1
      TXN_TARGET_STATE="preserved"
    elif [ "$had_original" = "1" ]; then
      [ "$dest_hash" = "$old_hash" ] || return 1
      TXN_TARGET_STATE="original"
    else
      installer_entry_exists "$dest" && return 1
      TXN_TARGET_STATE="absent-unpublished"
    fi
    return 0
  fi

  [ "$dest_hash" = "$new_hash" ] || return 1
  if [ "$had_original" = "1" ]; then
    installer_entry_exists "$backup" || return 1
  else
    installer_entry_exists "$backup" && return 1
  fi
  TXN_TARGET_STATE="published"
}

validate_binary_transaction_forward_window() {
  local journal="$1"
  local install_dir="$2"
  local server_state="" cli_state=""
  inspect_binary_transaction_forward_target "$journal" "$install_dir/$BIN_SERVER" \
    server "$TXN_HAD_SERVER" "$TXN_OLD_SERVER_HASH" "$TXN_NEW_SERVER_HASH" || return 1
  server_state="$TXN_TARGET_STATE"
  inspect_binary_transaction_forward_target "$journal" "$install_dir/$BIN_CLI" \
    cli "$TXN_HAD_CLI" "$TXN_OLD_CLI_HASH" "$TXN_NEW_CLI_HASH" || return 1
  cli_state="$TXN_TARGET_STATE"

  case "$TXN_FORWARD_PHASE" in
    00-prepared)
      [[ "$server_state" =~ ^(original|absent-unpublished)$ ]] &&
        [[ "$cli_state" =~ ^(original|absent-unpublished)$ ]]
      ;;
    10-preserve-server)
      [[ "$server_state" =~ ^(original|preserved|absent-unpublished)$ ]] &&
        [[ "$cli_state" =~ ^(original|absent-unpublished)$ ]]
      ;;
    20-preserve-cli)
      [[ "$server_state" =~ ^(preserved|absent-unpublished)$ ]] &&
        [[ "$cli_state" =~ ^(original|preserved|absent-unpublished)$ ]]
      ;;
    30-publish-server)
      [[ "$server_state" =~ ^(preserved|published|absent-unpublished)$ ]] &&
        [[ "$cli_state" =~ ^(preserved|absent-unpublished)$ ]]
      ;;
    40-publish-cli)
      [ "$server_state" = "published" ] &&
        [[ "$cli_state" =~ ^(preserved|published|absent-unpublished)$ ]]
      ;;
    *) return 1 ;;
  esac || {
    err "Binary transaction contents do not match persisted phase $TXN_FORWARD_PHASE (server=$server_state cli=$cli_state)."
    return 1
  }
}

rollback_binary_transaction_target() {
  local journal="$1"
  local install_dir="$2"
  local stem="$3"
  local binary_name="$4"
  local had_original="$5"
  local old_hash="$6"
  local new_hash="$7"
  local dest="$install_dir/$binary_name"
  local staged="$journal/new-$stem"
  local backup="$journal/old-$stem"
  local quarantined="$journal/rollback-new-$stem"
  local dest_hash=""

  if installer_entry_exists "$staged"; then
    validate_binary_transaction_hash "$staged" "$new_hash" "Staged $stem binary" || return 1
  fi
  if installer_entry_exists "$backup"; then
    [ "$had_original" = "1" ] || return 1
    validate_binary_transaction_hash "$backup" "$old_hash" "Preserved $stem binary" || return 1
  fi
  if installer_entry_exists "$quarantined"; then
    validate_binary_transaction_hash "$quarantined" "$new_hash" "Quarantined new $stem binary" || return 1
    installer_entry_exists "$staged" && return 1
  fi
  if installer_entry_exists "$dest"; then
    validate_installer_owned_regular_file "$dest" "$stem install target" || return 1
    dest_hash=$(file_sha256_hex "$dest" 2>/dev/null || true)
  fi

  if ! installer_entry_exists "$staged" && ! installer_entry_exists "$quarantined"; then
    [ "$dest_hash" = "$new_hash" ] || {
      err "Rollback cannot identify the exact new $stem destination."
      return 1
    }
    if [ "$had_original" = "1" ]; then
      installer_entry_exists "$backup" || return 1
    else
      installer_entry_exists "$backup" && return 1
    fi
    move_installer_entry_no_replace "$dest" "$quarantined" "Quarantine new $stem binary" || return 1
    sync_installer_paths_durably "$quarantined" "$journal" "$install_dir" || return 1
    validate_binary_transaction_hash "$quarantined" "$new_hash" \
      "Quarantined new $stem binary" || return 1
    dest_hash=""
  fi

  if installer_entry_exists "$staged"; then
    installer_entry_exists "$quarantined" && return 1
    if installer_entry_exists "$backup"; then
      installer_entry_exists "$dest" && return 1
    elif [ "$had_original" = "1" ]; then
      [ "$dest_hash" = "$old_hash" ] || return 1
    else
      installer_entry_exists "$dest" && return 1
    fi
  fi

  if [ "$had_original" = "1" ]; then
    if installer_entry_exists "$backup"; then
      installer_entry_exists "$dest" && {
        err "Rollback destination is occupied before restoring $stem."
        return 1
      }
      move_installer_entry_no_replace "$backup" "$dest" "Restore old $stem binary" || return 1
      sync_installer_paths_durably "$dest" "$journal" "$install_dir" || return 1
      validate_binary_transaction_hash "$dest" "$old_hash" "Restored $stem binary" || return 1
    else
      validate_binary_transaction_hash "$dest" "$old_hash" "Restored $stem binary" || return 1
    fi
  elif installer_entry_exists "$backup" || installer_entry_exists "$dest"; then
    err "Rollback expected no original $stem destination, but one is present."
    return 1
  fi
}

archive_binary_transaction() {
  local journal="$1"
  local install_dir="$2"
  local outcome="$3"
  local history="$install_dir/.mcp-agent-mail-install-transaction.${outcome}.${TXN_NONCE}"
  case "$outcome" in committed|rolled-back) ;; *) return 1 ;; esac
  if installer_entry_exists "$history"; then
    err "Binary transaction history destination already exists: $history"
    return 1
  fi
  move_installer_entry_no_replace "$journal" "$history" "Archive $outcome binary transaction" || return 1
  sync_installer_paths_durably "$history" "$install_dir" || return 1
  validate_binary_transaction_directory "$history" || return 1
  validate_binary_transaction_source_receipt "$history" || return 1
  BINARY_TRANSACTION_ACTIVE_INSTALL_DIR=""
  BINARY_TRANSACTION_LAST_ARCHIVE_PATH="$history"
}

# Whether a live process runs a binary from inside a transaction history entry.
# A long-lived `am` can run for weeks from an archived `old-cli` (br-gq0gx),
# so such an entry is never pruned. When liveness cannot be established
# (no /proc and no lsof), the entry counts as in use.
binary_transaction_history_in_use() {
  local entry="$1"
  local exe="" target="" resolved=""
  if [ -d /proc/self ] && [ -e /proc/self/exe ]; then
    # /proc/<pid>/exe names the resolved path, so compare against it.
    resolved=$(cd "$entry" 2>/dev/null && pwd -P) || return 0
    for exe in /proc/[0-9]*/exe; do
      target=$(readlink "$exe" 2>/dev/null) || continue
      target="${target% (deleted)}"
      case "$target" in
        "$resolved"/*) return 0 ;;
      esac
    done
    return 1
  fi
  if command -v lsof >/dev/null 2>&1; then
    # lsof exits 1 when nothing under the directory is open.
    if lsof -t +D "$entry" >/dev/null 2>&1; then
      return 0
    fi
    return 1
  fi
  return 0
}

# Committed and rolled-back transactions keep the previous binary pair
# (~200 MB each) and used to accumulate forever: 46 entries / 9.2 GB on one
# host (br-gq0gx). Keep the newest AM_INSTALL_TRANSACTION_HISTORY_KEEP (default
# 2, minimum 1) plus the entry this run archived; prune older entries that no
# running process uses.
prune_binary_transaction_history() {
  local install_dir="$1"
  local keep="${AM_INSTALL_TRANSACTION_HISTORY_KEEP:-2}"
  local entries="" entry="" name="" kept=0 pruned=0
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  case "$keep" in
    ''|*[!0-9]*) keep=2 ;;
  esac
  if [ "$keep" -lt 1 ]; then
    keep=1
  fi
  # Newest first. The entry names are installer-generated and carry no
  # whitespace; anything else is skipped by the exact-prefix check below.
  entries=$(ls -1dt -- \
    "$install_dir"/.mcp-agent-mail-install-transaction.committed.* \
    "$install_dir"/.mcp-agent-mail-install-transaction.rolled-back.* 2>/dev/null) || true
  while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    name="${entry##*/}"
    case "$name" in
      .mcp-agent-mail-install-transaction.committed.*|.mcp-agent-mail-install-transaction.rolled-back.*) ;;
      *) continue ;;
    esac
    if [ -L "$entry" ] || [ ! -d "$entry" ]; then
      continue
    fi
    if [ "$entry" = "${BINARY_TRANSACTION_LAST_ARCHIVE_PATH:-}" ] || [ "$kept" -lt "$keep" ]; then
      kept=$((kept + 1))
      continue
    fi
    if binary_transaction_history_in_use "$entry"; then
      info "Keeping install history $name: a running process uses a binary inside it"
      continue
    fi
    # The liveness probe can be slow. Recheck the held inode before every
    # deletion so a replacement destination retains all of its evidence.
    if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
      verify_installer_lock_authorities || return 1
    fi
    if rm -rf -- "$entry"; then
      pruned=$((pruned + 1))
    else
      warn "Could not prune install history $entry"
    fi
  done <<EOF
$entries
EOF
  if [ "$pruned" -gt 0 ]; then
    info "Pruned $pruned old install transaction(s) under $install_dir (kept the newest $keep)"
  fi
  return 0
}

recover_binary_pair_transaction_impl() {
  local install_dir="$1"
  local inject_after_phase_for_test="${2:-}"
  local journal=""
  journal=$(binary_transaction_active_path "$install_dir")
  if ! installer_entry_exists "$journal"; then
    return 0
  fi
  read_binary_transaction_metadata "$journal" || return 1
  validate_binary_transaction_inventory_and_phases "$journal" || return 1
  validate_binary_transaction_source_receipt "$journal" || return 1

  if [ "$TXN_FORWARD_PHASE" = "50-commit-ready" ]; then
    installer_entry_exists "$journal/new-server" && return 1
    installer_entry_exists "$journal/new-cli" && return 1
    installer_entry_exists "$journal/rollback-new-server" && return 1
    installer_entry_exists "$journal/rollback-new-cli" && return 1
    validate_binary_transaction_hash "$install_dir/$BIN_SERVER" "$TXN_NEW_SERVER_HASH" \
      "Committed server binary" || return 1
    validate_binary_transaction_hash "$install_dir/$BIN_CLI" "$TXN_NEW_CLI_HASH" \
      "Committed CLI binary" || return 1
    if [ "$TXN_HAD_SERVER" = "1" ]; then
      validate_binary_transaction_hash "$journal/old-server" "$TXN_OLD_SERVER_HASH" \
        "Committed server backup" || return 1
    elif installer_entry_exists "$journal/old-server"; then
      return 1
    fi
    if [ "$TXN_HAD_CLI" = "1" ]; then
      validate_binary_transaction_hash "$journal/old-cli" "$TXN_OLD_CLI_HASH" \
        "Committed CLI backup" || return 1
    elif installer_entry_exists "$journal/old-cli"; then
      return 1
    fi
    archive_binary_transaction "$journal" "$install_dir" committed
    return $?
  fi

  if [ "$TXN_HAS_ROLLBACK_PHASE" -eq 0 ]; then
    validate_binary_transaction_forward_window "$journal" "$install_dir" || return 1
    persist_binary_transaction_phase "$journal" "45-rollback" || return 1
    TXN_HAS_ROLLBACK_PHASE=1
    if [ "$inject_after_phase_for_test" = "rollback-ready" ]; then
      warn "Injected interruption after durable rollback intent."
      return 97
    fi
  fi

  rollback_binary_transaction_target "$journal" "$install_dir" cli "$BIN_CLI" \
    "$TXN_HAD_CLI" "$TXN_OLD_CLI_HASH" "$TXN_NEW_CLI_HASH" || return 1
  rollback_binary_transaction_target "$journal" "$install_dir" server "$BIN_SERVER" \
    "$TXN_HAD_SERVER" "$TXN_OLD_SERVER_HASH" "$TXN_NEW_SERVER_HASH" || return 1
  archive_binary_transaction "$journal" "$install_dir" rolled-back
}

recover_binary_pair_transaction() {
  local install_dir="$1"
  local inject_after_phase_for_test="${2:-}"
  local rc=0
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  if [ "$BINARY_TRANSACTION_RECOVERY_ACTIVE" -eq 1 ]; then
    err "Binary transaction recovery is already active."
    return 1
  fi
  BINARY_TRANSACTION_RECOVERY_ACTIVE=1
  recover_binary_pair_transaction_impl "$install_dir" "$inject_after_phase_for_test" || rc=$?
  BINARY_TRANSACTION_RECOVERY_ACTIVE=0
  return "$rc"
}

preserve_binary_transaction_original() {
  local journal="$1"
  local install_dir="$2"
  local stem="$3"
  local binary_name="$4"
  local had_original="$5"
  local old_hash="$6"
  local dest="$install_dir/$binary_name"
  local backup="$journal/old-$stem"

  if [ "$had_original" = "0" ]; then
    installer_entry_exists "$dest" && {
      err "A $stem destination appeared after transaction preparation."
      return 1
    }
    return 0
  fi
  validate_binary_transaction_hash "$dest" "$old_hash" "Original $stem binary" || return 1
  move_installer_entry_no_replace "$dest" "$backup" "Preserve old $stem binary" || return 1
  sync_installer_paths_durably "$backup" "$journal" "$install_dir" || return 1
  validate_binary_transaction_hash "$backup" "$old_hash" "Preserved $stem binary"
}

publish_binary_transaction_new() {
  local journal="$1"
  local install_dir="$2"
  local stem="$3"
  local binary_name="$4"
  local new_hash="$5"
  local staged="$journal/new-$stem"
  local dest="$install_dir/$binary_name"
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  installer_entry_exists "$dest" && {
    err "The $stem destination is occupied before publication."
    return 1
  }
  validate_binary_transaction_hash "$staged" "$new_hash" "Staged $stem binary" || return 1
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  chmod 755 "$staged" || return 1
  sync_installer_paths_durably "$staged" "$journal" || return 1
  move_installer_entry_no_replace "$staged" "$dest" "Publish new $stem binary" || return 1
  sync_installer_paths_durably "$dest" "$journal" "$install_dir" || return 1
  validate_binary_transaction_hash "$dest" "$new_hash" "Published $stem binary"
}

prepare_binary_pair_transaction() {
  local server_src="$1"
  local cli_src="$2"
  local install_dir="$3"
  local nonce="$$.${RANDOM}.${RANDOM}"
  local preparing="$install_dir/.mcp-agent-mail-install-transaction.preparing.${nonce}"
  local active=""
  local server_dest="$install_dir/$BIN_SERVER"
  local cli_dest="$install_dir/$BIN_CLI"
  local metadata="" source_path=""
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi

  active=$(binary_transaction_active_path "$install_dir")
  installer_entry_exists "$active" && {
    err "An unrecovered binary transaction already exists: $active"
    return 1
  }
  installer_entry_exists "$preparing" && return 1
  for source_path in "$server_src" "$cli_src"; do
    if [ ! -f "$source_path" ] || [ -L "$source_path" ] || \
       [ ! -s "$source_path" ] || [ ! -x "$source_path" ]; then
      err "Binary transaction source is not a non-empty executable regular file: $source_path"
      return 1
    fi
  done
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  ensure_real_file_target_path "$server_dest" "$BIN_SERVER install target" || return 1
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  ensure_real_file_target_path "$cli_dest" "$BIN_CLI install target" || return 1
  validate_installer_owned_regular_file "$server_src" "Staged server source" || return 1
  validate_installer_owned_regular_file "$cli_src" "Staged CLI source" || return 1

  TXN_NONCE="$nonce"
  TXN_NEW_SERVER_HASH=$(file_sha256_hex "$server_src") || return 1
  TXN_NEW_CLI_HASH=$(file_sha256_hex "$cli_src") || return 1
  TXN_SOURCE_RECEIPT_HASH=absent
  TXN_HAD_SERVER=0
  TXN_HAD_CLI=0
  TXN_OLD_SERVER_HASH=absent
  TXN_OLD_CLI_HASH=absent
  if installer_entry_exists "$server_dest"; then
    validate_installer_owned_regular_file "$server_dest" "Existing server binary" || return 1
    TXN_HAD_SERVER=1
    TXN_OLD_SERVER_HASH=$(file_sha256_hex "$server_dest") || return 1
  fi
  if installer_entry_exists "$cli_dest"; then
    validate_installer_owned_regular_file "$cli_dest" "Existing CLI binary" || return 1
    TXN_HAD_CLI=1
    TXN_OLD_CLI_HASH=$(file_sha256_hex "$cli_dest") || return 1
  fi

  # Apply the private mode in the mkdir syscall itself; chmod alone would
  # leave a caller-umask-dependent window where another user could enter the
  # non-authoritative staging directory before it is published.
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  (umask 077; mkdir "$preparing") || return 1
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  chmod 700 "$preparing" || return 1
  validate_binary_transaction_directory "$preparing" || return 1
  sync_installer_paths_durably "$preparing" "$install_dir" || return 1
  if ! (
    umask 077
    set -o noclobber
    if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
      verify_installer_lock_authorities || exit 1
    fi
    exec 9>"$preparing/new-server" || exit 1
    cat "$server_src" >&9
  ) || ! (
    umask 077
    set -o noclobber
    if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
      verify_installer_lock_authorities || exit 1
    fi
    exec 9>"$preparing/new-cli" || exit 1
    cat "$cli_src" >&9
  ); then
    err "Could not stage both binaries in the durable transaction journal."
    return 1
  fi
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    verify_installer_lock_authorities || return 1
  fi
  chmod 700 "$preparing/new-server" "$preparing/new-cli" || return 1
  validate_binary_transaction_hash "$preparing/new-server" "$TXN_NEW_SERVER_HASH" \
    "Journaled server binary" || return 1
  validate_binary_transaction_hash "$preparing/new-cli" "$TXN_NEW_CLI_HASH" \
    "Journaled CLI binary" || return 1
  sync_installer_paths_durably "$preparing/new-server" "$preparing/new-cli" "$preparing" || return 1

  write_binary_transaction_source_receipt "$preparing" || return 1

  metadata="schema=2
nonce=$TXN_NONCE
had_server=$TXN_HAD_SERVER
old_server_sha256=$TXN_OLD_SERVER_HASH
had_cli=$TXN_HAD_CLI
old_cli_sha256=$TXN_OLD_CLI_HASH
new_server_sha256=$TXN_NEW_SERVER_HASH
new_cli_sha256=$TXN_NEW_CLI_HASH
source_receipt_sha256=$TXN_SOURCE_RECEIPT_HASH"
  printf '%s\n' "$metadata" | write_binary_transaction_file_exclusive "$preparing/metadata" 600 || return 1
  TXN_METADATA_HASH=$(file_sha256_hex "$preparing/metadata") || return 1
  printf '%s\n' "$TXN_METADATA_HASH" \
    | write_binary_transaction_file_exclusive "$preparing/metadata.sha256" 600 || return 1
  persist_binary_transaction_phase "$preparing" "00-prepared" || return 1
  validate_binary_transaction_directory "$preparing" || return 1
  move_installer_entry_no_replace "$preparing" "$active" "Publish binary transaction authority" || return 1
  BINARY_TRANSACTION_ACTIVE_INSTALL_DIR="$install_dir"
  sync_installer_paths_durably "$active" "$install_dir" || return 1
  validate_binary_transaction_directory "$active" || return 1
}

abort_binary_pair_transaction() {
  local install_dir="$1"
  local reason="$2"
  err "$reason"
  if ! recover_binary_pair_transaction "$install_dir"; then
    err "Binary transaction recovery failed closed; retained active journal for inspection."
    BINARY_TRANSACTION_ACTIVE_INSTALL_DIR="$install_dir"
    return 1
  fi
  return 1
}

# Replace the server and CLI as one durable rollback domain. The fourth
# argument is test-only: it names a persisted phase after which the function
# returns without recovery, simulating an uncatchable interruption.
install_binary_pair_transactional() {
  local server_src="$1"
  local cli_src="$2"
  local install_dir="$3"
  local inject_after_phase_for_test="${4:-}"
  local journal=""
  local installed_server_hash="" installed_cli_hash=""

  if ! recover_binary_pair_transaction "$install_dir"; then
    err "Could not recover the previous binary transaction; refusing a new install."
    return 1
  fi
  if ! prepare_binary_pair_transaction "$server_src" "$cli_src" "$install_dir"; then
    if installer_entry_exists "$(binary_transaction_active_path "$install_dir")"; then
      abort_binary_pair_transaction "$install_dir" "Binary transaction preparation failed after authority publication."
    fi
    return 1
  fi
  journal=$(binary_transaction_active_path "$install_dir")
  if [ "$inject_after_phase_for_test" = "prepared" ]; then
    warn "Injected interruption after durable prepared phase."
    return 97
  fi

  if ! persist_binary_transaction_phase "$journal" "10-preserve-server"; then
    abort_binary_pair_transaction "$install_dir" "Could not persist server-preservation intent."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "preserve-server" ]; then return 97; fi
  if ! preserve_binary_transaction_original "$journal" "$install_dir" server "$BIN_SERVER" \
      "$TXN_HAD_SERVER" "$TXN_OLD_SERVER_HASH"; then
    abort_binary_pair_transaction "$install_dir" "Could not preserve the existing server binary."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "preserve-server-moved" ]; then return 97; fi

  if ! persist_binary_transaction_phase "$journal" "20-preserve-cli"; then
    abort_binary_pair_transaction "$install_dir" "Could not persist CLI-preservation intent."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "preserve-cli" ]; then return 97; fi
  if ! preserve_binary_transaction_original "$journal" "$install_dir" cli "$BIN_CLI" \
      "$TXN_HAD_CLI" "$TXN_OLD_CLI_HASH"; then
    abort_binary_pair_transaction "$install_dir" "Could not preserve the existing CLI binary."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "preserve-cli-moved" ]; then return 97; fi

  if ! persist_binary_transaction_phase "$journal" "30-publish-server"; then
    abort_binary_pair_transaction "$install_dir" "Could not persist server-publication intent."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "publish-server" ]; then return 97; fi
  if ! publish_binary_transaction_new "$journal" "$install_dir" server "$BIN_SERVER" \
      "$TXN_NEW_SERVER_HASH"; then
    abort_binary_pair_transaction "$install_dir" "Could not publish the new server binary."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "publish-server-moved" ]; then return 97; fi

  if ! persist_binary_transaction_phase "$journal" "40-publish-cli"; then
    abort_binary_pair_transaction "$install_dir" "Could not persist CLI-publication intent."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "publish-cli" ]; then return 97; fi
  if ! publish_binary_transaction_new "$journal" "$install_dir" cli "$BIN_CLI" \
      "$TXN_NEW_CLI_HASH"; then
    abort_binary_pair_transaction "$install_dir" "Could not publish the new CLI binary."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "publish-cli-moved" ]; then return 97; fi

  installed_server_hash=$(file_sha256_hex "$install_dir/$BIN_SERVER" 2>/dev/null || true)
  installed_cli_hash=$(file_sha256_hex "$install_dir/$BIN_CLI" 2>/dev/null || true)
  if [ "$installed_server_hash" != "$TXN_NEW_SERVER_HASH" ] || \
     [ "$installed_cli_hash" != "$TXN_NEW_CLI_HASH" ] || \
     ! verify_release_binaries_exact "$install_dir/$BIN_SERVER" "$install_dir/$BIN_CLI" "Installed"; then
    abort_binary_pair_transaction "$install_dir" \
      "Post-install verification failed; recovery will restore the previous binary pair."
    return 1
  fi
  if ! sync_installer_paths_durably "$install_dir/$BIN_SERVER" "$install_dir/$BIN_CLI" "$install_dir"; then
    abort_binary_pair_transaction "$install_dir" "Could not durably flush the verified binary pair."
    return 1
  fi
  if ! persist_binary_transaction_phase "$journal" "50-commit-ready"; then
    abort_binary_pair_transaction "$install_dir" "Could not persist binary transaction commit intent."
    return 1
  fi
  if [ "$inject_after_phase_for_test" = "commit-ready" ]; then return 97; fi
  archive_binary_transaction "$journal" "$install_dir" committed || return 1
  return 0
}

# ── End Python detection & displacement ────────────────────────────────────

preflight_checks() {
  info "Running preflight checks"
  if [ "$FORCE_INSTALL" -eq 0 ]; then
    check_existing_install
  else
    verbose "preflight_checks: skipping installed-binary probes because --force was requested"
  fi
  check_network
  check_git_version_known_bad
}

# These checks can create the destination and therefore must run only after a
# dry-run/confirmation boundary and while the installer lock is held. Keeping
# them separate lets the read-only preflight above select the real artifact URL
# before print_install_plan renders it.
preflight_destination_checks() {
  check_disk_space
  check_write_permissions
}

# ──────────────────────────────────────────────────────────────────────────
# check_git_version_known_bad — br-8ujfs.1.3 (A3)
#
# Warn (non-fatal) if the system git is a version known to have multi-agent
# concurrency bugs that corrupt .git/index. The primary motivating bug is
# git 2.51.0's cache_entry index-race (SIGSEGV at ip 0x1db250; see
# docs/GIT_251_FINDINGS.md).
#
# Detection honors AM_GIT_BINARY if the operator has already set it, so
# existing mitigations don't spuriously re-trigger this warning.
#
# Output: stderr warning only. NEVER aborts install. Emits a marker
# string (AM_INSTALL_WARN GIT_2_51_0_KNOWN_BAD) so tests + ops can grep
# for it reliably.
# ──────────────────────────────────────────────────────────────────────────
check_git_version_known_bad() {
  local git_bin="${AM_GIT_BINARY:-git}"
  local git_version=""
  if command -v "$git_bin" >/dev/null 2>&1; then
    git_version=$("$git_bin" --version 2>/dev/null | awk '{print $3}' | head -n1 || true)
  fi

  if [ -z "$git_version" ]; then
    verbose "check_git_version_known_bad: git not found on PATH — skipping"
    return 0
  fi
  verbose "check_git_version_known_bad: detected $git_bin = $git_version"

  # Currently only 2.51.0 is flagged. Additional versions are data-driven
  # at runtime via AM_EXTRA_KNOWN_BAD_GIT_JSON (see bead A7); keeping the
  # installer check narrow avoids coupling the installer to a runtime
  # catalog that isn't available until after install.
  #
  # The glob patterns below catch:
  #   - upstream       : "2.51.0"
  #   - Git for Windows: "2.51.0.windows.1" (and .2, .3, ...) via 2.51.0.*
  #   - distro suffix  : "2.51.0-1ubuntu1", "2.51.0-1debian1" via 2.51.0-*
  #   - build metadata : "2.51.0+git20260101" via 2.51.0+*
  # Any version string that STARTS with "2.51.0" plus a separator ('.',
  # '-', or '+') is flagged. Bare "2.51.0.rc1" and "2.51.0-rc1" also
  # match — pre-release or not, if you're shipping a 2.51.0 derivative
  # the race is presumed present until proven otherwise.
  case "$git_version" in
    2.51.0 | 2.51.0.* | 2.51.0-* | 2.51.0+*)
      warn "[AM_INSTALL_WARN GIT_2_51_0_KNOWN_BAD]"
      warn ""
      warn "Detected git 2.51.0 ($git_bin) which has a concurrency bug"
      warn "that corrupts .git/index under multi-agent load."
      warn "Symptoms: kernel-log segfaults, 'fatal: bad object HEAD',"
      warn "orphan stashes, ahead/behind counts showing -1."
      warn ""
      warn "Remediation (in order):"
      warn "  1. Set AM_GIT_BINARY=/path/to/git-2.50.x in your shell profile"
      warn "  2. Upgrade system git to >= 2.51.1 once it is released"
      warn "  3. Run 'am doctor fix-orphan-refs --all' (dry run) on damaged repos"
      warn ""
      warn "Details: docs/RECOVERY_RUNBOOK.md#git-2-51-0-index-race"
      warn ""
      ;;
    *)
      verbose "check_git_version_known_bad: $git_version is not on the known-bad list"
      ;;
  esac
}

maybe_add_path() {
  verbose "maybe_add_path:start path=${PATH} dest=${DEST} easy=${EASY}"
  local dest_in_path=0
  local updated=0
  case ":$PATH:" in
    *:"$DEST":*) dest_in_path=1 ;;
  esac

  # Helper: idempotently add a PATH guard to a file (creates it if needed)
  _ensure_path_in_file() {
    local target="$1"
    local escaped_dest="${DEST//\"/\\\"}"
    local guard_line
    printf -v guard_line "[ -d \"%s\" ] && case \":\$PATH:\" in *:\"%s\":*) ;; *) export PATH=\"%s:\$PATH\" ;; esac" \
      "$escaped_dest" "$escaped_dest" "$escaped_dest"
    # Check for the expanded path, $HOME form, and ~ form
    if [ -e "$target" ]; then
      local dest_home_form="${DEST/#$HOME/\$HOME}"
      local dest_tilde_form="${DEST/#$HOME/\~}"
      if grep -qF "$DEST" "$target" 2>/dev/null \
         || grep -qF "$dest_home_form" "$target" 2>/dev/null \
         || grep -qF "$dest_tilde_form" "$target" 2>/dev/null; then
        verbose "maybe_add_path:already_in ${target}"
        return 0
      fi
    fi
    # Check parent directory is writable (for file creation) and file is writable (if exists)
    local target_dir
    target_dir=$(dirname "$target")
    if [ -e "$target" ] && [ ! -w "$target" ]; then
      verbose "maybe_add_path:not_writable ${target}"
      return 0
    fi
    if [ ! -w "$target_dir" ]; then
      verbose "maybe_add_path:dir_not_writable ${target_dir}"
      return 0
    fi
    # Append with a blank line separator
    local needs_separator=0
    [ -s "$target" ] && needs_separator=1
    { [ "$needs_separator" -eq 0 ] || echo ""; echo "# Ensure $DEST is in PATH"; echo "$guard_line"; } >> "$target"
    verbose "maybe_add_path:appended guard to ${target}"
    return 1  # signal that we made a change
  }

  if [ "$EASY" -eq 1 ]; then
    # Interactive shell rc files (zsh, bash)
    local dest_home_form="${DEST/#$HOME/\$HOME}"
    local dest_tilde_form="${DEST/#$HOME/\~}"
    for rc in "$HOME/.zshrc" "$HOME/.bashrc"; do
      if [ -e "$rc" ] && [ -w "$rc" ]; then
        if ! grep -qF "$DEST" "$rc" 2>/dev/null \
           && ! grep -qF "$dest_home_form" "$rc" 2>/dev/null \
           && ! grep -qF "$dest_tilde_form" "$rc" 2>/dev/null; then
          echo "export PATH=\"$DEST:\$PATH\"" >> "$rc"
          verbose "maybe_add_path:appended rc=${rc} export PATH=\"$DEST:\$PATH\""
          updated=1
        fi
      fi
    done

    # Login/env files: .zshenv (ALL zsh instances), .profile (bash login shells)
    # .zshenv is critical because zsh login shells (zsh -l) do NOT source .zshrc
    for env_file in "$HOME/.zshenv" "$HOME/.profile"; do
      if _ensure_path_in_file "$env_file"; then
        : # already present
      else
        updated=1
      fi
    done

    if [ "$updated" -eq 1 ]; then
      warn "PATH updated in shell config files; restart shell to use Rust am/mcp-agent-mail"
      verbose "maybe_add_path:updated_shell_rc=1"
    elif [ "$dest_in_path" -eq 0 ]; then
      warn "Add $DEST to PATH to use am / mcp-agent-mail"
      verbose "maybe_add_path:updated_shell_rc=0"
    else
      verbose "maybe_add_path:path_already_configured"
    fi
  else
    if [ "$dest_in_path" -eq 0 ]; then
      warn "Add $DEST to PATH to use am / mcp-agent-mail"
      verbose "maybe_add_path:easy_mode_disabled_no_update"
    else
      verbose "maybe_add_path:path_present_no_easy_mode"
    fi
  fi
  verbose "maybe_add_path:done"
}

install_local_bin_link() {
  local binary_name="$1"
  local source_path="$DEST/$binary_name"
  local link_dir="${AM_LINK_DIR:-$HOME/.local/bin}"
  local link_path="$link_dir/$binary_name"

  [ -x "$source_path" ] || return 1
  [ "$source_path" = "$link_path" ] && return 0

  if ! mkdir -p "$link_dir"; then
    warn "Unable to create local bin directory for $binary_name: $link_dir"
    return 1
  fi
  if [ -e "$link_path" ] && [ ! -w "$link_path" ]; then
    warn "Unable to update PATH shim for $binary_name (not writable): $link_path"
    return 1
  fi
  if ! ln -sfn "$source_path" "$link_path"; then
    warn "Unable to link $link_path -> $source_path"
    return 1
  fi
  ok "Linked $link_path -> $source_path"
}

install_local_bin_links() {
  local issues=0
  install_local_bin_link "$BIN_CLI" || issues=$((issues + 1))
  install_local_bin_link "$BIN_SERVER" || issues=$((issues + 1))
  return "$issues"
}

detect_mac_direct_exec_compat_mode() {
  MAC_DIRECT_EXEC_COMPAT_MODE=0
  MAC_DIRECT_EXEC_COMPAT_REASON=""

  [ "${PLATFORM:-}" = "darwin" ] || return 1
  [ "$PYTHON_CLONE_FOUND" -eq 1 ] || return 1
  [ -n "${PYTHON_CLONE_PATH:-}" ] || return 1
  [ -x "$DEST/$BIN_CLI" ] || return 1

  local help_output=""
  if capture_command_with_timeout 3 "$DEST/$BIN_CLI" --help; then
    help_output="$CAPTURED_CMD_OUTPUT"
    if printf '%s\n' "$help_output" | grep -qE '(^|[[:space:]])serve-http([[:space:]]|$)'; then
      return 1
    fi
    MAC_DIRECT_EXEC_COMPAT_REASON="installed Rust CLI did not expose the expected command surface on this macOS host"
  else
    help_output="$CAPTURED_CMD_OUTPUT"
    if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
      MAC_DIRECT_EXEC_COMPAT_REASON="direct execution of installed Rust binaries timed out on this macOS host"
    else
      MAC_DIRECT_EXEC_COMPAT_REASON="installed Rust CLI exited non-zero during a direct execution probe on this macOS host"
    fi
  fi

  MAC_DIRECT_EXEC_COMPAT_MODE=1
  verbose "mac_exec_compat:enabled reason=${MAC_DIRECT_EXEC_COMPAT_REASON}"
  return 0
}

install_mac_python_cli_compat_launcher() {
  [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ] || return 0
  [ "$PYTHON_CLONE_FOUND" -eq 1 ] || return 1
  [ -n "${PYTHON_CLONE_PATH:-}" ] || return 1

  local compat_dir="$HOME/.config/mcp-agent-mail"
  local compat_launcher="${compat_dir}/am-python-compat.sh"
  local python_exec=""

  mkdir -p "$compat_dir"
  if [ -n "${PYTHON_VENV_PATH:-}" ] && [ -x "${PYTHON_VENV_PATH}/bin/python" ]; then
    python_exec="${PYTHON_VENV_PATH}/bin/python"
  elif [ -x "${PYTHON_CLONE_PATH}/.venv/bin/python" ]; then
    python_exec="${PYTHON_CLONE_PATH}/.venv/bin/python"
  elif command -v python3 >/dev/null 2>&1; then
    python_exec="$(command -v python3)"
  else
    warn "Python compatibility mode requested, but no python3 interpreter was found"
    return 1
  fi

  cat > "$compat_launcher" <<EOF
#!/usr/bin/env bash
set -euo pipefail
cd "${PYTHON_CLONE_PATH}"
exec "${python_exec}" -m mcp_agent_mail.cli "\$@"
EOF
  chmod 0644 "$compat_launcher"
  MAC_DIRECT_EXEC_COMPAT_LAUNCHER="$compat_launcher"
  verbose "mac_exec_compat:launcher path=${compat_launcher}"
}

install_mac_python_cli_shell_alias() {
  [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ] || return 0
  [ -n "${MAC_DIRECT_EXEC_COMPAT_LAUNCHER:-}" ] || return 1

  local rc_files=("$HOME/.zshrc" "$HOME/.bashrc")
  local rc marker_start marker_end block timestamp backup needs_separator
  marker_start="# >>> mcp-agent-mail mac exec compat >>>"
  marker_end="# <<< mcp-agent-mail mac exec compat <<<"
  block="${marker_start}
am() { /bin/bash \"${MAC_DIRECT_EXEC_COMPAT_LAUNCHER}\" \"\$@\"; }
${marker_end}"

  for rc in "${rc_files[@]}"; do
    if [ -f "$rc" ] && grep -Fq "$marker_start" "$rc" 2>/dev/null; then
      continue
    fi

    if [ -f "$rc" ]; then
      timestamp=$(date +%Y%m%d_%H%M%S)
      backup="${rc}.bak.mcp-agent-mail-${timestamp}-${RANDOM}"
      cp -p "$rc" "$backup"
      verbose "mac_exec_compat:rc_backup rc=${rc} backup=${backup}"
    fi

    needs_separator=0
    [ -s "$rc" ] && needs_separator=1
    { [ "$needs_separator" -eq 0 ] || echo ""; printf '%s\n' "$block"; } >> "$rc"
    MAC_DIRECT_EXEC_COMPAT_REASON="${MAC_DIRECT_EXEC_COMPAT_REASON}; shell alias installed in ${rc}"
  done
}

activate_mac_python_cli_compat_shell() {
  [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ] || return 0
  [ -t 0 ] || return 0

  local shell_bin="${SHELL:-/bin/zsh}"
  case "$(basename "$shell_bin")" in
    zsh|bash)
      warn "Launching a fresh interactive shell so 'am' resolves via the Python compatibility entrypoint on this Mac"
      # exec bypasses EXIT traps. Finish recovery and release both locks before
      # replacing this process with a shell that can remain open indefinitely.
      INSTALLER_EXIT_SUCCESS=1
      if ! cleanup; then
        return 1
      fi
      TMP=""
      trap - EXIT
      exec "$shell_bin" -il 7<&- 8<&-
      ;;
    *)
      warn "Open a fresh shell to use the Python compatibility entrypoint for 'am' on this Mac"
      ;;
  esac
}

trusted_system_directory_alias_target() {
  local path="$1"
  local expected
  local platform="${OS:-}"
  local resolved

  # Match the Rust disk guard's macOS compatibility policy exactly: only the
  # three root-owned aliases below may be followed, and only when their
  # physical destination is the corresponding directory under /private.
  # Every user-controlled or retargeted symlink remains a hard refusal.
  if [ -z "$platform" ]; then
    if [ -x /usr/bin/uname ]; then
      platform=$(/usr/bin/uname -s 2>/dev/null) || return 1
    elif [ -x /bin/uname ]; then
      platform=$(/bin/uname -s 2>/dev/null) || return 1
    else
      return 1
    fi
  fi
  case "$platform" in
    Darwin|darwin) ;;
    *) return 1 ;;
  esac
  case "$path" in
    /var) expected="/private/var" ;;
    /tmp) expected="/private/tmp" ;;
    /etc) expected="/private/etc" ;;
    *) return 1 ;;
  esac

  resolved=$(CDPATH= cd -P "$path" 2>/dev/null && pwd -P) || return 1
  [ "$resolved" = "$expected" ] || return 1
  printf '%s\n' "$resolved"
}

detect_mcp_configs() {
  local project_dir="${1:-$PWD}"
  local home_dir="${HOME:-}"
  local app_data_dir="${APPDATA:-}"
  local seen=""
  local entry
  local tool
  local path
  local key
  local exists_flag
  local omp_agent_component
  local omp_agent_cursor
  local omp_agent_resolved
  local omp_agent_path_error=0
  local omp_config_name
  local omp_config_component
  local omp_config_cursor
  local omp_config_path_error=0
  local omp_config_root
  local omp_profile
  local omp_profile_base
  local omp_profile_dir
  local omp_profiles_root
  local omp_profile_error=0
  local -a candidates=()
  local -a omp_agent_components=()
  local -a omp_config_components=()

  if [ -n "$home_dir" ]; then
    # Claude Desktop only. Claude Code does NOT read MCP server
    # registrations from ~/.claude/settings.json — those files are for
    # hooks/statusLine/env and the mcpServers key there is silently
    # ignored. Claude Code is configured via the `claude mcp add` CLI
    # (writes to ~/.claude.json), handled by setup_claude_code_mcp_via_cli
    # before the candidate scan. See #97.
    candidates+=("claude|${home_dir}/.claude/claude_desktop_config.json")
    candidates+=("claude|${home_dir}/.config/Claude/claude_desktop_config.json")
    candidates+=("claude|${home_dir}/Library/Application Support/Claude/claude_desktop_config.json")

    # Codex CLI
    candidates+=("codex|${home_dir}/.codex/config.toml")
    candidates+=("codex|${home_dir}/.codex/config.json")
    candidates+=("codex|${home_dir}/.config/codex/config.toml")

    # Cursor
    candidates+=("cursor|${home_dir}/.cursor/mcp.json")
    candidates+=("cursor|${home_dir}/.cursor/mcp_config.json")

    # Gemini CLI
    candidates+=("gemini|${home_dir}/.gemini/settings.json")
    candidates+=("gemini|${home_dir}/.gemini/mcp.json")

    # Oh My Pi (OMP). Match its v18 directory resolver: OMP_PROFILE wins over
    # PI_PROFILE, PI_CONFIG_DIR replaces `.omp`, and PI_CODING_AGENT_DIR only
    # applies to the default profile. Only the effective active profile is an
    # authority: copying a live bearer into inactive profiles creates durable
    # secret sprawl and does not affect the OMP process being configured.
    omp_config_name="${PI_CONFIG_DIR:-.omp}"
    while [ "${omp_config_name#/}" != "$omp_config_name" ]; do
      omp_config_name="${omp_config_name#/}"
    done
    omp_config_cursor="${home_dir%/}"
    [ -n "$omp_config_cursor" ] || omp_config_cursor="/"
    IFS='/' read -r -a omp_config_components <<< "$omp_config_name"
    for omp_config_component in "${omp_config_components[@]}"; do
      case "$omp_config_component" in
        "" | .) continue ;;
        ..)
          err "PI_CONFIG_DIR contains parent traversal; refusing OMP authority: ${PI_CONFIG_DIR}"
          omp_config_path_error=2
          break
          ;;
      esac
      if [ "$omp_config_cursor" = "/" ]; then
        omp_config_cursor="/${omp_config_component}"
      else
        omp_config_cursor="${omp_config_cursor}/${omp_config_component}"
      fi
      if [ -L "$omp_config_cursor" ]; then
        err "PI_CONFIG_DIR contains a symlinked component; refusing OMP authority: ${omp_config_cursor}"
        omp_config_path_error=2
        break
      fi
      if [ -e "$omp_config_cursor" ] && [ ! -d "$omp_config_cursor" ]; then
        err "PI_CONFIG_DIR contains a non-directory component; refusing OMP authority: ${omp_config_cursor}"
        omp_config_path_error=2
        break
      fi
    done
    omp_config_root="$omp_config_cursor"
    omp_profiles_root="${omp_config_root}/profiles"
    omp_profile=""
    if [ "${OMP_PROFILE+x}" = "x" ]; then
      omp_profile="${OMP_PROFILE}"
    elif [ "${PI_PROFILE+x}" = "x" ]; then
      omp_profile="${PI_PROFILE}"
    fi
    omp_profile="${omp_profile#"${omp_profile%%[![:space:]]*}"}"
    omp_profile="${omp_profile%"${omp_profile##*[![:space:]]}"}"
    omp_profile_base="${omp_profile%%.*}"
    if [ "$omp_config_path_error" -ne 0 ]; then
      omp_profile_error=2
    elif [ -n "$omp_profile" ] \
      && [ "$omp_profile" != "default" ] \
      && printf '%s\n' "$omp_profile" | LC_ALL=C grep -Eq '^[a-z0-9][a-z0-9._-]{0,63}$' \
      && ! printf '%s\n' "$omp_profile_base" | LC_ALL=C grep -Eiq '^(CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9])$' \
      && [ "${omp_profile%.}" = "$omp_profile" ]; then
      omp_profile_dir="${omp_profiles_root}/${omp_profile}"
      if [ ! -L "$omp_profiles_root" ] \
        && [ ! -L "$omp_profile_dir" ] \
        && [ ! -L "${omp_profile_dir}/agent" ]; then
        candidates+=("omp|${omp_profile_dir}/agent/mcp.json")
        candidates+=("omp|${omp_profile_dir}/agent/.mcp.json")
      else
        err "Active OMP profile path contains a symlink; refusing to configure it: ${omp_profile_dir}"
        omp_profile_error=2
      fi
    elif [ -n "$omp_profile" ] && [ "$omp_profile" != "default" ]; then
      err "Invalid OMP profile \"${omp_profile}\". Profile names must match ^[a-z0-9][a-z0-9._-]{0,63}$ and cannot be '.', '..', end with '.', or use a Windows reserved device name."
      omp_profile_error=2
    elif [ -n "${PI_CODING_AGENT_DIR:-}" ]; then
      case "$PI_CODING_AGENT_DIR" in
        /*)
          omp_agent_cursor="/"
          IFS='/' read -r -a omp_agent_components <<< "$PI_CODING_AGENT_DIR"
          for omp_agent_component in "${omp_agent_components[@]}"; do
            case "$omp_agent_component" in
              "" | .) continue ;;
              ..)
                err "PI_CODING_AGENT_DIR contains parent traversal; refusing OMP authority: ${PI_CODING_AGENT_DIR}"
                omp_agent_path_error=2
                break
                ;;
            esac
            if [ "$omp_agent_cursor" = "/" ]; then
              omp_agent_cursor="/${omp_agent_component}"
            else
              omp_agent_cursor="${omp_agent_cursor}/${omp_agent_component}"
            fi
            if [ -L "$omp_agent_cursor" ]; then
              if omp_agent_resolved=$(trusted_system_directory_alias_target "$omp_agent_cursor"); then
                omp_agent_cursor="$omp_agent_resolved"
                continue
              else
                err "PI_CODING_AGENT_DIR contains a symlinked component; refusing OMP authority: ${omp_agent_cursor}"
                omp_agent_path_error=2
                break
              fi
            fi
            if [ -e "$omp_agent_cursor" ] && [ ! -d "$omp_agent_cursor" ]; then
              err "PI_CODING_AGENT_DIR contains a non-directory component; refusing OMP authority: ${omp_agent_cursor}"
              omp_agent_path_error=2
              break
            fi
          done
          if [ "$omp_agent_path_error" -eq 0 ]; then
            candidates+=("omp|${PI_CODING_AGENT_DIR}/mcp.json")
            candidates+=("omp|${PI_CODING_AGENT_DIR}/.mcp.json")
          else
            omp_profile_error=2
          fi
          ;;
        *)
          err "PI_CODING_AGENT_DIR must be absolute; refusing cwd-relative OMP authority: ${PI_CODING_AGENT_DIR}"
          omp_profile_error=2
          ;;
      esac
    else
      candidates+=("omp|${omp_config_root}/agent/mcp.json")
      candidates+=("omp|${omp_config_root}/agent/.mcp.json")
    fi

    # GitHub Copilot / VS Code settings
    candidates+=("github-copilot|${home_dir}/.config/Code/User/settings.json")
    candidates+=("github-copilot|${home_dir}/Library/Application Support/Code/User/settings.json")

    # Other supported tools
    candidates+=("windsurf|${home_dir}/.windsurf/mcp.json")
    candidates+=("cline|${home_dir}/.cline/mcp.json")
    candidates+=("opencode|${home_dir}/.opencode/opencode.json")
    candidates+=("factory|${home_dir}/.factory/mcp.json")
    candidates+=("factory|${home_dir}/.factory/settings.json")
  fi

  if [ -n "$app_data_dir" ]; then
    candidates+=("claude|${app_data_dir}/Claude/claude_desktop_config.json")
    candidates+=("github-copilot|${app_data_dir}/Code/User/settings.json")
  fi

  # Project-local config files.
  # Claude Code project-scope MCP is configured via `<project>/.mcp.json`, not
  # settings.json — see #97. We don't auto-write project-scope MCP from the
  # installer; users run `claude mcp add --scope project` themselves if they
  # want a project-pinned entry.
  candidates+=("codex|${project_dir}/.codex/config.toml")
  candidates+=("codex|${project_dir}/codex.mcp.json")
  candidates+=("cursor|${project_dir}/cursor.mcp.json")
  candidates+=("gemini|${project_dir}/gemini.mcp.json")
  # Only advertise OMP project candidates when the project already owns an
  # `.omp/` directory. Otherwise the fresh-config grandparent heuristic below
  # would create OMP config in unrelated checkouts.
  if [ -d "${project_dir}/.omp" ] && [ ! -L "${project_dir}/.omp" ]; then
    candidates+=("omp|${project_dir}/.omp/mcp.json")
    candidates+=("omp|${project_dir}/.omp/.mcp.json")
  fi
  # OMP also imports standalone project-root fallbacks. Only advertise them
  # when already present so the installer's fresh-config heuristic cannot
  # create a generic `mcp.json` in an unrelated checkout.
  if [ -e "${project_dir}/mcp.json" ]; then
    candidates+=("omp|${project_dir}/mcp.json")
  fi
  if [ -e "${project_dir}/.mcp.json" ]; then
    candidates+=("omp|${project_dir}/.mcp.json")
  fi
  candidates+=("github-copilot|${project_dir}/.vscode/mcp.json")
  candidates+=("windsurf|${project_dir}/windsurf.mcp.json")
  candidates+=("cline|${project_dir}/cline.mcp.json")
  candidates+=("opencode|${project_dir}/opencode.json")
  candidates+=("factory|${project_dir}/factory.mcp.json")

  for entry in "${candidates[@]}"; do
    tool="${entry%%|*}"
    path="${entry#*|}"
    key="${tool}|${path}"
    case "|${seen}|" in
      *"|${key}|"*) continue ;;
    esac
    seen="${seen}|${key}"

    if [ -e "$path" ]; then
      exists_flag=1
    else
      exists_flag=0
    fi
    printf '%s\t%s\t%s\n' "$tool" "$path" "$exists_flag"
  done
  return "$omp_profile_error"
}

generate_bearer_token() {
  local token=""
  if command -v openssl >/dev/null 2>&1; then
    token="$(openssl rand -hex 32)" || {
      warn "OpenSSL could not generate an HTTP bearer token."
      return 1
    }
  elif [ -r /dev/urandom ] \
    && command -v head >/dev/null 2>&1 \
    && command -v od >/dev/null 2>&1 \
    && command -v tr >/dev/null 2>&1; then
    token="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')" || {
      warn "The operating-system random source could not generate an HTTP bearer token."
      return 1
    }
  else
    warn "No cryptographically secure HTTP bearer-token generator is available."
    return 1
  fi
  if [ "${#token}" -ne 64 ] || [[ ! "$token" =~ ^[[:xdigit:]]{64}$ ]]; then
    warn "The HTTP bearer-token generator returned invalid output."
    return 1
  fi
  printf '%s' "$token"
}

normalize_mcp_http_path() {
  local value="${1:-/mcp/}"
  case "$value" in
    mcp|/mcp|/mcp/)
      printf '/mcp/'
      ;;
    api|/api|/api/)
      printf '/api/'
      ;;
    *)
      if [ -z "$value" ]; then
        value="/mcp/"
      fi
      case "$value" in
        /*) ;;
        *) value="/${value}" ;;
      esac
      case "$value" in
        */) ;;
        *) value="${value}/" ;;
      esac
      printf '%s' "$value"
      ;;
  esac
}

desired_mcp_http_url() {
  local host
  host="$(mcp_client_connect_host "${HTTP_HOST:-127.0.0.1}")"
  local port="${HTTP_PORT:-8765}"
  local path
  path="$(normalize_mcp_http_path "${HTTP_PATH:-/mcp/}")"
  printf 'http://%s:%s%s' "$host" "$port" "$path"
}

mcp_client_connect_host() {
  local host="${1:-127.0.0.1}"
  host="${host#"${host%%[![:space:]]*}"}"
  host="${host%"${host##*[![:space:]]}"}"

  if [ -z "$host" ]; then
    printf '127.0.0.1'
    return 0
  fi

  local unbracketed="$host"
  if [[ "$host" == \[*\] ]]; then
    unbracketed="${host#[}"
    unbracketed="${unbracketed%]}"
  fi

  case "$unbracketed" in
    0.0.0.0)
      printf '127.0.0.1'
      ;;
    ::)
      printf '[::1]'
      ;;
    *:*)
      if [[ "$host" == \[*\] ]]; then
        printf '%s' "$host"
      else
        printf '[%s]' "$unbracketed"
      fi
      ;;
    *)
      printf '%s' "$host"
      ;;
  esac
}

desired_mcp_http_base_url() {
  local host
  host="$(mcp_client_connect_host "${HTTP_HOST:-127.0.0.1}")"
  local port="${HTTP_PORT:-8765}"
  printf 'http://%s:%s' "$host" "$port"
}

desired_service_bind_host() {
  printf '%s' "${HTTP_HOST:-127.0.0.1}"
}

desired_service_bind_port() {
  printf '%s' "${HTTP_PORT:-8765}"
}

platform_supports_user_service_management() {
  case "${OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}" in
    linux)
      command -v systemctl >/dev/null 2>&1 || return 1
      systemctl --user show-environment >/dev/null 2>&1
      ;;
    darwin)
      command -v launchctl >/dev/null 2>&1 || return 1
      local uid
      uid="$(id -u 2>/dev/null)" || return 1
      launchctl print "gui/${uid}" >/dev/null 2>&1
      ;;
    *) return 1 ;;
  esac
}

# GH#243: a scratch/CI/verification install (`--dest ~/some/scratch/bin`) must
# never rewrite a production unit's ExecStart to a deletable scratch path and
# bounce the service. Service management is only allowed when the binaries are
# going to a default install location (~/.local/bin, or /usr/local/bin via
# --system) AND --no-service was not passed.
dest_is_default_install_location() {
  local dest="${DEST%/}"
  [ -z "$dest" ] && dest="/"
  local default="${DEST_DEFAULT%/}"
  [ "$dest" = "$default" ] && return 0
  [ "$dest" = "/usr/local/bin" ] && return 0
  return 1
}

SERVICE_MANAGEMENT_SKIP_REASON=""
service_management_allowed() {
  SERVICE_MANAGEMENT_SKIP_REASON=""
  if [ "${NO_SERVICE:-0}" -eq 1 ]; then
    SERVICE_MANAGEMENT_SKIP_REASON="--no-service was requested"
    return 1
  fi
  if ! dest_is_default_install_location; then
    SERVICE_MANAGEMENT_SKIP_REASON="non-default --dest ${DEST} (defaults: ${DEST_DEFAULT}, /usr/local/bin)"
    return 1
  fi
  return 0
}

service_setup_unavailable_failure() {
  local output="$1"
  printf '%s\n' "$output" | grep -qiE 'failed to run (systemctl|launchctl)|systemctl: command not found|launchctl: command not found|failed to connect (to )?(user scope )?bus|system has not been booted with systemd|could not find domain for'
}

# Emit the remote-client kinds that are actually present, one per line. This
# is the single authority shared by readiness and install-failure admission:
# binaries, the established user config roots, and the active-profile-aware
# candidate scan all contribute. An invalid/unsafe OMP profile returns 2 and
# emits nothing so callers cannot misclassify bad authority as simple absence.
remote_http_client_target_tools() {
  local codex_present=0
  local omp_present=0
  local home_dir="${HOME:-}"
  local scan
  local scan_rc

  case "$home_dir" in
    /*) ;;
    *) home_dir="" ;;
  esac

  if command -v codex >/dev/null 2>&1 \
    || { [ -n "$home_dir" ] && [ -d "${home_dir}/.codex" ]; } \
    || { [ -n "$home_dir" ] && [ -d "${home_dir}/.config/codex" ]; }; then
    codex_present=1
  fi
  if command -v omp >/dev/null 2>&1 \
    || { [ -n "$home_dir" ] && [ -d "${home_dir}/.omp" ]; }; then
    omp_present=1
  fi

  if scan=$(HOME="$home_dir" detect_mcp_configs "$PWD" 2>/dev/null); then
    scan_rc=0
  else
    scan_rc=$?
    return "$scan_rc"
  fi

  local tool path exists_flag
  while IFS=$'\t' read -r tool path exists_flag; do
    [ "$exists_flag" = "1" ] && [ -f "$path" ] || continue
    case "$tool" in
      codex) codex_present=1 ;;
      omp) omp_present=1 ;;
    esac
  done <<< "$scan"

  [ "$codex_present" -eq 1 ] && printf '%s\n' codex
  [ "$omp_present" -eq 1 ] && printf '%s\n' omp
  return 0
}

has_remote_http_client_targets() {
  if [ "${AM_INSTALL_SKIP_REMOTE_HTTP_READINESS:-0}" = "1" ]; then
    verbose "remote_http_readiness:skip reason=env_override"
    return 1
  fi

  local targets
  local targets_rc
  if targets=$(remote_http_client_target_tools); then
    targets_rc=0
  else
    targets_rc=$?
    return "$targets_rc"
  fi
  [ -n "$targets" ]
}

probe_remote_http_endpoint() {
  REMOTE_HTTP_PROBE_DETAIL=""

  local base_url
  base_url="$(desired_mcp_http_base_url)"
  local bearer_token
  bearer_token="$(resolve_setup_http_bearer_token)"
  local curl_args=(--silent --show-error --connect-timeout 1 --max-time 4)
  if [ -n "$bearer_token" ]; then
    curl_args+=(-H "Authorization: Bearer ${bearer_token}")
  fi

  local health_url
  for health_url in "${base_url}/health/readiness" "${base_url}/health"; do
    local health_body=""
    if health_body=$(curl "${curl_args[@]}" "$health_url" 2>/dev/null); then
      if printf '%s' "$health_body" | grep -Eq '"status"[[:space:]]*:[[:space:]]*"(ok|ready)"'; then
        REMOTE_HTTP_PROBE_DETAIL="healthy via ${health_url}"
        return 0
      fi
      REMOTE_HTTP_PROBE_DETAIL="unexpected health payload from ${health_url}"
    else
      REMOTE_HTTP_PROBE_DETAIL="could not reach ${health_url}"
    fi
  done

  if curl "${curl_args[@]}" "${base_url}/healthz" >/dev/null 2>&1; then
    REMOTE_HTTP_PROBE_DETAIL="${REMOTE_HTTP_PROBE_DETAIL}; liveness endpoint responds but readiness is not healthy"
  fi

  return 1
}

wait_for_remote_http_endpoint() {
  local max_attempts="${1:-20}"
  local attempt=1

  while [ "$attempt" -le "$max_attempts" ]; do
    if probe_remote_http_endpoint; then
      return 0
    fi
    sleep 0.5
    attempt=$((attempt + 1))
  done

  return 1
}

plist_xml_escape() {
  local value="${1:-}"
  value="${value//&/\&amp;}"
  value="${value//</\&lt;}"
  value="${value//>/\&gt;}"
  value="${value//\"/\&quot;}"
  value="${value//\'/\&apos;}"
  printf '%s' "$value"
}

plist_string_entry() {
  local value="${1:-}"
  printf '        <string>%s</string>\n' "$(plist_xml_escape "$value")"
}

plist_env_entry() {
  local key="${1:-}"
  local value="${2:-}"
  [ -n "$key" ] || return 0
  [ -n "$value" ] || return 0
  printf '        <key>%s</key>\n' "$(plist_xml_escape "$key")"
  printf '        <string>%s</string>\n' "$(plist_xml_escape "$value")"
}

ensure_real_directory_tree() {
  local path="$1"
  local label="$2"
  local current="" part

  [ -n "$path" ] || return 1
  case "$path" in
    /*) current="/" ;;
  esac

  local parts=()
  IFS='/' read -r -a parts <<< "$path"

  for part in "${parts[@]}"; do
    [ -n "$part" ] || continue
    [ "$part" = "." ] && continue
    if [ "$part" = ".." ]; then
      warn "Refusing to create $label with parent traversal: $path"
      return 1
    fi
    if [ "$current" = "/" ]; then
      current="/$part"
    elif [ -n "$current" ]; then
      current="$current/$part"
    else
      current="$part"
    fi

    if [ -L "$current" ]; then
      warn "$label component is a symlink; refusing to write through it: $current"
      return 1
    fi
    if [ -e "$current" ] && [ ! -d "$current" ]; then
      warn "$label component exists but is not a directory: $current"
      return 1
    fi
    [ -d "$current" ] || mkdir "$current" || return 1
  done
}

ensure_real_file_target_path() {
  local path="$1"
  local label="$2"
  local parent

  parent="$(dirname "$path")"
  ensure_real_directory_tree "$parent" "$label parent" || return 1
  if [ -L "$path" ]; then
    warn "$label is a symlink; refusing to write through it: $path"
    return 1
  fi
  if [ -e "$path" ] && [ ! -f "$path" ]; then
    warn "$label exists but is not a regular file: $path"
    return 1
  fi
}

write_launchd_service_plist() {
  local plist_path="$1"
  local am_bin="$2"
  local home="$3"
  local storage_root="$4"
  local database_url="$5"
  local bearer_token="$6"
  local host="$7"
  local port="$8"
  local http_path="$9"

  local log_dir="$home/Library/Logs/agent-mail"
  local args_xml env_xml rust_env token_path worktree_root worktree_rc
  ensure_real_file_target_path "$plist_path" "LaunchAgent plist" || return 1
  ensure_real_directory_tree "$log_dir" "LaunchAgent log directory" || return 1
  ensure_real_directory_tree "$storage_root" "Agent Mail storage root" || return 1

  # Keep credentials out of launchd's service metadata (#405). The server
  # reads this private file directly and refuses startup if it is unavailable.
  # Persist before publishing the plist so no service points at an unwritten
  # credential. Reinstallation always repairs permissions and hard links.
  if [ -z "$(trim_ascii_whitespace "$bearer_token")" ] \
    || [[ "$bearer_token" == *$'\n'* || "$bearer_token" == *$'\r'* ]]; then
    warn "Refusing to write a service credential that is empty or contains newlines."
    return 1
  fi
  rust_env="$(HOME="$home" rust_config_env_path)" || return 1
  token_path="${rust_env%/*}/service-token"
  ensure_private_file_target_path "$token_path" "service bearer token" || return 1
  if worktree_root=$(git_worktree_root_for_path "$token_path" || exit "$?"); then
    warn "Refusing to write a service bearer token inside a Git worktree: $worktree_root"
    return 1
  else
    worktree_rc=$?
  fi
  if [ "$worktree_rc" -ne 1 ]; then
    warn "Cannot establish Git authority for the service bearer-token file: $token_path"
    return 1
  fi
  printf '%s' "$bearer_token" \
    | write_private_file_atomic "$token_path" "service bearer token" || return 1

  args_xml="$(
    plist_string_entry "$am_bin"
    plist_string_entry "serve-http"
    plist_string_entry "--host"
    plist_string_entry "$host"
    plist_string_entry "--port"
    plist_string_entry "$port"
    plist_string_entry "--no-tui"
  )"

  env_xml="$(
    plist_env_entry "RUST_LOG" "info"
    plist_env_entry "HOME" "$home"
    plist_env_entry "DATABASE_URL" "$database_url"
    plist_env_entry "STORAGE_ROOT" "$storage_root"
    plist_env_entry "HTTP_BEARER_TOKEN_FILE" "$token_path"
    plist_env_entry "HTTP_HOST" "$host"
    plist_env_entry "HTTP_PORT" "$port"
    plist_env_entry "HTTP_PATH" "$http_path"
  )"

  write_private_file_atomic "$plist_path" "LaunchAgent plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.agent-mail</string>
    <key>ProgramArguments</key>
    <array>
${args_xml}
    </array>
    <key>WorkingDirectory</key>
    <string>$(plist_xml_escape "$storage_root")</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>$(plist_xml_escape "$log_dir")/stdout.log</string>
    <key>StandardErrorPath</key>
    <string>$(plist_xml_escape "$log_dir")/stderr.log</string>
    <key>EnvironmentVariables</key>
    <dict>
${env_xml}
    </dict>
</dict>
</plist>
EOF
}

repair_launchd_service_env_from_rust_config() {
  [ "${OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}" = "darwin" ] || return 0

  # GH#243 defense-in-depth: never rewrite the LaunchAgent plist for a
  # non-default --dest or when --no-service was passed.
  if ! service_management_allowed; then
    verbose "remote_http_readiness:skip_launchd_repair reason=${SERVICE_MANAGEMENT_SKIP_REASON}"
    return 0
  fi

  local plist_path="$HOME/Library/LaunchAgents/com.agent-mail.plist"
  if [ -L "$plist_path" ]; then
    warn "LaunchAgent plist is a symlink; refusing to rewrite it automatically: $plist_path"
    return 1
  fi
  [ -f "$plist_path" ] || return 0

  # The installer may target an older tagged binary. Do not give a token-file
  # reference to one that ignores it and would start without authentication.
  # This read-only command must reject an explicitly invalid credential path
  # through the same config guard used before server startup. An unrelated
  # failure is not evidence of support, and probe output may contain secrets.
  local credential_probe
  if credential_probe="$(HTTP_BEARER_TOKEN_FILE=relative-service-token-probe \
      "$DEST/$BIN_CLI" config show-port 2>&1)" \
    || [[ "$credential_probe" != *'HTTP_BEARER_TOKEN_FILE must name an absolute path'* ]]; then
    warn "Refusing to rewrite LaunchAgent: the installed am binary cannot validate private service credentials. Upgrade am before retrying service installation."
    return 1
  fi

  local rust_env
  rust_env="$(rust_config_env_path)"
  local storage_root database_url bearer_token host port http_path
  storage_root="${RUST_STORAGE_ROOT:-}"
  [ -z "$storage_root" ] && storage_root=$(read_env_assignment_value "$rust_env" "STORAGE_ROOT")
  [ -z "$storage_root" ] && storage_root="$HOME/.mcp_agent_mail_git_mailbox_repo"

  database_url=$(read_env_assignment_value "$rust_env" "DATABASE_URL")
  [ -z "$database_url" ] && database_url="sqlite:///$storage_root/storage.sqlite3"

  bearer_token=$(read_env_assignment_value "$rust_env" "HTTP_BEARER_TOKEN")
  if [ -z "$bearer_token" ]; then
    warn "Refusing to rewrite LaunchAgent without the durable bearer token from $rust_env"
    return 1
  fi
  if [ -n "${HTTP_BEARER_TOKEN:-}" ] && [ "$bearer_token" != "$HTTP_BEARER_TOKEN" ]; then
    warn "Refusing to rewrite LaunchAgent with a bearer token that differs from the installer-selected credential."
    return 1
  fi
  host=$(read_env_assignment_value "$rust_env" "HTTP_HOST")
  [ -z "$host" ] && host="$(desired_service_bind_host)"
  port=$(read_env_assignment_value "$rust_env" "HTTP_PORT")
  [ -z "$port" ] && port="$(desired_service_bind_port)"
  http_path=$(read_env_assignment_value "$rust_env" "HTTP_PATH")
  [ -z "$http_path" ] && http_path="${HTTP_PATH:-/mcp/}"

  # GH#243: announce exactly what is about to be touched before touching it.
  info "About to rewrite LaunchAgent plist ${plist_path} (program: ${DEST}/${BIN_CLI}) and restart it via launchctl bootout/bootstrap"
  if ! write_launchd_service_plist "$plist_path" "$DEST/$BIN_CLI" "$HOME" "$storage_root" "$database_url" "$bearer_token" "$host" "$port" "$http_path"
  then
    warn "Failed to rewrite LaunchAgent plist with Rust config environment."
    return 1
  fi

  local uid
  uid="$(id -u)"
  launchctl bootout "gui/${uid}" "$plist_path" >/dev/null 2>&1 || true
  if ! launchctl bootstrap "gui/${uid}" "$plist_path" >/dev/null 2>&1; then
    warn "LaunchAgent plist was updated, but launchctl could not restart it automatically."
    return 1
  fi

  verbose "remote_http_readiness:launchd_env_repaired plist=${plist_path}"
  return 0
}

ensure_remote_http_client_readiness() {
  local target_rc
  if has_remote_http_client_targets; then
    target_rc=0
  else
    target_rc=$?
    if [ "$target_rc" -eq 1 ]; then
      verbose "remote_http_readiness:skip reason=no_remote_http_clients"
      return 0
    fi
    err "Remote MCP client authority discovery failed; refusing to report readiness."
    return "$target_rc"
  fi

  local desired_url
  desired_url="$(desired_mcp_http_url)"
  info "Verifying local MCP HTTP endpoint for remote clients"

  if probe_remote_http_endpoint; then
    ok "Remote MCP endpoint ready at ${desired_url}"
    verbose "remote_http_readiness:healthy detail=${REMOTE_HTTP_PROBE_DETAIL}"
    return 0
  fi

  warn "Remote MCP endpoint is not healthy at ${desired_url}"
  [ -n "${REMOTE_HTTP_PROBE_DETAIL:-}" ] && warn "  Probe detail: ${REMOTE_HTTP_PROBE_DETAIL}"

  # GH#243: never install/rewrite/restart a background service for a
  # non-default --dest or when --no-service was passed.
  if ! service_management_allowed; then
    warn "Skipping background service management: ${SERVICE_MANAGEMENT_SKIP_REASON}"
    warn "No service unit was installed, modified, enabled, or restarted."
    warn "Start a local HTTP server manually with: ${DEST}/${BIN_CLI} serve-http --no-tui"
    verbose "remote_http_readiness:skip_service_management reason=${SERVICE_MANAGEMENT_SKIP_REASON}"
    return 0
  fi

  if ! platform_supports_user_service_management; then
    warn "Automatic background service setup is not supported in this environment."
    warn "Start a local HTTP server with: ${DEST}/${BIN_CLI} serve-http --no-tui"
    return 0
  fi

  if ! "$DEST/$BIN_CLI" service install --help 7<&- 8<&- >/dev/null 2>&1; then
    err "This build does not expose 'am service install'; cannot start the required background service."
    err "Start a local HTTP server with: ${DEST}/${BIN_CLI} serve-http --no-tui"
    return 1
  fi

  # GH#243: announce exactly what is about to be touched before touching it.
  local service_unit_desc
  case "${OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}" in
    darwin) service_unit_desc="LaunchAgent com.agent-mail (${HOME}/Library/LaunchAgents/com.agent-mail.plist)" ;;
    *)      service_unit_desc="systemd user unit agent-mail.service (${HOME}/.config/systemd/user/agent-mail.service)" ;;
  esac
  info "About to install/enable/restart ${service_unit_desc}"
  info "  via: ${DEST}/${BIN_CLI} service install (ExecStart will point at ${DEST}/${BIN_CLI})"
  local service_output=""
  # A service may outlive this installer; it must not inherit our lock handles.
  if service_output=$("$DEST/$BIN_CLI" service install --host "$(desired_service_bind_host)" --port "$(desired_service_bind_port)" 7<&- 8<&- 2>&1); then
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "remote_http_readiness:service ${line}"
    done <<< "$service_output"
    if ! repair_launchd_service_env_from_rust_config; then
      err "LaunchAgent environment could not be bound to the durable installer credential."
      return 1
    fi
  else
    if service_setup_unavailable_failure "$service_output"; then
      warn "Automatic background service setup is not available in this environment."
      if [ -n "$service_output" ]; then
        while IFS= read -r line; do
          [ -n "$line" ] && warn "  ${line}"
        done <<< "$service_output"
      fi
      warn "Start a local HTTP server manually with: ${DEST}/${BIN_CLI} serve-http --no-tui"
      return 0
    fi

    err "Automatic background service setup failed."
    if [ -n "$service_output" ]; then
      while IFS= read -r line; do
        [ -n "$line" ] && err "  ${line}"
      done <<< "$service_output"
    fi
    err "You can still start a local HTTP server manually with: ${DEST}/${BIN_CLI} serve-http --no-tui"
    return 1
  fi

  if wait_for_remote_http_endpoint 20; then
    ok "Background Agent Mail HTTP service is ready for remote clients"
    verbose "remote_http_readiness:service_ready detail=${REMOTE_HTTP_PROBE_DETAIL}"
    return 0
  fi

  # The service install returned 0 but the endpoint never came up. This was
  # the exact failure mode in #96 (systemd CHDIR crash-loop) where the
  # installer said "ok" while every MCP client saw zero tools. Surface it as
  # an ERR and fail the installer so orchestrators such as ACFS cannot mark a
  # broken remote-MCP setup as successful.
  err "Background service was installed, but the MCP HTTP endpoint is still not healthy."
  # `service status` returns non-zero when the service is failing (which is
  # exactly the case that lands us here), so capture its output
  # unconditionally — otherwise a `if service_output=$(...); then` would drop
  # the diagnostic lines on the floor precisely when they're most needed.
  local service_output=""
  service_output=$("$DEST/$BIN_CLI" service status 7<&- 8<&- 2>&1 || true)
  if [ -n "$service_output" ]; then
    while IFS= read -r line; do
      if [ -n "$line" ]; then
        err "  status: ${line}"
        verbose "remote_http_readiness:status ${line}"
      fi
    done <<< "$service_output"
  fi
  err "Diagnose with:  ${DEST}/${BIN_CLI} service status"
  err "Or start a foreground server manually with:  ${DEST}/${BIN_CLI} serve-http --no-tui"
  err "MCP clients (Claude Code, Cursor, Codex, …) will see zero tools until this is resolved."
  return 1
}

resolve_setup_http_bearer_token() {
  if [ -n "${HTTP_BEARER_TOKEN:-}" ]; then
    printf '%s' "$HTTP_BEARER_TOKEN"
    return 0
  fi
  resolve_migrated_bearer_token
}

# Insert or create an mcp-agent-mail entry in a TOML config file.
# Handles Codex CLI's ~/.codex/config.toml with [mcp_servers.mcp_agent_mail].
# Returns: 0=configured, 1=unchanged, 2=error.
setup_single_toml_config() {
  local tool="$1"
  local config_path="$2"
  local _binary_path="${3:-}"
  local section_header='[mcp_servers.mcp_agent_mail]'
  local desired_url
  desired_url="$(desired_mcp_http_url)"
  local desired_startup_timeout_sec="30"
  local bearer_token
  bearer_token="$(resolve_setup_http_bearer_token)"
  local desired_auth_header=""
  local tmp_file=""
  local backup=""
  local source_identity=""

  ensure_private_file_target_path "$config_path" "TOML config" || return 2

  if [ -n "$bearer_token" ]; then
    desired_auth_header="Bearer ${bearer_token}"
  fi

  if [ ! -f "$config_path" ]; then
    # File doesn't exist — create it with just the MCP section. Never open
    # the destination through its pathname: a pre-existing leaf symlink or
    # a hard link aliasing a tracked project file would receive the bearer
    # token. Create through no-follow, component-verified, atomic
    # replacement instead; without python3 that authority cannot be
    # established, so fail closed.
    if ! command -v python3 >/dev/null 2>&1; then
      verbose "setup_toml_config:skip_no_python3 tool=${tool} path=${config_path}"
      return 2
    fi
    local create_result
    create_result=$(python3 - "$config_path" "$section_header" "$desired_url" "$desired_startup_timeout_sec" "$desired_auth_header" <<'PY'
import os
import stat
import sys
import time

config_path, section_header, desired_url, desired_startup_timeout_sec, desired_auth_header = sys.argv[1:6]


def path_has_symlink_component(path: str) -> bool:
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component:
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(metadata.st_mode):
            return True
    return False


def ensure_real_directory_tree(path: str) -> None:
    _, raw_tail = os.path.splitdrive(path)
    if any(component == ".." for component in raw_tail.split(os.sep)):
        raise OSError(f"refusing parent traversal in config directory: {path}")
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component or component == ".":
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current)
            except FileExistsError:
                # Another process may have created the component after the
                # lstat. Re-inspect it instead of assuming it is a directory.
                pass
            metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise OSError(f"refusing symlinked config parent: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise OSError(f"config parent component is not a directory: {current}")


def sync_parent_directory(path: str) -> None:
    if os.name != "posix":
        return
    parent = os.path.dirname(path) or "."
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(parent, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_config_atomic(path: str, text: str, mode: int) -> None:
    parent = os.path.dirname(path) or "."
    ensure_real_directory_tree(parent)

    basename = os.path.basename(path)
    temp_path = ""
    for attempt in range(1024):
        candidate = os.path.join(
            parent,
            f".{basename}.{os.getpid()}.{time.time_ns()}.{attempt}.tmp",
        )
        try:
            fd = os.open(
                candidate,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        temp_path = candidate
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        break
    if not temp_path:
        raise OSError(f"could not create a unique temporary config next to {path}")

    try:
        target_metadata = os.lstat(path)
    except FileNotFoundError:
        target_metadata = None
    if target_metadata is not None and not stat.S_ISREG(target_metadata.st_mode):
        raise OSError(f"refusing non-regular config target: {path}")
    if path_has_symlink_component(parent):
        raise OSError(f"refusing symlinked config parent: {parent}")
    # Renaming onto the target replaces the directory entry itself, so a
    # hard link aliasing the previous inode keeps its original bytes and
    # metadata untouched.
    os.replace(temp_path, path)
    sync_parent_directory(path)


if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
lines = [
    section_header,
    f'url = "{desired_url}"',
    f"startup_timeout_sec = {desired_startup_timeout_sec}",
]
if desired_auth_header:
    lines.append(f'http_headers = {{ Authorization = "{desired_auth_header}" }}')
try:
    ensure_real_directory_tree(os.path.dirname(config_path) or ".")
except OSError:
    print("ERROR:unsafe_parent")
    raise SystemExit(0)
write_config_atomic(config_path, "\n".join(lines) + "\n", 0o600)
print("OK:created")
PY
) || true
    case "$create_result" in
      OK:created)
        verbose "setup_toml_config:created tool=${tool} path=${config_path}"
        return 0
        ;;
      ERROR:*)
        verbose "setup_toml_config:create_refused tool=${tool} path=${config_path} ${create_result}"
        return 2
        ;;
      *)
        verbose "setup_toml_config:unknown_create_result tool=${tool} result=${create_result}"
        return 2
        ;;
    esac
  fi

  # The awk rewrite lands on a private, O_EXCL-created temporary in the
  # destination directory; a predictable name could be pre-created as a
  # symlink so the credential-bearing rewrite flows into someone else's
  # inode. Publish with the same private backup/replace helpers as config.env.
  source_identity=$(private_file_identity "$config_path") || return 2
  if ! tmp_file=$(umask 077; mktemp "${config_path}.tmp.mcp-agent-mail.XXXXXX"); then
    verbose "setup_toml_config:error tool=${tool} path=${config_path} reason=tmp_create_failed"
    return 2
  fi

  if ! awk \
    -v section_header="$section_header" \
    -v desired_url="$desired_url" \
    -v desired_startup_timeout_sec="$desired_startup_timeout_sec" \
    -v desired_auth_header="$desired_auth_header" '
    function flush_section() {
      if (!saw_url_in_section) {
        print "url = \"" desired_url "\""
      }
      if (!saw_startup_timeout_in_section) {
        print "startup_timeout_sec = " desired_startup_timeout_sec
      }
      if (!saw_http_headers_in_section && desired_auth_header != "") {
        print "http_headers = { Authorization = \"" desired_auth_header "\" }"
      }
    }

    BEGIN {
      in_section = 0
      in_subtable = 0
      saw_section = 0
      saw_url_in_section = 0
      saw_startup_timeout_in_section = 0
      saw_http_headers_in_section = 0
      duplicate_section = 0
    }

    # Match the canonical section header (underscore form).
    /^\[mcp_servers\.mcp_agent_mail\]([[:space:]]*#.*)?[[:space:]]*$/ {
      if (in_section || in_subtable) {
        flush_section()
      }
      if (saw_section) {
        # Duplicate section — skip it entirely.  The first occurrence
        # already has all the desired keys.
        duplicate_section = 1
        in_section = 0
        in_subtable = 0
        next
      }
      in_section = 1
      in_subtable = 0
      saw_section = 1
      saw_url_in_section = 0
      saw_startup_timeout_in_section = 0
      saw_http_headers_in_section = 0
      duplicate_section = 0
      print
      next
    }

    # Match the hyphenated variant — bare or quoted (normalize to underscore).
    /^\[mcp_servers\.(mcp-agent-mail|"mcp-agent-mail")\]([[:space:]]*#.*)?[[:space:]]*$/ {
      if (in_section || in_subtable) {
        flush_section()
      }
      if (saw_section) {
        duplicate_section = 1
        in_section = 0
        in_subtable = 0
        next
      }
      in_section = 1
      in_subtable = 0
      saw_section = 1
      saw_url_in_section = 0
      saw_startup_timeout_in_section = 0
      saw_http_headers_in_section = 0
      duplicate_section = 0
      # Normalize hyphenated form to underscore
      print section_header
      next
    }

    # Match sub-tables like [mcp_servers.mcp_agent_mail.http_headers].
    # These are part of the mcp_agent_mail section and must be absorbed
    # (our output uses inline table syntax instead).
    /^\[mcp_servers\.mcp_agent_mail\./ || /^\[mcp_servers\.(mcp-agent-mail|"mcp-agent-mail")\./ {
      in_subtable = 1
      in_section = 0
      # Do not print the sub-table header — we use inline form.
      # Mark http_headers as seen so flush_section does not re-emit it.
      if ($0 ~ /http_headers/) {
        saw_http_headers_in_section = 1
        if (desired_auth_header != "") {
          # Emit the inline form instead (will appear at the end of
          # the main section via flush_section if not already emitted).
        }
      }
      next
    }

    # Any other [section] header ends our section/subtable.
    /^\[/ {
      if (in_section) {
        flush_section()
      }
      in_section = 0
      in_subtable = 0
      duplicate_section = 0
    }

    {
      # Skip lines belonging to a duplicate section.
      if (duplicate_section) {
        next
      }
      # Skip lines belonging to a sub-table we are absorbing.
      if (in_subtable) {
        # Capture Authorization value from the sub-table if present.
        if ($0 ~ /^[[:space:]]*Authorization[[:space:]]*=/) {
          # Already handled via desired_auth_header
        }
        next
      }

      if (in_section && $0 ~ /^[[:space:]]*(url|httpUrl)[[:space:]]*=/) {
        print "url = \"" desired_url "\""
        saw_url_in_section = 1
        next
      }
      if (in_section && $0 ~ /^[[:space:]]*startup_timeout_sec[[:space:]]*=/) {
        print "startup_timeout_sec = " desired_startup_timeout_sec
        saw_startup_timeout_in_section = 1
        next
      }
      if (in_section && $0 ~ /^[[:space:]]*http_headers[[:space:]]*=/) {
        if (desired_auth_header != "") {
          print "http_headers = { Authorization = \"" desired_auth_header "\" }"
        } else {
          print
        }
        saw_http_headers_in_section = 1
        next
      }
      if (in_section && $0 ~ /^[[:space:]]*bearer_token_env_var[[:space:]]*=/) {
        if (desired_auth_header != "") {
          print "http_headers = { Authorization = \"" desired_auth_header "\" }"
          saw_http_headers_in_section = 1
        }
        next
      }
      if (in_section && $0 ~ /^[[:space:]]*(command|args)[[:space:]]*=/) {
        next
      }
      print
    }

    END {
      if (in_section) {
        flush_section()
      }
      if (!saw_section) {
        if (NR > 0) {
          print ""
        }
        print section_header
        print "url = \"" desired_url "\""
        print "startup_timeout_sec = " desired_startup_timeout_sec
        if (desired_auth_header != "") {
          print "http_headers = { Authorization = \"" desired_auth_header "\" }"
        }
      }
    }
  ' "$config_path" > "$tmp_file"; then
    rm -f "$tmp_file"
    verbose "setup_toml_config:error tool=${tool} path=${config_path}"
    return 2
  fi

  if cmp -s "$config_path" "$tmp_file" \
    && private_file_security_identity "$config_path" >/dev/null; then
    rm -f "$tmp_file"
    verbose "setup_toml_config:unchanged tool=${tool} path=${config_path}"
    return 1
  fi

  if [ "$(private_file_identity "$config_path")" != "$source_identity" ]; then
    verbose "setup_toml_config:error tool=${tool} path=${config_path} reason=source_changed"
    return 2
  fi
  backup_envfile_if_present "$config_path" "TOML config" || return 2
  backup="$PRIVATE_BACKUP_PATH"
  if [ "$(private_file_identity "$config_path")" != "$source_identity" ]; then
    verbose "setup_toml_config:error tool=${tool} path=${config_path} reason=source_changed_after_backup"
    return 2
  fi
  write_private_file_atomic "$config_path" "TOML config" < "$tmp_file" || return 2
  verbose "setup_toml_config:updated tool=${tool} path=${config_path} backup=${backup}"
  return 0
}

setup_single_standard_http_json_config() {
  local tool="$1"
  local config_path="$2"
  local desired_url
  desired_url="$(desired_mcp_http_url)"
  local bearer_token
  bearer_token="$(resolve_setup_http_bearer_token)"
  local desired_auth_header=""

  if [ -n "$bearer_token" ]; then
    desired_auth_header="Bearer ${bearer_token}"
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    verbose "setup_standard_http_json:skip_no_python3 tool=${tool} path=${config_path}"
    return 2
  fi

  local result
  result=$(python3 - "$tool" "$config_path" "$desired_url" "$desired_auth_header" <<'PY'
import json
import os
import stat
import sys
import time
from datetime import datetime, timezone

tool, config_path, desired_url, desired_auth_header = sys.argv[1:5]


def path_has_symlink_component(path: str) -> bool:
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component:
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(metadata.st_mode):
            return True
    return False


def ensure_real_directory_tree(path: str) -> None:
    _, raw_tail = os.path.splitdrive(path)
    if any(component == ".." for component in raw_tail.split(os.sep)):
        raise OSError(f"refusing parent traversal in config directory: {path}")
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component or component == ".":
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current)
            except FileExistsError:
                # Another process may have created the component after the
                # lstat. Re-inspect it instead of assuming it is a directory.
                pass
            metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise OSError(f"refusing symlinked config parent: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise OSError(f"config parent component is not a directory: {current}")


def load_config(path: str):
    try:
        # O_NONBLOCK prevents a hostile or accidental FIFO target from
        # hanging the installer before we can reject its file type.
        flags = (
            os.O_RDONLY
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_NONBLOCK", 0)
        )
        fd = os.open(path, flags)
    except FileNotFoundError:
        return b"", None
    metadata = os.fstat(fd)
    if not stat.S_ISREG(metadata.st_mode):
        os.close(fd)
        raise ValueError("config target is not a regular file")
    with os.fdopen(fd, "rb") as handle:
        raw = handle.read()
        mode = stat.S_IMODE(metadata.st_mode)
    return raw, mode


def sync_parent_directory(path: str) -> None:
    if os.name != "posix":
        return
    parent = os.path.dirname(path) or "."
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(parent, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_backup(path: str, raw: bytes, mode: int) -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
    for attempt in range(1024):
        suffix = time.time_ns()
        backup = f"{path}.{stamp}.{suffix}.{attempt}.bak"
        try:
            fd = os.open(
                backup,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        with os.fdopen(fd, "wb") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(raw)
            handle.flush()
            os.fsync(handle.fileno())
        sync_parent_directory(backup)
        return backup
    raise OSError(f"could not create a unique backup for {path}")


def write_config_atomic(path: str, text: str, mode: int) -> None:
    parent = os.path.dirname(path) or "."
    ensure_real_directory_tree(parent)

    basename = os.path.basename(path)
    temp_path = ""
    for attempt in range(1024):
        candidate = os.path.join(
            parent,
            f".{basename}.{os.getpid()}.{time.time_ns()}.{attempt}.tmp",
        )
        try:
            fd = os.open(
                candidate,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        temp_path = candidate
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        break
    if not temp_path:
        raise OSError(f"could not create a unique temporary config next to {path}")

    try:
        target_metadata = os.lstat(path)
    except FileNotFoundError:
        target_metadata = None
    if target_metadata is not None and not stat.S_ISREG(target_metadata.st_mode):
        raise OSError(f"refusing non-regular config target: {path}")
    if path_has_symlink_component(parent):
        raise OSError(f"refusing symlinked config parent: {parent}")
    os.replace(temp_path, path)
    sync_parent_directory(path)


def parse_json(text: str):
    if text.startswith("\ufeff"):
        text = text[1:]
    if not text.strip():
        return {}
    return json.loads(text)


def dump_json(doc) -> str:
    return json.dumps(doc, indent=2, ensure_ascii=False) + "\n"


if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)

try:
    raw, existing_mode = load_config(config_path)
except ValueError:
    print("ERROR:non_regular_target")
    raise SystemExit(0)
except OSError as error:
    print(f"ERROR:read_failed_{error.errno}")
    raise SystemExit(0)
try:
    text = raw.decode("utf-8")
except UnicodeDecodeError:
    print("ERROR:not_utf8")
    raise SystemExit(0)
try:
    doc = parse_json(text)
except json.JSONDecodeError:
    print("ERROR:invalid_json")
    raise SystemExit(0)
if not isinstance(doc, dict):
    print("ERROR:not_object")
    raise SystemExit(0)

container_keys = ("mcpServers", "servers", "mcp", "mcp_servers")
if tool == "omp":
    existing_container = doc.get("mcpServers")
    if existing_container is not None and not isinstance(existing_container, dict):
        print("ERROR:mcp_servers_not_object")
        raise SystemExit(0)
    container_key = "mcpServers"
    if existing_container is None:
        doc[container_key] = {}
else:
    container_key = None
    for key in container_keys:
        value = doc.get(key)
        if isinstance(value, dict):
            container_key = key
            break
    if container_key is None:
        container_key = "mcpServers"
        doc[container_key] = {}

container = doc[container_key]
entry_names = (
    ("mcp-agent-mail", "mcp_agent_mail", "agent-mail")
    if tool == "omp"
    else ("mcp-agent-mail", "mcp_agent_mail")
)
entry_key = "mcp-agent-mail"
for candidate in entry_names:
    value = container.get(candidate)
    if isinstance(value, dict):
        entry_key = candidate
        break

existing_entry = container.get(entry_key)
if tool == "omp" and not isinstance(existing_entry, dict):
    for legacy_key in ("servers", "mcp", "mcp_servers"):
        legacy_container = doc.get(legacy_key)
        if not isinstance(legacy_container, dict):
            continue
        for candidate in entry_names:
            candidate_entry = legacy_container.get(candidate)
            if isinstance(candidate_entry, dict):
                existing_entry = candidate_entry
                break
        if isinstance(existing_entry, dict):
            break
if not isinstance(existing_entry, dict):
    existing_entry = {}

# OMP accepts arbitrary server names, but Agent Mail owns one canonical key.
# Always migrate historical aliases instead of refreshing them in place and
# leaving setup/status with multiple possible authorities.
if tool == "omp":
    entry_key = "mcp-agent-mail"

managed_entry_keys = {
    "command",
    "args",
    "cwd",
    "environment",
    "env",
    "transport",
    "httpUrl",
    "http_headers",
    "bearer_token_env_var",
}
if tool == "omp":
    # OMP resolves explicit OAuth metadata after loading configured headers;
    # a stale credential can therefore replace the bearer written below.
    managed_entry_keys.update({"auth", "oauth"})

new_entry = {
    key: value
    for key, value in existing_entry.items()
    if key not in managed_entry_keys
}
new_entry["type"] = "http"
new_entry["url"] = desired_url
if tool == "omp":
    new_entry["enabled"] = True

headers = new_entry.get("headers")
if headers is not None and not isinstance(headers, dict):
    headers = None
if headers is None:
    headers = {}

headers = {
    key: value for key, value in headers.items() if key.lower() != "authorization"
}
if desired_auth_header:
    headers["Authorization"] = desired_auth_header

if headers:
    new_entry["headers"] = headers
else:
    new_entry.pop("headers", None)

container[entry_key] = new_entry
for candidate in entry_names:
    if candidate != entry_key:
        container.pop(candidate, None)

if tool == "omp":
    for legacy_key in ("servers", "mcp", "mcp_servers"):
        legacy_container = doc.get(legacy_key)
        if not isinstance(legacy_container, dict):
            continue
        for candidate in entry_names:
            legacy_container.pop(candidate, None)
    disabled_servers = doc.get("disabledServers")
    if disabled_servers is not None and not isinstance(disabled_servers, list):
        print("ERROR:disabled_servers_not_array")
        raise SystemExit(0)
    if isinstance(disabled_servers, list):
        if any(not isinstance(name, str) for name in disabled_servers):
            print("ERROR:disabled_servers_entries_not_strings")
            raise SystemExit(0)
        doc["disabledServers"] = [
            name
            for name in disabled_servers
            if name not in entry_names
        ]
    enabled_servers = doc.get("enabledServers")
    if enabled_servers is not None and not isinstance(enabled_servers, list):
        print("ERROR:enabled_servers_not_array")
        raise SystemExit(0)
    if isinstance(enabled_servers, list):
        if any(not isinstance(name, str) for name in enabled_servers):
            print("ERROR:enabled_servers_entries_not_strings")
            raise SystemExit(0)
        doc["enabledServers"] = [
            name
            for name in enabled_servers
            if name == entry_key or name not in entry_names
        ]
new_text = dump_json(doc)
# Secret-capable configs and backups are owner-readable/writable, never
# group/other-accessible. Intersecting old mode 0040 with 0600 yields 0000.
effective_mode = 0o600
permissions_need_tightening = (
    existing_mode is not None and effective_mode != existing_mode
)
if new_text == dump_json(parse_json(text)) and not permissions_need_tightening:
    print("SKIP:unchanged")
    raise SystemExit(0)

parent_dir = os.path.dirname(config_path)
if parent_dir:
    try:
        ensure_real_directory_tree(parent_dir)
    except OSError:
        print("ERROR:unsafe_parent")
        raise SystemExit(0)
if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
if existing_mode is not None:
    backup = write_backup(config_path, raw, effective_mode)
else:
    backup = ""
write_config_atomic(config_path, new_text, effective_mode)

if backup:
    print(f"OK:updated backup={backup}")
else:
    print("OK:created")
PY
) || true

  case "$result" in
    SKIP:unchanged)
      verbose "setup_standard_http_json:unchanged tool=${tool} path=${config_path}"
      return 1
      ;;
    OK:*)
      verbose "setup_standard_http_json:configured tool=${tool} path=${config_path} ${result}"
      return 0
      ;;
    ERROR:*)
      verbose "setup_standard_http_json:error tool=${tool} path=${config_path} ${result}"
      return 2
      ;;
    *)
      verbose "setup_standard_http_json:unknown_result tool=${tool} path=${config_path} ${result}"
      return 2
      ;;
  esac
}

# Insert or create an mcp-agent-mail entry in an OpenCode `opencode.json`.
# OpenCode reads MCP servers from the top-level `mcp` object (NOT the
# Claude-style `mcpServers`), and mcp-agent-mail's `serve` runs an HTTP
# runtime, so the entry is a remote server (`type: "remote"` + `url`),
# never a stdio/local command. Mirrors the Rust `am setup` path
# (crates/mcp-agent-mail-core/src/setup.rs OpenCode arm). See GH#165.
setup_single_opencode_json_config() {
  local tool="$1"
  local config_path="$2"
  local desired_url
  desired_url="$(desired_mcp_http_url)"
  local bearer_token
  bearer_token="$(resolve_setup_http_bearer_token)"
  local desired_auth_header=""

  if [ -n "$bearer_token" ]; then
    desired_auth_header="Bearer ${bearer_token}"
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    verbose "setup_opencode_json:skip_no_python3 tool=${tool} path=${config_path}"
    return 2
  fi

  local result
  result=$(python3 - "$config_path" "$desired_url" "$desired_auth_header" <<'PY'
import json
import os
import re
import stat
import sys
import time
from datetime import datetime, timezone

config_path, desired_url, desired_auth_header = sys.argv[1:4]

ENTRY_NAMES = ("mcp-agent-mail", "mcp_agent_mail")


def path_has_symlink_component(path: str) -> bool:
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component:
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(metadata.st_mode):
            return True
    return False


def ensure_real_directory_tree(path: str) -> None:
    _, raw_tail = os.path.splitdrive(path)
    if any(component == ".." for component in raw_tail.split(os.sep)):
        raise OSError(f"refusing parent traversal in config directory: {path}")
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component or component == ".":
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current)
            except FileExistsError:
                # Another process may have created the component after the
                # lstat. Re-inspect it instead of assuming it is a directory.
                pass
            metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise OSError(f"refusing symlinked config parent: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise OSError(f"config parent component is not a directory: {current}")


def load_config_bytes(path: str):
    try:
        # O_NONBLOCK prevents a hostile or accidental FIFO target from
        # hanging the installer before we can reject its file type.
        flags = (
            os.O_RDONLY
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_NONBLOCK", 0)
        )
        fd = os.open(path, flags)
    except FileNotFoundError:
        return b"", None
    metadata = os.fstat(fd)
    if not stat.S_ISREG(metadata.st_mode):
        os.close(fd)
        raise ValueError("config target is not a regular file")
    with os.fdopen(fd, "rb") as handle:
        raw = handle.read()
    return raw, stat.S_IMODE(metadata.st_mode)


def sync_parent_directory(path: str) -> None:
    if os.name != "posix":
        return
    parent = os.path.dirname(path) or "."
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(parent, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_backup(path: str, raw: bytes, mode: int) -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
    for attempt in range(1024):
        suffix = time.time_ns()
        backup = f"{path}.{stamp}.{suffix}.{attempt}.bak"
        try:
            fd = os.open(
                backup,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        with os.fdopen(fd, "wb") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(raw)
            handle.flush()
            os.fsync(handle.fileno())
        sync_parent_directory(backup)
        return backup
    raise OSError(f"could not create a unique backup for {path}")


def write_config_atomic(path: str, text: str, mode: int) -> None:
    parent = os.path.dirname(path) or "."
    ensure_real_directory_tree(parent)

    basename = os.path.basename(path)
    temp_path = ""
    for attempt in range(1024):
        candidate = os.path.join(
            parent,
            f".{basename}.{os.getpid()}.{time.time_ns()}.{attempt}.tmp",
        )
        try:
            fd = os.open(
                candidate,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        temp_path = candidate
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        break
    if not temp_path:
        raise OSError(f"could not create a unique temporary config next to {path}")

    try:
        target_metadata = os.lstat(path)
    except FileNotFoundError:
        target_metadata = None
    if target_metadata is not None and not stat.S_ISREG(target_metadata.st_mode):
        raise OSError(f"refusing non-regular config target: {path}")
    if path_has_symlink_component(parent):
        raise OSError(f"refusing symlinked config parent: {parent}")
    # Renaming onto the target replaces the directory entry itself, so a
    # hard link aliasing the previous inode keeps its original bytes and
    # metadata untouched while the credential-bearing payload lands on a
    # fresh inode that no tracked project file can alias.
    os.replace(temp_path, path)
    sync_parent_directory(path)


def parse_json(text: str):
    if text.startswith("\ufeff"):
        text = text[1:]
    if not text.strip():
        return {}
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        cleaned = re.sub(r"//.*?\n", "\n", text)
        cleaned = re.sub(r"/\*.*?\*/", "", cleaned, flags=re.DOTALL)
        cleaned = re.sub(r",\s*([}\]])", r"\1", cleaned)
        return json.loads(cleaned)


def dump_json(doc) -> str:
    return json.dumps(doc, indent=2, ensure_ascii=False) + "\n"


if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)

try:
    raw, existing_mode = load_config_bytes(config_path)
except ValueError:
    print("ERROR:non_regular_target")
    raise SystemExit(0)
except OSError as error:
    print(f"ERROR:read_failed_{error.errno}")
    raise SystemExit(0)
try:
    text = raw.decode("utf-8")
except UnicodeDecodeError:
    print("ERROR:not_utf8")
    raise SystemExit(0)
try:
    doc = parse_json(text)
except json.JSONDecodeError:
    print("ERROR:invalid_json")
    raise SystemExit(0)
if not isinstance(doc, dict):
    print("ERROR:not_object")
    raise SystemExit(0)

# OpenCode reads MCP servers ONLY from the top-level `mcp` object.
container = doc.get("mcp")
if not isinstance(container, dict):
    container = {}
    doc["mcp"] = container

entry_key = "mcp-agent-mail"
for candidate in ENTRY_NAMES:
    if isinstance(container.get(candidate), dict):
        entry_key = candidate
        break

existing_entry = container.get(entry_key)
if not isinstance(existing_entry, dict):
    existing_entry = {}

# Preserve any unrelated fields the user added, but drop stdio/local and
# stale transport keys so the remote entry is clean and authoritative.
# Keep `type`/`url`/`enabled` if present so they are overwritten in place
# (stable key order) and a re-run is a true no-op (SKIP:unchanged).
new_entry = {
    key: value
    for key, value in existing_entry.items()
    if key not in {"command", "args", "environment", "env", "transport", "httpUrl"}
}
new_entry["type"] = "remote"
new_entry["url"] = desired_url
new_entry["enabled"] = True

headers = new_entry.get("headers")
if not isinstance(headers, dict):
    headers = {}
if desired_auth_header:
    headers["Authorization"] = desired_auth_header
if headers:
    new_entry["headers"] = headers
else:
    new_entry.pop("headers", None)

container[entry_key] = new_entry

# Self-heal: older installer versions wrote a dead entry under the
# Claude-style `mcpServers` key, which OpenCode ignores. Remove our entry
# there and drop the container if it is now empty.
legacy = doc.get("mcpServers")
if isinstance(legacy, dict):
    for candidate in ENTRY_NAMES:
        legacy.pop(candidate, None)
    if not legacy:
        doc.pop("mcpServers", None)

new_text = dump_json(doc)
effective_mode = 0o600
permissions_need_tightening = (
    existing_mode is not None and existing_mode != effective_mode
)
if new_text == dump_json(parse_json(text)) and not permissions_need_tightening:
    print("SKIP:unchanged")
    raise SystemExit(0)

parent_dir = os.path.dirname(config_path)
if parent_dir:
    try:
        ensure_real_directory_tree(parent_dir)
    except OSError:
        print("ERROR:unsafe_parent")
        raise SystemExit(0)
if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
if existing_mode is not None:
    backup = write_backup(config_path, raw, effective_mode)
else:
    backup = ""
write_config_atomic(config_path, new_text, effective_mode)

if backup:
    print(f"OK:updated backup={backup}")
else:
    print("OK:created")
PY
) || true

  case "$result" in
    SKIP:unchanged)
      verbose "setup_opencode_json:unchanged tool=${tool} path=${config_path}"
      return 1
      ;;
    OK:*)
      verbose "setup_opencode_json:configured tool=${tool} path=${config_path} ${result}"
      return 0
      ;;
    ERROR:*)
      verbose "setup_opencode_json:error tool=${tool} path=${config_path} ${result}"
      return 2
      ;;
    *)
      verbose "setup_opencode_json:unknown_result tool=${tool} path=${config_path} ${result}"
      return 2
      ;;
  esac
}

# Insert or create an mcp-agent-mail entry in a JSON config file.
# Uses python3/jq for JSON manipulation if available, otherwise sed-based.
setup_single_mcp_config() {
  local tool="$1"
  local config_path="$2"
  local binary_path="$3"
  local bearer_token="$4"
  local storage_root="${5:-}"

  verbose "setup_mcp_config:start tool=${tool} path=${config_path}"

  # TOML configs (e.g. Codex ~/.codex/config.toml) — handle separately
  case "$config_path" in
    *.toml)
      setup_single_toml_config "$tool" "$config_path" "$binary_path"
      return $?
      ;;
  esac

  case "$tool" in
    codex|omp)
      # Both clients consume the standard `mcpServers` HTTP shape. OMP cannot
      # use the legacy stdio entry emitted by the generic fallback below.
      setup_single_standard_http_json_config "$tool" "$config_path"
      return $?
      ;;
  esac

  if [ "$tool" = "opencode" ]; then
    setup_single_opencode_json_config "$tool" "$config_path"
    return $?
  fi

  # Build the server entry JSON
  local env_block=""
  if [ -n "$bearer_token" ] && [ -n "$storage_root" ]; then
    env_block="\"env\": {\"HTTP_BEARER_TOKEN\": \"${bearer_token}\", \"STORAGE_ROOT\": \"${storage_root}\"}"
  elif [ -n "$bearer_token" ]; then
    env_block="\"env\": {\"HTTP_BEARER_TOKEN\": \"${bearer_token}\"}"
  elif [ -n "$storage_root" ]; then
    env_block="\"env\": {\"STORAGE_ROOT\": \"${storage_root}\"}"
  fi

  local entry_json
  if [ -n "$env_block" ]; then
    entry_json="{\"command\": \"${binary_path}\", \"args\": [], ${env_block}}"
  else
    entry_json="{\"command\": \"${binary_path}\", \"args\": []}"
  fi

  if [ ! -f "$config_path" ]; then
    # Create a new config file. Never open the destination through its
    # pathname: a pre-existing leaf symlink, or a hard link aliasing a
    # tracked project file, would receive the credential-bearing bytes
    # despite an "outside" project-containment verdict. Create through
    # no-follow, component-verified, atomic replacement instead; without
    # python3 that authority cannot be established, so fail closed.
    if ! command -v python3 >/dev/null 2>&1; then
      verbose "setup_mcp_config:skip_no_python3 tool=${tool} path=${config_path}"
      return 2
    fi
    local create_result
    create_result=$(python3 - "$config_path" "$entry_json" <<'PY'
import json
import os
import stat
import sys
import time

config_path, entry_json = sys.argv[1:3]


def path_has_symlink_component(path: str) -> bool:
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component:
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(metadata.st_mode):
            return True
    return False


def ensure_real_directory_tree(path: str) -> None:
    _, raw_tail = os.path.splitdrive(path)
    if any(component == ".." for component in raw_tail.split(os.sep)):
        raise OSError(f"refusing parent traversal in config directory: {path}")
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component or component == ".":
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current)
            except FileExistsError:
                # Another process may have created the component after the
                # lstat. Re-inspect it instead of assuming it is a directory.
                pass
            metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise OSError(f"refusing symlinked config parent: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise OSError(f"config parent component is not a directory: {current}")


def sync_parent_directory(path: str) -> None:
    if os.name != "posix":
        return
    parent = os.path.dirname(path) or "."
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(parent, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_config_atomic(path: str, text: str, mode: int) -> None:
    parent = os.path.dirname(path) or "."
    ensure_real_directory_tree(parent)

    basename = os.path.basename(path)
    temp_path = ""
    for attempt in range(1024):
        candidate = os.path.join(
            parent,
            f".{basename}.{os.getpid()}.{time.time_ns()}.{attempt}.tmp",
        )
        try:
            fd = os.open(
                candidate,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        temp_path = candidate
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        break
    if not temp_path:
        raise OSError(f"could not create a unique temporary config next to {path}")

    try:
        target_metadata = os.lstat(path)
    except FileNotFoundError:
        target_metadata = None
    if target_metadata is not None and not stat.S_ISREG(target_metadata.st_mode):
        raise OSError(f"refusing non-regular config target: {path}")
    if path_has_symlink_component(parent):
        raise OSError(f"refusing symlinked config parent: {parent}")
    # Renaming onto the target replaces the directory entry itself, so a
    # hard link aliasing the previous inode keeps its original bytes and
    # metadata untouched.
    os.replace(temp_path, path)
    sync_parent_directory(path)


if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
try:
    entry = json.loads(entry_json)
except json.JSONDecodeError:
    print("ERROR:bad_entry")
    raise SystemExit(0)
try:
    ensure_real_directory_tree(os.path.dirname(config_path) or ".")
except OSError:
    print("ERROR:unsafe_parent")
    raise SystemExit(0)
doc = {"mcpServers": {"mcp-agent-mail": entry}}
write_config_atomic(config_path, json.dumps(doc, indent=2) + "\n", 0o600)
print("OK:created")
PY
) || true
    case "$create_result" in
      OK:created)
        verbose "setup_mcp_config:created tool=${tool} path=${config_path}"
        return 0
        ;;
      ERROR:*)
        verbose "setup_mcp_config:create_refused tool=${tool} path=${config_path} ${create_result}"
        return 2
        ;;
      *)
        verbose "setup_mcp_config:unknown_create_result tool=${tool} result=${create_result}"
        return 2
        ;;
    esac
  fi

  # File exists — check if mcp-agent-mail entry already present
  if command -v python3 >/dev/null 2>&1; then
    local result
    result=$(python3 - "$config_path" "$entry_json" <<'PY'
import json
import os
import re
import stat
import sys
import time
from datetime import datetime, timezone

config_path, entry_json = sys.argv[1:3]


def path_has_symlink_component(path: str) -> bool:
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component:
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            return False
        if stat.S_ISLNK(metadata.st_mode):
            return True
    return False


def ensure_real_directory_tree(path: str) -> None:
    _, raw_tail = os.path.splitdrive(path)
    if any(component == ".." for component in raw_tail.split(os.sep)):
        raise OSError(f"refusing parent traversal in config directory: {path}")
    absolute = os.path.abspath(path)
    drive, tail = os.path.splitdrive(absolute)
    current = drive + os.sep
    for component in tail.split(os.sep):
        if not component or component == ".":
            continue
        current = os.path.join(current, component)
        try:
            metadata = os.lstat(current)
        except FileNotFoundError:
            try:
                os.mkdir(current)
            except FileExistsError:
                # Another process may have created the component after the
                # lstat. Re-inspect it instead of assuming it is a directory.
                pass
            metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise OSError(f"refusing symlinked config parent: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise OSError(f"config parent component is not a directory: {current}")


def load_config_bytes(path: str):
    try:
        # O_NONBLOCK prevents a hostile or accidental FIFO target from
        # hanging the installer before we can reject its file type.
        flags = (
            os.O_RDONLY
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_NONBLOCK", 0)
        )
        fd = os.open(path, flags)
    except FileNotFoundError:
        return b"", None
    metadata = os.fstat(fd)
    if not stat.S_ISREG(metadata.st_mode):
        os.close(fd)
        raise ValueError("config target is not a regular file")
    with os.fdopen(fd, "rb") as handle:
        raw = handle.read()
    return raw, stat.S_IMODE(metadata.st_mode)


def sync_parent_directory(path: str) -> None:
    if os.name != "posix":
        return
    parent = os.path.dirname(path) or "."
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(parent, flags)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_backup(path: str, raw: bytes, mode: int) -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
    for attempt in range(1024):
        suffix = time.time_ns()
        backup = f"{path}.{stamp}.{suffix}.{attempt}.bak"
        try:
            fd = os.open(
                backup,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        with os.fdopen(fd, "wb") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(raw)
            handle.flush()
            os.fsync(handle.fileno())
        sync_parent_directory(backup)
        return backup
    raise OSError(f"could not create a unique backup for {path}")


def write_config_atomic(path: str, text: str, mode: int) -> None:
    parent = os.path.dirname(path) or "."
    ensure_real_directory_tree(parent)

    basename = os.path.basename(path)
    temp_path = ""
    for attempt in range(1024):
        candidate = os.path.join(
            parent,
            f".{basename}.{os.getpid()}.{time.time_ns()}.{attempt}.tmp",
        )
        try:
            fd = os.open(
                candidate,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
                mode,
            )
        except FileExistsError:
            continue
        temp_path = candidate
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            if os.name == "posix":
                os.fchmod(handle.fileno(), mode)
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        break
    if not temp_path:
        raise OSError(f"could not create a unique temporary config next to {path}")

    try:
        target_metadata = os.lstat(path)
    except FileNotFoundError:
        target_metadata = None
    if target_metadata is not None and not stat.S_ISREG(target_metadata.st_mode):
        raise OSError(f"refusing non-regular config target: {path}")
    if path_has_symlink_component(parent):
        raise OSError(f"refusing symlinked config parent: {parent}")
    # Renaming onto the target replaces the directory entry itself, so a
    # hard link aliasing the previous inode keeps its original bytes and
    # metadata untouched.
    os.replace(temp_path, path)
    sync_parent_directory(path)


if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
try:
    raw, existing_mode = load_config_bytes(config_path)
except ValueError:
    print("ERROR:non_regular_target")
    raise SystemExit(0)
except OSError as error:
    print(f"ERROR:read_failed_{error.errno}")
    raise SystemExit(0)
try:
    text = raw.decode("utf-8")
except UnicodeDecodeError:
    print("ERROR:not_utf8")
    raise SystemExit(0)

# Strip BOM
if text.startswith("\ufeff"):
    text = text[1:]

try:
    doc = json.loads(text)
except json.JSONDecodeError:
    # Try stripping comments and trailing commas (basic JSON5 compat)
    cleaned = re.sub(r"//.*?\n", "\n", text)
    cleaned = re.sub(r"/\*.*?\*/", "", cleaned, flags=re.DOTALL)
    cleaned = re.sub(r",\s*([}\]])", r"\1", cleaned)
    doc = json.loads(cleaned)

if not isinstance(doc, dict):
    print("ERROR:not_object")
    raise SystemExit(0)

# Find existing server container
container_key = None
for key in ["mcpServers", "servers", "mcp", "mcp_servers"]:
    if key in doc and isinstance(doc[key], dict):
        container_key = key
        break

entry_already_present = bool(container_key and "mcp-agent-mail" in doc[container_key])
if entry_already_present and existing_mode == 0o600:
    print("SKIP:already_present")
    raise SystemExit(0)

# Insert only when absent; a permission-only repair preserves the existing entry.
if not entry_already_present:
    try:
        entry = json.loads(entry_json)
    except json.JSONDecodeError:
        print("ERROR:bad_entry")
        raise SystemExit(0)
    if container_key is None:
        container_key = "mcpServers"
        doc[container_key] = {}
    doc[container_key]["mcp-agent-mail"] = entry

parent_dir = os.path.dirname(config_path)
if parent_dir:
    try:
        ensure_real_directory_tree(parent_dir)
    except OSError:
        print("ERROR:unsafe_parent")
        raise SystemExit(0)
if path_has_symlink_component(config_path):
    print("ERROR:symlink_path")
    raise SystemExit(0)
effective_mode = 0o600
backup = write_backup(config_path, raw, effective_mode)
write_config_atomic(config_path, json.dumps(doc, indent=2) + "\n", effective_mode)

print(("OK:updated backup=" if entry_already_present else "OK:inserted backup=") + backup)
PY
) || true

    case "$result" in
      SKIP:already_present)
        verbose "setup_mcp_config:skip_existing tool=${tool} path=${config_path}"
        return 1
        ;;
      OK:inserted*|OK:updated*)
        verbose "setup_mcp_config:inserted tool=${tool} path=${config_path} ${result}"
        return 0
        ;;
      ERROR:*)
        verbose "setup_mcp_config:error tool=${tool} path=${config_path} ${result}"
        return 2
        ;;
      *)
        verbose "setup_mcp_config:unknown_result tool=${tool} result=${result}"
        return 2
        ;;
    esac
  else
    # No python3 — skip JSON manipulation to avoid corruption
    verbose "setup_mcp_config:skip_no_python3 tool=${tool} path=${config_path}"
    return 2
  fi
}

# Register mcp-agent-mail with Claude Code via the supported `claude mcp add`
# CLI. Claude Code reads MCP registrations from ~/.claude.json (a single
# dotfile whose full schema we don't want to hand-edit). This is the supported
# path, handles scoping, and avoids the silent-failure mode reported in #97
# where entries were written to ~/.claude/settings.json and ignored by the
# Claude Code loader.
#
# Return codes:
#   0 — registered (or already present with matching transport/url)
#   1 — skipped cleanly (claude CLI not installed — don't fail the install)
#   2 — attempted but failed
setup_claude_code_mcp_via_cli() {
  # $1: bearer token to register (must match what the other MCP client configs
  # in this installer run are using, so Claude Code and Codex/Cursor/etc. all
  # agree on the same Authorization header).
  local bearer_token="${1:-}"

  if ! command -v claude >/dev/null 2>&1; then
    verbose "setup_claude_code_mcp:skip reason=claude_cli_not_available"
    return 1
  fi

  local desired_url
  desired_url="$(desired_mcp_http_url)"

  # Best-effort remove first so the add always takes effect with the current
  # URL + Authorization header. Skipping remove and relying on `add` to update
  # an existing entry doesn't work — `claude mcp add` refuses to overwrite an
  # existing name on most `claude` versions, and gating remove on a regex
  # match against `claude mcp list` output makes us fragile to any future
  # change to that CLI's listing format. `claude mcp remove` is a no-op when
  # the entry is absent, so the unconditional call is safe on first install
  # too; both `|| true` fallbacks swallow the expected non-zero exit code.
  claude mcp remove mcp-agent-mail --scope user 7<&- 8<&- >/dev/null 2>&1 \
    || claude mcp remove mcp-agent-mail 7<&- 8<&- >/dev/null 2>&1 \
    || true

  local -a add_args=(mcp add --scope user --transport http mcp-agent-mail "$desired_url")
  if [ -n "$bearer_token" ]; then
    add_args+=(--header "Authorization: Bearer ${bearer_token}")
  fi

  if claude "${add_args[@]}" 7<&- 8<&- >/dev/null 2>&1; then
    ok "[claude-code] Registered mcp-agent-mail via 'claude mcp add' (user scope, HTTP transport)"
    verbose "setup_claude_code_mcp:ok url=${desired_url}"
    return 0
  fi

  verbose "setup_claude_code_mcp:fail url=${desired_url}"
  return 2
}

# Return success only when `candidate` resolves inside `root`. Return 2 when
# containment cannot be established so credential-bearing callers can fail
# closed instead of guessing that the path is safe.
path_resolves_within_directory() {
  local candidate="$1"
  local root="$2"
  local verdict

  [ -n "$candidate" ] && [ -n "$root" ] || return 2
  command -v python3 >/dev/null 2>&1 || return 2

  if verdict=$(python3 - "$candidate" "$root" <<'PY'
import os
import sys

candidate, root = sys.argv[1:3]
try:
    candidate_lexical = os.path.abspath(candidate)
    root_lexical = os.path.abspath(root)
    candidate_resolved = os.path.realpath(candidate_lexical)
    root_resolved = os.path.realpath(root_lexical)

    # `commonpath` is string-based. On a case-insensitive filesystem, two
    # spellings of the same directory can compare unequal, so also walk the
    # candidate's existing ancestry by file identity. This covers missing
    # leaf paths because their deepest existing parent still identifies the
    # directory that would receive the write.
    candidate_ancestor = candidate_lexical
    while not os.path.lexists(candidate_ancestor):
        parent = os.path.dirname(candidate_ancestor)
        if parent == candidate_ancestor:
            break
        candidate_ancestor = parent
    physically_inside = False
    while os.path.lexists(candidate_ancestor):
        if os.path.samefile(candidate_ancestor, root_lexical):
            physically_inside = True
            break
        parent = os.path.dirname(candidate_ancestor)
        if parent == candidate_ancestor:
            break
        candidate_ancestor = parent

    inside = (
        os.path.commonpath((candidate_lexical, root_lexical)) == root_lexical
        or os.path.commonpath((candidate_resolved, root_resolved)) == root_resolved
        or physically_inside
    )
except (OSError, ValueError):
    raise SystemExit(2)
print("inside" if inside else "outside")
PY
  )
  then
    case "$verdict" in
      inside) return 0 ;;
      outside) return 1 ;;
      *) return 2 ;;
    esac
  fi

  # Only the script's exact successful "outside" verdict permits the shell
  # writer. An interpreter failure can itself exit with any small status, so
  # an exit-code sentinel is not an authoritative containment result.
  return 2
}

# The external `claude` CLI rewrites ~/.claude.json through its own write
# seam, which this installer cannot make no-follow or atomic. A hard link
# from that path into a tracked project file would let the CLI's bearer
# token flow through the aliased inode into Git despite an "outside"
# containment verdict, and a non-regular target cannot be given any write
# authority at all. Fail closed: defer to native setup whenever the target
# exists with more than one link, is not a regular file, or link authority
# cannot be established.
config_target_is_hardlink_aliased() {
  local path="$1"
  local verdict=""
  [ -n "$path" ] || return 0
  # Only a successful, explicit admission from a native metadata provider may
  # authorize the external writer. `test -e` cannot distinguish an absent leaf
  # from a dangling symlink, and interpreter errors are not safe verdicts.
  if command -v python3 >/dev/null 2>&1 && \
     verdict=$(python3 - "$path" 7<&- 8<&- 2>/dev/null <<'PY'
import errno
import os
import stat
import sys

path = sys.argv[1]
safe = False
try:
    metadata = os.lstat(path)
except OSError as error:
    if error.errno == errno.ENOENT:
        # A fresh leaf is writable only beneath a known real parent. Missing
        # or symlink parents require native setup to establish their authority.
        try:
            parent = os.lstat(os.path.dirname(path) or ".")
            safe = stat.S_ISDIR(parent.st_mode)
        except OSError:
            pass
else:
    safe = stat.S_ISREG(metadata.st_mode) and metadata.st_nlink == 1
print("safe" if safe else "unsafe")
PY
  )
  then
    case "$verdict" in safe) return 1 ;; unsafe) return 0 ;; esac
  fi
  if command -v perl >/dev/null 2>&1 && \
     verdict=$(perl -MFcntl=:mode -MErrno=ENOENT -MFile::Basename -e '
       my $safe = 0;
       my @metadata = lstat($ARGV[0]);
       if (@metadata) {
         $safe = S_ISREG($metadata[2]) && $metadata[3] == 1;
       } elsif ($! == ENOENT) {
         my @parent = lstat(File::Basename::dirname($ARGV[0]));
         $safe = @parent && S_ISDIR($parent[2]);
       }
       print $safe ? "safe\n" : "unsafe\n";
     ' "$path" 7<&- 8<&- 2>/dev/null)
  then
    case "$verdict" in safe) return 1 ;; unsafe) return 0 ;; esac
  fi
  return 0
}

# The shell writers embed bearer credentials but cannot establish the native
# setup command's Git tracked/ignore protections. Never let them write a config
# inside the current project. OMP needs extra handling because user-path
# overrides can be relative to the checkout and inactive named profiles may
# also live beneath it; only the canonical project config is handled by native
# setup, while the other project-local OMP candidates stay untouched.
mcp_config_must_skip_shell_write() {
  local tool="$1"
  local path="$2"
  local project_dir="$3"
  local containment_rc

  if [ "$tool" = "omp" ]; then
    case "$path" in
      "$project_dir/.omp/mcp.json")
        verbose "setup_mcp_configs:defer tool=omp path=${path} reason=native_setup_secures_gitignore"
        return 0
        ;;
      */.mcp.json)
        verbose "setup_mcp_configs:skip tool=omp path=${path} reason=secondary_authority_is_read_only"
        return 0
        ;;
      "$project_dir/mcp.json")
        verbose "setup_mcp_configs:skip tool=omp path=${path} reason=portable_fallback_left_untouched"
        return 0
        ;;
    esac
  fi

  if path_resolves_within_directory "$path" "$project_dir"; then
    verbose "setup_mcp_configs:defer tool=${tool} path=${path} reason=project_local_path_requires_native_git_protection"
    return 0
  else
    containment_rc=$?
  fi
  if [ "$containment_rc" -eq 2 ]; then
    verbose "setup_mcp_configs:skip tool=${tool} path=${path} reason=project_containment_unknown"
    return 0
  fi
  return 1
}

# Set up MCP configs for all detected tools.
# For fresh installs: create configs where missing, insert entries where absent.
setup_mcp_configs() {
  local binary_path="$1"
  local scan
  local scan_rc
  if scan=$(detect_mcp_configs "$PWD"); then
    scan_rc=0
  else
    scan_rc=$?
    warn "MCP config discovery failed; no fallback client writers will run."
    return "$scan_rc"
  fi

  local bearer_token
  bearer_token="$(resolve_setup_http_bearer_token)"
  if [ -z "$bearer_token" ]; then
    if ! bearer_token="$(generate_bearer_token)"; then
      warn "Refusing to update MCP clients without a cryptographically secure bearer token."
      return 1
    fi
    verbose "setup_mcp_configs:selected_token source=generated len=${#bearer_token}"
  else
    verbose "setup_mcp_configs:selected_token source=existing len=${#bearer_token}"
  fi
  # Keep every installer phase on one credential. The native OMP/Codex HTTP
  # writer resolves this variable directly, and update_mcp_configs passes it
  # to `am setup run`, which persists the same value into config.env.
  export HTTP_BEARER_TOKEN="$bearer_token"

  local storage_root="${STORAGE_ROOT:-}"
  local configured=0
  local skipped=0
  local failed=0
  local tool path exists_flag

  # Track which tools we've already configured (prefer existing configs).
  # Note: Claude Code is handled separately via setup_claude_code_mcp_via_cli
  # below and does NOT appear in the candidate scan. The `tool=claude` entries
  # in the scan therefore all refer to Claude Desktop's claude_desktop_config.json
  # (a different product), and the loop below gets to handle them normally.
  local configured_tools=""

  # Claude Code gets its own path: the `claude mcp add` CLI writes to
  # ~/.claude.json, which is the file Claude Code actually reads. Writing to
  # ~/.claude/settings.json is silently ignored (#97). We attempt this first
  # regardless of whether candidate files exist, because Claude Code doesn't
  # surface in the candidate scan any more. Pass the same $bearer_token the
  # rest of this function writes into other tools' configs so every MCP
  # client in this install agrees on the same Authorization header.
  # `claude mcp add --scope user` writes $HOME/.claude.json itself. Apply the
  # same project-containment boundary before invoking that external writer;
  # when HOME is relative, project-local, or unavailable, native setup owns the
  # eventual write and its Git protection.
  local claude_code_config_path=""
  if [ -n "${HOME:-}" ]; then
    claude_code_config_path="${HOME}/.claude.json"
  fi
  if mcp_config_must_skip_shell_write "claude" "$claude_code_config_path" "$PWD"; then
    verbose "setup_claude_code_mcp:defer reason=project_containment_requires_native_setup"
  elif config_target_is_hardlink_aliased "$claude_code_config_path"; then
    verbose "setup_claude_code_mcp:defer reason=aliased_or_nonregular_target_requires_native_setup"
  elif setup_claude_code_mcp_via_cli "$bearer_token"; then
    configured=$((configured + 1))
  fi

  [ -z "$scan" ] && {
    if [ "$configured" -gt 0 ]; then
      ok "Configured $configured MCP config(s)"
    fi
    return 0
  }

  # First pass: handle existing configs
  while IFS=$'\t' read -r tool path exists_flag; do
    [ -z "${tool:-}" ] && continue
    [ "$exists_flag" != "1" ] && continue

    if mcp_config_must_skip_shell_write "$tool" "$path" "$PWD"; then
      continue
    fi

    # OMP's secondary `.mcp.json` authority is filtered above; like every
    # other tool, only its first writable canonical config is updated.
    case "|${configured_tools}|" in
      *"|${tool}|"*) continue ;;
    esac

    if setup_single_mcp_config "$tool" "$path" "$binary_path" "$bearer_token" "$storage_root"; then
      ok "[$tool] Configured MCP entry in $path"
      configured=$((configured + 1))
      configured_tools="${configured_tools}|${tool}"
    else
      local rc=$?
      if [ "$rc" -eq 1 ]; then
        verbose "setup_mcp_configs:skip tool=${tool} path=${path} reason=already_present"
        skipped=$((skipped + 1))
        configured_tools="${configured_tools}|${tool}"
      else
        verbose "setup_mcp_configs:fail tool=${tool} path=${path}"
        failed=$((failed + 1))
      fi
    fi
  done <<< "$scan"

  # Second pass: create configs for detected tools without existing configs
  # Only create for tools that have their config directory parent present
  # (indicating the tool is likely installed)
  while IFS=$'\t' read -r tool path exists_flag; do
    [ -z "${tool:-}" ] && continue
    [ "$exists_flag" = "1" ] && continue

    if mcp_config_must_skip_shell_write "$tool" "$path" "$PWD"; then
      continue
    fi

    # Skip if already configured
    case "|${configured_tools}|" in
      *"|${tool}|"*) continue ;;
    esac

    # Only create if the tool's config parent directory exists
    # (indicates the tool is likely installed)
    local parent_dir
    parent_dir=$(dirname "$path")
    local grandparent_dir
    grandparent_dir=$(dirname "$parent_dir")
    if [ -d "$parent_dir" ] || [ -d "$grandparent_dir" ]; then
      if setup_single_mcp_config "$tool" "$path" "$binary_path" "$bearer_token" "$storage_root"; then
        ok "[$tool] Created fresh MCP config at $path"
        configured=$((configured + 1))
        configured_tools="${configured_tools}|${tool}"
      else
        local rc=$?
        if [ "$rc" -eq 1 ]; then
          skipped=$((skipped + 1))
          configured_tools="${configured_tools}|${tool}"
        else
          failed=$((failed + 1))
          warn "[$tool] Failed to create MCP config at $path"
        fi
      fi
    fi
  done <<< "$scan"

  if [ "$configured" -gt 0 ]; then
    ok "Configured $configured MCP config(s)"
  fi
  if [ "$skipped" -gt 0 ]; then
    info "$skipped MCP config(s) already had mcp-agent-mail entry"
  fi
  verbose "setup_mcp_configs:done configured=${configured} skipped=${skipped} failed=${failed}"
  [ "$failed" -eq 0 ]
}

sync_codex_http_configs() {
  local binary_path="$1"
  local scan
  local scan_rc
  if scan=$(detect_mcp_configs "$PWD"); then
    scan_rc=0
  else
    scan_rc=$?
    warn "MCP config discovery failed; Codex HTTP sync will not run."
    return "$scan_rc"
  fi
  [ -z "$scan" ] && return 0

  local synced=0
  local failed=0
  local tool path exists_flag

  while IFS=$'\t' read -r tool path exists_flag; do
    [ -z "${tool:-}" ] && continue
    [ "$tool" != "codex" ] && continue

    # The TOML/JSON writers resolve HTTP_BEARER_TOKEN internally even though
    # this sync call passes empty legacy stdio arguments. Preserve the same
    # pre-native Git boundary used by setup_mcp_configs.
    if mcp_config_must_skip_shell_write "$tool" "$path" "$PWD"; then
      continue
    fi

    if [ "$exists_flag" != "1" ]; then
      local parent_dir
      parent_dir=$(dirname "$path")
      local grandparent_dir
      grandparent_dir=$(dirname "$parent_dir")
      if [ ! -d "$parent_dir" ] && [ ! -d "$grandparent_dir" ]; then
        continue
      fi
    fi

    if setup_single_mcp_config "$tool" "$path" "$binary_path" "" ""; then
      synced=$((synced + 1))
    else
      local rc=$?
      if [ "$rc" -ne 1 ]; then
        failed=$((failed + 1))
        warn "[codex] Failed to sync HTTP MCP config at $path"
      fi
    fi
  done <<< "$scan"

  if [ "$synced" -gt 0 ]; then
    ok "[codex] Synced $synced HTTP MCP config(s)"
  fi
  if [ "$failed" -gt 0 ]; then
    warn "[codex] Failed to sync $failed HTTP MCP config(s)"
    return 1
  fi
  return 0
}

# Update existing MCP configs that point to Python to use the Rust binary.
# Called after binary installation + migration, using the newly-installed am CLI.
update_mcp_configs() {
  local binary_path="$1"
  local am_cli="${2:-}"
  local remote_targets="${3:-}"

  # Resolve am CLI path: prefer explicit, then adjacent, then PATH
  if [ -z "$am_cli" ]; then
    local dest_dir
    dest_dir="$(dirname "$binary_path")"
    if [ -x "${dest_dir}/am" ]; then
      am_cli="${dest_dir}/am"
    elif command -v am >/dev/null 2>&1; then
      am_cli="am"
    else
      verbose "update_mcp_configs:skip reason=no_am_cli"
      warn "Could not find 'am' CLI to update MCP configs."
      warn "Run 'am setup run' manually after installation."
      return 1
    fi
  fi

  verbose "update_mcp_configs:start binary=${binary_path} cli=${am_cli}"

  # A native setup pass is the credential-persistence admission gate for all
  # shell fallback writers. An older binary without this surface must not let
  # the installer publish a bearer token only into client configs.
  if ! AM_INTERFACE_MODE=cli "$am_cli" setup --help 7<&- 8<&- >/dev/null 2>&1; then
    verbose "update_mcp_configs:skip reason=no_setup_subcommand"
    warn "The installed 'am' binary has no setup subcommand; MCP client configs were not changed."
    return 1
  fi

  local persisted_env
  persisted_env="$(rust_config_env_path)"
  # This must precede the native setup call: `am setup` writes the token before
  # its config actions, so a project-contained XDG_CONFIG_HOME would otherwise
  # create a credential artifact before the installer could validate it.
  if ! token_env_targets_outside_git_worktrees "$persisted_env" "$persisted_env"; then
    warn "Canonical token authority is not safely outside every Git worktree: $persisted_env"
    return 1
  fi

  local setup_out
  local setup_rc
  local setup_token
  setup_token="$(resolve_setup_http_bearer_token)"
  # Automatic native detection can omit a project-config-only target. Give
  # both native passes the same credential, even if the first pass has no
  # agents and never persists a token.
  if [ -n "$remote_targets" ] && [ -z "$setup_token" ]; then
    if ! setup_token="$(generate_bearer_token)"; then
      warn "Refusing to update MCP clients without a cryptographically secure bearer token."
      return 1
    fi
  fi
  if setup_out=$(
    exec 7<&- 8<&- 2>&1
    export AM_INTERFACE_MODE=cli
    if [ -n "$setup_token" ]; then
      export HTTP_BEARER_TOKEN="$setup_token"
    fi
    "$am_cli" setup run --yes --no-hooks || exit "$?"
    if [ -n "$remote_targets" ]; then
      "$am_cli" setup run --agent "${remote_targets//$'\n'/,}" --yes --no-hooks || exit "$?"
    fi
  ); then
    setup_rc=0
  else
    setup_rc=$?
  fi

  verbose "update_mcp_configs:result rc=${setup_rc}"
  if [ -n "$setup_out" ]; then
    verbose "update_mcp_configs:output ${setup_out}"
  fi

  if [ "$setup_rc" -eq 0 ]; then
    local persisted_token persisted_mode
    if [ -L "$persisted_env" ] || [ ! -f "$persisted_env" ]; then
      warn "Native MCP setup did not produce a regular canonical token file: $persisted_env"
      warn "No shell MCP fallback writers will run."
      return 1
    fi
    persisted_token="$(read_env_assignment_value "$persisted_env" "HTTP_BEARER_TOKEN")"
    if [ -z "$persisted_token" ]; then
      warn "Native MCP setup returned success without a durable bearer token in $persisted_env"
      warn "No shell MCP fallback writers will run."
      return 1
    fi
    if [ -n "$setup_token" ] && [ "$persisted_token" != "$setup_token" ]; then
      warn "Native MCP setup persisted a different bearer token than the installer selected."
      warn "No shell MCP fallback writers will run."
      return 1
    fi
    if stat -f '%Lp' "$persisted_env" >/dev/null 2>&1; then
      persisted_mode="$(stat -f '%Lp' "$persisted_env")"
    else
      persisted_mode="$(stat -c '%a' "$persisted_env" 2>/dev/null || true)"
    fi
    if [ "$persisted_mode" != "600" ]; then
      warn "Canonical token file must have mode 600, found ${persisted_mode:-unknown}: $persisted_env"
      warn "No shell MCP fallback writers will run."
      return 1
    fi
    # The CLI may have generated the token when no prior source existed.
    # Publish only the exact durable value to subsequent fallback writers and
    # service installation phases.
    export HTTP_BEARER_TOKEN="$persisted_token"

    # Parse counts from output (e.g., "7 config files processed: 2 created, 1 updated, 4 unchanged")
    local counts_line created updated
    counts_line=$(echo "$setup_out" | command grep "config files processed" | tail -n 1 || true)
    created="0"
    updated="0"
    if [ -n "$counts_line" ]; then
      # Extract numbers portably: "N created" and "N updated"
      created=$(echo "$counts_line" | sed -n 's/.*[^0-9]\([0-9][0-9]*\) created.*/\1/p' 2>/dev/null || echo "0")
      updated=$(echo "$counts_line" | sed -n 's/.*[^0-9]\([0-9][0-9]*\) updated.*/\1/p' 2>/dev/null || echo "0")
      [ -z "$created" ] && created="0"
      [ -z "$updated" ] && updated="0"
    fi
    if [ "$created" -gt 0 ] || [ "$updated" -gt 0 ]; then
      ok "MCP configs updated: ${created} created, ${updated} updated"
    else
      verbose "update_mcp_configs:no_changes"
    fi
  else
    warn "MCP config update returned exit code $setup_rc"
    warn "Run 'am setup run' manually to configure MCP integrations."
    return 1
  fi
  return 0
}

configure_mcp_clients() {
  local binary_path="$1"
  local am_cli="$2"
  local remote_targets="${3:-}"

  if ! update_mcp_configs "$binary_path" "$am_cli" "$remote_targets"; then
    warn "Skipping shell MCP fallback writers because native setup did not prove durable token continuity."
    return 1
  fi
  if ! setup_mcp_configs "$binary_path"; then
    warn "One or more MCP fallback configuration writes failed."
    return 1
  fi
  if ! sync_codex_http_configs "$binary_path"; then
    warn "One or more Codex HTTP synchronization writes failed."
    return 1
  fi
  return 0
}

# Run the production MCP configuration phase with a failure policy derived
# from the same target authority as readiness. A clean host with no target
# may legitimately have `am setup run` perform no work and leave no token file;
# preserve that non-fatal install contract. Once a remote client is present,
# however, any native or fallback setup failure means the detected client was
# not proven usable and must fail the installer instead of being hidden.
configure_mcp_clients_for_install() {
  local binary_path="$1"
  local am_cli="$2"
  local targets
  local targets_rc

  if targets=$(remote_http_client_target_tools); then
    targets_rc=0
  else
    targets_rc=$?
    err "MCP client authority discovery failed; refusing to continue installation."
    return "$targets_rc"
  fi

  if configure_mcp_clients "$binary_path" "$am_cli" "$targets"; then
    return 0
  fi
  if [ -n "$targets" ]; then
    err "Detected remote MCP client setup failed; installation cannot report success."
    err "Affected client kind(s): $(printf '%s' "$targets" | tr '\n' ' ')"
    err "Resolve the MCP configuration error above, then rerun the installer."
    return 1
  fi

  warn "MCP client setup did not complete, but no remote MCP client target was detected."
  warn "The binaries remain installed; run 'am setup run' after installing a supported client."
  return 0
}

record_uninstall_summary() {
  UNINSTALL_SUMMARY+=("$1")
  verbose "uninstall:summary $1"
}

confirm_uninstall_step() {
  local prompt="$1"
  if [ "$ASSUME_YES" -eq 1 ]; then
    verbose "uninstall:confirm auto_yes prompt=${prompt}"
    return 0
  fi

  if [ ! -t 0 ]; then
    return 1
  fi

  printf "%s [y/N] " "$prompt"
  local answer=""
  read -r answer </dev/tty 2>/dev/null || answer="n"
  case "$answer" in
    y|Y|yes|YES) return 0 ;;
    *) return 1 ;;
  esac
}

backup_file_for_uninstall() {
  local path="$1"
  local ts backup
  ts=$(date -u +%Y%m%dT%H%M%SZ)
  backup="${path}.bak.mcp-agent-mail-uninstall-${ts}"
  cp -p "$path" "$backup"
  echo "$backup"
}

remove_path_exports_from_rc() {
  local rc="$1"
  [ -f "$rc" ] || return 1

  local tmp
  tmp="${rc}.tmp.mcp-agent-mail-uninstall.$$"

  awk -v dest="$DEST" '
    function trim(line) {
      sub(/^[[:space:]]+/, "", line)
      sub(/[[:space:]]+$/, "", line)
      return line
    }
    {
      line = trim($0)
      expected_double = "export PATH=\"" dest ":$PATH\""
      expected_single = "export PATH='\''" dest ":$PATH'\''"
      expected_bare = "export PATH=" dest ":$PATH"
      if (line == expected_double || line == expected_single || line == expected_bare) {
        next
      }
      print
    }
  ' "$rc" > "$tmp"

  if cmp -s "$rc" "$tmp"; then
    rm -f "$tmp"
    return 1
  fi

  local backup
  backup=$(backup_file_for_uninstall "$rc")
  mv "$tmp" "$rc"
  record_uninstall_summary "Removed PATH export from ${rc} (backup: ${backup})"
  return 0
}

remove_mcp_entries_from_toml() {
  local input="$1"
  local output="$2"
  awk '
    BEGIN { skip = 0 }
    {
      if (skip && $0 ~ /^[[:space:]]*\[/) {
        skip = 0
      }
      if (skip) {
        next
      }

      if ($0 ~ /^[[:space:]]*\[(mcpServers|mcp_servers)\.(mcp-agent-mail|mcp_agent_mail|mcp_agent_mail_rust)(\..*)?\][[:space:]]*$/) {
        skip = 1
        next
      }

      if ($0 ~ /(mcp-agent-mail|mcp_agent_mail|mcp_agent_mail_rust)/) {
        next
      }

      print
    }
  ' "$input" > "$output"
}

remove_mcp_entries_from_json_like() {
  local input="$1"
  local output="$2"
  awk '
    function brace_delta(str, tmp, opens, closes) {
      tmp = str
      opens = gsub(/\{/, "{", tmp)
      tmp = str
      closes = gsub(/\}/, "}", tmp)
      return opens - closes
    }
    BEGIN {
      skip = 0
      depth = 0
    }
    {
      line = $0
      if (skip) {
        depth += brace_delta(line)
        if (depth <= 0) {
          skip = 0
          next
        }
        next
      }

      if (line ~ /"(mcp-agent-mail|mcp_agent_mail|mcp_agent_mail_rust)"[[:space:]]*:[[:space:]]*\{/) {
        skip = 1
        depth = brace_delta(line)
        if (depth <= 0) {
          skip = 0
        }
        next
      }

      if (line ~ /(mcp-agent-mail|mcp_agent_mail|mcp_agent_mail_rust)/) {
        next
      }

      print
    }
  ' "$input" \
    | sed -E 's/,[[:space:]]*([}\]])/\1/g' \
    > "$output"
}

cleanup_mcp_config_file() {
  local tool="$1"
  local config_path="$2"
  [ -f "$config_path" ] || return 1

  if ! grep -Eq 'mcp-agent-mail|mcp_agent_mail|mcp_agent_mail_rust' "$config_path"; then
    return 1
  fi

  local backup tmp
  backup=$(backup_file_for_uninstall "$config_path")
  tmp="${config_path}.tmp.mcp-agent-mail-uninstall.$$"

  case "$config_path" in
    *.toml)
      remove_mcp_entries_from_toml "$config_path" "$tmp"
      ;;
    *)
      remove_mcp_entries_from_json_like "$config_path" "$tmp"
      ;;
  esac

  if cmp -s "$config_path" "$tmp"; then
    rm -f "$tmp"
    return 1
  fi

  mv "$tmp" "$config_path"
  record_uninstall_summary "Removed MCP config entries from ${config_path} (backup: ${backup})"
  return 0
}

cleanup_mcp_configs() {
  local scan tool path exists_flag
  local cleaned=0
  scan=$(detect_mcp_configs "$PWD" || true)
  if [ -z "$scan" ]; then
    record_uninstall_summary "No MCP config candidates found"
    return 0
  fi

  while IFS=$'\t' read -r tool path exists_flag; do
    [ -z "${tool:-}" ] && continue
    [ "$exists_flag" = "1" ] || continue
    if cleanup_mcp_config_file "$tool" "$path"; then
      cleaned=$((cleaned + 1))
    fi
  done <<< "$scan"

  if [ "$cleaned" -eq 0 ]; then
    record_uninstall_summary "No MCP config entries referencing mcp-agent-mail were found"
  fi
}

remove_update_cache_and_logs() {
  local removed=0
  local cache_file
  local cache_candidates=()
  if [ -n "${XDG_CACHE_HOME:-}" ]; then
    cache_candidates+=("${XDG_CACHE_HOME}/mcp-agent-mail/update-check.json")
  fi
  if [ -n "${HOME:-}" ]; then
    cache_candidates+=("${HOME}/.cache/mcp-agent-mail/update-check.json")
  fi
  # Guard: expanding an empty array aborts under `set -u` on bash 3.2.
  if [ "${#cache_candidates[@]}" -gt 0 ]; then
    for cache_file in "${cache_candidates[@]}"; do
      if [ -f "$cache_file" ]; then
        rm -f "$cache_file"
        record_uninstall_summary "Removed update cache ${cache_file}"
        removed=$((removed + 1))
      fi
    done
  fi

  local log_count=0
  while IFS= read -r log_path; do
    [ -z "$log_path" ] && continue
    [ "$log_path" = "$LOG_FILE" ] && continue
    rm -f "$log_path"
    log_count=$((log_count + 1))
  done < <(find /tmp -maxdepth 1 -type f -name 'am-install-*' 2>/dev/null || true)

  if [ "$log_count" -gt 0 ]; then
    record_uninstall_summary "Removed ${log_count} installer log file(s) from /tmp"
    removed=$((removed + log_count))
  fi

  if [ "$removed" -eq 0 ]; then
    record_uninstall_summary "No update cache or installer log files were found"
  fi
}

path_size_bytes() {
  local path="$1"
  if [ -d "$path" ]; then
    du -sk "$path" 2>/dev/null | awk '{print $1 * 1024}'
    return 0
  fi
  if [ -f "$path" ]; then
    wc -c < "$path" 2>/dev/null | awk '{print $1}'
    return 0
  fi
  echo 0
}

human_size_bytes() {
  local bytes="$1"
  if command -v numfmt >/dev/null 2>&1; then
    numfmt --to=iec --suffix=B "$bytes"
  else
    echo "${bytes}B"
  fi
}

collect_uninstall_data_paths() {
  local configured_storage="${STORAGE_ROOT:-$HOME/.mcp_agent_mail}"
  local legacy_storage="$HOME/.mcp_agent_mail_git_mailbox_repo"
  local default_storage="$HOME/.mcp_agent_mail"
  local db_from_env=""
  local seen=""
  local candidate

  if [ -n "${DATABASE_URL:-}" ]; then
    db_from_env=$(printf '%s' "$DATABASE_URL" | sed -n 's|^sqlite[^:]*:///||p')
  fi

  local -a candidates=(
    "$configured_storage"
    "$default_storage"
    "$legacy_storage"
  )
  [ -n "$db_from_env" ] && candidates+=("$db_from_env")

  for candidate in "${candidates[@]}"; do
    candidate="${candidate/#\~/$HOME}"
    [ -n "$candidate" ] || continue
    case "|$seen|" in
      *"|${candidate}|"*) continue ;;
    esac
    seen="${seen}|${candidate}"
    if [ -e "$candidate" ]; then
      printf '%s\n' "$candidate"
    fi
  done
}

purge_data_paths() {
  # `mapfile` is a bash 4 builtin; the stock macOS shell is bash 3.2, so
  # populate the array with a portable while-read loop instead.
  local -a purge_paths=()
  local purge_candidate
  while IFS= read -r purge_candidate; do
    [ -n "$purge_candidate" ] && purge_paths+=("$purge_candidate")
  done < <(collect_uninstall_data_paths)

  if [ "${#purge_paths[@]}" -eq 0 ]; then
    record_uninstall_summary "No storage/database paths were found to purge"
    return 0
  fi

  local total_bytes=0
  local path bytes
  info "Data purge candidates:"
  for path in "${purge_paths[@]}"; do
    bytes=$(path_size_bytes "$path")
    total_bytes=$((total_bytes + bytes))
    info "  - ${path} ($(human_size_bytes "$bytes"))"
  done
  info "Total purge size: $(human_size_bytes "$total_bytes")"

  if [ "$ASSUME_YES" -eq 0 ]; then
    if ! confirm_uninstall_step "Delete the data paths listed above?"; then
      record_uninstall_summary "Skipped --purge data deletion"
      return 0
    fi
  fi

  for path in "${purge_paths[@]}"; do
    case "$path" in
      ""|"/"|"$HOME")
        warn "Skipping dangerous purge path: ${path}"
        continue
        ;;
    esac
    rm -rf "$path"
    record_uninstall_summary "Purged ${path}"
  done
}

find_latest_python_alias_backup() {
  local rc="$1"
  # Backups are timestamped by this installer; ls -t is the most portable
  # cross-platform way to choose the newest one here.
  # shellcheck disable=SC2012
  ls -1t "${rc}.bak.mcp-agent-mail-"* 2>/dev/null | head -1 || true
}

restore_python_alias_backups() {
  local rc_files=("$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.profile" "$HOME/.bash_profile" "$HOME/.config/fish/config.fish" "$HOME/.acfs/zsh/acfs.zshrc" "$HOME/.acfs/bash/acfs.bashrc")
  local restored=0
  local rc backup pre_restore ts

  for rc in "${rc_files[@]}"; do
    backup=$(find_latest_python_alias_backup "$rc")
    [ -n "$backup" ] || continue

    if [ -f "$rc" ]; then
      ts=$(date -u +%Y%m%dT%H%M%SZ)
      pre_restore="${rc}.bak.before-python-restore-${ts}"
      cp -p "$rc" "$pre_restore"
    else
      pre_restore="none"
    fi

    cp -p "$backup" "$rc"
    record_uninstall_summary "Restored Python alias backup ${backup} -> ${rc} (previous backup: ${pre_restore})"
    restored=$((restored + 1))
  done

  if [ "$restored" -eq 0 ]; then
    record_uninstall_summary "No Python alias backups were found to restore"
  fi
}

remove_installed_binaries() {
  local removed=0
  local target
  for target in "$DEST/$BIN_CLI" "$DEST/$BIN_SERVER"; do
    if [ -e "$target" ]; then
      rm -f "$target"
      record_uninstall_summary "Removed binary ${target}"
      removed=$((removed + 1))
    fi
  done

  if [ "$removed" -eq 0 ]; then
    record_uninstall_summary "No binaries were found in ${DEST}"
  fi
}

remove_path_exports() {
  local rc_files=("$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.zshenv" "$HOME/.profile" "$HOME/.bash_profile" "$HOME/.config/fish/config.fish")
  local removed=0
  local rc
  for rc in "${rc_files[@]}"; do
    if remove_path_exports_from_rc "$rc"; then
      removed=$((removed + 1))
    fi
  done

  if [ "$removed" -eq 0 ]; then
    record_uninstall_summary "No PATH entries for ${DEST} were found in shell rc files"
  fi
}

print_uninstall_summary() {
  echo ""
  echo "Uninstall summary:"
  if [ "${#UNINSTALL_SUMMARY[@]}" -eq 0 ]; then
    echo "  - No changes were applied"
    return 0
  fi

  local item
  for item in "${UNINSTALL_SUMMARY[@]}"; do
    echo "  - ${item}"
  done
}

uninstall() {
  verbose "uninstall:start dest=${DEST} yes=${ASSUME_YES} purge=${PURGE}"

  if [ "$ASSUME_YES" -eq 0 ] && [ ! -t 0 ]; then
    err "--uninstall without --yes requires an interactive terminal"
    err "Re-run with --yes for non-interactive uninstall"
    err "Example: ./install.sh --uninstall --yes [--purge]"
    exit 2
  fi

  if [ "$QUIET" -eq 0 ]; then
    echo ""
    info "Running uninstall mode"
    info "Target binary directory: ${DEST}"
    [ "$PURGE" -eq 1 ] && info "Data purge is enabled (--purge)"
  fi

  if confirm_uninstall_step "Remove installed binaries from ${DEST}?"; then
    remove_installed_binaries
  else
    record_uninstall_summary "Skipped binary removal"
  fi

  if confirm_uninstall_step "Remove installer PATH entries from shell rc files?"; then
    remove_path_exports
  else
    record_uninstall_summary "Skipped PATH cleanup"
  fi

  if confirm_uninstall_step "Remove MCP config entries for mcp-agent-mail?"; then
    cleanup_mcp_configs
  else
    record_uninstall_summary "Skipped MCP config cleanup"
  fi

  if confirm_uninstall_step "Remove updater cache and /tmp installer logs?"; then
    remove_update_cache_and_logs
  else
    record_uninstall_summary "Skipped cache/log cleanup"
  fi

  if [ "$ASSUME_YES" -eq 1 ]; then
    record_uninstall_summary "Skipped Python alias restore in --yes mode"
  elif confirm_uninstall_step "Restore Python alias backups (if available)?"; then
    restore_python_alias_backups
  else
    record_uninstall_summary "Skipped Python alias restore"
  fi

  if [ "$PURGE" -eq 1 ]; then
    purge_data_paths
  else
    record_uninstall_summary "Skipped data purge (pass --purge to remove storage/database data)"
  fi

  print_uninstall_summary
}

ensure_rust() {
  local source_root="$1"
  if [ "${RUSTUP_INIT_SKIP:-0}" != "0" ]; then
    info "Skipping rustup install (RUSTUP_INIT_SKIP set)"
    return 0
  fi
  # Rustup selects the release's pinned compiler from this directory. The
  # caller may legitimately default to stable; do not change that default.
  if command -v cargo >/dev/null 2>&1 && \
     (cd "$source_root" && rustc --version 2>/dev/null | grep -q nightly); then return 0; fi
  err "Building from source requires an installed Rust nightly toolchain."
  err "Install it with your trusted toolchain manager, then rerun with --from-source."
  return 1
}

checkout_exact_release_source() {
  local repository_url="$1"
  local destination="$2"
  local release_tag="$3"
  local fetched_revision="" remote_revision=""

  git init --quiet "$destination" || return 1
  git -C "$destination" remote add origin "$repository_url" || return 1
  git -C "$destination" fetch --quiet --depth 1 origin "refs/tags/${release_tag}" || return 1
  git -C "$destination" checkout --quiet --detach FETCH_HEAD || return 1
  fetched_revision=$(git -C "$destination" rev-parse HEAD 2>/dev/null || true)
  remote_revision=$(git -C "$destination" ls-remote origin "refs/tags/${release_tag}^{}" \
    | awk 'NR == 1 {print $1}')
  if [ -z "$remote_revision" ]; then
    remote_revision=$(git -C "$destination" ls-remote origin "refs/tags/${release_tag}" \
      | awk 'NR == 1 {print $1}')
  fi
  if ! [[ "$fetched_revision" =~ ^[0-9a-f]{40}$ ]] || \
     [ "$remote_revision" != "$fetched_revision" ]; then
    err "Release tag ${release_tag} resolved to ${remote_revision:-missing}, not fetched ${fetched_revision:-missing}."
    return 1
  fi
  verbose "source_checkout:tag=${release_tag} revision=${fetched_revision}"
}

source_dependency_lock_sha256() {
  local source_root="$1"
  local lock="$source_root/Cargo.lock" digest=""

  [ ! -L "$lock" ] && [ -f "$lock" ] && [ -s "$lock" ] || return 1
  digest=$(file_sha256_hex "$lock") || return 1
  [[ "$digest" =~ ^[a-f0-9]{64}$ ]] || return 1
  printf '%s' "$digest"
}

validate_source_dependency_paths() {
  local source_root="$1" metadata="$2"

  if command -v python3 >/dev/null 2>&1 && python3 -c 'import json, pathlib' >/dev/null 2>&1; then
    python3 - "$source_root" "$metadata" <<'PY'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1]).resolve(strict=True)
with open(sys.argv[2], encoding="utf-8") as stream:
    packages = json.load(stream)["packages"]
if not root.is_dir() or not isinstance(packages, list) or not packages:
    raise SystemExit("Source dependency metadata has no packages or valid source root")
for package in packages:
    if package["source"] is not None:
        continue
    manifest = pathlib.Path(package["manifest_path"]).resolve(strict=True)
    try:
        manifest.relative_to(root)
    except ValueError:
        raise SystemExit(f"Path dependency is outside the tagged source: {manifest}")
    if not manifest.is_file():
        raise SystemExit(f"Path dependency has no regular manifest: {manifest}")
PY
  elif command -v perl >/dev/null 2>&1 && perl -MJSON::PP -MCwd -MEncode -e 1 >/dev/null 2>&1; then
    perl -MJSON::PP -MCwd=abs_path -MEncode=encode_utf8 - "$source_root" "$metadata" <<'PL'
  use strict;
  use warnings;

  my $root = abs_path($ARGV[0]);
  defined($root) && -d $root or die "Invalid source root\n";
  open my $stream, '<', $ARGV[1] or die "Cannot read source dependency metadata: $!\n";
  local $/;
  my $metadata = decode_json(<$stream>);
  ref($metadata) eq 'HASH' && ref($metadata->{packages}) eq 'ARRAY' && @{$metadata->{packages}}
      or die "Source dependency metadata has no packages\n";
  for my $package (@{$metadata->{packages}}) {
      ref($package) eq 'HASH' && exists($package->{source}) or die "Invalid package source\n";
      next if defined($package->{source});
      defined($package->{manifest_path}) or die "Missing package manifest path\n";
      my $manifest = abs_path(encode_utf8($package->{manifest_path}));
      defined($manifest) && -f $manifest && index($manifest, "$root/") == 0
          or die "Path dependency is outside the tagged source\n";
  }
PL
  else
    err "Source dependency verification requires working Python 3 or Perl with JSON::PP."
    return 1
  fi
}

# Verify the SHA256 checksum of a file. Verification is fail-closed: callers
# must use --no-verify explicitly if this host cannot compute SHA256.
verify_checksum() {
  local file="$1"
  local expected="$2"
  local actual=""
  verbose "verify_checksum:start file=${file} expected=${expected}"

  if [ ! -f "$file" ]; then
    err "File not found: $file"
    err "Re-run the installer to download a fresh artifact."
    error_support_hint
    return 1
  fi

  if ! [[ "$expected" =~ ^[A-Fa-f0-9]{64}$ ]]; then
    err "Invalid SHA256 checksum witness: expected exactly 64 hexadecimal characters."
    err "Re-download the release checksum, or use --no-verify only for a trusted local artifact."
    return 1
  fi

  if command -v sha256sum &>/dev/null; then
    if ! actual=$(sha256sum "$file" 2>/dev/null | cut -d' ' -f1); then
      err "sha256sum failed while hashing $file"
      return 1
    fi
  elif command -v shasum &>/dev/null; then
    if ! actual=$(shasum -a 256 "$file" 2>/dev/null | cut -d' ' -f1); then
      err "shasum failed while hashing $file"
      return 1
    fi
  else
    err "No SHA256 implementation found (requires sha256sum or shasum)."
    err "Install a SHA256 tool, or use --no-verify only for a trusted local artifact."
    return 1
  fi

  if ! [[ "$actual" =~ ^[A-Fa-f0-9]{64}$ ]]; then
    err "SHA256 implementation returned an invalid digest for $file"
    return 1
  fi

  local expected_normalized actual_normalized
  expected_normalized=$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')
  actual_normalized=$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')
  if [ "$actual_normalized" != "$expected_normalized" ]; then
    verbose "verify_checksum:failed actual=${actual}"
    err "Checksum verification FAILED!"
    err "Expected: $expected"
    err "Got:      $actual"
    err "The downloaded file may be corrupted or tampered with."
    err "Try re-running the installer to fetch a fresh artifact."
    err "If you passed --checksum manually, verify it matches the release asset."
    err "Use --no-verify only for local testing with trusted artifacts."
    error_support_hint
    rm -f "$file"
    return 1
  fi

  ok "Checksum verified: ${actual:0:16}..."
  verbose "verify_checksum:ok actual=${actual}"
  return 0
}

# Resolve an archive checksum witness and verify it before any extraction.
resolve_and_verify_archive_checksum() {
  local archive_file="$1"
  local artifact_url="$2"
  local artifact_name="$3"
  local expected_checksum="$CHECKSUM"
  local checksum_file="$TMP/checksum.sha256"
  local checksum_resolved=0

  if [ -n "$expected_checksum" ]; then
    checksum_resolved=1
    verbose "checksum:using_explicit_value"
  fi

  # Strategy 1: an explicit checksum URL supplied by the caller.
  if [ "$checksum_resolved" -eq 0 ] && [ -n "$CHECKSUM_URL" ]; then
    info "Fetching checksum from ${CHECKSUM_URL}"
    if download_to_file "$CHECKSUM_URL" "$checksum_file" "checksum-download" && [ -s "$checksum_file" ]; then
      expected_checksum=$(awk '{print $1; exit}' "$checksum_file")
      [ -n "$expected_checksum" ] && checksum_resolved=1
    fi
  fi

  # Strategy 2: the consolidated release manifest.
  if [ "$checksum_resolved" -eq 0 ]; then
    local sha256sums_url sha256sums_file
    sha256sums_url="$(dirname "$artifact_url")/SHA256SUMS"
    sha256sums_file="$TMP/SHA256SUMS"
    verbose "checksum:trying_sha256sums url=${sha256sums_url}"
    info "Fetching checksum manifest from ${sha256sums_url}"
    if download_to_file "$sha256sums_url" "$sha256sums_file" "sha256sums-download" && [ -s "$sha256sums_file" ]; then
      expected_checksum=$(awk -v artifact="$artifact_name" '$2 == artifact || $2 == ("./" artifact) || $2 == ("*" artifact) {print $1; exit}' "$sha256sums_file")
      if [ -n "$expected_checksum" ]; then
        checksum_resolved=1
      else
        verbose "checksum:SHA256SUMS_no_match artifact=${artifact_name}"
      fi
    fi
  fi

  # Strategy 3: the per-archive sidecar retained by older/manual releases.
  if [ "$checksum_resolved" -eq 0 ] && [ -z "$CHECKSUM_URL" ]; then
    local sidecar_url="${artifact_url}.sha256"
    verbose "checksum:trying_sidecar url=${sidecar_url}"
    info "Trying per-artifact checksum sidecar ${sidecar_url}"
    if download_to_file "$sidecar_url" "$checksum_file" "checksum-download" && [ -s "$checksum_file" ]; then
      expected_checksum=$(awk '{print $1; exit}' "$checksum_file")
      [ -n "$expected_checksum" ] && checksum_resolved=1
    fi
  fi

  if [ "$checksum_resolved" -eq 0 ]; then
    err "No SHA256 checksum witness is available for ${artifact_name}."
    err "Release archives are not extracted without a checksum unless --no-verify is explicit."
    return 1
  fi

  verify_checksum "$archive_file" "$expected_checksum"
}

# LEGACY PATH (releases < MINISIGN_TRUST_MIN_VERSION only): verify the
# standardized Sigstore bundle for a file. cosign is the parser and verifier
# for the bundle, certificate identity, issuer, and transparency proof; any
# missing dependency or invalid evidence is fatal before extraction. Releases
# >= v0.3.31 never enter this path — see verify_minisign_signed_checksum.
require_safe_cosign() {
  local version_output="" parsed_versions="" version_count=0 version=""
  local major=0 minor=0 patch=0

  COSIGN_BIN=$(type -P cosign 2>/dev/null || true)
  if [ -z "$COSIGN_BIN" ] || [ ! -x "$COSIGN_BIN" ]; then
    err "cosign is required to verify legacy (< v${MINISIGN_TRUST_MIN_VERSION}) release archives but was not found."
    err "Install cosign v3.1.3 or newer in the v3 line, or use --no-verify only for a trusted local artifact."
    return 1
  fi
  if ! capture_command_with_timeout 3 "$COSIGN_BIN" version; then
    err "Could not determine the installed cosign version with a bounded probe (status ${CAPTURED_CMD_STATUS})."
    err "Release verification requires a parseable stable cosign v3.1.3 or newer, below v4."
    return 1
  fi
  if [ "$CAPTURED_CMD_OUTPUT_LOSSLESS" -ne 1 ]; then
    err "Could not determine the installed cosign version without losing output bytes."
    err "Release verification requires a parseable stable cosign v3.1.3 or newer, below v4."
    return 1
  fi
  version_output="$CAPTURED_CMD_OUTPUT_EXACT"

  parsed_versions=$(printf '%s\n' "$version_output" | sed -n \
    's/^[[:space:]]*GitVersion:[[:space:]]*v\{0,1\}\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)[[:space:]]*$/\1/p')
  if [ -n "$parsed_versions" ]; then
    version_count=$(printf '%s\n' "$parsed_versions" | grep -c . || true)
  fi
  if [ "$version_count" -ne 1 ]; then
    err "Could not parse exactly one stable GitVersion from cosign version output."
    err "Release verification requires cosign >=3.1.3 and <4.0.0."
    return 1
  fi

  version="$parsed_versions"
  IFS=. read -r major minor patch <<< "$version"
  if [ "$major" -ne 3 ] || \
     { [ "$minor" -lt 1 ] || { [ "$minor" -eq 1 ] && [ "$patch" -lt 3 ]; }; }; then
    err "Unsafe or unsupported cosign version v${version}; require >=v3.1.3 and <v4.0.0."
    err "Older versions are affected by identity-policy bypasses for attacker-supplied legacy bundles."
    return 1
  fi

  verbose "verify_sigstore_bundle:cosign_bin=${COSIGN_BIN} cosign_version=v${version}"
  return 0
}

verify_sigstore_bundle() {
  local file="$1"
  local artifact_url="$2"
  verbose "verify_sigstore_bundle:start file=${file} artifact_url=${artifact_url}"

  require_safe_cosign || return 1

  local bundle_url="$SIGSTORE_BUNDLE_URL"
  if [ -z "$bundle_url" ]; then
    bundle_url="${artifact_url}.sigstore.json"
  fi

  local bundle_file
  bundle_file="$TMP/release.sigstore.json"
  info "Fetching sigstore bundle from ${bundle_url}"
  if ! download_to_file "$bundle_url" "$bundle_file" "sigstore-bundle"; then
    err "Sigstore bundle not found at ${bundle_url}."
    err "Release archives are not extracted without a signature unless --no-verify is explicit."
    verbose "verify_sigstore_bundle:bundle_missing url=${bundle_url}"
    return 1
  fi

  # Guard: verify the bundle file actually exists and is non-empty after download
  if [ ! -f "$bundle_file" ]; then
    err "Sigstore bundle file is missing after download: ${bundle_file}"
    verbose "verify_sigstore_bundle:file_missing_after_download path=${bundle_file}"
    return 1
  fi
  if [ ! -s "$bundle_file" ]; then
    err "Sigstore bundle file is empty: ${bundle_file}"
    verbose "verify_sigstore_bundle:file_empty path=${bundle_file}"
    return 1
  fi

  # Force standardized-bundle parsing even though v3 defaults to it. This makes
  # a substituted legacy JSON bundle fail closed instead of entering a legacy
  # parser. Clear every documented custom-trust override so the release policy
  # is anchored in Sigstore's public-good trust root, not caller-supplied roots.
  if ! env \
    -u SIGSTORE_ROOT_FILE \
    -u SIGSTORE_REKOR_PUBLIC_KEY \
    -u SIGSTORE_CT_LOG_PUBLIC_KEY_FILE \
    "$COSIGN_BIN" verify-blob \
    --new-bundle-format \
    --bundle "$bundle_file" \
    --certificate-identity "$COSIGN_IDENTITY" \
    --certificate-oidc-issuer "$COSIGN_OIDC_ISSUER" \
    "$file"; then
    verbose "verify_sigstore_bundle:cosign_failed bundle=${bundle_file} new_bundle_format=on"
    err "Sigstore verification failed for ${file}."
    err "The bundle must be valid and signed by ${COSIGN_IDENTITY} via ${COSIGN_OIDC_ISSUER}."
    return 1
  fi

  ok "Signature verified (cosign)"
  verbose "verify_sigstore_bundle:ok bundle=${bundle_file}"
  return 0
}

# Minisign is the verifier for releases >= MINISIGN_TRUST_MIN_VERSION. The
# authenticity witness is a detached minisign signature over the SHA256SUMS
# manifest, checked against the public key pinned in this script. A missing
# minisign binary is fatal: verification never silently degrades to
# checksum-only.
require_minisign() {
  MINISIGN_BIN=$(type -P minisign 2>/dev/null || true)
  if [ -z "$MINISIGN_BIN" ] || [ ! -x "$MINISIGN_BIN" ]; then
    err "minisign is required to verify release authenticity but was not found."
    err "Install it (macOS: brew install minisign; Debian 12+ and Ubuntu 24.04+: apt install minisign;"
    err "Ubuntu 22.04, Debian 10 and other systems without a package: the static binary from"
    err "https://github.com/jedisct1/minisign/releases), or use --no-verify only for a trusted local artifact."
    return 1
  fi
  verbose "require_minisign:bin=${MINISIGN_BIN}"
  return 0
}

# Fetch the release SHA256SUMS manifest plus its .minisig, verify the
# signature over the exact manifest bytes with the pinned public key, bind
# the authenticated comment to the requested release, then verify the archive
# against the checksum in that manifest. Fail-closed at every step.
verify_minisign_signed_checksum() {
  local archive_file="$1"
  local artifact_url="$2"
  local artifact_name="$3"
  local release_base sha256sums_url sha256sums_file sig_url sig_file
  local expected_checksum trusted_comment expected_prefix signed_metadata signed_commit
  local release_identity_valid=0

  require_minisign || return 1

  release_base="$(dirname "$artifact_url")"
  sha256sums_url="${release_base}/SHA256SUMS"
  sha256sums_file="$TMP/SHA256SUMS"
  sig_url="${release_base}/SHA256SUMS.minisig"
  sig_file="$TMP/SHA256SUMS.minisig"

  info "Fetching checksum manifest from ${sha256sums_url}"
  if ! download_to_file "$sha256sums_url" "$sha256sums_file" "sha256sums-download" || [ ! -s "$sha256sums_file" ]; then
    err "Release checksum manifest not found at ${sha256sums_url}."
    err "Release archives are not extracted without an authenticated checksum unless --no-verify is explicit."
    return 1
  fi

  info "Fetching manifest signature from ${sig_url}"
  if ! download_to_file "$sig_url" "$sig_file" "minisig-download" || [ ! -s "$sig_file" ]; then
    err "Release manifest signature not found at ${sig_url}."
    err "Releases v${MINISIGN_TRUST_MIN_VERSION} and later must publish SHA256SUMS.minisig."
    err "Release archives are not extracted without a signature unless --no-verify is explicit."
    return 1
  fi

  if ! "$MINISIGN_BIN" -Vm "$sha256sums_file" -x "$sig_file" -P "$MINISIGN_PUBLIC_KEY" >/dev/null; then
    verbose "verify_minisign:failed manifest=${sha256sums_file} sig=${sig_file}"
    err "Minisign verification FAILED for the release checksum manifest."
    err "The manifest must be signed by the maintainer release key (id 1BBD79B28BF718D0)."
    err "The release may be corrupted or tampered with; do not install it."
    error_support_hint
    return 1
  fi
  # Minisign authenticates this third line through its global signature.
  # The same key signs every release, so key verification alone also accepts
  # a genuine manifest replayed from another tag with the same asset names.
  trusted_comment="$(sed -n '3p' "$sig_file")"
  trusted_comment="${trusted_comment%$'\r'}"
  expected_prefix="trusted comment: mcp_agent_mail_rust ${VERSION} "
  case "$trusted_comment" in
    "$expected_prefix"*)
      signed_metadata="${trusted_comment#"$expected_prefix"}"
      if [ "$signed_metadata" = SHA256SUMS ]; then
        release_identity_valid=1
      else
        # Published v0.3.34/.35 carry "source <commit> SHA256SUMS";
        # v0.3.36 carries only the full source commit after the exact tag.
        signed_commit="$signed_metadata"
        case "$signed_metadata" in
          source\ *\ SHA256SUMS)
            signed_commit="${signed_metadata#source }"
            signed_commit="${signed_commit% SHA256SUMS}"
            ;;
        esac
        if [[ "$signed_commit" =~ ^[0-9a-fA-F]{40}$ ]]; then
          release_identity_valid=1
        fi
      fi
      ;;
  esac
  if [ "$release_identity_valid" -ne 1 ]; then
    err "Signed checksum manifest does not identify the requested release ${VERSION}."
    err "Expected authenticated product and tag: mcp_agent_mail_rust ${VERSION}"
    error_support_hint
    return 1
  fi
  ok "Release manifest signature and exact release identity verified (minisign)"
  verbose "verify_minisign:ok manifest=${sha256sums_file}"

  if ! expected_checksum=$(awk -v artifact="$artifact_name" '
    { sub(/\r$/, "") }
    NF == 2 {
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == artifact) print $1
    }
  ' "$sha256sums_file"); then
    err "Could not read the authenticated SHA256SUMS manifest."
    error_support_hint
    return 1
  fi
  if [ -z "$expected_checksum" ]; then
    err "The authenticated SHA256SUMS manifest has no entry for ${artifact_name}."
    err "The release asset inventory is incomplete; do not install it."
    error_support_hint
    return 1
  fi
  if [[ "$expected_checksum" == *$'\n'* ]]; then
    err "The authenticated SHA256SUMS manifest has multiple checksums for ${artifact_name}."
    error_support_hint
    return 1
  fi

  verify_checksum "$archive_file" "$expected_checksum"
}

verify_release_archive() {
  local archive_file="$1"
  local artifact_url="$2"
  local artifact_name="$3"

  if [ "$RELEASE_TRUST_MODEL" = "minisign" ]; then
    # Releases >= MINISIGN_TRUST_MIN_VERSION: the SHA256 witness and the
    # authenticity witness are one artifact — a minisign-signed SHA256SUMS.
    # The Sigstore/cosign path is not consulted for these releases (GitHub
    # Actions no longer builds them, so its workflow identity cannot exist).
    verify_minisign_signed_checksum "$archive_file" "$artifact_url" "$artifact_name" || return 1
    if [ -n "$CHECKSUM" ] || [ -n "$CHECKSUM_URL" ]; then
      # An explicitly supplied checksum witness is honored in addition to,
      # never instead of, the signed manifest.
      resolve_and_verify_archive_checksum "$archive_file" "$artifact_url" "$artifact_name" || return 1
    fi
    if [ -n "$SIGSTORE_BUNDLE_URL" ]; then
      warn "SIGSTORE_BUNDLE_URL is ignored for releases >= v${MINISIGN_TRUST_MIN_VERSION} (minisign trust model)."
    fi
    return 0
  fi

  resolve_and_verify_archive_checksum "$archive_file" "$artifact_url" "$artifact_name" || return 1
  verify_sigstore_bundle "$archive_file" "$artifact_url" || return 1
  return 0
}

# Verify the archive inventory without extracting it. Release archives are
# deliberately flat and contain the two binaries plus optional README/LICENSE
# regular files emitted by DSR. This gate
# remains mandatory under --no-verify: that flag bypasses cryptographic witness
# verification, not archive-shape safety or release-version identity.
verify_archive_members_exact() {
  local archive_file="$1"
  local members_file="$TMP/release-archive-members.txt"
  local details_file="$TMP/release-archive-members.verbose.txt"
  local actual_members expected_members member_count regular_count

  if ! tar -tf "$archive_file" >"$members_file"; then
    err "Could not read release archive inventory: $archive_file"
    return 1
  fi

  actual_members=$(awk '$0 != "README.md" && $0 != "LICENSE"' "$members_file" | LC_ALL=C sort)
  expected_members=$(printf '%s\n' "$BIN_CLI" "$BIN_SERVER" | LC_ALL=C sort)
  member_count=$(wc -l <"$members_file" | tr -d '[:space:]')
  if [ "$member_count" -lt 2 ] || [ "$member_count" -gt 4 ] || \
    [ "$actual_members" != "$expected_members" ] || \
    [ "$(LC_ALL=C sort -u "$members_file" | wc -l | tr -d '[:space:]')" != "$member_count" ]; then
    err "Release archive members are invalid."
    err "Expected flat $BIN_CLI and $BIN_SERVER, with optional README.md and LICENSE (no duplicates)."
    return 1
  fi

  if ! tar -tvf "$archive_file" >"$details_file"; then
    err "Could not inspect release archive member types: $archive_file"
    return 1
  fi
  regular_count=$(awk 'substr($0, 1, 1) == "-" { count++ } END { print count + 0 }' "$details_file")
  if [ "$regular_count" != "$member_count" ]; then
    err "Release archive members must all be regular files (no links or directories)."
    return 1
  fi

  return 0
}

binary_version_matches_exact() {
  local binary_path="$1"
  local expected_output="$2"

  CAPTURED_CMD_OUTPUT=""
  CAPTURED_CMD_OUTPUT_EXACT=""
  CAPTURED_CMD_OUTPUT_LOSSLESS=1
  CAPTURED_CMD_STATUS=0
  [ -x "$binary_path" ] || return 1
  capture_command_with_timeout 3 "$binary_path" --version || return 1
  [ "$CAPTURED_CMD_OUTPUT_LOSSLESS" -eq 1 ] || return 1
  [ "$CAPTURED_CMD_OUTPUT_EXACT" = "$expected_output" ] || \
    [ "$CAPTURED_CMD_OUTPUT_EXACT" = "${expected_output}"$'\n' ]
}

verify_release_binaries_exact() {
  local server_path="$1"
  local cli_path="$2"
  local phase="$3"
  local expected_cli="am ${EXPECTED_RELEASE_VERSION}"
  local expected_server="mcp-agent-mail ${EXPECTED_RELEASE_VERSION}"

  if ! binary_version_matches_exact "$cli_path" "$expected_cli"; then
    err "${phase} $BIN_CLI has the wrong release version."
    err "Expected exactly: $expected_cli"
    err "Observed: ${CAPTURED_CMD_OUTPUT:-<no version output>}"
    return 1
  fi
  if ! binary_version_matches_exact "$server_path" "$expected_server"; then
    err "${phase} $BIN_SERVER has the wrong release version."
    err "Expected exactly: $expected_server"
    err "Observed: ${CAPTURED_CMD_OUTPUT:-<no version output>}"
    return 1
  fi

  ok "${phase} binaries match release ${VERSION}"
  return 0
}

# Check if installed version matches target
check_installed_version() {
  local target_version="$1"
  local target_clean="${target_version#v}"

  binary_version_matches_exact "$DEST/$BIN_CLI" "am ${target_clean}" || return 1
  binary_version_matches_exact "$DEST/$BIN_SERVER" "mcp-agent-mail ${target_clean}"
}

EXISTING_INSTALL_REPAIR_REASON=""

interactive_shell_am_descriptor() {
  local shell_name
  shell_name=$(basename "${SHELL:-/bin/sh}")

  # Startup files can launch persistent agents. They may inspect command
  # resolution, but must not inherit the installer's exclusive authority.
  case "$shell_name" in
    zsh)
      zsh -i -c 'command -V am 2>/dev/null || echo NOT_FOUND' 7<&- 8<&- 2>/dev/null || echo "NOT_FOUND"
      ;;
    bash)
      bash -i -c 'command -V am 2>/dev/null || echo NOT_FOUND' 7<&- 8<&- 2>/dev/null || echo "NOT_FOUND"
      ;;
    fish)
      fish -i -c 'type -a am 2>/dev/null | head -1; or echo NOT_FOUND' 7<&- 8<&- 2>/dev/null || echo "NOT_FOUND"
      ;;
    *)
      sh -c 'command -V am 2>/dev/null || echo NOT_FOUND' 7<&- 8<&- 2>/dev/null || echo "NOT_FOUND"
      ;;
  esac
}

python_alias_points_to_installed_am() {
  [ "$PYTHON_ALIAS_FOUND" -eq 1 ] || return 1

  local alias_body candidate
  alias_body="$(python_alias_entry_body 2>/dev/null || true)"
  [ -z "$alias_body" ] && alias_body="${PYTHON_ALIAS_CONTENT:-}"
  [ -n "$alias_body" ] || return 1

  candidate=$(printf '%s\n' "$alias_body" | sed -n -E \
    -e "s/^[[:space:]]*alias[[:space:]]+am=['\"]?([^'\"[:space:];]+).*/\1/p" \
    -e "s/^[[:space:]]*alias[[:space:]]+am[[:space:]]+['\"]?([^'\"[:space:];]+).*/\1/p" \
    | head -1)
  [ -n "$candidate" ] || return 1

  path_resolves_to_installed_am "$candidate"
}

interactive_shell_descriptor_matches_installed_am() {
  local descriptor="$1"
  [ -n "$descriptor" ] || return 1

  if printf '%s\n' "$descriptor" | grep -Fq "$DEST/$BIN_CLI"; then
    return 0
  fi

  local line candidate
  while IFS= read -r line; do
    candidate=""
    case "$line" in
      "am is an alias for "*) candidate="${line#am is an alias for }" ;;
      "am is aliased to "*) candidate="${line#am is aliased to }" ;;
      "am is "*) candidate="${line#am is }" ;;
    esac
    [ -n "$candidate" ] || continue

    candidate="${candidate#\'}"
    candidate="${candidate%\'}"
    candidate="${candidate#\"}"
    candidate="${candidate%\"}"
    case "$candidate" in
      /*)
        if path_resolves_to_installed_am "$candidate"; then
          return 0
        fi
        ;;
    esac
  done <<< "$descriptor"

  return 1
}

interactive_shell_descriptor_looks_like_legacy_python_am() {
  local descriptor="$1"
  [ -n "$descriptor" ] || return 1

  if [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && \
     printf '%s\n' "$descriptor" | grep -qiE 'alias|function'; then
    return 0
  fi

  if [ "$PYTHON_BINARY_FOUND" -eq 1 ] && [ -n "${PYTHON_BINARY_PATH:-}" ]; then
    case "${PYTHON_BINARY_PATH:-}" in
      python\ *|python3\ *)
        printf '%s\n' "$descriptor" | grep -qiE 'python|mcp_agent_mail' && return 0
        ;;
      *)
        if printf '%s\n' "$descriptor" | grep -F -- "$PYTHON_BINARY_PATH" >/dev/null 2>&1; then
          return 0
        fi
        ;;
    esac
  fi

  printf '%s\n' "$descriptor" | grep -qiE 'python|mcp_agent_mail|venv|virtualenv|site-packages|/\.local/lib/python'
}

existing_rust_binaries_are_skip_safe() {
  local allow_intentional_python_shadow="${1:-0}"
  EXISTING_INSTALL_REPAIR_REASON=""

  if [ ! -x "$DEST/$BIN_CLI" ]; then
    EXISTING_INSTALL_REPAIR_REASON="$DEST/$BIN_CLI is missing or not executable"
    return 1
  fi
  if [ ! -x "$DEST/$BIN_SERVER" ]; then
    EXISTING_INSTALL_REPAIR_REASON="$DEST/$BIN_SERVER is missing or not executable"
    return 1
  fi

  local cli_help=""
  if capture_command_with_timeout 3 "$DEST/$BIN_CLI" --help; then
    cli_help="$CAPTURED_CMD_OUTPUT"
  else
    cli_help="$CAPTURED_CMD_OUTPUT"
    if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
      EXISTING_INSTALL_REPAIR_REASON="'$DEST/$BIN_CLI --help' timed out"
      return 1
    fi
  fi
  if ! printf '%s\n' "$cli_help" | grep -qE '(^|[[:space:]])serve-http([[:space:]]|$)'; then
    EXISTING_INSTALL_REPAIR_REASON="'$DEST/$BIN_CLI --help' is missing the expected CLI surface"
    return 1
  fi

  local server_help=""
  if capture_command_with_timeout 3 "$DEST/$BIN_SERVER" --help; then
    server_help="$CAPTURED_CMD_OUTPUT"
  else
    server_help="$CAPTURED_CMD_OUTPUT"
    if [ "$CAPTURED_CMD_STATUS" -eq 124 ]; then
      EXISTING_INSTALL_REPAIR_REASON="'$DEST/$BIN_SERVER --help' timed out"
      return 1
    fi
  fi
  if ! printf '%s\n' "$server_help" | grep -qE '^Usage: mcp-agent-mail ' || \
     ! printf '%s\n' "$server_help" | grep -qE '(^|[[:space:]])serve([[:space:]]|$)'; then
    EXISTING_INSTALL_REPAIR_REASON="'$DEST/$BIN_SERVER --help' is missing the expected server surface"
    return 1
  fi

  local actual_resolution=""
  actual_resolution=$(interactive_shell_am_descriptor)
  if [ -z "$actual_resolution" ] || [ "$actual_resolution" = "NOT_FOUND" ]; then
    EXISTING_INSTALL_REPAIR_REASON="interactive shell cannot resolve 'am'"
    return 1
  fi
  if ! interactive_shell_descriptor_matches_installed_am "$actual_resolution"; then
    if [ "$allow_intentional_python_shadow" -eq 1 ] && \
       interactive_shell_descriptor_looks_like_legacy_python_am "$actual_resolution"; then
      verbose "existing_install_can_skip:interactive shell intentionally remains on legacy Python am due to skip marker: ${actual_resolution}"
      return 0
    fi
    if printf '%s\n' "$actual_resolution" | grep -qiE 'alias|function'; then
      EXISTING_INSTALL_REPAIR_REASON="interactive shell still resolves 'am' via ${actual_resolution}"
    else
      EXISTING_INSTALL_REPAIR_REASON="interactive shell resolves 'am' to ${actual_resolution}"
    fi
    return 1
  fi

  return 0
}

existing_install_can_skip() {
  EXISTING_INSTALL_REPAIR_REASON=""

  local python_migration_skip_chosen=0
  if [ "$PYTHON_DETECTED" -eq 1 ] && [ -f "$PYTHON_MIGRATION_SKIP_MARKER" ] && [ "$FORCE_MIGRATE" -ne 1 ]; then
    python_migration_skip_chosen=1
  fi

  if [ "$PYTHON_DETECTED" -eq 1 ] && [ "$FORCE_NO_MIGRATE" -eq 0 ] && [ "$python_migration_skip_chosen" -eq 0 ]; then
    local python_shadow_active=0
    if [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && ! python_alias_points_to_installed_am; then
      python_shadow_active=1
    fi
    [ -n "${PYTHON_PID:-}" ] && python_shadow_active=1
    if [ "$PYTHON_BINARY_FOUND" -eq 1 ]; then
      case "${PYTHON_BINARY_PATH:-}" in
        python\ *|python3\ *|*"-m mcp_agent_mail"*) ;;
        *) python_shadow_active=1 ;;
      esac
    fi

    if [ "$python_shadow_active" -eq 1 ] || [ ! -f "$PYTHON_MIGRATION_MARKER" ]; then
      EXISTING_INSTALL_REPAIR_REASON="legacy Python installation is still present and takeover/displacement has not been re-run"
      return 1
    fi
    verbose "existing_install_can_skip:legacy clone remains but migration marker is present and no active Python launcher shadows Rust"
  elif [ "$python_migration_skip_chosen" -eq 1 ]; then
    verbose "existing_install_can_skip:legacy Python installation intentionally retained by skip marker ${PYTHON_MIGRATION_SKIP_MARKER}"
  fi

  existing_rust_binaries_are_skip_safe "$python_migration_skip_chosen"
}

usage() {
  cat <<EOFU
Usage: install.sh [--version vX.Y.Z] [--dest DIR] [--system] [--easy-mode] [--verify] \\
                  [--artifact-url URL] [--checksum HEX] [--checksum-url URL] [--quiet] \\
                  [--offline] [--no-gum] [--no-verify] [--force] [--from-source] [--verbose] \\
                  [--migrate|--no-migrate] [--no-service] [--uninstall] [--yes] [--purge] [--dry-run]

Installs mcp-agent-mail and am (CLI) binaries.

Options:
  --version vX.Y.Z   Install specific version (default: latest)
  --dest DIR         Install to DIR (default: ~/.local/bin)
  --system           Install to /usr/local/bin (requires sudo)
  --easy-mode        Auto-update PATH in shell rc files
  --no-easy          Do not auto-update PATH in shell rc files
  --verify           Run an additional self-test after install
                     (archive verification is already required by default)
  --from-source      Build from source instead of downloading binary
  --quiet            Suppress non-error output
  --verbose          Enable detailed installer diagnostics
  --offline          Skip network preflight checks
  --no-gum           Disable gum formatting even if available
  --no-verify        UNSAFE: skip checksum + signature checks (minisign for
                     releases >= v0.3.31, Sigstore/cosign for older releases);
                     archive shape and exact staged/installed version checks
                     remain mandatory. Downloaded binaries execute during those
                     version probes; malicious bytes can run arbitrary code
                     (trusted artifacts only)
  --force            Reinstall without probing the already-installed version
  --migrate          Force Python->Rust migration/displacement when Python install is detected
  --no-migrate       Skip and remember Python->Rust migration/displacement
  --no-service       Do not install/modify/restart any background service
                     (service management is also skipped automatically when
                     --dest points outside the default install locations)
  --uninstall        Remove installed binaries/configuration helpers
  --yes              Non-interactive mode (skip all confirmations)
  --purge            With --uninstall, also delete storage/database data
  --dry-run          Preview what the installer would do without making changes
  --preview          Alias for --dry-run

Environment:
  TMPDIR                Staging directory (default: /tmp)
  AM_INSTALL_LOCK_FILE  Optional additional private lock directory (adds .d)
  AM_INSTALL_LINUX_LIBC Linux x86_64 build: auto (default; the glibc build
                        where the host has glibc 2.28 or newer, otherwise the
                        static musl build), gnu, or musl
  LOG_FILE              Installer diagnostic log path
  AM_LINK_DIR           Convenience symlink directory (default: ~/.local/bin)

The destination directory is locked by inode, independently of TMPDIR or lock overrides.
Locking requires flock, Python 3, or Perl with native flock support.
EOFU
}

INSTALLER_EXIT_SUCCESS=0
trap 'on_error $LINENO' ERR
trap early_exit_dump EXIT

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      if [ $# -lt 2 ]; then
        err "Option --version requires a value"
        error_usage_hint
        dump_verbose_tail
        exit 2
      fi
      VERSION="$2"; shift 2;;
    --dest)
      if [ $# -lt 2 ]; then
        err "Option --dest requires a value"
        error_usage_hint
        dump_verbose_tail
        exit 2
      fi
      DEST="$2"; shift 2;;
    --system) SYSTEM=1; DEST="/usr/local/bin"; shift;;
    --easy-mode) EASY=1; shift;;
    --no-easy) EASY=0; shift;;
    --verify) VERIFY=1; shift;;
    --artifact-url)
      if [ $# -lt 2 ]; then
        err "Option --artifact-url requires a value"
        error_usage_hint
        dump_verbose_tail
        exit 2
      fi
      ARTIFACT_URL="$2"; shift 2;;
    --checksum)
      if [ $# -lt 2 ]; then
        err "Option --checksum requires a value"
        error_usage_hint
        dump_verbose_tail
        exit 2
      fi
      CHECKSUM="$2"; shift 2;;
    --checksum-url)
      if [ $# -lt 2 ]; then
        err "Option --checksum-url requires a value"
        error_usage_hint
        dump_verbose_tail
        exit 2
      fi
      CHECKSUM_URL="$2"; shift 2;;
    --from-source) FROM_SOURCE=1; shift;;
    --quiet|-q) QUIET=1; shift;;
    --verbose) VERBOSE=1; shift;;
    --offline) OFFLINE=1; shift;;
    --no-gum) NO_GUM=1; shift;;
    --no-verify) NO_VERIFY=1; shift;;
    --force) FORCE_INSTALL=1; shift;;
    --migrate) FORCE_MIGRATE=1; shift;;
    --no-migrate) FORCE_NO_MIGRATE=1; shift;;
    --no-service) NO_SERVICE=1; shift;;
    --uninstall) UNINSTALL=1; shift;;
    --yes|-y) ASSUME_YES=1; shift;;
    --purge) PURGE=1; shift;;
    --dry-run|--preview) DRY_RUN=1; shift;;
    -h|--help) usage; INSTALLER_EXIT_SUCCESS=1; exit 0;;
    *)
      err "Unknown option: $1"
      error_usage_hint
      exit 2
      ;;
  esac
done

# Initialize persistent diagnostics only after option parsing establishes that
# this is not a dry-run. verbose() remains stdout-only for dry-run previews.
verbose "argv=${ORIGINAL_ARGS[*]:-(none)}"

if [ "$FORCE_MIGRATE" -eq 1 ] && [ "$FORCE_NO_MIGRATE" -eq 1 ]; then
  err "Cannot combine --migrate and --no-migrate"
  err "Choose one behavior: --migrate (force migration) OR --no-migrate (skip migration)."
  error_usage_hint
  exit 2
fi

if [ "$UNINSTALL" -eq 1 ] && [ "$DRY_RUN" -eq 1 ]; then
  err "--dry-run does not yet provide a complete uninstall preview; refusing to uninstall."
  err "No uninstall changes were made. Re-run with --uninstall only when removal is intended."
  exit 2
fi

verbose "config VERSION=${VERSION:-latest} DEST=${DEST} SYSTEM=${SYSTEM} EASY=${EASY} VERIFY=${VERIFY} NO_VERIFY=${NO_VERIFY} FROM_SOURCE=${FROM_SOURCE} QUIET=${QUIET} VERBOSE=${VERBOSE} OFFLINE=${OFFLINE} FORCE_INSTALL=${FORCE_INSTALL} FORCE_MIGRATE=${FORCE_MIGRATE} FORCE_NO_MIGRATE=${FORCE_NO_MIGRATE} NO_SERVICE=${NO_SERVICE} UNINSTALL=${UNINSTALL} ASSUME_YES=${ASSUME_YES} PURGE=${PURGE} DRY_RUN=${DRY_RUN}"

if [ "$UNINSTALL" -eq 1 ]; then
  uninstall
  INSTALLER_EXIT_SUCCESS=1
  exit 0
fi

# Show fancy header
if [ "$QUIET" -eq 0 ]; then
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style \
      --border normal \
      --border-foreground 39 \
      --padding "0 1" \
      --margin "1 0" \
      "$(gum style --foreground 42 --bold 'mcp-agent-mail installer')" \
      "$(gum style --foreground 245 'Multi-agent coordination via MCP')"
  else
    echo ""
    echo -e "\033[1;32mmcp-agent-mail installer\033[0m"
    echo -e "\033[0;90mMulti-agent coordination via MCP\033[0m"
    echo ""
  fi
fi

if ! resolve_version; then
  error_usage_hint
  exit 1
fi
if ! establish_release_contract; then
  error_usage_hint
  exit 2
fi
if ! detect_platform; then
  error_usage_hint
  exit 1
fi
if ! set_artifact_url; then
  error_usage_hint
  exit 1
fi

preflight_checks

# Detect existing Python installation (T1.1, T1.2, T1.3)
detect_python

# A self-reported version is not proof that installed bytes came from the
# authenticated release. Unless --force suppresses this informational probe,
# report the match but continue through download, verification, and replacement.
if [ "$FORCE_INSTALL" -eq 0 ] && check_installed_version "$VERSION"; then
  if existing_install_can_skip; then
    info "mcp-agent-mail $VERSION already reports the requested version at $DEST."
    info "Continuing with authenticated download and byte-for-byte replacement; a version string alone is not release provenance."
  else
    warn "Installed version matches $VERSION, but the existing install still needs repair."
    [ -n "$EXISTING_INSTALL_REPAIR_REASON" ] && warn "  Reason: $EXISTING_INSTALL_REPAIR_REASON"
    info "Continuing with reinstall/remediation instead of exiting early."
  fi
fi

# ── Install plan preview / dry-run / piped confirmation ─────────────────────

print_install_plan() {
  local header_color="1;36"
  local section_color="1;33"

  echo ""
  echo -e "\033[${header_color}m=== Installation Plan ===\033[0m"
  echo ""

  # Section 1: Binaries
  echo -e "\033[${section_color}m[Binaries]\033[0m"
  echo "  Version:    ${VERSION}"
  echo "  Target:     ${TARGET:-source build}"
  echo "  Dest:       $DEST"
  echo "  Install:    $DEST/$BIN_SERVER (MCP server)"
  echo "              $DEST/$BIN_CLI (CLI tool)"
  if [ "$FROM_SOURCE" -eq 1 ]; then
    echo "  Method:     Build from source"
  else
    echo "  Method:     Download pre-built binary"
    [ -n "${URL:-}" ] && echo "  URL:        $URL"
    if [ "$NO_VERIFY" -eq 1 ]; then
      echo "  Integrity:  UNSAFE cryptographic verification bypass (--no-verify)"
    elif [ "$RELEASE_TRUST_MODEL" = "minisign" ]; then
      echo "  Integrity:  required SHA256 + minisign-signed manifest before extraction"
    else
      echo "  Integrity:  required SHA256 + Sigstore/cosign before extraction"
    fi
    echo "  Release:    exact archive members + staged/installed version required"
  fi
  echo ""

  # Section 2: PATH changes
  echo -e "\033[${section_color}m[PATH]\033[0m"
  local dest_in_path=0
  case ":$PATH:" in
    *:"$DEST":*) dest_in_path=1 ;;
  esac
  if [ "$dest_in_path" -eq 1 ]; then
    echo "  $DEST is already in PATH (no changes needed)"
  elif [ "$EASY" -eq 1 ]; then
    for rc in "$HOME/.zshrc" "$HOME/.bashrc"; do
      if [ -e "$rc" ] && [ -w "$rc" ]; then
        if ! grep -qF "export PATH=\"$DEST:\$PATH\"" "$rc" 2>/dev/null; then
          echo "  Will append PATH export to: $rc"
        else
          echo "  PATH export already present in: $rc"
        fi
      fi
    done
  else
    echo "  $DEST is NOT in PATH (manual action needed)"
  fi
  echo ""

  # Section 3: Python migration
  if [ "$PYTHON_DETECTED" -eq 1 ]; then
    local _plan_marker="$PYTHON_MIGRATION_MARKER"
    local _plan_skip_marker="$PYTHON_MIGRATION_SKIP_MARKER"
    if [ -f "$_plan_marker" ] && [ "$FORCE_MIGRATE" -ne 1 ]; then
      echo -e "\033[${section_color}m[Python Migration]\033[0m"
      echo "  Already migrated — skipping (marker: $_plan_marker)"
      echo ""
    elif [ -f "$_plan_skip_marker" ] && [ "$FORCE_MIGRATE" -ne 1 ]; then
      echo -e "\033[${section_color}m[Python Migration]\033[0m"
      echo "  Previously skipped — keeping legacy Python active (marker: $_plan_skip_marker)"
      echo "  To migrate now, rerun with --migrate"
      echo ""
    else
      echo -e "\033[${section_color}m[Python Migration]\033[0m"
      [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && echo "  Will disable alias in:  $PYTHON_ALIAS_FILE (line $PYTHON_ALIAS_LINE)"
      [ "$PYTHON_BINARY_FOUND" -eq 1 ] && echo "  Will displace binary:   $PYTHON_BINARY_PATH"
      [ -n "$PYTHON_PID" ] && echo "  Will stop Python server: PID $PYTHON_PID"
      [ "$PYTHON_CLONE_FOUND" -eq 1 ] && echo "  Python clone detected:  $PYTHON_CLONE_PATH (not modified)"
      echo ""
    fi
  fi

  # Section 4: MCP config
  local mcp_scan
  mcp_scan="$(detect_mcp_configs "$PWD" 2>/dev/null || true)"
  if [ -n "$mcp_scan" ]; then
    echo -e "\033[${section_color}m[MCP Configurations]\033[0m"
    local tool path exists_flag
    while IFS=$'\t' read -r tool path exists_flag; do
      [ -z "${tool:-}" ] && continue
      if [ "$exists_flag" = "1" ]; then
        echo "  Will update: [$tool] $path"
      else
        local parent_dir
        parent_dir=$(dirname "$path")
        local grandparent_dir
        grandparent_dir=$(dirname "$parent_dir")
        if [ -d "$parent_dir" ] || [ -d "$grandparent_dir" ]; then
          echo "  Will create: [$tool] $path"
        fi
      fi
    done <<< "$mcp_scan"
    echo ""
  fi

  # Section 5: Remote HTTP readiness for Codex/other HTTP MCP clients
  if has_remote_http_client_targets; then
    echo -e "\033[${section_color}m[Remote HTTP]\033[0m"
    echo "  Connect URL: $(desired_mcp_http_url)"
    echo "  Will verify the local MCP HTTP endpoint after install"
    if ! service_management_allowed; then
      echo "  Will skip background service management: ${SERVICE_MANAGEMENT_SKIP_REASON}"
    elif platform_supports_user_service_management; then
      echo "  If needed, will install/start a background per-user service automatically"
    else
      echo "  Automatic background service management is not supported on this platform"
    fi
    echo ""
  fi

  # Section 6: Verification
  if [ "$VERIFY" -eq 1 ]; then
    echo -e "\033[${section_color}m[Post-install]\033[0m"
    echo "  Will run verification checks after installation"
    echo ""
  fi
}

# Dry-run mode: show plan and exit
if [ "$DRY_RUN" -eq 1 ]; then
  print_install_plan
  echo -e "\033[1;36m=== Dry run complete (no changes made) ===\033[0m"
  echo ""
  INSTALLER_EXIT_SUCCESS=1
  exit 0
fi

# Piped install (EASY=1) confirmation: show plan and ask before proceeding,
# unless --yes was passed or stdin is not a terminal (true pipe).
if [ "$EASY" -eq 1 ] && [ "$ASSUME_YES" -eq 0 ] && [ -t 1 ] && [ -e /dev/tty ]; then
  print_install_plan
  printf "Proceed with installation? [Y/n] "
  read -r confirm </dev/tty 2>/dev/null || confirm="y"
  case "$confirm" in
    [nN]*)
      info "Installation cancelled."
      INSTALLER_EXIT_SUCCESS=1
      exit 0
      ;;
  esac
fi

installer_path_owner_uid() {
  local path="$1"
  local owner=""
  owner=$(stat -c '%u' -- "$path" 2>/dev/null || exit "$?") \
    || owner=$(stat -f '%u' "$path" 2>/dev/null || exit "$?") \
    || return 1
  [[ "$owner" =~ ^[0-9]+$ ]] || return 1
  printf '%s' "$owner"
}

# Inspect every named component without creating anything or following a
# symlink. Unlike a PID file, this identity cannot be confused by PID reuse.
installer_directory_identity() {
  local path="$1" current="" remaining="" part="" identity=""
  case "$path" in
    /*) current=/; remaining="${path#/}" ;;
    *) current=$(pwd -P) || return 1; remaining="$path" ;;
  esac
  while [ -n "$remaining" ]; do
    part="${remaining%%/*}"
    if [ "$remaining" = "$part" ]; then remaining=""; else remaining="${remaining#*/}"; fi
    case "$part" in ''|.) continue ;; ..) return 1 ;; esac
    current="${current%/}/$part"
    [ ! -L "$current" ] && [ -d "$current" ] || return 1
  done
  identity=$(stat -c '%d:%i' -- "$current" 2>/dev/null || exit "$?") \
    || identity=$(stat -f '%d:%i' "$current" 2>/dev/null || exit "$?") \
    || return 1
  [[ "$identity" =~ ^[0-9]+:[0-9]+$ ]] || return 1
  printf '%s' "$identity"
}

installer_lock_fd_identity() {
  local fd="$1" identity=""
  case "$fd" in 7|8) ;; *) return 1 ;; esac

  # macOS /dev/fd reports the devfs device rather than the open directory's
  # device (GH#376). Inspect the inherited descriptor with native fstat instead.
  # Dup onto a fixed child-only fd before starting either interpreter: a closed
  # lock fd must fail in Bash, not accidentally name an interpreter's own file.
  # Keep stdin for the program so this also works with `curl ... | bash` and
  # stock macOS Bash 3.2. A failed/unusable Python (e.g. a developer-tools shim)
  # may fall back to Perl, but only successful, well-formed identities count.
  if command -v python3 >/dev/null 2>&1 && \
     identity=$(python3 - 2>/dev/null 3<&"$fd" <<'PY'
import os
import stat
import sys

try:
    info = os.fstat(3)
    if not stat.S_ISDIR(info.st_mode):
        raise SystemExit(1)
    sys.stdout.write("%d:%d" % (info.st_dev, info.st_ino))
except OSError:
    raise SystemExit(1)
PY
     ) && [[ "$identity" =~ ^[0-9]+:[0-9]+$ ]]; then
    printf '%s' "$identity"
    return 0
  fi
  if command -v perl >/dev/null 2>&1 && \
     identity=$(perl -MFcntl=:mode -e '
       open my $handle, "<&=", 3 or exit 1;
       my @info = stat($handle);
       @info && S_ISDIR($info[2]) or exit 1;
       print join(":", @info[0, 1]);
     ' 2>/dev/null 3<&"$fd") && [[ "$identity" =~ ^[0-9]+:[0-9]+$ ]]; then
    printf '%s' "$identity"
    return 0
  fi

  # Minimal Linux hosts may have flock/stat without either interpreter. Linux
  # procfs resolves an inherited fd to the underlying inode; this fallback is
  # deliberately unavailable on macOS and never uses the /dev/fd facade.
  [ "$(uname -s)" = Linux ] && [ -d "/proc/self/fd/$fd" ] || return 1
  identity=$(stat -Lc '%d:%i' -- /proc/self/fd/3 2>/dev/null 3<&"$fd" || exit "$?") || return 1
  [[ "$identity" =~ ^[0-9]+:[0-9]+$ ]] || return 1
  printf '%s' "$identity"
}

# Native flock locks the inherited open file description, so the installer
# retains it after this short helper exits. Never emulate it with process-owned
# fcntl locks: those would disappear with the helper. Supported Linux/macOS
# kernels implement flock directly; Perl must also have been built to use it.
installer_kernel_lock() {
  local fd="$1" operation="$2"
  case "$fd:$operation" in 7:acquire|8:acquire|7:release|8:release) ;; *) return 1 ;; esac
  # Command discovery alone cannot establish capability: macOS may expose a
  # Python developer-tools shim, and an installed flock may be unusable. Each
  # fallback must perform the same native operation on the same inherited open
  # file description. Contention still fails every attempt while the owner
  # holds its lock. Duplicate before startup so a closed fd cannot be reused.
  if command -v flock >/dev/null 2>&1; then
    if [ "$operation" = acquire ]; then
      if flock -n -x 3 2>/dev/null 3<&"$fd"; then return 0; fi
    else
      if flock -u 3 2>/dev/null 3<&"$fd"; then return 0; fi
    fi
  fi
  if command -v python3 >/dev/null 2>&1; then
    if python3 - "$operation" 2>/dev/null 3<&"$fd" <<'PY'
import fcntl
import sys

try:
    operation = fcntl.LOCK_EX | fcntl.LOCK_NB if sys.argv[1] == "acquire" else fcntl.LOCK_UN
    fcntl.flock(3, operation)
except OSError:
    raise SystemExit(1)
PY
    then return 0; fi
  fi
  if command -v perl >/dev/null 2>&1; then
    if perl -MConfig -MFcntl=:flock -e '
      die "Perl lacks native flock support\n" unless $Config{d_flock} eq "define";
      open my $handle, "<&=", 3 or die "Cannot open installer lock descriptor: $!\n";
      my $operation = $ARGV[0] eq "acquire" ? LOCK_EX | LOCK_NB : LOCK_UN;
      flock($handle, $operation) or die "Installer kernel lock failed: $!\n";
    ' "$operation" 2>/dev/null 3<&"$fd"; then return 0; fi
  fi
  err "Installer kernel lock $operation failed; a working flock, Python 3, or Perl with native flock support is required."
  return 1
}

verify_installer_lock_authorities() {
  local identity=""
  if [ "${DESTINATION_LOCKED:-0}" -eq 1 ]; then
    identity=$(installer_directory_identity "$DESTINATION_TARGET_DIR") || identity=""
    if [ -z "$identity" ] || [ "$identity" != "$DESTINATION_TARGET_IDENTITY" ] || \
       [ "$(installer_path_owner_uid "$DESTINATION_TARGET_DIR")" != "$DESTINATION_TARGET_UID" ]; then
      err "Install destination changed after lock acquisition; refusing pathname mutations: $DESTINATION_TARGET_DIR"
      return 1
    fi
    identity=$(installer_directory_identity "$DESTINATION_LOCK_DIR") || identity=""
    if [ -z "$identity" ] || [ "$identity" != "$DESTINATION_LOCK_IDENTITY" ] || \
       [ "$(installer_lock_fd_identity 8)" != "$identity" ] || \
       [ "$(installer_path_owner_uid "$DESTINATION_LOCK_DIR")" != "$DESTINATION_LOCK_UID" ] || \
       [ "$(installer_path_mode "$DESTINATION_LOCK_DIR")" != 700 ]; then
      err "Private installer lock authority changed; refusing pathname mutations: $DESTINATION_LOCK_DIR"
      return 1
    fi
  fi
  if [ "${LOCKED:-0}" -eq 1 ]; then
    identity=$(installer_directory_identity "$LOCK_DIR") || identity=""
    if [ -z "$identity" ] || [ "$identity" != "$LOCK_IDENTITY" ] || \
       [ "$(installer_lock_fd_identity 7)" != "$identity" ]; then
      err "Additional installer lock authority changed; refusing to continue: $LOCK_DIR"
      return 1
    fi
  fi
}

release_installer_lock() {
  local kind="$1" rc=0
  case "$kind" in
    initial)
      [ "${LOCKED:-0}" -eq 1 ] || return 0
      installer_kernel_lock 7 release || rc=$?
      exec 7<&-
      LOCKED=0
      ;;
    destination)
      [ "${DESTINATION_LOCKED:-0}" -eq 1 ] || return 0
      installer_kernel_lock 8 release || rc=$?
      exec 8<&-
      DESTINATION_LOCKED=0
      ;;
    *) return 1 ;;
  esac
  # Explicit unlock also releases any inherited copy held by a child. Do not
  # unlink a path: it may now name another directory or another acquisition.
  return "$rc"
}

remove_installer_tmp_dir() {
  local tmp_dir="$1"
  [ -n "$tmp_dir" ] || return 0
  [ -d "$tmp_dir" ] || return 0
  case "${tmp_dir##*/}" in
    mcp-agent-mail-install.*) ;;
    *)
      warn "Refusing automatic cleanup for unexpected temp path: ${tmp_dir}"
      return 1
      ;;
  esac

  if command -v python3 >/dev/null 2>&1; then
    python3 - "$tmp_dir" <<'PY'
import pathlib
import shutil
import sys

path = pathlib.Path(sys.argv[1])
if not path.name.startswith("mcp-agent-mail-install."):
    raise SystemExit("refusing unexpected temp path")
shutil.rmtree(path)
PY
    return $?
  fi

  find "$tmp_dir" -depth -mindepth 1 -type f -exec rm -f {} + 2>/dev/null || true
  find "$tmp_dir" -depth -mindepth 1 -type l -exec rm -f {} + 2>/dev/null || true
  find "$tmp_dir" -depth -mindepth 1 -type d -exec rmdir {} + 2>/dev/null || true
  rmdir "$tmp_dir"
}

handle_binary_transaction_signal() {
  local signal_name="$1"
  local signal_exit="$2"
  # A second signal must not recursively enter recovery. SIGKILL and power
  # loss remain next-run recovery cases by construction.
  trap - HUP INT QUIT TERM
  BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED=1
  if [ -n "${BINARY_TRANSACTION_ACTIVE_INSTALL_DIR:-}" ] && \
     [ "${BINARY_TRANSACTION_RECOVERY_ACTIVE:-0}" -eq 0 ]; then
    if ! recover_binary_pair_transaction "$BINARY_TRANSACTION_ACTIVE_INSTALL_DIR"; then
      err "Recovery after $signal_name failed closed; the active journal was retained."
    fi
  fi
  exit "$signal_exit"
}

cleanup() {
  local rc=$?
  # A non-zero return from an EXIT trap re-enters an inherited ERR trap on
  # Bash, with LINENO commonly reset to 1. Preserve the real process status
  # without manufacturing a second "unexpected" failure during cleanup.
  trap - ERR
  trap - HUP INT QUIT TERM
  # Old macOS Bash loses the fatal nounset status before invoking EXIT.
  if [ "$rc" -eq 0 ] && [ "${INSTALLER_EXIT_SUCCESS:-0}" -ne 1 ]; then
    rc=1
  fi
  if [ -n "${BINARY_TRANSACTION_ACTIVE_INSTALL_DIR:-}" ] && \
     [ "${BINARY_TRANSACTION_RECOVERY_ACTIVE:-0}" -eq 0 ] && \
     [ "${BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED:-0}" -eq 0 ]; then
    BINARY_TRANSACTION_EXIT_RECOVERY_ATTEMPTED=1
    if ! recover_binary_pair_transaction "$BINARY_TRANSACTION_ACTIVE_INSTALL_DIR"; then
      err "Exit-time binary transaction recovery failed closed; the active journal was retained."
      [ "$rc" -ne 0 ] || rc=1
    fi
  fi
  if [ -n "${TMP:-}" ]; then
    remove_installer_tmp_dir "$TMP" || true
  fi
  release_installer_lock initial || true
  release_installer_lock destination || true
  if [ "$rc" -ne 0 ]; then
    dump_verbose_tail
  fi
  return "$rc"
}

# Open descriptors, not PID records or a shared temporary pathname, carry lock
# ownership. Install cleanup before acquisition and retain both descriptors
# until transaction recovery and normal cleanup have finished.
LOCK_DIR=""
LOCKED=0
LOCK_IDENTITY=""
DESTINATION_LOCK_DIR=""
DESTINATION_LOCKED=0
DESTINATION_LOCK_IDENTITY=""
DESTINATION_LOCK_UID=""
DESTINATION_TARGET_DIR=""
DESTINATION_TARGET_IDENTITY=""
DESTINATION_TARGET_UID=""
TMP=""
trap cleanup EXIT
trap 'handle_binary_transaction_signal HUP 129' HUP
trap 'handle_binary_transaction_signal INT 130' INT
trap 'handle_binary_transaction_signal QUIT 131' QUIT
trap 'handle_binary_transaction_signal TERM 143' TERM

acquire_installer_lock() {
  local lock_dir="$1"
  local lock_kind="$2"
  local identity="" fd="" original_cwd="" acquired=0
  local target_dir="" target_identity="" target_uid="" lock_uid="" authority_uid=""
  case "$lock_kind" in initial) fd=7 ;; destination) fd=8 ;; *) return 1 ;; esac
  if [ "$lock_kind" = destination ]; then
    target_dir="$lock_dir"
    target_identity=$(installer_directory_identity "$target_dir") || {
      err "Install destination is not a non-symlink directory: $target_dir"
      return 1
    }
    lock_uid=$(id -u) || return 1
    [[ "$lock_uid" =~ ^[0-9]+$ ]] || return 1
    target_uid=$(installer_path_owner_uid "$target_dir") || return 1
    # The directory owner and a privileged system installer must rendezvous on
    # one lock, even when root installs into a user-owned /usr/local/bin.
    if [ "$lock_uid" != "$target_uid" ] && [ "$lock_uid" != 0 ]; then
      err "Install destination must be owned by the installing user (or use a privileged installer): $target_dir"
      return 1
    fi
    lock_dir="${target_dir%/}/.mcp-agent-mail-install.lock.${target_uid}.d"
    # A read-only open of a public bin directory lets an unrelated UID flock
    # that inode and deny installation. Never lock that public object. Keep
    # this owner-only authority stable instead; release only its descriptor.
    if ! (umask 077; ensure_real_directory_tree "$lock_dir" "private installer lock") || \
       [ "$(installer_path_mode "$lock_dir")" != 700 ]; then
      err "Installer lock must be an owner-only non-symlink directory: $lock_dir"
      return 1
    fi
    authority_uid=$(installer_path_owner_uid "$lock_dir") || return 1
    if { [ "$authority_uid" != "$target_uid" ] && [ "$authority_uid" != 0 ]; } || \
       { [ "$lock_uid" != "$authority_uid" ] && [ "$lock_uid" != 0 ]; }; then
      err "Installer lock authority belongs to another user; use its privileged owner: $lock_dir"
      return 1
    fi
  fi
  identity=$(installer_directory_identity "$lock_dir") || {
    err "Installer lock authority is not a non-symlink directory: $lock_dir"
    return 1
  }
  original_cwd=$(pwd -P) || return 1
  # Enter the directory before opening '.': a pathname raced to a FIFO/device
  # cannot hang an open or touch that object. Recheck the named authority after
  # acquiring the descriptor and again after the kernel grants the lock.
  cd -P -- "$lock_dir" || return 1
  case "$lock_kind" in initial) exec 7< . ;; destination) exec 8< . ;; esac
  cd -P -- "$original_cwd" || return 1
  if [ "$(installer_lock_fd_identity "$fd")" = "$identity" ] && \
     [ "$(installer_directory_identity "$lock_dir")" = "$identity" ] && \
     installer_kernel_lock "$fd" acquire; then
    acquired=1
  fi
  if [ "$acquired" -eq 1 ]; then
    case "$lock_kind" in
      initial) LOCKED=1; LOCK_DIR="$lock_dir"; LOCK_IDENTITY="$identity" ;;
      destination)
        DESTINATION_LOCKED=1; DESTINATION_LOCK_DIR="$lock_dir"; DESTINATION_LOCK_IDENTITY="$identity"
        DESTINATION_LOCK_UID="$authority_uid"; DESTINATION_TARGET_DIR="$target_dir"
        DESTINATION_TARGET_IDENTITY="$target_identity"; DESTINATION_TARGET_UID="$target_uid"
        ;;
    esac
    if verify_installer_lock_authorities; then return 0; fi
    release_installer_lock "$lock_kind" || true
  else
    case "$lock_kind" in initial) exec 7<&- ;; destination) exec 8<&- ;; esac
    err "Another installer is running or the lock authority is unsafe (lock $lock_dir)"
    err "Wait for the other installer to finish; no PID file or lock directory needs removal."
  fi
  return 1
}

# Create the destination and its private lock authority before acquisition;
# persistent install state and recovery remain behind that kernel lock.
if ! ensure_real_directory_tree "$DEST" "install destination"; then
  err "Install destination contains traversal, a symlink, or a non-directory component: $DEST"
  exit 1
fi
acquire_installer_lock "$DEST" destination || exit 1
if [ -n "$LOCK_FILE" ]; then
  LOCK_DIR="${LOCK_FILE}.d"
  if ! (umask 077; ensure_real_directory_tree "$LOCK_DIR" "additional installer lock"); then
    err "Additional installer lock must be an owner-only non-symlink directory: $LOCK_DIR"
    exit 1
  fi
  # Equivalent spellings of the destination must not lock our own inode twice.
  if [ "$(installer_directory_identity "$LOCK_DIR")" != "$DESTINATION_LOCK_IDENTITY" ]; then
    if [ "$(installer_path_owner_uid "$LOCK_DIR")" != "$(id -u)" ] || \
       [ "$(installer_path_mode "$LOCK_DIR")" != 700 ]; then
      err "Additional installer lock must be an owner-only non-symlink directory: $LOCK_DIR"
      exit 1
    fi
    acquire_installer_lock "$LOCK_DIR" initial || exit 1
  fi
fi
# Only the fixed active path is authoritative. A crash before its no-replace
# publication can leave `.preparing.*` evidence, but those unique directories
# neither trigger recovery nor block a later transaction.
BINARY_TRANSACTION_ACTIVE_INSTALL_DIR="$DEST"
if ! recover_binary_pair_transaction "$DEST"; then
  err "A previous binary transaction is ambiguous or user-modified; refusing to continue."
  err "Inspect $(binary_transaction_active_path "$DEST") without moving or deleting its evidence."
  exit 1
fi
BINARY_TRANSACTION_ACTIVE_INSTALL_DIR=""
preflight_destination_checks

TMP_PARENT="${TMPDIR:-/tmp}"
TMP=$(mktemp -d "${TMP_PARENT%/}/mcp-agent-mail-install.XXXXXX")

SERVER_BIN=""
CLI_BIN=""
INSTALL_METHOD_LABEL="release archive"

if [ "$FROM_SOURCE" -eq 0 ]; then
  info "Downloading $URL"
  binary_download_failed=0
  if ! download_to_file "$URL" "$TMP/$TAR" "binary-download"; then
    binary_download_failed=1
    if select_same_target_gzip_artifact; then
      warn "tar.xz artifact not available for $TARGET at $VERSION; trying tar.gz"
      verbose "binary-download:same_target_tar_gz_fallback version=${VERSION} url=${URL}"
      info "Downloading $URL"
      if download_to_file "$URL" "$TMP/$TAR" "binary-download"; then
        binary_download_failed=0
      fi
    fi
  fi
  if [ "$binary_download_failed" -eq 1 ]; then
    # If we preferred a musl artifact that isn't published for this release
    # (older tags only shipped gnu), fall back to the gnu artifact. A failed
    # release download never changes into a source build: that would discard
    # the caller's exact artifact-selection and verification intent.
    if linux_x86_64_gnu_fallback_allowed; then
      warn "musl artifact not available for $VERSION; falling back to gnu artifact"
      verbose "binary-download:musl_fallback_to_gnu version=${VERSION} url=${URL}"
      select_linux_x86_64_gnu_artifact
      info "Downloading $URL"
      if download_to_file "$URL" "$TMP/$TAR" "binary-download"; then
        binary_download_failed=0
      else
        if select_same_target_gzip_artifact; then
          warn "gnu tar.xz artifact not available for $VERSION; trying gnu tar.gz"
          verbose "binary-download:gnu_tar_gz_fallback version=${VERSION} url=${URL}"
          info "Downloading $URL"
          if download_to_file "$URL" "$TMP/$TAR" "binary-download"; then
            binary_download_failed=0
          fi
        fi
      fi
    fi
  fi
  if [ "$binary_download_failed" -eq 1 ]; then
    err "Could not download an exact release archive for $VERSION."
    err "The installer will not silently substitute a source build."
    err "Retry the release download, choose another --version, or pass --from-source explicitly."
    error_support_hint
    exit 1
  fi
fi

if [ "$FROM_SOURCE" -eq 1 ]; then
  INSTALL_METHOD_LABEL="exact-tag source build"
  info "Building exact release tag $VERSION from source"
  source_repository_url="https://github.com/${OWNER}/${REPO}.git"
  source_commit=""
  if ! checkout_exact_release_source "$source_repository_url" "$TMP/src" "$VERSION"; then
    err "Could not check out and verify exact release tag $VERSION."
    err "Source installation never builds an unverified default branch."
    exit 1
  fi
  source_commit=$(git -C "$TMP/src" rev-parse HEAD 2>/dev/null || true)
  if ! [[ "$source_commit" =~ ^[0-9a-f]{40}$ ]]; then
    err "Could not resolve one exact source commit for release tag $VERSION."
    exit 1
  fi
  ensure_rust "$TMP/src" || exit 1

  if ! source_lock_hash=$(source_dependency_lock_sha256 "$TMP/src"); then
    err "Release tag $VERSION requires a non-empty regular Cargo.lock for a locked source build."
    exit 1
  fi
  if ! (cd "$TMP/src" && cargo metadata --locked --format-version 1 > "$TMP/source-metadata.json") || \
     ! validate_source_dependency_paths "$TMP/src" "$TMP/source-metadata.json"; then
    err "Source builds require every local path dependency to stay inside the exact tagged checkout."
    exit 1
  fi

  source_target_dir="$TMP/source-target"
  if ! (cd "$TMP/src" && \
      CARGO_TARGET_DIR="$source_target_dir" \
      cargo build --locked --release -p mcp-agent-mail -p mcp-agent-mail-cli); then
    err "Build failed. Check compiler output above for details."
    error_support_hint
    exit 1
  fi
  if ! built_lock_hash=$(source_dependency_lock_sha256 "$TMP/src") || \
     [ "$built_lock_hash" != "$source_lock_hash" ]; then
    err "Cargo.lock changed during the locked source build; refusing installation."
    exit 1
  fi
  SOURCE_INSTALL_RECEIPT_ENABLED=1
  SOURCE_INSTALL_RELEASE_TAG="$VERSION"
  SOURCE_INSTALL_COMMIT="$source_commit"
  SOURCE_INSTALL_CARGO_LOCK_SHA256="$source_lock_hash"
  SERVER_BIN="$source_target_dir/release/$BIN_SERVER"
  CLI_BIN="$source_target_dir/release/$BIN_CLI"
  [ -x "$SERVER_BIN" ] || {
    err "Build failed: $BIN_SERVER not found"
    err "Retry with --verbose and ensure cargo build completed successfully."
    error_support_hint
    exit 1
  }
  [ -x "$CLI_BIN" ] || {
    err "Build failed: $BIN_CLI not found"
    err "Retry with --verbose and ensure cargo build completed successfully."
    error_support_hint
    exit 1
  }
else
  # Release archive verification is mandatory unless the caller explicitly
  # accepts the risk with --no-verify. This gate always runs before extraction.
  if [ "$NO_VERIFY" -eq 1 ]; then
    warn "UNSAFE: archive checksum and signature verification skipped (--no-verify)"
    warn "The archive's binaries will execute for version checks before installation."
    warn "Archive-member and exact-version checks remain mandatory."
  elif ! verify_release_archive "$TMP/$TAR" "$URL" "$TAR"; then
    err "Archive verification failed; aborting before extraction or installation."
    err "Retry with a fresh release, install the required verification tools, or use --no-verify only for a trusted local artifact."
    error_support_hint
    exit 1
  fi

  if ! verify_archive_members_exact "$TMP/$TAR"; then
    err "Archive member verification failed; aborting before extraction or installation."
    error_support_hint
    exit 1
  fi

  info "Extracting"
  EXTRACT_DIR="$TMP/extract"
  mkdir "$EXTRACT_DIR"
  extract_release_archive "$TMP/$TAR" "$EXTRACT_DIR"
  SERVER_BIN="$EXTRACT_DIR/$BIN_SERVER"
  CLI_BIN="$EXTRACT_DIR/$BIN_CLI"
fi

for staged_binary in "$SERVER_BIN" "$CLI_BIN"; do
  if [ ! -f "$staged_binary" ] || [ -L "$staged_binary" ] || \
     [ ! -s "$staged_binary" ] || [ ! -x "$staged_binary" ]; then
    err "Staged $INSTALL_METHOD_LABEL binary is not a non-empty executable regular file: $staged_binary"
    error_support_hint
    exit 1
  fi
done

if ! verify_release_binaries_exact "$SERVER_BIN" "$CLI_BIN" "Staged"; then
  err "Staged $INSTALL_METHOD_LABEL version verification failed; existing binaries were not replaced."
  error_support_hint
  exit 1
fi

if ! install_binary_pair_transactional "$SERVER_BIN" "$CLI_BIN" "$DEST"; then
  err "Binary pair installation failed."
  error_support_hint
  exit 1
fi
ok "Installed to $DEST ($INSTALL_METHOD_LABEL)"
ok "  $DEST/$BIN_SERVER"
ok "  $DEST/$BIN_CLI"
if [ "$FROM_SOURCE" -eq 1 ]; then
  source_receipt_path="$BINARY_TRANSACTION_LAST_ARCHIVE_PATH/source-receipt"
  if [ -z "$BINARY_TRANSACTION_LAST_ARCHIVE_PATH" ] || \
     ! validate_binary_transaction_source_receipt "$BINARY_TRANSACTION_LAST_ARCHIVE_PATH"; then
    err "The exact-tag source build committed without a readable source receipt."
    err "Inspect retained transaction history under $DEST before trusting this install."
    exit 1
  fi
  ok "  Source receipt: $source_receipt_path"
fi
prune_binary_transaction_history "$DEST"

if detect_mac_direct_exec_compat_mode; then
  warn "macOS direct execution compatibility mode enabled"
  warn "  Reason: ${MAC_DIRECT_EXEC_COMPAT_REASON}"
  if install_mac_python_cli_compat_launcher && install_mac_python_cli_shell_alias; then
    ok "Installed Python compatibility launcher for interactive 'am' usage"
  else
    err "Failed to install the Python compatibility launcher for this macOS host"
    error_support_hint
    exit 1
  fi
fi

# T5.0: Check if Python→Rust migration was already completed on a previous run.
# A marker file records that the database was successfully migrated, so we never
# attempt to overwrite the live Rust database with the old Python snapshot again.
PYTHON_MIGRATION_ALREADY_DONE=0
if [ -f "$PYTHON_MIGRATION_MARKER" ]; then
  PYTHON_MIGRATION_ALREADY_DONE=1
  verbose "python_migration_marker:found path=${PYTHON_MIGRATION_MARKER}"
fi

PYTHON_MIGRATION_SKIP_ALREADY_CHOSEN=0
if [ -f "$PYTHON_MIGRATION_SKIP_MARKER" ]; then
  PYTHON_MIGRATION_SKIP_ALREADY_CHOSEN=1
  verbose "python_migration_skip_marker:found path=${PYTHON_MIGRATION_SKIP_MARKER}"
fi

# Displace Python installation if detected (T2.2)
if [ "$PYTHON_DETECTED" -eq 1 ]; then
  if [ "$PYTHON_MIGRATION_ALREADY_DONE" -eq 1 ] && [ "$FORCE_MIGRATE" -ne 1 ]; then
    MIGRATE_PYTHON=0
    info "Python installation detected but migration was already completed previously."
    info "  Marker: $PYTHON_MIGRATION_MARKER"
    info "  To force re-migration: re-run with --migrate"
    # Still displace alias/binary so `am` resolves to Rust, but skip DB migration.
    # Do NOT call stop_python_server here — if migration is already done, the
    # running server (if any) is the Rust server, not Python.
    if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 0 ]; then
      displace_python_alias 2>/dev/null || true
      displace_python_binary 2>/dev/null || true
    fi
  elif [ "$PYTHON_MIGRATION_SKIP_ALREADY_CHOSEN" -eq 1 ] && [ "$FORCE_MIGRATE" -ne 1 ]; then
    MIGRATE_PYTHON=0
    info "Python installation detected but Python→Rust migration was previously skipped."
    info "  Marker: $PYTHON_MIGRATION_SKIP_MARKER"
    info "  To migrate now: re-run with --migrate"
  elif [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ]; then
    MIGRATE_PYTHON=0
    warn "Keeping the existing Python installation active because this macOS host blocks direct execution of the newly installed Rust binaries."
  else
    MIGRATE_PYTHON=1
    if [ "$FORCE_NO_MIGRATE" -eq 1 ]; then
      MIGRATE_PYTHON=0
      warn "Skipping Python displacement due to --no-migrate."
      write_python_migration_skip_marker "explicit --no-migrate"
    elif [ "$FORCE_MIGRATE" -eq 1 ]; then
      MIGRATE_PYTHON=1
      info "Forcing Python displacement due to --migrate."
    elif [ "${ASSUME_YES:-0}" -eq 1 ]; then
      MIGRATE_PYTHON=1
      info "Auto-accepting Python→Rust migration (--yes)."
    elif [ "$EASY" -eq 0 ] && [ -t 0 ]; then
      # Interactive mode: ask the user
      echo ""
      info "An existing Python mcp-agent-mail installation was detected."
      info "The Rust binary has been installed. To ensure 'am' resolves to the"
      info "new Rust version, the Python alias/binary should be displaced."
      echo ""
      printf "%s" "Migrate from Python to Rust? [Y/n] "
      read -r answer </dev/tty 2>/dev/null || answer="y"
      case "$answer" in
        [nN]*)
          MIGRATE_PYTHON=0
          warn "Skipping Python displacement."
          write_python_migration_skip_marker "interactive decline"
          if [ "$PYTHON_ALIAS_FOUND" -eq 1 ]; then
            warn "The shell alias 'am' still points to the Python version."
            warn "The Rust binary is available as: $DEST/$BIN_CLI"
            warn "To use Rust: remove the alias from $PYTHON_ALIAS_FILE or run:"
            warn "  $DEST/$BIN_CLI <command>"
          fi
          ;;
      esac
    fi

    if [ "$MIGRATE_PYTHON" -eq 1 ]; then
      stop_python_server
      # GH#384: copying the source does not establish that Rust can use it.
      # Keep the Python launchers, shell startup, env and client configs intact
      # until migration, integrity and archive-parity verification succeed.
      resolve_database_path
    fi
  fi
fi

MCP_CONFIG_SCAN="$(detect_mcp_configs "$PWD" || true)"
if [ "$QUIET" -eq 0 ] && [ -n "$MCP_CONFIG_SCAN" ]; then
  SHOWN_MCP_CONFIGS=0
  while IFS=$'\t' read -r tool path exists_flag; do
    [ -z "${tool:-}" ] && continue
    if [ "${AM_INSTALL_LIST_ALL_MCP_CONFIGS:-0}" != "1" ] && [ "$exists_flag" != "1" ]; then
      continue
    fi
    if [ "$SHOWN_MCP_CONFIGS" -eq 0 ]; then
      info "Detected MCP config files"
    fi
    SHOWN_MCP_CONFIGS=$((SHOWN_MCP_CONFIGS + 1))
    if [ "$exists_flag" = "1" ]; then
      ok "[$tool] $path"
    else
      info "[$tool] $path (missing)"
    fi
  done <<< "$MCP_CONFIG_SCAN"
fi

collect_migration_counts() {
  local db_path="$1"
  if [ ! -f "$db_path" ]; then
    echo "db_helper_unavailable"
    return 0
  fi
  local tables=(
    projects
    agents
    messages
    message_recipients
    file_reservations
    agent_links
    message_summaries
    product_project_links
  )
  local table count summary=""
  for table in "${tables[@]}"; do
    count=$(installed_am_db_query_scalar "$db_path" "SELECT COUNT(*) FROM ${table};" 2>/dev/null || echo "na")
    summary+="${table}=${count};"
  done
  echo "$summary"
}

migration_count_value_from_summary() {
  local summary="$1"
  local table="$2"
  if [ -z "$summary" ] || [ "$summary" = "db_helper_unavailable" ]; then
    echo "na"
    return 0
  fi
  printf "%s" "$summary" | tr ';' '\n' | awk -F= -v key="$table" '
    $1 == key { print $2; found=1; exit }
    END { if (!found) print "na" }
  '
}

migration_core_counts_preserved() {
  local before_summary="$1"
  local after_summary="$2"
  local mode="${3:-strict}"
  local core_tables=(
    projects
    agents
    messages
    message_recipients
  )
  if [ "$mode" != "recovery_relaxed" ]; then
    core_tables+=(file_reservations)
  fi
  local table before after
  for table in "${core_tables[@]}"; do
    before=$(migration_count_value_from_summary "$before_summary" "$table")
    after=$(migration_count_value_from_summary "$after_summary" "$table")
    if [[ "$before" =~ ^[0-9]+$ ]]; then
      if ! [[ "$after" =~ ^[0-9]+$ ]]; then
        warn "Migration row count verification could not read a post-migration count for ${table}: before=${before} after=${after:-<missing>}"
        return 1
      fi
      if [ "$after" -lt "$before" ]; then
        warn "Migration row count regressed for ${table}: before=${before} after=${after}"
        return 1
      fi
    fi
  done
  return 0
}

extract_migration_error_line() {
  local output="$1"
  local line

  line=$(printf "%s\n" "$output" | awk '
    {
      lower = tolower($0)
    }
    lower ~ /error:|failed|panic|aborted|integrity_check|timestamp conversion failed|unknown timestamp format/ {
      print
      exit
    }
  ')
  if [ -n "$line" ]; then
    printf "%s" "$line"
    return 0
  fi

  printf "%s\n" "$output" | awk '
    NF &&
    $0 !~ /^Database format:/ &&
    $0 !~ /^Backup created:/ &&
    $0 !~ /^Converting timestamps/ &&
    $0 !~ /^Migration complete/ &&
    $0 !~ /^Migration needed:/ &&
    $0 !~ /^No migration needed/ &&
    $0 !~ /^Database does not contain migratable TEXT timestamps/ &&
    $0 !~ /^  (Converted|Skipped|NULLs|Backup|Format|Row count):/ {
      print
      exit
    }
  '
}

migration_output_has_unresolved_warnings() {
  local output="$1"
  printf "%s\n" "$output" | grep -qiE "database still contains TEXT timestamps|migration completed with errors|migration needed: run|unknown timestamp format"
}

migration_output_has_schema_instability() {
  local output="$1"
  printf "%s\n" "$output" | grep -qiE "schema migration hit sqlite engine instability|schema migration path was skipped due to backend instability"
}

sqlite_table_exists() {
  local db_path="$1"
  local table="$2"
  local exists
  exists=$(installed_am_db_query_scalar "$db_path" "SELECT 1 FROM sqlite_master WHERE type='table' AND name='${table}' LIMIT 1;" 2>/dev/null || true)
  [ "$exists" = "1" ]
}

sqlite_column_exists() {
  local db_path="$1"
  local table="$2"
  local column="$3"
  local exists
  exists=$(installed_am_db_query_scalar "$db_path" "SELECT 1 FROM pragma_table_info('${table}') WHERE name='${column}' LIMIT 1;" 2>/dev/null || true)
  [ "$exists" = "1" ]
}

sqlite_text_timestamp_columns_remaining() {
  local db_path="$1"
  local timestamp_columns=(
    "projects:created_at"
    "agents:inception_ts"
    "agents:last_active_ts"
    "messages:created_ts"
    "message_recipients:read_ts"
    "message_recipients:ack_ts"
    "file_reservations:created_ts"
    "file_reservations:expires_ts"
    "file_reservations:released_ts"
    "agent_links:created_ts"
    "agent_links:updated_ts"
    "agent_links:expires_ts"
    "products:created_at"
    "product_project_links:created_at"
  )
  local remaining="" pair table column detected

  if [ ! -f "$db_path" ]; then
    printf ''
    return 0
  fi

  for pair in "${timestamp_columns[@]}"; do
    table="${pair%%:*}"
    column="${pair##*:}"
    sqlite_table_exists "$db_path" "$table" || continue
    sqlite_column_exists "$db_path" "$table" "$column" || continue
    detected=$(installed_am_db_query_scalar "$db_path" "SELECT 1 FROM ${table} WHERE typeof(${column}) = 'text' LIMIT 1;" 2>/dev/null || true)
    if [ "$detected" = "1" ]; then
      if [ -n "$remaining" ]; then
        remaining="${remaining}, "
      fi
      remaining="${remaining}${table}.${column}"
    fi
  done

  printf '%s' "$remaining"
}

SQLITE_LAST_PRAGMA_FAILURE=""
SQLITE_POST_MIGRATION_FAILURES=""
SQLITE_POST_MIGRATION_REMAINING_TEXT_COLUMNS=""

sqlite_pragma_reports_ok() {
  local db_path="$1"
  local pragma="$2"
  local output="" line trimmed normalized
  local seen=0

  SQLITE_LAST_PRAGMA_FAILURE=""

  if ! installed_am_db_query_scalar "$db_path" "SELECT 1;" >/dev/null 2>&1; then
    SQLITE_LAST_PRAGMA_FAILURE="db helper unavailable"
    return 1
  fi
  if [ ! -f "$db_path" ]; then
    SQLITE_LAST_PRAGMA_FAILURE="database missing: $db_path"
    return 1
  fi

  output=$(installed_am_db_query_scalar "$db_path" "PRAGMA ${pragma};" 2>/dev/null || true)

  while IFS= read -r line; do
    trimmed=$(printf '%s' "$line" | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//')
    [ -z "$trimmed" ] && continue
    seen=1
    normalized=$(printf '%s' "$trimmed" | tr '[:upper:]' '[:lower:]')
    if [ "$normalized" != "ok" ]; then
      SQLITE_LAST_PRAGMA_FAILURE="$trimmed"
      return 1
    fi
  done <<< "$output"

  if [ "$seen" -eq 0 ]; then
    SQLITE_LAST_PRAGMA_FAILURE="<empty>"
    return 1
  fi

  return 0
}

append_sqlite_verification_failure() {
  local failure="$1"
  if [ -z "$failure" ]; then
    return 0
  fi
  if [ -n "$SQLITE_POST_MIGRATION_FAILURES" ]; then
    SQLITE_POST_MIGRATION_FAILURES="${SQLITE_POST_MIGRATION_FAILURES}; "
  fi
  SQLITE_POST_MIGRATION_FAILURES="${SQLITE_POST_MIGRATION_FAILURES}${failure}"
}

sqlite_post_migration_verify() {
  local db_path="$1"
  local before_counts="$2"
  local after_counts="$3"
  local count_mode="${4:-strict}"

  SQLITE_POST_MIGRATION_FAILURES=""
  SQLITE_POST_MIGRATION_REMAINING_TEXT_COLUMNS=""

  if ! sqlite_pragma_reports_ok "$db_path" "quick_check"; then
    append_sqlite_verification_failure "quick_check=${SQLITE_LAST_PRAGMA_FAILURE:-<empty>}"
  fi
  if ! sqlite_pragma_reports_ok "$db_path" "integrity_check"; then
    append_sqlite_verification_failure "integrity_check=${SQLITE_LAST_PRAGMA_FAILURE:-<empty>}"
  fi

  SQLITE_POST_MIGRATION_REMAINING_TEXT_COLUMNS=$(sqlite_text_timestamp_columns_remaining "$db_path")
  if [ -n "$SQLITE_POST_MIGRATION_REMAINING_TEXT_COLUMNS" ]; then
    append_sqlite_verification_failure "text_timestamps=${SQLITE_POST_MIGRATION_REMAINING_TEXT_COLUMNS}"
  fi

  if ! migration_core_counts_preserved "$before_counts" "$after_counts" "$count_mode"; then
    append_sqlite_verification_failure "core_row_counts_regressed"
  fi

  [ -z "$SQLITE_POST_MIGRATION_FAILURES" ]
}

sqlite_lightweight_self_heal() {
  local db_path="$1"
  local output=""

  if ! installed_am_db_query_scalar "$db_path" "SELECT 1;" >/dev/null 2>&1; then
    warn "FrankenSQLite DB helper is unavailable; cannot run installer structural self-heal."
    return 1
  fi
  if [ ! -f "$db_path" ]; then
    warn "SQLite structural self-heal target not found: $db_path"
    return 1
  fi

  if output=$(installed_am_db_exec "$db_path" <<'SQL' 2>&1
PRAGMA busy_timeout=60000;
PRAGMA wal_checkpoint(TRUNCATE);
REINDEX;
PRAGMA optimize;
SQL
); then
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:self_heal_db ${line}"
    done <<< "$output"
    ok "Applied DB checkpoint/reindex/optimize self-heal"
    return 0
  else
    warn "DB structural self-heal failed: $(printf '%s\n' "$output" | sed -n '1p')"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:self_heal_db ${line}"
    done <<< "$output"
    return 1
  fi
}

installer_reconstruct_database_from_archive() {
  local db_path="$1"
  local storage_root="$2"
  local output=""

  if [ ! -x "$DEST/$BIN_CLI" ]; then
    warn "Rust CLI not found at $DEST/$BIN_CLI; cannot run archive reconstruction."
    return 1
  fi

  if output=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite:///$db_path" STORAGE_ROOT="$storage_root" "$DEST/$BIN_CLI" doctor reconstruct --yes 7<&- 8<&- 2>&1); then
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:doctor_reconstruct ${line}"
    done <<< "$output"
    ok "Archive-backed database reconstruction completed"
    return 0
  else
    warn "Archive reconstruction failed: $(printf '%s\n' "$output" | sed -n '1p')"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:doctor_reconstruct ${line}"
    done <<< "$output"
    return 1
  fi
}

INSTALLER_ARCHIVE_PARITY_FAILURE=""
installer_archive_parity_verify() {
  local db_path="$1"
  local storage_root="$2"
  local output=""
  local parse_status=0

  INSTALLER_ARCHIVE_PARITY_FAILURE=""

  if [ ! -x "$DEST/$BIN_CLI" ]; then
    warn "Rust CLI not found at $DEST/$BIN_CLI; cannot run archive parity verification."
    return 1
  fi

  if ! output=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite:///$db_path" STORAGE_ROOT="$storage_root" "$DEST/$BIN_CLI" doctor check --json 7<&- 8<&- 2>&1); then
    warn "Post-migration doctor check failed: $(printf '%s\n' "$output" | sed -n '1p')"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:doctor_check ${line}"
    done <<< "$output"
    return 1
  fi

  while IFS= read -r line; do
    [ -n "$line" ] && verbose "migration:doctor_check ${line}"
  done <<< "$output"

  INSTALLER_ARCHIVE_PARITY_FAILURE=$(
    INSTALLER_DOCTOR_CHECK_JSON="$output" python3 - <<'PY'
import json
import os
import sys

text = os.environ.get("INSTALLER_DOCTOR_CHECK_JSON", "")
start = text.find("{")
if start < 0:
    sys.exit(2)

try:
    payload = json.loads(text[start:])
except Exception:
    sys.exit(2)

for check in payload.get("checks", []):
    if check.get("check") == "archive_db_parity" and check.get("status") == "fail":
        print(check.get("detail") or "archive_db_parity failed")
        sys.exit(0)

sys.exit(1)
PY
  )
  parse_status=$?

  if [ "$parse_status" -eq 0 ]; then
    warn "Post-migration archive parity check failed: ${INSTALLER_ARCHIVE_PARITY_FAILURE}"
    return 1
  fi
  if [ "$parse_status" -eq 1 ]; then
    return 0
  fi

  warn "Post-migration archive parity check could not be parsed safely."
  return 1
}

installer_apply_schema_migration() {
  local db_path="$1"
  local storage_root="$2"
  local output="" output_fallback="" summary_line="" success_output="" success_label=""

  if [ ! -x "$DEST/$BIN_CLI" ]; then
    warn "Rust CLI not found at $DEST/$BIN_CLI; cannot reapply schema migration."
    return 1
  fi

  if output=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite:///$db_path" STORAGE_ROOT="$storage_root" "$DEST/$BIN_CLI" migrate --force 7<&- 8<&- 2>&1); then
    success_output="$output"
    success_label="primary"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:schema_refresh ${line}"
    done <<< "$output"
  elif output_fallback=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite+aiosqlite:///$db_path" STORAGE_ROOT="$storage_root" "$DEST/$BIN_CLI" migrate --force 7<&- 8<&- 2>&1); then
    success_output="$output_fallback"
    success_label="fallback"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:schema_refresh_primary ${line}"
    done <<< "$output"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:schema_refresh_fallback ${line}"
    done <<< "$output_fallback"
  else
    summary_line=$(extract_migration_error_line "$output_fallback")
    [ -z "$summary_line" ] && summary_line=$(extract_migration_error_line "$output")
    [ -z "$summary_line" ] && summary_line=$(printf '%s\n%s\n' "$output" "$output_fallback" | sed -n '1p')
    warn "Schema refresh failed after database repair: ${summary_line:-<empty>}"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:schema_refresh_primary ${line}"
    done <<< "$output"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:schema_refresh_fallback ${line}"
    done <<< "$output_fallback"
    return 1
  fi

  if migration_output_has_schema_instability "$success_output" || migration_output_has_unresolved_warnings "$success_output"; then
    summary_line=$(extract_migration_error_line "$success_output")
    [ -z "$summary_line" ] && summary_line=$(printf '%s\n' "$success_output" | sed -n '1p')
    warn "Schema refresh reported unresolved warnings after database repair (${success_label}): ${summary_line:-<empty>}"
    return 1
  fi

  ok "Reapplied schema migration after database repair"
  return 0
}

sqlite_timestamp_fallback_migration() {
  local db_path="$1"
  local integrity_failure=""
  local post_heal_failure=""
  SQLITE_FALLBACK_BACKUP_PATH=""

  if ! installed_am_db_query_scalar "$db_path" "SELECT 1;" >/dev/null 2>&1; then
    warn "FrankenSQLite DB helper is unavailable; cannot run installer fallback timestamp migration."
    return 1
  fi
  if [ ! -f "$db_path" ]; then
    warn "Fallback timestamp migration target not found: $db_path"
    return 1
  fi

  # Cap backup count to prevent disk fill-up during cascading recovery.
  local existing_bak_count=0
  existing_bak_count=$(find "$(dirname "$db_path")" -maxdepth 1 -type f -name "$(basename "$db_path").bak.*" 2>/dev/null | wc -l | tr -d ' ')
  if [ "$existing_bak_count" -ge 3 ]; then
    verbose "sqlite_timestamp_fallback_migration:backup_skipped existing_count=${existing_bak_count}"
    warn "Skipping fallback backup (${existing_bak_count} backups already exist). Clean old backups to reclaim space."
  else
    # Check disk space before creating backup
    local _db_size_kb=0 _avail_kb=0
    _db_size_kb=$(du -k "$db_path" 2>/dev/null | awk '{print $1}')
    _avail_kb=$(df -Pk "$(dirname "$db_path")" 2>/dev/null | awk 'NR==2 {print $4}')
    if [ "${_avail_kb:-0}" -gt 0 ] && [ "$_avail_kb" -lt "$(( _db_size_kb * 2 ))" ]; then
      warn "Insufficient disk space for fallback backup (need ~$(( _db_size_kb * 2 / 1024 ))MB, have $(( _avail_kb / 1024 ))MB). Skipping."
    else
      local backup_ts backup_path
      backup_ts=$(date -u +%Y%m%d_%H%M%S)
      backup_path="${db_path}.bak.${backup_ts}"
      if copy_sqlite_snapshot "$db_path" "$backup_path"; then
        SQLITE_FALLBACK_BACKUP_PATH="$backup_path"
        ok "Created fallback migration backup at $backup_path"
      else
        warn "Failed to create fallback migration backup at $backup_path"
      fi
    fi
  fi

  local sql_file updates
  if command -v mktemp >/dev/null 2>&1; then
    sql_file=$(mktemp "${TMPDIR:-/tmp}/am-sqlite-fallback.XXXXXX.sql")
  else
    sql_file="${TMPDIR:-/tmp}/am-sqlite-fallback.$$.$RANDOM.sql"
    : > "$sql_file"
  fi
  updates=0

  {
    echo "PRAGMA busy_timeout=5000;"
    echo "BEGIN IMMEDIATE;"
  } > "$sql_file"

  local timestamp_columns=(
    "projects:created_at"
    "agents:inception_ts"
    "agents:last_active_ts"
    "messages:created_ts"
    "message_recipients:read_ts"
    "message_recipients:ack_ts"
    "file_reservations:created_ts"
    "file_reservations:expires_ts"
    "file_reservations:released_ts"
    "agent_links:created_ts"
    "agent_links:updated_ts"
    "agent_links:expires_ts"
    "products:created_at"
    "product_project_links:created_at"
  )
  local pair table column
  for pair in "${timestamp_columns[@]}"; do
    table="${pair%%:*}"
    column="${pair##*:}"
    sqlite_table_exists "$db_path" "$table" || continue
    sqlite_column_exists "$db_path" "$table" "$column" || continue
    cat >> "$sql_file" <<SQL
UPDATE ${table}
SET ${column} =
  CASE
    WHEN trim(${column}) <> '' AND trim(${column}) NOT GLOB '*[^0-9]*'
    THEN CAST(trim(${column}) AS INTEGER)
    ELSE CAST(strftime('%s', ${column}) AS INTEGER) * 1000000
      + CASE
          WHEN instr(${column}, '.') > 0
          THEN CAST(substr(${column} || '000000', instr(${column}, '.') + 1, 6) AS INTEGER)
          ELSE 0
        END
  END
WHERE typeof(${column}) = 'text';
SQL
    updates=$((updates + 1))
  done

  echo "COMMIT;" >> "$sql_file"

  if ! installed_am_db_exec "$db_path" < "$sql_file" >/dev/null 2>&1; then
    warn "installer fallback timestamp migration failed."
    rm -f "$sql_file" 2>/dev/null || true
    return 1
  fi
  rm -f "$sql_file" 2>/dev/null || true

  # Ensure subsequent readers don't see stale sidecars from failed attempts.
  rm -f "${db_path}-wal" "${db_path}-shm" 2>/dev/null || true

  if ! sqlite_pragma_reports_ok "$db_path" "integrity_check"; then
    integrity_failure="${SQLITE_LAST_PRAGMA_FAILURE:-<empty>}"
    warn "installer fallback migration produced integrity_check='${integrity_failure}'"
    warn "Attempting installer fallback self-heal before escalating to archive-backed recovery."
    if sqlite_lightweight_self_heal "$db_path" && sqlite_pragma_reports_ok "$db_path" "integrity_check"; then
      ok "installer fallback self-heal cleared post-migration integrity failures"
    else
      post_heal_failure="${SQLITE_LAST_PRAGMA_FAILURE:-$integrity_failure}"
      warn "installer fallback self-heal could not clear integrity_check='${post_heal_failure}'"
      return 1
    fi
  fi

  local remaining_text_columns
  remaining_text_columns=$(sqlite_text_timestamp_columns_remaining "$db_path")
  if [ -n "$remaining_text_columns" ]; then
    warn "installer fallback left TEXT-affinity timestamp rows in: ${remaining_text_columns}"
    warn "Continuing to Rust schema refresh so text-affinity tables can be rebuilt safely."
  fi

  verbose "migration:fallback_sqlite ok db=${db_path} update_statements=${updates} backup=${SQLITE_FALLBACK_BACKUP_PATH:-<none>}"
  ok "Database timestamp fallback completed"
  return 0
}

# Run database migration if we copied a Python DB
if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 0 ] && [ -n "$PYTHON_DB_MIGRATED_PATH" ] && [ -f "$PYTHON_DB_MIGRATED_PATH" ]; then
  info "Running database migration on copied Python database"
  migration_start=0
  migration_end=0
  migration_seconds=0
  migration_output=""
  migration_output_fallback=""
  migration_before_counts=""
  migration_after_counts=""
  migration_integrity=""
  migration_has_unresolved_warnings=0
  migration_requires_fallback=0
  migration_schema_refresh_failed=0
  migration_pristine_backup=""
  SQLITE_FALLBACK_BACKUP_PATH=""
  migration_restore_ok=0
  migration_fallback_ok=0
  migration_succeeded=0
  migration_final_verification_failed=0
  migration_recovery_needed=0

  migration_pristine_ts=$(date -u +%Y%m%d_%H%M%S)
  migration_pristine_backup="${PYTHON_DB_MIGRATED_PATH}.pre-migrate.${migration_pristine_ts}"

  # Check disk space and existing backup count before creating pristine snapshot
  _pre_migrate_count=0
  _pre_migrate_count=$(count_matching_backup_files "${PYTHON_DB_MIGRATED_PATH}.pre-migrate.")
  if [ "$_pre_migrate_count" -ge 3 ]; then
    migration_pristine_backup=""
    warn "Skipping pristine backup (${_pre_migrate_count} pre-migrate backups already exist)."
    warn "Old backup files match ${PYTHON_DB_MIGRATED_PATH}.pre-migrate.*; review them before removing anything manually."
  elif ! check_copy_disk_space "$PYTHON_DB_MIGRATED_PATH" "$(dirname "$PYTHON_DB_MIGRATED_PATH")" 2; then
    migration_pristine_backup=""
    warn "Insufficient disk space for pristine migration snapshot. Skipping backup."
  elif copy_sqlite_snapshot "$PYTHON_DB_MIGRATED_PATH" "$migration_pristine_backup"; then
    verbose "migration:pristine_backup path=${migration_pristine_backup}"
  else
    migration_pristine_backup=""
    warn "Failed to create pristine migration snapshot before am migrate."
  fi

  migration_before_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
  migration_start=$(date +%s)
  if migration_output=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite:///$PYTHON_DB_MIGRATED_PATH" "$DEST/$BIN_CLI" migrate --force 7<&- 8<&- 2>&1); then
    migration_end=$(date +%s)
    migration_seconds=$((migration_end - migration_start))
    migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
    verbose "migration:ok duration_s=${migration_seconds} db=${PYTHON_DB_MIGRATED_PATH}"
    verbose "migration:row_counts_before ${migration_before_counts}"
    verbose "migration:row_counts_after ${migration_after_counts}"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:output ${line}"
    done <<< "$migration_output"
    if printf "%s\n" "$migration_output" | grep -qiE "database still contains TEXT timestamps|migration completed with errors|migration needed: run"; then
      migration_has_unresolved_warnings=1
    fi
    if printf "%s\n" "$migration_output" | grep -qiE "schema migration hit sqlite engine instability|schema migration path was skipped due to backend instability"; then
      migration_requires_fallback=1
    fi
    info "Database migration command completed; verifying results"
    if [ "$migration_has_unresolved_warnings" -eq 1 ]; then
      warn "Database migration completed with unresolved warnings."
      warn "Review migration output with --verbose and retry if needed:"
      warn "  AM_INTERFACE_MODE=cli DATABASE_URL=sqlite:///$PYTHON_DB_MIGRATED_PATH am migrate --force"
    fi
    migration_succeeded=1
  elif migration_output_fallback=$(AM_INTERFACE_MODE=cli DATABASE_URL="sqlite+aiosqlite:///$PYTHON_DB_MIGRATED_PATH" "$DEST/$BIN_CLI" migrate --force 7<&- 8<&- 2>&1); then
    migration_end=$(date +%s)
    migration_seconds=$((migration_end - migration_start))
    migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
    verbose "migration:ok_fallback duration_s=${migration_seconds} db=${PYTHON_DB_MIGRATED_PATH}"
    verbose "migration:row_counts_before ${migration_before_counts}"
    verbose "migration:row_counts_after ${migration_after_counts}"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:output_primary ${line}"
    done <<< "$migration_output"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:output_fallback ${line}"
    done <<< "$migration_output_fallback"
    if printf "%s\n%s\n" "$migration_output" "$migration_output_fallback" | grep -qiE "database still contains TEXT timestamps|migration completed with errors|migration needed: run"; then
      migration_has_unresolved_warnings=1
    fi
    if printf "%s\n%s\n" "$migration_output" "$migration_output_fallback" | grep -qiE "schema migration hit sqlite engine instability|schema migration path was skipped due to backend instability"; then
      migration_requires_fallback=1
    fi
    info "Database migration command completed; verifying results"
    if [ "$migration_has_unresolved_warnings" -eq 1 ]; then
      warn "Database migration completed with unresolved warnings."
      warn "Review migration output with --verbose and retry if needed:"
      warn "  AM_INTERFACE_MODE=cli DATABASE_URL=sqlite:///$PYTHON_DB_MIGRATED_PATH am migrate --force"
    fi
    migration_succeeded=1
  else
    first_error_line=""
    retry_error_line=""
    migration_end=$(date +%s)
    migration_seconds=$((migration_end - migration_start))
    verbose "migration:failed duration_s=${migration_seconds} db=${PYTHON_DB_MIGRATED_PATH}"
    verbose "migration:row_counts_before ${migration_before_counts}"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:output_primary ${line}"
    done <<< "$migration_output"
    while IFS= read -r line; do
      [ -n "$line" ] && verbose "migration:output_fallback ${line}"
    done <<< "$migration_output_fallback"
    first_error_line=$(extract_migration_error_line "$migration_output")
    retry_error_line=$(extract_migration_error_line "$migration_output_fallback")
    [ -n "$first_error_line" ] && warn "Primary migration failure summary: $first_error_line"
    [ -n "$retry_error_line" ] && warn "Fallback migration failure summary: $retry_error_line"
    if [ -z "$first_error_line" ] && [ -n "$migration_output" ]; then
      warn "Primary migration command exited non-zero; see --verbose log for full output."
    fi
    if [ -z "$retry_error_line" ] && [ -n "$migration_output_fallback" ]; then
      warn "Fallback migration command exited non-zero; see --verbose log for full output."
    fi
    if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
      if copy_sqlite_snapshot "$migration_pristine_backup" "$PYTHON_DB_MIGRATED_PATH"; then
        migration_restore_ok=1
        warn "Restored database from pristine snapshot after failed am migrate."
      else
        migration_restore_ok=1
        warn "Failed to restore pristine snapshot after am migrate failure; attempting installer fallback in-place."
      fi
    fi

    if [ "$migration_restore_ok" -eq 1 ] && sqlite_timestamp_fallback_migration "$PYTHON_DB_MIGRATED_PATH"; then
      migration_fallback_ok=1
      migration_succeeded=1
      if installer_apply_schema_migration "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
        migration_schema_refresh_failed=0
      else
        migration_schema_refresh_failed=1
      fi
      migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
      verbose "migration:row_counts_after_fallback ${migration_after_counts}"
      if [ -n "${SQLITE_FALLBACK_BACKUP_PATH:-}" ]; then
        ok "Database backup created at ${SQLITE_FALLBACK_BACKUP_PATH}"
      fi
    fi

    if [ "$migration_fallback_ok" -eq 0 ]; then
      migration_recovery_needed=1
      warn "Database migration had issues. Retry with:"
      warn "  AM_INTERFACE_MODE=cli DATABASE_URL=sqlite:///$PYTHON_DB_MIGRATED_PATH am migrate --force"
      warn "Installer will continue with automatic repair/reconstruction."
    fi
  fi

  if [ "$migration_succeeded" -eq 1 ]; then
    if ! sqlite_pragma_reports_ok "$PYTHON_DB_MIGRATED_PATH" "integrity_check"; then
      migration_requires_fallback=1
      migration_integrity="${SQLITE_LAST_PRAGMA_FAILURE:-<empty>}"
      warn "am migrate produced integrity_check='${migration_integrity}'; forcing installer fallback."
    fi
    if ! migration_core_counts_preserved "$migration_before_counts" "$migration_after_counts"; then
      migration_requires_fallback=1
      warn "am migrate reduced core legacy row counts; forcing installer fallback."
    fi
  fi

  if [ "$migration_succeeded" -eq 1 ] && [ "$migration_requires_fallback" -eq 1 ]; then
    warn "Reverting to pristine snapshot and running installer fallback migration."
    if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
      if copy_sqlite_snapshot "$migration_pristine_backup" "$PYTHON_DB_MIGRATED_PATH"; then
        migration_restore_ok=1
        warn "Restored pristine migration snapshot before installer fallback."
      else
        migration_restore_ok=1
        warn "Failed to restore pristine snapshot prior to installer fallback migration; attempting installer fallback in-place."
      fi
    else
      migration_restore_ok=1
      warn "Pristine migration snapshot missing; running installer fallback migration in-place."
    fi

    if [ "$migration_restore_ok" -eq 1 ] && sqlite_timestamp_fallback_migration "$PYTHON_DB_MIGRATED_PATH"; then
      migration_fallback_ok=1
      migration_succeeded=1
      if installer_apply_schema_migration "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
        migration_schema_refresh_failed=0
      else
        migration_schema_refresh_failed=1
      fi
      migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
      verbose "migration:row_counts_after_fallback ${migration_after_counts}"
      if [ -n "${SQLITE_FALLBACK_BACKUP_PATH:-}" ]; then
        ok "Database backup created at ${SQLITE_FALLBACK_BACKUP_PATH}"
      fi
    else
      migration_succeeded=0
      migration_fallback_ok=0
      migration_recovery_needed=1
      warn "installer fallback migration could not fully verify the database; escalating to automatic repair/reconstruction."
    fi
  fi

  # Final post-migration invariants: even after fallback, the database must
  # be healthy and core legacy row counts must be preserved.
  if [ "$migration_succeeded" -eq 1 ] || [ "$migration_recovery_needed" -eq 1 ]; then
    migration_final_verification_failed=0
    if [ "$migration_succeeded" -ne 1 ]; then
      migration_final_verification_failed=1
      warn "Initial migration path did not finish cleanly; continuing automatic recovery."
    else
      if [ "$migration_schema_refresh_failed" -eq 1 ]; then
        migration_final_verification_failed=1
        warn "Final migration verification detected a schema refresh failure after database repair."
      fi
      if ! sqlite_post_migration_verify "$PYTHON_DB_MIGRATED_PATH" "$migration_before_counts" "$migration_after_counts"; then
        migration_final_verification_failed=1
        warn "Final migration verification failed: ${SQLITE_POST_MIGRATION_FAILURES}"
      elif ! installer_archive_parity_verify "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
        migration_final_verification_failed=1
      fi
    fi

    if [ "$migration_final_verification_failed" -eq 1 ]; then
      warn "Attempting automatic database self-heal."
      warn "Dual-track recovery path: restore pristine snapshot, normalize timestamps, stabilize SQLite, then reconstruct from the Git archive if needed."

      migration_restore_ok=1
      if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
        if copy_sqlite_snapshot "$migration_pristine_backup" "$PYTHON_DB_MIGRATED_PATH"; then
          warn "Restored pristine migration snapshot before automatic self-heal."
        else
          warn "Failed to restore pristine snapshot before automatic self-heal; continuing self-heal in-place."
        fi
      else
        warn "Pristine migration snapshot missing; continuing self-heal in-place."
      fi

      if [ "$migration_restore_ok" -eq 1 ]; then
        if sqlite_timestamp_fallback_migration "$PYTHON_DB_MIGRATED_PATH"; then
          migration_fallback_ok=1
          if installer_apply_schema_migration "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
            migration_schema_refresh_failed=0
          else
            migration_schema_refresh_failed=1
          fi
          if [ -n "${SQLITE_FALLBACK_BACKUP_PATH:-}" ]; then
            ok "Database backup created at ${SQLITE_FALLBACK_BACKUP_PATH}"
          fi
        else
          warn "Timestamp-only fallback could not fully normalize the migrated database."
        fi
      fi

      sqlite_lightweight_self_heal "$PYTHON_DB_MIGRATED_PATH" || warn "SQLite structural self-heal could not fully repair the migrated database."
      migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
      verbose "migration:row_counts_after_self_heal ${migration_after_counts}"

      if sqlite_post_migration_verify "$PYTHON_DB_MIGRATED_PATH" "$migration_before_counts" "$migration_after_counts"; then
        migration_final_verification_failed=0
        if [ "$migration_schema_refresh_failed" -eq 1 ]; then
          migration_final_verification_failed=1
          warn "Post-self-heal verification passed SQLite checks, but schema refresh still failed."
        fi
        if [ "$migration_final_verification_failed" -eq 0 ] && ! installer_archive_parity_verify "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
          migration_final_verification_failed=1
          warn "Archive parity still failed after self-heal; attempting archive reconstruction with salvage."
          if installer_reconstruct_database_from_archive "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
            if installer_apply_schema_migration "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
              migration_schema_refresh_failed=0
            else
              migration_schema_refresh_failed=1
            fi
            migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
            verbose "migration:row_counts_after_parity_reconstruct ${migration_after_counts}"
            if sqlite_post_migration_verify "$PYTHON_DB_MIGRATED_PATH" "$migration_before_counts" "$migration_after_counts" "recovery_relaxed"; then
              migration_final_verification_failed=0
              if [ "$migration_schema_refresh_failed" -eq 1 ]; then
                migration_final_verification_failed=1
                warn "Archive reconstruction after parity failure passed SQLite checks, but schema refresh still failed."
              fi
              if [ "$migration_final_verification_failed" -eq 0 ] && ! installer_archive_parity_verify "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
                migration_final_verification_failed=1
                warn "Archive reconstruction after parity failure completed, but archive parity still failed: ${INSTALLER_ARCHIVE_PARITY_FAILURE:-unknown failure}"
              fi
            else
              migration_final_verification_failed=1
              warn "Archive reconstruction after parity failure completed, but verification still failed: ${SQLITE_POST_MIGRATION_FAILURES}"
            fi
          fi
        fi
      else
        warn "Post-self-heal verification still failed: ${SQLITE_POST_MIGRATION_FAILURES}"

        migration_restore_ok=1
        if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
          if copy_sqlite_snapshot "$migration_pristine_backup" "$PYTHON_DB_MIGRATED_PATH"; then
            warn "Restored pristine migration snapshot before archive reconstruction."
          else
            warn "Failed to restore pristine snapshot before archive reconstruction; continuing from the current database state."
          fi
        fi

        if [ "$migration_restore_ok" -eq 1 ] && sqlite_timestamp_fallback_migration "$PYTHON_DB_MIGRATED_PATH"; then
          migration_fallback_ok=1
        fi

        if [ "$migration_restore_ok" -eq 1 ] && installer_reconstruct_database_from_archive "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
          if installer_apply_schema_migration "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
            migration_schema_refresh_failed=0
          else
            migration_schema_refresh_failed=1
          fi
          migration_after_counts=$(collect_migration_counts "$PYTHON_DB_MIGRATED_PATH")
          verbose "migration:row_counts_after_reconstruct ${migration_after_counts}"
          if sqlite_post_migration_verify "$PYTHON_DB_MIGRATED_PATH" "$migration_before_counts" "$migration_after_counts" "recovery_relaxed"; then
            migration_final_verification_failed=0
            if [ "$migration_schema_refresh_failed" -eq 1 ]; then
              migration_final_verification_failed=1
              warn "Archive reconstruction passed SQLite checks, but schema refresh still failed."
            fi
            if [ "$migration_final_verification_failed" -eq 0 ] && ! installer_archive_parity_verify "$PYTHON_DB_MIGRATED_PATH" "$RUST_STORAGE_ROOT"; then
              migration_final_verification_failed=1
            fi
          else
            warn "Archive reconstruction completed, but verification still failed: ${SQLITE_POST_MIGRATION_FAILURES}"
          fi
        fi
      fi
    fi

    if [ "$migration_final_verification_failed" -eq 0 ]; then
      migration_succeeded=1
      migration_recovery_needed=0
      ok "Database schema migrated"
    else
      migration_succeeded=0
    fi
  fi

  if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
    if [ "$migration_succeeded" -eq 1 ]; then
      rm -f "$migration_pristine_backup" "${migration_pristine_backup}-wal" "${migration_pristine_backup}-shm" 2>/dev/null || true
      verbose "migration:pristine_backup_removed path=${migration_pristine_backup}"
    else
      warn "Preserving pristine migration snapshot for manual recovery:"
      warn "  $migration_pristine_backup"
    fi
  fi

  if [ "$migration_succeeded" -ne 1 ]; then
    err "Database migration could not be completed safely."
    err "Aborting install to avoid running with a potentially inconsistent migrated database."
    err "Retry with --verbose after reviewing migration diagnostics above."
    if [ -n "$migration_pristine_backup" ] && [ -f "$migration_pristine_backup" ]; then
      err "Pristine backup preserved at: $migration_pristine_backup"
      err "Manual restore command: cp \"$migration_pristine_backup\" \"$PYTHON_DB_MIGRATED_PATH\""
    fi
    error_support_hint
    exit 1
  fi
fi

if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ]; then
  warn "Rust database migration was skipped because this macOS host rejected direct execution of the installed Rust binaries."
  warn "The existing Python data path remains active through the compatibility launcher."
fi

# Commit the user-facing takeover only after all required database checks.
# A refused migration above must not redirect clients to an unusable mailbox.
if [ "${MIGRATE_PYTHON:-0}" -eq 1 ]; then
  # PYTHON_DB_MIGRATED_PATH is set only when a database needs migration.
  if [ -n "$PYTHON_DB_MIGRATED_PATH" ]; then
    migrate_env_config
  fi
  if ! displace_python_alias; then
    err "Failed to fully displace legacy 'am' alias/function definitions."
    err "Please remove remaining alias/function manually, then rerun installer."
    err "You can still use the Rust binary directly at: $DEST/$BIN_CLI"
    error_support_hint
    exit 1
  fi
  if ! displace_python_binary; then
    err "Failed to displace legacy 'am' launcher in PATH."
    err "Please remove or rename the legacy launcher manually, then rerun installer."
    err "You can still use the Rust binary directly at: $DEST/$BIN_CLI"
    error_support_hint
    exit 1
  fi
  if [ -n "$PYTHON_DB_MIGRATED_PATH" ]; then
    mkdir -p "$(dirname "$PYTHON_MIGRATION_MARKER")" 2>/dev/null || true
    printf 'migrated_at=%s\nrust_db=%s\npython_db=%s\ninstaller_version=%s\n' \
      "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
      "${RUST_DB_PATH:-unknown}" \
      "${PYTHON_DB_PATH:-unknown}" \
      "${VERSION:-unknown}" \
      > "$PYTHON_MIGRATION_MARKER" 2>/dev/null || true
    verbose "python_migration_marker:written path=${PYTHON_MIGRATION_MARKER}"
    ok "Python→Rust migration marker saved (future installs will skip migration)"
  elif [ ! -f "$PYTHON_MIGRATION_MARKER" ]; then
    # GH#258: launcher-only migrations must not prompt on every later update.
    mkdir -p "$(dirname "$PYTHON_MIGRATION_MARKER")" 2>/dev/null || true
    printf 'migrated_at=%s\nnote=no Python DB found; alias/binary displacement only\ninstaller_version=%s\n' \
      "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
      "${VERSION:-unknown}" \
      > "$PYTHON_MIGRATION_MARKER" 2>/dev/null || true
    verbose "python_migration_marker:written path=${PYTHON_MIGRATION_MARKER} (no-db displacement-only)"
    ok "Migration marker saved (no Python database found; alias/binary displaced)"
  fi
fi

maybe_add_path
install_local_bin_links

# Native setup durably commits the shared credential before clients/services
# use it. Run only after the migrated mailbox has passed verification.
if [ "${AM_INSTALL_SKIP_MCP_SETUP:-0}" != "1" ] && [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 0 ]; then
  if ! configure_mcp_clients_for_install "$DEST/$BIN_SERVER" "$DEST/$BIN_CLI"; then
    err "MCP client configuration failed."
    error_support_hint
    exit 1
  fi
fi

if [ "${MIGRATE_PYTHON:-0}" -eq 1 ] && [ "$PYTHON_CURRENT_SHELL_TAKEOVER_POSSIBLE" -eq 1 ]; then
  if ! install_legacy_launcher_takeover_shims; then
    err "Failed to install the legacy current-shell handoff shim."
    err "Without this shim, an already-loaded legacy 'am' alias may continue to run Python in the current shell."
    error_support_hint
    exit 1
  fi
  if [ "$LEGACY_LAUNCHER_SHIM_COUNT" -gt 0 ]; then
    ok "Already-loaded legacy 'am' aliases that call run_server_with_token.sh now hand off to Rust automatically"
  fi
fi

if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 0 ]; then
  ensure_remote_http_client_readiness
else
  warn "Skipping Rust HTTP endpoint readiness checks because this macOS host is using the Python compatibility launcher."
fi

# T2.4: Post-install verification
verify_installation() {
  local issues=0
  verbose "verify_installation:start dest=${DEST} shell=${SHELL:-unknown}"

  if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ]; then
    ok "VERIFY: macOS Python compatibility mode is active"
    warn "VERIFY: Rust direct-exec probes were skipped because this Mac blocked the installed Rust binaries"
    local am_descriptor=""
    am_descriptor=$(interactive_shell_am_descriptor)
    if printf '%s\n' "$am_descriptor" | grep -qiE 'alias|function'; then
      ok "VERIFY: interactive shell resolves 'am' via shell compatibility glue"
    else
      warn "VERIFY: open a fresh shell so the compatibility 'am' function is loaded"
    fi
    return 0
  fi

  # Surface guard helpers: ensure CLI/server binaries were not swapped.
  local cli_help=""
  local server_help=""
  local cli_surface_ok=0
  local server_surface_ok=0

  # 1. Check binaries exist and are executable
  if [ ! -x "$DEST/$BIN_SERVER" ]; then
    warn "VERIFY: $DEST/$BIN_SERVER is missing or not executable"
    issues=$((issues + 1))
  fi
  if [ ! -x "$DEST/$BIN_CLI" ]; then
    warn "VERIFY: $DEST/$BIN_CLI is missing or not executable"
    issues=$((issues + 1))
  fi

  # 2. Re-check the exact requested release for both installed binaries.
  local expected_cli="am ${EXPECTED_RELEASE_VERSION}"
  local expected_server="mcp-agent-mail ${EXPECTED_RELEASE_VERSION}"
  if ! binary_version_matches_exact "$DEST/$BIN_CLI" "$expected_cli"; then
    warn "VERIFY: '$BIN_CLI --version' did not equal '$expected_cli'"
    warn "  Observed: ${CAPTURED_CMD_OUTPUT:-<no version output>}"
    issues=$((issues + 1))
  else
    ok "VERIFY: $expected_cli"
  fi
  if ! binary_version_matches_exact "$DEST/$BIN_SERVER" "$expected_server"; then
    warn "VERIFY: '$BIN_SERVER --version' did not equal '$expected_server'"
    warn "  Observed: ${CAPTURED_CMD_OUTPUT:-<no version output>}"
    issues=$((issues + 1))
  else
    ok "VERIFY: $expected_server"
  fi

  # 3. Check binary command surfaces (prevents swapped/mispackaged installs)
  cli_help=$("$DEST/$BIN_CLI" --help 7<&- 8<&- 2>&1 || true)
  if printf "%s\n" "$cli_help" | grep -qE '(^|[[:space:]])serve-http([[:space:]]|$)'; then
    cli_surface_ok=1
    ok "VERIFY: '$BIN_CLI' exposes CLI command surface"
  else
    warn "VERIFY: '$BIN_CLI --help' missing expected CLI command 'serve-http'"
    issues=$((issues + 1))
  fi

  server_help=$("$DEST/$BIN_SERVER" --help 7<&- 8<&- 2>&1 || true)
  if printf "%s\n" "$server_help" | grep -qE '^Usage: mcp-agent-mail ' && \
     printf "%s\n" "$server_help" | grep -qE '(^|[[:space:]])serve([[:space:]]|$)'; then
    server_surface_ok=1
    ok "VERIFY: '$BIN_SERVER' exposes server command surface"
  else
    warn "VERIFY: '$BIN_SERVER --help' missing expected server command surface"
    issues=$((issues + 1))
  fi
  verbose "verify_installation:surface_guard cli_ok=${cli_surface_ok} server_ok=${server_surface_ok}"

  # 4. Check that 'am' resolves to the Rust binary in an interactive shell.
  local am_descriptor=""
  am_descriptor=$(interactive_shell_am_descriptor)
  verbose "verify_installation:path_resolution_result descriptor=${am_descriptor:-NOT_FOUND} expected=${DEST}/${BIN_CLI}"

  if [ "$am_descriptor" = "NOT_FOUND" ] || [ -z "$am_descriptor" ]; then
    warn "VERIFY: 'am' not found in interactive shell PATH"
    warn "  You may need to restart your shell or run: export PATH=\"$DEST:\$PATH\""
    issues=$((issues + 1))
  elif printf '%s\n' "$am_descriptor" | grep -qiE 'alias|function'; then
    warn "VERIFY: interactive shell still resolves 'am' via:"
    warn "  $am_descriptor"
    warn "  Expected binary: $DEST/$BIN_CLI"
    warn "  Fix: restart your shell or run: unalias am"
    issues=$((issues + 1))
  elif ! printf '%s\n' "$am_descriptor" | grep -Fq "$DEST/$BIN_CLI"; then
    warn "VERIFY: interactive shell resolves 'am' to:"
    warn "  $am_descriptor"
    warn "  Expected binary: $DEST/$BIN_CLI"
    issues=$((issues + 1))
  else
    ok "VERIFY: interactive shell resolves 'am' to $DEST/$BIN_CLI"
  fi

  # 5. If Python was displaced, verify the alias is gone
  if [ "$PYTHON_DETECTED" -eq 1 ] && [ "${MIGRATE_PYTHON:-0}" -eq 1 ]; then
    if [ "$PYTHON_ALIAS_FOUND" -eq 1 ] && [ -n "$PYTHON_ALIAS_FILE" ]; then
      if grep -qE "^[[:space:]]*(alias am=|alias am |function am($|[[:space:](])|am[[:space:]]*\\(\\))" "$PYTHON_ALIAS_FILE" 2>/dev/null; then
        warn "VERIFY: Python 'am' alias/function still active in $PYTHON_ALIAS_FILE"
        issues=$((issues + 1))
      else
        ok "VERIFY: Python alias/function displaced in $PYTHON_ALIAS_FILE"
      fi
    fi
  fi

  # 6. If remote HTTP MCP clients were configured, verify the local endpoint is healthy.
  if has_remote_http_client_targets; then
    if probe_remote_http_endpoint; then
      ok "VERIFY: remote MCP endpoint ready at $(desired_mcp_http_url)"
    else
      warn "VERIFY: remote MCP endpoint is not healthy at $(desired_mcp_http_url)"
      [ -n "${REMOTE_HTTP_PROBE_DETAIL:-}" ] && warn "  Probe detail: ${REMOTE_HTTP_PROBE_DETAIL}"
      issues=$((issues + 1))
    fi
  fi

  # 7. Summary
  if [ "$issues" -gt 0 ]; then
    warn "Verification found $issues issue(s). See warnings above."
    return 1
  else
    ok "All verification checks passed"
  fi
  verbose "verify_installation:done issues=${issues}"
  return 0
}

if [ "$VERIFY" -eq 1 ]; then
  verify_installation
fi

# Persist a copy of this installer to disk so later `--uninstall` / re-run
# invocations work even when this run was piped from curl (no ./install.sh on
# disk). Best-effort: failure to persist must never fail the install.
SAVED_INSTALLER_PATH=""
persist_installer_copy() {
  local target_dir="${XDG_DATA_HOME:-$HOME/.local/share}/mcp-agent-mail"
  local target="$target_dir/install.sh"
  local staged_target="${target}.tmp.$$"
  local source_path="${BASH_SOURCE[0]:-}"
  local installer_payload=""
  mkdir -p "$target_dir" 2>/dev/null || return 0
  if [ -n "$source_path" ] && [ -f "$source_path" ] && [ "$source_path" != "$target" ]; then
    cp "$source_path" "$staged_target" 2>/dev/null || return 0
    chmod 0755 "$staged_target" 2>/dev/null || return 0
    mv -f "$staged_target" "$target" 2>/dev/null || return 0
  elif [ ! -f "$source_path" ]; then
    # Piped install (`curl | bash`): the running script has no on-disk source,
    # so fetch a copy from the canonical URL for later use. Buffer the response
    # before touching the target so a truncated network transfer cannot leave a
    # partial executable behind.
    [ "$OFFLINE" -eq 1 ] && return 0
    if ! installer_payload="$(curl -fsSL "$INSTALL_SCRIPT_URL" 2>/dev/null)"; then
      return 0
    fi
    case "$installer_payload" in
      '#!/usr/bin/env bash'*'# mcp-agent-mail installer'*) ;;
      *) return 0 ;;
    esac
    if ! printf '%s\n' "$installer_payload" | bash -n >/dev/null 2>&1; then
      return 0
    fi
    printf '%s\n' "$installer_payload" > "$staged_target" 2>/dev/null || return 0
    chmod 0755 "$staged_target" 2>/dev/null || return 0
    mv -f "$staged_target" "$target" 2>/dev/null || return 0
  fi
  [ -f "$target" ] || return 0
  chmod 0755 "$target" 2>/dev/null || true
  SAVED_INSTALLER_PATH="$target"
  verbose "persist_installer_copy:saved path=${target}"
}
persist_installer_copy || true

# Final summary
echo ""
if [ "$QUIET" -eq 0 ]; then
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    {
      gum style --foreground 42 --bold "mcp-agent-mail is installed!"
      echo ""
      gum style --foreground 245 "Binaries:"
      gum style --foreground 245 "  mcp-agent-mail  MCP server (stdio/HTTP)"
      gum style --foreground 245 "  am              CLI operator tool + TUI"
      echo ""
      gum style --foreground 245 "Quick start:"
      gum style --foreground 39  "  am                    # Start the server and TUI"
      gum style --foreground 39  "  am setup run          # Configure detected MCP clients"
      gum style --foreground 39  "  am serve-http         # HTTP transport"
      gum style --foreground 39  "  mcp-agent-mail        # stdio transport (MCP client integration)"
      gum style --foreground 39  "  am --help             # Full operator CLI"
    } | gum style --border normal --border-foreground 42 --padding "1 2"
  else
    draw_box "0;32" \
      "\033[1;32mmcp-agent-mail is installed!\033[0m" \
      "" \
      "Binaries:" \
      "  mcp-agent-mail  MCP server (stdio/HTTP)" \
      "  am              CLI operator tool + TUI" \
      "" \
      "Quick start:" \
      "  am                    # Start the server and TUI" \
      "  am setup run          # Configure detected MCP clients" \
      "  am serve-http         # HTTP transport" \
      "  mcp-agent-mail        # stdio transport (MCP client integration)" \
      "  am --help             # Full operator CLI"
  fi

  echo ""
  if [ "$HAS_GUM" -eq 1 ] && [ "$NO_GUM" -eq 0 ]; then
    gum style --foreground 245 --italic "Managed removal: ${SAVED_INSTALLER_PATH:-./install.sh} --uninstall --dest $DEST"
  else
    echo -e "\033[0;90mManaged removal: ${SAVED_INSTALLER_PATH:-./install.sh} --uninstall --dest $DEST\033[0m"
  fi
fi

if [ "$MAC_DIRECT_EXEC_COMPAT_MODE" -eq 1 ]; then
  echo ""
  warn "This macOS host is using the Python compatibility launcher for 'am'."
  warn "The installed Rust binaries remain on disk, but direct execution was blocked by the host."
  activate_mac_python_cli_compat_shell
fi

# Reaching the end means every required installation phase succeeded. Do not
# let an optional final compatibility action leak its status into the EXIT
# cleanup trap and turn a working install into a reported failure.
verbose "install:complete rc=0"
INSTALLER_EXIT_SUCCESS=1
exit 0
