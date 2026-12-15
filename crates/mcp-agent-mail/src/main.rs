//! MCP Agent Mail - multi-agent coordination via MCP
//!
//! This is the main entry point for the MCP Agent Mail server.

#![forbid(unsafe_code)]

// GH#161: use mimalloc as the global allocator so the long-running serve-http
// daemon does not retain multiple GB of glibc per-thread arena memory under
// sustained multi-agent load (each of ~39 runtime threads otherwise pins a
// ~64 MiB secondary arena that glibc never returns to the OS, tripping
// `memory_pressure=Critical` → `health_check` RED on a healthy mailbox).
// Declaring the static needs no `unsafe`, so it stays `#![forbid(unsafe_code)]`.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::Path;

use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_core::config::{ConfigSource, InterfaceMode, env_value};
use mcp_agent_mail_server::startup_checks::{self, PortStatus};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::Directive;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, fmt};

/// Runtime interface mode selector for the `mcp-agent-mail` binary.
///
/// Default is MCP. `AM_INTERFACE_MODE=cli` opts into routing the process to the CLI surface
/// (equivalent to the `am` binary). This is defined by ADR-002.
fn parse_am_interface_mode(raw: Option<&str>) -> Result<InterfaceMode, String> {
    let Some(raw) = raw else {
        return Ok(InterfaceMode::Mcp);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(InterfaceMode::Mcp);
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "mcp" => Ok(InterfaceMode::Mcp),
        "cli" => Ok(InterfaceMode::Cli),
        other => Err(format!(
            "Invalid AM_INTERFACE_MODE={other:?} (expected \"mcp\" or \"cli\")"
        )),
    }
}

fn invocation_file_name(arg0: Option<&str>) -> Option<String> {
    let arg0 = arg0?;
    let normalized = arg0.replace('\\', "/");
    Path::new(&normalized)
        .file_name()
        .and_then(|name| name.to_str())
        .map(std::string::ToString::to_string)
}

fn invocation_is_am(arg0: Option<&str>) -> bool {
    invocation_file_name(arg0).is_some_and(|name| {
        let lowered = name.to_ascii_lowercase();
        lowered == "am" || lowered == "am.exe"
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EarlyDispatch {
    Mcp,
    Cli {
        invocation_name: &'static str,
        deny_command: Option<String>,
    },
}

fn resolve_early_dispatch(
    arg0: Option<&str>,
    raw_mode: Option<&str>,
    first_command: Option<&str>,
) -> Result<EarlyDispatch, String> {
    if invocation_is_am(arg0) {
        return Ok(EarlyDispatch::Cli {
            invocation_name: "am",
            deny_command: None,
        });
    }

    let mode = parse_am_interface_mode(raw_mode)?;
    if mode.is_cli() {
        return Ok(EarlyDispatch::Cli {
            invocation_name: "mcp-agent-mail",
            deny_command: first_command
                .filter(|command| *command == "serve")
                .map(std::string::ToString::to_string),
        });
    }

    Ok(EarlyDispatch::Mcp)
}

/// Agent Mail's own crates log at `log_level` (the canonical `LOG_LEVEL` from
/// `Config`, br-kp1in.20); dependencies stay at `warn` unless it is stricter.
fn default_mcp_log_filter(log_level: &str) -> String {
    if mcp_agent_mail_core::config::log_level_silences_dependency_warnings(log_level) {
        return log_level.to_string();
    }
    format!(
        "warn,\
         mcp_agent_mail={log_level},\
         mcp_agent_mail_server={log_level},\
         mcp_agent_mail_core={log_level},\
         mcp_agent_mail_db={log_level},\
         mcp_agent_mail_storage={log_level},\
         mcp_agent_mail_tools={log_level},\
         fsqlite_core::connection=warn,\
         fsqlite_mvcc::observability=warn,\
         fsqlite_mvcc::gc=warn,\
         fsqlite_mvcc::rebase=warn,\
         mvcc=warn,\
         checkpoint=warn,\
         fsqlite.storage_wiring=warn,\
         fsqlite_wal::checkpoint_executor=warn,\
         fsqlite_vdbe::jit=warn,\
         fsqlite_vdbe::engine=warn"
    )
}

const fn noisy_dependency_log_clamp_directives() -> [&'static str; 13] {
    [
        "fsqlite=warn",
        "fsqlite_core=warn",
        "fsqlite_mvcc=warn",
        "fsqlite_wal=warn",
        "fsqlite_vdbe=warn",
        "mvcc=warn",
        "checkpoint=warn",
        "fsqlite.storage_wiring=warn",
        "fsqlite_wal::checkpoint_executor=warn",
        "fsqlite_vdbe::jit=warn",
        "fsqlite_vdbe::engine=warn",
        "jit_compile=error",
        "execute_statement_dispatch=error",
    ]
}

fn allow_noisy_dependency_logs() -> bool {
    env::var("AM_ALLOW_NOISY_DEP_LOGS").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `RUST_LOG`, when set, replaces the `LOG_LEVEL`-derived default.
fn build_mcp_log_filter(suppress_runtime_logs_for_tui: bool, log_level: &str) -> EnvFilter {
    let from_rust_log = env::var_os("RUST_LOG").is_some();
    let mut filter = if suppress_runtime_logs_for_tui {
        EnvFilter::new("off")
    } else {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(default_mcp_log_filter(log_level)))
    };
    if suppress_runtime_logs_for_tui {
        return filter;
    }
    // The warn-level clamps would loosen a stricter LOG_LEVEL for dependencies.
    if allow_noisy_dependency_logs()
        || (!from_rust_log
            && mcp_agent_mail_core::config::log_level_silences_dependency_warnings(log_level))
    {
        return filter;
    }
    for raw in noisy_dependency_log_clamp_directives() {
        if let Ok(directive) = raw.parse::<Directive>() {
            filter = filter.add_directive(directive);
        }
    }
    filter
}

const GIT_LOCKED_TRACE_TARGET: &str = "mcp_agent_mail::git_locked";
const GUARD_SEGFAULT_TRACE_TARGET: &str = "mcp_agent_mail::guard::segfault_retry";

#[derive(Debug, Eq, PartialEq)]
struct GitSegfaultRetryTraceEvent {
    name: &'static str,
    repo_slug: String,
    attempt_n: u32,
    signal: Option<i32>,
    exhausted: bool,
}

impl GitSegfaultRetryTraceEvent {
    fn from_event(event: &Event<'_>) -> Option<Self> {
        let target = event.metadata().target();
        if target != GIT_LOCKED_TRACE_TARGET && target != GUARD_SEGFAULT_TRACE_TARGET {
            return None;
        }

        let mut fields = GitSegfaultRetryTraceFields::default();
        event.record(&mut fields);
        git_segfault_retry_trace_event_from_fields(target, &fields)
    }
}

#[derive(Default)]
struct GitSegfaultRetryTraceFields {
    message: Option<String>,
    repo: Option<String>,
    attempt: Option<u64>,
    signal: Option<i64>,
}

impl GitSegfaultRetryTraceFields {
    fn record_string(&mut self, field: &Field, value: &str) {
        let normalized = normalize_trace_field(value);
        match field.name() {
            "message" => self.message = Some(normalized),
            "repo" => self.repo = Some(normalized),
            _ => {}
        }
    }

    fn record_int(&mut self, field: &Field, value: i64) {
        match field.name() {
            "attempt" => {
                self.attempt = u64::try_from(value).ok();
            }
            "signal" => self.signal = Some(value),
            _ => {}
        }
    }
}

impl Visit for GitSegfaultRetryTraceFields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        match field.name() {
            "message" | "repo" => self.record_string(field, &value),
            "attempt" | "signal" => {
                if let Ok(value) = normalize_trace_field(&value).parse::<i64>() {
                    self.record_int(field, value);
                }
            }
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_string(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_int(field, value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "attempt" {
            self.attempt = Some(value);
        }
    }
}

struct GitSegfaultRetryTuiLayer;

impl<S> Layer<S> for GitSegfaultRetryTuiLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if let Some(event) = GitSegfaultRetryTraceEvent::from_event(event) {
            mcp_agent_mail_server::emit_git_segfault_retry_trace_event(
                event.name,
                event.repo_slug,
                event.attempt_n,
                event.signal,
                event.exhausted,
            );
        }
    }
}

/// The fmt layer under `filter`, plus the counting layers, each filtered to the
/// targets it reads. An unfiltered layer would make `tracing::enabled!` true for
/// every callsite and switch off the storage engine's fused DML lane (br-49zjq).
fn mcp_log_subscriber(filter: EnvFilter) -> impl Subscriber + Send + Sync + 'static {
    let fmt_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_filter(tracing_subscriber::filter::FilterExt::and(
            filter,
            mcp_agent_mail_cli::DependencyWarnRateLimit::default(),
        ));
    let git_segfault_layer =
        GitSegfaultRetryTuiLayer.with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
            matches!(
                metadata.target(),
                GIT_LOCKED_TRACE_TARGET | GUARD_SEGFAULT_TRACE_TARGET
            )
        }));
    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(git_segfault_layer)
        .with(mcp_agent_mail_cli::drop_close_counter_layer())
}

fn git_segfault_retry_trace_event_from_fields(
    target: &str,
    fields: &GitSegfaultRetryTraceFields,
) -> Option<GitSegfaultRetryTraceEvent> {
    let message = fields.message.as_deref()?;
    let exhausted = match (target, message) {
        (GIT_LOCKED_TRACE_TARGET, "git_segfault_retry_attempt")
        | (GUARD_SEGFAULT_TRACE_TARGET, "guard_git_segfault_retry") => false,
        (GIT_LOCKED_TRACE_TARGET, "git_segfault_retry_exhausted")
        | (GUARD_SEGFAULT_TRACE_TARGET, "guard_git_segfault_retry_exhausted") => true,
        _ => return None,
    };
    let name = if exhausted {
        "git_segfault_retry_exhausted"
    } else {
        "git_segfault_retry_attempt"
    };
    let repo_slug = fields
        .repo
        .as_deref()
        .map_or_else(|| "pre-commit-guard".to_string(), git_repo_slug);
    let attempt_n = fields
        .attempt
        .and_then(|attempt| u32::try_from(attempt).ok())
        .map_or(0, |attempt| attempt.saturating_add(1));
    let signal = fields.signal.and_then(|signal| i32::try_from(signal).ok());

    Some(GitSegfaultRetryTraceEvent {
        name,
        repo_slug,
        attempt_n,
        signal,
        exhausted,
    })
}

fn normalize_trace_field(value: &str) -> String {
    let trimmed = value.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(trimmed)
        .to_string()
}

fn git_repo_slug(repo: &str) -> String {
    let mut slug = String::with_capacity(repo.len());
    let mut previous_dash = true;

    for ch in repo.chars() {
        let next = if ch.is_ascii_alphanumeric() {
            ch.to_ascii_lowercase()
        } else if matches!(ch, '_' | '.') {
            ch
        } else {
            '-'
        };
        if next == '-' {
            if !previous_dash {
                slug.push(next);
                previous_dash = true;
            }
        } else {
            slug.push(next);
            previous_dash = false;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "unknown-repo".to_string()
    } else {
        slug
    }
}

#[derive(Parser)]
#[command(name = "mcp-agent-mail")]
#[command(
    version,
    about = "MCP Agent Mail server (HTTP/MCP runtime + TUI)",
    after_help = "Operator CLI commands live in `am`:\n  am --help\n\nOr enable the CLI surface on this same binary:\n  AM_INTERFACE_MODE=cli mcp-agent-mail --help"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the MCP server (default)
    Serve {
        /// Host to bind to
        #[arg(long)]
        host: Option<String>,

        /// Port to bind to
        #[arg(long)]
        port: Option<u16>,

        /// Explicit MCP base path (`mcp`, `api`, `/custom/`).
        ///
        /// Takes precedence over `--transport` and `HTTP_PATH`.
        #[arg(long)]
        path: Option<String>,

        /// Transport preset for base-path selection.
        ///
        /// `auto` uses `HTTP_PATH` when present, otherwise defaults to `/mcp/`.
        #[arg(long, value_enum, default_value_t = ServeTransport::Auto)]
        transport: ServeTransport,

        /// Disable the interactive TUI (headless/CI mode).
        #[arg(long)]
        no_tui: bool,

        /// Additional `Host:` header value to accept (repeatable). The listener
        /// always accepts the bind host, its loopback variant, and `localhost`;
        /// use this to reach the server via a hostname or reverse proxy without
        /// an HTTP 421. Merged with the `HTTP_ALLOWED_HOSTS` env var. See #146.
        #[arg(long = "allowed-host", value_name = "HOST")]
        allowed_host: Vec<String>,

        /// Read `HTTP_BEARER_TOKEN` fallback from this env file for `serve`.
        ///
        /// Process env and regular config loading still take precedence.
        #[arg(long)]
        env_file: Option<String>,

        /// Reuse a compatible already-running Agent Mail server on the same host/port.
        #[arg(long, action = ArgAction::SetTrue, conflicts_with = "no_reuse_running")]
        reuse_running: bool,

        /// Disable reuse checks and always attempt a fresh server start.
        #[arg(long, action = ArgAction::SetTrue, conflicts_with = "reuse_running")]
        no_reuse_running: bool,
    },

    /// Show configuration
    Config,

    /// Catch-all for unknown subcommands (denial gate per ADR-001)
    #[command(external_subcommand)]
    External(Vec<String>),
}

/// Commands accepted by the MCP server binary (per SPEC-meta-command-allowlist.md).
/// `--version` and `--help` are handled by clap before dispatch.
#[cfg(test)]
const MCP_ALLOWED_COMMANDS: &[&str] = &["serve", "config"];

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ServeTransport {
    Auto,
    Mcp,
    Api,
}

impl ServeTransport {
    const fn explicit_path(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Mcp => Some("/mcp/"),
            Self::Api => Some("/api/"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HttpPathSource {
    CliPath,
    CliTransport,
    EnvHttpPath,
    ServeDefault,
}

impl HttpPathSource {
    #[cfg(test)]
    const fn as_str(self) -> &'static str {
        match self {
            Self::CliPath => "--path",
            Self::CliTransport => "--transport",
            Self::EnvHttpPath => "HTTP_PATH",
            Self::ServeDefault => "serve-default",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedServeHttpPath {
    path: String,
    source: HttpPathSource,
}

fn normalize_http_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "mcp" | "/mcp" | "/mcp/" => return "/mcp/".to_string(),
        "api" | "/api" | "/api/" => return "/api/".to_string(),
        _ => {}
    }

    if trimmed.is_empty() {
        return "/".to_string();
    }

    let mut with_leading = trimmed.to_string();
    if !with_leading.starts_with('/') {
        with_leading.insert(0, '/');
    }

    let without_trailing = with_leading.trim_end_matches('/');
    if without_trailing.is_empty() {
        "/".to_string()
    } else {
        format!("{without_trailing}/")
    }
}

fn resolve_serve_http_path(
    cli_path: Option<&str>,
    transport: ServeTransport,
    env_http_path: Option<String>,
) -> ResolvedServeHttpPath {
    if let Some(path) = cli_path {
        return ResolvedServeHttpPath {
            path: normalize_http_path(path),
            source: HttpPathSource::CliPath,
        };
    }

    if let Some(path) = transport.explicit_path() {
        return ResolvedServeHttpPath {
            path: normalize_http_path(path),
            source: HttpPathSource::CliTransport,
        };
    }

    if let Some(path) = env_http_path.filter(|v| !v.trim().is_empty()) {
        return ResolvedServeHttpPath {
            path: normalize_http_path(&path),
            source: HttpPathSource::EnvHttpPath,
        };
    }

    ResolvedServeHttpPath {
        path: "/mcp/".to_string(),
        source: HttpPathSource::ServeDefault,
    }
}

fn parse_reuse_running_env(raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return true;
    };
    let normalized = raw.trim().to_ascii_lowercase();
    !matches!(normalized.as_str(), "0" | "false" | "no" | "off")
}

fn unquote_env_value(raw: &str) -> &str {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn load_env_file_value(path: &Path, key: &str) -> std::io::Result<Option<String>> {
    let contents = fs::read_to_string(path)?;
    let mut matched: Option<Option<String>> = None;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let normalized = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((lhs, rhs)) = normalized.split_once('=') else {
            continue;
        };
        if lhs.trim() != key {
            continue;
        }
        let value = unquote_env_value(rhs.trim()).trim().to_string();
        if value.is_empty() {
            matched = Some(None);
            continue;
        }
        matched = Some(Some(value));
    }
    Ok(matched.flatten())
}

fn resolve_http_bearer_token_for_serve(
    current_token: Option<&str>,
    env_file: Option<&str>,
) -> Result<Option<String>, String> {
    if current_token.is_some_and(|token| !token.trim().is_empty()) {
        return Ok(None);
    }
    let Some(path) = env_file else {
        return Ok(None);
    };
    load_env_file_value(Path::new(path), "HTTP_BEARER_TOKEN").map_err(|err| {
        format!(
            "Failed to read --env-file {}: {err}",
            Path::new(path).display()
        )
    })
}

fn resolve_reuse_running_setting(
    reuse_running_flag: bool,
    no_reuse_running_flag: bool,
    env_override: Option<&str>,
) -> bool {
    if reuse_running_flag {
        return true;
    }
    if no_reuse_running_flag {
        return false;
    }
    parse_reuse_running_env(env_override)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ReusePreflightDecision {
    Proceed,
    ReusedExistingServer,
    AgentMailServerRunning,
    PortOccupiedByOtherProcess { description: String },
}

fn decide_reuse_preflight(
    reuse_running_enabled: bool,
    port_status: PortStatus,
) -> ReusePreflightDecision {
    if !reuse_running_enabled {
        return match port_status {
            PortStatus::AgentMailServer => ReusePreflightDecision::AgentMailServerRunning,
            PortStatus::OtherProcess { description } => {
                ReusePreflightDecision::PortOccupiedByOtherProcess { description }
            }
            PortStatus::Free | PortStatus::Error { .. } => ReusePreflightDecision::Proceed,
        };
    }

    match port_status {
        PortStatus::AgentMailServer => ReusePreflightDecision::ReusedExistingServer,
        PortStatus::OtherProcess { description } => {
            ReusePreflightDecision::PortOccupiedByOtherProcess { description }
        }
        PortStatus::Free | PortStatus::Error { .. } => ReusePreflightDecision::Proceed,
    }
}

fn validate_then_decide_reuse_preflight(
    config: &Config,
    reuse_running_enabled: bool,
    probe_port: impl FnOnce() -> PortStatus,
) -> std::io::Result<ReusePreflightDecision> {
    config.validate_user_env_authority()?;
    Ok(decide_reuse_preflight(
        reuse_running_enabled && !config.server_mailbox_is_isolated(),
        probe_port(),
    ))
}

#[allow(clippy::too_many_lines)]
fn main() {
    // Initialize process start time immediately for accurate uptime.
    mcp_agent_mail_core::diagnostics::init_process_start();

    let arg0 = env::args().next();
    let first_command = env::args().nth(1);
    let early_dispatch = match resolve_early_dispatch(
        arg0.as_deref(),
        env::var("AM_INTERFACE_MODE").ok().as_deref(),
        first_command.as_deref(),
    ) {
        Ok(dispatch) => dispatch,
        Err(msg) => {
            eprintln!("Error: {msg}");
            eprintln!("Usage: AM_INTERFACE_MODE={{mcp|cli}} mcp-agent-mail ...");
            std::process::exit(2);
        }
    };

    match early_dispatch {
        EarlyDispatch::Mcp => {}
        EarlyDispatch::Cli {
            invocation_name,
            deny_command,
        } => {
            if let Some(cmd) = deny_command {
                // Deterministic wrong-mode denial for MCP-only commands that users commonly try.
                //
                // Note: `config` is NOT denied because the CLI surface has its own `config` command.
                render_cli_mode_denial(&cmd);
                std::process::exit(2);
            }

            std::process::exit(mcp_agent_mail_cli::run_with_invocation_name(
                invocation_name,
            ));
        }
    }

    let cli = Cli::parse();

    if let Some(Commands::External(external_args)) = &cli.command {
        // Denial gate (ADR-001 Invariant 4, SPEC-denial-ux-contract).
        // This path is intentionally before config loading and tracing setup so
        // wrong-surface CLI commands cannot touch mailbox state.
        let command = external_args.first().map_or("(unknown)", String::as_str);
        render_denial(command);
        std::process::exit(2);
    }

    // Load configuration and stamp interface mode (binary-level, per ADR-001).
    let mut config = Config::from_env();
    config.interface_mode = InterfaceMode::Mcp;
    if matches!(&cli.command, None | Some(Commands::Serve { .. }))
        && let Err(error) = config.isolate_server_mailbox()
    {
        eprintln!("Cannot select server mailbox: {error}");
        std::process::exit(1);
    }

    // MCP mode: initialize logging after env config is loaded so headless env
    // toggles like `TUI_ENABLED=false` suppress TUI log routing correctly.
    let suppress_runtime_logs_for_tui = matches!(&cli.command, Some(Commands::Serve { no_tui, .. }) if !*no_tui)
        && config.tui_enabled
        && std::io::stdout().is_terminal();
    let filter = build_mcp_log_filter(suppress_runtime_logs_for_tui, &config.log_level);
    mcp_log_subscriber(filter).init();

    if cli.verbose {
        tracing::info!("Configuration loaded: {:?}", config);
    }

    match cli.command {
        None => {
            // Default: start MCP server in stdio mode
            if let Err(err) = mcp_agent_mail_cli::prepare_runtime_server_startup(&config) {
                eprintln!("Startup preparation failed: {err}");
                std::process::exit(1);
            }
            tracing::info!("Starting MCP Agent Mail server (stdio mode)");
            if let Err(err) = mcp_agent_mail_cli::run_stdio_server(&config) {
                tracing::error!("stdio server failed: {err}");
                std::process::exit(1);
            }
        }
        Some(Commands::Serve {
            host,
            port,
            path,
            transport,
            no_tui,
            allowed_host,
            env_file,
            reuse_running,
            no_reuse_running,
        }) => {
            let mut config = config;
            let host_cli = host.is_some();
            let port_cli = port.is_some();
            if let Some(host) = host {
                config.http_host = host;
            }
            if let Some(port) = port {
                config.http_port = port;
            }
            if no_tui {
                config.tui_enabled = false;
            }
            // Merge `--allowed-host` flags with any HTTP_ALLOWED_HOSTS env values
            // (neither clobbers the other; deduped by the server's allow-list).
            // See GitHub issue #146.
            for extra in allowed_host {
                let trimmed = extra.trim();
                if !trimmed.is_empty()
                    && !config
                        .http_allowed_hosts
                        .iter()
                        .any(|existing| existing == trimmed)
                {
                    config.http_allowed_hosts.push(trimmed.to_string());
                }
            }
            let resolved_path =
                resolve_serve_http_path(path.as_deref(), transport, env_value("HTTP_PATH"));
            config.http_path = resolved_path.path;
            match resolve_http_bearer_token_for_serve(
                config.http_bearer_token.as_deref(),
                env_file.as_deref(),
            ) {
                Ok(Some(token)) => config.http_bearer_token = Some(token),
                Ok(None) => {}
                Err(msg) => {
                    eprintln!("Error: {msg}");
                    std::process::exit(2);
                }
            }
            let reuse_running_enabled = resolve_reuse_running_setting(
                reuse_running,
                no_reuse_running,
                env_value("AM_REUSE_RUNNING").as_deref(),
            );

            let preflight_decision =
                match validate_then_decide_reuse_preflight(&config, reuse_running_enabled, || {
                    startup_checks::check_port_status(&config.http_host, config.http_port)
                }) {
                    Ok(decision) => decision,
                    Err(err) => {
                        tracing::error!("startup configuration rejected: {err}");
                        std::process::exit(1);
                    }
                };
            match preflight_decision {
                ReusePreflightDecision::Proceed => {}
                ReusePreflightDecision::ReusedExistingServer => {
                    eprintln!(
                        "am: reusing existing Agent Mail server on {}:{}.",
                        config.http_host, config.http_port
                    );
                    return;
                }
                ReusePreflightDecision::AgentMailServerRunning => {
                    eprintln!(
                        "am: an Agent Mail server is already running on {}:{}.",
                        config.http_host, config.http_port
                    );
                    if config.server_mailbox_is_isolated() {
                        eprintln!("am: choose a free --port for this isolated mailbox.");
                    } else {
                        eprintln!(
                            "am: use --reuse-running to reuse it, or stop it before starting a new instance."
                        );
                    }
                    std::process::exit(2);
                }
                ReusePreflightDecision::PortOccupiedByOtherProcess { description } => {
                    eprintln!(
                        "am: port {} is in use by a non-Agent-Mail process on {}.",
                        config.http_port, config.http_host
                    );
                    if !description.trim().is_empty() {
                        eprintln!("am: {description}");
                    }
                    eprintln!("am: free the port or choose a different one with --port.");
                    std::process::exit(2);
                }
            }

            if let Err(err) = mcp_agent_mail_cli::prepare_runtime_server_startup(&config) {
                // The TUI log sink may be suppressed before the console exists.
                eprintln!("Startup preparation failed: {err}");
                std::process::exit(1);
            }
            // Build and display startup diagnostics
            let mut summary = config.bootstrap_summary();

            // CLI args override the auto-detected source for host/port/path.
            if host_cli {
                summary.set_source("host", ConfigSource::CliArg);
            }
            if port_cli {
                summary.set_source("port", ConfigSource::CliArg);
            }
            let path_source = match resolved_path.source {
                HttpPathSource::CliPath | HttpPathSource::CliTransport => ConfigSource::CliArg,
                HttpPathSource::EnvHttpPath => ConfigSource::ProcessEnv,
                HttpPathSource::ServeDefault => ConfigSource::Default,
            };
            summary.set("path", config.http_path.clone(), path_source);
            let mode = if config.tui_enabled && std::io::stdout().is_terminal() {
                "HTTP + TUI"
            } else {
                "HTTP (headless)"
            };
            eprintln!("{}", summary.format(mode));

            let run_result = if config.tui_enabled {
                mcp_agent_mail_server::run_http_with_tui(&config)
            } else {
                mcp_agent_mail_server::run_http(&config)
            };
            if let Err(err) = run_result {
                tracing::error!("HTTP server failed: {err}");
                std::process::exit(1);
            }
        }
        Some(Commands::Config) => {
            // Show configuration
            ftui_runtime::ftui_println!("{:#?}", config);
        }
        Some(Commands::External(external_args)) => {
            // Already handled before config loading.
            let command = external_args.first().map_or("(unknown)", String::as_str);
            render_denial(command);
            std::process::exit(2);
        }
    }
}

/// MCP-mode denial renderer per SPEC-denial-ux-contract.md.
///
/// Prints a clear error to stderr explaining that the command belongs in the
/// CLI binary, with remediation hints.
fn render_denial(command: &str) {
    eprintln!("Error: \"{command}\" is not an MCP server command.\n");
    eprintln!("Agent Mail is not a CLI.");
    eprintln!("Agent Mail MCP server accepts: serve, config");
    if let Some(correction) = mcp_agent_mail_cli::mcp_tool_cli_correction(command) {
        eprintln!("Corrected command:");
        eprintln!("  CLI: {}", correction.cli);
        if let Some(mcp_tool) = correction.mcp_tool {
            eprintln!("  MCP tool: {mcp_tool}");
        }
    } else {
        eprintln!("For operator CLI commands, use: am {command}");
    }
    eprintln!("Or enable CLI mode: AM_INTERFACE_MODE=cli mcp-agent-mail {command} ...");

    // Show tip only when a TTY is detected (human, not agent)
    let no_color = env::var_os("NO_COLOR").is_some();
    if std::io::stderr().is_terminal() && !no_color {
        eprintln!("\nTip: Run `am --help` for the full command list.");
    }
}

/// CLI-mode denial renderer for MCP-only commands.
///
/// CLI mode is enabled by `AM_INTERFACE_MODE=cli` (ADR-002, SPEC-interface-mode-switch).
fn render_cli_mode_denial(command: &str) {
    eprintln!(
        "Error: \"{command}\" is not available in CLI mode (AM_INTERFACE_MODE=cli).\n\n\
         To start the MCP server:\n\
           unset AM_INTERFACE_MODE   # (or set AM_INTERFACE_MODE=mcp)\n\
           mcp-agent-mail serve ...\n\n\
         CLI equivalents:\n\
           mcp-agent-mail serve-http ...\n\
           mcp-agent-mail serve-stdio ..."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invocation_is_am_variants() {
        assert!(invocation_is_am(Some("am")));
        assert!(invocation_is_am(Some("/usr/local/bin/am")));
        assert!(invocation_is_am(Some(r"C:\tools\am.exe")));
        assert!(!invocation_is_am(Some("mcp-agent-mail")));
        assert!(!invocation_is_am(Some("/usr/local/bin/mcp-agent-mail")));
        assert!(!invocation_is_am(None));
    }

    #[test]
    fn resolve_early_dispatch_prefers_invocation_name_over_invalid_mode() {
        assert_eq!(
            resolve_early_dispatch(Some("/usr/local/bin/am"), Some("wat"), None).unwrap(),
            EarlyDispatch::Cli {
                invocation_name: "am",
                deny_command: None,
            }
        );
    }

    #[test]
    fn resolve_early_dispatch_routes_zero_arg_cli_mode_to_cli_surface() {
        assert_eq!(
            resolve_early_dispatch(Some("mcp-agent-mail"), Some("cli"), None).unwrap(),
            EarlyDispatch::Cli {
                invocation_name: "mcp-agent-mail",
                deny_command: None,
            }
        );
    }

    #[test]
    fn resolve_early_dispatch_denies_serve_in_cli_mode() {
        assert_eq!(
            resolve_early_dispatch(Some("mcp-agent-mail"), Some("cli"), Some("serve")).unwrap(),
            EarlyDispatch::Cli {
                invocation_name: "mcp-agent-mail",
                deny_command: Some("serve".to_string()),
            }
        );
    }

    #[test]
    fn resolve_early_dispatch_stays_in_mcp_mode_by_default() {
        assert_eq!(
            resolve_early_dispatch(Some("mcp-agent-mail"), None, None).unwrap(),
            EarlyDispatch::Mcp
        );
    }

    #[test]
    fn resolve_early_dispatch_rejects_invalid_mode_when_not_invoked_as_am() {
        let err = resolve_early_dispatch(Some("mcp-agent-mail"), Some("wat"), None).unwrap_err();
        assert!(err.contains("AM_INTERFACE_MODE"));
        assert!(err.contains("mcp"));
        assert!(err.contains("cli"));
    }

    #[test]
    fn default_mcp_log_filter_includes_fsqlite_noise_suppressors() {
        let filter = default_mcp_log_filter("info");
        assert!(filter.contains("mvcc=warn"));
        assert!(filter.contains("checkpoint=warn"));
        assert!(filter.contains("fsqlite.storage_wiring=warn"));
    }

    /// br-kp1in.20: `LOG_LEVEL` drives the server binary's default filter.
    #[test]
    fn default_mcp_log_filter_follows_log_level() {
        let debug = default_mcp_log_filter("debug");
        assert!(
            debug.starts_with("warn,"),
            "dependencies stay at warn: {debug}"
        );
        assert!(debug.contains("mcp_agent_mail=debug"));
        assert!(debug.contains("mcp_agent_mail_server=debug"));
        assert!(
            !debug.contains("=info"),
            "no crate is left at the old default: {debug}"
        );
        assert_eq!(default_mcp_log_filter("error"), "error");
        assert_eq!(default_mcp_log_filter("off"), "off");
    }

    #[test]
    fn noisy_dependency_log_clamp_directives_cover_known_spam_targets() {
        let directives = noisy_dependency_log_clamp_directives();
        assert!(directives.contains(&"jit_compile=error"));
        assert!(directives.contains(&"execute_statement_dispatch=error"));
        assert!(directives.contains(&"mvcc=warn"));
        assert!(directives.contains(&"checkpoint=warn"));
    }

    /// br-49zjq: the counting layers must not enable the storage engine's
    /// per-statement tracing (which switches off its fused DML lane), yet must
    /// still receive their own targets when the TUI turns fmt output off.
    #[test]
    fn mcp_subscriber_enables_only_the_counted_targets_beyond_its_filter() {
        for directives in [
            "off".to_string(),
            default_mcp_log_filter("info"),
            default_mcp_log_filter("debug"),
        ] {
            tracing::subscriber::with_default(
                mcp_log_subscriber(EnvFilter::new(&directives)),
                || {
                    assert!(
                        !tracing::enabled!(target: "fsqlite.statement", tracing::Level::DEBUG),
                        "filter {directives:?}"
                    );
                    assert!(
                        !tracing::enabled!(target: "fsqlite.statement_reuse", tracing::Level::INFO),
                        "filter {directives:?}"
                    );
                    assert!(
                        !tracing::enabled!(target: "fsqlite.execution", tracing::Level::DEBUG),
                        "filter {directives:?}"
                    );
                    assert!(tracing::enabled!(target: "fsqlite::runtime", tracing::Level::WARN));
                    assert!(tracing::enabled!(
                        target: "mcp_agent_mail::git_locked",
                        tracing::Level::WARN
                    ));
                },
            );
        }
    }

    #[test]
    fn git_segfault_trace_decoder_handles_core_attempt() {
        let fields = GitSegfaultRetryTraceFields {
            message: Some("git_segfault_retry_attempt".to_string()),
            repo: Some("/data/projects/example repo/.git".to_string()),
            attempt: Some(0),
            signal: Some(11),
        };

        assert_eq!(
            git_segfault_retry_trace_event_from_fields(GIT_LOCKED_TRACE_TARGET, &fields),
            Some(GitSegfaultRetryTraceEvent {
                name: "git_segfault_retry_attempt",
                repo_slug: "data-projects-example-repo-.git".to_string(),
                attempt_n: 1,
                signal: Some(11),
                exhausted: false,
            })
        );
    }

    #[test]
    fn git_segfault_trace_decoder_handles_core_exhausted() {
        let fields = GitSegfaultRetryTraceFields {
            message: Some("git_segfault_retry_exhausted".to_string()),
            repo: Some("/home/ubuntu/.mcp_agent_mail_git_mailbox_repo".to_string()),
            attempt: None,
            signal: None,
        };

        assert_eq!(
            git_segfault_retry_trace_event_from_fields(GIT_LOCKED_TRACE_TARGET, &fields),
            Some(GitSegfaultRetryTraceEvent {
                name: "git_segfault_retry_exhausted",
                repo_slug: "home-ubuntu-.mcp_agent_mail_git_mailbox_repo".to_string(),
                attempt_n: 0,
                signal: None,
                exhausted: true,
            })
        );
    }

    #[test]
    fn git_segfault_trace_decoder_handles_guard_attempt_without_repo() {
        let fields = GitSegfaultRetryTraceFields {
            message: Some("guard_git_segfault_retry".to_string()),
            repo: None,
            attempt: Some(2),
            signal: None,
        };

        assert_eq!(
            git_segfault_retry_trace_event_from_fields(GUARD_SEGFAULT_TRACE_TARGET, &fields),
            Some(GitSegfaultRetryTraceEvent {
                name: "git_segfault_retry_attempt",
                repo_slug: "pre-commit-guard".to_string(),
                attempt_n: 3,
                signal: None,
                exhausted: false,
            })
        );
    }

    #[test]
    fn normalize_http_path_handles_presets_and_custom_paths() {
        assert_eq!(normalize_http_path("mcp"), "/mcp/");
        assert_eq!(normalize_http_path("/api"), "/api/");
        assert_eq!(normalize_http_path("/api///"), "/api/");
        assert_eq!(normalize_http_path("custom/v1"), "/custom/v1/");
        assert_eq!(normalize_http_path("/"), "/");
        assert_eq!(normalize_http_path(""), "/");
    }

    #[test]
    fn resolve_serve_http_path_prefers_cli_path_over_everything() {
        let resolved =
            resolve_serve_http_path(Some("/custom"), ServeTransport::Api, Some("/mcp/".into()));

        assert_eq!(resolved.path, "/custom/");
        assert_eq!(resolved.source, HttpPathSource::CliPath);
    }

    #[test]
    fn resolve_serve_http_path_uses_transport_when_path_not_provided() {
        let resolved =
            resolve_serve_http_path(None, ServeTransport::Api, Some("/mcp/".to_string()));

        assert_eq!(resolved.path, "/api/");
        assert_eq!(resolved.source, HttpPathSource::CliTransport);
    }

    #[test]
    fn resolve_serve_http_path_uses_env_when_auto_transport() {
        let resolved = resolve_serve_http_path(None, ServeTransport::Auto, Some("/api".into()));

        assert_eq!(resolved.path, "/api/");
        assert_eq!(resolved.source, HttpPathSource::EnvHttpPath);
    }

    #[test]
    fn resolve_serve_http_path_falls_back_to_mcp_default() {
        let resolved = resolve_serve_http_path(None, ServeTransport::Auto, None);

        assert_eq!(resolved.path, "/mcp/");
        assert_eq!(resolved.source, HttpPathSource::ServeDefault);
    }

    #[test]
    fn serve_command_no_tui_flag_parsed() {
        let cli = Cli::try_parse_from(["mcp-agent-mail", "serve", "--no-tui", "--host", "0.0.0.0"])
            .expect("should parse");

        match cli.command {
            Some(Commands::Serve { no_tui, host, .. }) => {
                assert!(no_tui);
                assert_eq!(host.as_deref(), Some("0.0.0.0"));
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn serve_command_defaults_tui_on() {
        let cli = Cli::try_parse_from(["mcp-agent-mail", "serve"]).expect("should parse");

        match cli.command {
            Some(Commands::Serve { no_tui, .. }) => {
                assert!(!no_tui);
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn serve_command_allowed_host_repeatable_parsed() {
        // #146: repeatable `--allowed-host` so the listener accepts non-loopback
        // Host headers (reverse proxy / hostname) without an env var.
        let cli = Cli::try_parse_from([
            "mcp-agent-mail",
            "serve",
            "--allowed-host",
            "mail.internal",
            "--allowed-host",
            "10.0.0.5",
        ])
        .expect("should parse");

        match cli.command {
            Some(Commands::Serve { allowed_host, .. }) => {
                assert_eq!(
                    allowed_host,
                    vec!["mail.internal".to_string(), "10.0.0.5".to_string()]
                );
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn serve_command_allowed_host_defaults_empty() {
        let cli = Cli::try_parse_from(["mcp-agent-mail", "serve"]).expect("should parse");
        match cli.command {
            Some(Commands::Serve { allowed_host, .. }) => {
                assert_eq!(allowed_host, [] as [String; 0]);
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn serve_transport_explicit_path_values() {
        assert_eq!(ServeTransport::Auto.explicit_path(), None);
        assert_eq!(ServeTransport::Mcp.explicit_path(), Some("/mcp/"));
        assert_eq!(ServeTransport::Api.explicit_path(), Some("/api/"));
    }

    #[test]
    fn serve_command_reuse_flags_parse_and_conflict() {
        let cli = Cli::try_parse_from([
            "mcp-agent-mail",
            "serve",
            "--env-file",
            "/tmp/custom-agent-mail.env",
        ])
        .expect("should parse env-file");
        match cli.command {
            Some(Commands::Serve { env_file, .. }) => {
                assert_eq!(env_file.as_deref(), Some("/tmp/custom-agent-mail.env"));
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["mcp-agent-mail", "serve", "--no-reuse-running"])
            .expect("should parse");
        match cli.command {
            Some(Commands::Serve {
                reuse_running,
                no_reuse_running,
                ..
            }) => {
                assert!(!reuse_running);
                assert!(no_reuse_running);
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        let Err(err) = Cli::try_parse_from([
            "mcp-agent-mail",
            "serve",
            "--reuse-running",
            "--no-reuse-running",
        ]) else {
            panic!("conflicting flags should fail")
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parse_reuse_running_env_defaults_to_true() {
        assert!(parse_reuse_running_env(None));
        assert!(parse_reuse_running_env(Some("")));
        assert!(parse_reuse_running_env(Some("1")));
        assert!(parse_reuse_running_env(Some("true")));
        assert!(parse_reuse_running_env(Some("yes")));
        assert!(parse_reuse_running_env(Some("on")));
    }

    #[test]
    fn parse_reuse_running_env_handles_falsey_values() {
        assert!(!parse_reuse_running_env(Some("0")));
        assert!(!parse_reuse_running_env(Some("false")));
        assert!(!parse_reuse_running_env(Some("no")));
        assert!(!parse_reuse_running_env(Some("off")));
    }

    #[test]
    fn resolve_reuse_running_setting_prioritizes_cli_flags() {
        assert!(resolve_reuse_running_setting(true, false, Some("0")));
        assert!(!resolve_reuse_running_setting(false, true, Some("1")));
        assert!(resolve_reuse_running_setting(false, false, Some("1")));
        assert!(!resolve_reuse_running_setting(false, false, Some("0")));
    }

    #[test]
    fn decide_reuse_preflight_maps_port_status() {
        assert_eq!(
            decide_reuse_preflight(
                false,
                PortStatus::OtherProcess {
                    description: "x".to_string()
                }
            ),
            ReusePreflightDecision::PortOccupiedByOtherProcess {
                description: "x".to_string(),
            }
        );
        assert_eq!(
            decide_reuse_preflight(false, PortStatus::AgentMailServer),
            ReusePreflightDecision::AgentMailServerRunning
        );
        assert_eq!(
            decide_reuse_preflight(
                false,
                PortStatus::Error {
                    kind: std::io::ErrorKind::PermissionDenied,
                    message: "denied".to_string(),
                },
            ),
            ReusePreflightDecision::Proceed
        );

        assert_eq!(
            decide_reuse_preflight(true, PortStatus::Free),
            ReusePreflightDecision::Proceed
        );
        assert_eq!(
            decide_reuse_preflight(true, PortStatus::AgentMailServer),
            ReusePreflightDecision::ReusedExistingServer
        );
        assert_eq!(
            decide_reuse_preflight(
                true,
                PortStatus::OtherProcess {
                    description: "other".to_string(),
                },
            ),
            ReusePreflightDecision::PortOccupiedByOtherProcess {
                description: "other".to_string(),
            }
        );
        assert_eq!(
            decide_reuse_preflight(
                true,
                PortStatus::Error {
                    kind: std::io::ErrorKind::PermissionDenied,
                    message: "denied".to_string(),
                },
            ),
            ReusePreflightDecision::Proceed
        );
    }

    #[test]
    fn unsafe_user_env_authority_rejects_before_port_probe() {
        let config = Config {
            user_env_authority_error: Some("unsafe user config authority".to_string()),
            ..Config::default()
        };
        let mut probe_called = false;

        let error = validate_then_decide_reuse_preflight(&config, false, || {
            probe_called = true;
            PortStatus::Free
        })
        .expect_err("unsafe user authority must reject before probing the listener");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !probe_called,
            "port probe must not run after authority rejection"
        );
    }

    #[test]
    fn resolve_http_bearer_token_for_serve_loads_from_custom_env_file() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(
            tmp.path(),
            "export HTTP_BEARER_TOKEN='token-from-custom-env'\n",
        )
        .expect("write env file");
        let resolved = resolve_http_bearer_token_for_serve(None, tmp.path().to_str()).unwrap();
        assert_eq!(resolved.as_deref(), Some("token-from-custom-env"));
    }

    #[test]
    fn resolve_http_bearer_token_for_serve_does_not_override_existing_token() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(tmp.path(), "HTTP_BEARER_TOKEN=token-from-file\n").expect("write env file");
        let resolved =
            resolve_http_bearer_token_for_serve(Some("from-process-env"), tmp.path().to_str())
                .unwrap();
        assert!(resolved.is_none());
    }

    #[test]
    fn load_env_file_value_handles_double_quoted_values() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(tmp.path(), "HTTP_BEARER_TOKEN=\"quoted-token\"\n").expect("write env file");
        let token = load_env_file_value(tmp.path(), "HTTP_BEARER_TOKEN").unwrap();
        assert_eq!(token.as_deref(), Some("quoted-token"));
    }

    #[test]
    fn load_env_file_value_last_match_wins() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(
            tmp.path(),
            "HTTP_BEARER_TOKEN=first-token\nHTTP_BEARER_TOKEN=second-token\n",
        )
        .expect("write env file");
        let token = load_env_file_value(tmp.path(), "HTTP_BEARER_TOKEN").unwrap();
        assert_eq!(token.as_deref(), Some("second-token"));
    }

    #[test]
    fn load_env_file_value_handles_export_and_whitespace() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(
            tmp.path(),
            "  export HTTP_BEARER_TOKEN =   'trimmed-token'   \n",
        )
        .expect("write env file");
        let token = load_env_file_value(tmp.path(), "HTTP_BEARER_TOKEN").unwrap();
        assert_eq!(token.as_deref(), Some("trimmed-token"));
    }

    #[test]
    fn load_env_file_value_treats_empty_last_value_as_absent() {
        let tmp = tempfile::NamedTempFile::new().expect("temp file");
        fs::write(
            tmp.path(),
            "HTTP_BEARER_TOKEN=present\nHTTP_BEARER_TOKEN=\n",
        )
        .expect("write env file");
        let token = load_env_file_value(tmp.path(), "HTTP_BEARER_TOKEN").unwrap();
        assert!(token.is_none());
    }

    #[test]
    fn resolve_http_bearer_token_for_serve_errors_on_missing_file() {
        let missing = "/tmp/this-file-should-not-exist-agent-mail.env";
        let err = resolve_http_bearer_token_for_serve(None, Some(missing)).unwrap_err();
        assert!(err.contains("--env-file"));
        assert!(err.contains(missing));
    }

    #[test]
    fn http_path_source_as_str_values() {
        assert_eq!(HttpPathSource::CliPath.as_str(), "--path");
        assert_eq!(HttpPathSource::CliTransport.as_str(), "--transport");
        assert_eq!(HttpPathSource::EnvHttpPath.as_str(), "HTTP_PATH");
        assert_eq!(HttpPathSource::ServeDefault.as_str(), "serve-default");
    }

    // -- Denial gate tests (br-21gj.3.1, br-21gj.3.4) --

    #[test]
    fn unknown_subcommand_parsed_as_external() {
        let cli = Cli::try_parse_from(["mcp-agent-mail", "share", "export"]).expect("should parse");

        match cli.command {
            Some(Commands::External(args)) => {
                assert_eq!(args[0], "share");
                assert_eq!(args[1], "export");
            }
            other => panic!("expected External, got {other:?}"),
        }
    }

    #[test]
    fn known_cli_commands_caught_by_external_gate() {
        for cmd in &["share", "guard", "doctor", "archive", "migrate"] {
            let cli = Cli::try_parse_from(["mcp-agent-mail", cmd]).expect("should parse");
            assert!(
                matches!(cli.command, Some(Commands::External(_))),
                "{cmd} should be caught as External"
            );
        }
    }

    #[test]
    fn allowed_commands_not_caught_by_external_gate() {
        for cmd in MCP_ALLOWED_COMMANDS {
            let cli = Cli::try_parse_from(["mcp-agent-mail", cmd]).expect("should parse");
            assert!(
                !matches!(cli.command, Some(Commands::External(_))),
                "{cmd} should NOT be caught as External"
            );
        }
    }

    #[test]
    fn no_subcommand_is_none() {
        let cli = Cli::try_parse_from(["mcp-agent-mail"]).expect("should parse");
        assert!(cli.command.is_none());
    }

    #[test]
    fn command_correction_covers_protocol_and_cli_mismatch_names() {
        let required = [
            "send",
            "send-message",
            "send_message",
            "reserve",
            "file-reserve",
            "file_reservation_paths",
            "release_file_reservations",
            "macro_start_session",
            "fetch_inbox",
            "inbox",
            "reservations",
            "whois",
            "list_agents",
            "acknowledge_message",
        ];

        for input in required {
            assert!(
                mcp_agent_mail_cli::mcp_tool_cli_correction(input).is_some(),
                "missing correction for {input}"
            );
        }

        for correction in mcp_agent_mail_cli::mcp_tool_cli_corrections() {
            for input in correction.attempted_names {
                let actual =
                    mcp_agent_mail_cli::mcp_tool_cli_correction(input).expect("correction");
                assert_eq!(actual.cli, correction.cli);
                assert_eq!(actual.mcp_tool, correction.mcp_tool);
            }
        }
    }

    #[test]
    fn parse_am_interface_mode_defaults_to_mcp() {
        assert_eq!(parse_am_interface_mode(None).unwrap(), InterfaceMode::Mcp);
        assert_eq!(
            parse_am_interface_mode(Some("")).unwrap(),
            InterfaceMode::Mcp
        );
        assert_eq!(
            parse_am_interface_mode(Some("   ")).unwrap(),
            InterfaceMode::Mcp
        );
        assert_eq!(
            parse_am_interface_mode(Some("mcp")).unwrap(),
            InterfaceMode::Mcp
        );
        assert_eq!(
            parse_am_interface_mode(Some("MCP")).unwrap(),
            InterfaceMode::Mcp
        );
    }

    #[test]
    fn parse_am_interface_mode_parses_cli() {
        assert_eq!(
            parse_am_interface_mode(Some("cli")).unwrap(),
            InterfaceMode::Cli
        );
        assert_eq!(
            parse_am_interface_mode(Some(" CLI ")).unwrap(),
            InterfaceMode::Cli
        );
    }

    #[test]
    fn parse_am_interface_mode_rejects_invalid_values() {
        let err = parse_am_interface_mode(Some("wat")).unwrap_err();
        assert!(err.contains("AM_INTERFACE_MODE"));
        assert!(err.contains("mcp"));
        assert!(err.contains("cli"));
    }
}
