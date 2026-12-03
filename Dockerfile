# syntax=docker/dockerfile:1.7
#
# Multi-stage Dockerfile for MCP Agent Mail (Rust).
#
# Cargo.lock and immutable Git revisions select the dependency sources.
# No sibling checkout is required by the current workspace.
#
# Build arguments
# ---------------
#   AM_REF       Full lowercase commit SHA of mcp_agent_mail_rust to build.
#                Resolve branches and tags before starting the build.
#
# See the README for the local source build and image tag commands.
#
# Runtime
# -------
# The image ships two binaries that share a /data volume:
#   * mcp-agent-mail (the server, run by the ENTRYPOINT wrapper)
#   * am             (the operator CLI)
#
# The image listens on all interfaces and refuses to start without
# authentication: pass HTTP_BEARER_TOKEN (or HTTP_BEARER_TOKEN_FILE / JWT
# settings), or set AM_ALLOW_UNAUTHENTICATED_NETWORK=1 to opt out.
#
# Default CMD is `serve --no-tui` — containers are headless. To get an
# interactive operator console, override CMD with `am tui` and run with
# `-it -e TUI_ENABLED=true`.

# ─── Build toolchain and pinned source ───────────────────────────────────────
FROM debian:bookworm-slim AS build-base

# rustup is installed instead of FROM rust:<version>-slim because this
# workspace pins a specific nightly via rust-toolchain.toml; rustup will
# auto-install the pinned channel on first cargo invocation. This keeps the
# Dockerfile in lock-step with rust-toolchain.toml without manual edits.
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        pkg-config \
        libsqlite3-dev \
        build-essential \
        cmake \
        clang \
        libssl-dev \
    && rm -rf /var/lib/apt/lists/*

RUN curl --proto '=https' --tlsv1.2 -sSf \
    --user-agent 'OpenAI File Downloader, XaiImageApiFetch/1.0' https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain none --no-modify-path \
    && chmod -R a+rwX "$RUSTUP_HOME" "$CARGO_HOME"

FROM build-base AS source
WORKDIR /build/mcp_agent_mail_rust
ARG AM_REF

# Fetch by commit and confirm the actual detached checkout before using it.
RUN set -eu; \
    revision="${AM_REF:-}"; \
    if [ "${#revision}" -ne 40 ] || ! printf '%s' "$revision" | grep -Eq '^[0-9a-f]{40}$'; then \
      echo "AM_REF must be a full lowercase commit SHA" >&2; \
      exit 1; \
    fi; \
    git init -q; \
    git remote add origin https://github.com/Dicklesworthstone/mcp_agent_mail_rust.git; \
    git fetch --depth 1 origin "${AM_REF}"; \
    git checkout -q --detach FETCH_HEAD; \
    if [ "$(git rev-parse HEAD)" != "${AM_REF}" ]; then \
      echo "Fetched source does not match AM_REF" >&2; \
      exit 1; \
    fi

# GH#256 drift guard: reject missing out-of-tree paths before Cargo starts.
# Otherwise the failure mode is cargo dying deep into the build
# with "failed to load source for dependency <x>: No such file or directory
# (os error 2)", which is what kept the published image at v0.3.13 across five
# tagged releases. Fail here instead, naming the missing sibling and the line
# that wants it. Dependencies must resolve within this checkout or through Cargo.
#
# Matches `path = "../..."` anywhere in the manifest (both
# [workspace.dependencies] and [patch.crates-io] use the same spelling), then
# resolves it against this WORKDIR exactly as cargo would.
RUN set -eu; \
    missing="$( \
      grep -oE 'path *= *"\.\./[^"]*"' Cargo.toml \
        | sed -E 's/.*"(.*)"/\1/' \
        | sort -u \
        | while IFS= read -r rel; do \
            if [ -d "$rel" ]; then \
              echo "+ sibling path dep present: $rel" >&2; \
            else \
              echo "$rel"; \
            fi; \
          done \
    )"; \
    if [ -n "$missing" ]; then \
      echo "" >&2; \
      echo "Cargo.toml declares out-of-tree path dependencies this image does not clone:" >&2; \
      printf '%s\n' "$missing" | sed 's/^/  - /' >&2; \
      echo "" >&2; \
      echo "Use a registry dependency or an immutable Cargo Git revision. See GH#256." >&2; \
      exit 1; \
    fi; \
    echo "+ every out-of-tree path dependency is present"

FROM source AS builder
ARG CARGO_BUILD_JOBS
ARG TARGETARCH
# Use the same Git client for locked Git dependencies as the source checkout.
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

# Pre-install the pinned nightly toolchain so the build step's diagnostics
# don't interleave a toolchain download with cargo output. `rustup show` is
# the documented incantation that triggers rust-toolchain.toml resolution.
RUN rustup show active-toolchain || rustup show

# Mirrors the release flags in dist.yml exactly:
#   --no-default-features --features portable excludes the hybrid/fastembed
#   ONNX runtime (its AVX2-only static libs SIGILL on older x86 CPUs).
#   Portable retains s3fifo + tantivy-engine.
# Keep the mutable target cache scoped to the verified commit and architecture.
# Cached source layers can be older than artifacts from a different checkout.
#
# strip is applied here (in addition to the workspace `strip = "symbols"`
# release profile) for belt-and-braces — keeps the runtime image small even
# if the profile is ever relaxed.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=am-target-${TARGETARCH}-${AM_REF},target=/build/mcp_agent_mail_rust/target,sharing=locked \
    cargo build --release --locked \
        -p mcp-agent-mail -p mcp-agent-mail-cli \
        --no-default-features --features portable \
    && mkdir -p /out \
    && cp target/release/mcp-agent-mail /out/mcp-agent-mail \
    && cp target/release/am             /out/am \
    && printf 'revision=%s\n' "$(git rev-parse HEAD)" > /out/source-provenance \
    && sha256sum Cargo.lock rust-toolchain.toml >> /out/source-provenance \
    && strip /out/mcp-agent-mail /out/am

# Surface verification: refuse to ship if the two binaries got swapped or
# either is missing its expected CLI surface. Same checks as dist.yml.
RUN /out/mcp-agent-mail --help > /tmp/server.help \
    && /out/am --help          > /tmp/cli.help \
    && grep -qE '^Usage: mcp-agent-mail ' /tmp/server.help \
    && grep -qE '(^|[[:space:]])serve([[:space:]]|$)' /tmp/server.help \
    && grep -qE '(^|[[:space:]])serve-http([[:space:]]|$)' /tmp/cli.help

# ─── Stage 2: runtime ────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS runtime

ENV DEBIAN_FRONTEND=noninteractive

# Runtime needs:
#   * ca-certificates — outbound HTTPS (e.g. share-link uploads)
#   * curl            — HEALTHCHECK
#   * git             — `am` shells out for repo introspection
#   * libsqlite3-0    — frankensqlite ships its own engine but SQLite system
#                       libs are needed for some integration paths
#   * tini            — PID 1 reaper so signal handling and zombie reaping
#                       work correctly when running under Docker/Kubernetes
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        libsqlite3-0 \
        tini \
    && rm -rf /var/lib/apt/lists/* \
    && adduser --system --group --home /home/appuser --uid 10001 appuser \
    && mkdir -p /data/mailbox \
    && chown -R appuser:appuser /data /home/appuser \
    # Bind-mounted /data volumes inherit the host's uid/gid, which is rarely
    # 10001:10001 — without `safe.directory` git refuses to run with "dubious
    # ownership" the first time `am` touches a project's git repo. Configure
    # both system-wide and per-user so it works regardless of who runs git.
    && git config --system --add safe.directory '*' \
    && install -d -o appuser -g appuser /home/appuser/.config/git \
    && printf '[safe]\n\tdirectory = *\n' \
        > /home/appuser/.config/git/config \
    && chown appuser:appuser /home/appuser/.config/git/config

COPY --from=builder /out/mcp-agent-mail /usr/local/bin/mcp-agent-mail
COPY --from=builder /out/am             /usr/local/bin/am
COPY --from=builder /out/source-provenance /usr/share/mcp-agent-mail/source-provenance

# Fail-closed entrypoint: refuses to start the HTTP server on a non-loopback
# address unless HTTP_BEARER_TOKEN, HTTP_BEARER_TOKEN_FILE or JWT auth is
# configured (opt out with AM_ALLOW_UNAUTHENTICATED_NETWORK=1). Byte-identical to
# scripts/container-entrypoint.sh and Dockerfile.release's copy; embedded so the
# image does not depend on the build context or on the revision being built.
COPY --chmod=0755 <<'AM_ENTRYPOINT' /usr/local/bin/mcp-agent-mail-container-entrypoint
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
AM_ENTRYPOINT

# Environment defaults
#   HTTP_HOST=0.0.0.0  — bind all interfaces (the in-container default of
#                        127.0.0.1 is unreachable from outside). Because of
#                        this, the entrypoint requires authentication (above).
#   HTTP_PORT=8765     — matches dist.yml + Python image conventions.
#   HTTP_PATH=/mcp/    — server default; surfaced here for visibility.
#   STORAGE_ROOT=/data/mailbox — single mounted volume keeps DB + archives
#                                co-located for backups.
#   TUI_ENABLED=false  — containers are headless. Override + run with -it
#                        to use the operator console.
#   AM_INTERFACE_MODE=mcp — explicit default (matches code default).
ENV HTTP_HOST=0.0.0.0 \
    HTTP_PORT=8765 \
    HTTP_PATH=/mcp/ \
    STORAGE_ROOT=/data/mailbox \
    TUI_ENABLED=false \
    AM_INTERFACE_MODE=mcp \
    RUST_LOG=info

EXPOSE 8765
VOLUME ["/data"]

USER appuser
WORKDIR /home/appuser

# Liveness probe hits the unauthenticated health endpoint. The 20s start
# period + 5 retries (matching the Python sibling image's HEALTHCHECK) keeps
# Docker from flapping the container during the initial DB migration on first
# boot, especially on slow ARM hosts or under QEMU emulation where the Rust
# binary's startup can take noticeably longer than on amd64.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:${HTTP_PORT}/health/liveness" || exit 1

# tini handles signal forwarding + zombie reaping. The server itself ignores
# SIGPIPE by default, but tini ensures SIGTERM from `docker stop` reaches it
# promptly without the 10s grace timeout. The entrypoint script checks the
# authentication requirement and then execs mcp-agent-mail with the same args.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/mcp-agent-mail-container-entrypoint"]
CMD ["serve", "--no-tui"]

# OCI labels — discoverable via `docker inspect` and shown on the GHCR page.
ARG AM_REF
LABEL org.opencontainers.image.title="MCP Agent Mail (Rust)" \
      org.opencontainers.image.description="Multi-agent coordination via MCP — Rust rewrite. Ships mcp-agent-mail (server) and am (operator CLI)." \
      org.opencontainers.image.source="https://github.com/Dicklesworthstone/mcp_agent_mail_rust" \
      org.opencontainers.image.revision="${AM_REF}" \
      org.opencontainers.image.licenses="LicenseRef-MIT-Rider" \
      org.opencontainers.image.vendor="Jeff Emanuel"
