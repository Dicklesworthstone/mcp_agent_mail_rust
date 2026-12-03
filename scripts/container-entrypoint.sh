#!/bin/sh
# Container entrypoint for the MCP Agent Mail images (Dockerfile, Dockerfile.release).
#
# The images default to HTTP_HOST=0.0.0.0 so a published port is reachable.
# Without authentication that would serve every route to anyone who can reach
# the port, so this wrapper refuses to start an HTTP server on a non-loopback
# address unless a bearer token, a bearer-token file or JWT auth is configured.
# Set AM_ALLOW_UNAUTHENTICATED_NETWORK=1 to run unauthenticated deliberately
# (for example behind an authenticating reverse proxy on a private network).
#
# Only the images apply this rule. A server started outside a container keeps
# its own startup policy. Commands that do not start the HTTP server (config,
# --help, --version) pass through unchanged.
#
# Dockerfile and Dockerfile.release each embed an identical copy of this file
# (the release build context holds only binaries, and the source build can
# target older revisions); tests/test_container_entrypoint.py keeps all three
# byte-identical.
set -eu
set -f

# Same spelling as the server's boolean parser: 1/true/t/yes/y, any case.
is_true() {
    case "$(printf '%s' "${1:-}" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')" in
        1 | true | t | yes | y) return 0 ;;
        *) return 1 ;;
    esac
}

# Mirrors the server: "localhost" or a loopback IP literal. Anything this does
# not recognise (including an empty host) counts as non-loopback and needs auth.
is_loopback_host() {
    # POSIX sh has no `local`; the _lh_ prefix keeps callers' variables intact.
    _lh_host=$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    case "$_lh_host" in
        localhost | ::1 | 0:0:0:0:0:0:0:1) return 0 ;;
        127.*) ;;
        *) return 1 ;;
    esac
    [ "$(printf '%s' "$_lh_host" | tr -cd '.' | wc -c | tr -d ' ')" -eq 3 ] || return 1
    _lh_count=0
    for _lh_octet in $(printf '%s' "$_lh_host" | tr '.' ' '); do
        _lh_count=$((_lh_count + 1))
        case "$_lh_octet" in
            '' | *[!0-9]*) return 1 ;;
            0) ;;
            0*) return 1 ;; # leading zeros are not a valid address
        esac
        [ "${#_lh_octet}" -le 3 ] && [ "$_lh_octet" -le 255 ] || return 1
    done
    [ "$_lh_count" -eq 4 ]
}

# True when FILE assigns KEY a non-empty value (KEY=value, optional export/quotes).
file_sets() {
    [ -n "$2" ] && [ -f "$2" ] && [ -r "$2" ] || return 1
    grep -Eq "^[[:space:]]*(export[[:space:]]+)?$1[[:space:]]*=[[:space:]]*[\"']?[^\"'[:space:]#]" "$2"
}

# True when FILE sets KEY to a true boolean.
file_true() {
    [ -n "$2" ] && [ -f "$2" ] && [ -r "$2" ] || return 1
    grep -Eiq "^[[:space:]]*(export[[:space:]]+)?$1[[:space:]]*=[[:space:]]*[\"']?(1|true|t|yes|y)[\"']?[[:space:]]*$" "$2"
}

# Print the value of the last KEY=value line in FILE, without quotes.
file_value() {
    [ -n "$2" ] && [ -f "$2" ] && [ -r "$2" ] || return 1
    _fv_line=$(grep -E "^[[:space:]]*(export[[:space:]]+)?$1[[:space:]]*=" "$2" | tail -n 1)
    printf '%s' "$_fv_line" | sed -e 's/^[^=]*=//' -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e "s/^[\"']//" -e "s/[\"']\$//"
}

# Which command runs? No command means `serve`, the server's default.
subcommand=""
for arg in "$@"; do
    case "$arg" in
        -h | --help | -V | --version) subcommand="--info"; break ;;
        -v | --verbose) continue ;;
        *) subcommand="$arg"; break ;;
    esac
done
starts_server=false
case "$subcommand" in
    "" | serve | serve-http) starts_server=true ;;
esac

case "${XDG_CONFIG_HOME:-}" in
    /*) user_env="$XDG_CONFIG_HOME/mcp-agent-mail/config.env" ;;
    *) user_env="${HOME:-/nonexistent}/.config/mcp-agent-mail/config.env" ;;
esac

# The bind host follows the server's precedence: process environment, then the
# user config file, then ./.env, then the server default; --host overrides all.
if [ -n "${HTTP_HOST+set}" ]; then
    host="$HTTP_HOST"
elif file_sets HTTP_HOST "$user_env"; then
    host=$(file_value HTTP_HOST "$user_env")
elif file_sets HTTP_HOST ./.env; then
    host=$(file_value HTTP_HOST ./.env)
else
    host=127.0.0.1
fi
env_file=""
no_auth=false
expect=""
for arg in "$@"; do
    case "$expect" in
        host) host="$arg"; expect=""; continue ;;
        env_file) env_file="$arg"; expect=""; continue ;;
    esac
    case "$arg" in
        -h | --help) starts_server=false ;;
        --host) expect=host ;;
        --host=*) host="${arg#--host=}" ;;
        --env-file) expect=env_file ;;
        --env-file=*) env_file="${arg#--env-file=}" ;;
        --no-auth) no_auth=true ;;
    esac
done

if [ "$starts_server" = true ]; then
    # Precedence follows the server: a variable present in the process
    # environment decides (even when empty); otherwise the user config file,
    # then ./.env, then `serve --env-file` (bearer token only).
    auth=false
    if [ "$no_auth" = false ]; then
        if [ -n "${HTTP_BEARER_TOKEN_FILE+set}" ]; then
            [ -n "$HTTP_BEARER_TOKEN_FILE" ] && auth=true
        elif file_sets HTTP_BEARER_TOKEN_FILE "$user_env"; then
            auth=true
        fi
        if [ "$auth" = false ]; then
            if [ -n "${HTTP_BEARER_TOKEN+set}" ]; then
                [ -n "$HTTP_BEARER_TOKEN" ] && auth=true
            elif file_sets HTTP_BEARER_TOKEN "$user_env" || file_sets HTTP_BEARER_TOKEN ./.env; then
                auth=true
            elif file_sets HTTP_BEARER_TOKEN "$env_file"; then
                auth=true
            fi
        fi
        if [ "$auth" = false ]; then
            if [ -n "${HTTP_JWT_ENABLED+set}" ]; then
                is_true "$HTTP_JWT_ENABLED" && auth=true
            elif file_true HTTP_JWT_ENABLED "$user_env" || file_true HTTP_JWT_ENABLED ./.env; then
                auth=true
            fi
        fi
    fi

    if [ "$auth" = false ] && ! is_loopback_host "$host"; then
        if is_true "${AM_ALLOW_UNAUTHENTICATED_NETWORK:-}"; then
            echo "mcp-agent-mail: AM_ALLOW_UNAUTHENTICATED_NETWORK is set; serving on '${host}' without authentication." >&2
        else
            echo "mcp-agent-mail: refusing to start: no authentication is configured for a server listening on '${host}'; set HTTP_BEARER_TOKEN or HTTP_BEARER_TOKEN_FILE (or enable JWT), bind HTTP_HOST=127.0.0.1, or set AM_ALLOW_UNAUTHENTICATED_NETWORK=1 to run without authentication." >&2
            exit 78
        fi
    fi
fi

exec mcp-agent-mail "$@"
