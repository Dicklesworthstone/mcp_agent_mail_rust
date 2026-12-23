//! Native agent discovery and MCP configuration for `am setup`.
//!
//! Contains agent-agnostic logic: agent registry, config format definitions,
//! token management, JSON merge, atomic file writes. Lives in core (not cli)
//! so it can be reused by the server or tests.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// Errors that can occur during setup operations.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json parse error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("expected JSON object at top level or servers key")]
    NotJsonObject,

    #[error("unknown agent platform: {0}")]
    UnknownPlatform(String),

    #[error(
        "config {0} changed identity, content, permissions, or link topology during its transform"
    )]
    ConfigSourceChanged(PathBuf),

    #[error("config mutation lock is held for {0}")]
    ConfigLockHeld(PathBuf),

    /// Namespace publication occurred, but its file flush was not confirmed.
    /// This never promises power-loss durability of directory entries.
    #[cfg(windows)]
    #[error(
        "Windows setup {state} at {path}; file durability is unconfirmed; recovery artifact: {retained:?}: {source}"
    )]
    WindowsPublicationUnconfirmed {
        state: &'static str,
        path: PathBuf,
        retained: Option<PathBuf>,
        #[source]
        source: Box<Self>,
    },

    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Agent Platform
// ---------------------------------------------------------------------------

/// Which coding agent platform we're configuring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentPlatform {
    Claude,
    Codex,
    Cursor,
    Gemini,
    /// Oh My Pi (`omp`) coding agent.
    Omp,
    /// Antigravity (`agy`) — Google's successor to the retired Gemini CLI.
    /// Reads MCP servers from `~/.gemini/config/mcp_config.json` (distinct from
    /// Gemini's `~/.gemini/settings.json`), verified empirically against the
    /// live agy 1.0.7 binary.
    Antigravity,
    OpenCode,
    FactoryDroid,
    Cline,
    Windsurf,
    GithubCopilot,
}

impl AgentPlatform {
    /// All supported platforms.
    pub const ALL: &[Self] = &[
        Self::Claude,
        Self::Codex,
        Self::Cursor,
        Self::Gemini,
        Self::Omp,
        Self::Antigravity,
        Self::OpenCode,
        Self::FactoryDroid,
        Self::Cline,
        Self::Windsurf,
        Self::GithubCopilot,
    ];

    /// Map from agent-detect slug to platform.
    #[must_use]
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" | "codex-cli" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "gemini" | "gemini-cli" => Some(Self::Gemini),
            "omp" | "oh-my-pi" => Some(Self::Omp),
            "antigravity" | "agy" | "antigravity-cli" => Some(Self::Antigravity),
            "opencode" | "open-code" => Some(Self::OpenCode),
            "factory" | "factory-droid" => Some(Self::FactoryDroid),
            "cline" => Some(Self::Cline),
            "windsurf" => Some(Self::Windsurf),
            "github-copilot" | "copilot" => Some(Self::GithubCopilot),
            _ => None,
        }
    }

    /// Canonical slug for this platform.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
            Self::Omp => "omp",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
            Self::FactoryDroid => "factory",
            Self::Cline => "cline",
            Self::Windsurf => "windsurf",
            Self::GithubCopilot => "github-copilot",
        }
    }

    /// Human-readable display name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::Cursor => "Cursor",
            Self::Gemini => "Gemini CLI",
            Self::Omp => "Oh My Pi (OMP)",
            Self::Antigravity => "Antigravity (agy)",
            Self::OpenCode => "OpenCode",
            Self::FactoryDroid => "Factory Droid",
            Self::Cline => "Cline",
            Self::Windsurf => "Windsurf",
            Self::GithubCopilot => "GitHub Copilot",
        }
    }

    /// Project-relative config files this platform writes into `project_dir`
    /// that may embed the bearer token (security issue #148: these MUST be
    /// covered by the auto-generated `.gitignore` so `git add -A` never commits
    /// a live credential). User-level files (e.g. `~/.codex/config.toml`,
    /// `~/.claude.json`) are not project-tracked and excluded here.
    #[must_use]
    pub const fn project_local_secret_files(self) -> &'static [&'static str] {
        match self {
            // Neither Claude nor Codex writes a token-bearing file into the
            // project dir. GH#168: Claude's MCP config now lives in
            // `~/.claude.json` (home, not project-tracked) — the only file it
            // writes into the project dir is `.claude/settings.json` (hooks),
            // which carries no token. Codex only writes `~/.codex/config.toml`.
            Self::Claude | Self::Codex => &[],
            Self::Cursor => &["cursor.mcp.json"],
            Self::Gemini => &["gemini.mcp.json"],
            Self::Omp => &[".omp/mcp.json"],
            Self::Antigravity => &["agy.mcp.json"],
            Self::OpenCode => &["opencode.json"],
            Self::FactoryDroid => &["factory.mcp.json"],
            Self::Cline => &["cline.mcp.json"],
            Self::Windsurf => &["windsurf.mcp.json"],
            Self::GithubCopilot => &[".vscode/mcp.json"],
        }
    }
}

impl fmt::Display for AgentPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Parse a comma-separated list of agent names into platforms.
pub fn parse_agent_list(input: &str) -> Result<Vec<AgentPlatform>, SetupError> {
    let mut out = Vec::new();
    for part in input.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let platform = AgentPlatform::from_slug(&trimmed.to_ascii_lowercase())
            .ok_or_else(|| SetupError::UnknownPlatform(trimmed.to_string()))?;
        if !out.contains(&platform) {
            out.push(platform);
        }
    }
    Ok(out)
}

/// OMP configuration roots resolved with the same profile and directory
/// precedence as the OMP v18 runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpConfigPaths {
    /// Root selected by `PI_CONFIG_DIR` (normally `~/.omp`).
    pub config_root: PathBuf,
    /// Active profile's user-level `mcp.json` path.
    pub user_mcp_config: PathBuf,
}

/// Resolve the active OMP user config path from the live process environment.
///
/// OMP gives `OMP_PROFILE` precedence over the legacy `PI_PROFILE`, ignores
/// `PI_CODING_AGENT_DIR` for named profiles, and roots `PI_CONFIG_DIR` beneath
/// the user's home directory. Invalid explicit profile names are rejected,
/// matching OMP's command-line boot behavior; only empty or `default` selects
/// the default profile.
///
/// # Errors
///
/// Returns an error when no absolute home directory is available, or when the
/// explicitly selected `OMP_PROFILE` or legacy `PI_PROFILE` does not satisfy
/// OMP's profile-name contract.
pub fn omp_config_paths_from_env() -> Result<Option<OmpConfigPaths>, SetupError> {
    let home = require_absolute_omp_home_dir(home_dir_for_omp_setup())?;
    let cwd = std::env::current_dir()?;
    let omp_profile = utf8_env_value_for_setup("OMP_PROFILE")?;
    let pi_profile = utf8_env_value_for_setup("PI_PROFILE")?;
    let config_dir = utf8_env_value_for_setup("PI_CONFIG_DIR")?;
    let agent_dir = utf8_env_value_for_setup("PI_CODING_AGENT_DIR")?;

    resolve_omp_config_paths(
        &home,
        &cwd,
        omp_profile.as_deref(),
        pi_profile.as_deref(),
        config_dir.as_deref(),
        agent_dir.as_deref(),
    )
    .map(Some)
}

fn require_absolute_omp_home_dir(home: Option<PathBuf>) -> Result<PathBuf, SetupError> {
    match home {
        Some(home) if omp_path_is_absolute_and_traversal_free(&home) => Ok(home),
        _ => Err(SetupError::Other(
            "cannot resolve the active OMP user config without an absolute, traversal-free home directory"
                .to_string(),
        )),
    }
}

fn omp_path_is_absolute_and_traversal_free(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| component == Component::ParentDir)
}

fn looks_like_windows_path_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.starts_with("\\\\")
        || path.starts_with("//")
}

fn validate_omp_relative_config_dir(path: &str) -> Result<&Path, SetupError> {
    if looks_like_windows_path_prefix(path) {
        return Err(SetupError::Other(
            "PI_CONFIG_DIR must be a traversal-free directory rooted beneath the OMP home directory"
                .to_string(),
        ));
    }
    let path = Path::new(path.trim_start_matches(std::path::is_separator));
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(SetupError::Other(
            "PI_CONFIG_DIR must be a traversal-free directory rooted beneath the OMP home directory"
                .to_string(),
        ));
    }
    Ok(path)
}

fn resolve_omp_agent_dir_override(cwd: &Path, path: &str) -> Result<PathBuf, SetupError> {
    let path = PathBuf::from(path);
    if looks_like_windows_path_prefix(path.to_string_lossy().as_ref()) && !path.is_absolute() {
        return Err(SetupError::Other(
            "PI_CODING_AGENT_DIR must resolve to an absolute, traversal-free directory".to_string(),
        ));
    }
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(SetupError::Other(
            "PI_CODING_AGENT_DIR must resolve to an absolute, traversal-free directory".to_string(),
        ));
    }
    let resolved = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    if !omp_path_is_absolute_and_traversal_free(&resolved) {
        return Err(SetupError::Other(
            "PI_CODING_AGENT_DIR must resolve to an absolute, traversal-free directory".to_string(),
        ));
    }
    Ok(resolved)
}

/// Resolve OMP's ordered `PI_CONFIG_FILES` settings overlays from the live
/// environment.
///
/// OMP resolves relative entries against its launch working directory and
/// expands a leading `~` against the active user's home directory. Empty path
/// list entries are ignored, matching OMP's JavaScript loader.
pub fn omp_settings_overlay_paths_from_env(project_dir: &Path) -> Result<Vec<PathBuf>, SetupError> {
    resolve_omp_settings_overlay_paths(
        std::env::var_os("PI_CONFIG_FILES").as_deref(),
        project_dir,
        dirs::home_dir().as_deref(),
    )
}

fn resolve_omp_settings_overlay_paths(
    raw: Option<&OsStr>,
    project_dir: &Path,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>, SetupError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    std::env::split_paths(raw)
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| {
            let expanded = if path == Path::new("~") {
                home.map(Path::to_path_buf).ok_or_else(|| {
                    SetupError::Other(
                        "PI_CONFIG_FILES contains '~', but the OMP home directory is unavailable"
                            .to_string(),
                    )
                })?
            } else if let Ok(rest) = path.strip_prefix("~") {
                home.map(|home| home.join(rest)).ok_or_else(|| {
                    SetupError::Other(
                        "PI_CONFIG_FILES contains a '~/' path, but the OMP home directory is unavailable"
                            .to_string(),
                    )
                })?
            } else {
                path
            };
            Ok(if expanded.is_absolute() {
                expanded
            } else {
                project_dir.join(expanded)
            })
        })
        .collect()
}

fn resolve_omp_config_paths(
    home: &Path,
    cwd: &Path,
    omp_profile: Option<&str>,
    pi_profile: Option<&str>,
    config_dir: Option<&str>,
    agent_dir_override: Option<&str>,
) -> Result<OmpConfigPaths, SetupError> {
    let home = require_absolute_omp_home_dir(Some(home.to_path_buf()))?;
    if !omp_path_is_absolute_and_traversal_free(cwd) {
        return Err(SetupError::Other(
            "cannot resolve OMP configuration without an absolute, traversal-free working directory"
                .to_string(),
        ));
    }
    let explicit_profile = omp_profile.or(pi_profile);
    let profile = match explicit_profile {
        None => None,
        Some(profile) => {
            let profile = profile.trim();
            if profile.is_empty() || profile == "default" {
                None
            } else {
                Some(normalize_omp_profile_name(profile).ok_or_else(|| {
                    SetupError::Other(format!(
                        "invalid OMP profile {profile:?}; expected lowercase [a-z0-9][a-z0-9._-]{{0,63}}, not '.'/'..', a trailing dot, or a Windows reserved device name"
                    ))
                })?)
            }
        }
    };
    let config_dir = config_dir
        .filter(|value| !value.is_empty())
        .unwrap_or(".omp");
    let config_dir = validate_omp_relative_config_dir(config_dir)?;
    let config_root = home.join(config_dir);

    let agent_dir = profile.map_or_else(
        || {
            agent_dir_override
                .filter(|value| !value.is_empty())
                .map_or_else(
                    || Ok(config_root.join("agent")),
                    |override_path| resolve_omp_agent_dir_override(cwd, override_path),
                )
        },
        |profile| Ok(config_root.join("profiles").join(profile).join("agent")),
    )?;

    let user_mcp_config = agent_dir.join("mcp.json");
    if !omp_path_is_absolute_and_traversal_free(&config_root)
        || !omp_path_is_absolute_and_traversal_free(&user_mcp_config)
    {
        return Err(SetupError::Other(
            "OMP configuration paths must resolve to absolute, traversal-free authorities"
                .to_string(),
        ));
    }

    Ok(OmpConfigPaths {
        config_root,
        user_mcp_config,
    })
}

pub(crate) fn normalize_omp_profile_name(profile: &str) -> Option<&str> {
    let profile = profile.trim();
    if profile.is_empty()
        || profile == "default"
        || profile == "."
        || profile == ".."
        || profile.ends_with('.')
        || profile.len() > 64
        || !profile
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        || !profile.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
    {
        return None;
    }

    let base = profile.split('.').next().unwrap_or(profile);
    let upper = base.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit());
    (!reserved).then_some(profile)
}

// ---------------------------------------------------------------------------
// Config types
// ---------------------------------------------------------------------------

/// A single config file write operation (the unit of work).
pub struct ConfigAction {
    pub platform: AgentPlatform,
    pub file_path: PathBuf,
    pub description: String,
    pub content: ConfigContent,
    pub permissions: u32,
    pub backup: bool,
}

/// How to produce the final file content.
pub enum ConfigContent {
    /// Merge an MCP server entry into existing JSON (or create fresh).
    JsonMerge {
        servers_key: &'static str,
        server_name: &'static str,
        server_value: Value,
        /// Reconcile OMP's active-user-only disable/force-enable lists.
        /// This must remain false for project files, where OMP ignores those
        /// top-level keys and setup must preserve their unrelated bytes.
        reconcile_omp_user_runtime_lists: bool,
    },
    /// Merge an MCP server entry into Claude Code's *local* (per-project) scope:
    /// `projects.<project_path>.mcpServers.<server_name>` inside `~/.claude.json`
    /// (GH#168). This mirrors what `claude mcp add` (default/local scope) writes,
    /// and is one of the only locations the Claude Code v2.x runtime actually
    /// reads MCP servers from. `settings.json`/`settings.local.json` are NOT.
    ClaudeLocalScopeMcp {
        project_path: String,
        server_name: &'static str,
        server_value: Value,
    },
    /// Write complete JSON (for new files only).
    JsonFull(Value),
    /// Merge Claude Code hooks into settings.json.
    HooksMerge {
        project_slug: String,
        agent_name: String,
    },
    /// Append a TOML `[section]` with key-value pairs if not already present.
    TomlSection {
        section_header: String,
        key_values: Vec<(String, String)>,
    },
}

/// Parameters driving the setup.
pub struct SetupParams {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub token: String,
    pub project_dir: PathBuf,
    pub home_dir_override: Option<PathBuf>,
    /// Explicit OMP user `mcp.json` path. Production callers populate this
    /// from [`omp_config_paths_from_env`] so named profiles and OMP directory
    /// overrides target the same file the runtime loads.
    pub omp_user_config_path_override: Option<PathBuf>,
    /// Ordered OMP settings overlays selected through `PI_CONFIG_FILES`.
    /// Production callers resolve these relative to `project_dir` with
    /// [`omp_settings_overlay_paths_from_env`].
    pub omp_settings_overlay_paths: Vec<PathBuf>,
    pub agents: Option<Vec<AgentPlatform>>,
    pub dry_run: bool,
    pub skip_user_config: bool,
    pub skip_hooks: bool,
    pub project_slug: String,
    pub agent_name: String,
}

impl Default for SetupParams {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8765,
            path: "/mcp/".to_string(),
            token: String::new(),
            project_dir: PathBuf::from("."),
            home_dir_override: None,
            omp_user_config_path_override: None,
            omp_settings_overlay_paths: Vec::new(),
            agents: None,
            dry_run: false,
            skip_user_config: false,
            skip_hooks: false,
            project_slug: String::new(),
            agent_name: String::new(),
        }
    }
}

impl SetupParams {
    /// Build the full MCP server URL.
    #[must_use]
    pub fn server_url(&self) -> String {
        format!(
            "http://{}:{}{}",
            normalize_client_connect_host(&self.host),
            self.port,
            self.path
        )
    }
}

#[must_use]
fn normalize_client_connect_host(host: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return std::borrow::Cow::Borrowed("127.0.0.1");
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    match unbracketed {
        "0.0.0.0" => std::borrow::Cow::Borrowed("127.0.0.1"),
        "::" => std::borrow::Cow::Borrowed("[::1]"),
        _ => {
            if unbracketed.contains(':') && !trimmed.starts_with('[') {
                std::borrow::Cow::Owned(format!("[{unbracketed}]"))
            } else {
                std::borrow::Cow::Borrowed(trimmed)
            }
        }
    }
}

/// Result of running setup for one agent.
#[derive(Debug, Serialize)]
pub struct SetupResult {
    pub platform: String,
    pub actions: Vec<ActionResult>,
}

/// Result of a single file write.
#[derive(Debug, Serialize)]
pub struct ActionResult {
    pub file_path: String,
    pub description: String,
    pub outcome: ActionOutcome,
}

/// Outcome of a config write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Created,
    Updated,
    Unchanged,
    Skipped,
    BackedUp(String),
    Failed(String),
}

impl fmt::Display for ActionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Created => write!(f, "created"),
            Self::Updated => write!(f, "updated"),
            Self::Unchanged => write!(f, "unchanged"),
            Self::Skipped => write!(f, "skipped (dry-run)"),
            Self::BackedUp(p) => write!(f, "backed up to {p}"),
            Self::Failed(e) => write!(f, "FAILED: {e}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Token management
// ---------------------------------------------------------------------------

/// Generate a cryptographically random 64-char hex token (256-bit entropy).
pub fn generate_token() -> Result<String, SetupError> {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes)?;
    let mut hex = String::with_capacity(64);
    for b in &bytes {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Generate a cryptographically random URL-safe registration token (256-bit entropy).
///
/// Returns a 43-character base64url-encoded string (no padding) suitable for
/// embedding in JSON responses and passing as `sender_token` parameters.
pub fn generate_registration_token() -> Result<String, SetupError> {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes)?;
    Ok(base64url_encode_nopad(&bytes))
}

fn fill_random_bytes(bytes: &mut [u8]) -> Result<(), SetupError> {
    #[cfg(test)]
    if TEST_RANDOM_FAILURE.with(std::cell::Cell::get) {
        return Err(SetupError::Other(
            "CSPRNG failure: test override requested random failure".into(),
        ));
    }

    getrandom::fill(bytes).map_err(|error| {
        SetupError::Other(format!(
            "CSPRNG failure: cannot generate secure token: {error}"
        ))
    })
}

/// Base64url encode without padding (RFC 4648 Section 5).
fn base64url_encode_nopad(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let chunks = input.chunks(3);
    for chunk in chunks {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3F) as usize] as char);
        }
    }
    out
}

/// Constant-time comparison of two byte slices.
///
/// Returns `true` if both slices are equal in length and content.
/// Always compares all bytes to prevent timing side-channels.
/// Equivalent to Python's `hmac.compare_digest`.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // XOR-fold: accumulate differences without short-circuiting.
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Constant-time comparison of two string slices (convenience wrapper).
#[must_use]
pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    constant_time_eq(a.as_bytes(), b.as_bytes())
}

#[cfg(test)]
thread_local! {
    static TEST_ENV_OVERRIDES: std::cell::RefCell<std::collections::HashMap<String, Option<OsString>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static TEST_RANDOM_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
const TEST_OMP_HOME_DIR_OVERRIDE_KEY: &str = "__MCP_AGENT_MAIL_TEST_OMP_HOME_DIR";

fn home_dir_for_omp_setup() -> Option<PathBuf> {
    #[cfg(test)]
    {
        if let Some(value) = TEST_ENV_OVERRIDES
            .with(|cell| cell.borrow().get(TEST_OMP_HOME_DIR_OVERRIDE_KEY).cloned())
        {
            return value.map(PathBuf::from);
        }
    }
    dirs::home_dir()
}

fn os_env_value_for_setup(key: &str) -> Option<OsString> {
    #[cfg(test)]
    {
        if let Some(value) = TEST_ENV_OVERRIDES.with(|cell| cell.borrow().get(key).cloned()) {
            return value;
        }
    }
    std::env::var_os(key)
}

fn utf8_env_value_for_setup(key: &str) -> Result<Option<String>, SetupError> {
    #[cfg(test)]
    {
        if let Some(value) = TEST_ENV_OVERRIDES.with(|cell| cell.borrow().get(key).cloned()) {
            return value.map_or(Ok(None), |value| {
                value.into_string().map(Some).map_err(|_| {
                    SetupError::Other(format!(
                        "{key} must contain valid UTF-8; refusing to guess a setup authority"
                    ))
                })
            });
        }
    }
    std::env::var_os(key).map_or(Ok(None), |value| {
        value.into_string().map(Some).map_err(|_| {
            SetupError::Other(format!(
                "{key} must contain valid UTF-8; refusing to guess a setup authority"
            ))
        })
    })
}

/// Resolve the bearer token from multiple sources in priority order:
/// explicit flag > `HTTP_BEARER_TOKEN_FILE` > config.env token >
/// `HTTP_BEARER_TOKEN` env var > generate new.
pub fn resolve_token(explicit: Option<&str>, env_file: &Path) -> Result<String, SetupError> {
    if let Some(t) = explicit
        && !t.is_empty()
    {
        return Ok(t.to_string());
    }
    if let Some(token) = read_configured_bearer_token_file()? {
        return Ok(token);
    }
    if let Some(t) = read_env_file_token(env_file)? {
        return Ok(t);
    }
    if let Some(t) = utf8_env_value_for_setup("HTTP_BEARER_TOKEN")?
        && !t.is_empty()
    {
        return Ok(t);
    }
    generate_token()
}

/// A setup token bound to the env-file generation that its save will replace.
///
/// Explicit tokens and token-file credentials choose the replacement value,
/// but do not bypass concurrent edits or unsafe destination authorities. This
/// intentionally does not implement `Debug`: its contents include a credential.
pub struct ResolvedSetupToken {
    token: String,
    file: EnvFileForSave,
}

/// One generation of an env file, held from the decision until its replacement.
struct EnvFileForSave {
    path: PathBuf,
    authority: Option<SetupDirectoryAuthority>,
    snapshot: Option<SetupFileSnapshot>,
}

impl EnvFileForSave {
    /// Read the file as it is now, without creating anything.
    fn open(env_file: &Path) -> Result<Self, SetupError> {
        let path = std::path::absolute(env_file)?;
        validate_setup_file_target(&path, "token env file")?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let authority = if check_setup_real_directory(parent, "token env file", false)? {
            Some(open_setup_directory_authority(parent)?)
        } else {
            None
        };
        let snapshot = read_setup_file_with_authority(&path, "token env file", authority.as_ref())?;
        if snapshot.as_ref().is_some_and(|snapshot| {
            u64::try_from(snapshot.content.len()).unwrap_or(u64::MAX)
                > crate::config::ENV_AUTHORITY_FILE_MAX_BYTES
        }) {
            return Err(invalid_setup_path(
                "token env file",
                &path,
                "exceeds the environment authority size limit",
            ));
        }
        Ok(Self {
            path,
            authority,
            snapshot,
        })
    }

    fn text(&self) -> Option<&str> {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.content.as_str())
    }
}

impl ResolvedSetupToken {
    /// Borrow the credential for the client configurations in this setup run.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

/// Resolve a token for a later compare-and-swap save, without creating files.
pub fn resolve_token_for_save(
    explicit: Option<&str>,
    env_file: &Path,
) -> Result<ResolvedSetupToken, SetupError> {
    let file = EnvFileForSave::open(env_file)?;
    let token = if let Some(token) = explicit.filter(|token| !token.is_empty()) {
        token.to_owned()
    } else if let Some(token) = read_configured_bearer_token_file()? {
        token
    } else if let Some(token) = file.text().and_then(token_from_env_text) {
        token
    } else if let Some(token) =
        utf8_env_value_for_setup("HTTP_BEARER_TOKEN")?.filter(|token| !token.is_empty())
    {
        token
    } else {
        generate_token()?
    };
    Ok(ResolvedSetupToken { token, file })
}

/// Resolve an existing bearer token without generating or writing a replacement.
pub fn resolve_existing_token(
    explicit: Option<&str>,
    env_file: &Path,
) -> Result<Option<String>, SetupError> {
    if let Some(token) = explicit
        && !token.is_empty()
    {
        return Ok(Some(token.to_string()));
    }
    if let Some(token) = read_configured_bearer_token_file()? {
        return Ok(Some(token));
    }
    if let Some(file_token) = read_env_file_token(env_file)? {
        return Ok(Some(file_token));
    }
    Ok(utf8_env_value_for_setup("HTTP_BEARER_TOKEN")?.filter(|token| !token.is_empty()))
}

fn read_configured_bearer_token_file() -> Result<Option<String>, SetupError> {
    // Preserve the setup tests' thread-local process-value seam. Production
    // uses Config's parser, including its source precedence and fail-closed
    // UTF-8/file validation, instead of reading this knob a second way.
    #[cfg(test)]
    if TEST_ENV_OVERRIDES.with(|cell| cell.borrow().contains_key("HTTP_BEARER_TOKEN_FILE"))
        && let Some(path) = utf8_env_value_for_setup("HTTP_BEARER_TOKEN_FILE")?
    {
        return crate::config::read_http_bearer_token_file(Path::new(&path))
            .map(Some)
            .map_err(SetupError::from);
    }
    crate::config::configured_http_bearer_token_file().map_err(SetupError::from)
}

/// Read `HTTP_BEARER_TOKEN=...` from a .env file.
fn read_env_file_token(path: &Path) -> Result<Option<String>, SetupError> {
    let Some(content) = crate::config::read_env_authority_text(path)? else {
        return Ok(None);
    };
    Ok(token_from_env_text(&content))
}

fn token_from_env_text(content: &str) -> Option<String> {
    crate::config::parse_dotenv_contents(content)
        .remove("HTTP_BEARER_TOKEN")
        .filter(|token| !token.is_empty())
}

/// Save only if the token authority still matches the resolution generation.
/// On drift the caller must resolve again and rebuild its client config plan.
pub fn save_token_to_env_file(resolved: &ResolvedSetupToken) -> Result<(), SetupError> {
    save_env_assignments(&resolved.file, &[("HTTP_BEARER_TOKEN", resolved.token())])
}

/// Make `env_file` select the mailbox with this database and archive.
///
/// `may_replace` is given the `DATABASE_URL` and `STORAGE_ROOT` the file has
/// now, read from the same file generation that the save then replaces. The
/// file stays as it is when `may_replace` says no; the result says which.
pub fn save_mailbox_to_env_file(
    env_file: &Path,
    database_url: &str,
    storage_root: &str,
    may_replace: impl FnOnce(Option<&str>, Option<&str>) -> bool,
) -> Result<bool, SetupError> {
    let file = EnvFileForSave::open(env_file)?;
    let values = crate::config::parse_dotenv_contents(file.text().unwrap_or_default());
    let current = |key: &str| values.get(key).map(String::as_str);
    if !may_replace(current("DATABASE_URL"), current("STORAGE_ROOT")) {
        return Ok(false);
    }
    save_env_assignments(
        &file,
        &[
            ("DATABASE_URL", database_url),
            ("STORAGE_ROOT", storage_root),
        ],
    )?;
    Ok(true)
}

/// Write one env-file value so that it reads back unchanged.
fn serialize_env_value(value: &str) -> String {
    // Keep generated tokens and plain paths readable while preserving literal punctuation,
    // whitespace, quotes, and backslashes from an authoritative token file.
    // Adjacent single/double-quoted segments are understood by both the runtime
    // dotenv parser and shells, without expanding dollar signs or backticks.
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | ':'))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// Replace or append `KEY=value` lines, keeping every other line, only if the
/// file is still the generation that `file` holds.
fn save_env_assignments(
    file: &EnvFileForSave,
    assignments: &[(&str, &str)],
) -> Result<(), SetupError> {
    let env_path = &file.path;
    if let Some((key, _)) = assignments
        .iter()
        .find(|(_, value)| value.contains(['\n', '\r', '\0']))
    {
        return Err(SetupError::Other(format!(
            "{key} must not contain newlines or NUL bytes"
        )));
    }
    let verify = |authority: Option<&SetupDirectoryAuthority>| {
        let observed = read_setup_file_with_authority(env_path, "token env file", authority)?;
        let matches = match (&file.snapshot, &observed) {
            (None, None) => true,
            (Some(expected), Some(observed)) => setup_snapshots_match(expected, observed),
            _ => false,
        };
        if matches {
            Ok(())
        } else {
            Err(invalid_setup_path(
                "token env file",
                env_path,
                "changed since token resolution; retry setup",
            ))
        }
    };
    verify(file.authority.as_ref())?;
    with_secret_config_git_protection_bound(env_path, file.authority.as_ref(), |authority| {
        verify(Some(authority))?;
        validate_setup_file_target(env_path, "token env file")?;

        // Keep token reads under the same no-follow, regular-file-only contract as
        // setup config reads. An `exists()` + `read_to_string()` pair leaves a
        // symlink/FIFO substitution window between validation and the read.
        let mut lines: Vec<String> = file
            .text()
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        for (key, value) in assignments {
            let assigned = format!("{key}={}", serialize_env_value(value));
            let mut found = false;
            for line in &mut lines {
                let assignment = line.trim_start();
                let assignment = assignment.strip_prefix("export ").unwrap_or(assignment);
                if assignment
                    .split_once('=')
                    .is_some_and(|(name, _)| name.trim() == *key)
                {
                    found = true;
                    line.clone_from(&assigned);
                }
            }
            if !found {
                lines.push(assigned);
            }
        }
        let content = lines.join("\n") + "\n";

        // Always replace the destination atomically, even when its bytes already
        // match. Content equality says nothing about the credential file's mode
        // or link topology: an idempotent setup run must still repair a
        // world-readable file and detach an attacker-controlled hard link.
        write_setup_file_atomic_with_authority(
            env_path,
            content.as_bytes(),
            0o600,
            "token env file",
            file.snapshot.as_ref(),
            false,
            Some(authority),
        )
    })
}

// ---------------------------------------------------------------------------
// JSON merge
// ---------------------------------------------------------------------------

/// Merge an MCP server entry into existing JSON content.
/// Preserves all existing keys and other MCP servers.
pub fn merge_mcp_server(
    existing: Option<&str>,
    servers_key: &str,
    server_name: &str,
    server_value: Value,
) -> Result<String, SetupError> {
    let mut doc: Value = match existing {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s)?,
        _ => json!({}),
    };

    let obj = doc.as_object_mut().ok_or(SetupError::NotJsonObject)?;
    let servers = obj.entry(servers_key).or_insert_with(|| json!({}));
    let servers_obj = servers.as_object_mut().ok_or(SetupError::NotJsonObject)?;

    if matches!(server_name, "mcp-agent-mail" | "mcp_agent_mail") {
        for alias in ["mcp-agent-mail", "mcp_agent_mail"] {
            if alias != server_name {
                servers_obj.remove(alias);
            }
        }
    }
    servers_obj.insert(server_name.to_string(), server_value);

    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}

/// Merge an OMP-native MCP server entry and make the requested server
/// reachable again.
///
/// OMP has two independent disablement surfaces: `enabled: false` on the
/// entry and the active profile's top-level `disabledServers` denylist. A
/// setup run that refreshes the URL/token but leaves either surface in place
/// reports success while OMP still suppresses Agent Mail. Keep the generic
/// JSON merge policy unchanged for other clients and reconcile OMP's native
/// enablement contract only for OMP actions.
#[allow(clippy::too_many_lines)]
fn merge_omp_mcp_server(
    existing: Option<&str>,
    server_name: &str,
    mut server_value: Value,
    reconcile_user_runtime_lists: bool,
) -> Result<String, SetupError> {
    let desired_entry = server_value
        .as_object_mut()
        .ok_or(SetupError::NotJsonObject)?;
    desired_entry.insert("enabled".to_string(), Value::Bool(true));

    let mut doc = match existing {
        Some(content) if !content.trim().is_empty() => serde_json::from_str(content)?,
        _ => json!({}),
    };
    let obj = doc.as_object_mut().ok_or(SetupError::NotJsonObject)?;

    let aliases: &[&str] = if matches!(server_name, "mcp-agent-mail" | "mcp_agent_mail") {
        &OMP_SERVER_ALIASES
    } else {
        &[server_name]
    };
    let native_servers = match obj.get("mcpServers") {
        Some(value) => Some(value.as_object().ok_or(SetupError::NotJsonObject)?),
        None => None,
    };
    let existing_entry = native_servers
        .and_then(|servers| {
            aliases
                .iter()
                .find_map(|name| servers.get(*name).and_then(Value::as_object))
        })
        .or_else(|| {
            ["servers", "mcp", "mcp_servers"]
                .iter()
                .filter_map(|key| obj.get(*key).and_then(Value::as_object))
                .find_map(|servers| {
                    aliases
                        .iter()
                        .find_map(|name| servers.get(*name).and_then(Value::as_object))
                })
        })
        .cloned()
        .unwrap_or_default();

    // Preserve OMP-native neutral tuning fields and unrelated headers, while
    // removing transport/auth fields that are incompatible with the desired
    // HTTP bearer entry. In particular, an explicit OMP OAuth credential can
    // replace the configured Authorization header at runtime, so keeping
    // stale `auth`/`oauth` metadata would make setup and status false-green.
    let mut merged_entry = existing_entry;
    for key in [
        "command",
        "args",
        "cwd",
        "environment",
        "env",
        "transport",
        "httpUrl",
        "http_headers",
        "bearer_token_env_var",
        "auth",
        "oauth",
    ] {
        merged_entry.remove(key);
    }
    let mut headers = merged_entry
        .remove("headers")
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
    if let Some(desired_headers) = desired_entry.get("headers").and_then(Value::as_object) {
        headers.extend(desired_headers.clone());
    }
    for (key, value) in desired_entry {
        if key != "headers" {
            merged_entry.insert(key.clone(), value.clone());
        }
    }
    if !headers.is_empty() {
        merged_entry.insert("headers".to_string(), Value::Object(headers));
    }

    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or(SetupError::NotJsonObject)?;
    for alias in aliases {
        servers.remove(*alias);
    }
    servers.insert(server_name.to_string(), Value::Object(merged_entry));

    // OMP-native configs have used only `mcpServers`, but early Agent Mail
    // writers emitted its entry under generic legacy containers. Leaving one
    // behind makes status permanently report a duplicate and can let a stale
    // higher-priority definition shadow the repaired HTTP entry.
    for legacy_key in ["servers", "mcp", "mcp_servers"] {
        if let Some(legacy_servers) = obj.get_mut(legacy_key).and_then(Value::as_object_mut) {
            for alias in aliases {
                legacy_servers.remove(*alias);
            }
        }
    }

    if reconcile_user_runtime_lists {
        // These exact-name lists are loaded only from the active user file.
        // The canonical entry now carries `enabled: true`, so stale Agent Mail
        // names are unnecessary in either list. In particular, retaining a
        // historical alias in enabledServers could force-enable a distinct
        // imported entry and create a second live connection.
        for key in ["disabledServers", "enabledServers"] {
            let Some(values) = obj.get_mut(key) else {
                continue;
            };
            let values = values
                .as_array_mut()
                .ok_or_else(|| SetupError::Other(format!("OMP {key} must be a JSON array")))?;
            if values.iter().any(|value| !value.is_string()) {
                return Err(SetupError::Other(format!(
                    "OMP {key} entries must be strings"
                )));
            }
            values.retain(|value| !value.as_str().is_some_and(|name| aliases.contains(&name)));
        }
    }

    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}

/// Merge an MCP server entry into Claude Code's local (per-project) scope inside
/// `~/.claude.json`: `projects.<project_path>.mcpServers.<server_name>` (GH#168).
///
/// All unrelated top-level keys (`numStartups`, other `projects`, the top-level
/// user-scope `mcpServers`, …) are preserved. Idempotent: re-running replaces the
/// entry in place and de-dupes the hyphen/underscore alias.
pub fn merge_claude_local_scope_mcp(
    existing: Option<&str>,
    project_path: &str,
    server_name: &str,
    server_value: Value,
) -> Result<String, SetupError> {
    let mut doc: Value = match existing {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s)?,
        _ => json!({}),
    };

    let obj = doc.as_object_mut().ok_or(SetupError::NotJsonObject)?;
    let projects = obj.entry("projects").or_insert_with(|| json!({}));
    let projects_obj = projects.as_object_mut().ok_or(SetupError::NotJsonObject)?;
    let repo = projects_obj
        .entry(project_path.to_string())
        .or_insert_with(|| json!({}));
    let repo_obj = repo.as_object_mut().ok_or(SetupError::NotJsonObject)?;
    let servers = repo_obj.entry("mcpServers").or_insert_with(|| json!({}));
    let servers_obj = servers.as_object_mut().ok_or(SetupError::NotJsonObject)?;

    if matches!(server_name, "mcp-agent-mail" | "mcp_agent_mail") {
        for alias in ["mcp-agent-mail", "mcp_agent_mail"] {
            if alias != server_name {
                servers_obj.remove(alias);
            }
        }
    }
    servers_obj.insert(server_name.to_string(), server_value);

    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}

// ---------------------------------------------------------------------------
// Claude Code hooks merge
// ---------------------------------------------------------------------------

/// Markers that identify a hook entry as ours.
const HOOK_MARKERS: &[&str] = &[
    "mcp-agent-mail",
    "am file_reservations",
    "am acks pending",
    "am mail inbox",
];

/// Check if a hook entry is ours (contains any of our markers).
fn hook_is_ours(entry: &Value) -> bool {
    let s = entry.to_string();
    HOOK_MARKERS.iter().any(|m| s.contains(m))
}

/// Build the `SessionStart` hook entries.
fn build_session_start_hooks(project_slug: &str, agent_name: &str) -> Vec<Value> {
    vec![json!({
        "matcher": "",
        "hooks": [
            {
                "type": "command",
                "command": format!("am file_reservations active {project_slug}")
            },
            {
                "type": "command",
                "command": format!("am acks pending {project_slug} {agent_name} --limit 20")
            }
        ]
    })]
}

/// Build the `PreToolUse` hook entries.
fn build_pre_tool_use_hooks(project_slug: &str) -> Vec<Value> {
    vec![json!({
        "matcher": "Edit",
        "hooks": [
            {
                "type": "command",
                "command": format!("am file_reservations soon {project_slug} --minutes 10")
            }
        ]
    })]
}

/// Build the `PostToolUse` hook entries.
///
/// No secrets are embedded — the `am` CLI reads the token from `.env` or
/// `HTTP_BEARER_TOKEN` env var at runtime.
fn build_post_tool_use_hooks(project_slug: &str, agent_name: &str) -> Vec<Value> {
    vec![
        json!({
            "matcher": "Bash",
            "hooks": [
                {
                    "type": "command",
                    "command": format!(
                        "am mail inbox --project {project_slug} --agent {agent_name} --limit 5 2>/dev/null || true"
                    )
                }
            ]
        }),
        json!({
            "matcher": "mcp__mcp-agent-mail__send_message",
            "hooks": [
                {
                    "type": "command",
                    "command": format!("am acks pending {project_slug} {agent_name} --limit 10")
                }
            ]
        }),
        json!({
            "matcher": "mcp__mcp-agent-mail__file_reservation_paths",
            "hooks": [
                {
                    "type": "command",
                    "command": format!("am file_reservations list {project_slug}")
                }
            ]
        }),
    ]
}

fn merge_hook_array(hooks: &mut Map<String, Value>, key: &str, new_entries: Vec<Value>) {
    let arr = hooks.entry(key).or_insert_with(|| json!([]));
    if let Some(arr) = arr.as_array_mut() {
        arr.retain(|entry| !hook_is_ours(entry));
        arr.extend(new_entries);
    }
}

/// Merge our hooks into an existing Claude Code settings.json.
/// Preserves all other settings and user hooks.
///
/// No secrets are embedded in the generated hooks — the `am` CLI reads
/// the bearer token from `.env` or `HTTP_BEARER_TOKEN` at runtime.
pub fn merge_claude_hooks(
    existing: Option<&str>,
    project_slug: &str,
    agent_name: &str,
) -> Result<String, SetupError> {
    let mut doc: Value = match existing {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s)?,
        _ => json!({}),
    };

    let obj = doc.as_object_mut().ok_or(SetupError::NotJsonObject)?;
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    let hooks_obj = hooks.as_object_mut().ok_or(SetupError::NotJsonObject)?;

    merge_hook_array(
        hooks_obj,
        "SessionStart",
        build_session_start_hooks(project_slug, agent_name),
    );
    merge_hook_array(
        hooks_obj,
        "PreToolUse",
        build_pre_tool_use_hooks(project_slug),
    );
    merge_hook_array(
        hooks_obj,
        "PostToolUse",
        build_post_tool_use_hooks(project_slug, agent_name),
    );

    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}

// ---------------------------------------------------------------------------
// .gitignore management
// ---------------------------------------------------------------------------

// Atomic `.gitignore` replacement retains the displaced inode beside the
// live file under the no-deletion policy. The newly published ignore file
// must therefore protect its own unpublished/retained transaction artifacts,
// not only the secret config artifacts that prompted the update.
const GITIGNORE_ATOMIC_ARTIFACT_ENTRIES: [&str; 3] = [
    "/..gitignore.*.tmp",
    "/..gitignore.*.bak",
    "/..gitignore.*.replaced",
];

/// Ensure the given entries are present in the .gitignore file.
/// Does not duplicate existing entries.
pub fn ensure_gitignore_entries(
    gitignore_path: &Path,
    entries: &[&str],
) -> Result<bool, SetupError> {
    ensure_setup_parent_dir(gitignore_path, "gitignore file")?;
    validate_setup_file_target(gitignore_path, "gitignore file")?;
    let existing_file = read_setup_file(gitignore_path, "gitignore file")?;
    let existing = existing_file
        .as_ref()
        .map_or_else(String::new, |snapshot| snapshot.content.clone());
    let existing_lines: Vec<&str> = existing.lines().collect();

    let mut new_lines = Vec::new();
    for entry in entries
        .iter()
        .copied()
        .chain(GITIGNORE_ATOMIC_ARTIFACT_ENTRIES)
    {
        if !existing_lines.iter().any(|line| line.trim() == entry) {
            new_lines.push(entry);
        }
    }

    if new_lines.is_empty() {
        return Ok(false);
    }

    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    for line in &new_lines {
        content.push_str(line);
        content.push('\n');
    }

    write_setup_file_atomic(
        gitignore_path,
        content.as_bytes(),
        0o644,
        "gitignore file",
        existing_file.as_ref(),
        false,
    )?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// TOML section merge
// ---------------------------------------------------------------------------

/// Keys the desired HTTP section owns outright, not only the keys present in
/// a particular invocation. If the server switches from stdio to HTTP, or
/// from bearer auth to no-auth, preserving an omitted managed key leaves
/// Codex on a conflicting transport or stale credential and makes setup's
/// status/self-heal loop unable to converge.
const TOML_SETUP_MANAGED_KEYS: [&str; 12] = [
    "url",
    "httpUrl",
    "startup_timeout_sec",
    "http_headers",
    "env_http_headers",
    "bearer_token_env_var",
    "command",
    "args",
    "cwd",
    "env",
    "environment",
    "transport",
];

const TOML_CANONICAL_SERVER_TABLE: &str = "mcp_servers.mcp_agent_mail";
const TOML_ALIAS_SERVER_TABLE: &str = "mcp_servers.\"mcp-agent-mail\"";
const TOML_ALIAS_SERVER_KEY: &str = "mcp-agent-mail";

fn toml_setup_managed_key(key: &str, target_keys: &HashSet<&str>) -> bool {
    target_keys.contains(key) || TOML_SETUP_MANAGED_KEYS.contains(&key)
}

/// Merge or append a TOML section, replacing keys in the target section.
///
/// Codex's canonical spelling is `mcp_agent_mail`; rewrite the quoted hyphen
/// alias when setup encounters it so clients do not retain two server names.
///
/// A parseable document is merged structurally through `toml_edit`, so a
/// managed key is replaced however the client last serialized it: as an
/// inline value, as a standard sub-table such as
/// `[mcp_servers.mcp_agent_mail.http_headers]` (Codex rewrites every server
/// entry in that form on `codex mcp add`/`remove`), or as dotted keys.
/// Unmanaged keys and sub-tables (`tools.*`) survive in place. A document
/// that does not parse, for example one an earlier setup left with a
/// duplicated `http_headers` definition, falls back to a line-oriented merge
/// that also drops descendant tables of managed keys, so a rerun converges
/// on valid TOML instead of corrupting the file again (GH #328). Whatever
/// the path, output that does not parse is an error rather than a write.
fn merge_toml_section(
    existing: Option<&str>,
    section_header: &str,
    key_values: &[(String, String)],
) -> Result<String, SetupError> {
    let merged = match existing {
        Some(text) if !text.trim().is_empty() => {
            merge_toml_section_document(text, section_header, key_values)
                .unwrap_or_else(|| merge_toml_section_lines(text, section_header, key_values))
        }
        _ => {
            // No existing file — create fresh.
            let mut section = section_header.to_string();
            for (key, value) in key_values {
                section.push('\n');
                section.push_str(key);
                section.push_str(" = ");
                section.push_str(value);
            }
            section.push('\n');
            section
        }
    };
    match toml::from_str::<toml::Value>(&merged) {
        Ok(_) => Ok(merged),
        Err(error) => Err(SetupError::Other(toml_merge_refusal(
            section_header,
            existing,
            &error,
        ))),
    }
}

/// Explain why a merged TOML document was not written. When the input was
/// already unparseable outside the managed section, say so: the user has to
/// repair the file, and rerunning setup will not help.
fn toml_merge_refusal(
    section_header: &str,
    existing: Option<&str>,
    error: &toml::de::Error,
) -> String {
    // TOML's Display includes the source line, which can contain a bearer.
    // Even its message may include user-provided keys; report only a known
    // category and numeric location, never config text.
    let safe_error = |error: &toml::de::Error| {
        let category = if error.message().starts_with("duplicate key") {
            "duplicate key"
        } else {
            "syntax error"
        };
        error.span().map_or_else(
            || category.to_string(),
            |span| format!("{category} at bytes {}..{}", span.start, span.end),
        )
    };
    existing
        .and_then(|text| toml::from_str::<toml::Value>(text).err())
        .map_or_else(
            || {
                format!(
                    "refusing to write {section_header}: merged TOML does not parse: {}",
                    safe_error(error)
                )
            },
            |existing_error| {
                format!(
                    "refusing to write {section_header}: the existing config is not valid TOML \
                     outside the section setup manages, so setup cannot repair it \
                     ({}); fix the file by hand and rerun setup",
                    safe_error(&existing_error)
                )
            },
        )
}

/// Split a `[a.b."c-d"]` header into its key path.
fn parse_toml_header_path(section_header: &str) -> Option<Vec<String>> {
    let inner = section_header
        .trim()
        .strip_prefix('[')?
        .strip_suffix(']')?
        .trim();
    let keys = toml_edit::Key::parse(inner).ok()?;
    if keys.is_empty() {
        return None;
    }
    Some(keys.iter().map(|key| key.get().to_string()).collect())
}

/// Structural merge for documents `toml_edit` can parse. Returns `None` when
/// the document, the header, or a managed value does not parse, or when a
/// parent of the target holds a non-table value; the caller then falls back
/// to the line-oriented merge.
fn merge_toml_section_document(
    text: &str,
    section_header: &str,
    key_values: &[(String, String)],
) -> Option<String> {
    use toml_edit::{DocumentMut, Item, Table, TableLike, Value as TomlValue};

    let mut doc: DocumentMut = text.parse().ok()?;
    let target_path = parse_toml_header_path(section_header)?;
    let (target_key, parent_path) = target_path.split_last()?;
    let alias_key = (target_path
        .iter()
        .map(String::as_str)
        .eq(["mcp_servers", "mcp_agent_mail"]))
    .then_some(TOML_ALIAS_SERVER_KEY);

    let mut values = Vec::with_capacity(key_values.len());
    for (key, raw) in key_values {
        let value: TomlValue = raw.parse().ok()?;
        values.push((key.as_str(), value));
    }
    let target_keys: HashSet<&str> = key_values.iter().map(|(k, _)| k.as_str()).collect();

    let mut parent: &mut dyn TableLike = doc.as_table_mut();
    for segment in parent_path {
        let item = parent.entry(segment).or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        });
        parent = item.as_table_like_mut()?;
    }

    // Fold the quoted alias into the canonical entry, then drop it, so the
    // client never retains two server names.
    let alias_entries: Vec<(String, Item)> = alias_key
        .and_then(|alias| parent.remove(alias))
        .and_then(|item| {
            item.as_table_like().map(|table| {
                table
                    .iter()
                    .map(|(key, item)| (key.to_string(), item.clone()))
                    .collect()
            })
        })
        .unwrap_or_default();

    let target_item = parent
        .entry(target_key)
        .or_insert_with(|| Item::Table(Table::new()));
    if target_item.as_table_like().is_none() {
        *target_item = Item::Table(Table::new());
    }
    if let Some(table) = target_item.as_table_mut() {
        table.set_implicit(false);
    }
    let target = target_item.as_table_like_mut()?;

    // Drop every managed key however it was serialized: inline value,
    // standard sub-table, or dotted keys all live under the same entry.
    let stale: Vec<String> = target
        .iter()
        .map(|(key, _)| key.to_string())
        .filter(|key| toml_setup_managed_key(key, &target_keys))
        .collect();
    for key in &stale {
        target.remove(key);
    }
    for (key, item) in alias_entries {
        if !toml_setup_managed_key(&key, &target_keys) && !target.contains_key(&key) {
            target.insert(&key, item);
        }
    }
    for (key, value) in values {
        target.insert(key, Item::Value(value));
    }

    let mut out = doc.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// How a `[header]` relates to the section setup manages.
enum TomlSectionRelation {
    /// The target table itself, in either spelling.
    Target,
    /// A descendant table such as `[target.http_headers]` or
    /// `[target.tools.x]`; carries the first child key.
    Descendant(String),
    Other,
}

fn toml_section_relation(section: &str, section_header: &str) -> TomlSectionRelation {
    // Arrays of tables keep one extra bracket pair after the header strip.
    let section = section.trim().trim_matches(['[', ']']).trim();
    let target = section_header.trim().trim_matches(['[', ']']).trim();
    let mut spellings = vec![target];
    if target == TOML_CANONICAL_SERVER_TABLE {
        spellings.push(TOML_ALIAS_SERVER_TABLE);
    }
    for spelling in spellings {
        if section == spelling {
            return TomlSectionRelation::Target;
        }
        if let Some(rest) = section
            .strip_prefix(spelling)
            .and_then(|rest| rest.strip_prefix('.'))
        {
            return TomlSectionRelation::Descendant(toml_first_key_segment(rest).to_string());
        }
    }
    TomlSectionRelation::Other
}

/// First segment of a dotted key, unquoted. `http_headers.Authorization`
/// yields `http_headers`; `"quoted.name".x` yields `quoted.name`.
fn toml_first_key_segment(key: &str) -> &str {
    let key = key.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = key.strip_prefix(quote) {
            if let Some(end) = rest.find(quote) {
                return &rest[..end];
            }
            return rest;
        }
    }
    key.split('.').next().unwrap_or(key).trim()
}

/// Which part of the document the line-oriented merge is currently reading.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlMergeCursor {
    Other,
    Target,
    DropDescendant,
    KeepDescendant,
}

/// Line-oriented merge for documents `toml_edit` rejects. Keeps every
/// unrelated line verbatim, coalesces both spellings of the target table into
/// one canonical section, drops descendant tables of managed keys (the
/// duplicate `http_headers` shape from GH #328), and re-emits unmanaged
/// descendant tables after the rebuilt target section.
fn merge_toml_section_lines(
    text: &str,
    section_header: &str,
    key_values: &[(String, String)],
) -> String {
    let target_keys: HashSet<&str> = key_values.iter().map(|(k, _)| k.as_str()).collect();
    let canonical_prefix = section_header.trim().trim_matches(['[', ']']).trim();

    let mut merged = Vec::new();
    let mut cursor = TomlMergeCursor::Other;
    let mut saw_target_section = false;
    let mut preserved_target_lines = Vec::new();
    let mut preserved_target_keys = HashSet::new();
    let mut preserved_descendant_lines: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        if let Some(section) = parse_toml_section_header(raw_line) {
            match toml_section_relation(section, section_header) {
                TomlSectionRelation::Target => {
                    cursor = TomlMergeCursor::Target;
                    saw_target_section = true;
                }
                TomlSectionRelation::Descendant(child) => {
                    saw_target_section = true;
                    if toml_setup_managed_key(&child, &target_keys) {
                        cursor = TomlMergeCursor::DropDescendant;
                    } else {
                        cursor = TomlMergeCursor::KeepDescendant;
                        // Re-spell an alias descendant under the canonical
                        // table so the document keeps a single server name.
                        let rewritten = if canonical_prefix == TOML_CANONICAL_SERVER_TABLE {
                            raw_line.replacen(
                                TOML_ALIAS_SERVER_TABLE,
                                TOML_CANONICAL_SERVER_TABLE,
                                1,
                            )
                        } else {
                            raw_line.to_string()
                        };
                        if !preserved_descendant_lines.is_empty()
                            && !preserved_descendant_lines
                                .last()
                                .is_some_and(String::is_empty)
                        {
                            preserved_descendant_lines.push(String::new());
                        }
                        preserved_descendant_lines.push(rewritten);
                    }
                }
                TomlSectionRelation::Other => {
                    cursor = TomlMergeCursor::Other;
                    merged.push(raw_line.to_string());
                }
            }
            continue;
        }

        match cursor {
            TomlMergeCursor::Other => merged.push(raw_line.to_string()),
            TomlMergeCursor::DropDescendant => {}
            TomlMergeCursor::KeepDescendant => {
                preserved_descendant_lines.push(raw_line.to_string());
            }
            TomlMergeCursor::Target => {
                // Coalesce every matching spelling of the target table into
                // one canonical section. Keeping the aliases in place would
                // emit duplicate TOML table headers when both spellings were
                // present. Preserve non-managed settings at most once so a
                // pre-existing alias pair remains parseable after setup.
                let Some((lhs, _)) = raw_line.split_once('=') else {
                    preserved_target_lines.push(raw_line.to_string());
                    continue;
                };
                let key = lhs.trim();
                // A dotted key such as `http_headers.Authorization` belongs
                // to the managed `http_headers` entry.
                let owner = toml_first_key_segment(key);
                if !toml_setup_managed_key(owner, &target_keys)
                    && preserved_target_keys.insert(key.to_string())
                {
                    preserved_target_lines.push(raw_line.to_string());
                }
            }
        }
    }

    while preserved_target_lines
        .last()
        .is_some_and(|line| line.trim().is_empty())
    {
        preserved_target_lines.pop();
    }
    while preserved_descendant_lines
        .last()
        .is_some_and(|line| line.trim().is_empty())
    {
        preserved_descendant_lines.pop();
    }

    if !merged.is_empty() && !merged.last().is_some_and(String::is_empty) {
        merged.push(String::new());
    }
    merged.push(section_header.to_string());
    if saw_target_section {
        merged.extend(preserved_target_lines);
    }
    merged.extend(key_values.iter().map(|(k, v)| format!("{k} = {v}")));
    if !preserved_descendant_lines.is_empty() {
        merged.push(String::new());
        merged.extend(preserved_descendant_lines);
    }

    let mut out = merged.join("\n");
    if text.ends_with('\n') || !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn strip_toml_inline_comment(line: &str) -> &str {
    let mut in_quote = None;
    let mut escape = false;

    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match in_quote {
            Some('"') => {
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_quote = None;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    in_quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => in_quote = Some(ch),
                '#' => return line[..idx].trim_end(),
                _ => {}
            },
            Some(_) => {}
        }
    }

    line.trim_end()
}

fn parse_toml_section_header(line: &str) -> Option<&str> {
    let line = strip_toml_inline_comment(line).trim();
    line.strip_prefix('[')?.strip_suffix(']')
}

// ---------------------------------------------------------------------------
// Per-agent config generation
// ---------------------------------------------------------------------------

/// Build the standard MCP server JSON value for HTTP agents.
///
/// When `token` is empty (e.g. `am serve-http --no-auth`), no `Authorization`
/// header is emitted at all — never write a `Bearer ` header with no/blank
/// credential into a project-tracked config (security issue #148).
fn standard_http_server_value(url: &str, token: &str) -> Value {
    if token.is_empty() {
        json!({
            "type": "http",
            "url": url
        })
    } else {
        json!({
            "type": "http",
            "url": url,
            "headers": {
                "Authorization": format!("Bearer {token}")
            }
        })
    }
}

fn omp_http_server_value(url: &str, token: &str) -> Value {
    let mut value = standard_http_server_value(url, token);
    value
        .as_object_mut()
        .expect("standard HTTP server values are JSON objects")
        .insert("enabled".to_string(), Value::Bool(true));
    value
}

/// Build the `headers` object for an MCP server entry, omitting the
/// `Authorization` header entirely when `token` is empty (issue #148).
fn auth_headers_value(token: &str) -> Value {
    if token.is_empty() {
        json!({})
    } else {
        json!({ "Authorization": format!("Bearer {token}") })
    }
}

const CODEX_STATUS_STARTUP_TIMEOUT_SECS: u64 = 30;

/// Helper: create a simple project-local JSON merge action.
fn project_local_action(
    platform: AgentPlatform,
    pdir: &Path,
    filename: &str,
    servers_key: &'static str,
    server_value: Value,
    description: &str,
) -> ConfigAction {
    ConfigAction {
        platform,
        file_path: pdir.join(filename),
        description: description.into(),
        content: ConfigContent::JsonMerge {
            servers_key,
            server_name: "mcp-agent-mail",
            server_value,
            reconcile_omp_user_runtime_lists: false,
        },
        permissions: 0o600,
        backup: true,
    }
}

/// Return the absolute active OMP user-level MCP config path represented by setup parameters.
///
/// This is also the cross-file authority for project-only status: OMP applies
/// its top-level `disabledServers` list to project MCP entries.
///
/// # Errors
///
/// Returns an error rather than treating a literal `~` or another relative
/// path as a filesystem authority. OMP setup files can contain bearer tokens,
/// so a caller must never redirect an unresolved home into its working tree.
pub fn omp_active_user_config_path(params: &SetupParams) -> Result<PathBuf, SetupError> {
    let path = if let Some(path) = &params.omp_user_config_path_override {
        path.clone()
    } else if let Some(home) = &params.home_dir_override {
        require_absolute_omp_home_dir(Some(home.clone()))?
            .join(".omp")
            .join("agent")
            .join("mcp.json")
    } else {
        omp_config_paths_from_env()?
            .ok_or_else(|| {
                SetupError::Other(
                    "cannot resolve the active OMP user config from the live environment"
                        .to_string(),
                )
            })?
            .user_mcp_config
    };
    if !omp_path_is_absolute_and_traversal_free(&path) {
        return Err(SetupError::Other(
            "OMP active-profile user config must be an absolute, traversal-free path".to_string(),
        ));
    }
    Ok(path)
}

fn omp_active_user_secondary_config_path(params: &SetupParams) -> Result<PathBuf, SetupError> {
    Ok(omp_active_user_config_path(params)?
        .parent()
        .ok_or_else(|| {
            SetupError::Other("OMP active-profile user config has no parent directory".to_string())
        })?
        .join(".mcp.json"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OmpMcpAuthorityFormat {
    Native,
    StandardJson,
    CodexToml,
    OpenCodeJsonc,
    VsCodeJson,
    Standalone,
    Unsupported,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OmpMcpAuthorityProvider {
    Native,
    Extension,
    ClaudeProject,
    ClaudeUser,
    Codex,
    Gemini,
    OpenCode,
    Cursor,
    Windsurf,
    VsCode,
    Standalone,
}

struct OmpMcpAuthoritySource {
    path: PathBuf,
    format: OmpMcpAuthorityFormat,
    provider: OmpMcpAuthorityProvider,
    project_level: bool,
    // Linked npm packages are read through a verified canonical directory,
    // while OMP expands their runtime paths using the installation spelling.
    extension_root: Option<PathBuf>,
}

fn push_omp_mcp_authority_source(
    sources: &mut Vec<OmpMcpAuthoritySource>,
    path: PathBuf,
    format: OmpMcpAuthorityFormat,
    provider: OmpMcpAuthorityProvider,
    project_level: bool,
) {
    if sources.iter().any(|existing| {
        existing.path == path
            && existing.format == format
            && existing.provider == provider
            && existing.project_level == project_level
    }) {
        return;
    }
    sources.push(OmpMcpAuthoritySource {
        path,
        format,
        provider,
        project_level,
        extension_root: None,
    });
}

fn omp_provider_home(params: &SetupParams) -> Option<PathBuf> {
    require_absolute_omp_home_dir(
        params
            .home_dir_override
            .clone()
            .or_else(home_dir_for_omp_setup),
    )
    .ok()
}

fn claude_user_base(cwd: &Path, home: &Path) -> Result<(PathBuf, PathBuf), PathBuf> {
    if let Some(raw_override) = os_env_value_for_setup("CLAUDE_CONFIG_DIR") {
        let Some(override_path) = raw_override.to_str() else {
            return Err(PathBuf::from(raw_override));
        };
        let override_path = override_path.trim();
        if !override_path.is_empty() {
            let unresolved = PathBuf::from(override_path);
            let config_dir =
                resolve_omp_agent_dir_override(cwd, override_path).map_err(|_| unresolved)?;
            return Ok((config_dir.join(".claude.json"), config_dir));
        }
    }
    Ok((home.join(".claude.json"), home.join(".claude")))
}

#[allow(clippy::too_many_lines)]
fn omp_mcp_authority_sources(
    params: &SetupParams,
    extension_sources: Vec<OmpMcpAuthoritySource>,
    switches: OmpProviderSwitches<'_>,
) -> Vec<OmpMcpAuthoritySource> {
    use OmpMcpAuthorityFormat::{
        CodexToml, Native, OpenCodeJsonc, Standalone, StandardJson, Unsupported, VsCodeJson,
    };
    use OmpMcpAuthorityProvider::{
        ClaudeProject, ClaudeUser, Codex, Cursor, Gemini, Native as NativeProvider, OpenCode,
        Standalone as StandaloneProvider, VsCode, Windsurf,
    };

    let project = &params.project_dir;
    let mut sources = Vec::new();

    // Native provider, priority 100. Every file contributes; first key wins.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".omp/mcp.json"),
        Native,
        NativeProvider,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".omp/.mcp.json"),
        Native,
        NativeProvider,
        true,
    );
    if let Ok(path) = omp_active_user_config_path(params) {
        push_omp_mcp_authority_source(&mut sources, path, Native, NativeProvider, false);
    }
    if let Ok(path) = omp_active_user_secondary_config_path(params) {
        push_omp_mcp_authority_source(&mut sources, path, Native, NativeProvider, false);
    }

    // Configured extension packages have priority 90, below every native
    // source and above imported tool providers. Their settings provenance
    // decides whether the project-config switch suppresses their MCP entries.
    sources.extend(extension_sources);

    // Stable imported tool providers, in descending provider priority.
    let provider_home = omp_provider_home(params);

    // Claude, priority 80: first non-empty project alternative, then first
    // non-empty user alternative.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".claude/.mcp.json"),
        StandardJson,
        ClaudeProject,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".claude/mcp.json"),
        StandardJson,
        ClaudeProject,
        true,
    );
    if let Some(home) = &provider_home {
        match claude_user_base(&params.project_dir, home) {
            Ok((claude_json, claude_dir)) => {
                push_omp_mcp_authority_source(
                    &mut sources,
                    claude_json,
                    StandardJson,
                    ClaudeUser,
                    false,
                );
                push_omp_mcp_authority_source(
                    &mut sources,
                    claude_dir.join("mcp.json"),
                    StandardJson,
                    ClaudeUser,
                    false,
                );
            }
            Err(path) => {
                push_omp_mcp_authority_source(&mut sources, path, Unsupported, ClaudeUser, false);
            }
        }
    } else {
        push_omp_mcp_authority_source(
            &mut sources,
            project.join("<unresolved-claude-user-home>"),
            Unsupported,
            ClaudeUser,
            false,
        );
    }

    // Codex priority 70.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".codex/config.toml"),
        CodexToml,
        Codex,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        provider_home.as_ref().map_or_else(
            || project.join("<unresolved-codex-user-home>"),
            |home| home.join(".codex/config.toml"),
        ),
        if provider_home.is_some() {
            CodexToml
        } else {
            Unsupported
        },
        Codex,
        false,
    );

    // Gemini priority 60.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".gemini/settings.json"),
        StandardJson,
        Gemini,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        provider_home.as_ref().map_or_else(
            || project.join("<unresolved-gemini-user-home>"),
            |home| home.join(".gemini/settings.json"),
        ),
        if provider_home.is_some() {
            StandardJson
        } else {
            Unsupported
        },
        Gemini,
        false,
    );

    // OpenCode priority 55. Its provider deep-merges these low-to-high.
    if let Some(home) = &provider_home {
        for path in [
            home.join(".config/opencode/opencode.json"),
            home.join(".config/opencode/opencode.jsonc"),
        ] {
            push_omp_mcp_authority_source(&mut sources, path, OpenCodeJsonc, OpenCode, false);
        }
    } else {
        push_omp_mcp_authority_source(
            &mut sources,
            project.join("<unresolved-opencode-user-home>"),
            Unsupported,
            OpenCode,
            false,
        );
    }
    for path in [
        project.join("opencode.json"),
        project.join("opencode.jsonc"),
        project.join(".opencode/opencode.json"),
        project.join(".opencode/opencode.jsonc"),
    ] {
        push_omp_mcp_authority_source(&mut sources, path, OpenCodeJsonc, OpenCode, true);
    }

    // Cursor and Windsurf both have priority 50; Cursor registers first.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".cursor/mcp.json"),
        StandardJson,
        Cursor,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        provider_home.as_ref().map_or_else(
            || project.join("<unresolved-cursor-user-home>"),
            |home| home.join(".cursor/mcp.json"),
        ),
        if provider_home.is_some() {
            StandardJson
        } else {
            Unsupported
        },
        Cursor,
        false,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".windsurf/mcp_config.json"),
        StandardJson,
        Windsurf,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        provider_home.as_ref().map_or_else(
            || project.join("<unresolved-windsurf-user-home>"),
            |home| home.join(".codeium/windsurf/mcp_config.json"),
        ),
        if provider_home.is_some() {
            StandardJson
        } else {
            Unsupported
        },
        Windsurf,
        false,
    );

    // VS Code priority 20 (project-only), then standalone root priority 5.
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".vscode/mcp.json"),
        VsCodeJson,
        VsCode,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        project.join("mcp.json"),
        Standalone,
        StandaloneProvider,
        true,
    );
    push_omp_mcp_authority_source(
        &mut sources,
        project.join(".mcp.json"),
        Standalone,
        StandaloneProvider,
        true,
    );

    sources.retain(|source| {
        let id = match source.provider {
            NativeProvider => "native",
            OmpMcpAuthorityProvider::Extension => "omp-plugins",
            ClaudeProject | ClaudeUser => "claude",
            Codex => "codex",
            Gemini => "gemini",
            OpenCode => "opencode",
            Cursor => "cursor",
            Windsurf => "windsurf",
            VsCode => "vscode",
            StandaloneProvider => "mcp-json",
        };
        switches.allows(id)
            && (source.project_level
                || matches!(
                    source.provider,
                    NativeProvider | OmpMcpAuthorityProvider::Extension
                )
                || switches.foreign_user_enabled(id))
    });
    sources
}

/// Return OMP's persistent MCP discovery inputs, retaining provider load order.
///
/// Setup writes only the canonical native `mcp.json` files. Native `.mcp.json`
/// siblings, configured extension packages, imported-tool files, and project-root
/// fallbacks remain read-only runtime authorities. Settings and manifests that
/// select extension packages are also included, even when a deciding file is
/// absent, so cache validation follows the same authority as status.
#[must_use]
pub fn omp_mcp_authority_paths(params: &SetupParams) -> Vec<PathBuf> {
    let settings = inspect_omp_settings_authority(params);
    let extensions = inspect_omp_configured_extensions(params, &settings);
    let mut paths = Vec::new();
    if let Ok(switches) = settings.provider_switches() {
        for source in omp_mcp_authority_sources(params, extensions.sources, switches) {
            if source.format != OmpMcpAuthorityFormat::Unsupported && !paths.contains(&source.path)
            {
                paths.push(source.path);
            }
        }
    }
    for observation in settings.observations.iter().chain(&extensions.observations) {
        let path = PathBuf::from(&observation.path);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

fn omp_active_user_settings_paths(params: &SetupParams) -> Result<(PathBuf, PathBuf), SetupError> {
    let user_config = omp_active_user_config_path(params)?;
    let agent_dir = user_config.parent().ok_or_else(|| {
        SetupError::Other("OMP active-profile user config has no parent directory".to_string())
    })?;
    Ok((agent_dir.join("config.yml"), agent_dir.join("config.yaml")))
}

fn omp_project_settings_paths(params: &SetupParams) -> Vec<PathBuf> {
    omp_project_settings_sources(params)
        .into_iter()
        .map(|source| source.path)
        .collect()
}

/// Return every settings file whose current bytes can decide whether OMP loads
/// project MCP configuration for these setup parameters.
///
/// OMP prefers the active profile's `config.yml` over `config.yaml`; the
/// fallback path is relevant only while the preferred path is absent. If both
/// YAML files are absent, OMP's legacy `settings.json` and `agent.db`
/// migration inputs are authorities until a main YAML file exists. Every
/// registered persistent project-settings provider follows in OMP's merge
/// order, then the ordered `PI_CONFIG_FILES` overlays.
#[must_use]
pub fn omp_settings_authority_paths(params: &SetupParams) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok((preferred_settings, fallback_settings)) = omp_active_user_settings_paths(params) {
        paths.push(preferred_settings.clone());
        if preferred_settings
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            paths.push(fallback_settings.clone());
            if fallback_settings
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                && let Some(agent_dir) = preferred_settings.parent()
            {
                paths.push(agent_dir.join("settings.json"));
                paths.push(agent_dir.join("agent.db"));
            }
        }
    }
    paths.extend(omp_project_settings_paths(params));
    paths.extend(params.omp_settings_overlay_paths.iter().cloned());
    paths
}

impl AgentPlatform {
    /// Generate config file actions for this platform.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn config_actions(self, params: &SetupParams) -> Vec<ConfigAction> {
        // `ConfigAction` and `write_config_atomic` are public because the CLI's
        // repair/fingerprint surfaces consume them directly. Do not hand a
        // caller even the project bearer action until OMP's active-user
        // authority is known: otherwise a caller could bypass `run_setup`'s
        // preflight and write a token while a named/custom profile remains
        // unresolved.
        if self == Self::Omp && omp_active_user_config_path(params).is_err() {
            return Vec::new();
        }
        let url = params.server_url();
        let token = &params.token;
        let pdir = &params.project_dir;
        let home = params
            .home_dir_override
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("~"));

        match self {
            Self::Claude => self.claude_actions(params, &url, token, pdir, &home),
            Self::Cursor => self.cursor_actions(params, &url, token, pdir, &home),
            Self::Cline => vec![project_local_action(
                self,
                pdir,
                "cline.mcp.json",
                "mcpServers",
                standard_http_server_value(&url, token),
                "Cline project-local MCP config",
            )],
            Self::Windsurf => vec![project_local_action(
                self,
                pdir,
                "windsurf.mcp.json",
                "mcpServers",
                standard_http_server_value(&url, token),
                "Windsurf project-local MCP config",
            )],
            Self::Codex => {
                let mut key_values = vec![
                    ("url".into(), format!("\"{url}\"")),
                    (
                        "startup_timeout_sec".into(),
                        CODEX_STATUS_STARTUP_TIMEOUT_SECS.to_string(),
                    ),
                ];
                if !token.is_empty() {
                    key_values.push((
                        "http_headers".into(),
                        format!("{{ Authorization = \"Bearer {token}\" }}"),
                    ));
                }
                vec![ConfigAction {
                    platform: self,
                    file_path: home.join(".codex").join("config.toml"),
                    description: "Codex CLI TOML config (~/.codex/config.toml)".into(),
                    content: ConfigContent::TomlSection {
                        section_header: "[mcp_servers.mcp_agent_mail]".into(),
                        key_values,
                    },
                    permissions: 0o600,
                    backup: true,
                }]
            }
            Self::Gemini => self.gemini_actions(params, &url, token, pdir, &home),
            Self::Omp => self.omp_actions(params, &url, token, pdir),
            Self::Antigravity => self.antigravity_actions(params, &url, token, pdir, &home),
            Self::OpenCode => vec![project_local_action(
                self,
                pdir,
                "opencode.json",
                "mcp",
                json!({
                    "type": "remote",
                    "url": url,
                    "headers": auth_headers_value(token),
                    "enabled": true
                }),
                "OpenCode project-local MCP config",
            )],
            Self::FactoryDroid => self.factory_actions(params, &url, token, pdir, &home),
            Self::GithubCopilot => vec![ConfigAction {
                platform: self,
                file_path: pdir.join(".vscode").join("mcp.json"),
                description: "GitHub Copilot MCP config".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "servers",
                    server_name: "mcp-agent-mail",
                    server_value: standard_http_server_value(&url, token),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o600,
                backup: true,
            }],
        }
    }

    fn claude_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
        home: &Path,
    ) -> Vec<ConfigAction> {
        // GH#168: Claude Code v2.x reads MCP servers ONLY from `~/.claude.json`
        // (top-level `mcpServers` = user scope; `projects.<abs>.mcpServers` =
        // local/per-project scope) and project `.mcp.json` — NEVER from
        // `settings.json`/`settings.local.json` (those are hooks/permissions).
        // Writing the old location left every fresh `claude` instance with zero
        // Agent Mail tools. Mirror `claude mcp add`: local scope per-project +
        // user scope top-level, both in the active profile's `.claude.json`.
        // The shared secret-write guard protects profiles inside a Git tree.
        // CLAUDE_CONFIG_DIR relocates both user and local MCP scopes. Never
        // configure a different profile when the requested authority is invalid.
        let Ok((claude_json, _)) =
            claude_user_base(&std::env::current_dir().unwrap_or_default(), home)
        else {
            return Vec::new();
        };
        let project_key = pdir.to_string_lossy().into_owned();
        let mut actions = vec![ConfigAction {
            platform: self,
            file_path: claude_json.clone(),
            description: "Claude Code project-local MCP config (active profile; secrets)".into(),
            content: ConfigContent::ClaudeLocalScopeMcp {
                project_path: project_key,
                server_name: "mcp-agent-mail",
                server_value: standard_http_server_value(url, token),
            },
            permissions: 0o600,
            backup: true,
        }];
        if !params.skip_user_config {
            actions.push(ConfigAction {
                platform: self,
                file_path: claude_json,
                description: "Claude Code user-level MCP config (active profile mcpServers)".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: standard_http_server_value(url, token),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o600,
                backup: true,
            });
        }

        if !params.skip_hooks {
            actions.push(ConfigAction {
                platform: self,
                file_path: pdir.join(".claude").join("settings.json"),
                description: "Claude Code hooks (git-tracked)".into(),
                content: ConfigContent::HooksMerge {
                    project_slug: params.project_slug.clone(),
                    agent_name: params.agent_name.clone(),
                },
                permissions: 0o644,
                backup: true,
            });
        }

        actions
    }

    fn cursor_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
        home: &Path,
    ) -> Vec<ConfigAction> {
        let mut actions = vec![project_local_action(
            self,
            pdir,
            "cursor.mcp.json",
            "mcpServers",
            standard_http_server_value(url, token),
            "Cursor project-local MCP config",
        )];
        if !params.skip_user_config {
            actions.push(ConfigAction {
                platform: self,
                file_path: home.join(".cursor").join("mcp.json"),
                description: "Cursor user-level MCP config".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: json!({ "type": "http", "url": url }),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o644,
                backup: true,
            });
        }
        actions
    }

    fn gemini_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
        home: &Path,
    ) -> Vec<ConfigAction> {
        let mut actions = vec![project_local_action(
            self,
            pdir,
            "gemini.mcp.json",
            "mcpServers",
            json!({
                "httpUrl": url,
                "headers": auth_headers_value(token)
            }),
            "Gemini CLI project-local MCP config",
        )];
        if !params.skip_user_config {
            actions.push(ConfigAction {
                platform: self,
                file_path: home.join(".gemini").join("settings.json"),
                description: "Gemini CLI user-level MCP config".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: json!({ "httpUrl": url }),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o644,
                backup: true,
            });
        }
        actions
    }

    /// OMP-native MCP config actions.
    ///
    /// OMP loads both project `.omp/mcp.json` and the active profile's user
    /// config. The project file is therefore the profile-independent setup
    /// surface; the active-profile user file is also refreshed unless the
    /// caller requests project-local configuration only.
    fn omp_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
    ) -> Vec<ConfigAction> {
        let mut actions = vec![self.omp_project_action(url, token, pdir)];
        if !params.skip_user_config
            && let Ok(file_path) = omp_active_user_config_path(params)
        {
            actions.push(ConfigAction {
                platform: self,
                file_path,
                description: "Oh My Pi (OMP) active-profile MCP config".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: omp_http_server_value(url, token),
                    reconcile_omp_user_runtime_lists: true,
                },
                permissions: 0o600,
                backup: true,
            });
        }
        actions
    }

    fn omp_project_action(self, url: &str, token: &str, pdir: &Path) -> ConfigAction {
        project_local_action(
            self,
            pdir,
            ".omp/mcp.json",
            "mcpServers",
            omp_http_server_value(url, token),
            "Oh My Pi (OMP) project-local MCP config",
        )
    }

    /// Antigravity (`agy`) MCP config actions.
    ///
    /// agy is the successor to the retired Gemini CLI and consumes the
    /// gemini-compatible `mcpServers` schema, but from a DIFFERENT file:
    /// the canonical user-level path is `~/.gemini/config/mcp_config.json`
    /// (NOT Gemini's `~/.gemini/settings.json`). This was verified empirically
    /// by stracing the live agy 1.0.7 binary, which opens
    /// `~/.gemini/config/mcp_config.json` at session start and spawns the
    /// configured stdio `command`. The current CLI's HTTP form uses
    /// `serverUrl` + `headers` (verified against agy 1.2.7).
    ///
    /// Token safety (issue #148): the user-level `mcp_config.json` carries NO
    /// bearer token; only the project-local `agy.mcp.json` embeds the
    /// `Authorization` header, and that file is force-added to `.gitignore`
    /// via `project_local_secret_files()`.
    fn antigravity_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
        home: &Path,
    ) -> Vec<ConfigAction> {
        let mut actions = vec![project_local_action(
            self,
            pdir,
            "agy.mcp.json",
            "mcpServers",
            json!({
                "serverUrl": url,
                "headers": auth_headers_value(token)
            }),
            "Antigravity (agy) project-local MCP config",
        )];
        if !params.skip_user_config {
            actions.push(ConfigAction {
                platform: self,
                file_path: home.join(".gemini").join("config").join("mcp_config.json"),
                description: "Antigravity (agy) user-level MCP config \
                              (~/.gemini/config/mcp_config.json)"
                    .into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: json!({ "serverUrl": url }),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o644,
                backup: true,
            });
        }
        actions
    }

    fn factory_actions(
        self,
        params: &SetupParams,
        url: &str,
        token: &str,
        pdir: &Path,
        home: &Path,
    ) -> Vec<ConfigAction> {
        let mut actions = vec![project_local_action(
            self,
            pdir,
            "factory.mcp.json",
            "mcpServers",
            json!({
                "url": url,
                "headers": auth_headers_value(token)
            }),
            "Factory Droid project-local MCP config",
        )];
        if !params.skip_user_config {
            actions.push(ConfigAction {
                platform: self,
                file_path: home.join(".factory").join("mcp.json"),
                description: "Factory Droid user-level MCP config".into(),
                content: ConfigContent::JsonMerge {
                    servers_key: "mcpServers",
                    server_name: "mcp-agent-mail",
                    server_value: json!({ "url": url }),
                    reconcile_omp_user_runtime_lists: false,
                },
                permissions: 0o644,
                backup: true,
            });
        }
        actions
    }
}

// ---------------------------------------------------------------------------
// Atomic file writes
// ---------------------------------------------------------------------------

// Agent configuration files are control-plane inputs, not bulk data. Bound
// every setup read both before and during I/O so an untrusted sparse or growing
// file cannot force setup/status to allocate without limit.
const SETUP_CONFIG_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;

type SetupArtifactCheck<'a> = &'a dyn Fn(&Path) -> Result<(), SetupError>;

fn setup_metadata_is_link_like(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn invalid_setup_path(label: &str, path: &Path, reason: impl fmt::Display) -> SetupError {
    SetupError::Other(format!("{label} {}: {}", reason, path.display()))
}

fn ensure_no_parent_traversal(path: &Path, label: &str) -> Result<(), SetupError> {
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(invalid_setup_path(
            label,
            path,
            "must not contain parent traversal",
        ));
    }
    Ok(())
}

fn check_setup_real_directory(
    path: &Path,
    label: &str,
    create_missing: bool,
) -> Result<bool, SetupError> {
    ensure_no_parent_traversal(path, label)?;

    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            std::path::Component::RootDir => current.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => unreachable!("parent traversal checked above"),
            std::path::Component::Normal(segment) => {
                current.push(segment);
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        let link_like = setup_metadata_is_link_like(&metadata);
                        if link_like && crate::disk::is_trusted_system_directory_alias(&current) {
                            continue;
                        }
                        if link_like {
                            return Err(invalid_setup_path(
                                label,
                                &current,
                                "must not traverse symlinked directories or reparse-point directories",
                            ));
                        }
                        if !metadata.file_type().is_dir() {
                            return Err(invalid_setup_path(
                                label,
                                &current,
                                "expected directory component",
                            ));
                        }
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound && create_missing =>
                    {
                        std::fs::create_dir(&current)?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(false);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(true)
}

fn ensure_setup_real_directory(path: &Path, label: &str) -> Result<(), SetupError> {
    let present = check_setup_real_directory(path, label, true)?;
    debug_assert!(present, "create-missing directory walk must end present");
    Ok(())
}

fn validate_setup_real_directory(path: &Path, label: &str) -> Result<(), SetupError> {
    if check_setup_real_directory(path, label, false)? {
        Ok(())
    } else {
        Err(invalid_setup_path(
            label,
            path,
            "directory component does not exist",
        ))
    }
}

fn ensure_setup_parent_dir(path: &Path, label: &str) -> Result<(), SetupError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    ensure_setup_real_directory(parent, label)
}

fn validate_setup_file_target(path: &Path, label: &str) -> Result<(), SetupError> {
    ensure_no_parent_traversal(path, label)?;
    if path.file_name().is_none_or(std::ffi::OsStr::is_empty) {
        return Err(invalid_setup_path(label, path, "must name a file"));
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let link_like = setup_metadata_is_link_like(&metadata);
            if link_like {
                return Err(invalid_setup_path(
                    label,
                    path,
                    "must not be a symlink or reparse point",
                ));
            }
            if !metadata.file_type().is_file() {
                return Err(invalid_setup_path(label, path, "must be a file path"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn setup_new_file_options(permissions: u32) -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(permissions)
            .custom_flags(nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW);
    }
    options
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
struct SetupDirectoryAuthority {
    fd: std::os::fd::OwnedFd,
}

#[cfg(windows)]
struct SetupDirectoryAuthority {
    dir: cap_std::fs::Dir,
    _ancestors: Vec<cap_std::fs::Dir>,
    path: PathBuf,
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
struct SetupDirectoryAuthority;

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn setup_directory_authority_path(path: &Path) -> PathBuf {
    #[cfg(target_vendor = "apple")]
    {
        for (alias, canonical) in [
            (Path::new("/var"), Path::new("/private/var")),
            (Path::new("/tmp"), Path::new("/private/tmp")),
            (Path::new("/etc"), Path::new("/private/etc")),
        ] {
            if path.starts_with(alias) && crate::disk::is_trusted_system_directory_alias(alias) {
                return canonical.join(path.strip_prefix(alias).unwrap_or_else(|_| Path::new("")));
            }
        }
    }
    path.to_path_buf()
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn open_setup_directory_authority(path: &Path) -> std::io::Result<SetupDirectoryAuthority> {
    use rustix::fs::{CWD, Mode, OFlags, openat};

    let path = setup_directory_authority_path(path);
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let anchor = if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    };
    let mut fd = openat(CWD, anchor, flags, Mode::empty()).map_err(std::io::Error::from)?;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsupported Unix setup path prefix in {}", path.display()),
                ));
            }
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("parent traversal in setup directory {}", path.display()),
                ));
            }
            std::path::Component::Normal(segment) => {
                fd = openat(&fd, segment, flags, Mode::empty()).map_err(std::io::Error::from)?;
            }
        }
    }
    Ok(SetupDirectoryAuthority { fd })
}

#[cfg(windows)]
fn open_setup_directory_authority(path: &Path) -> std::io::Result<SetupDirectoryAuthority> {
    use cap_fs_ext::DirExt as _;

    let absolute = std::path::absolute(path)?;
    if !absolute.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Windows setup directory authority must be absolute: {}",
                absolute.display()
            ),
        ));
    }

    let mut anchor = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
            std::path::Component::RootDir => anchor.push(component.as_os_str()),
            _ => break,
        }
    }
    if anchor.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Windows setup directory authority has no rooted anchor: {}",
                absolute.display()
            ),
        ));
    }

    let mut current = cap_std::fs::Dir::open_ambient_dir(&anchor, cap_std::ambient_authority())?;
    let mut ancestors = Vec::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "parent traversal in Windows setup directory {}",
                        absolute.display()
                    ),
                ));
            }
            std::path::Component::Normal(segment) => {
                let next = current.open_dir_nofollow(segment)?;
                ancestors.push(current);
                current = next;
            }
        }
    }

    Ok(SetupDirectoryAuthority {
        dir: current,
        _ancestors: ancestors,
        path: absolute,
    })
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn open_setup_directory_authority(path: &Path) -> std::io::Result<SetupDirectoryAuthority> {
    let _ = path;
    Ok(SetupDirectoryAuthority)
}

#[derive(Debug)]
struct SetupFileSnapshot {
    content: String,
    permissions: u32,
    recorded_mode: u32,
    link_count: u64,
    // Keep the observed Unix inode alive until its transaction finishes.
    // Windows publication instead reacquires exclusive validated flush handles;
    // retaining these read handles would prevent that exclusive acquisition.
    #[cfg(unix)]
    _file: std::fs::File,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    device: u64,
    #[cfg(windows)]
    inode: u64,
}

fn snapshot_open_setup_file(
    mut file: std::fs::File,
    path: &Path,
    label: &str,
) -> Result<SetupFileSnapshot, SetupError> {
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(invalid_setup_path(label, path, "must be a regular file"));
    }

    #[cfg(unix)]
    let link_count = {
        use std::os::unix::fs::MetadataExt as _;

        metadata.nlink()
    };
    #[cfg(windows)]
    let link_count = cap_fs_ext::MetadataExt::nlink(&metadata);
    #[cfg(not(any(unix, windows)))]
    let link_count = 1;
    if metadata.len() > SETUP_CONFIG_FILE_MAX_BYTES {
        return Err(invalid_setup_path(
            label,
            path,
            format!(
                "is {} bytes, exceeding the {}-byte setup config limit",
                metadata.len(),
                SETUP_CONFIG_FILE_MAX_BYTES
            ),
        ));
    }

    let mut bytes =
        Vec::with_capacity(usize::try_from(metadata.len().min(64 * 1024)).unwrap_or(64 * 1024));
    Read::by_ref(&mut file)
        .take(SETUP_CONFIG_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SETUP_CONFIG_FILE_MAX_BYTES {
        return Err(invalid_setup_path(
            label,
            path,
            "grew beyond the setup config size limit during read",
        ));
    }
    let content = String::from_utf8(bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label} {} is not valid UTF-8: {error}", path.display()),
        )
    })?;

    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let permissions = 0o777;

    Ok(SetupFileSnapshot {
        content,
        permissions,
        recorded_mode: {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                metadata.permissions().mode()
            }
            #[cfg(not(unix))]
            {
                if metadata.permissions().readonly() {
                    0o444
                } else {
                    0o644
                }
            }
        },
        link_count,
        #[cfg(unix)]
        _file: file,
        #[cfg(unix)]
        device: {
            use std::os::unix::fs::MetadataExt as _;
            metadata.dev()
        },
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt as _;
            metadata.ino()
        },
        #[cfg(windows)]
        device: cap_fs_ext::MetadataExt::dev(&metadata),
        #[cfg(windows)]
        inode: cap_fs_ext::MetadataExt::ino(&metadata),
    })
}

fn read_setup_file_with_authority(
    path: &Path,
    label: &str,
    authority: Option<&SetupDirectoryAuthority>,
) -> Result<Option<SetupFileSnapshot>, SetupError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    {
        let owned_authority;
        let authority = if let Some(authority) = authority {
            authority
        } else {
            if !parent.as_os_str().is_empty() && !check_setup_real_directory(parent, label, false)?
            {
                return Ok(None);
            }
            owned_authority = open_setup_directory_authority(parent)?;
            &owned_authority
        };
        revalidate_setup_directory_authority(parent, authority)?;
        let file_name = path
            .file_name()
            .ok_or_else(|| invalid_setup_path(label, path, "must name a file"))?;
        snapshot_setup_authority_leaf(authority, file_name, path, label)
    }

    #[cfg(windows)]
    {
        let owned_authority;
        let authority = if let Some(authority) = authority {
            authority
        } else {
            if !parent.as_os_str().is_empty() && !check_setup_real_directory(parent, label, false)?
            {
                return Ok(None);
            }
            owned_authority = open_setup_directory_authority(parent)?;
            &owned_authority
        };
        revalidate_setup_directory_authority(parent, authority)?;
        let file_name = path
            .file_name()
            .ok_or_else(|| invalid_setup_path(label, path, "must name a file"))?;
        snapshot_setup_authority_leaf(authority, file_name, path, label)
    }

    #[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
    {
        let _ = authority;
        if !parent.as_os_str().is_empty() && !check_setup_real_directory(parent, label, false)? {
            return Ok(None);
        }
        let file = match crate::disk::open_regular_file_no_follow(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        snapshot_open_setup_file(file, path, label).map(Some)
    }
}

fn read_setup_file(path: &Path, label: &str) -> Result<Option<SetupFileSnapshot>, SetupError> {
    read_setup_file_with_authority(path, label, None)
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn create_unique_setup_file(
    parent: &Path,
    file_name: &str,
    suffix: &str,
    permissions: u32,
) -> Result<(PathBuf, std::fs::File), SetupError> {
    let pid = std::process::id();
    let now = crate::timestamps::now_micros();
    for attempt in 0..1024 {
        let candidate = parent.join(format!(".{file_name}.{pid}.{now}.{attempt}.{suffix}"));
        match setup_new_file_options(permissions).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(SetupError::Other(format!(
        "could not create unique temporary setup file next to {}",
        parent.display()
    )))
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn create_unique_setup_file_at(
    authority: &SetupDirectoryAuthority,
    file_name: &str,
    suffix: &str,
    permissions: u32,
) -> Result<(String, std::fs::File), SetupError> {
    use rustix::fs::{Mode, OFlags, RawMode, fchmod, openat};

    // `RawMode` is `u32` on Linux but `u16` on Apple targets (libc `mode_t`),
    // so the caller's `u32` permission bits are narrowed explicitly. Setup
    // permissions are always <= 0o7777 and therefore lossless under this cast.
    #[allow(clippy::unnecessary_cast, clippy::cast_possible_truncation)]
    let raw_mode = permissions as RawMode;
    let pid = std::process::id();
    let now = crate::timestamps::now_micros();
    for attempt in 0..1024 {
        let candidate = format!(".{file_name}.{pid}.{now}.{attempt}.{suffix}");
        match openat(
            &authority.fd,
            candidate.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(raw_mode),
        ) {
            Ok(fd) => {
                let file = std::fs::File::from(fd);
                fchmod(&file, Mode::from_raw_mode(raw_mode)).map_err(std::io::Error::from)?;
                return Ok((candidate, file));
            }
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
    Err(SetupError::Other(format!(
        "could not create unique temporary setup file for {file_name}"
    )))
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn snapshot_setup_authority_leaf(
    authority: &SetupDirectoryAuthority,
    file_name: &std::ffi::OsStr,
    display_path: &Path,
    label: &str,
) -> Result<Option<SetupFileSnapshot>, SetupError> {
    use rustix::fs::{Mode, OFlags, openat};

    let fd = match openat(
        &authority.fd,
        file_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    snapshot_open_setup_file(std::fs::File::from(fd), display_path, label).map(Some)
}

#[cfg(windows)]
fn snapshot_setup_authority_leaf(
    authority: &SetupDirectoryAuthority,
    file_name: &std::ffi::OsStr,
    display_path: &Path,
    label: &str,
) -> Result<Option<SetupFileSnapshot>, SetupError> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};

    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = match authority.dir.open_with(file_name, &options) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    snapshot_open_setup_file(file.into_std(), display_path, label).map(Some)
}

fn setup_snapshots_match(expected: &SetupFileSnapshot, observed: &SetupFileSnapshot) -> bool {
    #[cfg(any(unix, windows))]
    let same_identity = expected.device == observed.device && expected.inode == observed.inode;
    #[cfg(not(any(unix, windows)))]
    let same_identity = false;
    expected.content == observed.content
        && expected.permissions == observed.permissions
        && expected.recorded_mode == observed.recorded_mode
        && expected.link_count == observed.link_count
        && same_identity
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn revalidate_setup_directory_authority(
    path: &Path,
    authority: &SetupDirectoryAuthority,
) -> Result<(), SetupError> {
    use rustix::fs::fstat;

    let observed = open_setup_directory_authority(path)?;
    let expected_stat = fstat(&authority.fd).map_err(std::io::Error::from)?;
    let observed_stat = fstat(&observed.fd).map_err(std::io::Error::from)?;
    if expected_stat.st_dev != observed_stat.st_dev || expected_stat.st_ino != observed_stat.st_ino
    {
        return Err(invalid_setup_path(
            "setup directory authority",
            path,
            "changed identity during the config transaction",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn revalidate_setup_directory_authority(
    path: &Path,
    authority: &SetupDirectoryAuthority,
) -> Result<(), SetupError> {
    let observed = open_setup_directory_authority(&authority.path)?;
    let expected_metadata = authority.dir.dir_metadata()?;
    let observed_metadata = observed.dir.dir_metadata()?;
    if cap_fs_ext::MetadataExt::dev(&expected_metadata)
        != cap_fs_ext::MetadataExt::dev(&observed_metadata)
        || cap_fs_ext::MetadataExt::ino(&expected_metadata)
            != cap_fs_ext::MetadataExt::ino(&observed_metadata)
    {
        return Err(invalid_setup_path(
            "setup directory authority",
            path,
            "changed identity during the config transaction",
        ));
    }
    Ok(())
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn revalidate_setup_directory_authority(
    path: &Path,
    authority: &SetupDirectoryAuthority,
) -> Result<(), SetupError> {
    let _ = authority;
    validate_setup_real_directory(path, "setup directory authority")
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn retain_exchanged_setup_file(
    authority: &SetupDirectoryAuthority,
    parent: &Path,
    temp_name: &str,
    file_name: &str,
    suffix: &str,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<(), SetupError> {
    use rustix::fs::{RenameFlags, renameat_with};

    let pid = std::process::id();
    let now = crate::timestamps::now_micros();
    for attempt in 0..1024 {
        let retained = format!(".{file_name}.{pid}.{now}.{attempt}.{suffix}");
        verify_artifact(&parent.join(&retained))?;
        match renameat_with(
            &authority.fd,
            temp_name,
            &authority.fd,
            retained.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
    Err(SetupError::Other(format!(
        "could not retain replaced setup file for {file_name}"
    )))
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn write_setup_backup_at(
    authority: &SetupDirectoryAuthority,
    parent: &Path,
    file_name: &str,
    content: &[u8],
    permissions: u32,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<(), SetupError> {
    use rustix::fs::fsync;

    let (backup_name, mut output) =
        create_unique_setup_file_at(authority, file_name, "bak", permissions)?;
    verify_artifact(&parent.join(backup_name))?;
    output.write_all(content)?;
    output.sync_all()?;
    drop(output);
    fsync(&authority.fd).map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(windows)]
fn windows_setup_path_string(path: &Path, label: &str) -> Result<String, SetupError> {
    let path = path.to_str().ok_or_else(|| {
        invalid_setup_path(
            label,
            path,
            "must be valid Unicode for the Windows publication API",
        )
    })?;
    if path.contains('\0') {
        return Err(invalid_setup_path(
            label,
            Path::new(path),
            "must not contain a NUL byte",
        ));
    }
    Ok(path.to_owned())
}

#[cfg(windows)]
fn windows_setup_io_error(error: winsafe::co::ERROR) -> std::io::Error {
    std::io::Error::from_raw_os_error(error.raw().cast_signed())
}

#[cfg(windows)]
fn unique_windows_setup_sibling(
    authority: &SetupDirectoryAuthority,
    file_name: &str,
    suffix: &str,
) -> Result<(String, String), SetupError> {
    for _ in 0..1024 {
        let name = format!(".{file_name}.{}.{suffix}", generate_token()?);
        match authority.dir.symlink_metadata(&name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let path = windows_setup_path_string(
                    &authority.path.join(&name),
                    "Windows setup retention path",
                )?;
                return Ok((name, path));
            }
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(SetupError::Other(format!(
        "could not allocate a unique Windows setup {suffix} path"
    )))
}

#[cfg(windows)]
fn create_persistent_windows_setup_temp(
    authority: &SetupDirectoryAuthority,
    file_name: &str,
) -> Result<(std::fs::File, PathBuf), SetupError> {
    let mut builder = tempfile::Builder::new();
    let prefix = format!(".{file_name}.");
    builder.prefix(&prefix).suffix(".tmp").disable_cleanup(true);
    let temp = builder.tempfile_in(&authority.path)?;
    temp.keep().map_err(|error| SetupError::Io(error.error))
}

#[cfg(windows)]
fn replace_windows_setup_file_retaining_displaced(
    authority: &SetupDirectoryAuthority,
    file_name: &str,
    replaced_path: &str,
    replacement_path: &str,
    suffix: &str,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<(String, String), SetupError> {
    replace_windows_setup_file_retaining_displaced_with(
        authority,
        file_name,
        replaced_path,
        replacement_path,
        suffix,
        |replaced, replacement, retained| {
            winsafe::ReplaceFile(
                replaced,
                replacement,
                Some(retained),
                // REPLACEFILE_WRITE_THROUGH is explicitly unsupported by
                // Windows. File flush completion is handled after publication.
                winsafe::co::REPLACEFILE::default(),
            )
        },
        |existing, new| {
            winsafe::MoveFileEx(existing, Some(new), winsafe::co::MOVEFILE::WRITE_THROUGH)
        },
        verify_artifact,
    )
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn replace_windows_setup_file_retaining_displaced_with(
    authority: &SetupDirectoryAuthority,
    file_name: &str,
    replaced_path: &str,
    replacement_path: &str,
    suffix: &str,
    mut replace_file: impl FnMut(&str, &str, &str) -> Result<(), winsafe::co::ERROR>,
    mut move_file_no_replace: impl FnMut(&str, &str) -> Result<(), winsafe::co::ERROR>,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<(String, String), SetupError> {
    let mut recovered_partial_moves = 0_u8;
    for _ in 0..1024 {
        let (retained_name, retained_path) =
            unique_windows_setup_sibling(authority, file_name, suffix)?;
        verify_artifact(Path::new(&retained_path))?;
        match replace_file(replaced_path, replacement_path, &retained_path) {
            Ok(()) => return Ok((retained_name, retained_path)),
            Err(error)
                if error == winsafe::co::ERROR::FILE_EXISTS
                    || error == winsafe::co::ERROR::ALREADY_EXISTS => {}
            Err(error) if error == winsafe::co::ERROR::UNABLE_TO_MOVE_REPLACEMENT_2 => {
                let replace_error = windows_setup_io_error(error);
                match move_file_no_replace(&retained_path, replaced_path) {
                    Ok(()) if recovered_partial_moves < 2 => {
                        recovered_partial_moves += 1;
                    }
                    Ok(()) => return Err(replace_error.into()),
                    Err(restore_error) => {
                        return Err(SetupError::Other(format!(
                            "Windows setup replacement failed ({replace_error}) and restoring the displaced file failed ({}); both files were retained",
                            windows_setup_io_error(restore_error)
                        )));
                    }
                }
            }
            Err(error) => return Err(windows_setup_io_error(error).into()),
        }
    }
    Err(SetupError::Other(format!(
        "could not retain the displaced Windows setup file as {suffix}"
    )))
}

#[cfg(windows)]
fn open_windows_setup_flush_handle(
    authority: &SetupDirectoryAuthority,
    name: &OsStr,
    expected: &SetupFileSnapshot,
) -> Result<std::fs::File, SetupError> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
    use cap_std::fs::OpenOptionsExt as _;

    let mut options = cap_std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .follow(FollowSymlinks::No)
        .share_mode(0);
    let file = authority.dir.open_with(name, &options)?.into_std();
    let observed = snapshot_open_setup_file(
        file.try_clone()?,
        &authority.path.join(name),
        "Windows setup flush target",
    )?;
    if !setup_snapshots_match(expected, &observed) {
        return Err(SetupError::Other(
            "Windows setup flush target changed identity, content, permissions, or link topology"
                .into(),
        ));
    }
    Ok(file)
}

/// Flush the exact published objects while exclusive leaf handles and the
/// directory authority remain held. This is a file barrier, not directory
/// entry durability. Failures preserve all artifacts and never retry a
/// pathname rollback after another writer may have changed the namespace.
#[cfg(windows)]
fn finish_windows_setup_publication(
    authority: &SetupDirectoryAuthority,
    file_name: &OsStr,
    published: &SetupFileSnapshot,
    retained: Option<(&OsStr, &SetupFileSnapshot)>,
    state: &'static str,
    flush: impl Fn(&std::fs::File) -> std::io::Result<()>,
) -> Result<(), SetupError> {
    let result = (|| {
        let file = open_windows_setup_flush_handle(authority, file_name, published)?;
        let retained_file = retained
            .map(|(name, expected)| open_windows_setup_flush_handle(authority, name, expected))
            .transpose()?;
        if let Some(retained_file) = &retained_file {
            flush(retained_file)?;
        }
        flush(&file)?;
        revalidate_setup_directory_authority(&authority.path, authority)
    })();
    result.map_err(|source| SetupError::WindowsPublicationUnconfirmed {
        state,
        path: authority.path.join(file_name),
        retained: retained.map(|(name, _)| authority.path.join(name)),
        source: Box::new(source),
    })
}

#[cfg(windows)]
fn write_setup_file_atomic_bound(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    authority: Option<&SetupDirectoryAuthority>,
) -> Result<(), SetupError> {
    write_setup_file_atomic_bound_with_windows_hooks(
        path,
        content,
        permissions,
        label,
        expected,
        backup_existing,
        authority,
        || Ok(()),
        || Ok(()),
        || {},
        &|_| Ok(()),
    )
    .map(|_| ())
}

#[cfg(all(test, windows))]
fn write_setup_file_atomic_bound_with_hook(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    before_publish: impl FnOnce() -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    write_setup_file_atomic_bound_with_windows_hooks(
        path,
        content,
        permissions,
        label,
        expected,
        backup_existing,
        None,
        before_publish,
        || Ok(()),
        || {},
        &|_| Ok(()),
    )
    .map(|_| ())
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn write_setup_file_atomic_bound_with_windows_hooks(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    authority: Option<&SetupDirectoryAuthority>,
    before_publish: impl FnOnce() -> Result<(), SetupError>,
    before_replace: impl FnOnce() -> Result<(), SetupError>,
    after_replace: impl FnOnce(),
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<SetupFileSnapshot, SetupError> {
    let _ = permissions;
    ensure_setup_parent_dir(path, label)?;
    validate_setup_file_target(path, label)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_setup_path(label, path, "must name a file"))?;
    let owned_authority;
    let authority = if let Some(authority) = authority {
        authority
    } else {
        owned_authority = open_setup_directory_authority(parent)?;
        &owned_authority
    };
    revalidate_setup_directory_authority(parent, authority)?;
    let target_path = windows_setup_path_string(&authority.path.join(file_name), label)?;
    let file_name = file_name.to_str().ok_or_else(|| {
        invalid_setup_path(
            label,
            path,
            "must have a valid Unicode file name for the Windows publication API",
        )
    })?;

    verify_artifact(path)?;
    let (mut temp_file, temp_path) = create_persistent_windows_setup_temp(authority, file_name)?;
    verify_artifact(&temp_path)?;
    revalidate_setup_directory_authority(parent, authority)?;
    temp_file.write_all(content)?;
    temp_file.sync_all()?;
    std::io::Seek::rewind(&mut temp_file)?;
    let published_snapshot = snapshot_open_setup_file(
        temp_file.try_clone()?,
        &temp_path,
        "Windows setup staged file",
    )?;
    if published_snapshot.content.as_bytes() != content || published_snapshot.link_count != 1 {
        return Err(invalid_setup_path(
            label,
            path,
            "staged file changed before publication",
        ));
    }
    drop(temp_file);
    revalidate_setup_directory_authority(parent, authority)?;
    before_publish()?;

    if let Some(expected) = expected {
        let observed =
            snapshot_setup_authority_leaf(authority, OsStr::new(file_name), path, label)?;
        if !observed
            .as_ref()
            .is_some_and(|observed| setup_snapshots_match(expected, observed))
        {
            return Err(invalid_setup_path(
                label,
                path,
                "changed identity, content, permissions, or link topology before publication",
            ));
        }
    }
    before_replace()?;

    let temp_path = windows_setup_path_string(&temp_path, "Windows setup temporary file")?;
    if let Some(expected) = expected {
        let suffix = if backup_existing { "bak" } else { "replaced" };
        let (retained_name, retained_path) = replace_windows_setup_file_retaining_displaced(
            authority,
            file_name,
            &target_path,
            &temp_path,
            suffix,
            verify_artifact,
        )?;
        // The production wrapper supplies a no-op. Tests use this seam to
        // observe transient namespace effects before CAS validation can roll
        // back a displaced leaf.
        after_replace();
        let retained_display_path = PathBuf::from(&retained_path);
        let retained = snapshot_setup_authority_leaf(
            authority,
            OsStr::new(&retained_name),
            &retained_display_path,
            "Windows setup retained file",
        );
        if !matches!(retained, Ok(Some(ref observed)) if setup_snapshots_match(expected, observed))
        {
            let rollback = replace_windows_setup_file_retaining_displaced(
                authority,
                file_name,
                &target_path,
                &retained_path,
                "replaced",
                verify_artifact,
            );
            let (rejected_name, rejected_path) =
                rollback.map_err(|source| SetupError::WindowsPublicationUnconfirmed {
                    state: "rollback failed after publication",
                    path: path.to_path_buf(),
                    retained: Some(PathBuf::from(&retained_path)),
                    source: Box::new(source),
                })?;
            if let Ok(Some(restored_snapshot)) = retained {
                finish_windows_setup_publication(
                    authority,
                    OsStr::new(file_name),
                    &restored_snapshot,
                    Some((OsStr::new(&rejected_name), &published_snapshot)),
                    "restored",
                    std::fs::File::sync_all,
                )?;
            } else {
                return Err(SetupError::WindowsPublicationUnconfirmed {
                    state: "restored",
                    path: path.to_path_buf(),
                    retained: Some(PathBuf::from(rejected_path)),
                    source: Box::new(invalid_setup_path(
                        label,
                        path,
                        "displaced leaf at publication was not a verifiable regular file",
                    )),
                });
            }
            return Err(invalid_setup_path(
                label,
                path,
                "changed identity, content, permissions, or link topology at publication; the attempted replacement was retained and the displaced file restored",
            ));
        }
        finish_windows_setup_publication(
            authority,
            OsStr::new(file_name),
            &published_snapshot,
            Some((OsStr::new(&retained_name), expected)),
            "published",
            std::fs::File::sync_all,
        )?;
    } else {
        winsafe::MoveFileEx(
            &temp_path,
            Some(&target_path),
            winsafe::co::MOVEFILE::WRITE_THROUGH,
        )
        .map_err(windows_setup_io_error)?;
        finish_windows_setup_publication(
            authority,
            OsStr::new(file_name),
            &published_snapshot,
            None,
            "published",
            std::fs::File::sync_all,
        )?;
    }

    Ok(published_snapshot)
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
fn write_setup_file_atomic_bound(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    authority: Option<&SetupDirectoryAuthority>,
) -> Result<(), SetupError> {
    write_setup_file_atomic_bound_with_authority_and_hook(
        path,
        content,
        permissions,
        label,
        expected,
        backup_existing,
        authority,
        || Ok(()),
        &|_| Ok(()),
    )
    .map(|_| ())
}

#[cfg(all(test, unix, any(target_vendor = "apple", target_os = "linux")))]
fn write_setup_file_atomic_bound_with_hook(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    before_publish: impl FnOnce() -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    write_setup_file_atomic_bound_with_authority_and_hook(
        path,
        content,
        permissions,
        label,
        expected,
        backup_existing,
        None,
        before_publish,
        &|_| Ok(()),
    )
    .map(|_| ())
}

#[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn write_setup_file_atomic_bound_with_authority_and_hook(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    authority: Option<&SetupDirectoryAuthority>,
    before_publish: impl FnOnce() -> Result<(), SetupError>,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<SetupFileSnapshot, SetupError> {
    use rustix::fs::{RenameFlags, fsync, renameat_with};

    ensure_setup_parent_dir(path, label)?;
    validate_setup_file_target(path, label)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_setup_path(label, path, "must name a file"))?;
    let display_name = file_name.to_string_lossy();
    let owned_authority;
    let authority = if let Some(authority) = authority {
        authority
    } else {
        owned_authority = open_setup_directory_authority(parent)?;
        &owned_authority
    };
    revalidate_setup_directory_authority(parent, authority)?;
    verify_artifact(path)?;
    let (temp_name, mut temp_file) =
        create_unique_setup_file_at(authority, &display_name, "tmp", permissions)?;
    verify_artifact(&parent.join(&temp_name))?;
    revalidate_setup_directory_authority(parent, authority)?;
    temp_file.write_all(content)?;
    temp_file.sync_all()?;
    std::io::Seek::rewind(&mut temp_file)?;
    let published_snapshot = snapshot_open_setup_file(
        temp_file.try_clone()?,
        &parent.join(&temp_name),
        "setup staged file",
    )?;
    if published_snapshot.content.as_bytes() != content
        || published_snapshot.recorded_mode & 0o7777 != permissions & 0o7777
        || published_snapshot.link_count != 1
    {
        return Err(invalid_setup_path(
            label,
            path,
            "staged file changed before publication",
        ));
    }
    drop(temp_file);
    revalidate_setup_directory_authority(parent, authority)?;
    before_publish()?;

    if let Some(expected) = expected {
        renameat_with(
            &authority.fd,
            temp_name.as_str(),
            &authority.fd,
            file_name,
            RenameFlags::EXCHANGE,
        )
        .map_err(std::io::Error::from)?;
        let observed =
            snapshot_setup_authority_leaf(authority, std::ffi::OsStr::new(&temp_name), path, label);
        let observed = match observed {
            Ok(Some(observed)) if setup_snapshots_match(expected, &observed) => observed,
            Ok(Some(_) | None) | Err(_) => {
                renameat_with(
                    &authority.fd,
                    temp_name.as_str(),
                    &authority.fd,
                    file_name,
                    RenameFlags::EXCHANGE,
                )
                .map_err(std::io::Error::from)?;
                fsync(&authority.fd).map_err(std::io::Error::from)?;
                return Err(invalid_setup_path(
                    label,
                    path,
                    "changed identity, content, permissions, or link topology before publication",
                ));
            }
        };
        if backup_existing
            && let Err(error) = write_setup_backup_at(
                authority,
                parent,
                &display_name,
                observed.content.as_bytes(),
                permissions,
                verify_artifact,
            )
        {
            renameat_with(
                &authority.fd,
                temp_name.as_str(),
                &authority.fd,
                file_name,
                RenameFlags::EXCHANGE,
            )
            .map_err(std::io::Error::from)?;
            fsync(&authority.fd).map_err(std::io::Error::from)?;
            return Err(error);
        }
        if let Err(error) = retain_exchanged_setup_file(
            authority,
            parent,
            &temp_name,
            &display_name,
            "replaced",
            verify_artifact,
        ) {
            renameat_with(
                &authority.fd,
                temp_name.as_str(),
                &authority.fd,
                file_name,
                RenameFlags::EXCHANGE,
            )
            .map_err(std::io::Error::from)?;
            fsync(&authority.fd).map_err(std::io::Error::from)?;
            return Err(error);
        }
    } else {
        renameat_with(
            &authority.fd,
            temp_name.as_str(),
            &authority.fd,
            file_name,
            RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)?;
    }

    fsync(&authority.fd).map_err(std::io::Error::from)?;
    revalidate_setup_directory_authority(parent, authority)?;
    let observed = snapshot_setup_authority_leaf(authority, file_name, path, label)?;
    if !observed
        .as_ref()
        .is_some_and(|observed| setup_snapshots_match(&published_snapshot, observed))
    {
        return Err(invalid_setup_path(
            label,
            path,
            "published file identity or contents could not be confirmed",
        ));
    }
    Ok(published_snapshot)
}

fn write_setup_file_atomic(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
) -> Result<(), SetupError> {
    write_setup_file_atomic_with_authority(
        path,
        content,
        permissions,
        label,
        expected,
        backup_existing,
        None,
    )
}

/// Return the exact staged inode witness (and retain its handle on Unix).
/// Reopening the published pathname would lose the original staging witness.
fn write_audited_setup_file(
    path: &Path,
    content: &[u8],
    permissions: u32,
    expected: Option<&SetupFileSnapshot>,
    authority: &SetupDirectoryAuthority,
    verify_artifact: SetupArtifactCheck<'_>,
) -> Result<SetupFileSnapshot, SetupError> {
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    {
        write_setup_file_atomic_bound_with_authority_and_hook(
            path,
            content,
            permissions,
            "audited config",
            expected,
            false,
            Some(authority),
            || Ok(()),
            verify_artifact,
        )
    }
    #[cfg(windows)]
    {
        write_setup_file_atomic_bound_with_windows_hooks(
            path,
            content,
            permissions,
            "audited config",
            expected,
            false,
            Some(authority),
            || Ok(()),
            || Ok(()),
            || {},
            verify_artifact,
        )
    }
    #[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
    {
        let _ = (
            path,
            content,
            permissions,
            expected,
            authority,
            verify_artifact,
        );
        Err(SetupError::Other(
            "retained config mutation authority is unavailable on this platform".into(),
        ))
    }
}

fn write_setup_file_atomic_with_authority(
    path: &Path,
    content: &[u8],
    permissions: u32,
    label: &str,
    expected: Option<&SetupFileSnapshot>,
    backup_existing: bool,
    authority: Option<&SetupDirectoryAuthority>,
) -> Result<(), SetupError> {
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    {
        write_setup_file_atomic_bound(
            path,
            content,
            permissions,
            label,
            expected,
            backup_existing,
            authority,
        )
    }

    #[cfg(windows)]
    {
        write_setup_file_atomic_bound(
            path,
            content,
            permissions,
            label,
            expected,
            backup_existing,
            authority,
        )
    }

    #[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
    {
        let _ = authority;
        ensure_setup_parent_dir(path, label)?;
        validate_setup_file_target(path, label)?;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .ok_or_else(|| invalid_setup_path(label, path, "must name a file"))?
            .to_string_lossy();
        let (temp, mut file) = create_unique_setup_file(parent, &file_name, "tmp", permissions)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);

        if backup_existing && let Some(existing) = expected {
            write_setup_backup(existing.content.as_bytes(), parent, &file_name, permissions)?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(permissions))?;
        }

        validate_setup_file_target(path, label)?;
        std::fs::rename(&temp, path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn write_setup_backup(
    content: &[u8],
    backup_parent: &Path,
    file_name: &str,
    permissions: u32,
) -> Result<(), SetupError> {
    let (backup, mut output) =
        create_unique_setup_file(backup_parent, file_name, "bak", permissions)?;
    validate_setup_file_target(&backup, "config backup target")?;
    output.write_all(content)?;
    output.sync_all()?;
    drop(output);
    #[cfg(unix)]
    std::fs::File::open(backup_parent)?.sync_all()?;
    Ok(())
}

fn escape_gitignore_literal(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '\\' | '!' | '#' | '[' | ']' | '*' | '?' | ' ') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn gitignore_relative_path(path: &Path) -> Result<String, SetupError> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(segment) => {
                let segment = segment.to_str().ok_or_else(|| {
                    SetupError::Other(format!(
                        "cannot protect non-UTF-8 secret config path {} with .gitignore",
                        path.display()
                    ))
                })?;
                if segment.contains('\r') || segment.contains('\n') {
                    return Err(SetupError::Other(format!(
                        "secret config path {} must not contain CR or LF",
                        path.display()
                    )));
                }
                segments.push(segment);
            }
            std::path::Component::CurDir => {}
            _ => {
                return Err(SetupError::Other(format!(
                    "secret config path {} is not a normal relative path",
                    path.display()
                )));
            }
        }
    }
    if segments.is_empty() {
        return Err(SetupError::Other(
            "secret config path must name a relative file".to_string(),
        ));
    }
    Ok(segments.join("/"))
}

fn resolve_secret_git_context(
    path: &Path,
    secure_gitignore: bool,
) -> Result<Option<(PathBuf, PathBuf)>, SetupError> {
    resolve_secret_git_context_inner(path, secure_gitignore, false, false)
}

fn resolve_secret_git_context_inner(
    path: &Path,
    secure_gitignore: bool,
    locks_held: bool,
    allow_missing_parents: bool,
) -> Result<Option<(PathBuf, PathBuf)>, SetupError> {
    const REPOSITORY_SHAPING_GIT_ENV: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    ];
    if let Some(variable) = REPOSITORY_SHAPING_GIT_ENV
        .iter()
        .find(|variable| std::env::var_os(variable).is_some())
    {
        return Err(SetupError::Other(format!(
            "cannot verify whether secret config {} is Git-tracked while {variable} changes repository discovery or index authority",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_no_parent_traversal(path, "secret config")?;
    if path.file_name().is_none() {
        return Err(invalid_setup_path(
            "secret config",
            path,
            "must name a file",
        ));
    }
    let mut ancestor = parent;
    if allow_missing_parents {
        while !check_setup_real_directory(ancestor, "secret config parent", false)? {
            ancestor = ancestor
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
        }
    } else {
        validate_setup_real_directory(parent, "secret config parent")?;
    }
    validate_setup_file_target(path, "secret config")?;
    let _ = read_setup_file(path, "secret config")?;
    let canonical_ancestor = std::fs::canonicalize(ancestor).map_err(|error| {
        SetupError::Other(format!(
            "cannot resolve secret config parent {}: {error}",
            ancestor.display()
        ))
    })?;
    let target = canonical_ancestor.join(path.strip_prefix(ancestor).unwrap_or(path));
    let repo_probe = crate::git_cmd::GitCmd::new(&canonical_ancestor)
        .env("LC_ALL", "C")
        .args(["rev-parse", "--show-toplevel"]);
    let repo_probe = if locks_held {
        repo_probe.skip_flock().skip_mutex()
    } else if secure_gitignore {
        repo_probe
    } else {
        repo_probe.skip_flock()
    }
    .run()
    .map_err(|error| {
        SetupError::Other(format!(
            "cannot verify whether secret config {} is Git-tracked: {error}",
            path.display()
        ))
    })?;
    if !repo_probe.status.success() {
        let stderr = String::from_utf8_lossy(&repo_probe.stderr);
        if stderr.contains("not a git repository") {
            return Ok(None);
        }
        return Err(SetupError::Other(format!(
            "cannot verify whether secret config {} is Git-tracked: git rev-parse failed: {}",
            path.display(),
            stderr.trim()
        )));
    }
    let repo_root_output = String::from_utf8(repo_probe.stdout).map_err(|_| {
        SetupError::Other(format!(
            "cannot verify whether secret config {} is Git-tracked: repository root is not UTF-8",
            path.display()
        ))
    })?;
    let repo_root = std::fs::canonicalize(repo_root_output.trim()).map_err(|error| {
        SetupError::Other(format!(
            "cannot resolve Git worktree for secret config {}: {error}",
            path.display()
        ))
    })?;
    let relative = target.strip_prefix(&repo_root).map_err(|_| {
        SetupError::Other(format!(
            "secret config {} is outside the resolved Git worktree {}",
            path.display(),
            repo_root.display()
        ))
    })?;
    Ok(Some((repo_root, relative.to_path_buf())))
}

fn verify_secret_gitignore_protection(
    repo_root: &Path,
    representative_paths: impl IntoIterator<Item = String>,
) -> Result<(), SetupError> {
    for representative in representative_paths {
        // `git check-ignore` does not accept the global `--literal-pathspecs`
        // option. Feed the one pathname through its NUL-delimited stdin mode
        // so Git treats metacharacters as pathname bytes, not pathspec magic.
        let mut pathname = representative.as_bytes().to_vec();
        pathname.push(0);
        let ignored = crate::git_cmd::GitCmd::new(repo_root)
            .env("LC_ALL", "C")
            .args(["check-ignore", "--no-index", "--stdin", "-z"])
            .stdin(pathname)
            .skip_flock()
            .skip_mutex()
            .run()
            .map_err(|error| {
                SetupError::Other(format!(
                    "cannot verify .gitignore protection for secret artifact {representative}: {error}"
                ))
            })?;
        if !ignored.status.success() {
            let stderr = String::from_utf8_lossy(&ignored.stderr);
            return Err(SetupError::Other(format!(
                "refusing secret write because .gitignore does not protect artifact {representative} (git status {}; {})",
                ignored.status,
                stderr.trim()
            )));
        }
    }
    Ok(())
}

fn protect_untracked_secret_config(
    repo_root: &Path,
    relative: &Path,
    secure_gitignore: bool,
) -> Result<(), SetupError> {
    let relative = gitignore_relative_path(relative)?;
    let (directory, basename) = relative.rsplit_once('/').unwrap_or(("", relative.as_str()));
    let escaped_directory = escape_gitignore_literal(directory);
    let escaped_basename = escape_gitignore_literal(basename);
    let escaped_relative = escape_gitignore_literal(&relative);
    let prefix = if escaped_directory.is_empty() {
        "/".to_string()
    } else {
        format!("/{escaped_directory}/")
    };
    let entries = [
        format!("/{escaped_relative}"),
        format!("{prefix}.{escaped_basename}.*.tmp"),
        format!("{prefix}.{escaped_basename}.*.bak"),
        format!("{prefix}.{escaped_basename}.*.replaced"),
        format!("/{escaped_relative}.bak*"),
    ];
    let gitignore = repo_root.join(".gitignore");
    validate_setup_file_target(&gitignore, "gitignore file")?;
    let _ = read_setup_file(&gitignore, "gitignore file")?;
    if !secure_gitignore {
        return Ok(());
    }
    let entry_refs = entries.iter().map(String::as_str).collect::<Vec<_>>();
    ensure_gitignore_entries(&gitignore, &entry_refs)?;
    verify_secret_gitignore_protection(
        repo_root,
        [
            relative.clone(),
            format!("{directory}/.{basename}.probe.tmp")
                .trim_start_matches('/')
                .to_string(),
            format!("{directory}/.{basename}.probe.bak")
                .trim_start_matches('/')
                .to_string(),
            format!("{directory}/.{basename}.probe.replaced")
                .trim_start_matches('/')
                .to_string(),
            format!("{relative}.bak"),
        ],
    )
}

fn check_secret_config_git_exposure_locked(
    path: &Path,
    repo_root: &Path,
    relative: &Path,
    secure_gitignore: bool,
) -> Result<(), SetupError> {
    let tracked_probe = crate::git_cmd::GitCmd::new(repo_root)
        .env("LC_ALL", "C")
        .args(["--literal-pathspecs", "ls-files", "--error-unmatch", "--"])
        .arg(relative.as_os_str())
        .skip_flock()
        .skip_mutex()
        .run()
        .map_err(|error| {
            SetupError::Other(format!(
                "cannot verify whether secret config {} is Git-tracked: {error}",
                path.display()
            ))
        })?;
    if tracked_probe.status.success() {
        return Err(SetupError::Other(format!(
            "refusing to write a literal bearer token to Git-tracked config {}; remove it from the index or use an untracked config path",
            path.display()
        )));
    }
    if tracked_probe.status.code() == Some(1) {
        return protect_untracked_secret_config(repo_root, relative, secure_gitignore);
    }
    Err(SetupError::Other(format!(
        "cannot verify whether secret config {} is Git-tracked: git ls-files failed",
        path.display()
    )))
}

/// Secure a literal-credential config before writing it in a Git worktree.
///
/// Adding a path to `.gitignore` does not make an already tracked file safe:
/// the next `git diff` or commit would still expose the credential. This check
/// therefore refuses tracked targets, then atomically appends anchored ignore
/// rules for the live file and every adjacent backup/temp/replaced name used by
/// setup and doctor. If Git cannot answer reliably, it fails closed.
fn check_secret_config_git_exposure(path: &Path, secure_gitignore: bool) -> Result<(), SetupError> {
    let Some((repo_root, relative)) = resolve_secret_git_context(path, secure_gitignore)? else {
        return Ok(());
    };
    // Serialize the tracked-file probe and any .gitignore update. Callers that
    // also mutate credential bytes must use
    // `with_secret_config_git_protection_bound` so this authority remains held
    // through the write and post-write verification.
    let secret_mutex = secure_gitignore.then(|| crate::GitRepoLocks::global().lock_for(&repo_root));
    let _secret_mutex_guard = secret_mutex.as_ref().map(|mutex| {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let _secret_flock_guard = if secure_gitignore {
        let guard = crate::RepoFlock::acquire(&repo_root).map_err(|error| {
            SetupError::Other(format!(
                "cannot serialize secret-config protection in {}: {error}",
                repo_root.display()
            ))
        })?;
        if !guard.is_real() {
            return Err(SetupError::Other(format!(
                "cannot serialize secret-config protection in {} because its Git lock sentinel is unavailable",
                repo_root.display()
            )));
        }
        Some(guard)
    } else {
        None
    };
    // The outer guard above owns the flock for mutating calls; dry-run calls
    // deliberately create no sentinel. In either mode an inner flock would
    // be redundant (and would deadlock when the outer guard is real).
    check_secret_config_git_exposure_locked(path, &repo_root, &relative, secure_gitignore)
}

fn with_secret_config_git_protection_bound<T>(
    path: &Path,
    authority: Option<&SetupDirectoryAuthority>,
    operation: impl FnOnce(&SetupDirectoryAuthority) -> Result<T, SetupError>,
) -> Result<T, SetupError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let owned_authority;
    let authority = if let Some(authority) = authority {
        authority
    } else {
        ensure_setup_parent_dir(path, "secret config")?;
        owned_authority = open_setup_directory_authority(parent)?;
        &owned_authority
    };
    revalidate_setup_directory_authority(parent, authority)?;

    let Some((repo_root, relative)) = resolve_secret_git_context(path, true)? else {
        let result = operation(authority)?;
        revalidate_setup_directory_authority(parent, authority)?;
        return Ok(result);
    };
    let secret_mutex = crate::GitRepoLocks::global().lock_for(&repo_root);
    let _secret_mutex_guard = secret_mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let secret_flock_guard = crate::RepoFlock::acquire(&repo_root).map_err(|error| {
        SetupError::Other(format!(
            "cannot serialize secret-config write in {}: {error}",
            repo_root.display()
        ))
    })?;
    if !secret_flock_guard.is_real() {
        return Err(SetupError::Other(format!(
            "cannot serialize secret-config write in {} because its Git lock sentinel is unavailable",
            repo_root.display()
        )));
    }

    check_secret_config_git_exposure_locked(path, &repo_root, &relative, true)?;
    revalidate_setup_directory_authority(parent, authority)?;
    let result = operation(authority)?;
    revalidate_setup_directory_authority(parent, authority)?;
    check_secret_config_git_exposure_locked(path, &repo_root, &relative, true)?;
    revalidate_setup_directory_authority(parent, authority)?;
    Ok(result)
}

/// Read-only preflight for a secret-bearing config write.
pub fn preflight_secret_config_not_git_tracked(path: &Path) -> Result<(), SetupError> {
    check_secret_config_git_exposure(path, false)
}

/// Refuse tracked targets and secure ignore rules for an untracked secret file.
pub fn ensure_secret_config_not_git_tracked(path: &Path) -> Result<(), SetupError> {
    check_secret_config_git_exposure(path, true)
}

/// Execute a single config write action, returning the outcome.
pub fn write_config_atomic(
    action: &ConfigAction,
    contains_literal_secret: bool,
) -> Result<ActionOutcome, SetupError> {
    write_config_atomic_inner(action, contains_literal_secret)
}

/// Atomically transform a config file from the bytes read through the bound
/// file authority used for publication.
///
/// The transform receives the current UTF-8 contents, or `None` when the file
/// is absent. It may be invoked more than once when a credential-bearing write
/// must acquire the repository protection lock; callers must therefore keep it
/// deterministic and free of external side effects. Re-running the transform
/// after the lock is acquired prevents a stale pre-lock parse from overwriting
/// a concurrent serialized update.
///
/// # Errors
///
/// Returns an error when the target or parent authority is unsafe, the current
/// file is not a bounded regular UTF-8 file, the transform rejects the input,
/// Git exposure cannot be ruled out for secret material, or atomic publication
/// fails.
pub fn transform_config_atomic(
    path: &Path,
    permissions: u32,
    backup: bool,
    contains_literal_secret: bool,
    transform: impl Fn(Option<&str>) -> Result<String, SetupError>,
) -> Result<ActionOutcome, SetupError> {
    transform_config_atomic_inner(
        path,
        permissions,
        backup,
        contains_literal_secret,
        None,
        false,
        &transform,
    )
}

/// Publication policy and doctor-owned backup destination for an existing config.
///
/// The backup is created exclusively, from the transform's exact
/// source bytes, with mode 0600 on Unix. Windows retains the setup writer's
/// inherited parent ACL and verified file-flush contract.
#[derive(Clone, Copy)]
pub struct ExistingConfigTransformOptions<'a> {
    pub permissions: u32,
    pub contains_literal_secret: bool,
    pub dry_run: bool,
    pub backup_path: &'a Path,
}

/// The same snapshot witnesses semantic validation, the verbatim backup, and
/// the pending/completed action records. No credential bytes belong in logs.
pub struct ConfigTransformSnapshot<'a> {
    pub before: &'a [u8],
    pub after: &'a [u8],
    pub before_mode: u32,
    pub after_mode: u32,
}

fn config_contains_literal_secret(content: &[u8]) -> bool {
    fn has_credential(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().any(|(key, value)| {
                ((key.eq_ignore_ascii_case("authorization")
                    || matches!(key.as_str(), "bearer" | "token" | "HTTP_BEARER_TOKEN"))
                    && value.as_str().is_some_and(|value| !value.is_empty()))
                    || has_credential(value)
            }),
            Value::Array(values) => values.iter().any(has_credential),
            _ => false,
        }
    }
    content
        .windows(7)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"Bearer "))
        || serde_json::from_slice::<Value>(content).is_ok_and(|value| has_credential(&value))
}

#[cfg(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux"))))]
fn open_config_transform_lock(
    path: &Path,
    authority: &SetupDirectoryAuthority,
) -> Result<std::fs::File, SetupError> {
    let basename = path
        .file_name()
        .ok_or_else(|| invalid_setup_path("config", path, "must name a file"))?;
    let mut name = OsString::from(".");
    name.push(basename);
    name.push(".doctor-lock");
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    let file = {
        use rustix::fs::{Mode, OFlags, openat};
        use std::os::unix::fs::MetadataExt as _;
        let fd = openat(
            &authority.fd,
            &name,
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )
        .map_err(std::io::Error::from)?;
        let file = std::fs::File::from(fd);
        if file.metadata()?.nlink() != 1 {
            return Err(invalid_setup_path(
                "config lock",
                path,
                "must not have hardlink aliases",
            ));
        }
        file
    };
    #[cfg(windows)]
    let file = {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
        let mut options = cap_std::fs::OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .follow(FollowSymlinks::No);
        let file = authority.dir.open_with(&name, &options)?.into_std();
        if cap_fs_ext::MetadataExt::nlink(&file.metadata()?) != 1 {
            return Err(invalid_setup_path(
                "config lock",
                path,
                "must not have hardlink aliases",
            ));
        }
        file
    };
    if !file.metadata()?.is_file() {
        return Err(invalid_setup_path(
            "config lock",
            path,
            "must be a regular file",
        ));
    }
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|_| SetupError::ConfigLockHeld(path.to_path_buf()))?;
    Ok(file)
}

#[cfg(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux"))))]
fn revalidate_config_transform_lock(
    path: &Path,
    authority: &SetupDirectoryAuthority,
    lock: &std::fs::File,
) -> Result<(), SetupError> {
    let mut name = OsString::from(".");
    name.push(
        path.file_name()
            .ok_or_else(|| invalid_setup_path("config", path, "must name a file"))?,
    );
    name.push(".doctor-lock");
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    let unchanged = {
        use rustix::fs::{AtFlags, fstat, statat};
        let expected = fstat(lock).map_err(std::io::Error::from)?;
        let observed = statat(&authority.fd, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(std::io::Error::from)?;
        expected.st_dev == observed.st_dev
            && expected.st_ino == observed.st_ino
            && expected.st_mode == observed.st_mode
            && expected.st_nlink == 1
            && observed.st_nlink == 1
    };
    #[cfg(windows)]
    let unchanged = {
        use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let observed = authority.dir.open_with(&name, &options)?.into_std();
        let expected = lock.metadata()?;
        let observed = observed.metadata()?;
        observed.is_file()
            && expected.dev() == observed.dev()
            && expected.ino() == observed.ino()
            && expected.nlink() == 1
            && observed.nlink() == 1
    };
    if !unchanged {
        return Err(invalid_setup_path(
            "config lock",
            path,
            "changed identity or hardlink topology during its transform",
        ));
    }
    Ok(())
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn open_config_transform_lock(
    path: &Path,
    authority: &SetupDirectoryAuthority,
) -> Result<std::fs::File, SetupError> {
    let _ = (path, authority);
    Err(SetupError::Other(
        "retained config mutation authority is unavailable on this platform".into(),
    ))
}

#[cfg(not(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux")))))]
fn revalidate_config_transform_lock(
    path: &Path,
    authority: &SetupDirectoryAuthority,
    lock: &std::fs::File,
) -> Result<(), SetupError> {
    let _ = (path, authority, lock);
    Err(SetupError::Other(
        "retained config mutation authority is unavailable on this platform".into(),
    ))
}

fn verify_existing_secret_git_protection(
    path: &Path,
    context: Option<&(PathBuf, PathBuf)>,
    adjacent_artifacts: bool,
) -> Result<(), SetupError> {
    let Some((repo, relative)) = context else {
        return Ok(());
    };
    // This is deliberately verify-only: doctor must never write an unlogged
    // .gitignore as a side effect of repairing an unrelated config field.
    check_secret_config_git_exposure_locked(path, repo, relative, false)?;
    let relative = gitignore_relative_path(relative)?;
    if !adjacent_artifacts {
        return verify_secret_gitignore_protection(repo, [relative]);
    }
    let (directory, basename) = relative.rsplit_once('/').unwrap_or(("", &relative));
    verify_secret_gitignore_protection(
        repo,
        [
            relative.clone(),
            format!("{directory}/.{basename}.probe.tmp")
                .trim_start_matches('/')
                .to_owned(),
            format!("{directory}/.{basename}.probe.bak")
                .trim_start_matches('/')
                .to_owned(),
            format!("{directory}/.{basename}.probe.replaced")
                .trim_start_matches('/')
                .to_owned(),
            format!("{relative}.bak"),
        ],
    )
}

/// Transform an existing config while retaining its no-follow parent and
/// serializing both its live path and the doctor's backup worktree.
///
/// The callback executes once, under the per-path and subsystem locks and all
/// repository locks (acquired in sorted order). Source identity, bytes, mode,
/// and hardlink topology must still match before backup and atomic exchange.
/// Secret writes require existing ignore coverage; this API never edits
/// `.gitignore`. The exchange detaches hardlink aliases of the original file.
///
/// `prepare` records pending intent after the exact-source backup is durable.
/// `finish` runs only after publication and authority checks succeed, with all
/// guards still held. On an error after `prepare`, the caller must leave the
/// pending record unconfirmed: it must not roll back through a fresh pathname
/// or claim completion. Dry runs skip all writes and call only `finish` for
/// the preview. Missing files and unchanged transforms invoke neither observer.
///
/// # Errors
///
/// Refuses unsafe filesystem authority, concurrent source changes, unavailable
/// serialization, exposed secret artifacts, and failed backup/publication or
/// observers. Callback errors retain the caller's error type.
#[allow(clippy::too_many_lines)]
pub fn transform_existing_config_atomic<E, G, T>(
    path: &Path,
    options: ExistingConfigTransformOptions<'_>,
    acquire_subsystem_locks: impl FnOnce() -> Result<G, E>,
    transform: impl FnOnce(&[u8]) -> Result<Option<Vec<u8>>, E>,
    prepare: impl FnOnce(&ConfigTransformSnapshot<'_>) -> Result<(), E>,
    finish: impl FnOnce(&ConfigTransformSnapshot<'_>) -> Result<T, E>,
) -> Result<Option<T>, E>
where
    E: From<SetupError>,
{
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !check_setup_real_directory(parent, "config parent", false)? {
        return Ok(None);
    }
    let authority = open_setup_directory_authority(parent).map_err(SetupError::from)?;
    if read_setup_file_with_authority(path, "config", Some(&authority))?.is_none() {
        return Ok(None);
    }
    let path_lock = if options.dry_run {
        None
    } else {
        Some(open_config_transform_lock(path, &authority)?)
    };
    // Per-action subdirectories do not exist yet. Retain the nearest existing
    // backup ancestor now, so replacing the run directory cannot redirect the
    // later secret copy into a different real directory or symlink tree.
    let mut backup_anchor = options
        .backup_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    while !check_setup_real_directory(backup_anchor, "config backup parent", false)? {
        backup_anchor = backup_anchor
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
    }
    let backup_authority =
        open_setup_directory_authority(backup_anchor).map_err(SetupError::from)?;
    // Repository guards precede optional subsystem locks so an extra lock on
    // the repository sentinel refuses nonblockingly rather than self-waiting.
    let contexts = [
        resolve_secret_git_context_inner(path, false, false, false)?,
        resolve_secret_git_context_inner(options.backup_path, false, false, true)?,
    ];
    let mut repos: Vec<_> = contexts
        .iter()
        .flatten()
        .map(|(repo, _)| repo.clone())
        .collect();
    repos.sort();
    repos.dedup();
    let mutexes: Vec<_> = if options.dry_run {
        Vec::new()
    } else {
        repos
            .iter()
            .map(|repo| {
                crate::GitRepoLocks::global()
                    .lock_for_with_timeout(repo, std::time::Duration::from_secs(1))
            })
            .collect::<Result<_, _>>()
            .map_err(SetupError::from)?
    };
    let _mutex_guards: Vec<_> = mutexes
        .iter()
        .map(|mutex| crate::git_lock::lock_mutex_with_timeout(mutex, std::time::Duration::ZERO))
        .collect::<Result<_, _>>()
        .map_err(SetupError::from)?;
    let mut flock_guards = Vec::new();
    if !options.dry_run {
        for repo in &repos {
            let guard = crate::RepoFlock::acquire_with_timeout(repo, std::time::Duration::ZERO)
                .map_err(SetupError::from)?;
            if !guard.is_real() {
                return Err(SetupError::Other(format!(
                    "cannot serialize config transaction in {}",
                    repo.display()
                ))
                .into());
            }
            flock_guards.push(guard);
        }
    }
    let _subsystem_guards = if options.dry_run {
        None
    } else {
        Some(acquire_subsystem_locks()?)
    };
    let verify_repositories = || -> Result<(), SetupError> {
        let observed = [
            resolve_secret_git_context_inner(path, false, true, false)?,
            resolve_secret_git_context_inner(options.backup_path, false, true, true)?,
        ];
        if contexts != observed {
            return Err(invalid_setup_path(
                "config transaction",
                path,
                "changed Git repository authority",
            ));
        }
        Ok(())
    };
    verify_repositories()?;
    let Some(source) = read_setup_file_with_authority(path, "config", Some(&authority))? else {
        return Ok(None);
    };
    let output = transform(source.content.as_bytes())?;
    let verify_source = || -> Result<(), SetupError> {
        revalidate_setup_directory_authority(backup_anchor, &backup_authority)?;
        if let Some(lock) = path_lock.as_ref() {
            revalidate_config_transform_lock(path, &authority, lock)?;
        }
        let observed = read_setup_file_with_authority(path, "config", Some(&authority))?;
        if !observed
            .as_ref()
            .is_some_and(|observed| setup_snapshots_match(&source, observed))
        {
            return Err(SetupError::ConfigSourceChanged(path.to_path_buf()));
        }
        Ok(())
    };
    verify_source()?;
    let Some(output) = output.filter(|output| output != source.content.as_bytes()) else {
        return Ok(None);
    };
    if u64::try_from(output.len()).unwrap_or(u64::MAX) > SETUP_CONFIG_FILE_MAX_BYTES
        || std::str::from_utf8(&output).is_err()
    {
        return Err(invalid_setup_path("transformed config", path, "must be bounded UTF-8").into());
    }
    let secret = options.contains_literal_secret
        || config_contains_literal_secret(source.content.as_bytes())
        || config_contains_literal_secret(&output);
    let artifact_paths = std::cell::RefCell::new(Vec::<PathBuf>::new());
    let verify_exact_artifact = |artifact: &Path| -> Result<(), SetupError> {
        revalidate_setup_directory_authority(parent, &authority)?;
        revalidate_setup_directory_authority(backup_anchor, &backup_authority)?;
        if let Some(lock) = path_lock.as_ref() {
            revalidate_config_transform_lock(path, &authority, lock)?;
        }
        verify_repositories()?;
        let context = resolve_secret_git_context_inner(artifact, false, true, true)?;
        if context
            .as_ref()
            .is_some_and(|(repo, _)| !repos.contains(repo))
        {
            return Err(invalid_setup_path(
                "config artifact",
                artifact,
                "changed Git repository authority",
            ));
        }
        verify_existing_secret_git_protection(artifact, context.as_ref(), false)
    };
    let protect_artifact = |artifact: &Path| -> Result<(), SetupError> {
        if secret {
            // Representative ignore probes cannot detect a negation targeting
            // a generated name. Verify the actual name before it receives
            // bytes or a retained secret inode, then remember it for the final
            // index/ignore check under the same repository guards.
            verify_exact_artifact(artifact)?;
            artifact_paths.borrow_mut().push(artifact.to_path_buf());
        }
        Ok(())
    };
    let verify_exposure = || -> Result<(), SetupError> {
        revalidate_setup_directory_authority(parent, &authority)?;
        revalidate_setup_directory_authority(backup_anchor, &backup_authority)?;
        if let Some(lock) = path_lock.as_ref() {
            revalidate_config_transform_lock(path, &authority, lock)?;
        }
        verify_repositories()?;
        if secret {
            verify_existing_secret_git_protection(path, contexts[0].as_ref(), true)?;
            verify_existing_secret_git_protection(options.backup_path, contexts[1].as_ref(), true)?;
            for artifact in artifact_paths.borrow().iter() {
                verify_exact_artifact(artifact)?;
            }
        }
        revalidate_setup_directory_authority(parent, &authority)?;
        revalidate_setup_directory_authority(backup_anchor, &backup_authority)?;
        Ok(())
    };
    verify_exposure()?;
    let view = ConfigTransformSnapshot {
        before: source.content.as_bytes(),
        after: &output,
        before_mode: source.recorded_mode,
        after_mode: if secret {
            0o600
        } else {
            (options.permissions & 0o777) | 0o600
        },
    };
    if options.dry_run {
        return finish(&view).map(Some);
    }
    // The caller chooses a fresh per-action path. Refuse existing backups;
    // never overwrite evidence from another mutation or follow a link.
    ensure_setup_parent_dir(options.backup_path, "config backup")?;
    let backup_parent = options
        .backup_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let backup_parent_authority =
        open_setup_directory_authority(backup_parent).map_err(SetupError::from)?;
    if read_setup_file_with_authority(
        options.backup_path,
        "config backup",
        Some(&backup_parent_authority),
    )?
    .is_some()
    {
        return Err(
            invalid_setup_path("config backup", options.backup_path, "already exists").into(),
        );
    }
    verify_exposure()?;
    verify_source()?;
    let backup = write_audited_setup_file(
        options.backup_path,
        view.before,
        0o600,
        None,
        &backup_parent_authority,
        &protect_artifact,
    )?;
    if backup.content.as_bytes() != view.before // ubs:ignore -- private backup integrity check, not an authentication oracle.
        || backup.link_count != 1
        // ubs:ignore -- compares public permission bits, not secret bytes.
        || (cfg!(unix) && backup.recorded_mode & 0o7777 != 0o600)
    {
        return Err(invalid_setup_path(
            "config backup",
            options.backup_path,
            "failed verbatim verification",
        )
        .into());
    }
    let verify_backup = || -> Result<(), SetupError> {
        let observed = read_setup_file_with_authority(
            options.backup_path,
            "config backup",
            Some(&backup_parent_authority),
        )?;
        if !observed
            .as_ref()
            .is_some_and(|observed| setup_snapshots_match(&backup, observed))
        {
            return Err(invalid_setup_path(
                "config backup",
                options.backup_path,
                "changed after verbatim verification",
            ));
        }
        Ok(())
    };
    verify_exposure()?;
    verify_source()?;
    prepare(&view)?;
    verify_exposure()?;
    verify_source()?;
    verify_backup()?;
    let published = write_audited_setup_file(
        path,
        view.after,
        view.after_mode,
        Some(&source),
        &authority,
        &protect_artifact,
    )?;
    verify_exposure()?;
    let observed = read_setup_file_with_authority(path, "config", Some(&authority))?;
    if !observed
        .as_ref()
        .is_some_and(|observed| setup_snapshots_match(&published, observed))
    {
        return Err(invalid_setup_path("config", path, "publication was not confirmed").into());
    }
    verify_backup()?;
    let result = finish(&view).map(Some);
    // The collection owns the repository locks through the completion
    // observer; releasing it earlier would detach the receipt from authority.
    drop(flock_guards);
    result
}

fn write_config_atomic_inner(
    action: &ConfigAction,
    contains_literal_secret: bool,
) -> Result<ActionOutcome, SetupError> {
    transform_config_atomic_inner(
        &action.file_path,
        action.permissions,
        action.backup,
        contains_literal_secret,
        None,
        false,
        &|existing| match &action.content {
            ConfigContent::JsonMerge {
                servers_key,
                server_name,
                server_value,
                reconcile_omp_user_runtime_lists,
            } => {
                if action.platform == AgentPlatform::Omp {
                    debug_assert_eq!(*servers_key, "mcpServers");
                    merge_omp_mcp_server(
                        existing,
                        server_name,
                        server_value.clone(),
                        *reconcile_omp_user_runtime_lists,
                    )
                } else {
                    merge_mcp_server(existing, servers_key, server_name, server_value.clone())
                }
            }
            ConfigContent::ClaudeLocalScopeMcp {
                project_path,
                server_name,
                server_value,
            } => merge_claude_local_scope_mcp(
                existing,
                project_path,
                server_name,
                server_value.clone(),
            ),
            ConfigContent::JsonFull(val) => Ok(serde_json::to_string_pretty(val)? + "\n"),
            ConfigContent::HooksMerge {
                project_slug,
                agent_name,
            } => merge_claude_hooks(existing, project_slug, agent_name),
            ConfigContent::TomlSection {
                section_header,
                key_values,
            } => merge_toml_section(existing, section_header, key_values),
        },
    )
}

#[allow(clippy::too_many_lines)]
fn transform_config_atomic_inner(
    path: &Path,
    permissions: u32,
    backup: bool,
    contains_literal_secret: bool,
    authority: Option<&SetupDirectoryAuthority>,
    secret_protected: bool,
    transform: &impl Fn(Option<&str>) -> Result<String, SetupError>,
) -> Result<ActionOutcome, SetupError> {
    ensure_setup_parent_dir(path, "config file")?;
    validate_setup_file_target(path, "config file")?;
    let Some(authority) = authority else {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let authority = open_setup_directory_authority(parent)?;
        revalidate_setup_directory_authority(parent, &authority)?;
        return transform_config_atomic_inner(
            path,
            permissions,
            backup,
            contains_literal_secret,
            Some(&authority),
            secret_protected,
            transform,
        );
    };

    // Read through the same no-follow discipline as the write path. Treating
    // an arbitrary read failure as "missing" would let setup overwrite an
    // unreadable or non-UTF config without a backup.
    let existing_file = read_setup_file_with_authority(path, "config file", Some(authority))?;
    let existing = existing_file
        .as_ref()
        .map(|snapshot| snapshot.content.as_str());
    let new_content = transform(existing)?;

    let existing_may_contain_secret = existing.is_some_and(|content| {
        content.contains("Bearer ") || content.contains("HTTP_BEARER_TOKEN")
    });
    let output_contains_literal_secret = new_content.contains("Bearer ");
    let secret_write =
        contains_literal_secret || existing_may_contain_secret || output_contains_literal_secret;

    // Published configs and backups must remain readable and writable by
    // their owner. Narrow non-owner access without intersecting away owner
    // bits (e.g. 0040 & 0600 would publish an unusable mode-0000 file).
    // Secret-bearing input or output always caps the requested mode at 0600.
    let requested_permissions = if secret_write { 0o600 } else { permissions };
    #[cfg(unix)]
    let effective_permissions = existing_file
        .as_ref()
        .map_or(requested_permissions, |snapshot| {
            snapshot.permissions & requested_permissions
        })
        | 0o600;
    #[cfg(not(unix))]
    let effective_permissions = requested_permissions;
    #[cfg(unix)]
    let permissions_need_tightening = existing_file
        .as_ref()
        .is_some_and(|snapshot| snapshot.permissions != effective_permissions); // ubs:ignore -- compares public permission bits, not secret bytes.
    #[cfg(not(unix))]
    let permissions_need_tightening = false;
    let topology_needs_detaching = existing_file
        .as_ref()
        .is_some_and(|snapshot| snapshot.link_count != 1);

    if secret_write && !secret_protected {
        return with_secret_config_git_protection_bound(path, Some(authority), |authority| {
            // Re-read and re-render after acquiring the repository authority.
            // Otherwise the caller could carry stale bytes across the lock
            // boundary and overwrite a concurrent, serialized config update.
            transform_config_atomic_inner(
                path,
                permissions,
                backup,
                contains_literal_secret,
                Some(authority),
                true,
                transform,
            )
        });
    }

    // Check if unchanged
    if existing == Some(new_content.as_str())
        && !permissions_need_tightening
        && !topology_needs_detaching
    {
        return Ok(ActionOutcome::Unchanged);
    }

    let was_existing = existing.is_some();

    write_setup_file_atomic_with_authority(
        path,
        new_content.as_bytes(),
        effective_permissions,
        "config file",
        existing_file.as_ref(),
        backup,
        Some(authority),
    )?;

    if was_existing {
        Ok(ActionOutcome::Updated)
    } else {
        Ok(ActionOutcome::Created)
    }
}

// ---------------------------------------------------------------------------
// Orchestration
// ---------------------------------------------------------------------------

fn project_secret_gitignore_error(
    params: &SetupParams,
    platforms: &[AgentPlatform],
    project_token_paths: &std::collections::BTreeSet<PathBuf>,
) -> Option<String> {
    if params.dry_run {
        return None;
    }
    let gitignore = params.project_dir.join(".gitignore");
    let mut entries = vec![".env".to_string()];
    for platform in platforms {
        for file in platform.project_local_secret_files() {
            let entry = (*file).to_string();
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }
    for path in project_token_paths {
        let Ok(relative) = path.strip_prefix(&params.project_dir) else {
            continue;
        };
        let relative = match gitignore_relative_path(relative) {
            Ok(relative) => relative,
            Err(error) => return Some(error.to_string()),
        };
        let entry = format!("/{}", escape_gitignore_literal(&relative));
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    let entry_refs = entries.iter().map(String::as_str).collect::<Vec<_>>();
    ensure_gitignore_entries(&gitignore, &entry_refs)
        .err()
        .map(|error| error.to_string())
}

fn omp_setup_authority_preflight(
    params: &SetupParams,
    platforms: &[AgentPlatform],
) -> Option<SetupResult> {
    if !platforms.contains(&AgentPlatform::Omp) {
        return None;
    }
    let error = omp_active_user_config_path(params).err()?;
    let requested_path = params.omp_user_config_path_override.as_deref().map_or_else(
        || "<unresolved>".to_string(),
        |path| path.display().to_string(),
    );
    Some(SetupResult {
        platform: AgentPlatform::Omp.display_name().to_string(),
        actions: vec![ActionResult {
            file_path: requested_path,
            description: "Oh My Pi (OMP) active-profile MCP authority preflight".to_string(),
            outcome: ActionOutcome::Failed(format!(
                "refusing OMP setup before writing any config bytes: {error}"
            )),
        }],
    })
}

/// Run the full setup flow.
#[must_use]
pub fn run_setup(params: &SetupParams) -> Vec<SetupResult> {
    let platforms = params
        .agents
        .clone()
        .unwrap_or_else(|| AgentPlatform::ALL.to_vec());
    if platforms.contains(&AgentPlatform::Claude)
        && let Some(path) = invalid_claude_config_override(params)
    {
        return vec![SetupResult {
            platform: AgentPlatform::Claude.display_name().to_string(),
            actions: vec![ActionResult {
                file_path: path.display().to_string(),
                description: "Claude Code active-profile MCP authority preflight".to_string(),
                outcome: ActionOutcome::Failed(
                    "CLAUDE_CONFIG_DIR must resolve to an absolute, traversal-free UTF-8 directory; no configuration was written".to_string(),
                ),
            }],
        }];
    }
    if let Some(failure) = omp_setup_authority_preflight(params, &platforms) {
        return vec![failure];
    }
    let project_token_paths = if params.token.is_empty() {
        std::collections::BTreeSet::new()
    } else {
        platforms
            .iter()
            .flat_map(|platform| platform.config_actions(params))
            .filter(|action| {
                expected_authorization_for_action(action, &params.token).is_some()
                    && action.file_path.strip_prefix(&params.project_dir).is_ok()
            })
            .map(|action| action.file_path)
            .collect::<std::collections::BTreeSet<_>>()
    };

    // Establish project-secret exclusions before writing any token-bearing
    // client config. Reporting success after a symlinked, unreadable, or
    // otherwise unmodifiable `.gitignore` would leave a live bearer token
    // exposed to the next `git add -A`.
    let gitignore_error = project_secret_gitignore_error(params, &platforms, &project_token_paths);

    let mut results = Vec::new();

    for platform in &platforms {
        let actions = platform.config_actions(params);
        let mut action_results = Vec::new();

        for action in &actions {
            let is_token_bearing_project_config = project_token_paths.contains(&action.file_path);
            let contains_literal_secret =
                expected_authorization_for_action(action, &params.token).is_some();
            let outcome = if let Some(error) = gitignore_error.as_deref()
                && is_token_bearing_project_config
            {
                ActionOutcome::Failed(format!(
                    "refusing to write a token-bearing project config because .gitignore could not be secured: {error}"
                ))
            } else if params.dry_run
                && contains_literal_secret
                && action
                    .file_path
                    .parent()
                    .is_some_and(std::path::Path::exists)
            {
                match preflight_secret_config_not_git_tracked(&action.file_path) {
                    Ok(()) => ActionOutcome::Skipped,
                    Err(error) => ActionOutcome::Failed(format!(
                        "dry-run preflight refused a token-bearing config: {error}"
                    )),
                }
            } else if params.dry_run {
                ActionOutcome::Skipped
            } else {
                match write_config_atomic(action, contains_literal_secret) {
                    Ok(o) => o,
                    Err(e) => ActionOutcome::Failed(e.to_string()),
                }
            };

            action_results.push(ActionResult {
                file_path: action.file_path.display().to_string(),
                description: action.description.clone(),
                outcome,
            });
        }

        results.push(SetupResult {
            platform: platform.display_name().to_string(),
            actions: action_results,
        });
    }

    results
}

// ---------------------------------------------------------------------------
// Status checking
// ---------------------------------------------------------------------------

/// Status of an agent's configuration.
#[derive(Debug, Serialize)]
pub struct AgentConfigStatus {
    pub platform: String,
    pub slug: String,
    pub detected: bool,
    pub config_files: Vec<ConfigFileStatus>,
}

/// Why a client config differs from the expected Agent Mail entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigDriftReason {
    Ok,
    MissingFile,
    MissingServerEntry,
    LegacyStdio,
    StaleHttpPath,
    WrongBearerHeader,
    WrongStartupTimeout,
    DisabledServer,
    ProjectConfigDisabled,
    DuplicateServerEntries,
    UnsupportedConfig,
}

impl ConfigDriftReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::MissingFile => "missing_file",
            Self::MissingServerEntry => "missing_server_entry",
            Self::LegacyStdio => "legacy_stdio",
            Self::StaleHttpPath => "stale_http_path",
            Self::WrongBearerHeader => "wrong_bearer_header",
            Self::WrongStartupTimeout => "wrong_startup_timeout",
            Self::DisabledServer => "disabled_server",
            Self::ProjectConfigDisabled => "project_config_disabled",
            Self::DuplicateServerEntries => "duplicate_server_entries",
            Self::UnsupportedConfig => "unsupported_config",
        }
    }
}

impl fmt::Display for ConfigDriftReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Operator-facing severity for a setup drift finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigDriftRisk {
    None,
    Low,
    Medium,
    High,
}

impl ConfigDriftRisk {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl fmt::Display for ConfigDriftRisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Status of a single config file.
#[derive(Debug, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct ConfigFileStatus {
    #[serde(skip_serializing)]
    pub path: String,
    /// Whether OMP's separate active user config contributes to this file's
    /// effective-runtime drift. Kept out of JSON because the public drift
    /// reasons and remediation already describe the operator-facing result.
    #[serde(skip_serializing)]
    pub omp_active_user_config_drift: bool,
    /// Whether another OMP MCP discovery input contributes a distinct live Agent
    /// Mail alias that is not shadowed by the canonical primary entry.
    #[serde(skip_serializing)]
    pub omp_mcp_alias_drift: bool,
    /// Whether OMP's effective settings authority either excludes project MCP
    /// sources or could not be evaluated safely.
    #[serde(skip_serializing)]
    pub omp_settings_config_drift: bool,
    /// Exact file contents evaluated for this verdict. Startup self-heal uses
    /// these non-serialized observations to bind a healthy status result to
    /// the fingerprint it caches, including OMP's separate user authority.
    #[serde(skip_serializing)]
    pub status_observations: Vec<ConfigStatusFileObservation>,
    #[serde(rename = "path")]
    pub redacted_path: String,
    pub exists: bool,
    pub has_server_entry: bool,
    pub url_matches: bool,
    pub expected_url: String,
    pub actual_url: Option<String>,
    pub entry_locations: Vec<String>,
    pub current_entry: Option<Value>,
    pub expected_entry: Value,
    pub drift_reasons: Vec<ConfigDriftReason>,
    pub primary_drift_reason: ConfigDriftReason,
    pub risk: ConfigDriftRisk,
    pub remediation: String,
}

/// A content witness captured by the same read that produced setup status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigStatusFileObservation {
    /// Display form of the exact path read by status.
    pub path: String,
    /// Whether that read observed a regular file.
    pub exists: bool,
    /// SHA-256 of the UTF-8 bytes status parsed, when a regular file was read.
    pub content_sha256: Option<String>,
}

impl ConfigFileStatus {
    /// Treat this file's current URL as acceptable after a caller-specific override.
    pub fn mark_url_matches(&mut self) {
        self.url_matches = true;
        self.drift_reasons
            .retain(|reason| *reason != ConfigDriftReason::StaleHttpPath);
        self.refresh_drift_summary();
    }

    fn refresh_drift_summary(&mut self) {
        self.primary_drift_reason = primary_drift_reason(&self.drift_reasons);
        self.risk = risk_for_drift_reasons(&self.drift_reasons);
        if self.primary_drift_reason == ConfigDriftReason::Ok {
            self.remediation = "no action".to_string();
        }
    }
}

// Resolve without probing rejected paths or silently selecting the default profile.
fn invalid_claude_config_override(params: &SetupParams) -> Option<PathBuf> {
    let home = params.home_dir_override.clone().or_else(dirs::home_dir);
    claude_user_base(
        &std::env::current_dir().unwrap_or_default(),
        home.as_deref().unwrap_or_else(|| Path::new("~")),
    )
    .err()
}

/// Check config status for detected agents.
#[must_use]
pub fn check_status(params: &SetupParams) -> Vec<AgentConfigStatus> {
    let platforms = params
        .agents
        .clone()
        .unwrap_or_else(|| AgentPlatform::ALL.to_vec());
    let url = params.server_url();

    let mut statuses = Vec::new();

    for platform in &platforms {
        if *platform == AgentPlatform::Claude
            && let Some(path) = invalid_claude_config_override(params)
        {
            let home = params.home_dir_override.clone().or_else(dirs::home_dir);
            statuses.push(AgentConfigStatus {
                platform: platform.display_name().to_string(),
                slug: platform.slug().to_string(),
                detected: false,
                config_files: vec![ConfigFileStatus {
                    redacted_path: redact_path_for_status(&path, home.as_deref()),
                    path: path.display().to_string(),
                    omp_active_user_config_drift: false,
                    omp_mcp_alias_drift: false,
                    omp_settings_config_drift: false,
                    status_observations: Vec::new(),
                    exists: false,
                    has_server_entry: false,
                    url_matches: false,
                    expected_url: url.clone(),
                    actual_url: None,
                    entry_locations: Vec::new(),
                    current_entry: None,
                    expected_entry: Value::Null,
                    drift_reasons: vec![ConfigDriftReason::UnsupportedConfig],
                    primary_drift_reason: ConfigDriftReason::UnsupportedConfig,
                    risk: risk_for_drift_reasons(&[ConfigDriftReason::UnsupportedConfig]),
                    remediation:
                        "Set CLAUDE_CONFIG_DIR to an absolute, traversal-free UTF-8 directory"
                            .to_string(),
                }],
            });
            continue;
        }
        let mut actions = platform.config_actions(params);
        if *platform == AgentPlatform::Omp
            && actions.is_empty()
            && omp_active_user_config_path(params).is_err()
        {
            // Planning deliberately exposes no writable OMP action when the
            // active user authority is unresolved. Status still needs a
            // non-writable diagnostic target so it can report the failure
            // instead of returning an empty, false-green platform result.
            actions.push(platform.omp_project_action(&url, &params.token, &params.project_dir));
        }
        let mut file_statuses = Vec::new();

        for action in &actions {
            // Skip hooks for status check
            if matches!(action.content, ConfigContent::HooksMerge { .. }) {
                continue;
            }
            file_statuses.push(config_file_status_for_action(action, params, &url));
        }

        statuses.push(AgentConfigStatus {
            platform: platform.display_name().to_string(),
            slug: platform.slug().to_string(),
            detected: false, // caller fills this from detect_installed_agents
            config_files: file_statuses,
        });
    }

    statuses
}

#[derive(Debug)]
struct ConfigContentAnalysis {
    has_server_entry: bool,
    url_matches: bool,
    actual_url: Option<String>,
    entry_locations: Vec<String>,
    current_entry: Option<Value>,
    drift_reasons: Vec<ConfigDriftReason>,
}

struct OmpActiveUserConfigInspection {
    path: PathBuf,
    observation: ConfigStatusFileObservation,
    disabled: bool,
    unsupported: bool,
}

struct OmpMcpAliasInspection {
    observations: Vec<ConfigStatusFileObservation>,
    conflict_paths: Vec<PathBuf>,
    unsupported_paths: Vec<PathBuf>,
}

impl OmpMcpAliasInspection {
    const fn has_drift(&self) -> bool {
        !self.conflict_paths.is_empty() || !self.unsupported_paths.is_empty()
    }
}

fn apply_omp_mcp_authority_drift(
    reasons: &mut Vec<ConfigDriftReason>,
    drift: &OmpMcpAliasInspection,
) {
    if !drift.unsupported_paths.is_empty() {
        push_drift_reason(reasons, ConfigDriftReason::UnsupportedConfig);
    }
    if !drift.conflict_paths.is_empty() {
        push_drift_reason(reasons, ConfigDriftReason::DuplicateServerEntries);
    }
}

struct OmpSettingsAuthorityInspection {
    observations: Vec<ConfigStatusFileObservation>,
    merged_mcp_settings: Option<Value>,
    configured_extensions: Option<OmpSourcedSetting>,
    disabled_providers: Option<OmpSourcedSetting>,
    enabled_providers: Option<OmpSourcedSetting>,
    project_config_enabled: bool,
    effective_source: Option<PathBuf>,
    unsupported_path: Option<PathBuf>,
}

struct OmpSourcedSetting {
    value: Value,
    source_path: PathBuf,
    project_level: bool,
}

#[derive(Clone, Copy)]
struct OmpProviderSwitches<'a> {
    disabled: &'a [Value],
    enabled: &'a [Value],
}

impl OmpSettingsAuthorityInspection {
    fn provider_switches(&self) -> Result<OmpProviderSwitches<'_>, &Path> {
        fn ids(setting: Option<&OmpSourcedSetting>) -> Result<&[Value], &Path> {
            let Some(setting) = setting else {
                return Ok(&[]);
            };
            setting
                .value
                .as_array()
                .filter(|values| values.iter().all(Value::is_string))
                .map(Vec::as_slice)
                .ok_or(setting.source_path.as_path())
        }
        Ok(OmpProviderSwitches {
            disabled: ids(self.disabled_providers.as_ref())?,
            enabled: ids(self.enabled_providers.as_ref())?,
        })
    }
}

impl OmpProviderSwitches<'_> {
    fn allows(self, provider: &str) -> bool {
        !self.disabled.iter().any(|id| id == provider)
    }

    fn foreign_user_enabled(self, provider: &str) -> bool {
        self.allows(provider)
            && (self.enabled.iter().any(|id| {
                id == provider
                    || id == "*"
                    || id == "all"
                    || (provider == "claude-plugins" && id == "claude")
            }) || (provider == "claude"
                && std::env::var("CLAUDE_CONFIG_DIR").is_ok_and(|dir| !dir.trim().is_empty())))
    }
}

#[derive(Default)]
struct OmpExtensionAuthorityInspection {
    sources: Vec<OmpMcpAuthoritySource>,
    observations: Vec<ConfigStatusFileObservation>,
    unsupported_paths: Vec<PathBuf>,
}

// Discovery is a synchronous control-plane read. Refuse excessive fan-out
// instead of letting an extension array turn each status check into a crawl.
const OMP_CONFIGURED_EXTENSION_MAX_ROOTS: usize = 128;
const OMP_PLUGIN_MAX_ANCESTORS: usize = 64;

struct OmpInstalledExtension {
    name: String,
    root: PathBuf,
    logical_root: PathBuf,
    project_level: bool,
}

fn read_omp_plugin_json(
    path: &Path,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Option<Map<String, Value>>, ()> {
    let content = read_setup_file(path, "OMP plugin authority");
    inspection
        .observations
        .push(config_status_file_observation(path, &content));
    match content {
        Ok(None) => Ok(None),
        Ok(Some(snapshot)) => {
            if let Ok(Value::Object(object)) = serde_json::from_str(&snapshot.content) {
                Ok(Some(object))
            } else {
                inspection.unsupported_paths.push(path.to_path_buf());
                Err(())
            }
        }
        Err(_) => {
            inspection.unsupported_paths.push(path.to_path_buf());
            Err(())
        }
    }
}

// Directory decisions are cache authorities too: creating a node_modules or
// project anchor can activate a provider without changing any existing file.
// The CLI's fingerprint reader represents directories by exists=true and no
// content hash, and re-enumerates selected package paths on every cache check.
fn observe_omp_plugin_path(
    path: &Path,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Option<std::fs::Metadata>, ()> {
    let metadata = std::fs::metadata(path);
    let observation = if metadata.as_ref().is_ok_and(std::fs::Metadata::is_file) {
        config_status_file_observation(path, &read_setup_file(path, "OMP plugin anchor"))
    } else {
        ConfigStatusFileObservation {
            path: path.display().to_string(),
            exists: metadata.is_ok(),
            content_sha256: None,
        }
    };
    inspection.observations.push(observation);
    match metadata {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => {
            inspection.unsupported_paths.push(path.to_path_buf());
            Err(())
        }
    }
}

fn omp_plugin_paths_equal(left: &Path, right: &Path) -> bool {
    let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

fn omp_user_plugins_root(
    params: &SetupParams,
    config_dir: &Path,
    home: &Path,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<PathBuf, ()> {
    let base = home.join(config_dir);
    // getPluginsDir(home) deliberately short-circuits profile/XDG resolution
    // for an isolated SDK home. Production passes the actual home instead.
    if params.home_dir_override.is_some()
        && home_dir_for_omp_setup().is_none_or(|actual| !omp_plugin_paths_equal(home, &actual))
    {
        return Ok(base.join("plugins"));
    }
    let resolve = || -> Result<(PathBuf, bool, Option<String>), SetupError> {
        let omp_profile = utf8_env_value_for_setup("OMP_PROFILE")?;
        let pi_profile = utf8_env_value_for_setup("PI_PROFILE")?;
        let profile = omp_profile.or(pi_profile).and_then(|profile| {
            let profile = profile.trim();
            (!profile.is_empty() && profile != "default").then(|| profile.to_string())
        });
        if profile
            .as_deref()
            .is_some_and(|name| normalize_omp_profile_name(name).is_none())
        {
            return Err(SetupError::Other("invalid OMP plugin profile".to_string()));
        }
        let root = profile
            .as_ref()
            .map_or_else(|| base.clone(), |name| base.join("profiles").join(name));
        let default_agent = root.join("agent");
        let active_agent = omp_active_user_config_path(params)?
            .parent()
            .ok_or_else(|| SetupError::Other("missing OMP agent directory".to_string()))?
            .to_path_buf();
        Ok((
            root,
            omp_plugin_paths_equal(&default_agent, &active_agent),
            profile,
        ))
    };
    let (mut root, default_agent, profile) = resolve().map_err(|_| {
        inspection.unsupported_paths.push(base.clone());
    })?;
    if cfg!(any(target_os = "linux", target_os = "macos")) && default_agent {
        let xdg = utf8_env_value_for_setup("XDG_DATA_HOME").map_err(|_| {
            inspection.unsupported_paths.push(base.clone());
        })?;
        if let Some(xdg) = xdg.filter(|value| !value.is_empty()) {
            let xdg = resolve_omp_agent_dir_override(&params.project_dir, &xdg)
                .map_err(|_| inspection.unsupported_paths.push(base.clone()))?;
            let app_root = xdg.join("omp");
            let candidate = profile.as_ref().map_or_else(
                || app_root.clone(),
                |name| app_root.join("profiles").join(name),
            );
            if let Some(metadata) = observe_omp_plugin_path(&candidate, inspection)? {
                if !metadata.is_dir() {
                    inspection.unsupported_paths.push(candidate);
                    return Err(());
                }
                root = candidate;
            }
        }
    }
    Ok(root.join("plugins"))
}

fn omp_project_plugins_root(
    params: &SetupParams,
    home: &Path,
    config_dir: &Path,
    user_root: &Path,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Option<PathBuf>, ()> {
    let temp = std::env::temp_dir();
    let mut ancestors = Vec::new();
    for directory in params.project_dir.ancestors() {
        if [
            home,
            temp.as_path(),
            Path::new("/tmp"),
            Path::new("/var/tmp"),
        ]
        .iter()
        .any(|ceiling| omp_plugin_paths_equal(directory, ceiling))
        {
            break;
        }
        if ancestors.len() == OMP_PLUGIN_MAX_ANCESTORS {
            inspection
                .unsupported_paths
                .push(params.project_dir.clone());
            return Err(());
        }
        ancestors.push(directory);
    }
    let is_user = |directory: &Path| {
        let candidate = directory.join(config_dir);
        omp_plugin_paths_equal(&candidate, &home.join(config_dir))
            || user_root
                .parent()
                .is_some_and(|root| omp_plugin_paths_equal(&candidate, root))
    };
    let mut nearest_git = None;
    let mut git_anchor = None;
    for (index, directory) in ancestors.iter().enumerate() {
        if observe_omp_plugin_path(&directory.join(".git"), inspection)?.is_some() {
            nearest_git.get_or_insert(index);
            if !is_user(directory) {
                git_anchor = Some(*directory);
                break;
            }
        }
    }
    let active_agent = omp_active_user_config_path(params)
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    for (index, directory) in ancestors.iter().enumerate() {
        let candidate = directory.join(config_dir);
        if !observe_omp_plugin_path(&candidate, inspection)?.is_some_and(|meta| meta.is_dir())
            || is_user(directory)
        {
            continue;
        }
        if nearest_git.is_none_or(|git| index > git) {
            let agent = candidate.join("agent");
            if observe_omp_plugin_path(&agent, inspection)?.is_some_and(|meta| meta.is_dir())
                && active_agent
                    .as_ref()
                    .is_none_or(|active| !omp_plugin_paths_equal(&agent, active))
            {
                continue;
            }
        }
        return Ok(Some(candidate.join("plugins")));
    }
    Ok(git_anchor.map(|directory| directory.join(config_dir).join("plugins")))
}

fn omp_plugin_package_name_is_safe(name: &str) -> bool {
    let component = |value: &str| {
        !value.is_empty()
            && !matches!(value, "." | "..")
            && !value.ends_with('.')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    name.len() <= 214
        && name.strip_prefix('@').map_or_else(
            || component(name),
            |scoped| {
                scoped
                    .split_once('/')
                    .is_some_and(|(scope, package)| component(scope) && component(package))
            },
        )
}

fn omp_json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn omp_plugin_object_keys(object: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<_> = object.keys().cloned().collect();
    // JavaScript Object.keys puts canonical array-index strings first. Rust's
    // preserve_order map already retains insertion order for all other keys;
    // stable sorting leaves those in place, including 01 and 4294967295.
    names.sort_by_key(|name| {
        name.parse::<u32>()
            .ok()
            .filter(|index| *index != u32::MAX && index.to_string() == *name)
            .map_or((true, 0), |index| (false, index))
    });
    names
}

fn omp_project_disabled_plugins(
    params: &SetupParams,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<std::collections::HashSet<String>, ()> {
    // Use config.ts#getConfigDirPaths, not loader.ts's stale .omp/.pi comment.
    for directory in [".omp", ".claude", ".codex", ".gemini"] {
        let path = params
            .project_dir
            .join(directory)
            .join("plugin-overrides.json");
        let Ok(Some(document)) = read_omp_plugin_json(&path, inspection) else {
            continue;
        };
        let Some(disabled) = document.get("disabled").filter(|value| !value.is_null()) else {
            return Ok(std::collections::HashSet::default());
        };
        let Some(disabled) = disabled.as_array().filter(|values| {
            values.len() <= OMP_CONFIGURED_EXTENSION_MAX_ROOTS
                && values.iter().all(Value::is_string)
        }) else {
            inspection.unsupported_paths.push(path);
            return Err(());
        };
        return Ok(disabled
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect());
    }
    Ok(std::collections::HashSet::default())
}

#[allow(clippy::too_many_lines)]
fn collect_omp_installed_extensions(
    root: &Path,
    project_level: bool,
    disabled: &std::collections::HashSet<String>,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Vec<OmpInstalledExtension>, ()> {
    let modules = root.join("node_modules");
    if observe_omp_plugin_path(&modules, inspection)?.is_none() {
        return Ok(Vec::new());
    }
    if !matches!(
        check_setup_real_directory(&modules, "OMP installed plugins", false),
        Ok(true)
    ) {
        inspection.unsupported_paths.push(modules);
        return Err(());
    }
    let package_path = root.join("package.json");
    let package = read_omp_plugin_json(&package_path, inspection)?;
    let dependencies = match package
        .as_ref()
        .and_then(|object| object.get("dependencies"))
    {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(dependencies)) => dependencies.clone(),
        Some(_) => {
            inspection.unsupported_paths.push(package_path);
            return Err(());
        }
    };
    let lock_path = root.join("omp-plugins.lock.json");
    let lock = read_omp_plugin_json(&lock_path, inspection)?.unwrap_or_default();
    let runtime = match lock.get("plugins") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(plugins)) => plugins.clone(),
        Some(_) => {
            inspection.unsupported_paths.push(lock_path);
            return Err(());
        }
    };
    let mut names = omp_plugin_object_keys(&dependencies);
    for name in omp_plugin_object_keys(&runtime) {
        if !dependencies.contains_key(&name) {
            names.push(name);
        }
    }
    if names.len() > OMP_CONFIGURED_EXTENSION_MAX_ROOTS {
        inspection.unsupported_paths.push(root.to_path_buf());
        return Err(());
    }
    let mut extensions = Vec::new();
    for name in names {
        if !omp_plugin_package_name_is_safe(&name) {
            inspection.unsupported_paths.push(root.to_path_buf());
            return Err(());
        }
        let logical_root = modules.join(&name);
        let metadata = std::fs::symlink_metadata(&logical_root).ok();
        if observe_omp_plugin_path(&logical_root, inspection)?.is_none() {
            continue;
        }
        if package.is_some()
            && !dependencies.contains_key(&name)
            && !metadata.as_ref().is_some_and(setup_metadata_is_link_like)
        {
            continue;
        }
        let parent = logical_root.parent().ok_or(())?;
        if !matches!(
            check_setup_real_directory(parent, "OMP installed package parent", false),
            Ok(true)
        ) {
            inspection.unsupported_paths.push(logical_root);
            return Err(());
        }
        let canonical = std::fs::canonicalize(&logical_root).map_err(|_| {
            inspection.unsupported_paths.push(logical_root.clone());
        })?;
        if !omp_path_is_absolute_and_traversal_free(&canonical)
            || !matches!(
                check_setup_real_directory(&canonical, "OMP installed package", false),
                Ok(true)
            )
        {
            inspection.unsupported_paths.push(logical_root);
            return Err(());
        }
        let Some(manifest) = read_omp_plugin_json(&canonical.join("package.json"), inspection)?
        else {
            continue;
        };
        let manifest = manifest
            .get("omp")
            .filter(|value| omp_json_truthy(value))
            .or_else(|| manifest.get("pi"));
        let Some(manifest) = manifest.filter(|value| omp_json_truthy(value)) else {
            continue;
        };
        if !manifest.is_object() && !manifest.is_array() {
            inspection
                .unsupported_paths
                .push(canonical.join("package.json"));
            return Err(());
        }
        if runtime.get(&name).is_some_and(|state| {
            omp_json_truthy(state) && !state.get("enabled").is_some_and(omp_json_truthy)
        }) || disabled.contains(&name)
        {
            continue;
        }
        extensions.push(OmpInstalledExtension {
            name,
            root: canonical,
            logical_root,
            project_level,
        });
    }
    Ok(extensions)
}

fn omp_marketplace_enabled_overrides(
    params: &SetupParams,
    claude_dir: &Path,
    project_root: Option<&Path>,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Map<String, Value>, ()> {
    let mut paths = vec![claude_dir.join("settings.json")];
    let anchor = project_root.and_then(|root| root.parent()?.parent());
    for directory in anchor
        .into_iter()
        .chain(std::iter::once(params.project_dir.as_path()))
    {
        let directory = std::fs::canonicalize(directory).map_err(|_| {
            inspection.unsupported_paths.push(directory.to_path_buf());
        })?;
        for name in ["settings.json", "settings.local.json"] {
            let path = directory.join(".claude").join(name);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    let mut overrides = Map::new();
    for path in paths {
        if let Some(document) = read_omp_plugin_json(&path, inspection)?
            && let Some(values) = document.get("enabledPlugins").and_then(Value::as_object)
        {
            if values.len() > OMP_CONFIGURED_EXTENSION_MAX_ROOTS {
                inspection.unsupported_paths.push(path);
                return Err(());
            }
            for (id, enabled) in values {
                if enabled.is_boolean() {
                    overrides.insert(id.clone(), enabled.clone());
                }
            }
        }
    }
    Ok(overrides)
}

struct OmpMarketplaceInstall {
    id: String,
    path: String,
    registry: PathBuf,
    foreign_user: bool,
}

fn read_omp_marketplace_roots(
    path: &Path,
    claude_dir: Option<&Path>,
    project: bool,
    project_root: Option<&Path>,
    params: &SetupParams,
    roots: &mut Vec<OmpMarketplaceInstall>,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<(), ()> {
    let Some(document) = read_omp_plugin_json(path, inspection)? else {
        return Ok(());
    };
    let Some(plugins) = document
        .get("plugins")
        .and_then(Value::as_object)
        .filter(|plugins| {
            document.get("version").is_some_and(Value::is_number)
                && plugins.len() <= OMP_CONFIGURED_EXTENSION_MAX_ROOTS
        })
    else {
        inspection.unsupported_paths.push(path.to_path_buf());
        return Err(());
    };
    let active_project = project_root
        .and_then(|root| root.parent()?.parent())
        .unwrap_or(&params.project_dir);
    let overrides = if let Some(dir) = claude_dir.filter(|_| !plugins.is_empty()) {
        omp_marketplace_enabled_overrides(params, dir, project_root, inspection)?
    } else {
        Map::new()
    };
    let mut remaining = OMP_CONFIGURED_EXTENSION_MAX_ROOTS;
    for (id, entries) in plugins {
        let Some(entries) = entries.as_array().filter(|entries| !entries.is_empty()) else {
            continue;
        };
        if !id.contains('@') {
            continue;
        }
        remaining = remaining.checked_sub(entries.len()).ok_or_else(|| {
            inspection.unsupported_paths.push(path.to_path_buf());
        })?;
        // OMP user installs replace Claude entries even if all are disabled.
        // Project installs replace user entries only when one remains enabled.
        if claude_dir.is_none() && !project {
            roots.retain(|existing| &existing.id != id);
        }
        let mut selected = Vec::new();
        for entry in entries {
            let Some(install_path) = entry
                .get("installPath")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            if entry.get("enabled") == Some(&Value::Bool(false)) {
                continue;
            }
            if claude_dir.is_some() {
                let enabled = overrides.get(id).and_then(Value::as_bool);
                if enabled == Some(false) {
                    continue;
                }
                if matches!(
                    entry.get("scope").and_then(Value::as_str),
                    Some("local" | "project")
                ) && enabled != Some(true)
                {
                    let Some(recorded) = entry.get("projectPath").and_then(Value::as_str) else {
                        continue;
                    };
                    let recorded = resolve_omp_agent_dir_override(&params.project_dir, recorded)
                        .map_err(|_| inspection.unsupported_paths.push(path.to_path_buf()))?;
                    if !omp_plugin_paths_equal(&recorded, active_project) {
                        continue;
                    }
                }
            }
            selected.push(OmpMarketplaceInstall {
                id: id.clone(),
                path: install_path.to_owned(),
                registry: path.to_path_buf(),
                foreign_user: claude_dir.is_some()
                    && !matches!(
                        entry.get("scope").and_then(Value::as_str),
                        Some("project" | "local")
                    ),
            });
        }
        if project && !selected.is_empty() {
            roots.retain(|existing| &existing.id != id);
        }
        roots.extend(selected);
    }
    Ok(())
}

fn inspect_omp_marketplace(
    params: &SetupParams,
    home: &Path,
    user_root: &Path,
    project_root: Option<&Path>,
    extensions: &mut Vec<OmpInstalledExtension>,
    switches: OmpProviderSwitches<'_>,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<(), ()> {
    if !switches.allows("claude-plugins") && extensions.is_empty() {
        return Ok(());
    }
    let (_, claude_dir) = claude_user_base(&params.project_dir, home).map_err(|path| {
        inspection.unsupported_paths.push(path);
    })?;
    let mut roots = Vec::new();
    let mut registries = vec![
        (
            claude_dir.join("plugins/installed_plugins.json"),
            Some(claude_dir.as_path()),
            false,
        ),
        (user_root.join("installed_plugins.json"), None, false),
    ];
    if let Some(project_root) = project_root {
        registries.push((project_root.join("installed_plugins.json"), None, true));
    }
    for (path, claude, project) in registries {
        read_omp_marketplace_roots(
            &path,
            claude,
            project,
            project_root,
            params,
            &mut roots,
            inspection,
        )?;
    }
    for install in roots {
        // Only the winning registry entries can expose an unqualified MCP
        // alias or suppress an independently installed npm package.
        if switches.allows("claude-plugins")
            && (!install.foreign_user
                || switches.foreign_user_enabled("claude-plugins")
                || switches.foreign_user_enabled("claude"))
            && install
                .id
                .rsplit_once('@')
                .is_some_and(|(name, _)| name.is_empty())
        {
            inspection.unsupported_paths.push(install.registry);
            return Err(());
        }
        if !extensions.is_empty() {
            let path = resolve_omp_agent_dir_override(&params.project_dir, &install.path)
                .map_err(|_| inspection.unsupported_paths.push(install.registry.clone()))?;
            let canonical = if observe_omp_plugin_path(&path, inspection)?.is_some() {
                std::fs::canonicalize(&path)
                    .map_err(|_| inspection.unsupported_paths.push(install.registry))?
            } else {
                path
            };
            extensions.retain(|extension| !omp_plugin_paths_equal(&extension.root, &canonical));
        }
    }
    Ok(())
}

fn inspect_omp_installed_extensions(
    params: &SetupParams,
    switches: OmpProviderSwitches<'_>,
    inspection: &mut OmpExtensionAuthorityInspection,
) -> Result<Vec<OmpInstalledExtension>, ()> {
    let home = omp_provider_home(params).ok_or_else(|| {
        inspection
            .unsupported_paths
            .push(params.project_dir.clone());
    })?;
    let config_dir = utf8_env_value_for_setup("PI_CONFIG_DIR").map_err(|_| {
        inspection.unsupported_paths.push(home.clone());
    })?;
    let config_dir = validate_omp_relative_config_dir(
        config_dir
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(".omp"),
    )
    .map_err(|_| inspection.unsupported_paths.push(home.clone()))?;
    let user_root = omp_user_plugins_root(params, config_dir, &home, inspection)?;
    let project_root = omp_project_plugins_root(params, &home, config_dir, &user_root, inspection)?
        .filter(|root| !omp_plugin_paths_equal(root, &user_root));
    let mut extensions = Vec::new();
    if switches.allows("omp-plugins") {
        let disabled = omp_project_disabled_plugins(params, inspection)?;
        extensions = collect_omp_installed_extensions(&user_root, false, &disabled, inspection)?;
        if let Some(root) = &project_root {
            for extension in collect_omp_installed_extensions(root, true, &disabled, inspection)? {
                if let Some(existing) = extensions
                    .iter_mut()
                    .find(|existing| existing.name == extension.name)
                {
                    *existing = extension;
                } else {
                    extensions.push(extension);
                }
            }
        }
    }
    inspect_omp_marketplace(
        params,
        &home,
        &user_root,
        project_root.as_deref(),
        &mut extensions,
        switches,
        inspection,
    )?;
    Ok(extensions)
}

fn resolve_omp_configured_extension_root(
    params: &SetupParams,
    raw: &str,
) -> Result<Option<PathBuf>, ()> {
    if raw.is_empty() {
        return Err(());
    }
    let path = Path::new(raw);
    let expanded = if let Ok(rest) = path.strip_prefix("~") {
        omp_provider_home(params).ok_or(())?.join(rest)
    } else {
        path.to_path_buf()
    };
    let resolved =
        resolve_omp_agent_dir_override(&params.project_dir, expanded.to_str().ok_or(())?)
            .map_err(|_| ())?;
    let root: PathBuf = resolved.components().collect();
    let parent = root.parent().unwrap_or(&root);
    if !check_setup_real_directory(parent, "OMP configured extension", false).map_err(|_| ())? {
        return Ok(Some(root));
    }
    match std::fs::symlink_metadata(&root) {
        Ok(metadata) if setup_metadata_is_link_like(&metadata) => {
            if crate::disk::is_trusted_system_directory_alias(&root) {
                Ok(Some(root))
            } else {
                Err(())
            }
        }
        Ok(metadata) if metadata.file_type().is_dir() => Ok(Some(root)),
        // A .ts/.js entrypoint has no sibling package discovery surface.
        Ok(metadata) if metadata.file_type().is_file() => Ok(None),
        // Keep absent manifest/MCP paths as cache authorities: a package can
        // be installed after a clean status without changing its settings.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(root)),
        Ok(_) | Err(_) => Err(()),
    }
}

fn inspect_omp_configured_extensions(
    params: &SetupParams,
    settings: &OmpSettingsAuthorityInspection,
) -> OmpExtensionAuthorityInspection {
    // Contract: can1357/oh-my-pi @ a70f001c43b5f318195410f8cae12c00ab1bff23,
    // discovery/{omp-extension-roots,omp-plugins,agent-plugin-format}.ts and
    // config/settings.ts, extensibility/plugins/loader.ts and utils/dirs.ts.
    // Persisted configured extensions precede installed npm/link packages;
    // invocation-only CLI/SDK roots are not inferable from setup parameters.
    let mut inspection = OmpExtensionAuthorityInspection::default();
    if settings.unsupported_path.is_some() {
        return inspection;
    }
    let Ok(switches) = settings.provider_switches() else {
        return inspection;
    };
    if !switches.allows("omp-plugins") && !switches.allows("claude-plugins") {
        return inspection;
    }
    let mut roots = Vec::new();
    if switches.allows("omp-plugins")
        && let Some(configured) = &settings.configured_extensions
    {
        let Some(entries) = configured
            .value
            .as_array()
            .filter(|entries| entries.len() <= OMP_CONFIGURED_EXTENSION_MAX_ROOTS)
        else {
            inspection
                .unsupported_paths
                .push(configured.source_path.clone());
            return inspection;
        };
        for entry in entries {
            match entry
                .as_str()
                .ok_or(())
                .and_then(|raw| resolve_omp_configured_extension_root(params, raw))
            {
                Ok(Some(root)) => roots.push((root.clone(), root, configured.project_level)),
                Ok(None) => {}
                Err(()) => inspection
                    .unsupported_paths
                    .push(configured.source_path.clone()),
            }
        }
    }
    if let Ok(installed) = inspect_omp_installed_extensions(params, switches, &mut inspection) {
        roots.extend(installed.into_iter().map(|extension| {
            (
                extension.root,
                extension.logical_root,
                extension.project_level,
            )
        }));
    }
    let mut seen_roots = std::collections::HashSet::new();
    for (root, logical_root, project_level) in roots {
        if !seen_roots.insert(logical_root.clone()) {
            continue;
        }
        let manifest_path = root.join("plugin.json");
        let manifest = read_setup_file(&manifest_path, "OMP extension manifest authority");
        inspection
            .observations
            .push(config_status_file_observation(&manifest_path, &manifest));
        match manifest {
            Ok(Some(snapshot)) => {
                // Both valid and fatally invalid Agent Plugins manifests
                // suppress legacy unnamespaced MCP discovery. Standard MCP
                // names are qualified by the plugin name and cannot collide
                // with Agent Mail's exact legacy aliases.
                let standard_manifest = serde_json::from_str::<Value>(&snapshot.content)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("$schema")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .is_some_and(|schema| schema.starts_with("https://agent-plugins.org/schemas/"));
                if standard_manifest {
                    continue;
                }
            }
            Ok(None) => {}
            Err(_) => {
                inspection.unsupported_paths.push(manifest_path);
                continue;
            }
        }
        for name in [".mcp.json", "mcp.json"] {
            inspection.sources.push(OmpMcpAuthoritySource {
                path: root.join(name),
                format: OmpMcpAuthorityFormat::Standalone,
                provider: OmpMcpAuthorityProvider::Extension,
                project_level,
                extension_root: Some(logical_root.clone()),
            });
        }
    }
    inspection
}

impl OmpSettingsAuthorityInspection {
    const fn has_drift(&self) -> bool {
        self.unsupported_path.is_some() || !self.project_config_enabled
    }
}

enum OmpSettingsFileValue {
    Missing,
    Parsed(Map<String, Value>),
    Unsupported,
}

#[derive(Clone, Copy)]
enum OmpSettingsFormat {
    Yaml,
    Json,
    Jsonc,
    Toml,
}

#[derive(Clone, Copy)]
enum OmpSettingsInvalidPolicy {
    FailClosed,
    Skip,
}

struct OmpProjectSettingsSource {
    path: PathBuf,
    format: OmpSettingsFormat,
    invalid_policy: OmpSettingsInvalidPolicy,
}

enum OmpSettingsParseError {
    Invalid,
    DynamicAuthority,
}

fn config_status_file_observation(
    path: &Path,
    content: &Result<Option<SetupFileSnapshot>, SetupError>,
) -> ConfigStatusFileObservation {
    use sha2::{Digest as _, Sha256};

    match content {
        Ok(Some(snapshot)) => ConfigStatusFileObservation {
            path: path.display().to_string(),
            exists: true,
            content_sha256: Some(hex::encode(Sha256::digest(snapshot.content.as_bytes()))),
        },
        Ok(None) => ConfigStatusFileObservation {
            path: path.display().to_string(),
            exists: false,
            content_sha256: None,
        },
        Err(_) => ConfigStatusFileObservation {
            path: path.display().to_string(),
            exists: path.symlink_metadata().is_ok(),
            content_sha256: None,
        },
    }
}

#[allow(clippy::too_many_lines)]
fn config_file_status_for_action(
    action: &ConfigAction,
    params: &SetupParams,
    expected_url: &str,
) -> ConfigFileStatus {
    let home = params.home_dir_override.clone().or_else(dirs::home_dir);
    let expected_entry =
        redact_value_for_status(expected_entry_for_action(action), home.as_deref());
    let expected_auth = expected_authorization_for_action(action, &params.token);
    let expected_timeout = expected_startup_timeout_for_action(action);
    let redacted_path = redact_path_for_status(&action.file_path, home.as_deref());
    let omp_user_config_inspection = if action.platform == AgentPlatform::Omp
        && (params.skip_user_config || omp_active_user_config_path(params).is_err())
    {
        Some(inspect_omp_active_user_config(params))
    } else {
        None
    };
    let omp_user_config_drift = omp_user_config_inspection
        .as_ref()
        .filter(|inspection| inspection.disabled || inspection.unsupported);
    let omp_mcp_alias_inspection = (action.platform == AgentPlatform::Omp)
        .then(|| inspect_omp_mcp_aliases(params, &action.file_path));
    let omp_mcp_alias_drift = omp_mcp_alias_inspection
        .as_ref()
        .filter(|inspection| inspection.has_drift());
    let omp_settings_inspection =
        if action.platform == AgentPlatform::Omp && params.skip_user_config {
            Some(inspect_omp_settings_authority(params))
        } else {
            None
        };
    let omp_settings_drift = omp_settings_inspection
        .as_ref()
        .filter(|inspection| inspection.has_drift());

    let content = read_setup_file(&action.file_path, "config status file");
    let mut status_observations = vec![config_status_file_observation(&action.file_path, &content)];
    if let Some(inspection) = &omp_user_config_inspection {
        status_observations.push(inspection.observation.clone());
    }
    if let Some(inspection) = &omp_mcp_alias_inspection {
        status_observations.extend(inspection.observations.iter().cloned());
    }
    if let Some(inspection) = &omp_settings_inspection {
        status_observations.extend(inspection.observations.iter().cloned());
    }
    if matches!(&content, Ok(None)) {
        let mut drift_reasons = vec![ConfigDriftReason::MissingFile];
        if let Some(drift) = &omp_user_config_drift {
            apply_omp_active_user_config_drift(&mut drift_reasons, drift);
        }
        if let Some(drift) = omp_mcp_alias_drift {
            apply_omp_mcp_authority_drift(&mut drift_reasons, drift);
        }
        if let Some(drift) = omp_settings_drift {
            apply_omp_settings_authority_drift(&mut drift_reasons, drift);
        }
        return ConfigFileStatus {
            path: action.file_path.display().to_string(),
            omp_active_user_config_drift: omp_user_config_drift.is_some(),
            omp_mcp_alias_drift: omp_mcp_alias_drift.is_some(),
            omp_settings_config_drift: omp_settings_drift.is_some(),
            status_observations,
            redacted_path,
            exists: false,
            has_server_entry: false,
            url_matches: false,
            expected_url: expected_url.to_string(),
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            expected_entry,
            primary_drift_reason: primary_drift_reason(&drift_reasons),
            risk: risk_for_drift_reasons(&drift_reasons),
            remediation: setup_status_remediation_for_action(
                action,
                params,
                &drift_reasons,
                omp_user_config_drift,
                omp_mcp_alias_drift,
                omp_settings_drift,
            ),
            drift_reasons,
        };
    }

    let mut analysis = match &content {
        Ok(Some(snapshot)) if action.platform == AgentPlatform::Antigravity => {
            analyze_antigravity_config(
                &snapshot.content,
                expected_url,
                expected_auth.as_deref(),
                home.as_deref(),
            )
        }
        Ok(Some(snapshot))
            if matches!(action.content, ConfigContent::ClaudeLocalScopeMcp { .. }) =>
        {
            analyze_claude_local_config(
                &snapshot.content,
                &action.content,
                expected_url,
                expected_auth.as_deref(),
                home.as_deref(),
            )
        }
        Ok(Some(snapshot)) => analyze_config_content(
            &action.file_path,
            &snapshot.content,
            expected_url,
            expected_auth.as_deref(),
            expected_timeout,
            home.as_deref(),
        ),
        Ok(None) => unreachable!("missing setup files return above"),
        Err(_) => ConfigContentAnalysis {
            has_server_entry: false,
            url_matches: false,
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            drift_reasons: vec![ConfigDriftReason::UnsupportedConfig],
        },
    };

    if action.platform == AgentPlatform::Omp
        && let Ok(Some(snapshot)) = &content
    {
        let is_active_user_config =
            omp_active_user_config_path(params).is_ok_and(|path| path == action.file_path);
        apply_omp_config_contract(
            &snapshot.content,
            &mut analysis,
            expected_url,
            expected_auth.as_deref(),
            home.as_deref(),
            is_active_user_config,
        );
    }
    if let Some(drift) = &omp_user_config_drift {
        apply_omp_active_user_config_drift(&mut analysis.drift_reasons, drift);
    }
    if let Some(drift) = omp_mcp_alias_drift {
        apply_omp_mcp_authority_drift(&mut analysis.drift_reasons, drift);
    }
    if let Some(drift) = omp_settings_drift {
        apply_omp_settings_authority_drift(&mut analysis.drift_reasons, drift);
    }

    ConfigFileStatus {
        path: action.file_path.display().to_string(),
        omp_active_user_config_drift: omp_user_config_drift.is_some(),
        omp_mcp_alias_drift: omp_mcp_alias_drift.is_some(),
        omp_settings_config_drift: omp_settings_drift.is_some(),
        status_observations,
        redacted_path,
        exists: true,
        has_server_entry: analysis.has_server_entry,
        url_matches: analysis.url_matches,
        expected_url: expected_url.to_string(),
        actual_url: analysis.actual_url,
        entry_locations: analysis.entry_locations,
        current_entry: analysis.current_entry,
        expected_entry,
        primary_drift_reason: primary_drift_reason(&analysis.drift_reasons),
        risk: risk_for_drift_reasons(&analysis.drift_reasons),
        remediation: setup_status_remediation_for_action(
            action,
            params,
            &analysis.drift_reasons,
            omp_user_config_drift,
            omp_mcp_alias_drift,
            omp_settings_drift,
        ),
        drift_reasons: analysis.drift_reasons,
    }
}

// `agent-mail` is a documented historical Agent Mail key and OMP accepts
// arbitrary server names. Treat it as migration input here: OMP setup/status
// converges all three spellings onto one canonical native entry.
const OMP_SERVER_ALIASES: [&str; 3] = ["mcp-agent-mail", "mcp_agent_mail", "agent-mail"];

fn apply_omp_config_contract(
    content: &str,
    analysis: &mut ConfigContentAnalysis,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
    is_active_user_config: bool,
) {
    let Ok(doc) = serde_json::from_str::<Value>(content) else {
        return;
    };
    let Some(object) = doc.as_object() else {
        return;
    };

    apply_omp_native_server_contract(
        object,
        analysis,
        expected_url,
        expected_auth,
        home,
        &OMP_SERVER_ALIASES,
    );
    let legacy_entry_exists = ["servers", "mcp", "mcp_servers"].iter().any(|container| {
        object
            .get(*container)
            .and_then(Value::as_object)
            .is_some_and(|servers| {
                OMP_SERVER_ALIASES
                    .iter()
                    .any(|name| servers.contains_key(*name))
            })
    });
    if analysis.has_server_entry && legacy_entry_exists {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::DuplicateServerEntries,
        );
    }
    if is_active_user_config {
        // OMP reads these runtime lists only from the active user mcp.json.
        // Project files may contain similarly named keys, but they have no
        // effect on discovery. The lists are exact server-name sets: a deny
        // for the historical underscore alias does not disable the canonical
        // hyphenated entry.
        apply_omp_disabled_servers_contract(object, analysis, &OMP_SERVER_ALIASES[..1]);
    }
}

fn apply_omp_native_server_contract(
    object: &Map<String, Value>,
    analysis: &mut ConfigContentAnalysis,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
    aliases: &[&str],
) {
    match object.get("mcpServers") {
        None => {
            // Generic status parsing recognizes historical containers, but
            // OMP loads only its native `mcpServers` object. Do not report a
            // legacy-only entry as runnable.
            reset_omp_server_analysis(analysis, ConfigDriftReason::MissingServerEntry);
        }
        Some(Value::Object(servers)) => {
            let native_entries = aliases
                .iter()
                .filter_map(|name| servers.get(*name).map(|entry| (*name, entry)))
                .collect::<Vec<_>>();
            if native_entries.is_empty() {
                reset_omp_server_analysis(analysis, ConfigDriftReason::MissingServerEntry);
            } else {
                apply_omp_native_entries_contract(
                    &native_entries,
                    analysis,
                    expected_url,
                    expected_auth,
                    home,
                );
            }
        }
        Some(_) => reset_omp_server_analysis(analysis, ConfigDriftReason::UnsupportedConfig),
    }
}

fn reset_omp_server_analysis(analysis: &mut ConfigContentAnalysis, reason: ConfigDriftReason) {
    analysis.has_server_entry = false;
    analysis.url_matches = false;
    analysis.actual_url = None;
    analysis.current_entry = None;
    analysis
        .drift_reasons
        .retain(|item| *item == ConfigDriftReason::DuplicateServerEntries);
    push_drift_reason(&mut analysis.drift_reasons, reason);
}

fn omp_native_entry_is_expected_http(entry: &Value) -> bool {
    let Some(entry) = entry.as_object() else {
        return false;
    };
    // OMP infers HTTP only when `type` is absent and a URL is present. A
    // non-string type is not the same as absence, and historical/unknown
    // strings can fall through to stdio conversion rather than opening the
    // expected HTTP connection.
    if entry.get("type").is_some_and(|value| !value.is_string()) {
        return false;
    }
    let connection = omp_mcp_json_connection(
        entry,
        OmpMcpAuthorityFormat::Native,
        OmpMcpAuthorityProvider::Native,
    );
    connection.is_runtime_valid()
        && connection.effective_transport() == "http"
        && connection.url.is_some()
}

#[allow(clippy::too_many_lines)]
fn apply_omp_native_entries_contract(
    native_entries: &[(&str, &Value)],
    analysis: &mut ConfigContentAnalysis,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
) {
    // Generic JSON analysis deliberately recognizes historical MCP
    // containers for migration diagnostics. OMP does not load those
    // containers, so only its native entries may satisfy URL/auth health.
    // Keep duplicate-location evidence, but recompute every active-entry
    // verdict from `mcpServers`.
    analysis.has_server_entry = true;
    analysis.url_matches = native_entries.iter().any(|(_, entry)| {
        json_entry_url(entry).is_some_and(|url| urls_match_for_status(url, expected_url))
    });
    analysis.actual_url = native_entries
        .iter()
        .find_map(|(_, entry)| json_entry_url(entry).map(str::to_string));
    analysis.current_entry = native_entries.first().map(|(server_name, entry)| {
        json!({
            "container": "mcpServers",
            "server_name": server_name,
            "entry": redact_value_for_status((*entry).clone(), home),
        })
    });
    analysis.entry_locations = native_entries
        .iter()
        .map(|(server_name, _)| format!("mcpServers.{server_name}"))
        .collect();
    analysis
        .drift_reasons
        .retain(|reason| *reason == ConfigDriftReason::DuplicateServerEntries);
    if native_entries.len() > 1 {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::DuplicateServerEntries,
        );
    } else if native_entries[0].0 != "mcp-agent-mail" {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::UnsupportedConfig,
        );
    }

    if !analysis.url_matches {
        if native_entries
            .iter()
            .any(|(_, entry)| json_entry_has_legacy_stdio(entry))
        {
            push_drift_reason(&mut analysis.drift_reasons, ConfigDriftReason::LegacyStdio);
        } else if analysis.actual_url.is_some() {
            push_drift_reason(
                &mut analysis.drift_reasons,
                ConfigDriftReason::StaleHttpPath,
            );
        } else {
            push_drift_reason(
                &mut analysis.drift_reasons,
                ConfigDriftReason::UnsupportedConfig,
            );
        }
    }
    let has_runtime_auth_override = native_entries.iter().any(|(_, entry)| {
        entry.as_object().is_some_and(|entry| {
            ["auth", "oauth"]
                .iter()
                .any(|key| entry.get(*key).is_some_and(|value| !value.is_null()))
        })
    });
    let auth_matches = !has_runtime_auth_override
        && expected_auth.map_or_else(
            || {
                native_entries
                    .iter()
                    .all(|(_, entry)| json_entry_authorization_matches(entry, None))
            },
            |expected| {
                native_entries
                    .iter()
                    .any(|(_, entry)| json_entry_authorization_matches(entry, Some(expected)))
            },
        );
    if !auth_matches {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::WrongBearerHeader,
        );
    }

    for (_, entry) in native_entries {
        if !omp_native_entry_is_expected_http(entry) {
            push_drift_reason(
                &mut analysis.drift_reasons,
                ConfigDriftReason::UnsupportedConfig,
            );
        }
        let Some(entry) = entry.as_object() else {
            push_drift_reason(
                &mut analysis.drift_reasons,
                ConfigDriftReason::UnsupportedConfig,
            );
            continue;
        };
        if let Some(enabled) = entry.get("enabled") {
            match enabled {
                Value::Bool(false) => push_drift_reason(
                    &mut analysis.drift_reasons,
                    ConfigDriftReason::DisabledServer,
                ),
                Value::Bool(true) => {}
                Value::String(value) => match value.to_ascii_lowercase().as_str() {
                    "false" | "0" => push_drift_reason(
                        &mut analysis.drift_reasons,
                        ConfigDriftReason::DisabledServer,
                    ),
                    "true" | "1" => {}
                    _ => push_drift_reason(
                        &mut analysis.drift_reasons,
                        ConfigDriftReason::UnsupportedConfig,
                    ),
                },
                _ => push_drift_reason(
                    &mut analysis.drift_reasons,
                    ConfigDriftReason::UnsupportedConfig,
                ),
            }
        }
    }
}

fn apply_omp_disabled_servers_contract(
    object: &Map<String, Value>,
    analysis: &mut ConfigContentAnalysis,
    aliases: &[&str],
) {
    let (disabled, unsupported) = inspect_omp_disabled_servers_contract(object, aliases);
    if unsupported {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::UnsupportedConfig,
        );
    }
    if disabled {
        push_drift_reason(
            &mut analysis.drift_reasons,
            ConfigDriftReason::DisabledServer,
        );
    }
}

fn inspect_omp_disabled_servers_contract(
    object: &Map<String, Value>,
    aliases: &[&str],
) -> (bool, bool) {
    match object.get("disabledServers") {
        None => (false, false),
        Some(Value::Array(servers)) => (
            servers
                .iter()
                .any(|value| value.as_str().is_some_and(|name| aliases.contains(&name))),
            servers.iter().any(|value| !value.is_string()),
        ),
        Some(_) => (false, true),
    }
}

fn inspect_omp_active_user_config(params: &SetupParams) -> OmpActiveUserConfigInspection {
    let Ok(path) = omp_active_user_config_path(params) else {
        let path = params
            .omp_user_config_path_override
            .clone()
            .unwrap_or_else(|| PathBuf::from("<unresolved-omp-user-config>"));
        return OmpActiveUserConfigInspection {
            observation: ConfigStatusFileObservation {
                path: path.display().to_string(),
                exists: false,
                content_sha256: None,
            },
            path,
            disabled: false,
            unsupported: true,
        };
    };
    let content = read_setup_file(&path, "OMP active-profile user config");
    let observation = config_status_file_observation(&path, &content);
    let content = match content {
        Ok(None) => {
            return OmpActiveUserConfigInspection {
                path,
                observation,
                disabled: false,
                unsupported: false,
            };
        }
        Ok(Some(snapshot)) => snapshot.content,
        Err(_) => {
            return OmpActiveUserConfigInspection {
                path,
                observation,
                disabled: false,
                unsupported: true,
            };
        }
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&content) else {
        return OmpActiveUserConfigInspection {
            path,
            observation,
            disabled: false,
            unsupported: true,
        };
    };
    let (disabled, unsupported) =
        inspect_omp_disabled_servers_contract(&object, &OMP_SERVER_ALIASES[..1]);
    OmpActiveUserConfigInspection {
        path,
        observation,
        disabled,
        unsupported,
    }
}

#[derive(Clone, PartialEq)]
struct OmpMcpConnection {
    transport: Option<String>,
    command: Option<String>,
    args: Option<Value>,
    env: Option<Value>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<Value>,
    auth: Option<Value>,
    oauth: Option<Value>,
    request_id_format: Option<String>,
    invalid_endpoint_shape: bool,
}

impl OmpMcpConnection {
    fn effective_transport(&self) -> &str {
        self.transport.as_deref().unwrap_or_else(|| {
            if self.command.is_some() {
                "stdio"
            } else if self.url.is_some() {
                "http"
            } else {
                "stdio"
            }
        })
    }

    fn is_runtime_valid(&self) -> bool {
        if self.invalid_endpoint_shape || (self.command.is_none() && self.url.is_none()) {
            return false;
        }
        match self.effective_transport() {
            "http" | "sse" => self.url.is_some(),
            // OMP's capability validator admits historical/unknown transport
            // spellings when a command is present. Its legacy conversion then
            // falls back to stdio, so such an entry can still open a live
            // connection. A URL alone is not enough for that fallback.
            _ => self.command.is_some(),
        }
    }

    fn is_equivalent_to(&self, other: &Self) -> bool {
        if self.auth != other.auth
            || self.oauth != other.oauth
            || self.request_id_format.as_deref().unwrap_or("number")
                != other.request_id_format.as_deref().unwrap_or("number")
            || self.effective_transport() != other.effective_transport()
        {
            return false;
        }
        if self.effective_transport() == "stdio" {
            self.command == other.command
                && self.args == other.args
                && self.env == other.env
                && self.cwd == other.cwd
        } else {
            self.url == other.url && self.headers == other.headers
        }
    }
}

#[derive(Clone)]
struct OmpMcpCandidate {
    name: String,
    enabled: Option<bool>,
    connection: OmpMcpConnection,
    source_path: PathBuf,
    project_level: bool,
}

fn omp_mcp_optional_string(
    entry: &Map<String, Value>,
    key: &str,
    invalid_endpoint_shape: &mut bool,
) -> Option<String> {
    match entry.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => {
            *invalid_endpoint_shape = true;
            None
        }
    }
}

fn omp_mcp_enabled_value(
    entry: &Map<String, Value>,
    format: OmpMcpAuthorityFormat,
) -> Option<bool> {
    match entry.get("enabled") {
        Some(Value::Bool(value)) => Some(*value),
        Some(Value::String(value)) if format == OmpMcpAuthorityFormat::Native => {
            match value.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn omp_mcp_json_connection(
    entry: &Map<String, Value>,
    format: OmpMcpAuthorityFormat,
    provider: OmpMcpAuthorityProvider,
) -> OmpMcpConnection {
    let mut invalid_endpoint_shape = false;
    let mut command = if format == OmpMcpAuthorityFormat::OpenCodeJsonc {
        entry
            .get("command")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    } else {
        omp_mcp_optional_string(entry, "command", &mut invalid_endpoint_shape)
    };
    let mut args = entry.get("args").cloned();
    let mut env = entry.get("env").cloned();
    let mut cwd = None;
    let url = if format == OmpMcpAuthorityFormat::OpenCodeJsonc {
        entry
            .get("url")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    } else {
        omp_mcp_optional_string(entry, "url", &mut invalid_endpoint_shape)
    };
    let mut headers = entry.get("headers").cloned();
    let mut auth = None;
    let mut oauth = None;
    let mut request_id_format = None;
    let transport = match format {
        OmpMcpAuthorityFormat::VsCodeJson => entry
            .get("transport")
            .and_then(Value::as_str)
            .filter(|transport| matches!(*transport, "stdio" | "sse" | "http"))
            .map(str::to_string),
        OmpMcpAuthorityFormat::OpenCodeJsonc => match entry.get("type").and_then(Value::as_str) {
            Some("local") => Some("stdio".to_string()),
            Some("remote") => Some("http".to_string()),
            _ if entry.get("url").is_some_and(omp_json_truthy) => Some("http".to_string()),
            _ if entry.get("command").is_some_and(omp_json_truthy) => Some("stdio".to_string()),
            _ => None,
        },
        OmpMcpAuthorityFormat::CodexToml => {
            cwd = omp_mcp_optional_string(entry, "cwd", &mut invalid_endpoint_shape);
            if entry.get("url").is_some() {
                Some("http".to_string())
            } else if entry.get("command").is_some() {
                Some("stdio".to_string())
            } else {
                None
            }
        }
        _ => entry
            .get("type")
            .and_then(Value::as_str)
            .and_then(|transport| {
                if matches!(
                    provider,
                    OmpMcpAuthorityProvider::Cursor | OmpMcpAuthorityProvider::Gemini
                ) && !matches!(transport, "stdio" | "sse" | "http")
                {
                    None
                } else {
                    Some(transport.to_string())
                }
            }),
    };

    match format {
        OmpMcpAuthorityFormat::Native | OmpMcpAuthorityFormat::Standalone => {
            cwd = omp_mcp_optional_string(entry, "cwd", &mut invalid_endpoint_shape);
            auth = entry.get("auth").cloned();
            oauth = entry.get("oauth").cloned();
            request_id_format = entry
                .get("requestIdFormat")
                .and_then(Value::as_str)
                .filter(|value| matches!(*value, "number" | "string"))
                .map(str::to_string);
        }
        OmpMcpAuthorityFormat::CodexToml => {
            env = entry.get("env").cloned();
        }
        OmpMcpAuthorityFormat::OpenCodeJsonc => {
            // Match discovery/opencode.ts at the pinned OMP revision above:
            // malformed optional fields are dropped, not endpoint vetoes.
            // An empty command array must still permit a valid remote URL.
            let configured_args = args
                .as_ref()
                .and_then(Value::as_array)
                .filter(|values| values.iter().all(Value::is_string));
            if let Some(Value::Array(command_parts)) = entry.get("command") {
                command = command_parts
                    .first()
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let command_args = command_parts.get(1..).unwrap_or_default();
                let mut combined = command_args.to_vec();
                if let Some(configured_args) = configured_args {
                    combined.extend(configured_args.iter().cloned());
                }
                args = (!combined.is_empty()).then_some(Value::Array(combined));
            } else {
                args = configured_args
                    .filter(|values| !values.is_empty())
                    .cloned()
                    .map(Value::Array);
            }
            env = ["environment", "env"].into_iter().find_map(|key| {
                entry
                    .get(key)
                    .filter(|value| {
                        value
                            .as_object()
                            .is_some_and(|values| values.values().all(Value::is_string))
                    })
                    .cloned()
            });
            headers = entry
                .get("headers")
                .filter(|value| value.is_object() || value.is_array())
                .cloned();
            oauth = entry
                .get("oauth")
                .and_then(Value::as_object)
                .and_then(|value| {
                    let mut normalized = Map::new();
                    for key in ["clientId", "clientSecret", "scope", "redirectUri"] {
                        if let Some(field) = value.get(key).filter(|field| field.is_string()) {
                            normalized.insert(key.to_string(), field.clone());
                        }
                    }
                    if let Some(port) = value.get("callbackPort").filter(|port| port.is_number()) {
                        normalized.insert("callbackPort".to_string(), port.clone());
                    }
                    (!normalized.is_empty()).then_some(Value::Object(normalized))
                });
        }
        OmpMcpAuthorityFormat::StandardJson
        | OmpMcpAuthorityFormat::VsCodeJson
        | OmpMcpAuthorityFormat::Unsupported => {}
    }

    OmpMcpConnection {
        transport,
        command,
        args,
        env,
        cwd,
        url,
        headers,
        auth,
        oauth,
        request_id_format,
        invalid_endpoint_shape,
    }
}

fn omp_mcp_candidate_from_entry(
    name: &str,
    entry: &Value,
    source: &OmpMcpAuthoritySource,
) -> OmpMcpCandidate {
    let empty = Map::new();
    let object = entry.as_object().unwrap_or(&empty);
    let mut connection = omp_mcp_json_connection(object, source.format, source.provider);
    if !entry.is_object() {
        connection.invalid_endpoint_shape = true;
    }
    OmpMcpCandidate {
        name: name.to_string(),
        enabled: omp_mcp_enabled_value(object, source.format),
        connection,
        source_path: source.path.clone(),
        project_level: source.project_level,
    }
}

fn omp_mcp_source_has_dynamic_inputs(content: &str, format: OmpMcpAuthorityFormat) -> bool {
    match format {
        OmpMcpAuthorityFormat::OpenCodeJsonc => normalize_jsonc(content)
            .is_ok_and(|normalized| normalized.contains("{env:") || normalized.contains("{file:")),
        OmpMcpAuthorityFormat::CodexToml => toml::from_str::<toml::Value>(content)
            .ok()
            .and_then(|document| document.get("mcp_servers").cloned())
            .and_then(|servers| servers.as_table().cloned())
            .is_some_and(|servers| {
                servers.values().any(|entry| {
                    entry.as_table().is_some_and(|entry| {
                        ["env_vars", "env_http_headers", "bearer_token_env_var"]
                            .iter()
                            .any(|key| entry.contains_key(*key))
                    })
                })
            }),
        OmpMcpAuthorityFormat::Unsupported => true,
        _ => content.contains("${"),
    }
}

fn substitute_omp_extension_root(
    value: &mut Value,
    root: &str,
    expansion_budget: &mut usize,
) -> Result<(), ()> {
    match value {
        Value::String(value) => {
            let replacements = value.matches("${OMP_PLUGIN_ROOT}").count()
                + value.matches("${CLAUDE_PLUGIN_ROOT}").count();
            let growth_bound = replacements.checked_mul(root.len()).ok_or(())?;
            *expansion_budget = expansion_budget.checked_sub(growth_bound).ok_or(())?;
            *value = value
                .replace("${OMP_PLUGIN_ROOT}", root)
                .replace("${CLAUDE_PLUGIN_ROOT}", root);
        }
        Value::Array(values) => {
            for value in values {
                substitute_omp_extension_root(value, root, expansion_budget)?;
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                substitute_omp_extension_root(value, root, expansion_budget)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn resolve_omp_extension_connection_path(root: &Path, value: &str) -> String {
    let mut normalized = PathBuf::new();
    for component in root.join(value).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized.display().to_string()
}

fn prepare_omp_extension_mcp_content(
    content: String,
    source: &OmpMcpAuthoritySource,
) -> Result<String, ()> {
    let Ok(mut document) = serde_json::from_str::<Value>(&content) else {
        return Ok(content);
    };
    let Some(servers) = document.get_mut("mcpServers") else {
        return Ok(content);
    };
    let root = source
        .extension_root
        .as_deref()
        .or_else(|| source.path.parent())
        .ok_or(())?;
    let root_text = root.to_str().ok_or(())?;
    if root_text.contains("${") {
        return Err(());
    }
    let mut expansion_budget = usize::try_from(SETUP_CONFIG_FILE_MAX_BYTES)
        .map_err(|_| ())?
        .checked_sub(content.len())
        .ok_or(())?;
    substitute_omp_extension_root(servers, root_text, &mut expansion_budget)?;
    if let Some(servers) = servers.as_object_mut() {
        for entry in servers.values_mut().filter_map(Value::as_object_mut) {
            // Matches discovery/substitute-plugin-root.ts: command paths are
            // relative to the config directory, independently of an explicit
            // cwd. Bare executables stay unchanged; no default cwd is added.
            for field in ["command", "cwd"] {
                let Some(Value::String(value)) = entry.get_mut(field) else {
                    continue;
                };
                let relative = if field == "cwd" {
                    !Path::new(value).is_absolute()
                } else {
                    ["./", "../", ".\\", "..\\"]
                        .iter()
                        .any(|prefix| value.starts_with(*prefix))
                };
                if relative {
                    let resolved = resolve_omp_extension_connection_path(root, value);
                    expansion_budget = expansion_budget
                        .checked_sub(resolved.len().saturating_sub(value.len()))
                        .ok_or(())?;
                    *value = resolved;
                }
            }
        }
    }
    serde_json::to_string(&document).map_err(|_| ())
}

fn omp_mcp_parse_regular_source(
    content: &str,
    source: &OmpMcpAuthoritySource,
) -> Vec<OmpMcpCandidate> {
    let document = match source.format {
        OmpMcpAuthorityFormat::CodexToml => {
            let Ok(document) = toml::from_str::<toml::Value>(content) else {
                return Vec::new();
            };
            let Ok(document) = serde_json::to_value(document) else {
                return Vec::new();
            };
            document
        }
        OmpMcpAuthorityFormat::OpenCodeJsonc | OmpMcpAuthorityFormat::Unsupported => {
            return Vec::new();
        }
        _ => {
            let Ok(document) = serde_json::from_str::<Value>(content) else {
                return Vec::new();
            };
            document
        }
    };
    let servers = match source.format {
        OmpMcpAuthorityFormat::CodexToml => document.get("mcp_servers"),
        OmpMcpAuthorityFormat::VsCodeJson => document.get("mcp").and_then(|mcp| mcp.get("servers")),
        _ => document.get("mcpServers"),
    };
    let Some(servers) = servers.and_then(Value::as_object) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter(|(_, entry)| {
            source.provider != OmpMcpAuthorityProvider::Extension
                || (entry.is_object()
                    && (entry.get("command").is_some_and(Value::is_string)
                        || entry.get("url").is_some_and(Value::is_string)))
        })
        .map(|(name, entry)| {
            let mut candidate = omp_mcp_candidate_from_entry(name, entry, source);
            if source.format == OmpMcpAuthorityFormat::CodexToml {
                candidate.connection.headers = entry.get("http_headers").cloned();
            }
            candidate
        })
        .collect()
}

fn merge_omp_mcp_config_record(base: &mut Value, incoming: Value) {
    match (base, incoming) {
        (Value::Object(base), Value::Object(incoming)) => {
            for (key, incoming) in incoming {
                if let Some(base) = base.get_mut(&key) {
                    merge_omp_mcp_config_record(base, incoming);
                } else {
                    base.insert(key, incoming);
                }
            }
        }
        (base, incoming) => *base = incoming,
    }
}

fn parse_omp_opencode_layer(content: &str) -> Option<Map<String, Value>> {
    let normalized = normalize_jsonc(content).ok()?;
    serde_json::from_str::<Value>(&normalized)
        .ok()?
        .get("mcp")?
        .as_object()
        .cloned()
}

fn inspect_omp_runtime_server_lists(
    params: &SetupParams,
) -> Result<
    (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ),
    PathBuf,
> {
    let path = omp_active_user_config_path(params).map_err(|_| {
        params
            .omp_user_config_path_override
            .clone()
            .unwrap_or_else(|| PathBuf::from("<unresolved-omp-user-config>"))
    })?;
    let content =
        read_setup_file(&path, "OMP active-profile MCP runtime lists").map_err(|_| path.clone())?;
    let Some(snapshot) = content else {
        return Ok(Default::default());
    };
    let content = snapshot.content;
    let Value::Object(document) =
        serde_json::from_str::<Value>(&content).map_err(|_| path.clone())?
    else {
        return Err(path);
    };
    let read_list = |key: &str| -> Option<std::collections::HashSet<String>> {
        match document.get(key) {
            None => Some(std::collections::HashSet::new()),
            Some(Value::Array(values)) => values
                .iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect(),
            Some(_) => None,
        }
    };
    let disabled = read_list("disabledServers").ok_or_else(|| path.clone())?;
    let enabled = read_list("enabledServers").ok_or_else(|| path.clone())?;
    Ok((disabled, enabled))
}

#[allow(clippy::too_many_lines)]
fn inspect_omp_mcp_aliases(params: &SetupParams, action_path: &Path) -> OmpMcpAliasInspection {
    let mut inspection = OmpMcpAliasInspection {
        observations: Vec::new(),
        conflict_paths: Vec::new(),
        unsupported_paths: Vec::new(),
    };

    let settings = inspect_omp_settings_authority(params);
    let extensions = inspect_omp_configured_extensions(params, &settings);
    inspection
        .observations
        .extend(settings.observations.clone());
    inspection.observations.extend(extensions.observations);
    inspection
        .unsupported_paths
        .extend(extensions.unsupported_paths);
    if let Some(path) = &settings.unsupported_path {
        inspection.unsupported_paths.push(path.clone());
    }
    let project_config_enabled = settings.project_config_enabled;
    let switches = match settings.provider_switches() {
        Ok(switches) => switches,
        Err(path) => {
            inspection.unsupported_paths.push(path.to_path_buf());
            return inspection;
        }
    };
    if !switches.allows("native")
        && let Some(disabled) = &settings.disabled_providers
    {
        // Setup writes native MCP config. A correct-looking entry from a
        // disabled provider cannot establish a working connection.
        inspection
            .unsupported_paths
            .push(disabled.source_path.clone());
    }

    let (disabled_servers, forced_enabled) = inspect_omp_runtime_server_lists(params)
        .unwrap_or_else(|path| {
            inspection.unsupported_paths.push(path);
            Default::default()
        });

    let mut candidates = Vec::new();
    let mut claude_project_selected = false;
    let mut claude_user_selected = false;
    let mut open_code_merged = Map::<String, Value>::new();
    let mut open_code_sources = std::collections::HashMap::<String, (PathBuf, bool)>::new();

    let flush_open_code =
        |candidates: &mut Vec<OmpMcpCandidate>,
         merged: &mut Map<String, Value>,
         source_paths: &mut std::collections::HashMap<String, (PathBuf, bool)>| {
            for (name, entry) in std::mem::take(merged) {
                let Some((path, project_level)) = source_paths.remove(&name) else {
                    continue;
                };
                let source = OmpMcpAuthoritySource {
                    path,
                    format: OmpMcpAuthorityFormat::OpenCodeJsonc,
                    provider: OmpMcpAuthorityProvider::OpenCode,
                    project_level,
                    extension_root: None,
                };
                candidates.push(omp_mcp_candidate_from_entry(&name, &entry, &source));
            }
        };

    let mut in_open_code = false;
    for source in omp_mcp_authority_sources(params, extensions.sources, switches) {
        if in_open_code && source.provider != OmpMcpAuthorityProvider::OpenCode {
            flush_open_code(
                &mut candidates,
                &mut open_code_merged,
                &mut open_code_sources,
            );
            in_open_code = false;
        }

        if source.format == OmpMcpAuthorityFormat::Unsupported {
            inspection.unsupported_paths.push(source.path);
            continue;
        }
        let content = read_setup_file(&source.path, "OMP MCP discovery authority");
        if source.path != action_path {
            inspection
                .observations
                .push(config_status_file_observation(&source.path, &content));
        }
        let content = match content {
            Ok(None) => continue,
            Ok(Some(snapshot)) => snapshot.content,
            Err(_) => {
                inspection.unsupported_paths.push(source.path);
                continue;
            }
        };
        let content = if source.provider == OmpMcpAuthorityProvider::Extension {
            if let Ok(content) = prepare_omp_extension_mcp_content(content, &source) {
                content
            } else {
                inspection.unsupported_paths.push(source.path);
                continue;
            }
        } else {
            content
        };
        if omp_mcp_source_has_dynamic_inputs(&content, source.format) {
            inspection.unsupported_paths.push(source.path);
            continue;
        }

        if source.provider == OmpMcpAuthorityProvider::OpenCode {
            in_open_code = true;
            if let Some(layer) = parse_omp_opencode_layer(&content) {
                for (name, entry) in layer {
                    if !entry.is_object() {
                        continue;
                    }
                    if let Some(existing) = open_code_merged.get_mut(&name) {
                        merge_omp_mcp_config_record(existing, entry);
                    } else {
                        open_code_merged.insert(name.clone(), entry);
                    }
                    open_code_sources.insert(name, (source.path.clone(), source.project_level));
                }
            }
            continue;
        }

        let parsed = omp_mcp_parse_regular_source(&content, &source);
        match source.provider {
            OmpMcpAuthorityProvider::ClaudeProject => {
                if !claude_project_selected && !parsed.is_empty() {
                    candidates.extend(parsed);
                    claude_project_selected = true;
                }
            }
            OmpMcpAuthorityProvider::ClaudeUser => {
                if !claude_user_selected && !parsed.is_empty() {
                    candidates.extend(parsed);
                    claude_user_selected = true;
                }
            }
            _ => candidates.extend(parsed),
        }
    }
    if in_open_code {
        flush_open_code(
            &mut candidates,
            &mut open_code_merged,
            &mut open_code_sources,
        );
    }

    let mut seen_names = std::collections::HashSet::new();
    let mut surviving = Vec::<OmpMcpCandidate>::new();
    for candidate in candidates {
        if candidate.project_level && !project_config_enabled {
            continue;
        }
        let suppressed = disabled_servers.contains(&candidate.name)
            || (candidate.enabled == Some(false) && !forced_enabled.contains(&candidate.name));
        if suppressed {
            seen_names.insert(candidate.name);
            continue;
        }
        if !seen_names.insert(candidate.name.clone()) {
            continue;
        }
        if surviving
            .iter()
            .any(|existing| existing.connection.is_equivalent_to(&candidate.connection))
        {
            continue;
        }
        surviving.push(candidate);
    }

    for candidate in surviving {
        if OMP_SERVER_ALIASES[1..].contains(&candidate.name.as_str())
            && candidate.connection.is_runtime_valid()
            && candidate.source_path != action_path
            && !inspection.conflict_paths.contains(&candidate.source_path)
        {
            inspection.conflict_paths.push(candidate.source_path);
        }
    }
    inspection.unsupported_paths.sort();
    inspection.unsupported_paths.dedup();
    inspection
}

#[allow(clippy::too_many_lines)]
fn normalize_jsonc(content: &str) -> Result<String, ()> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let bytes = content.as_bytes();
    let mut without_comments = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            without_comments.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            without_comments.push(byte);
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            without_comments.extend_from_slice(b"  ");
            index += 2;
            while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                without_comments.push(b' ');
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            without_comments.extend_from_slice(b"  ");
            index += 2;
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    without_comments.extend_from_slice(b"  ");
                    index += 2;
                    closed = true;
                    break;
                }
                without_comments.push(if matches!(bytes[index], b'\n' | b'\r') {
                    bytes[index]
                } else {
                    b' '
                });
                index += 1;
            }
            if !closed {
                return Err(());
            }
            continue;
        }
        without_comments.push(byte);
        index += 1;
    }
    if in_string {
        return Err(());
    }

    let mut normalized = Vec::with_capacity(without_comments.len());
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < without_comments.len() {
        let byte = without_comments[index];
        if in_string {
            normalized.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            normalized.push(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut lookahead = index + 1;
            while without_comments
                .get(lookahead)
                .is_some_and(u8::is_ascii_whitespace)
            {
                lookahead += 1;
            }
            if matches!(without_comments.get(lookahead), Some(b'}' | b']')) {
                index += 1;
                continue;
            }
        }
        normalized.push(byte);
        index += 1;
    }
    String::from_utf8(normalized).map_err(|_| ())
}

fn contains_opencode_substitution(value: &str) -> bool {
    value.contains("{env:") || value.contains("{file:")
}

fn parse_omp_settings_document(
    content: &str,
    format: OmpSettingsFormat,
) -> Result<Map<String, Value>, OmpSettingsParseError> {
    let document = match format {
        OmpSettingsFormat::Yaml => {
            let mut document = serde_norway::from_str::<serde_norway::Value>(content)
                .map_err(|_| OmpSettingsParseError::Invalid)?;
            document
                .apply_merge()
                .map_err(|_| OmpSettingsParseError::Invalid)?;
            serde_json::to_value(document).map_err(|_| OmpSettingsParseError::Invalid)?
        }
        OmpSettingsFormat::Json => {
            serde_json::from_str::<Value>(content).map_err(|_| OmpSettingsParseError::Invalid)?
        }
        OmpSettingsFormat::Jsonc => {
            // OpenCode expands these tokens before parsing. Environment values
            // are inserted without JSON escaping and referenced files can
            // change independently of the config bytes, so even a token that
            // currently appears unrelated can change the parsed document or
            // its authority after a cache entry is written. Until those
            // dependencies are fingerprinted, fail closed on every token.
            if contains_opencode_substitution(content) {
                return Err(OmpSettingsParseError::DynamicAuthority);
            }
            let normalized =
                normalize_jsonc(content).map_err(|()| OmpSettingsParseError::Invalid)?;
            match serde_json::from_str::<Value>(&normalized) {
                Ok(document) => document,
                Err(_) => return Err(OmpSettingsParseError::Invalid),
            }
        }
        OmpSettingsFormat::Toml => {
            let document = toml::from_str::<toml::Value>(content)
                .map_err(|_| OmpSettingsParseError::Invalid)?;
            serde_json::to_value(document).map_err(|_| OmpSettingsParseError::Invalid)?
        }
    };
    match document {
        Value::Null => Ok(Map::new()),
        Value::Object(root) => Ok(root),
        _ => Err(OmpSettingsParseError::Invalid),
    }
}

fn inspect_omp_settings_file(
    path: &Path,
    required: bool,
    format: OmpSettingsFormat,
    invalid_policy: OmpSettingsInvalidPolicy,
) -> (ConfigStatusFileObservation, OmpSettingsFileValue) {
    let content = read_setup_file(path, "OMP settings authority");
    let observation = config_status_file_observation(path, &content);
    let value = match content {
        Ok(None) if required => OmpSettingsFileValue::Unsupported,
        Ok(None) => OmpSettingsFileValue::Missing,
        Ok(Some(snapshot)) => match parse_omp_settings_document(&snapshot.content, format) {
            Ok(root) => OmpSettingsFileValue::Parsed(root),
            Err(OmpSettingsParseError::Invalid)
                if matches!(invalid_policy, OmpSettingsInvalidPolicy::Skip) =>
            {
                OmpSettingsFileValue::Missing
            }
            Err(OmpSettingsParseError::Invalid | OmpSettingsParseError::DynamicAuthority) => {
                OmpSettingsFileValue::Unsupported
            }
        },
        // OMP warns and skips a foreign provider only after it successfully
        // reads that provider's bytes and parsing fails. A symlink,
        // non-regular file, permission failure, or other unsafe/unreadable
        // authority is not equivalent to a missing/invalid provider. Agent
        // Mail deliberately refuses to follow it, so fail closed regardless
        // of the provider's parse-error policy.
        Err(_) => OmpSettingsFileValue::Unsupported,
    };
    (observation, value)
}

fn inspect_omp_legacy_settings_authorities(
    inspection: &mut OmpSettingsAuthorityInspection,
    paths: [&Path; 2],
) -> bool {
    let mut unsupported_path = None;
    for path in paths {
        let content = read_setup_file(path, "OMP legacy settings migration authority");
        inspection
            .observations
            .push(config_status_file_observation(path, &content));
        if !matches!(content, Ok(None)) && unsupported_path.is_none() {
            unsupported_path = Some(path.to_path_buf());
        }
    }
    if let Some(path) = unsupported_path {
        inspection.unsupported_path = Some(path);
        true
    } else {
        false
    }
}

fn deep_merge_omp_setting(base: &mut Value, override_value: Value) {
    if let (Value::Object(base), Value::Object(overrides)) = (&mut *base, &override_value) {
        for (key, value) in overrides {
            if let Some(existing) = base.get_mut(key) {
                deep_merge_omp_setting(existing, value.clone());
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = override_value;
    }
}

fn omp_project_config_is_enabled(mcp: Option<&Value>) -> bool {
    let Some(value) = mcp
        .and_then(Value::as_object)
        .and_then(|mcp| mcp.get("enableProjectConfig"))
    else {
        return true;
    };
    match value {
        // The SDK applies `?? true` before the loader's JavaScript truthiness
        // check, so an explicit null behaves like the default true.
        Value::Null | Value::Array(_) | Value::Object(_) => true,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
    }
}

fn merge_omp_settings_document(
    inspection: &mut OmpSettingsAuthorityInspection,
    path: &Path,
    mut root: Map<String, Value>,
    project_level: bool,
) {
    // Arrays replace the lower layer, including an empty array. The same
    // provenance used by OMP's Settings.extensionsSourceLevel() determines
    // project suppression: explicit overlays and active-profile settings are
    // user-scoped, while every project-settings provider is project-scoped.
    if let Some(value) = root.remove("extensions") {
        inspection.configured_extensions = Some(OmpSourcedSetting {
            value,
            source_path: path.to_path_buf(),
            project_level,
        });
    }
    if let Some(value) = root.remove("disabledProviders") {
        inspection.disabled_providers = Some(OmpSourcedSetting {
            value,
            source_path: path.to_path_buf(),
            project_level,
        });
    }
    if let Some(value) = root.remove("enabledProviders") {
        inspection.enabled_providers = Some(OmpSourcedSetting {
            value,
            source_path: path.to_path_buf(),
            project_level,
        });
    }
    let Some(incoming_mcp) = root.remove("mcp") else {
        return;
    };
    if project_level && !incoming_mcp.is_object() {
        return;
    }
    let directly_supplies_leaf = incoming_mcp
        .as_object()
        .is_some_and(|mcp| mcp.contains_key("enableProjectConfig"));
    let replaces_mcp_group = !incoming_mcp.is_object();
    if let Some(merged) = &mut inspection.merged_mcp_settings {
        deep_merge_omp_setting(merged, incoming_mcp);
    } else {
        inspection.merged_mcp_settings = Some(incoming_mcp);
    }
    inspection.project_config_enabled =
        omp_project_config_is_enabled(inspection.merged_mcp_settings.as_ref());
    if directly_supplies_leaf || replaces_mcp_group {
        inspection.effective_source = Some(path.to_path_buf());
    }
}

fn merge_omp_settings_file(
    inspection: &mut OmpSettingsAuthorityInspection,
    path: &Path,
    required: bool,
    format: OmpSettingsFormat,
    invalid_policy: OmpSettingsInvalidPolicy,
    project_level: bool,
) -> OmpSettingsFileValue {
    let (observation, value) = inspect_omp_settings_file(path, required, format, invalid_policy);
    inspection.observations.push(observation);
    match &value {
        OmpSettingsFileValue::Parsed(root) => {
            merge_omp_settings_document(inspection, path, root.clone(), project_level);
        }
        OmpSettingsFileValue::Unsupported => {
            inspection.unsupported_path = Some(path.to_path_buf());
        }
        OmpSettingsFileValue::Missing => {}
    }
    value
}

fn omp_project_settings_sources(params: &SetupParams) -> Vec<OmpProjectSettingsSource> {
    use OmpSettingsFormat::{Json, Jsonc, Toml, Yaml};
    use OmpSettingsInvalidPolicy::{FailClosed, Skip};

    let project = &params.project_dir;
    [
        (".omp/settings.json", Json, Skip),
        (".omp/config.yml", Yaml, FailClosed),
        (".claude/settings.json", Json, Skip),
        (".codex/config.toml", Toml, Skip),
        (".gemini/settings.json", Json, Skip),
        ("opencode.json", Jsonc, Skip),
        ("opencode.jsonc", Jsonc, Skip),
        (".opencode/opencode.json", Jsonc, Skip),
        (".opencode/opencode.jsonc", Jsonc, Skip),
        (".cursor/settings.json", Json, Skip),
    ]
    .into_iter()
    .map(|(path, format, invalid_policy)| OmpProjectSettingsSource {
        path: project.join(path),
        format,
        invalid_policy,
    })
    .collect()
}

fn inspect_omp_settings_authority(params: &SetupParams) -> OmpSettingsAuthorityInspection {
    let mut inspection = OmpSettingsAuthorityInspection {
        observations: Vec::new(),
        merged_mcp_settings: None,
        configured_extensions: None,
        disabled_providers: None,
        enabled_providers: None,
        project_config_enabled: true,
        effective_source: None,
        unsupported_path: None,
    };
    let Ok((preferred_settings, fallback_settings)) = omp_active_user_settings_paths(params) else {
        inspection.unsupported_path = Some(
            params
                .omp_user_config_path_override
                .clone()
                .unwrap_or_else(|| PathBuf::from("<unresolved-omp-user-config>")),
        );
        return inspection;
    };
    let preferred = merge_omp_settings_file(
        &mut inspection,
        &preferred_settings,
        false,
        OmpSettingsFormat::Yaml,
        OmpSettingsInvalidPolicy::FailClosed,
        false,
    );
    if matches!(preferred, OmpSettingsFileValue::Unsupported) {
        return inspection;
    }
    if matches!(preferred, OmpSettingsFileValue::Missing) {
        let fallback = merge_omp_settings_file(
            &mut inspection,
            &fallback_settings,
            false,
            OmpSettingsFormat::Yaml,
            OmpSettingsInvalidPolicy::FailClosed,
            false,
        );
        if matches!(fallback, OmpSettingsFileValue::Unsupported) {
            return inspection;
        }
        if matches!(fallback, OmpSettingsFileValue::Missing) {
            let Some(agent_dir) = preferred_settings.parent() else {
                inspection.unsupported_path = Some(preferred_settings);
                return inspection;
            };
            let legacy_settings = agent_dir.join("settings.json");
            let legacy_db = agent_dir.join("agent.db");
            if inspect_omp_legacy_settings_authorities(
                &mut inspection,
                [&legacy_settings, &legacy_db],
            ) {
                return inspection;
            }
        }
    }

    for source in omp_project_settings_sources(params) {
        if matches!(
            merge_omp_settings_file(
                &mut inspection,
                &source.path,
                false,
                source.format,
                source.invalid_policy,
                true,
            ),
            OmpSettingsFileValue::Unsupported
        ) {
            return inspection;
        }
    }
    for overlay in &params.omp_settings_overlay_paths {
        if matches!(
            merge_omp_settings_file(
                &mut inspection,
                overlay,
                true,
                OmpSettingsFormat::Yaml,
                OmpSettingsInvalidPolicy::FailClosed,
                false,
            ),
            OmpSettingsFileValue::Unsupported
        ) {
            break;
        }
    }
    inspection
}

fn apply_omp_settings_authority_drift(
    reasons: &mut Vec<ConfigDriftReason>,
    drift: &OmpSettingsAuthorityInspection,
) {
    if drift.unsupported_path.is_some() {
        push_drift_reason(reasons, ConfigDriftReason::UnsupportedConfig);
    } else if !drift.project_config_enabled {
        push_drift_reason(reasons, ConfigDriftReason::ProjectConfigDisabled);
    }
}

fn apply_omp_active_user_config_drift(
    reasons: &mut Vec<ConfigDriftReason>,
    drift: &OmpActiveUserConfigInspection,
) {
    if drift.unsupported {
        push_drift_reason(reasons, ConfigDriftReason::UnsupportedConfig);
    }
    if drift.disabled {
        push_drift_reason(reasons, ConfigDriftReason::DisabledServer);
    }
}

fn analyze_antigravity_config(
    content: &str,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
) -> ConfigContentAnalysis {
    let Ok(mut doc) = serde_json::from_str::<Value>(content) else {
        return analyze_json_config_content(content, expected_url, expected_auth, home);
    };
    // agy does not accept Gemini's httpUrl or the generic url spelling.
    // Remove them only from this analysis view, so an ignored stale field
    // cannot mask a missing or incorrect serverUrl. Preserve the file bytes.
    if let Some(servers) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) {
        for entry in servers.values_mut().filter_map(Value::as_object_mut) {
            entry.remove("url");
            entry.remove("httpUrl");
        }
    }
    analyze_json_config_content(&doc.to_string(), expected_url, expected_auth, home)
}

fn analyze_claude_local_config(
    content: &str,
    action: &ConfigContent,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
) -> ConfigContentAnalysis {
    let ConfigContent::ClaudeLocalScopeMcp { project_path, .. } = action else {
        return analyze_json_config_content(content, expected_url, expected_auth, home);
    };
    let Ok(doc) = serde_json::from_str::<Value>(content) else {
        return analyze_json_config_content(content, expected_url, expected_auth, home);
    };
    if !doc.is_object() {
        return analyze_json_config_content(content, expected_url, expected_auth, home);
    }
    let scope = doc
        .get("projects")
        .and_then(|projects| projects.get(project_path))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut analysis =
        analyze_json_config_content(&scope.to_string(), expected_url, expected_auth, home);
    for location in &mut analysis.entry_locations {
        *location = format!("projects.{project_path}.{location}");
    }
    if let Some(entry) = analysis.current_entry.as_mut()
        && let Some(container) = entry.get("container").and_then(Value::as_str)
    {
        entry["container"] = Value::String(format!("projects.{project_path}.{container}"));
    }
    analysis
}

fn analyze_config_content(
    path: &Path,
    content: &str,
    expected_url: &str,
    expected_auth: Option<&str>,
    expected_startup_timeout: Option<u64>,
    home: Option<&Path>,
) -> ConfigContentAnalysis {
    if path.extension().and_then(|e| e.to_str()) == Some("toml") {
        analyze_toml_config_content(
            content,
            expected_url,
            expected_auth,
            expected_startup_timeout,
            home,
        )
    } else {
        analyze_json_config_content(content, expected_url, expected_auth, home)
    }
}

/// Check whether a config file contains our server entry and the URL matches.
#[cfg(test)]
fn check_config_file(path: &Path, expected_url: &str) -> (bool, bool) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return (false, false);
    };

    let analysis = analyze_config_content(path, &content, expected_url, None, None, None);
    (analysis.has_server_entry, analysis.url_matches)
}

struct JsonServerEntry<'a> {
    container: &'static str,
    server_name: &'static str,
    entry: &'a Value,
}

fn analyze_json_config_content(
    content: &str,
    expected_url: &str,
    expected_auth: Option<&str>,
    home: Option<&Path>,
) -> ConfigContentAnalysis {
    let Ok(doc) = serde_json::from_str::<Value>(content) else {
        return ConfigContentAnalysis {
            has_server_entry: false,
            url_matches: false,
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            drift_reasons: vec![ConfigDriftReason::UnsupportedConfig],
        };
    };

    if !doc.is_object() {
        return ConfigContentAnalysis {
            has_server_entry: false,
            url_matches: false,
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            drift_reasons: vec![ConfigDriftReason::UnsupportedConfig],
        };
    }

    let entries = collect_json_server_entries(&doc);
    if entries.is_empty() {
        return ConfigContentAnalysis {
            has_server_entry: false,
            url_matches: false,
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            drift_reasons: vec![ConfigDriftReason::MissingServerEntry],
        };
    }

    let mut drift_reasons = Vec::new();
    if entries.len() > 1 {
        push_drift_reason(
            &mut drift_reasons,
            ConfigDriftReason::DuplicateServerEntries,
        );
    }

    let url_matches = entries.iter().any(|entry| {
        json_entry_url(entry.entry).is_some_and(|url| urls_match_for_status(url, expected_url))
    });
    let actual_url = entries
        .iter()
        .find_map(|entry| json_entry_url(entry.entry).map(str::to_string));
    if !url_matches {
        if entries
            .iter()
            .any(|entry| json_entry_has_legacy_stdio(entry.entry))
        {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::LegacyStdio);
        } else if actual_url.is_some() {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::StaleHttpPath);
        } else {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::UnsupportedConfig);
        }
    }

    let auth_matches = expected_auth.map_or_else(
        || {
            entries
                .iter()
                .all(|entry| json_entry_authorization_matches(entry.entry, None))
        },
        |expected| {
            entries
                .iter()
                .any(|entry| json_entry_authorization_matches(entry.entry, Some(expected)))
        },
    );
    if !auth_matches {
        push_drift_reason(&mut drift_reasons, ConfigDriftReason::WrongBearerHeader);
    }

    let first = &entries[0];
    let current_entry = Some(json!({
        "container": first.container,
        "server_name": first.server_name,
        "entry": redact_value_for_status(first.entry.clone(), home),
    }));
    let entry_locations = entries
        .iter()
        .map(|entry| format!("{}.{}", entry.container, entry.server_name))
        .collect();

    ConfigContentAnalysis {
        has_server_entry: true,
        url_matches,
        actual_url,
        entry_locations,
        current_entry,
        drift_reasons,
    }
}

fn collect_json_server_entries(doc: &Value) -> Vec<JsonServerEntry<'_>> {
    let mut entries = Vec::new();
    for container in ["mcpServers", "mcp", "servers", "mcp_servers"] {
        let Some(servers) = doc.get(container).and_then(Value::as_object) else {
            continue;
        };
        for server_name in ["mcp-agent-mail", "mcp_agent_mail"] {
            let Some(entry) = servers.get(server_name) else {
                continue;
            };
            entries.push(JsonServerEntry {
                container,
                server_name,
                entry,
            });
        }
    }
    entries
}

fn json_entry_url(entry: &Value) -> Option<&str> {
    entry
        .get("url")
        .or_else(|| entry.get("httpUrl"))
        .or_else(|| entry.get("serverUrl"))
        .and_then(Value::as_str)
}

fn json_entry_authorization(entry: &Value) -> Option<&str> {
    entry
        .get("headers")
        .or_else(|| entry.get("http_headers"))
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value)
        })
        .and_then(Value::as_str)
}

fn json_entry_authorization_matches(entry: &Value, expected: Option<&str>) -> bool {
    let Some(headers) = entry.get("headers").or_else(|| entry.get("http_headers")) else {
        return expected.is_none();
    };
    let Some(headers) = headers.as_object() else {
        return false;
    };
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value);
    let Some(value) = values.next() else {
        return expected.is_none();
    };
    // Header maps can legally contain differently cased duplicate keys.
    // OMP passes the object to a case-normalizing HTTP layer, so first-match
    // status logic cannot prove which bearer reaches the wire.
    if values.next().is_some() {
        return false;
    }
    value.as_str() == expected
}

fn json_entry_has_legacy_stdio(entry: &Value) -> bool {
    entry.get("command").is_some()
        || entry.get("args").is_some()
        || entry
            .get("transport")
            .and_then(Value::as_str)
            .is_some_and(|transport| transport.eq_ignore_ascii_case("stdio"))
}

#[derive(Debug)]
struct TomlServerSection {
    section: String,
    entry: Map<String, Value>,
    url: Option<String>,
    authorization: Option<String>,
    startup_timeout: Option<u64>,
    legacy_stdio: bool,
}

fn analyze_toml_config_content(
    content: &str,
    expected_url: &str,
    expected_auth: Option<&str>,
    expected_startup_timeout: Option<u64>,
    home: Option<&Path>,
) -> ConfigContentAnalysis {
    let sections = collect_toml_server_sections(content);
    if sections.is_empty() {
        return ConfigContentAnalysis {
            has_server_entry: false,
            url_matches: false,
            actual_url: None,
            entry_locations: Vec::new(),
            current_entry: None,
            drift_reasons: vec![ConfigDriftReason::MissingServerEntry],
        };
    }

    let mut drift_reasons = Vec::new();
    if sections.len() > 1 {
        push_drift_reason(
            &mut drift_reasons,
            ConfigDriftReason::DuplicateServerEntries,
        );
    }

    let url_matches = sections.iter().any(|section| {
        section
            .url
            .as_deref()
            .is_some_and(|url| urls_match_for_status(url, expected_url))
    });
    let actual_url = sections.iter().find_map(|section| section.url.clone());
    if !url_matches {
        if sections.iter().any(|section| section.legacy_stdio) {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::LegacyStdio);
        } else if actual_url.is_some() {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::StaleHttpPath);
        } else {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::UnsupportedConfig);
        }
    }

    let auth_matches = expected_auth.map_or_else(
        || {
            sections
                .iter()
                .all(|section| section.authorization.is_none())
        },
        |expected| {
            sections.iter().any(|section| {
                section
                    .authorization
                    .as_deref()
                    .is_some_and(|actual| constant_time_str_eq(actual, expected))
            })
        },
    );
    if !auth_matches {
        push_drift_reason(&mut drift_reasons, ConfigDriftReason::WrongBearerHeader);
    }

    if let Some(expected) = expected_startup_timeout {
        let timeout_matches = sections
            .iter()
            .any(|section| section.startup_timeout == Some(expected));
        if !timeout_matches {
            push_drift_reason(&mut drift_reasons, ConfigDriftReason::WrongStartupTimeout);
        }
    }

    let first = &sections[0];
    let current_entry = Some(json!({
        "section": first.section,
        "entry": redact_value_for_status(Value::Object(first.entry.clone()), home),
    }));
    let entry_locations = sections
        .iter()
        .map(|section| section.section.clone())
        .collect();

    ConfigContentAnalysis {
        has_server_entry: true,
        url_matches,
        actual_url,
        entry_locations,
        current_entry,
        drift_reasons,
    }
}

/// Where the status reader files subsequent key/value lines.
#[derive(Clone, Copy)]
enum TomlStatusCursor {
    /// Not inside the server entry or any of its descendants.
    None,
    /// Directly inside the server entry at `sections[index]`.
    Entry(usize),
    /// Inside `[<entry>.http_headers]`, which Codex emits in place of the
    /// inline `http_headers = { ... }` whenever it rewrites its config.
    Headers(usize),
    /// Inside an unmanaged descendant such as `[<entry>.tools.x]`.
    Descendant,
}

fn collect_toml_server_sections(content: &str) -> Vec<TomlServerSection> {
    let mut sections: Vec<TomlServerSection> = Vec::new();
    // Sections declared only through a descendant header (`[a.b.http_headers]`
    // before `[a.b]`) are implicit; the explicit header later adopts them
    // instead of registering a duplicate entry.
    let mut explicit: Vec<bool> = Vec::new();
    let mut cursor = TomlStatusCursor::None;

    for raw_line in content.lines() {
        if let Some(section) = parse_toml_section_header(raw_line) {
            cursor = toml_status_header_cursor(section, &mut sections, &mut explicit);
            continue;
        }

        let Some((key, value)) = parse_toml_key_value(raw_line) else {
            continue;
        };

        match cursor {
            TomlStatusCursor::None | TomlStatusCursor::Descendant => {}
            TomlStatusCursor::Headers(index) => {
                if key == "Authorization" {
                    sections[index].authorization = value.as_str().map(str::to_string);
                }
                let headers = sections[index]
                    .entry
                    .entry("http_headers".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(headers) = headers.as_object_mut() {
                    headers.insert(key, value);
                }
            }
            TomlStatusCursor::Entry(index) => {
                record_toml_server_entry_key(&mut sections[index], key, value);
            }
        }
    }

    sections
}

/// Resolve a `[header]` to the section its following lines belong to,
/// registering the server entry when the header introduces it.
fn toml_status_header_cursor(
    section: &str,
    sections: &mut Vec<TomlServerSection>,
    explicit: &mut Vec<bool>,
) -> TomlStatusCursor {
    let (owner, child) = match toml_section_relation(section, "[mcp_servers.mcp_agent_mail]") {
        TomlSectionRelation::Target => (Some(section.trim().trim_matches(['[', ']']).trim()), None),
        TomlSectionRelation::Descendant(child) => {
            let section = section.trim().trim_matches(['[', ']']).trim();
            let owner = [TOML_CANONICAL_SERVER_TABLE, TOML_ALIAS_SERVER_TABLE]
                .into_iter()
                .find(|spelling| section.starts_with(spelling));
            (owner, Some(child))
        }
        TomlSectionRelation::Other => (None, None),
    };
    let Some(owner) = owner else {
        return TomlStatusCursor::None;
    };
    let declared = child.is_none();
    let existing = sections
        .iter()
        .enumerate()
        .find(|(idx, candidate)| candidate.section == owner && (!declared || !explicit[*idx]))
        .map(|(idx, _)| idx);
    let index = if let Some(idx) = existing {
        if declared {
            explicit[idx] = true;
        }
        idx
    } else {
        sections.push(TomlServerSection {
            section: owner.to_string(),
            entry: Map::new(),
            url: None,
            authorization: None,
            startup_timeout: None,
            legacy_stdio: false,
        });
        explicit.push(declared);
        sections.len() - 1
    };
    match child.as_deref() {
        None => TomlStatusCursor::Entry(index),
        Some("http_headers") => TomlStatusCursor::Headers(index),
        Some(_) => TomlStatusCursor::Descendant,
    }
}

fn record_toml_server_entry_key(section: &mut TomlServerSection, key: String, value: Value) {
    match key.as_str() {
        "url" | "httpUrl" => {
            if let Some(url) = value.as_str() {
                section.url = Some(url.to_string());
            }
        }
        "http_headers" => {
            section.authorization = value
                .as_object()
                .and_then(|headers| headers.get("Authorization"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        "http_headers.Authorization" => {
            section.authorization = value.as_str().map(str::to_string);
        }
        "startup_timeout_sec" => {
            section.startup_timeout = value.as_u64();
        }
        "command" | "args" => {
            section.legacy_stdio = true;
        }
        "transport"
            if value
                .as_str()
                .is_some_and(|transport| transport.eq_ignore_ascii_case("stdio")) =>
        {
            section.legacy_stdio = true;
        }
        _ => {}
    }
    section.entry.insert(key, value);
}

fn parse_toml_key_value(line: &str) -> Option<(String, Value)> {
    let line = strip_toml_inline_comment(line);
    let (lhs, rhs) = line.split_once('=')?;
    let key = lhs.trim();
    if key.is_empty() {
        return None;
    }
    Some((key.to_string(), toml_literal_to_json_value(rhs.trim())))
}

fn toml_literal_to_json_value(value: &str) -> Value {
    if let Some(string) = parse_toml_quoted_literal(value) {
        return Value::String(string);
    }
    if let Ok(number) = value.parse::<u64>() {
        return json!(number);
    }
    if let Some(auth) = parse_toml_inline_authorization(value) {
        return json!({ "Authorization": auth });
    }
    Value::String(value.to_string())
}

fn parse_toml_quoted_literal(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some(value) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        return Some(value.to_string());
    }
    value
        .strip_prefix('\'')
        .and_then(|v| v.strip_suffix('\''))
        .map(str::to_string)
}

fn parse_toml_inline_authorization(value: &str) -> Option<String> {
    let inner = value.trim().strip_prefix('{')?.strip_suffix('}')?;
    for part in inner.split(',') {
        let (key, raw_value) = part.split_once('=')?;
        if key.trim() == "Authorization" {
            return parse_toml_quoted_literal(raw_value.trim());
        }
    }
    None
}

fn expected_entry_for_action(action: &ConfigAction) -> Value {
    match &action.content {
        ConfigContent::JsonMerge {
            servers_key,
            server_name,
            server_value,
            ..
        } => json!({
            "container": servers_key,
            "server_name": server_name,
            "entry": server_value,
        }),
        ConfigContent::ClaudeLocalScopeMcp {
            project_path,
            server_name,
            server_value,
        } => json!({
            "container": format!("projects.{project_path}.mcpServers"),
            "server_name": server_name,
            "entry": server_value,
        }),
        ConfigContent::JsonFull(value) => value.clone(),
        ConfigContent::HooksMerge { .. } => json!({}),
        ConfigContent::TomlSection {
            section_header,
            key_values,
        } => {
            let mut entry = Map::new();
            for (key, value) in key_values {
                entry.insert(key.clone(), toml_literal_to_json_value(value));
            }
            json!({
                "section": section_header.trim_matches(['[', ']']),
                "entry": entry,
            })
        }
    }
}

/// MCP config paths where `am setup` deliberately writes the Agent Mail entry
/// **without** an `Authorization` header, for this setup configuration.
///
/// GH#307: `am doctor`'s bearer-token sub-check and `am setup` must share one
/// notion of a correct config. Several user-level configs (Cursor's
/// `~/.cursor/mcp.json`, Gemini's `~/.gemini/settings.json`, Factory Droid's
/// `~/.factory/mcp.json`, …) are written mode `0644` and are therefore
/// deliberately token-free: a shared, world-readable file is the wrong place
/// for a bearer secret, so the project-local `0600` config is the one that
/// carries it. Doctor asks this function which files setup intends to leave
/// header-free instead of warning that every one of them "is missing a bearer
/// token" and telling the operator to run `am setup` — which would rewrite the
/// exact same header-free entry.
///
/// The answer is derived from the real [`ConfigAction`] list, so it cannot
/// drift from what setup actually writes. Only the *absence* of a header is
/// excused; a config carrying the WRONG token is still drift.
#[must_use]
pub fn config_paths_without_expected_bearer_token(params: &SetupParams) -> Vec<PathBuf> {
    let platforms = params
        .agents
        .clone()
        .unwrap_or_else(|| AgentPlatform::ALL.to_vec());
    let mut paths = Vec::new();
    for platform in platforms {
        for action in platform.config_actions(params) {
            if matches!(action.content, ConfigContent::HooksMerge { .. }) {
                continue;
            }
            if expected_authorization_for_action(&action, &params.token).is_none() {
                paths.push(action.file_path);
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

fn expected_authorization_for_action(action: &ConfigAction, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    match &action.content {
        ConfigContent::JsonMerge { server_value, .. }
        | ConfigContent::ClaudeLocalScopeMcp { server_value, .. } => {
            json_entry_authorization(server_value).map(str::to_string)
        }
        ConfigContent::TomlSection { key_values, .. } => {
            key_values.iter().find_map(|(key, value)| {
                (key == "http_headers")
                    .then(|| parse_toml_inline_authorization(value))
                    .flatten()
            })
        }
        ConfigContent::JsonFull(_) | ConfigContent::HooksMerge { .. } => None,
    }
}

fn expected_startup_timeout_for_action(action: &ConfigAction) -> Option<u64> {
    if action.platform != AgentPlatform::Codex {
        return None;
    }
    match &action.content {
        ConfigContent::TomlSection { key_values, .. } => {
            key_values.iter().find_map(|(key, value)| {
                (key == "startup_timeout_sec")
                    .then(|| value.parse::<u64>().ok())
                    .flatten()
            })
        }
        ConfigContent::JsonMerge { .. }
        | ConfigContent::ClaudeLocalScopeMcp { .. }
        | ConfigContent::JsonFull(_)
        | ConfigContent::HooksMerge { .. } => None,
    }
}

fn redact_value_for_status(value: Value, home: Option<&Path>) -> Value {
    redact_value_for_status_key(None, value, home)
}

fn redact_value_for_status_key(key: Option<&str>, value: Value, home: Option<&Path>) -> Value {
    let key_lc = key.unwrap_or_default().to_ascii_lowercase();
    match value {
        Value::String(text) => {
            if key_lc.contains("authorization")
                || key_lc.contains("token")
                || key_lc.contains("secret")
            {
                if text.trim_start().starts_with("Bearer ") {
                    Value::String("Bearer <redacted>".to_string())
                } else {
                    Value::String("<redacted>".to_string())
                }
            } else if text.trim_start().starts_with("Bearer ") {
                Value::String("Bearer <redacted>".to_string())
            } else {
                Value::String(redact_home_in_status_text(&text, home))
            }
        }
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| redact_value_for_status_key(key, value, home))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| {
                    let value = redact_value_for_status_key(Some(&key), value, home);
                    (key, value)
                })
                .collect(),
        ),
        other => other,
    }
}

fn redact_path_for_status(path: &Path, home: Option<&Path>) -> String {
    #[cfg(windows)]
    {
        if let Some(home) = home
            && let Ok(relative) = path.strip_prefix(home)
        {
            return if relative.as_os_str().is_empty() {
                "~".to_string()
            } else {
                format!("~/{}", relative.display().to_string().replace('\\', "/"))
            };
        }
        path.display().to_string().replace('\\', "/")
    }
    #[cfg(not(windows))]
    redact_home_in_status_text(&path.display().to_string(), home)
}

fn redact_home_in_status_text(text: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return text.to_string();
    };
    let home = home.display().to_string();
    if home.is_empty() || home == "/" {
        return text.to_string();
    }
    if text == home {
        return "~".to_string();
    }
    let prefix = format!("{home}/");
    if let Some(rest) = text.strip_prefix(&prefix) {
        return format!("~/{rest}");
    }
    let redacted = text.replace(&prefix, "~/");
    #[cfg(windows)]
    let redacted = redacted.replace(&format!("{home}\\"), "~/");
    redacted
}

fn push_drift_reason(reasons: &mut Vec<ConfigDriftReason>, reason: ConfigDriftReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn primary_drift_reason(reasons: &[ConfigDriftReason]) -> ConfigDriftReason {
    const PRIORITY: &[ConfigDriftReason] = &[
        ConfigDriftReason::UnsupportedConfig,
        ConfigDriftReason::ProjectConfigDisabled,
        ConfigDriftReason::MissingFile,
        ConfigDriftReason::MissingServerEntry,
        ConfigDriftReason::DuplicateServerEntries,
        ConfigDriftReason::DisabledServer,
        ConfigDriftReason::LegacyStdio,
        ConfigDriftReason::StaleHttpPath,
        ConfigDriftReason::WrongBearerHeader,
        ConfigDriftReason::WrongStartupTimeout,
    ];
    PRIORITY
        .iter()
        .copied()
        .find(|reason| reasons.contains(reason))
        .unwrap_or(ConfigDriftReason::Ok)
}

fn risk_for_drift_reasons(reasons: &[ConfigDriftReason]) -> ConfigDriftRisk {
    if reasons.is_empty() {
        return ConfigDriftRisk::None;
    }
    if reasons.iter().any(|reason| {
        matches!(
            reason,
            ConfigDriftReason::UnsupportedConfig
                | ConfigDriftReason::DuplicateServerEntries
                | ConfigDriftReason::WrongBearerHeader
        )
    }) {
        return ConfigDriftRisk::High;
    }
    if reasons
        .iter()
        .all(|reason| *reason == ConfigDriftReason::WrongStartupTimeout)
    {
        return ConfigDriftRisk::Low;
    }
    ConfigDriftRisk::Medium
}

fn setup_status_remediation(
    action: &ConfigAction,
    params: &SetupParams,
    reasons: &[ConfigDriftReason],
) -> String {
    if reasons.is_empty() {
        return "no action".to_string();
    }

    let args = setup_status_command_args(action, params, params.skip_user_config);
    let dry_run = format!("am setup run --dry-run {args}");
    let fix = format!("am setup run --yes {args}");

    if reasons.contains(&ConfigDriftReason::UnsupportedConfig) {
        return format!("inspect unsupported config, then {dry_run}; {fix}");
    }
    if reasons.contains(&ConfigDriftReason::WrongBearerHeader) {
        return format!(
            "stale bearer token suspected: verify HTTP_BEARER_TOKEN/config.env token source, then {dry_run}; {fix}"
        );
    }
    if reasons.contains(&ConfigDriftReason::DuplicateServerEntries) {
        return format!(
            "server-name alias conflict (`mcp-agent-mail` vs `mcp_agent_mail`): {dry_run}; {fix}"
        );
    }
    format!("{dry_run}; {fix}")
}

fn setup_status_command_args(
    action: &ConfigAction,
    params: &SetupParams,
    skip_user_config: bool,
) -> String {
    let home = params.home_dir_override.clone().or_else(dirs::home_dir);
    let project_dir = redact_path_for_status(&params.project_dir, home.as_deref());
    format!(
        "--agent {} --host {} --port {} --path {} --project-dir {}{}{}",
        action.platform.slug(),
        shell_quote_status_arg(&params.host),
        params.port,
        shell_quote_status_arg(&params.path),
        shell_quote_status_path(&project_dir),
        if skip_user_config {
            " --no-user-config"
        } else {
            ""
        },
        if params.skip_hooks { " --no-hooks" } else { "" }
    )
}

fn shell_quote_status_arg(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        })
    {
        return value.to_string();
    }

    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn shell_quote_status_path(value: &str) -> String {
    if value == "~" {
        return value.to_string();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        // Keep only the tilde unquoted so the shell expands the redacted home;
        // quote the complete suffix as one argument.
        return format!("~/{}", shell_quote_status_arg(rest));
    }
    shell_quote_status_arg(value)
}

fn setup_status_remediation_for_action(
    action: &ConfigAction,
    params: &SetupParams,
    reasons: &[ConfigDriftReason],
    omp_user_config_drift: Option<&OmpActiveUserConfigInspection>,
    omp_mcp_alias_drift: Option<&OmpMcpAliasInspection>,
    omp_settings_drift: Option<&OmpSettingsAuthorityInspection>,
) -> String {
    if omp_user_config_drift.is_none()
        && omp_mcp_alias_drift.is_none()
        && omp_settings_drift.is_none()
    {
        return setup_status_remediation(action, params, reasons);
    }
    let home = params.home_dir_override.clone().or_else(dirs::home_dir);
    let args = setup_status_command_args(action, params, false);
    let dry_run = format!("am setup run --dry-run {args}");
    let fix = format!("am setup run --yes {args}");

    let mut unsupported = Vec::new();
    if let Some(path) = omp_settings_drift.and_then(|drift| drift.unsupported_path.as_deref()) {
        unsupported.push(format!(
            "OMP settings authority {}",
            redact_path_for_status(path, home.as_deref())
        ));
    }
    if let Some(drift) = omp_user_config_drift.filter(|drift| drift.unsupported) {
        unsupported.push(format!(
            "active OMP user config {}",
            redact_path_for_status(&drift.path, home.as_deref())
        ));
    }
    if let Some(drift) = omp_mcp_alias_drift {
        unsupported.extend(drift.unsupported_paths.iter().map(|path| {
            format!(
                "OMP MCP discovery authority {}",
                redact_path_for_status(path, home.as_deref())
            )
        }));
    }
    if !unsupported.is_empty() {
        return format!(
            "inspect unsupported {}, then {dry_run}; {fix}",
            unsupported.join(" and ")
        );
    }

    let mut authorities = Vec::new();
    if let Some(drift) = omp_settings_drift
        && !drift.project_config_enabled
    {
        let source = drift.effective_source.as_deref().map_or_else(
            || "OMP's effective settings".to_string(),
            |path| redact_path_for_status(path, home.as_deref()),
        );
        authorities.push(format!(
            "effective OMP setting mcp.enableProjectConfig=false from {source} excludes every project MCP config"
        ));
    }
    if let Some(drift) = omp_user_config_drift.filter(|drift| drift.disabled) {
        authorities.push(format!(
            "active OMP user config {} globally disables Agent Mail",
            redact_path_for_status(&drift.path, home.as_deref())
        ));
    }
    if let Some(drift) = omp_mcp_alias_drift.filter(|drift| !drift.conflict_paths.is_empty()) {
        let paths = drift
            .conflict_paths
            .iter()
            .map(|path| redact_path_for_status(path, home.as_deref()))
            .collect::<Vec<_>>()
            .join(", ");
        authorities.push(format!(
            "OMP loads a distinct noncanonical Agent Mail server alias from {paths}; hand-edit that read-only source to keep only `mcp-agent-mail`"
        ));
    }
    format!("{}; {dry_run}; {fix}", authorities.join("; "))
}

fn urls_match_for_status(actual_url: &str, expected_url: &str) -> bool {
    if actual_url == expected_url {
        return true;
    }
    let Some(actual) = parse_http_url_for_status(actual_url) else {
        return false;
    };
    let Some(expected) = parse_http_url_for_status(expected_url) else {
        return false;
    };
    actual.scheme == expected.scheme
        && status_url_hosts_match(&actual.host, &expected.host)
        && actual.port == expected.port
        && actual.path == expected.path
}

fn status_url_hosts_match(actual_host: &str, expected_host: &str) -> bool {
    if actual_host.eq_ignore_ascii_case(expected_host) {
        return true;
    }
    if actual_host.eq_ignore_ascii_case("localhost") {
        return is_status_loopback_host(expected_host);
    }
    if expected_host.eq_ignore_ascii_case("localhost") {
        return is_status_loopback_host(actual_host);
    }
    false
}

fn is_status_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusUrlParts {
    scheme: &'static str,
    host: String,
    port: u16,
    path: String,
}

fn parse_http_url_for_status(url: &str) -> Option<StatusUrlParts> {
    let trimmed = url.trim();
    let (scheme, remainder, default_port) = if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", rest, 80_u16)
    } else {
        let rest = trimmed.strip_prefix("https://")?;
        ("https", rest, 443_u16)
    };

    let (authority, raw_path) = if let Some((auth, tail)) = remainder.split_once('/') {
        (auth, format!("/{tail}"))
    } else {
        (remainder, "/".to_string())
    };

    let (host, port) = parse_status_url_authority(authority, default_port)?;
    let path = normalize_status_url_path(&raw_path);

    Some(StatusUrlParts {
        scheme,
        host,
        port,
        path,
    })
}

fn parse_status_url_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() {
        return None;
    }

    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = if tail.is_empty() {
            default_port
        } else {
            let port_str = tail.strip_prefix(':')?;
            port_str.parse::<u16>().ok()?
        };
        return Some((host.to_string(), port));
    }

    if authority.matches(':').count() == 1
        && let Some((host, port_str)) = authority.rsplit_once(':')
    {
        let port = port_str.parse::<u16>().ok()?;
        return Some((host.to_string(), port));
    }

    Some((authority.to_string(), default_port))
}

fn normalize_status_url_path(path: &str) -> String {
    let truncated = path.split(['?', '#']).next().unwrap_or(path).trim();
    let mut normalized = if truncated.is_empty() {
        "/".to_string()
    } else if truncated.starts_with('/') {
        truncated.to_string()
    } else {
        format!("/{truncated}")
    };
    if !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    fn setup_real_tempdir() -> tempfile::TempDir {
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp directory");
        tempfile::Builder::new()
            .prefix("mcp-agent-mail-setup-")
            .tempdir_in(temp_root)
            .expect("setup temp directory")
    }

    #[test]
    fn audited_config_transform_never_completes_or_rolls_back_a_changed_source() {
        let td = setup_real_tempdir();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .arg(td.path())
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            std::fs::canonicalize(td.path()).unwrap(),
            resolve_secret_git_context_inner(&td.path().join("config.json"), false, false, true)
                .unwrap()
                .expect("isolated Git authority")
                .0,
        );
        let path = td.path().join("config.json");
        let backup = td.path().join("backups/config.json");
        std::fs::write(&path, b"original").unwrap();
        let prepared = std::cell::Cell::new(false);
        let error = transform_existing_config_atomic(
            &path,
            ExistingConfigTransformOptions {
                permissions: 0o600,
                contains_literal_secret: false,
                dry_run: false,
                backup_path: &backup,
            },
            || Ok::<_, SetupError>(()),
            |_| Ok(Some(b"replacement".to_vec())),
            |snapshot| {
                assert_eq!(std::fs::read(&backup)?, snapshot.before);
                prepared.set(true);
                std::fs::write(&path, b"concurrent operator edit")?;
                Ok(())
            },
            |_| -> Result<(), SetupError> { panic!("unconfirmed publication must not complete") },
        )
        .unwrap_err();
        assert!(prepared.get());
        assert!(matches!(error, SetupError::ConfigSourceChanged(_)));
        assert_eq!(std::fs::read(&path).unwrap(), b"concurrent operator edit");
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
    }

    #[test]
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    fn audited_config_transform_refuses_changed_lock_leaf() {
        for replace_lock in [false, true] {
            let td = setup_real_tempdir();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .arg(td.path())
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                std::fs::canonicalize(td.path()).unwrap(),
                resolve_secret_git_context_inner(
                    &td.path().join("config.json"),
                    false,
                    false,
                    true
                )
                .unwrap()
                .expect("isolated Git authority")
                .0,
            );
            let path = td.path().join("config.json");
            let backup = td.path().join("backups/config.json");
            let lock_path = td.path().join(".config.json.doctor-lock");
            std::fs::write(&path, b"original").unwrap();
            let error = transform_existing_config_atomic(
                &path,
                ExistingConfigTransformOptions {
                    permissions: 0o600,
                    contains_literal_secret: false,
                    dry_run: false,
                    backup_path: &backup,
                },
                || Ok::<_, SetupError>(()),
                |_| {
                    let displaced = td.path().join("retained-lock");
                    if replace_lock {
                        std::fs::rename(&lock_path, &displaced)?;
                        std::fs::write(&lock_path, b"")?;
                    } else {
                        std::fs::hard_link(&lock_path, &displaced)?;
                    }
                    Ok(Some(b"replacement".to_vec()))
                },
                |_| -> Result<(), SetupError> {
                    panic!("changed lock must precede pending intent")
                },
                |_| -> Result<(), SetupError> { panic!("changed lock must not complete") },
            )
            .unwrap_err();
            assert!(error.to_string().contains("config lock"), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), b"original");
            assert!(!backup.exists());
        }
    }

    #[test]
    fn audited_config_transform_checks_git_again_after_pending_intent() {
        let td = setup_real_tempdir();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .arg(td.path())
                .status()
                .unwrap()
                .success()
        );
        let path = td.path().join("config.json");
        let backup = td.path().join("backups/config.json");
        let original = br#"{"token":"old-private-value"}"#;
        std::fs::write(&path, original).unwrap();
        std::fs::write(
            td.path().join(".gitignore"),
            b"/config.json\n/.config.json.*\n/config.json.bak*\n/backups/\n",
        )
        .unwrap();
        let prepared = std::cell::Cell::new(false);
        let error = transform_existing_config_atomic(
            &path,
            ExistingConfigTransformOptions {
                permissions: 0o600,
                contains_literal_secret: true,
                dry_run: false,
                backup_path: &backup,
            },
            || Ok::<_, SetupError>(()),
            |_| Ok(Some(br#"{"token":"new-private-value"}"#.to_vec())),
            |_| {
                prepared.set(true);
                // A non-cooperating git command ignores our advisory guard.
                // Its index change must be caught before secret publication.
                assert!(
                    Command::new("git")
                        .arg("-C")
                        .arg(td.path())
                        .args(["add", "-f", "--", "config.json"])
                        .status()?
                        .success()
                );
                Ok(())
            },
            |_| -> Result<(), SetupError> {
                panic!("tracked secret publication must not complete")
            },
        )
        .unwrap_err();
        assert!(prepared.get());
        assert!(error.to_string().contains("Git-tracked"), "{error}");
        assert!(!error.to_string().contains("private-value"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&backup).unwrap(), original);
    }

    #[test]
    fn audited_config_transform_holds_both_repository_guards_through_completion() {
        let live = setup_real_tempdir();
        let audit = setup_real_tempdir();
        for repo in [live.path(), audit.path()] {
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .arg(repo)
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::write(
                repo.join(".gitignore"),
                b"/config.json\n/.config.json.*\n/config.json.bak*\n/backups/\n",
            )
            .unwrap();
        }
        let path = live.path().join("config.json");
        let backup = audit.path().join("backups/config.json");
        std::fs::write(&path, br#"{"token":"old-private-value"}"#).unwrap();
        let replacement = br#"{"token":"new-private-value"}"#;
        let check_locks = || {
            for lock_path in [
                live.path().join(".config.json.doctor-lock"),
                live.path().join(".git/am.git-serialize.lock"),
                audit.path().join(".git/am.git-serialize.lock"),
            ] {
                let contender = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(lock_path)
                    .unwrap();
                assert!(fs2::FileExt::try_lock_exclusive(&contender).is_err());
            }
        };
        transform_existing_config_atomic(
            &path,
            ExistingConfigTransformOptions {
                permissions: 0o600,
                contains_literal_secret: true,
                dry_run: false,
                backup_path: &backup,
            },
            || Ok::<_, SetupError>(()),
            |_| {
                check_locks();
                Ok(Some(replacement.to_vec()))
            },
            |_| {
                check_locks();
                Ok(())
            },
            |snapshot| {
                check_locks();
                assert_eq!(std::fs::read(&path)?, snapshot.after);
                assert_eq!(std::fs::read(&backup)?, snapshot.before);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
    }

    #[test]
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    fn audited_config_transform_checks_exact_generated_artifact_names_before_secret_writes() {
        for suffix in ["tmp", "replaced"] {
            let td = setup_real_tempdir();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .arg(td.path())
                    .status()
                    .unwrap()
                    .success()
            );
            let path = td.path().join("config.json");
            let backup = td.path().join("backups/config.json");
            let original = br#"{"token":"old-private-value"}"#;
            std::fs::write(&path, original).unwrap();
            // The representative .probe names are ignored, but real generated
            // names from this process are exposed by the later negation.
            let ignore = format!(
                "/config.json\n/.config.json.*\n/config.json.bak*\n/backups/\n!/.config.json.{}.*.{suffix}\n",
                std::process::id()
            );
            std::fs::write(td.path().join(".gitignore"), &ignore).unwrap();
            let error = transform_existing_config_atomic(
                &path,
                ExistingConfigTransformOptions {
                    permissions: 0o600,
                    contains_literal_secret: true,
                    dry_run: false,
                    backup_path: &backup,
                },
                || Ok::<_, SetupError>(()),
                |_| Ok(Some(br#"{"token":"new-private-value"}"#.to_vec())),
                |_| Ok(()),
                |_| -> Result<(), SetupError> {
                    panic!("an exposed generated artifact must not complete")
                },
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("does not protect artifact"),
                "{suffix}: {error}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(
                std::fs::read_to_string(td.path().join(".gitignore")).unwrap(),
                ignore
            );
            for entry in std::fs::read_dir(td.path()).unwrap() {
                let entry = entry.unwrap();
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".config.json.")
                    && entry.metadata().unwrap().len() != 0
                {
                    assert!(
                        Command::new("git")
                            .arg("-C")
                            .arg(td.path())
                            .args(["check-ignore", "--no-index", "--"])
                            .arg(entry.path())
                            .status()
                            .unwrap()
                            .success(),
                        "every retained credential artifact must be ignored"
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    fn audited_config_transform_rejects_a_same_bytes_staged_inode_swap() {
        use std::os::unix::fs::PermissionsExt as _;
        let td = setup_real_tempdir();
        let path = td.path().join("config.json");
        std::fs::write(&path, b"original").unwrap();
        let expected = read_setup_file(&path, "test source").unwrap().unwrap();
        let error = write_setup_file_atomic_bound_with_authority_and_hook(
            &path,
            b"replacement",
            0o600,
            "test config",
            Some(&expected),
            false,
            None,
            || {
                let temp = std::fs::read_dir(td.path())?
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
                    .expect("staged config");
                std::fs::rename(&temp, td.path().join("retained-staged-file"))?;
                std::fs::write(&temp, b"replacement")?;
                std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
                Ok(())
            },
            &|_| Ok(()),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("published file identity"),
            "{error}"
        );
        // Publication happened, but the returned error must never be mistaken
        // for a confirmed commit or trigger a fresh-path rollback.
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert_eq!(
            std::fs::read(td.path().join("retained-staged-file")).unwrap(),
            b"replacement"
        );
        assert!(std::fs::read_dir(td.path()).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.extension().is_some_and(|ext| ext == "replaced")
                && std::fs::read(path).unwrap() == b"original"
        }));
    }

    #[cfg(unix)]
    fn non_utf8_os_string() -> OsString {
        use std::os::unix::ffi::OsStringExt as _;

        OsString::from_vec(vec![0xff])
    }

    #[cfg(windows)]
    fn non_utf8_os_string() -> OsString {
        use std::os::windows::ffi::OsStringExt as _;

        OsString::from_wide(&[0xd800])
    }

    enum EnvVarPrevious {
        Missing,
        Present(Option<OsString>),
    }

    struct EnvVarGuard {
        key: String,
        previous: EnvVarPrevious,
    }

    struct RandomFailureGuard {
        previous: bool,
    }

    impl EnvVarGuard {
        fn set(key: &str, value: impl Into<OsString>) -> Self {
            Self::set_os(key, value.into())
        }

        fn set_os(key: &str, value: OsString) -> Self {
            let previous = TEST_ENV_OVERRIDES.with(|cell| {
                let mut map = cell.borrow_mut();
                let previous = map
                    .get(key)
                    .cloned()
                    .map_or(EnvVarPrevious::Missing, EnvVarPrevious::Present);
                map.insert(key.to_string(), Some(value));
                previous
            });
            Self {
                key: key.to_string(),
                previous,
            }
        }

        fn unset(key: &str) -> Self {
            let previous = TEST_ENV_OVERRIDES.with(|cell| {
                let mut map = cell.borrow_mut();
                let previous = map
                    .get(key)
                    .cloned()
                    .map_or(EnvVarPrevious::Missing, EnvVarPrevious::Present);
                map.insert(key.to_string(), None);
                previous
            });
            Self {
                key: key.to_string(),
                previous,
            }
        }
    }

    impl RandomFailureGuard {
        fn enable() -> Self {
            let previous = TEST_RANDOM_FAILURE.with(|cell| cell.replace(true));
            Self { previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            TEST_ENV_OVERRIDES.with(|cell| {
                let mut map = cell.borrow_mut();
                match &self.previous {
                    EnvVarPrevious::Present(previous) => {
                        map.insert(self.key.clone(), previous.clone());
                    }
                    EnvVarPrevious::Missing => {
                        map.remove(&self.key);
                    }
                }
            });
        }
    }

    impl Drop for RandomFailureGuard {
        fn drop(&mut self) {
            TEST_RANDOM_FAILURE.with(|cell| cell.set(self.previous));
        }
    }

    #[test]
    fn generate_token_is_64_hex_chars() {
        let t = generate_token().expect("token generation should succeed");
        assert_eq!(t.len(), 64);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_token_unique_across_calls() {
        let t1 = generate_token().expect("first token generation should succeed");
        let t2 = generate_token().expect("second token generation should succeed");
        assert_ne!(t1, t2);
    }

    #[test]
    fn generate_token_reports_rng_failure() {
        let _guard = RandomFailureGuard::enable();
        let error = generate_token().expect_err("rng failure should surface");
        assert!(error.to_string().contains("CSPRNG failure"));
    }

    #[test]
    fn resolve_token_explicit_wins() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let t = resolve_token(Some("my-explicit-token"), tmp.path())
            .expect("explicit token should resolve");
        assert_eq!(t, "my-explicit-token");
    }

    #[test]
    fn resolve_token_explicit_bypasses_rejected_file_authority() {
        let tmp = tempfile::tempdir().unwrap();

        let generated = resolve_token(Some("operator-token"), tmp.path())
            .expect("an explicit token must not inspect the rejected file authority");
        let existing = resolve_existing_token(Some("operator-token"), tmp.path())
            .expect("an explicit token must not inspect the rejected file authority");

        assert_eq!(generated, "operator-token");
        assert_eq!(existing.as_deref(), Some("operator-token"));
    }

    #[test]
    fn resolve_token_generates_when_no_source() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-env");
        let t = resolve_token(None, &missing).expect("token should be generated");
        assert_eq!(t.len(), 64);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn token_resolution_rejects_non_utf8_process_authority() {
        let _env = EnvVarGuard::set_os("HTTP_BEARER_TOKEN", non_utf8_os_string());
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-env");

        let generated_error = resolve_token(None, &missing)
            .expect_err("invalid process token bytes must not degrade to token generation");
        let existing_error = resolve_existing_token(None, &missing)
            .expect_err("invalid process token bytes must not degrade to an absent token");

        for error in [generated_error, existing_error] {
            let message = error.to_string();
            assert!(message.contains("HTTP_BEARER_TOKEN"), "{message}");
            assert!(message.contains("valid UTF-8"), "{message}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn higher_priority_tokens_bypass_non_utf8_process_authority() {
        let _env = EnvVarGuard::set_os("HTTP_BEARER_TOKEN", non_utf8_os_string());
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "HTTP_BEARER_TOKEN=file-token\n").unwrap();

        assert_eq!(
            resolve_token(Some("explicit-token"), file.path()).unwrap(),
            "explicit-token"
        );
        assert_eq!(
            resolve_existing_token(None, file.path())
                .unwrap()
                .as_deref(),
            Some("file-token")
        );
    }

    #[test]
    fn resolve_token_reads_env_file() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "HTTP_BEARER_TOKEN=\"double-quoted-token\"\n").unwrap();
        let t = resolve_token(None, tmp.path()).expect("env file token should resolve");
        assert_eq!(t, "double-quoted-token");
    }

    #[test]
    fn resolve_token_env_file_single_quoted() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "HTTP_BEARER_TOKEN='single-quoted-token'\n").unwrap();
        let t = resolve_token(None, tmp.path()).expect("env file token should resolve");
        assert_eq!(t, "single-quoted-token");
    }

    #[test]
    fn resolve_existing_token_reads_env_file() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "HTTP_BEARER_TOKEN=existing-token\n").unwrap();

        let token = resolve_existing_token(None, tmp.path())
            .expect("ordinary authority should be readable");

        assert_eq!(token.as_deref(), Some("existing-token"));
    }

    #[test]
    fn resolve_token_rejects_non_regular_file_authority() {
        let _env = EnvVarGuard::set("HTTP_BEARER_TOKEN", "stale-fallback-token");
        let tmp = tempfile::tempdir().unwrap();

        let error = resolve_token(None, tmp.path())
            .expect_err("a directory authority must not degrade to token generation");

        #[cfg(not(windows))]
        assert!(error.to_string().contains("not a regular file"), "{error}");
        // Windows rejects opening a directory before file-type inspection.
        #[cfg(windows)]
        assert!(
            matches!(error, SetupError::Io(ref error) if error.kind() == std::io::ErrorKind::PermissionDenied),
            "{error}"
        );
    }

    #[test]
    fn resolve_existing_token_rejects_invalid_utf8_authority() {
        let _env = EnvVarGuard::set("HTTP_BEARER_TOKEN", "stale-fallback-token");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), [0xff, 0xfe, 0xfd]).unwrap();

        let error = resolve_existing_token(None, tmp.path())
            .expect_err("invalid UTF-8 must not degrade to an absent token");

        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }

    #[test]
    fn resolve_token_rejects_oversized_authority() {
        let _env = EnvVarGuard::set("HTTP_BEARER_TOKEN", "stale-fallback-token");
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let oversized_len =
            usize::try_from(crate::config::ENV_AUTHORITY_FILE_MAX_BYTES).unwrap() + 1;
        std::fs::write(tmp.path(), vec![b'x'; oversized_len]).unwrap();

        let error = resolve_token(None, tmp.path())
            .expect_err("an oversized authority must not degrade to token generation");

        assert!(error.to_string().contains("exceeding"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_token_rejects_symlinked_file_authority() {
        use std::os::unix::fs::symlink;

        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.env");
        let linked = tmp.path().join("config.env");
        std::fs::write(&outside, "HTTP_BEARER_TOKEN=redirected-token\n").unwrap();
        symlink(&outside, &linked).unwrap();

        resolve_token(None, &linked)
            .expect_err("a symlinked credential authority must not be followed");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_token_rejects_symlinked_parent_authority() {
        use std::os::unix::fs::symlink;

        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = setup_real_tempdir();
        let outside_dir = tmp.path().join("outside");
        let linked_dir = tmp.path().join("linked");
        std::fs::create_dir(&outside_dir).unwrap();
        std::fs::write(
            outside_dir.join("config.env"),
            "HTTP_BEARER_TOKEN=redirected-token\n",
        )
        .unwrap();
        symlink(&outside_dir, &linked_dir).unwrap();

        resolve_token(None, &linked_dir.join("config.env"))
            .expect_err("a symlinked parent authority must not be followed");
    }

    #[test]
    fn resolve_token_empty_explicit_falls_through() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-env");
        let t = resolve_token(Some(""), &missing).expect("token should be generated");
        // Empty explicit should not be used; should fall through to generate
        assert_eq!(t.len(), 64);
    }

    #[test]
    fn resolve_token_propagates_rng_failure_when_generation_needed() {
        let _env = EnvVarGuard::unset("HTTP_BEARER_TOKEN");
        let _guard = RandomFailureGuard::enable();
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-env");
        let error = resolve_token(None, &missing).expect_err("rng failure should surface");
        assert!(error.to_string().contains("CSPRNG failure"));
    }

    #[test]
    fn setup_token_file_precedes_inline_and_config_env_tokens() {
        let tmp = setup_real_tempdir();
        let token_path = tmp.path().join("service-token");
        let env_path = tmp.path().join("config.env");
        std::fs::write(&token_path, "actual-service-token\n").unwrap();
        std::fs::write(&env_path, "HTTP_BEARER_TOKEN=stale-config-token\n").unwrap();
        let _file = EnvVarGuard::set("HTTP_BEARER_TOKEN_FILE", token_path.as_os_str());
        let _inline = EnvVarGuard::set("HTTP_BEARER_TOKEN", "stale-process-token");

        assert_eq!(
            resolve_token(None, &env_path).unwrap(),
            "actual-service-token"
        );
        assert_eq!(
            resolve_existing_token(None, &env_path).unwrap().as_deref(),
            Some("actual-service-token")
        );
        assert_eq!(
            resolve_token_for_save(None, &env_path).unwrap().token(),
            "actual-service-token"
        );
    }

    #[test]
    fn setup_and_runtime_share_configured_token_file_authority() {
        let tmp = setup_real_tempdir();
        let token_path = tmp.path().join("service-token");
        let env_path = tmp.path().join("config.env");
        std::fs::write(&token_path, "shared-file-token\n").unwrap();
        std::fs::write(&env_path, "HTTP_BEARER_TOKEN=stale-config-token\n").unwrap();
        crate::config::with_process_env_overrides_for_test(
            &[
                ("HTTP_BEARER_TOKEN_FILE", token_path.to_str().unwrap()),
                ("HTTP_BEARER_TOKEN", "stale-inline-token"),
                ("STORAGE_ROOT", tmp.path().to_str().unwrap()),
            ],
            || {
                let config = crate::Config::from_env();
                assert_eq!(
                    config.http_bearer_token.as_deref(),
                    Some("shared-file-token")
                );
                assert_eq!(resolve_token(None, &env_path).unwrap(), "shared-file-token");
                assert_eq!(
                    resolve_existing_token(None, &env_path).unwrap(),
                    config.http_bearer_token
                );
                assert_eq!(
                    resolve_token_for_save(None, &env_path).unwrap().token(),
                    "shared-file-token"
                );

                // Re-reading an invalid file must reject setup just as startup
                // does, without falling back to either stale inline token.
                std::fs::write(&token_path, "private-sentinel\nsecond-line\n").unwrap();
                let rejected = crate::Config::from_env();
                assert!(rejected.http_bearer_token.is_none());
                assert!(rejected.validate_user_env_authority().is_err());
                for error in [
                    resolve_token(None, &env_path).err().unwrap(),
                    resolve_existing_token(None, &env_path).err().unwrap(),
                    resolve_token_for_save(None, &env_path).err().unwrap(),
                ] {
                    assert!(error.to_string().contains("HTTP_BEARER_TOKEN_FILE"));
                    assert!(!error.to_string().contains("private-sentinel"));
                }
            },
        );
    }

    #[test]
    fn setup_token_file_explicit_override_bypasses_invalid_file() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("config.env");
        let _file = EnvVarGuard::set("HTTP_BEARER_TOKEN_FILE", "");
        assert_eq!(
            resolve_token(Some("operator-token"), &env_path).unwrap(),
            "operator-token"
        );
        assert_eq!(
            resolve_existing_token(Some("operator-token"), &env_path)
                .unwrap()
                .as_deref(),
            Some("operator-token")
        );
        assert_eq!(
            resolve_token_for_save(Some("operator-token"), &env_path)
                .unwrap()
                .token(),
            "operator-token"
        );
    }

    #[test]
    fn setup_token_file_errors_prevent_fallback_or_generation() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("config.env");
        let missing = tmp.path().join("missing-token");
        let invalid = tmp.path().join("invalid-token");
        std::fs::write(&env_path, "HTTP_BEARER_TOKEN=stale-config-token\n").unwrap();
        std::fs::write(&invalid, b"private-sentinel\xff").unwrap();
        let _inline = EnvVarGuard::set("HTTP_BEARER_TOKEN", "stale-process-token");
        for path in [Path::new(""), missing.as_path(), invalid.as_path()] {
            let _file = EnvVarGuard::set("HTTP_BEARER_TOKEN_FILE", path.as_os_str());
            for error in [
                resolve_token(Some(""), &env_path).err().unwrap(),
                resolve_existing_token(None, &env_path).err().unwrap(),
                resolve_token_for_save(None, &env_path).err().unwrap(),
            ] {
                let message = error.to_string();
                assert!(message.contains("HTTP_BEARER_TOKEN_FILE"), "{message}");
                assert!(!message.contains("private-sentinel"));
            }
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn setup_token_file_rejects_non_utf8_process_path() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("config.env");
        let _file = EnvVarGuard::set_os("HTTP_BEARER_TOKEN_FILE", non_utf8_os_string());
        for error in [
            resolve_token(None, &env_path).err().unwrap(),
            resolve_existing_token(None, &env_path).err().unwrap(),
            resolve_token_for_save(None, &env_path).err().unwrap(),
        ] {
            let message = error.to_string();
            assert!(message.contains("HTTP_BEARER_TOKEN_FILE"), "{message}");
            assert!(message.contains("valid UTF-8"), "{message}");
        }
    }

    #[test]
    fn setup_token_file_save_roundtrips_literal_values() {
        let tmp = setup_real_tempdir();
        let token_path = tmp.path().join("service-token");
        let env_path = tmp.path().join("config.env");
        std::fs::write(
            &env_path,
            "# preserve this comment\nOTHER=value\nHTTP_BEARER_TOKEN=old\n\
             export HTTP_BEARER_TOKEN = 'stale-later-assignment'\n",
        )
        .unwrap();
        let _file = EnvVarGuard::set("HTTP_BEARER_TOKEN_FILE", token_path.as_os_str());
        for token in [
            "0123456789abcdef",
            " token #hash 'quote' \"double\" \\slash $d `backtick` % <> =\t ",
            "'starts-and-ends-with-quotes'",
            "\"quoted\"",
            "literal\\n\\t",
            "non-ascii-é",
        ] {
            std::fs::write(&token_path, token).unwrap();
            let resolved = resolve_token_for_save(None, &env_path).unwrap();
            save_token_to_env_file(&resolved).unwrap();
            assert_eq!(
                read_env_file_token(&env_path).unwrap().as_deref(),
                Some(token)
            );
            let runtime_values = crate::config::load_dotenv_file(&env_path);
            assert_eq!(
                runtime_values.get("HTTP_BEARER_TOKEN").map(String::as_str),
                Some(token)
            );
            assert_eq!(
                runtime_values.get("OTHER").map(String::as_str),
                Some("value")
            );
            let contents = std::fs::read_to_string(&env_path).unwrap();
            assert!(contents.starts_with("# preserve this comment\n"));
            assert!(!contents.contains("stale-later-assignment"));
            if token == "0123456789abcdef" {
                assert!(contents.contains("HTTP_BEARER_TOKEN=0123456789abcdef\n"));
            }
        }
    }

    #[test]
    fn merge_mcp_server_empty() {
        let result = merge_mcp_server(
            None,
            "mcpServers",
            "test-server",
            json!({"url": "http://localhost"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["mcpServers"]["test-server"]["url"], "http://localhost");
    }

    #[test]
    fn merge_mcp_server_existing_preserves_others() {
        let existing = r#"{"mcpServers": {"other-server": {"url": "http://other"}}}"#;
        let result = merge_mcp_server(
            Some(existing),
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://new"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["mcpServers"]["other-server"]["url"], "http://other");
        assert_eq!(doc["mcpServers"]["mcp-agent-mail"]["url"], "http://new");
    }

    #[test]
    fn merge_mcp_server_updates_stale_entry() {
        let existing = r#"{"mcpServers": {"mcp-agent-mail": {"url": "http://old"}}}"#;
        let result = merge_mcp_server(
            Some(existing),
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://new"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["mcpServers"]["mcp-agent-mail"]["url"], "http://new");
    }

    #[test]
    fn merge_mcp_server_rewrites_underscore_alias_without_duplicate() {
        let existing = r#"{"mcpServers": {"mcp_agent_mail": {"url": "http://old"}, "other": {"url": "http://other"}}}"#;
        let result = merge_mcp_server(
            Some(existing),
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://new"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        let servers = doc["mcpServers"].as_object().expect("servers object");
        assert_eq!(servers["mcp-agent-mail"]["url"], "http://new");
        assert!(
            !servers.contains_key("mcp_agent_mail"),
            "legacy underscore alias should be removed"
        );
        assert_eq!(servers["other"]["url"], "http://other");
    }

    #[test]
    fn merge_mcp_server_preserves_other_keys() {
        let existing = r#"{"someOtherSetting": true, "mcpServers": {}}"#;
        let result = merge_mcp_server(
            Some(existing),
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://localhost"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["someOtherSetting"], json!(true));
    }

    #[test]
    fn merge_claude_local_scope_mcp_creates_nested_path() {
        // GH#168: from empty, builds projects.<path>.mcpServers.<name>.
        let result = merge_claude_local_scope_mcp(
            None,
            "/abs/repo",
            "mcp-agent-mail",
            json!({"type": "http", "url": "http://127.0.0.1:8765/mcp/"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            doc["projects"]["/abs/repo"]["mcpServers"]["mcp-agent-mail"]["url"],
            json!("http://127.0.0.1:8765/mcp/")
        );
    }

    #[test]
    fn merge_claude_local_scope_mcp_preserves_unrelated_keys() {
        // Unrelated top-level keys, other projects, and the user-scope top-level
        // mcpServers must all survive the merge.
        let existing = r#"{
  "numStartups": 7,
  "mcpServers": { "other-user-server": { "url": "x" } },
  "projects": {
    "/other/repo": { "mcpServers": { "keep": { "url": "y" } } },
    "/abs/repo": { "allowedTools": ["Bash"] }
  }
}"#;
        let result = merge_claude_local_scope_mcp(
            Some(existing),
            "/abs/repo",
            "mcp-agent-mail",
            json!({"url": "z"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["numStartups"], json!(7));
        assert_eq!(doc["mcpServers"]["other-user-server"]["url"], json!("x"));
        assert_eq!(
            doc["projects"]["/other/repo"]["mcpServers"]["keep"]["url"],
            json!("y")
        );
        // existing per-project keys preserved alongside the inserted server
        assert_eq!(
            doc["projects"]["/abs/repo"]["allowedTools"],
            json!(["Bash"])
        );
        assert_eq!(
            doc["projects"]["/abs/repo"]["mcpServers"]["mcp-agent-mail"]["url"],
            json!("z")
        );
    }

    #[test]
    fn merge_claude_local_scope_mcp_idempotent_and_dedupes_alias() {
        // Re-running replaces in place; the underscore alias is removed.
        let seeded = r#"{"projects":{"/r":{"mcpServers":{"mcp_agent_mail":{"url":"old"}}}}}"#;
        let result = merge_claude_local_scope_mcp(
            Some(seeded),
            "/r",
            "mcp-agent-mail",
            json!({"url": "new"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        let servers = doc["projects"]["/r"]["mcpServers"].as_object().unwrap();
        assert!(
            !servers.contains_key("mcp_agent_mail"),
            "alias must be dropped"
        );
        assert_eq!(servers["mcp-agent-mail"]["url"], json!("new"));
        assert_eq!(servers.len(), 1);
    }

    #[test]
    fn config_actions_cursor() {
        let params = SetupParams {
            host: "127.0.0.1".into(),
            port: 8765,
            path: "/mcp/".into(),
            token: "test-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: PathBuf::from("/tmp/project"),
            skip_user_config: true,
            ..Default::default()
        };
        let actions = AgentPlatform::Cursor.config_actions(&params);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].file_path.ends_with("cursor.mcp.json"));
        match &actions[0].content {
            ConfigContent::JsonMerge {
                servers_key,
                server_value,
                ..
            } => {
                assert_eq!(*servers_key, "mcpServers");
                assert_eq!(server_value["type"], "http");
                assert!(server_value["url"].as_str().unwrap().contains("8765"));
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    // ---- security issue #148: bearer token in *.mcp.json must be gitignored ----

    /// Every project-local config file a platform writes that can embed a token
    /// must be covered by the gitignore `run_setup` generates.
    #[test]
    fn run_setup_gitignore_covers_every_emitted_token_bearing_file() {
        let tmp = setup_real_tempdir();
        let params = SetupParams {
            host: "127.0.0.1".into(),
            port: 8765,
            path: "/mcp/".into(),
            token: "live-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(AgentPlatform::ALL.to_vec()),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };
        let _ = run_setup(&params);

        let gitignore = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        let lines: Vec<&str> = gitignore.lines().map(str::trim).collect();
        assert!(
            lines.contains(&".env"),
            "gitignore must cover .env: {gitignore}"
        );

        // For every platform, every project-local token-bearing file it writes
        // must appear in the generated .gitignore.
        for platform in AgentPlatform::ALL {
            for file in platform.project_local_secret_files() {
                assert!(
                    lines.contains(file),
                    "gitignore is missing {file} (platform {platform}); contents:\n{gitignore}"
                );
            }
        }
        // Spot-check the high-risk filenames the old hardcoded list missed.
        // (GH#168: Claude no longer writes a token-bearing file into the project
        // dir — its MCP config lives in `~/.claude.json` — so it is no longer
        // expected here.)
        for expected in [
            "cursor.mcp.json",
            "gemini.mcp.json",
            ".omp/mcp.json",
            "factory.mcp.json",
            "windsurf.mcp.json",
            "cline.mcp.json",
            "opencode.json",
            ".vscode/mcp.json",
        ] {
            assert!(
                lines.contains(&expected),
                "gitignore must cover {expected}: {gitignore}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_setup_refuses_project_secret_when_gitignore_cannot_be_secured() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside-gitignore");
        std::fs::write(&outside, "sentinel\n").unwrap();
        symlink(&outside, tmp.path().join(".gitignore")).unwrap();
        let params = SetupParams {
            token: "live-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        assert!(matches!(
            results[0].actions[0].outcome,
            ActionOutcome::Failed(_)
        ));
        assert!(!tmp.path().join(".omp/mcp.json").exists());
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "sentinel\n");
    }

    #[test]
    fn run_setup_refuses_literal_bearer_in_git_tracked_omp_config() {
        let tmp = setup_real_tempdir();
        let config = tmp.path().join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = "{\"mcpServers\":{\"operator-owned\":{\"command\":\"keep\"}}}\n";
        std::fs::write(&config, original).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(["add", "--", ".omp/mcp.json"])
                .status()
                .unwrap()
                .success()
        );
        let params = SetupParams {
            token: "must-not-enter-index".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        let ActionOutcome::Failed(error) = &results[0].actions[0].outcome else {
            panic!("tracked OMP config must fail closed: {results:?}");
        };
        assert!(error.contains("Git-tracked config"), "{error}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        assert!(
            std::fs::read_dir(config.parent().unwrap())
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".bak"))
        );
    }

    #[test]
    fn run_setup_dry_run_refuses_tracked_omp_config_without_writing() {
        let tmp = setup_real_tempdir();
        let config = tmp.path().join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = "{\"mcpServers\":{\"operator-owned\":{\"command\":\"keep\"}}}\n";
        std::fs::write(&config, original).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(["add", "--", ".omp/mcp.json"])
                .status()
                .unwrap()
                .success()
        );
        let flock_sentinel = tmp.path().join(".git/am.git-serialize.lock");
        assert!(!flock_sentinel.exists());
        let params = SetupParams {
            token: "must-not-enter-index".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            dry_run: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        let ActionOutcome::Failed(error) = &results[0].actions[0].outcome else {
            panic!("tracked OMP config must fail closed in dry-run: {results:?}");
        };
        assert!(error.contains("Git-tracked config"), "{error}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        assert!(!tmp.path().join(".gitignore").exists());
        assert!(!flock_sentinel.exists());
    }

    #[cfg(unix)]
    #[test]
    fn run_setup_dry_run_refuses_symlinked_omp_config_without_writing() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let config = tmp.path().join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let outside = tmp.path().join("outside-config.json");
        let original = "{\"operator\":\"owned\"}\n";
        std::fs::write(&outside, original).unwrap();
        symlink(&outside, &config).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        let flock_sentinel = tmp.path().join(".git/am.git-serialize.lock");
        let params = SetupParams {
            token: "must-not-reach-symlink".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            dry_run: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        let ActionOutcome::Failed(error) = &results[0].actions[0].outcome else {
            panic!("symlinked OMP config must fail closed in dry-run: {results:?}");
        };
        assert!(error.contains("must not be a symlink"), "{error}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        assert!(!tmp.path().join(".gitignore").exists());
        assert!(!flock_sentinel.exists());
    }

    #[cfg(unix)]
    #[test]
    fn run_setup_dry_run_refuses_symlinked_gitignore_without_writing() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let config = tmp.path().join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original_config = "{\"operator\":\"owned\"}\n";
        std::fs::write(&config, original_config).unwrap();
        let outside = tmp.path().join("outside-gitignore");
        let original_gitignore = "operator-owned\n";
        std::fs::write(&outside, original_gitignore).unwrap();
        symlink(&outside, tmp.path().join(".gitignore")).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        let flock_sentinel = tmp.path().join(".git/am.git-serialize.lock");
        let params = SetupParams {
            token: "must-not-reach-unsafe-gitignore".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            dry_run: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        let ActionOutcome::Failed(error) = &results[0].actions[0].outcome else {
            panic!("symlinked .gitignore must fail closed in dry-run: {results:?}");
        };
        assert!(error.contains("must not be a symlink"), "{error}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original_config);
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            original_gitignore
        );
        assert!(!flock_sentinel.exists());
    }

    #[test]
    fn run_setup_token_rotation_keeps_live_config_and_backup_out_of_git_status() {
        let tmp = setup_real_tempdir();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        let mut params = SetupParams {
            token: "old-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };
        let first = run_setup(&params);
        assert!(matches!(
            first[0].actions[0].outcome,
            ActionOutcome::Created
        ));
        params.token = "new-secret-token".into();
        let second = run_setup(&params);
        assert!(matches!(
            second[0].actions[0].outcome,
            ActionOutcome::Updated
        ));

        let backup = std::fs::read_dir(tmp.path().join(".omp"))
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".bak"))
            .expect("token rotation must preserve the old config in a backup");
        assert!(
            std::fs::read_to_string(backup.path())
                .unwrap()
                .contains("Bearer old-secret-token")
        );
        let status = Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        assert!(status.status.success());
        let status = String::from_utf8(status.stdout).unwrap();
        assert!(
            !status.contains(".omp/"),
            "secret artifacts leaked: {status}"
        );
        assert!(!status.contains(".bak"), "backup leaked: {status}");
        assert!(
            !status.contains(".replaced"),
            "retained predecessor leaked: {status}"
        );
    }

    #[test]
    fn run_setup_token_removal_protects_backup_of_old_literal_secret() {
        let tmp = setup_real_tempdir();
        let config = tmp.path().join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","enabled":true,"headers":{"Authorization":"Bearer old-secret-token"}}}}"#,
        )
        .unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        let params = SetupParams {
            token: String::new(),
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };

        let result = run_setup(&params);
        assert!(matches!(
            result[0].actions[0].outcome,
            ActionOutcome::Updated
        ));
        assert!(
            !std::fs::read_to_string(&config)
                .unwrap()
                .contains("old-secret-token")
        );
        let backup = std::fs::read_dir(config.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".bak"))
            .expect("old literal secret must be backed up before removal");
        assert!(
            std::fs::read_to_string(backup.path())
                .unwrap()
                .contains("Bearer old-secret-token")
        );
        let status = Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        assert!(status.status.success());
        let status = String::from_utf8(status.stdout).unwrap();
        assert!(
            !status.contains(".omp/"),
            "secret artifacts leaked: {status}"
        );
        assert!(!status.contains(".bak"), "backup leaked: {status}");
        assert!(
            !status.contains(".replaced"),
            "retained predecessor leaked: {status}"
        );
    }

    #[test]
    fn run_setup_gitignores_project_local_omp_agent_dir_override() {
        let tmp = setup_real_tempdir();
        let override_path = tmp.path().join("custom-agent/mcp.json");
        let params = SetupParams {
            token: "live-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            omp_user_config_path_override: Some(override_path.clone()),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: false,
            skip_hooks: true,
            ..Default::default()
        };

        let results = run_setup(&params);
        assert!(
            results[0]
                .actions
                .iter()
                .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_)))
        );
        let gitignore = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert!(
            gitignore
                .lines()
                .any(|line| line == "/custom-agent/mcp.json")
        );
        assert!(
            std::fs::read_to_string(override_path)
                .unwrap()
                .contains("Bearer live-secret-token")
        );
    }

    #[test]
    fn run_setup_escapes_gitignore_metacharacters_in_omp_override_path() {
        let tmp = setup_real_tempdir();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        // Brackets are Git glob metacharacters and valid filenames on Windows.
        let override_path = tmp.path().join("custom[agent]/mcp[local].json");
        let mut params = SetupParams {
            token: "first-secret".into(), // ubs:ignore -- synthetic test credential.
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            omp_user_config_path_override: Some(override_path.clone()),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: false,
            skip_hooks: true,
            ..Default::default()
        };
        let initial = run_setup(&params);
        assert!(
            initial[0]
                .actions
                .iter()
                .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_))),
            "initial literal-metacharacter setup: {:?}",
            initial[0].actions
        );
        params.token = "second-secret".into();
        let rotated = run_setup(&params);
        assert!(
            rotated[0]
                .actions
                .iter()
                .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_))),
            "rotated literal-metacharacter setup: {:?}",
            rotated[0].actions
        );

        let status = Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .unwrap();
        assert!(status.status.success());
        let status = String::from_utf8(status.stdout).unwrap();
        assert!(
            !status.contains("custom[agent]"),
            "metacharacter path was not ignored literally: {status}"
        );
        assert!(
            std::fs::read_dir(override_path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".bak")),
            "token rotation should exercise the escaped backup pattern"
        );
    }

    /// `project_local_secret_files()` must list exactly the project-dir files
    /// each platform's `config_actions` actually writes (keep them in sync so a
    /// new client doesn't leak a token). User-level (home) files are excluded.
    #[test]
    fn project_local_secret_files_matches_emitted_project_dir_actions() {
        // home_dir MUST be outside project_dir, otherwise user-level configs
        // (e.g. ~/.claude/settings.json) would appear nested under the project.
        let proj_tmp = tempfile::tempdir().unwrap();
        let home_tmp = tempfile::tempdir().unwrap();
        let pdir = proj_tmp.path();
        let home = home_tmp.path().to_path_buf();
        for platform in AgentPlatform::ALL {
            let params = SetupParams {
                token: "tok".into(),
                project_dir: pdir.to_path_buf(),
                home_dir_override: Some(home.clone()),
                agents: Some(vec![*platform]),
                skip_user_config: false,
                skip_hooks: false,
                ..Default::default()
            };
            // Project-dir-relative file paths this platform writes.
            let emitted: Vec<String> = platform
                .config_actions(&params)
                .iter()
                .filter(|a| a.file_path.starts_with(pdir))
                .filter_map(|a| {
                    a.file_path
                        .strip_prefix(pdir)
                        .ok()
                        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                })
                // Claude's hooks file (.claude/settings.json) is project-local
                // but carries no token; the secret file is settings.local.json.
                .filter(|rel| rel != ".claude/settings.json")
                .collect();
            let declared: Vec<String> = platform
                .project_local_secret_files()
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            for rel in &emitted {
                assert!(
                    declared.contains(rel),
                    "{platform}: project-local file {rel} is written but not declared in \
                     project_local_secret_files() (would leak under git add -A)"
                );
            }
        }
    }

    /// Under `--no-auth` (empty token), no `Authorization` header is written
    /// into any project-local config — never a live or blank bearer credential.
    #[test]
    fn empty_token_writes_no_authorization_header() {
        for platform in AgentPlatform::ALL {
            let params = SetupParams {
                token: String::new(),
                project_dir: PathBuf::from("/tmp/p"),
                home_dir_override: Some(PathBuf::from("/tmp/home")),
                skip_user_config: true,
                skip_hooks: true,
                ..Default::default()
            };
            for action in platform.config_actions(&params) {
                let serialized = match &action.content {
                    ConfigContent::JsonMerge { server_value, .. }
                    | ConfigContent::ClaudeLocalScopeMcp { server_value, .. } => {
                        serde_json::to_string(server_value).unwrap()
                    }
                    ConfigContent::JsonFull(v) => serde_json::to_string(v).unwrap(),
                    ConfigContent::TomlSection { key_values, .. } => key_values
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    ConfigContent::HooksMerge { .. } => String::new(),
                };
                assert!(
                    !serialized.contains("Bearer") && !serialized.contains("Authorization"),
                    "{platform} emitted an Authorization header with an empty token: {serialized}"
                );
            }
        }
    }

    /// With a real token, the Authorization header IS present (regression guard
    /// so the empty-token suppression doesn't strip auth from authed runs).
    #[test]
    fn nonempty_token_writes_authorization_header() {
        let params = SetupParams {
            token: "real-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: PathBuf::from("/tmp/p"),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };
        let actions = AgentPlatform::Cursor.config_actions(&params);
        let ConfigContent::JsonMerge {
            server_value: value,
            ..
        } = &actions[0].content
        else {
            panic!("expected JsonMerge");
        };
        assert_eq!(value["headers"]["Authorization"], "Bearer real-token");
    }

    /// GH#307: `am doctor`'s bearer sub-check and `am setup` must agree on
    /// which configs are supposed to carry an `Authorization` header.
    /// User-level configs are written world-readable and are therefore
    /// deliberately token-free; the `0600` project-local files carry the token.
    #[test]
    fn config_paths_without_expected_bearer_token_lists_the_header_free_user_configs() {
        let home = PathBuf::from("/home/tester");
        let params = SetupParams {
            token: "live-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: PathBuf::from("/tmp/project"),
            home_dir_override: Some(home.clone()),
            agents: Some(vec![AgentPlatform::Cursor]),
            skip_hooks: true,
            ..Default::default()
        };

        let header_free = config_paths_without_expected_bearer_token(&params);

        assert!(
            header_free.contains(&home.join(".cursor").join("mcp.json")),
            "the Cursor user config is written without a bearer header: {header_free:?}"
        );
        assert!(
            !header_free.contains(&PathBuf::from("/tmp/project").join("cursor.mcp.json")),
            "the project-local Cursor config DOES carry the token: {header_free:?}"
        );
    }

    /// The answer is derived from the real action list, so it tracks every
    /// platform rather than a hand-maintained allowlist — and it is exactly
    /// the complement of "the action has an expected Authorization header".
    #[test]
    fn config_paths_without_expected_bearer_token_is_the_complement_of_expected_auth() {
        let params = SetupParams {
            token: "live-secret-token".into(), // ubs:ignore -- synthetic test credential.
            project_dir: PathBuf::from("/tmp/project"),
            home_dir_override: Some(PathBuf::from("/home/tester")),
            skip_hooks: true,
            ..Default::default()
        };
        let header_free = config_paths_without_expected_bearer_token(&params);

        for platform in AgentPlatform::ALL {
            for action in platform.config_actions(&params) {
                if matches!(action.content, ConfigContent::HooksMerge { .. }) {
                    continue;
                }
                let expects_auth =
                    expected_authorization_for_action(&action, &params.token).is_some();
                assert_eq!(
                    !expects_auth,
                    header_free.contains(&action.file_path),
                    "{} ({:?}) disagrees with its expected-auth verdict",
                    action.file_path.display(),
                    platform
                );
            }
        }
    }

    /// With no token there is nothing to write anywhere, so every config is
    /// header-free — the doctor sub-check that consumes this only runs when a
    /// canonical token exists.
    #[test]
    fn config_paths_without_expected_bearer_token_covers_everything_when_unauthenticated() {
        let params = SetupParams {
            token: String::new(),
            project_dir: PathBuf::from("/tmp/project"),
            home_dir_override: Some(PathBuf::from("/home/tester")),
            agents: Some(vec![AgentPlatform::Cursor]),
            skip_hooks: true,
            ..Default::default()
        };
        let header_free = config_paths_without_expected_bearer_token(&params);
        assert!(header_free.contains(&PathBuf::from("/tmp/project").join("cursor.mcp.json")));
    }

    #[test]
    fn config_actions_gemini_uses_http_url() {
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            skip_user_config: true,
            ..Default::default()
        };
        let actions = AgentPlatform::Gemini.config_actions(&params);
        assert_eq!(actions.len(), 1);
        match &actions[0].content {
            ConfigContent::JsonMerge { server_value, .. } => {
                assert!(server_value.get("httpUrl").is_some(), "Gemini uses httpUrl");
                assert!(
                    server_value.get("type").is_none(),
                    "Gemini has no type field"
                );
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    #[test]
    fn config_actions_omp_uses_native_http_config_paths() {
        let temp = setup_real_tempdir();
        let home = temp.path().join("omp-home");
        let project = temp.path().join("project");
        let params = SetupParams {
            token: "tok".into(),
            project_dir: project.clone(),
            home_dir_override: Some(home.clone()),
            skip_user_config: false,
            ..Default::default()
        };
        let actions = AgentPlatform::Omp.config_actions(&params);
        assert_eq!(
            actions.len(),
            2,
            "project-local + default-profile user config"
        );
        assert_eq!(actions[0].file_path, project.join(".omp/mcp.json"));
        assert_eq!(actions[1].file_path, home.join(".omp/agent/mcp.json"));

        for action in &actions {
            match &action.content {
                ConfigContent::JsonMerge {
                    servers_key,
                    server_value,
                    ..
                } => {
                    assert_eq!(*servers_key, "mcpServers");
                    assert_eq!(server_value["type"], "http");
                    assert_eq!(server_value["url"], "http://127.0.0.1:8765/mcp/");
                    assert_eq!(server_value["headers"]["Authorization"], "Bearer tok");
                    assert_eq!(server_value["enabled"], true);
                }
                _ => panic!("expected OMP JsonMerge action"),
            }
        }
    }

    #[test]
    fn omp_setup_reenables_project_entry_removes_stale_oauth_and_preserves_project_lists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // macOS exposes its default temporary directory through the `/var`
        // compatibility symlink, which the production writer intentionally
        // refuses to traverse. Exercise the writer through the real path.
        let tmp_root = std::fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let project_dir = tmp_root.join("project");
        let config_path = project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config_path.parent().expect("config parent"))
            .expect("create config parent");
        std::fs::write(
            &config_path,
            r#"{
  "disabledServers": ["other", "mcp_agent_mail", "mcp-agent-mail", "agent-mail"],
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/api/",
      "enabled": "false",
      "timeout": 45000,
      "requestIdFormat": "string",
      "auth": {
        "type": "oauth",
        "credentialId": "stale-credential"
      },
      "oauth": {
        "clientId": "stale-client",
        "authorizationUrl": "https://stale.example/authorize"
      },
      "headers": {
        "authorization": "Bearer stale",
        "X-Trace": "preserve-me"
      }
    },
    "sibling": {"command": "node"}
  },
  "servers": {
    "agent-mail": {"command": "legacy-agent-mail", "args": []},
    "legacy-sibling": {"command": "node"}
  }
}
"#,
        )
        .expect("write disabled OMP config");

        let params = SetupParams {
            token: "tok".into(),
            project_dir,
            home_dir_override: Some(tmp_root.join("home")),
            skip_user_config: true,
            ..Default::default()
        };
        let action = AgentPlatform::Omp
            .config_actions(&params)
            .into_iter()
            .next()
            .expect("OMP project action");
        assert_eq!(
            write_config_atomic(&action, true).expect("write config"),
            ActionOutcome::Updated
        );

        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(&config_path).expect("read updated config"),
        )
        .expect("parse updated config");
        assert_eq!(
            doc["mcpServers"]["mcp-agent-mail"]["enabled"],
            Value::Bool(true)
        );
        assert_eq!(doc["mcpServers"]["mcp-agent-mail"]["timeout"], 45000);
        assert_eq!(
            doc["mcpServers"]["mcp-agent-mail"]["requestIdFormat"],
            "string"
        );
        assert!(
            doc["mcpServers"]["mcp-agent-mail"].get("auth").is_none(),
            "an explicit OAuth credential can replace the setup bearer at runtime"
        );
        assert!(
            doc["mcpServers"]["mcp-agent-mail"].get("oauth").is_none(),
            "stale OAuth client metadata must not survive canonical bearer setup"
        );
        assert_eq!(
            doc["mcpServers"]["mcp-agent-mail"]["headers"],
            json!({"Authorization": "Bearer tok", "X-Trace": "preserve-me"})
        );
        assert_eq!(doc["mcpServers"]["sibling"]["command"], "node");
        assert!(doc["servers"].get("agent-mail").is_none());
        assert_eq!(doc["servers"]["legacy-sibling"]["command"], "node");
        assert_eq!(
            doc["disabledServers"],
            json!(["other", "mcp_agent_mail", "mcp-agent-mail", "agent-mail"]),
            "OMP ignores project runtime lists, so setup must leave them untouched"
        );
        assert_eq!(
            write_config_atomic(&action, true).expect("idempotent rewrite"),
            ActionOutcome::Unchanged
        );
    }

    #[test]
    fn omp_setup_refuses_malformed_active_user_runtime_lists_without_writing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tmp_root = std::fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let project_dir = tmp_root.join("project");
        let home = tmp_root.join("home");
        let config_path = home.join(".omp/agent/mcp.json");
        std::fs::create_dir_all(config_path.parent().expect("config parent"))
            .expect("create config parent");
        let original = r#"{
  "disabledServers": ["mcp-agent-mail", 7],
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "enabled": false
    }
  }
}
"#;
        std::fs::write(&config_path, original).expect("write malformed OMP config");

        let params = SetupParams {
            token: "tok".into(),
            project_dir,
            home_dir_override: Some(home),
            skip_user_config: false,
            ..Default::default()
        };
        let action = AgentPlatform::Omp
            .config_actions(&params)
            .into_iter()
            .find(|action| action.file_path == config_path)
            .expect("OMP active-user action");
        let error = write_config_atomic(&action, true)
            .expect_err("malformed OMP disablement authority must fail closed");

        assert!(error.to_string().contains("entries must be strings"));
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("read untouched config"),
            original
        );
    }

    #[test]
    fn omp_setup_reconciles_only_agent_mail_names_in_active_user_runtime_lists() {
        let tmp = setup_real_tempdir();
        let project_dir = tmp.path().join("project");
        let home = tmp.path().join("home");
        let config_path = home.join(".omp/agent/mcp.json");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &config_path,
            r#"{
  "disabledServers": ["sibling", "mcp-agent-mail"],
  "enabledServers": ["mcp_agent_mail", "agent-mail"],
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://stale.example/mcp",
      "enabled": false
    }
  }
}"#,
        )
        .unwrap();
        let params = SetupParams {
            token: "tok".into(),
            project_dir,
            home_dir_override: Some(home),
            skip_user_config: false,
            ..Default::default()
        };
        let action = AgentPlatform::Omp
            .config_actions(&params)
            .into_iter()
            .find(|action| action.file_path == config_path)
            .expect("OMP active-user action");

        write_config_atomic(&action, true).expect("reconcile active-user OMP config");

        let document: Value = serde_json::from_str(
            &std::fs::read_to_string(&config_path).expect("read active-user OMP config"),
        )
        .unwrap();
        assert_eq!(document["disabledServers"], json!(["sibling"]));
        assert_eq!(document["enabledServers"], json!([]));
        assert_eq!(document["mcpServers"]["mcp-agent-mail"]["enabled"], true);
    }

    #[test]
    fn config_actions_omp_honors_resolved_active_profile_path() {
        let temp = setup_real_tempdir();
        let home = temp.path().join("omp-home");
        let active_profile_config = home.join(".omp/profiles/work/agent/mcp.json");
        let params = SetupParams {
            token: "tok".into(),
            project_dir: temp.path().join("project"),
            home_dir_override: Some(home),
            omp_user_config_path_override: Some(active_profile_config.clone()),
            skip_user_config: false,
            ..Default::default()
        };

        let actions = AgentPlatform::Omp.config_actions(&params);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[1].file_path, active_profile_config);
        assert!(actions[1].description.contains("active-profile"));
    }

    #[test]
    fn omp_home_authority_must_be_absolute() {
        let missing =
            require_absolute_omp_home_dir(None).expect_err("missing OMP home must fail closed");
        assert!(
            missing
                .to_string()
                .contains("absolute, traversal-free home directory")
        );

        let relative = require_absolute_omp_home_dir(Some(PathBuf::from("home")))
            .expect_err("relative OMP home must fail closed");
        assert!(
            relative
                .to_string()
                .contains("absolute, traversal-free home directory")
        );

        let temp = setup_real_tempdir();
        let absolute = temp.path().join("home");
        assert_eq!(
            require_absolute_omp_home_dir(Some(absolute.clone())).unwrap(),
            absolute
        );

        // PathBuf::join normalizes parent components in Windows verbatim paths.
        // Construct the raw authority so the validator actually sees traversal.
        let traversing = PathBuf::from(format!(
            "{}{}home{}..{}outside",
            temp.path().display(),
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        ));
        let error = require_absolute_omp_home_dir(Some(traversing))
            .expect_err("an absolute path with parent traversal must fail closed");
        assert!(error.to_string().contains("traversal-free"));
    }

    #[test]
    fn run_setup_omp_fails_before_writes_without_absolute_user_authority() {
        let temp = setup_real_tempdir();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sentinel = project.join("operator-owned");
        std::fs::write(&sentinel, "sentinel\n").unwrap();
        let missing_process_home = EnvVarGuard::unset(TEST_OMP_HOME_DIR_OVERRIDE_KEY);
        // The original leak wrote `./~/.omp/agent/mcp.json` under the process
        // cwd, not under project_dir, so watch the cwd for relative roots too.
        let cwd = std::env::current_dir().unwrap();
        let cwd_roots: Vec<PathBuf> = ["~", "relative-home", "relative-omp"]
            .iter()
            .map(|root| cwd.join(root))
            .filter(|root| !root.exists())
            .collect();
        let relative_override = |path: &str| SetupParams {
            project_dir: project.clone(),
            omp_user_config_path_override: Some(PathBuf::from(path)),
            agents: Some(vec![AgentPlatform::Omp]),
            token: "must-not-be-written".to_string(), // ubs:ignore -- synthetic test credential.
            skip_hooks: true,
            ..SetupParams::default()
        };

        for mut params in [
            SetupParams {
                project_dir: project.clone(),
                agents: Some(vec![AgentPlatform::Omp]),
                token: "must-not-be-written".to_string(), // ubs:ignore -- synthetic test credential.
                skip_hooks: true,
                ..SetupParams::default()
            },
            SetupParams {
                project_dir: project.clone(),
                home_dir_override: Some(PathBuf::from("relative-home")),
                agents: Some(vec![AgentPlatform::Omp]),
                token: "must-not-be-written".to_string(), // ubs:ignore -- synthetic test credential.
                skip_hooks: true,
                ..SetupParams::default()
            },
            SetupParams {
                project_dir: project.clone(),
                omp_user_config_path_override: Some(PathBuf::from(format!(
                    "{}{}user{}..{}escaped{}mcp.json",
                    temp.path().display(),
                    std::path::MAIN_SEPARATOR,
                    std::path::MAIN_SEPARATOR,
                    std::path::MAIN_SEPARATOR,
                    std::path::MAIN_SEPARATOR
                ))),
                agents: Some(vec![AgentPlatform::Omp]),
                token: "must-not-be-written".to_string(), // ubs:ignore -- synthetic test credential.
                skip_hooks: true,
                ..SetupParams::default()
            },
            relative_override("~/.omp/agent/mcp.json"),
            relative_override("relative-omp/agent/mcp.json"),
        ] {
            params.skip_user_config = true;
            let results = run_setup(&params);
            assert_eq!(results.len(), 1);
            let ActionOutcome::Failed(error) = &results[0].actions[0].outcome else {
                panic!("unresolved OMP authority must fail closed: {results:?}");
            };
            assert!(error.contains("before writing any config bytes"));
            assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "sentinel\n");
            assert!(!project.join(".omp").exists());
            assert!(!project.join(".gitignore").exists());
            for root in &cwd_roots {
                assert!(
                    !root.exists(),
                    "relative OMP authority wrote under the process cwd: {}",
                    root.display()
                );
            }
        }

        drop(missing_process_home);
        let process_home = temp.path().join("process-home");
        let _absolute_process_home = EnvVarGuard::set(
            TEST_OMP_HOME_DIR_OVERRIDE_KEY,
            process_home.display().to_string(),
        );
        let params = SetupParams {
            project_dir: project.clone(),
            agents: Some(vec![AgentPlatform::Omp]),
            token: "ordinary-direct-setup".to_string(), // ubs:ignore -- synthetic test credential.
            skip_hooks: true,
            ..SetupParams::default()
        };
        let results = run_setup(&params);
        assert!(
            results[0]
                .actions
                .iter()
                .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_)))
        );
        assert!(project.join(".omp/mcp.json").is_file());
        assert!(process_home.join(".omp/agent/mcp.json").is_file());
    }

    #[test]
    fn resolve_omp_config_paths_matches_v18_profile_precedence() {
        let temp = setup_real_tempdir();
        let home_path = temp.path().join("home");
        let cwd_path = temp.path().join("repo");
        let home = home_path.as_path();
        let cwd = cwd_path.as_path();

        let named = resolve_omp_config_paths(
            home,
            cwd,
            Some(" work "),
            Some("legacy"),
            Some(".custom-omp"),
            Some("ignored-for-named-profile"),
        )
        .unwrap();
        assert_eq!(named.config_root, home.join(".custom-omp"));
        assert_eq!(
            named.user_mcp_config,
            home.join(".custom-omp/profiles/work/agent/mcp.json")
        );

        let explicit_default = resolve_omp_config_paths(
            home,
            cwd,
            Some(""),
            Some("legacy"),
            None,
            Some("relative-agent-dir"),
        )
        .unwrap();
        assert_eq!(
            explicit_default.user_mcp_config,
            cwd.join("relative-agent-dir/mcp.json"),
            "an explicitly empty OMP_PROFILE selects default and must not fall through to PI_PROFILE"
        );

        let legacy = resolve_omp_config_paths(
            home,
            cwd,
            None,
            Some("legacy"),
            None,
            Some("ignored-for-named-profile"),
        )
        .unwrap();
        assert_eq!(
            legacy.user_mcp_config,
            home.join(".omp/profiles/legacy/agent/mcp.json")
        );
    }

    #[test]
    fn resolve_omp_config_paths_rejects_traversal_and_ambiguous_prefixes() {
        let temp = setup_real_tempdir();
        let home = temp.path();
        let cwd = temp.path();

        for config_dir in [
            "../escape",
            ".omp/../../escape",
            "C:\\escape",
            "\\\\host\\share",
        ] {
            let error = resolve_omp_config_paths(home, cwd, None, None, Some(config_dir), None)
                .expect_err("unsafe PI_CONFIG_DIR must fail closed");
            assert!(error.to_string().contains("PI_CONFIG_DIR"));
        }

        for agent_dir in ["../escape", "agent/../../escape", "C:escape"] {
            let error = resolve_omp_config_paths(home, cwd, None, None, None, Some(agent_dir))
                .expect_err("unsafe PI_CODING_AGENT_DIR must fail closed");
            assert!(error.to_string().contains("PI_CODING_AGENT_DIR"));
        }
        // A fully qualified Windows authority is valid on Windows, but is an
        // ambiguous foreign prefix on Unix. Drive-relative C:escape above is
        // rejected on both platforms.
        let windows_absolute =
            resolve_omp_config_paths(home, cwd, None, None, None, Some("C:\\escape"));
        #[cfg(windows)]
        assert_eq!(
            windows_absolute.unwrap().user_mcp_config,
            PathBuf::from("C:\\escape\\mcp.json")
        );
        #[cfg(not(windows))]
        assert!(windows_absolute.is_err());

        let relative_cwd = resolve_omp_config_paths(
            home,
            Path::new("relative-cwd"),
            None,
            None,
            None,
            Some("agent"),
        )
        .expect_err("relative working directory must fail closed");
        assert!(relative_cwd.to_string().contains("working directory"));
    }

    #[test]
    fn resolve_omp_settings_overlays_matches_runtime_path_rules() {
        let joined = std::env::join_paths([
            Path::new("relative.yml"),
            Path::new("~/profile overlay.yml"),
            Path::new("/absolute/overlay.yml"),
        ])
        .unwrap();
        let paths = resolve_omp_settings_overlay_paths(
            Some(&joined),
            Path::new("/work/repo"),
            Some(Path::new("/home/alice")),
        )
        .unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/work/repo/relative.yml"),
                PathBuf::from("/home/alice/profile overlay.yml"),
                PathBuf::from("/absolute/overlay.yml"),
            ]
        );

        let tilde = std::env::join_paths([Path::new("~/overlay.yml")]).unwrap();
        let error = resolve_omp_settings_overlay_paths(Some(&tilde), Path::new("/work/repo"), None)
            .expect_err("a tilde overlay without a home directory must fail closed");
        assert!(error.to_string().contains("home directory is unavailable"));
    }

    #[test]
    fn resolve_omp_config_paths_rejects_invalid_profiles_like_runtime_boot() {
        let temp = setup_real_tempdir();
        let home = temp.path();
        let cwd = temp.path();
        for invalid in [".", "..", "bad profile", "Work", "CON", "LPT9.txt", "bad."] {
            let error = resolve_omp_config_paths(home, cwd, Some(invalid), None, None, None)
                .expect_err("invalid explicit profile must fail closed");
            assert!(
                error.to_string().contains("invalid OMP profile"),
                "unexpected error for {invalid:?}: {error}"
            );

            let legacy_error = resolve_omp_config_paths(home, cwd, None, Some(invalid), None, None)
                .expect_err("invalid legacy PI_PROFILE must also fail closed");
            assert!(
                legacy_error.to_string().contains("invalid OMP profile"),
                "unexpected PI_PROFILE error for {invalid:?}: {legacy_error}"
            );
        }

        let precedence_error =
            resolve_omp_config_paths(home, cwd, Some("Work"), Some("valid"), None, None)
                .expect_err("invalid OMP_PROFILE must not fall through to valid PI_PROFILE");
        assert!(precedence_error.to_string().contains("invalid OMP profile"));

        let default = resolve_omp_config_paths(home, cwd, Some("default"), None, None, None)
            .expect("the explicit default profile is valid");
        assert_eq!(default.user_mcp_config, home.join(".omp/agent/mcp.json"));
    }

    #[test]
    fn config_actions_antigravity_uses_server_url_and_gemini_config_path() {
        // bd-47kjh.7.2: agy reads ~/.gemini/config/mcp_config.json (verified by
        // stracing the live agy 1.0.7 binary), NOT ~/.gemini/settings.json.
        let home = PathBuf::from("/tmp/agyhome");
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            home_dir_override: Some(home.clone()),
            skip_user_config: false,
            ..Default::default()
        };
        let actions = AgentPlatform::Antigravity.config_actions(&params);
        assert_eq!(actions.len(), 2, "project-local + user-level");

        // Project-local agy.mcp.json carries serverUrl + the bearer header.
        let project = &actions[0];
        assert_eq!(project.file_path, PathBuf::from("/tmp/p/agy.mcp.json"));
        match &project.content {
            ConfigContent::JsonMerge {
                servers_key,
                server_value,
                ..
            } => {
                assert_eq!(*servers_key, "mcpServers");
                assert!(
                    server_value.get("serverUrl").is_some(),
                    "agy 1.2.7 uses serverUrl for HTTP transport"
                );
                assert!(
                    server_value.get("type").is_none(),
                    "agy entry has no `type` field"
                );
                let auth = server_value
                    .get("headers")
                    .and_then(|h| h.get("Authorization"))
                    .and_then(Value::as_str);
                assert_eq!(auth, Some("Bearer tok"));
            }
            _ => panic!("expected JsonMerge for agy project-local config"),
        }

        // User-level config is ~/.gemini/config/mcp_config.json with NO token.
        let user = &actions[1];
        assert_eq!(
            user.file_path,
            home.join(".gemini").join("config").join("mcp_config.json"),
            "agy user-level config must live at ~/.gemini/config/mcp_config.json"
        );
        match &user.content {
            ConfigContent::JsonMerge { server_value, .. } => {
                assert!(server_value.get("serverUrl").is_some());
                assert!(
                    server_value.get("headers").is_none(),
                    "user-level agy config must NOT embed a bearer token (#148)"
                );
            }
            _ => panic!("expected JsonMerge for agy user-level config"),
        }
    }

    #[test]
    fn config_actions_antigravity_writes_no_token_under_no_auth() {
        // #148: empty token (am serve-http --no-auth) => no Authorization header
        // written into the project-local agy.mcp.json.
        let params = SetupParams {
            token: String::new(),
            project_dir: PathBuf::from("/tmp/p"),
            home_dir_override: Some(PathBuf::from("/tmp/home")),
            skip_user_config: true,
            ..Default::default()
        };
        let actions = AgentPlatform::Antigravity.config_actions(&params);
        assert_eq!(actions.len(), 1);
        match &actions[0].content {
            ConfigContent::JsonMerge { server_value, .. } => {
                let headers = server_value.get("headers").expect("headers object");
                assert!(
                    headers.get("Authorization").is_none(),
                    "no Authorization header may be written with an empty token"
                );
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    #[test]
    fn antigravity_setup_repairs_ignored_http_url_and_reports_real_transport() {
        let tmp = setup_real_tempdir();
        let params = SetupParams {
            project_dir: tmp.path().join("project"),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Antigravity]),
            token: "transport-fixture-token".into(), // ubs:ignore -- synthetic test credential.
            ..Default::default()
        };
        let actions = AgentPlatform::Antigravity.config_actions(&params);
        for action in &actions {
            std::fs::create_dir_all(action.file_path.parent().unwrap()).unwrap();
            std::fs::write(
                &action.file_path,
                json!({"mcpServers": {"mcp-agent-mail": {
                    "httpUrl": params.server_url()
                }}})
                .to_string(),
            )
            .unwrap();
        }
        let before = check_status(&params);
        for file in &before[0].config_files {
            assert!(!file.url_matches, "agy ignores httpUrl: {file:?}");
            assert_eq!(
                file.primary_drift_reason,
                ConfigDriftReason::UnsupportedConfig
            );
        }
        let results = run_setup(&params);
        assert!(
            results[0]
                .actions
                .iter()
                .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_)))
        );
        for action in &actions {
            let doc: Value =
                serde_json::from_slice(&std::fs::read(&action.file_path).unwrap()).unwrap();
            let entry = &doc["mcpServers"]["mcp-agent-mail"];
            assert_eq!(entry["serverUrl"], params.server_url());
            assert!(entry.get("httpUrl").is_none());
            assert!(entry.get("command").is_none());
        }
        let after = check_status(&params);
        for file in &after[0].config_files {
            assert_eq!(file.primary_drift_reason, ConfigDriftReason::Ok);
        }
        assert!(
            !serde_json::to_string(&after)
                .unwrap()
                .contains(&params.token)
        );
        // A stale recognized URL cannot be masked by an ignored healthy alias.
        let user_path = &actions[1].file_path;
        std::fs::write(
            user_path,
            json!({"mcpServers": {"mcp-agent-mail": {
                "serverUrl": "http://stale.invalid/mcp/",
                "httpUrl": params.server_url(),
                "url": params.server_url()
            }}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            check_status(&params)[0].config_files[1].primary_drift_reason,
            ConfigDriftReason::StaleHttpPath
        );
    }

    #[test]
    fn config_actions_codex_uses_http_url() {
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            path: "/api/".into(),
            ..Default::default()
        };
        let actions = AgentPlatform::Codex.config_actions(&params);
        assert_eq!(actions.len(), 1);
        match &actions[0].content {
            ConfigContent::TomlSection {
                section_header,
                key_values,
            } => {
                assert_eq!(section_header, "[mcp_servers.mcp_agent_mail]");
                assert!(
                    key_values.contains(&("url".into(), "\"http://127.0.0.1:8765/api/\"".into()))
                );
                assert!(key_values.contains(&("startup_timeout_sec".into(), "30".into())));
                assert!(key_values.contains(&(
                    "http_headers".into(),
                    "{ Authorization = \"Bearer tok\" }".into(),
                )));
            }
            _ => panic!("expected TomlSection"),
        }
    }

    #[test]
    fn config_actions_opencode_uses_mcp_key_and_remote_type() {
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            ..Default::default()
        };
        let actions = AgentPlatform::OpenCode.config_actions(&params);
        assert_eq!(actions.len(), 1);
        match &actions[0].content {
            ConfigContent::JsonMerge {
                servers_key,
                server_value,
                ..
            } => {
                assert_eq!(*servers_key, "mcp");
                assert_eq!(server_value["type"], "remote");
                assert_eq!(server_value["enabled"], true);
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    #[test]
    fn config_actions_copilot_uses_servers_key() {
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            ..Default::default()
        };
        let actions = AgentPlatform::GithubCopilot.config_actions(&params);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].file_path.ends_with(".vscode/mcp.json"));
        match &actions[0].content {
            ConfigContent::JsonMerge { servers_key, .. } => {
                assert_eq!(*servers_key, "servers");
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    #[test]
    fn config_actions_factory_no_type_field() {
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            skip_user_config: true,
            ..Default::default()
        };
        let actions = AgentPlatform::FactoryDroid.config_actions(&params);
        assert_eq!(actions.len(), 1);
        match &actions[0].content {
            ConfigContent::JsonMerge { server_value, .. } => {
                assert!(
                    server_value.get("type").is_none(),
                    "Factory has no type field"
                );
                assert!(server_value.get("url").is_some());
            }
            _ => panic!("expected JsonMerge"),
        }
    }

    #[test]
    fn write_config_atomic_creates_parent_dirs() {
        let tmp = setup_real_tempdir();
        let deep = tmp.path().join("a").join("b").join("c").join("config.json");
        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: deep.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"hello": "world"})),
            permissions: 0o644,
            backup: false,
        };
        let outcome = write_config_atomic(&action, false).unwrap();
        assert_eq!(outcome, ActionOutcome::Created);
        assert!(deep.exists());
        let content: Value =
            serde_json::from_str(&std::fs::read_to_string(&deep).unwrap()).unwrap();
        assert_eq!(content["hello"], "world");
    }

    #[test]
    fn write_config_atomic_backs_up_existing() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"old": true}"#).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path,
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o644,
            backup: true,
        };
        let outcome = write_config_atomic(&action, false).unwrap();
        assert_eq!(outcome, ActionOutcome::Updated);

        // Check backup file was created
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .collect();
        assert_eq!(entries.len(), 1, "should have one backup file");
    }

    #[test]
    fn transform_config_atomic_rereads_before_secret_publication() {
        use std::cell::Cell;

        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, "owner=original\n").unwrap();
        let calls = Cell::new(0_u8);

        let outcome = transform_config_atomic(&path, 0o600, true, false, |existing| {
            let call = calls.get();
            calls.set(call + 1);
            if call == 0 {
                std::fs::write(&path, "owner=concurrent\n")?;
            }
            Ok(format!(
                "{}Authorization=Bearer transformed\n",
                existing.unwrap_or_default()
            ))
        })
        .expect("secret transform should re-read after acquiring its authority");

        assert_eq!(outcome, ActionOutcome::Updated);
        assert_eq!(calls.get(), 2, "secret transform must be rendered again");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "owner=concurrent\nAuthorization=Bearer transformed\n"
        );
        let backups = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".bak"))
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "owner=concurrent\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn transform_config_atomic_does_not_recreate_displaced_parent_for_secret_lock() {
        let tmp = setup_real_tempdir();
        let parent = tmp.path().join("live");
        let displaced = tmp.path().join("displaced");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("config.json");
        std::fs::write(&path, "owner=original\n").unwrap();

        transform_config_atomic(&path, 0o600, true, false, |existing| {
            std::fs::rename(&parent, &displaced)?;
            Ok(format!(
                "{}Authorization=Bearer protected-secret\n",
                existing.unwrap_or_default()
            ))
        })
        .expect_err("a displaced parent must not be recreated while acquiring secret authority");

        assert!(!parent.exists());
        assert_eq!(
            std::fs::read_to_string(displaced.join("config.json")).unwrap(),
            "owner=original\n"
        );
        assert_eq!(std::fs::read_dir(&displaced).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn transform_config_atomic_refuses_parent_replacement_before_secret_lock() {
        use std::cell::Cell;

        let tmp = setup_real_tempdir();
        let parent = tmp.path().join("live");
        let displaced = tmp.path().join("displaced");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("config.json");
        std::fs::write(&path, "owner=original\n").unwrap();
        let calls = Cell::new(0_u8);

        let error = transform_config_atomic(&path, 0o600, true, false, |existing| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                std::fs::rename(&parent, &displaced)?;
                std::fs::create_dir(&parent)?;
                std::fs::write(&path, "owner=replacement\n")?;
            }
            Ok(format!(
                "{}Authorization=Bearer protected-secret\n",
                existing.unwrap_or_default()
            ))
        })
        .expect_err("acquiring the secret lock must retain the original parent authority");

        assert_eq!(
            calls.get(),
            1,
            "must refuse before transforming a new parent"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "owner=replacement\n"
        );
        assert_eq!(
            std::fs::read_to_string(displaced.join("config.json")).unwrap(),
            "owner=original\n"
        );
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&displaced).unwrap().count(), 1);
        assert!(!error.to_string().contains("protected-secret"));
    }

    #[test]
    fn write_config_atomic_refuses_to_overwrite_non_utf8_config() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let original = [0xff, 0xfe, 0xfd];
        std::fs::write(&path, original).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o600,
            backup: true,
        };
        let error =
            write_config_atomic(&action, false).expect_err("invalid UTF-8 must fail closed");

        assert!(matches!(
            error,
            SetupError::Io(ref source) if source.kind() == std::io::ErrorKind::InvalidData
        ));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_config_atomic_refuses_oversized_existing_config() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(SETUP_CONFIG_FILE_MAX_BYTES + 1).unwrap();
        drop(file);

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o600,
            backup: true,
        };
        let error = write_config_atomic(&action, false)
            .expect_err("oversized setup config must fail before parsing or backup");

        assert!(error.to_string().contains("setup config limit"), "{error}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            SETUP_CONFIG_FILE_MAX_BYTES + 1
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn write_config_atomic_detaches_hard_linked_existing_config() {
        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.json");
        let linked = tmp.path().join("config.json");
        let original = "{\n  \"new\": true\n}\n";
        std::fs::write(&outside, original).unwrap();
        std::fs::hard_link(&outside, &linked).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: linked.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o600,
            backup: true,
        };
        let outcome = write_config_atomic(&action, false)
            .expect("hard-linked setup config must detach through atomic replacement");

        assert_eq!(outcome, ActionOutcome::Updated);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), original);
        assert!(
            !same_file::is_same_file(&outside, &linked).unwrap(),
            "the rewritten config must no longer share the peer file identity"
        );
    }

    #[cfg(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux"))))]
    #[test]
    fn write_setup_file_atomic_detects_same_content_leaf_replacement() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let displaced = tmp.path().join("concurrent-displaced.json");
        let original = b"{\n  \"owner\": \"concurrent\"\n}\n";
        std::fs::write(&path, original).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let expected = read_setup_file(&path, "config file").unwrap().unwrap();

        let error = write_setup_file_atomic_bound_with_hook(
            &path,
            b"{\n  \"Authorization\": \"Bearer attempted-secret\"\n}\n",
            0o600,
            "config file",
            Some(&expected),
            false,
            || {
                std::fs::rename(&path, &displaced)?;
                std::fs::write(&path, original)?;
                #[cfg(unix)]
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                Ok(())
            },
        )
        .expect_err("an inode replacement with identical bytes must fail the CAS");

        assert!(error.to_string().contains("changed identity"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&displaced).unwrap(), original);
        let retained_temp = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .expect("the no-deletion contract retains the unpublished tempfile");
        assert!(
            std::fs::read_to_string(retained_temp.path())
                .unwrap()
                .contains("attempted-secret")
        );
        #[cfg(unix)]
        assert_eq!(
            retained_temp.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(any(windows, all(unix, any(target_vendor = "apple", target_os = "linux"))))]
    #[test]
    fn write_setup_file_atomic_refuses_absent_to_present_race() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let concurrent = b"{\n  \"owner\": \"concurrent\"\n}\n";

        let error = write_setup_file_atomic_bound_with_hook(
            &path,
            b"{\n  \"Authorization\": \"Bearer attempted-secret\"\n}\n",
            0o600,
            "config file",
            None,
            false,
            || {
                std::fs::write(&path, concurrent)?;
                #[cfg(unix)]
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                Ok(())
            },
        )
        .expect_err("a concurrently created target must win over a stale absent snapshot");

        assert!(
            matches!(error, SetupError::Io(ref source) if source.kind() == std::io::ErrorKind::AlreadyExists),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), concurrent);
        let retained_temp = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .expect("the no-deletion contract retains the unpublished tempfile");
        assert!(
            std::fs::read_to_string(retained_temp.path())
                .unwrap()
                .contains("attempted-secret")
        );
        #[cfg(unix)]
        assert_eq!(
            retained_temp.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(all(unix, any(target_vendor = "apple", target_os = "linux")))]
    #[test]
    fn write_setup_file_atomic_keeps_parent_swap_inside_bound_authority() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let tmp = setup_real_tempdir();
        let live_parent = tmp.path().join("live");
        let displaced_parent = tmp.path().join("displaced");
        let attacker_parent = tmp.path().join("attacker");
        std::fs::create_dir(&live_parent).unwrap();
        std::fs::create_dir(&attacker_parent).unwrap();
        let path = live_parent.join("config.json");

        let error = write_setup_file_atomic_bound_with_hook(
            &path,
            b"{\n  \"Authorization\": \"Bearer bound-secret\"\n}\n",
            0o600,
            "config file",
            None,
            false,
            || {
                std::fs::rename(&live_parent, &displaced_parent)?;
                symlink(&attacker_parent, &live_parent)?;
                Ok(())
            },
        )
        .expect_err("a parent pathname swap must make the transaction report failure");

        assert!(!attacker_parent.join("config.json").exists(), "{error}");
        assert!(
            !path.exists(),
            "the swapped pathname must not receive the secret"
        );
        let bound_target = displaced_parent.join("config.json");
        assert!(
            std::fs::read_to_string(&bound_target)
                .unwrap()
                .contains("bound-secret")
        );
        assert_eq!(
            std::fs::metadata(bound_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_setup_file_atomic_blocks_parent_swap_while_authority_is_live() {
        let tmp = setup_real_tempdir();
        let live_parent = tmp.path().join("live");
        let displaced_parent = tmp.path().join("displaced");
        std::fs::create_dir(&live_parent).unwrap();
        let path = live_parent.join("config.json");

        let error = write_setup_file_atomic_bound_with_hook(
            &path,
            b"{\n  \"Authorization\": \"Bearer bound-secret\"\n}\n",
            0o600,
            "config file",
            None,
            false,
            || {
                let error = std::fs::rename(&live_parent, &displaced_parent)
                    .expect_err("the live directory authority must deny a parent rename");
                Err(error.into())
            },
        )
        .expect_err("a blocked parent swap must abort publication");

        assert!(matches!(error, SetupError::Io(_)), "{error}");
        assert!(live_parent.is_dir());
        assert!(!displaced_parent.exists());
        assert!(!path.exists(), "the blocked transaction must not publish");
        let retained_temp = std::fs::read_dir(&live_parent)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .expect("the no-deletion contract retains the unpublished tempfile");
        assert!(
            std::fs::read_to_string(retained_temp.path())
                .unwrap()
                .contains("bound-secret")
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_setup_file_atomic_rolls_back_leaf_swap_at_replace_seam() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let displaced = tmp.path().join("original-displaced.json");
        let original = b"{\n  \"owner\": \"expected\"\n}\n";
        let concurrent = b"{\n  \"owner\": \"concurrent\"\n}\n";
        std::fs::write(&path, original).unwrap();
        let expected = read_setup_file(&path, "config file").unwrap().unwrap();

        let error = write_setup_file_atomic_bound_with_windows_hooks(
            &path,
            b"{\n  \"Authorization\": \"Bearer attempted-secret\"\n}\n",
            0o600,
            "config file",
            Some(&expected),
            false,
            None,
            || Ok(()),
            || {
                std::fs::rename(&path, &displaced)?;
                std::fs::write(&path, concurrent)?;
                Ok(())
            },
            || {},
            &|_| Ok(()),
        )
        .expect_err("a leaf swap at the ReplaceFile seam must roll back");

        assert!(error.to_string().contains("at publication"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), concurrent);
        assert_eq!(std::fs::read(&displaced).unwrap(), original);
        let rejected = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".replaced"))
            .expect("rollback must retain the rejected replacement without deleting it");
        assert!(
            std::fs::read_to_string(rejected.path())
                .unwrap()
                .contains("attempted-secret")
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_setup_file_atomic_never_follows_leaf_symlink_at_replace_seam() {
        use std::cell::Cell;
        use std::os::windows::fs::symlink_file;

        let tmp = setup_real_tempdir();
        let outside_tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let displaced = tmp.path().join("original-displaced.json");
        let outside = outside_tmp.path().join("outside.json");
        let original = b"{\n  \"owner\": \"expected\"\n}\n";
        let outside_content = b"{\n  \"owner\": \"outside\"\n}\n";
        let attempted = b"{\n  \"Authorization\": \"Bearer attempted-secret\"\n}\n";
        std::fs::write(&path, original).unwrap();
        std::fs::write(&outside, outside_content).unwrap();
        let expected = read_setup_file(&path, "config file").unwrap().unwrap();
        let outside_received_secret = Cell::new(false);

        let result = write_setup_file_atomic_bound_with_windows_hooks(
            &path,
            attempted,
            0o600,
            "config file",
            Some(&expected),
            false,
            None,
            || Ok(()),
            || {
                std::fs::rename(&path, &displaced)?;
                symlink_file(&outside, &path)?;
                Ok(())
            },
            || {
                outside_received_secret
                    .set(std::fs::read(&outside).is_ok_and(|content| content == attempted));
            },
            &|_| Ok(()),
        );

        assert!(
            result.is_err(),
            "a symlink leaf swap at the ReplaceFile seam must fail closed"
        );
        assert!(
            !outside_received_secret.get(),
            "secret bytes transiently escaped the bound directory authority"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), outside_content);
        assert_eq!(std::fs::read(&displaced).unwrap(), original);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "rollback must restore the concurrent symlink itself"
        );
        let rejected = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".replaced") || name.ends_with(".tmp")
            })
            .expect("the rejected replacement must be retained without deleting it");
        assert_eq!(std::fs::read(rejected.path()).unwrap(), attempted);
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_flushes_both_verified_files() {
        let tmp = setup_real_tempdir();
        let target = tmp.path().join("config.json");
        let retained = tmp.path().join("retained.json");
        std::fs::write(&target, "published").unwrap();
        std::fs::write(&retained, "original").unwrap();
        let published = read_setup_file(&target, "target").unwrap().unwrap();
        let original = read_setup_file(&retained, "retained").unwrap().unwrap();
        let authority = open_setup_directory_authority(tmp.path()).unwrap();
        let calls = std::cell::Cell::new(0);
        finish_windows_setup_publication(
            &authority,
            OsStr::new("config.json"),
            &published,
            Some((OsStr::new("retained.json"), &original)),
            "published",
            |file| {
                file.sync_all()?;
                calls.set(calls.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(std::fs::read(&target).unwrap(), b"published");
        assert_eq!(std::fs::read(&retained).unwrap(), b"original");
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_flush_failure_preserves_both_files_and_state() {
        for state in ["published", "restored"] {
            for fail_at in [1, 2] {
                let tmp = setup_real_tempdir();
                let target = tmp.path().join("config.json");
                let retained = tmp.path().join("retained.json");
                std::fs::write(&target, "Bearer private-fixture").unwrap();
                std::fs::write(&retained, "original").unwrap();
                let published = read_setup_file(&target, "target").unwrap().unwrap();
                let original = read_setup_file(&retained, "retained").unwrap().unwrap();
                let authority = open_setup_directory_authority(tmp.path()).unwrap();
                let calls = std::cell::Cell::new(0);
                let error = finish_windows_setup_publication(
                    &authority,
                    OsStr::new("config.json"),
                    &published,
                    Some((OsStr::new("retained.json"), &original)),
                    state,
                    |file| {
                        calls.set(calls.get() + 1);
                        if calls.get() == fail_at {
                            Err(std::io::Error::other("injected flush failure"))
                        } else {
                            file.sync_all()
                        }
                    },
                )
                .unwrap_err();
                assert!(matches!(
                    &error,
                    SetupError::WindowsPublicationUnconfirmed {
                        state: actual,
                        retained: Some(path),
                        ..
                    } if *actual == state && *path == retained
                ));
                assert!(!error.to_string().contains("private-fixture"));
                assert_eq!(std::fs::read(&target).unwrap(), b"Bearer private-fixture");
                assert_eq!(std::fs::read(&retained).unwrap(), b"original");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_flush_refuses_replaced_inode_without_flushing() {
        let tmp = setup_real_tempdir();
        let target = tmp.path().join("config.json");
        let displaced = tmp.path().join("displaced.json");
        std::fs::write(&target, "same bytes").unwrap();
        let expected = read_setup_file(&target, "target").unwrap().unwrap();
        std::fs::rename(&target, &displaced).unwrap();
        std::fs::write(&target, "same bytes").unwrap();
        let authority = open_setup_directory_authority(tmp.path()).unwrap();
        let error = finish_windows_setup_publication(
            &authority,
            OsStr::new("config.json"),
            &expected,
            None,
            "published",
            |_| panic!("must reject substituted inode before flushing"),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SetupError::WindowsPublicationUnconfirmed { .. }
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"same bytes");
        assert_eq!(std::fs::read(&displaced).unwrap(), b"same bytes");
    }

    #[cfg(windows)]
    #[test]
    fn windows_replacefile_partial_move_restores_before_retry() {
        let tmp = setup_real_tempdir();
        let target = tmp.path().join("config.json");
        let replacement = tmp.path().join(".config.json.test.tmp");
        let original = b"{\n  \"owner\": \"expected\"\n}\n";
        let updated = b"{\n  \"owner\": \"updated\"\n}\n";
        std::fs::write(&target, original).unwrap();
        std::fs::write(&replacement, updated).unwrap();
        let authority = open_setup_directory_authority(tmp.path()).unwrap();
        let target_string = windows_setup_path_string(&target, "test target").unwrap();
        let replacement_string =
            windows_setup_path_string(&replacement, "test replacement").unwrap();
        let replace_attempts = std::cell::Cell::new(0_u8);
        let restore_attempts = std::cell::Cell::new(0_u8);

        let (retained_name, retained_path) = replace_windows_setup_file_retaining_displaced_with(
            &authority,
            "config.json",
            &target_string,
            &replacement_string,
            "replaced",
            |replaced, replacement, retained| {
                let attempt = replace_attempts.get();
                replace_attempts.set(attempt + 1);
                std::fs::rename(replaced, retained).unwrap();
                if attempt == 0 {
                    return Err(winsafe::co::ERROR::UNABLE_TO_MOVE_REPLACEMENT_2);
                }
                std::fs::rename(replacement, replaced).unwrap();
                Ok(())
            },
            |existing, new| {
                restore_attempts.set(restore_attempts.get() + 1);
                assert!(!Path::new(new).exists());
                std::fs::rename(existing, new).unwrap();
                Ok(())
            },
            &|_| Ok(()),
        )
        .expect("the documented partial-move state must be restored before retry");

        assert_eq!(replace_attempts.get(), 2);
        assert_eq!(restore_attempts.get(), 1);
        assert_eq!(std::fs::read(&target).unwrap(), updated);
        assert_eq!(std::fs::read(&retained_path).unwrap(), original);
        assert!(!replacement.exists());
        assert!(retained_name.starts_with(".config.json."));
        assert!(retained_name.ends_with(".replaced"));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn secret_config_git_guard_spans_the_credential_write() {
        let tmp = setup_real_tempdir();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        let repo_root = std::fs::canonicalize(tmp.path()).unwrap();
        let path = tmp.path().join("secret.json");

        with_secret_config_git_protection_bound(&path, None, |authority| {
            let contender_repo = repo_root.clone();
            let competing_add = std::thread::spawn(move || -> std::io::Result<bool> {
                match crate::RepoFlock::acquire_with_timeout(
                    &contender_repo,
                    std::time::Duration::from_millis(25),
                ) {
                    Ok(guard) => {
                        assert!(guard.is_real());
                        Ok(Command::new("git")
                            .arg("-C")
                            .arg(&contender_repo)
                            .args(["add", "-f", "--", "secret.json"])
                            .status()?
                            .success())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(false),
                    Err(error) => Err(error),
                }
            })
            .join()
            .expect("the competing Git writer must not panic")
            .expect("the competing Git writer must fail only on lock contention");
            assert!(
                !competing_add,
                "the repository flock must block a concurrent forced git-add at the credential write seam"
            );
            write_setup_file_atomic_with_authority(
                &path,
                b"{\n  \"Authorization\": \"Bearer test-secret\"\n}\n",
                0o600,
                "secret config",
                None,
                false,
                Some(authority),
            )
        })
        .unwrap();

        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("test-secret")
        );
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(&repo_root)
                .args(["ls-files", "--error-unmatch", "--", "secret.json"])
                .output()
                .unwrap()
                .status
                .success(),
            "the blocked concurrent add must not expose the credential in the index"
        );
        let reacquired = crate::RepoFlock::acquire_with_timeout(
            &repo_root,
            std::time::Duration::from_millis(250),
        )
        .expect("the credential transaction must release its repository flock");
        assert!(reacquired.is_real());
    }

    #[cfg(unix)]
    #[test]
    fn read_setup_file_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside_dir = tmp.path().join("outside");
        let linked_dir = tmp.path().join("linked");
        std::fs::create_dir(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("config.json"), "{}\n").unwrap();
        symlink(&outside_dir, &linked_dir).unwrap();

        let error = read_setup_file(&linked_dir.join("config.json"), "config status file")
            .expect_err("read authority must reject a symlinked parent");
        assert!(
            error
                .to_string()
                .contains("must not traverse symlinked directories"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_permission_normalization_native() {
        for mode in [Some(0o400), Some(0o600), Some(0o644), None] {
            assert_private_setup_mode(mode, "{}\n", write_native_permission_fixture);
        }
    }

    #[cfg(unix)]
    fn write_native_permission_fixture(path: &Path) -> bool {
        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path.to_path_buf(),
            description: "permission regression".into(),
            content: ConfigContent::JsonFull(json!({"token": "Bearer permission-fixture"})),
            permissions: 0o644, // Literal secrets override an otherwise public requested mode.
            backup: true,
        };
        write_config_atomic(&action, true).expect("native config publication")
            != ActionOutcome::Unchanged
    }

    #[cfg(unix)]
    fn assert_private_setup_mode(
        mode: Option<u32>,
        original: &str,
        mut write: impl FnMut(&Path) -> bool,
    ) {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let tmp = setup_real_tempdir();
        let is_toml = original.starts_with('#');
        let path = tmp.path().join(if is_toml {
            "config.toml"
        } else {
            "config.json"
        });
        if let Some(mode) = mode {
            std::fs::write(&path, original).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            if mode == 0o040 {
                // The privileged opt-in test prepares a foreign-owned file
                // readable through our group. Publication itself is unprivileged.
                let group = std::fs::metadata(&path).unwrap().gid();
                let status = std::process::Command::new("sudo")
                    .args(["-n", "chown", "--"])
                    .arg(format!("65534:{group}"))
                    .arg(&path)
                    .status()
                    .expect("sudo for the isolated group-readable fixture");
                assert!(status.success(), "fixture ownership must be established");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            }
        }
        let backups = || {
            std::fs::read_dir(tmp.path())
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.ends_with(".bak") || name.contains(".bak.mcp-agent-mail.")
                })
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        };
        assert!(write(&path));
        assert_eq!(mode_of(&path), 0o600);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("permission-fixture"));
        if is_toml {
            toml::from_str::<toml::Value>(&content).expect("published TOML");
        } else {
            serde_json::from_str::<Value>(&content).expect("published JSON");
        }
        let first_backups = backups();
        assert_eq!(first_backups.len(), usize::from(mode.is_some()));
        for backup in &first_backups {
            assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
            assert_eq!(mode_of(backup), 0o600);
        }
        assert!(!write(&path), "second write must be a no-op");
        assert_eq!(backups().len(), first_backups.len());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            write(&path),
            "unchanged content still needs permission repair"
        );
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        assert_eq!(backups().len(), first_backups.len() + 1);
        assert!(!write(&path));
        for backup in backups() {
            assert_eq!(mode_of(&backup), 0o600);
        }
    }

    #[cfg(unix)]
    fn write_installer_permission_fixture(path: &Path, writer: usize, mask: u32) -> bool {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let installer = include_str!("../../../install.sh");
        let (function, block) = match writer {
            0 => ("setup_single_standard_http_json_config() {", 0),
            1 => ("setup_single_opencode_json_config() {", 0),
            _ => ("setup_single_mcp_config() {", usize::from(path.exists())),
        };
        let body = installer.split_once(function).expect("installer writer").1;
        let script = body
            .split("<<'PY'\n")
            .nth(block + 1)
            .and_then(|block| block.split_once("\nPY\n"))
            .expect("verbatim Python writer")
            .0;
        // Only process umask is controlled; execute the real installer body
        // without replacing its IO, parsing, backup or publication routines.
        let mut command = Command::new("python3");
        command.arg("-");
        if writer == 0 {
            command.arg("omp");
        }
        command.arg(path);
        if writer < 2 {
            command.args(["http://127.0.0.1:8765/mcp/", "Bearer permission-fixture"]);
        } else {
            command.arg(r#"{"command":"am","env":{"HTTP_BEARER_TOKEN":"permission-fixture"}}"#);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("real installer Python");
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "import os; os.umask({mask})\n{script}").unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.starts_with("OK:") || stdout.starts_with("SKIP:"),
            "{stdout}"
        );
        stdout.starts_with("OK:")
    }

    #[cfg(unix)]
    #[test]
    fn config_permission_normalization_installer() {
        for writer in 0..3 {
            for mask in [0o022, 0o777] {
                for mode in [Some(0o400), Some(0o600), Some(0o644), None] {
                    assert_private_setup_mode(mode, "{}\n", |path| {
                        write_installer_permission_fixture(path, writer, mask)
                    });
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires sudo -n chown for a foreign-owned group-readable fixture"]
    fn config_permission_normalization_group_readable() {
        assert_private_setup_mode(Some(0o040), "{}\n", write_native_permission_fixture);
        for writer in 0..3 {
            assert_private_setup_mode(Some(0o040), "{}\n", |path| {
                write_installer_permission_fixture(path, writer, 0o022)
            });
        }
        assert_private_setup_mode(Some(0o040), "# original\n", |path| {
            write_toml_permission_fixture(path, 0o022)
        });
    }

    #[cfg(unix)]
    fn write_toml_permission_fixture(path: &Path, mask: u32) -> bool {
        use std::fmt::Write as _;
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let installer = include_str!("../../../install.sh");
        let mut script = String::from(
            "set -euo pipefail\nwarn() { printf '%s\\n' \"$*\" >&2; }\n\
             info() { :; }\nverbose() { :; }\n\
             desired_mcp_http_url() { printf '%s' 'http://127.0.0.1:8765/mcp/'; }\n\
             resolve_setup_http_bearer_token() { printf '%s' 'permission-fixture'; }\n",
        );
        for name in [
            "private_file_identity",
            "private_file_link_count",
            "private_file_security_identity",
            "ensure_private_file_target_path",
            "write_private_file_atomic",
            "backup_envfile_if_present",
            "ensure_real_directory_tree",
            "ensure_real_file_target_path",
            "setup_single_toml_config",
        ] {
            let marker = format!("{name}() {{");
            let body = installer
                .split_once(&marker)
                .expect("real shell helper")
                .1
                .split_once("\n}\n")
                .expect("shell helper boundary")
                .0;
            writeln!(script, "{marker}{body}\n}}").unwrap();
        }
        write!(
            script,
            "umask {mask:03o}\nif setup_single_toml_config codex \"$1\" am; then\n\
             printf 'OK:\\n'\nelse\nrc=$?\n[ \"$rc\" = 1 ] || exit \"$rc\"\n\
             printf 'SKIP:\\n'\nfi\n"
        )
        .unwrap();
        let mut child = Command::new("bash")
            .args(["-s", "--"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("real TOML shell writer");
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(script.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.starts_with("OK:") || stdout.starts_with("SKIP:"),
            "{stdout}"
        );
        stdout.starts_with("OK:")
    }

    #[cfg(unix)]
    #[test]
    fn config_permission_normalization_toml() {
        for mask in [0o022, 0o777] {
            for mode in [Some(0o400), Some(0o600), Some(0o644), None] {
                assert_private_setup_mode(mode, "# original\n", |path| {
                    write_toml_permission_fixture(path, mask)
                });
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_config_atomic_never_widens_existing_nonowner_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"old": true}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o644,
            backup: true,
        };
        assert_eq!(
            write_config_atomic(&action, false).unwrap(),
            ActionOutcome::Updated
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let backup = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".bak"))
            .expect("backup file");
        assert_eq!(
            backup.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_config_atomic_tightens_permissions_even_when_content_is_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");
        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path.clone(),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"secret": "value"})),
            permissions: 0o600,
            backup: true,
        };
        assert_eq!(
            write_config_atomic(&action, false).unwrap(),
            ActionOutcome::Created
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(
            write_config_atomic(&action, false).unwrap(),
            ActionOutcome::Updated,
            "permission repair is a material update even when bytes already match"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let backups = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".bak"))
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            backups[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_config_atomic_rejects_symlinked_target() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.json");
        let linked = tmp.path().join("config.json");
        std::fs::write(&outside, r#"{"outside": true}"#).unwrap();
        symlink(&outside, &linked).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: linked,
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o644,
            backup: true,
        };
        let err = write_config_atomic(&action, false).unwrap_err();

        assert!(err.to_string().contains("must not be a symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            r#"{"outside": true}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_config_atomic_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside_dir = tmp.path().join("outside");
        let linked_dir = tmp.path().join("linked");
        std::fs::create_dir(&outside_dir).unwrap();
        symlink(&outside_dir, &linked_dir).unwrap();

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: linked_dir.join("config.json"),
            description: "test".into(),
            content: ConfigContent::JsonFull(json!({"new": true})),
            permissions: 0o644,
            backup: false,
        };
        let err = write_config_atomic(&action, false).unwrap_err();

        assert!(
            err.to_string()
                .contains("must not traverse symlinked directories"),
            "{err}"
        );
        assert!(!outside_dir.join("config.json").exists());
    }

    #[test]
    fn write_config_atomic_unchanged_noop() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.json");

        // Write initial via merge
        let initial =
            merge_mcp_server(None, "mcpServers", "test", json!({"url": "http://a"})).unwrap();
        std::fs::write(&path, &initial).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let action = ConfigAction {
            platform: AgentPlatform::Cursor,
            file_path: path,
            description: "test".into(),
            content: ConfigContent::JsonMerge {
                servers_key: "mcpServers",
                server_name: "test",
                server_value: json!({"url": "http://a"}),
                reconcile_omp_user_runtime_lists: false,
            },
            permissions: 0o644,
            backup: false,
        };
        let outcome = write_config_atomic(&action, false).unwrap();
        assert_eq!(outcome, ActionOutcome::Unchanged);
    }

    #[test]
    fn merge_claude_hooks_empty() {
        let result = merge_claude_hooks(None, "my-project", "RedFox").unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert!(doc["hooks"]["SessionStart"].is_array());
        assert!(doc["hooks"]["PreToolUse"].is_array());
        assert!(doc["hooks"]["PostToolUse"].is_array());
        // Verify no secrets embedded
        assert!(!result.contains("TOKEN"), "hooks must not contain secrets");
    }

    #[test]
    fn merge_claude_hooks_preserves_existing() {
        let existing = r#"{"permissions": {"allow": ["Bash"]}, "hooks": {"SessionStart": [{"matcher": "custom", "hooks": [{"type": "command", "command": "echo hi"}]}]}}"#;
        let result = merge_claude_hooks(Some(existing), "proj", "Agent").unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        // User's custom hook preserved
        assert_eq!(doc["permissions"]["allow"][0], "Bash");
        let session_start = doc["hooks"]["SessionStart"].as_array().unwrap();
        assert!(
            session_start
                .iter()
                .any(|e| e.to_string().contains("custom"))
        );
        // Our hooks added
        assert!(
            session_start
                .iter()
                .any(|e| e.to_string().contains("am file_reservations"))
        );
    }

    #[test]
    fn merge_claude_hooks_idempotent() {
        let result1 = merge_claude_hooks(None, "proj", "Fox").unwrap();
        let result2 = merge_claude_hooks(Some(&result1), "proj", "Fox").unwrap();
        assert_eq!(result1, result2);
    }

    #[test]
    fn merge_claude_hooks_replaces_stale() {
        let result1 = merge_claude_hooks(None, "proj", "OldAgent").unwrap();
        let result2 = merge_claude_hooks(Some(&result1), "proj", "NewAgent").unwrap();
        let doc: Value = serde_json::from_str(&result2).unwrap();
        let post_hooks = doc["hooks"]["PostToolUse"].as_array().unwrap();
        let all_text = post_hooks
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(all_text.contains("NewAgent"));
        assert!(!all_text.contains("OldAgent"));
    }

    #[test]
    fn token_save_refuses_content_changed_since_resolution() {
        for explicit in [None, Some("operator-token")] {
            let tmp = setup_real_tempdir();
            let path = tmp.path().join("config.env");
            std::fs::write(&path, "HTTP_BEARER_TOKEN=old\nOTHER=old\n").unwrap();
            let resolved = resolve_token_for_save(explicit, &path).unwrap();
            let newer = "HTTP_BEARER_TOKEN=newer\nOTHER=newer\n";
            std::fs::write(&path, newer).unwrap();
            let error = save_token_to_env_file(&resolved).unwrap_err();
            assert!(error.to_string().contains("retry setup"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        }
    }

    #[test]
    fn token_save_refuses_absent_to_present_authority() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.env");
        let resolved = resolve_token_for_save(None, &path).unwrap();
        assert!(!path.exists(), "resolution must be read-only");
        let newer = "HTTP_BEARER_TOKEN=concurrent-writer\n";
        std::fs::write(&path, newer).unwrap();
        let error = save_token_to_env_file(&resolved).unwrap_err();
        assert!(error.to_string().contains("retry setup"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
    }

    #[test]
    fn token_save_refuses_replaced_identity_with_identical_bytes() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.env");
        let retained = tmp.path().join("previous.env");
        let original = "HTTP_BEARER_TOKEN=same-content\n";
        std::fs::write(&path, original).unwrap();
        let resolved = resolve_token_for_save(None, &path).unwrap();
        std::fs::rename(&path, &retained).unwrap();
        std::fs::write(&path, original).unwrap();
        let error = save_token_to_env_file(&resolved).unwrap_err();
        assert!(error.to_string().contains("retry setup"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&retained).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn token_save_refuses_replaced_parent_since_resolution() {
        let tmp = setup_real_tempdir();
        let parent = tmp.path().join("authority");
        let retained = tmp.path().join("retained-authority");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("config.env");
        let original = "HTTP_BEARER_TOKEN=original\n";
        std::fs::write(&path, original).unwrap();
        let resolved = resolve_token_for_save(None, &path).unwrap();
        std::fs::rename(&parent, &retained).unwrap();
        std::fs::create_dir(&parent).unwrap();
        let replacement = "HTTP_BEARER_TOKEN=replacement\n";
        std::fs::write(&path, replacement).unwrap();
        assert!(save_token_to_env_file(&resolved).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        assert_eq!(
            std::fs::read_to_string(retained.join("config.env")).unwrap(),
            original
        );
    }

    #[test]
    fn token_save_resolve_again_allows_idempotent_setup() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.env");
        for _ in 0..2 {
            let resolved = resolve_token_for_save(Some("operator-token"), &path).unwrap();
            save_token_to_env_file(&resolved).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "HTTP_BEARER_TOKEN=operator-token\n"
            );
        }
    }

    #[test]
    fn mailbox_save_keeps_other_settings_and_reads_back() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.env");
        std::fs::write(
            &path,
            "# mine\nexport STORAGE_ROOT=/old\nHTTP_BEARER_TOKEN=secret\n",
        )
        .unwrap();
        let database = "sqlite:////new home/storage.sqlite3";
        let saved = save_mailbox_to_env_file(&path, database, "/new/archive", |url, root| {
            assert_eq!((url, root), (None, Some("/old")));
            true
        })
        .unwrap();
        assert!(saved);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!(
                "# mine\nSTORAGE_ROOT=/new/archive\nHTTP_BEARER_TOKEN=secret\nDATABASE_URL='{database}'\n"
            )
        );
        let values = crate::config::parse_dotenv_contents(&text);
        assert_eq!(values["DATABASE_URL"], database);
        assert_eq!(values["STORAGE_ROOT"], "/new/archive");

        let refused = save_mailbox_to_env_file(&path, "sqlite:////x", "/x", |url, root| {
            assert_eq!((url, root), (Some(database), Some("/new/archive")));
            false
        })
        .unwrap();
        assert!(!refused);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn mailbox_save_refuses_a_file_changed_during_the_decision() {
        let tmp = setup_real_tempdir();
        let path = tmp.path().join("config.env");
        std::fs::write(&path, "HTTP_BEARER_TOKEN=old\n").unwrap();
        let newer = "DATABASE_URL=sqlite:////someone-elses.sqlite3\n";
        let error = save_mailbox_to_env_file(&path, "sqlite:////mine", "/mine", |_, _| {
            std::fs::write(&path, newer).unwrap();
            true
        })
        .unwrap_err();
        assert!(error.to_string().contains("changed since"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
    }

    #[test]
    fn save_token_to_env_file_creates() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join(".env");
        let resolved = resolve_token_for_save(Some("my-token-123"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert!(content.contains("HTTP_BEARER_TOKEN=my-token-123"));
    }

    #[test]
    fn save_token_to_env_file_updates() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join(".env");
        let mut f = std::fs::File::create(&env_path).unwrap();
        writeln!(f, "OTHER=value").unwrap();
        writeln!(f, "HTTP_BEARER_TOKEN=old-token").unwrap();
        writeln!(f, "MORE=stuff").unwrap();
        drop(f);

        let resolved = resolve_token_for_save(Some("new-token"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert!(content.contains("HTTP_BEARER_TOKEN=new-token"));
        assert!(!content.contains("old-token"));
        assert!(content.contains("OTHER=value"));
        assert!(content.contains("MORE=stuff"));
        assert!(content.ends_with('\n'), "file must end with newline");
    }

    #[cfg(unix)]
    #[test]
    fn save_token_to_env_file_repairs_exact_content_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("config.env");
        std::fs::write(&env_path, "HTTP_BEARER_TOKEN=exact-token\n").unwrap();
        std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let resolved = resolve_token_for_save(Some("exact-token"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();

        let mode = std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "idempotent setup must repair secret mode");
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "HTTP_BEARER_TOKEN=exact-token\n"
        );
    }

    #[test]
    fn save_token_to_env_file_refuses_tracked_idempotent_secret() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("config.env");
        let original = "HTTP_BEARER_TOKEN=already-tracked\n";
        std::fs::write(&env_path, original).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("--quiet")
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(["add", "--", "config.env"])
                .status()
                .unwrap()
                .success()
        );

        let resolved = resolve_token_for_save(Some("already-tracked"), &env_path).unwrap();
        let error = save_token_to_env_file(&resolved)
            .expect_err("idempotence must not bypass tracked-secret refusal");
        assert!(error.to_string().contains("Git-tracked config"), "{error}");
        assert_eq!(std::fs::read_to_string(env_path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn save_token_to_env_file_replaces_hard_link_without_mutating_peer() {
        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.env");
        let env_path = tmp.path().join(".env");
        std::fs::write(&outside, "HTTP_BEARER_TOKEN=outside\n").unwrap();
        std::fs::hard_link(&outside, &env_path).unwrap();

        let resolved = resolve_token_for_save(Some("new-token"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();

        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "HTTP_BEARER_TOKEN=outside\n"
        );
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "HTTP_BEARER_TOKEN=new-token\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_token_to_env_file_detaches_exact_content_hard_link() {
        use std::os::unix::fs::MetadataExt;

        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.env");
        let env_path = tmp.path().join("config.env");
        let original = "HTTP_BEARER_TOKEN=exact-token\n";
        std::fs::write(&outside, original).unwrap();
        std::fs::hard_link(&outside, &env_path).unwrap();
        assert_eq!(
            std::fs::metadata(&outside).unwrap().ino(),
            std::fs::metadata(&env_path).unwrap().ino(),
            "fixture must begin as one inode"
        );

        let resolved = resolve_token_for_save(Some("exact-token"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), original);
        assert_ne!(
            std::fs::metadata(&outside).unwrap().ino(),
            std::fs::metadata(&env_path).unwrap().ino(),
            "idempotent setup must detach the credential path from its peer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_token_to_env_file_rejects_symlinked_target() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside.env");
        let linked = tmp.path().join(".env");
        std::fs::write(&outside, "HTTP_BEARER_TOKEN=outside\n").unwrap();
        symlink(&outside, &linked).unwrap();

        let err = resolve_token_for_save(Some("new-token"), &linked)
            .err()
            .expect("symlinked credential must be refused during resolution");

        assert!(err.to_string().contains("must not be a symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "HTTP_BEARER_TOKEN=outside\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_token_to_env_file_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside_dir = tmp.path().join("outside");
        let linked_dir = tmp.path().join("linked");
        std::fs::create_dir(&outside_dir).unwrap();
        symlink(&outside_dir, &linked_dir).unwrap();

        let err = resolve_token_for_save(Some("new-token"), &linked_dir.join(".env"))
            .err()
            .expect("symlinked parent must be refused during resolution");

        assert!(
            err.to_string()
                .contains("must not traverse symlinked directories"),
            "{err}"
        );
        assert!(!outside_dir.join(".env").exists());
    }

    #[test]
    fn gitignore_append_idempotent() {
        let tmp = setup_real_tempdir();
        let gi = tmp.path().join(".gitignore");
        std::fs::write(&gi, ".env\n").unwrap();

        let changed = ensure_gitignore_entries(&gi, &[".claude/settings.local.json"]).unwrap();
        assert!(changed);

        let changed2 = ensure_gitignore_entries(&gi, &[".claude/settings.local.json"]).unwrap();
        assert!(!changed2, "second call should be a no-op");

        let content = std::fs::read_to_string(&gi).unwrap();
        assert_eq!(
            content.matches(".claude/settings.local.json").count(),
            1,
            "entry should appear exactly once"
        );
        for artifact_entry in GITIGNORE_ATOMIC_ARTIFACT_ENTRIES {
            assert_eq!(
                content
                    .lines()
                    .filter(|line| *line == artifact_entry)
                    .count(),
                1,
                "the gitignore writer must protect its own {artifact_entry} artifacts exactly once"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_gitignore_entries_rejects_symlinked_target() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside = tmp.path().join("outside-gitignore");
        let linked = tmp.path().join(".gitignore");
        std::fs::write(&outside, ".env\n").unwrap();
        symlink(&outside, &linked).unwrap();

        let err = ensure_gitignore_entries(&linked, &[".claude/settings.local.json"]).unwrap_err();

        assert!(err.to_string().contains("must not be a symlink"), "{err}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), ".env\n");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_gitignore_entries_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = setup_real_tempdir();
        let outside_dir = tmp.path().join("outside");
        let linked_dir = tmp.path().join("linked");
        std::fs::create_dir(&outside_dir).unwrap();
        symlink(&outside_dir, &linked_dir).unwrap();

        let err = ensure_gitignore_entries(
            &linked_dir.join(".gitignore"),
            &[".claude/settings.local.json"],
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("must not traverse symlinked directories"),
            "{err}"
        );
        assert!(!outside_dir.join(".gitignore").exists());
    }

    #[test]
    fn parse_agent_list_works() {
        let list = parse_agent_list("claude, cursor, gemini").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0], AgentPlatform::Claude);
        assert_eq!(list[1], AgentPlatform::Cursor);
        assert_eq!(list[2], AgentPlatform::Gemini);
    }

    #[test]
    fn parse_agent_list_rejects_unknown() {
        let err = parse_agent_list("claude, unknown-thing").unwrap_err();
        assert!(err.to_string().contains("unknown-thing"));
    }

    #[test]
    fn parse_agent_list_deduplicates() {
        let list = parse_agent_list("claude,claude,cursor").unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn agent_platform_all_has_eleven() {
        // 9 original platforms + Antigravity (agy) + Oh My Pi (OMP).
        assert_eq!(AgentPlatform::ALL.len(), 11);
        assert!(AgentPlatform::ALL.contains(&AgentPlatform::Antigravity));
        assert!(AgentPlatform::ALL.contains(&AgentPlatform::Omp));
    }

    #[test]
    fn check_config_file_detects_server() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = merge_mcp_server(
            None,
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://127.0.0.1:8765/mcp/"}),
        )
        .unwrap();
        std::fs::write(&path, &content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(url_matches);

        let (_, wrong_url) = check_config_file(&path, "http://127.0.0.1:9999/mcp/");
        assert!(!wrong_url);
    }

    #[test]
    fn check_config_file_detects_underscore_server_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = r#"{
  "mcpServers": {
    "mcp_agent_mail": {
      "url": "http://127.0.0.1:8765/mcp/"
    }
  }
}
"#;
        std::fs::write(&path, content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(url_matches);
    }

    #[test]
    fn check_config_file_detects_mcp_servers_container() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = r#"{
  "mcp_servers": {
    "mcp-agent-mail": {
      "url": "http://127.0.0.1:8765/mcp/"
    }
  }
}
"#;
        std::fs::write(&path, content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(url_matches);
    }

    #[test]
    fn check_config_file_detects_toml_http_url() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"[mcp_servers.mcp_agent_mail]
url = "http://127.0.0.1:8765/api/"
http_headers = { Authorization = "Bearer tok" }
"#,
        )
        .unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/api/");
        assert!(has_server);
        assert!(url_matches);
    }

    // ── br-3h13: Additional setup.rs test coverage ──────────────────

    #[test]
    fn agent_platform_from_slug_all_aliases() {
        // Primary slugs
        assert_eq!(
            AgentPlatform::from_slug("claude"),
            Some(AgentPlatform::Claude)
        );
        assert_eq!(
            AgentPlatform::from_slug("codex"),
            Some(AgentPlatform::Codex)
        );
        assert_eq!(
            AgentPlatform::from_slug("cursor"),
            Some(AgentPlatform::Cursor)
        );
        assert_eq!(
            AgentPlatform::from_slug("gemini"),
            Some(AgentPlatform::Gemini)
        );
        assert_eq!(AgentPlatform::from_slug("omp"), Some(AgentPlatform::Omp));
        assert_eq!(
            AgentPlatform::from_slug("opencode"),
            Some(AgentPlatform::OpenCode)
        );
        assert_eq!(
            AgentPlatform::from_slug("factory"),
            Some(AgentPlatform::FactoryDroid)
        );
        assert_eq!(
            AgentPlatform::from_slug("cline"),
            Some(AgentPlatform::Cline)
        );
        assert_eq!(
            AgentPlatform::from_slug("windsurf"),
            Some(AgentPlatform::Windsurf)
        );
        assert_eq!(
            AgentPlatform::from_slug("github-copilot"),
            Some(AgentPlatform::GithubCopilot)
        );
        // Alias slugs
        assert_eq!(
            AgentPlatform::from_slug("claude-code"),
            Some(AgentPlatform::Claude)
        );
        assert_eq!(
            AgentPlatform::from_slug("codex-cli"),
            Some(AgentPlatform::Codex)
        );
        assert_eq!(
            AgentPlatform::from_slug("gemini-cli"),
            Some(AgentPlatform::Gemini)
        );
        assert_eq!(
            AgentPlatform::from_slug("oh-my-pi"),
            Some(AgentPlatform::Omp)
        );
        // Antigravity (agy) — primary slug + the agy / antigravity-cli aliases
        // (matches the franken-agent-detection connector slug + aliases).
        assert_eq!(
            AgentPlatform::from_slug("antigravity"),
            Some(AgentPlatform::Antigravity)
        );
        assert_eq!(
            AgentPlatform::from_slug("agy"),
            Some(AgentPlatform::Antigravity)
        );
        assert_eq!(
            AgentPlatform::from_slug("antigravity-cli"),
            Some(AgentPlatform::Antigravity)
        );
        assert_eq!(
            AgentPlatform::from_slug("open-code"),
            Some(AgentPlatform::OpenCode)
        );
        assert_eq!(
            AgentPlatform::from_slug("factory-droid"),
            Some(AgentPlatform::FactoryDroid)
        );
        assert_eq!(
            AgentPlatform::from_slug("copilot"),
            Some(AgentPlatform::GithubCopilot)
        );
        // Unknown
        assert_eq!(AgentPlatform::from_slug("vscode"), None);
        assert_eq!(AgentPlatform::from_slug(""), None);
    }

    #[test]
    fn agent_platform_slug_roundtrip() {
        for &p in AgentPlatform::ALL {
            let slug = p.slug();
            assert_eq!(
                AgentPlatform::from_slug(slug),
                Some(p),
                "from_slug(slug()) should roundtrip for {slug}"
            );
        }
    }

    #[test]
    fn agent_platform_display_name_all() {
        let names: Vec<&str> = AgentPlatform::ALL
            .iter()
            .map(|p| p.display_name())
            .collect();
        assert!(names.contains(&"Claude Code"));
        assert!(names.contains(&"Codex CLI"));
        assert!(names.contains(&"Cursor"));
        assert!(names.contains(&"Gemini CLI"));
        assert!(names.contains(&"Oh My Pi (OMP)"));
        assert!(names.contains(&"Antigravity (agy)"));
        assert!(names.contains(&"OpenCode"));
        assert!(names.contains(&"Factory Droid"));
        assert!(names.contains(&"Cline"));
        assert!(names.contains(&"Windsurf"));
        assert!(names.contains(&"GitHub Copilot"));
    }

    #[test]
    fn agent_platform_display_trait_matches_display_name() {
        for &p in AgentPlatform::ALL {
            assert_eq!(format!("{p}"), p.display_name());
        }
    }

    #[test]
    fn setup_params_server_url_format() {
        let params = SetupParams {
            host: "10.0.0.1".into(),
            port: 9000,
            path: "/api/".into(),
            ..Default::default()
        };
        assert_eq!(params.server_url(), "http://10.0.0.1:9000/api/");
    }

    #[test]
    fn setup_params_server_url_normalizes_unspecified_hosts() {
        let params = SetupParams {
            host: "0.0.0.0".into(),
            port: 8765,
            path: "/mcp/".into(),
            ..Default::default()
        };
        assert_eq!(params.server_url(), "http://127.0.0.1:8765/mcp/");

        let params = SetupParams {
            host: "::".into(),
            port: 8765,
            path: "/mcp/".into(),
            ..Default::default()
        };
        assert_eq!(params.server_url(), "http://[::1]:8765/mcp/");

        let params = SetupParams {
            host: "[::]".into(),
            port: 8765,
            path: "/mcp/".into(),
            ..Default::default()
        };
        assert_eq!(params.server_url(), "http://[::1]:8765/mcp/");
    }

    #[test]
    fn setup_params_server_url_brackets_explicit_ipv6_hosts() {
        let params = SetupParams {
            host: "2001:db8::42".into(),
            port: 8765,
            path: "/mcp/".into(),
            ..Default::default()
        };
        assert_eq!(params.server_url(), "http://[2001:db8::42]:8765/mcp/");
    }

    #[test]
    fn setup_params_default_values() {
        let params = SetupParams::default();
        assert_eq!(params.host, "127.0.0.1");
        assert_eq!(params.port, 8765);
        assert_eq!(params.path, "/mcp/");
        assert_eq!(params.token, "");
        assert_eq!(params.project_dir, PathBuf::from("."));
        assert!(params.home_dir_override.is_none());
        assert!(params.omp_user_config_path_override.is_none());
        assert!(!params.dry_run);
        assert!(!params.skip_user_config);
        assert!(!params.skip_hooks);
    }

    #[test]
    fn action_outcome_display_all_variants() {
        assert_eq!(ActionOutcome::Created.to_string(), "created");
        assert_eq!(ActionOutcome::Updated.to_string(), "updated");
        assert_eq!(ActionOutcome::Unchanged.to_string(), "unchanged");
        assert_eq!(ActionOutcome::Skipped.to_string(), "skipped (dry-run)");
        assert_eq!(
            ActionOutcome::BackedUp("/tmp/bak".into()).to_string(),
            "backed up to /tmp/bak"
        );
        assert_eq!(
            ActionOutcome::Failed("disk full".into()).to_string(),
            "FAILED: disk full"
        );
    }

    #[test]
    fn parse_agent_list_empty_string_returns_empty() {
        let list = parse_agent_list("").unwrap();
        assert_eq!(list, [] as [AgentPlatform; 0]);
    }

    #[test]
    fn parse_agent_list_alias_slugs() {
        let list = parse_agent_list("claude-code, codex-cli, copilot, oh-my-pi").unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[0], AgentPlatform::Claude);
        assert_eq!(list[1], AgentPlatform::Codex);
        assert_eq!(list[2], AgentPlatform::GithubCopilot);
        assert_eq!(list[3], AgentPlatform::Omp);
    }

    #[test]
    fn parse_agent_list_case_insensitive() {
        let list = parse_agent_list("Claude, CURSOR, Gemini-CLI").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0], AgentPlatform::Claude);
        assert_eq!(list[1], AgentPlatform::Cursor);
        assert_eq!(list[2], AgentPlatform::Gemini);
    }

    #[test]
    fn parse_agent_list_trailing_commas() {
        let list = parse_agent_list(",claude,,cursor,").unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn merge_mcp_server_invalid_json_returns_error() {
        let result = merge_mcp_server(
            Some("not valid json"),
            "mcpServers",
            "test",
            json!({"url": "http://a"}),
        );
        assert!(result.is_err());
    }

    #[test]
    fn merge_mcp_server_array_top_level_returns_error() {
        let result = merge_mcp_server(
            Some("[1, 2, 3]"),
            "mcpServers",
            "test",
            json!({"url": "http://a"}),
        );
        assert!(matches!(result.unwrap_err(), SetupError::NotJsonObject));
    }

    #[test]
    fn merge_mcp_server_whitespace_only_treated_as_empty() {
        let result = merge_mcp_server(
            Some("   "),
            "mcpServers",
            "test",
            json!({"url": "http://a"}),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(doc["mcpServers"]["test"]["url"], "http://a");
    }

    #[test]
    fn save_token_to_env_file_appends_when_no_existing_token() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join(".env");
        std::fs::write(&env_path, "OTHER=value\n").unwrap();
        let resolved = resolve_token_for_save(Some("new-token"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert!(content.contains("OTHER=value"));
        assert!(content.contains("HTTP_BEARER_TOKEN=new-token"));
        assert!(content.ends_with('\n'));
    }

    #[test]
    fn save_token_to_env_file_creates_parent_dirs() {
        let tmp = setup_real_tempdir();
        let env_path = tmp.path().join("deep").join("nested").join(".env");
        let resolved = resolve_token_for_save(Some("tok"), &env_path).unwrap();
        save_token_to_env_file(&resolved).unwrap();
        assert!(env_path.exists());
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(content, "HTTP_BEARER_TOKEN=tok\n");
    }

    #[test]
    fn ensure_gitignore_entries_creates_new_file() {
        let tmp = setup_real_tempdir();
        let gi = tmp.path().join(".gitignore");
        let changed = ensure_gitignore_entries(&gi, &[".env", "*.log"]).unwrap();
        assert!(changed);
        let content = std::fs::read_to_string(&gi).unwrap();
        assert!(content.contains(".env"));
        assert!(content.contains("*.log"));
    }

    #[test]
    fn ensure_gitignore_entries_no_trailing_newline_handled() {
        let tmp = setup_real_tempdir();
        let gi = tmp.path().join(".gitignore");
        std::fs::write(&gi, "existing").unwrap(); // no trailing newline
        let changed = ensure_gitignore_entries(&gi, &[".env"]).unwrap();
        assert!(changed);
        let content = std::fs::read_to_string(&gi).unwrap();
        // Should have newline between existing and new entry
        assert!(content.contains("existing\n.env\n"));
    }

    #[test]
    fn claude_config_actions_full_set() {
        let _profile = EnvVarGuard::unset("CLAUDE_CONFIG_DIR");
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            project_slug: "my-proj".into(),
            agent_name: "RedFox".into(),
            skip_user_config: false,
            skip_hooks: false,
            ..Default::default()
        };
        let actions = AgentPlatform::Claude.config_actions(&params);
        // project-local, user-level, hooks = 3 actions
        assert_eq!(actions.len(), 3);
        // GH#168: project-local MCP config is the local scope inside ~/.claude.json.
        assert!(actions[0].file_path.ends_with(".claude.json"));
        assert!(matches!(
            actions[0].content,
            ConfigContent::ClaudeLocalScopeMcp { .. }
        ));
        // User-level MCP config is the top-level mcpServers inside ~/.claude.json.
        assert!(actions[1].file_path.ends_with(".claude.json"));
        assert!(matches!(
            actions[1].content,
            ConfigContent::JsonMerge {
                servers_key: "mcpServers",
                ..
            }
        ));
        // Hooks still live in the project-local settings.json.
        assert!(actions[2].file_path.ends_with(".claude/settings.json"));
        assert!(matches!(
            actions[2].content,
            ConfigContent::HooksMerge { .. }
        ));
    }

    #[test]
    fn claude_config_actions_skip_user_and_hooks() {
        let _profile = EnvVarGuard::unset("CLAUDE_CONFIG_DIR");
        let params = SetupParams {
            token: "tok".into(),
            project_dir: PathBuf::from("/tmp/p"),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        };
        let actions = AgentPlatform::Claude.config_actions(&params);
        assert_eq!(actions.len(), 1, "only project-local action");
    }

    #[test]
    fn claude_setup_writes_and_checks_the_active_profile() {
        for skip_user_config in [false, true] {
            let tmp = setup_real_tempdir();
            let home = tmp.path().join("home");
            let profile = tmp.path().join("profile");
            let project = tmp.path().join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project).unwrap();
            let _profile = EnvVarGuard::set("CLAUDE_CONFIG_DIR", profile.as_os_str());
            let params = SetupParams {
                token: "profile-test-token".into(), // ubs:ignore -- synthetic test credential.
                project_dir: project.clone(),
                home_dir_override: Some(home.clone()),
                agents: Some(vec![AgentPlatform::Claude]),
                skip_user_config,
                skip_hooks: false,
                project_slug: "profile-test".into(),
                agent_name: "RedFox".into(),
                ..Default::default()
            };
            let results = run_setup(&params);
            assert!(
                results
                    .iter()
                    .flat_map(|r| &r.actions)
                    .all(|action| !matches!(action.outcome, ActionOutcome::Failed(_))),
                "{results:?}"
            );
            let config_path = profile.join(".claude.json");
            let config: Value =
                serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
            let project_key = project.to_string_lossy();
            assert_eq!(
                config["projects"][project_key.as_ref()]["mcpServers"]["mcp-agent-mail"]["url"],
                params.server_url()
            );
            assert_eq!(config.get("mcpServers").is_some(), !skip_user_config);
            assert!(!home.join(".claude.json").exists());
            assert!(project.join(".claude/settings.json").is_file());
            let status = check_status(&params);
            assert!(!status[0].config_files.is_empty());
            for file in &status[0].config_files {
                assert_eq!(file.path, config_path.display().to_string());
                assert_eq!(file.primary_drift_reason, ConfigDriftReason::Ok);
            }
            // A healthy global entry must not hide drift in this project's scope.
            let mut changed = config;
            changed["projects"][project_key.as_ref()]["mcpServers"]["mcp-agent-mail"]["url"] =
                json!("http://stale.invalid/mcp/");
            std::fs::write(&config_path, changed.to_string()).unwrap();
            assert_eq!(
                check_status(&params)[0].config_files[0].primary_drift_reason,
                ConfigDriftReason::StaleHttpPath
            );
        }
    }

    #[test]
    fn claude_relative_profile_uses_launch_directory_not_target_project() {
        let tmp = setup_real_tempdir();
        let params = SetupParams {
            project_dir: tmp.path().join("different-target"),
            home_dir_override: Some(tmp.path().join("home")),
            ..Default::default()
        };
        let _profile = EnvVarGuard::set("CLAUDE_CONFIG_DIR", "relative-profile");
        let actions = AgentPlatform::Claude.config_actions(&params);
        let expected = std::env::current_dir()
            .unwrap()
            .join("relative-profile/.claude.json");
        assert_eq!(actions[0].file_path, expected);
        assert_eq!(actions[1].file_path, expected);
        assert_ne!(
            expected,
            params.project_dir.join("relative-profile/.claude.json")
        );
    }

    #[test]
    fn claude_blank_profile_preserves_default_home() {
        let tmp = setup_real_tempdir();
        let params = SetupParams {
            home_dir_override: Some(tmp.path().join("home")),
            ..Default::default()
        };
        let _profile = EnvVarGuard::set("CLAUDE_CONFIG_DIR", "  ");
        let actions = AgentPlatform::Claude.config_actions(&params);
        assert_eq!(actions[0].file_path, tmp.path().join("home/.claude.json"));
    }

    #[test]
    fn claude_setup_rejects_invalid_profile_without_fallback_or_false_green() {
        let tmp = setup_real_tempdir();
        let params = SetupParams {
            project_dir: tmp.path().join("project"),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Claude]),
            token: "must-not-be-written".into(), // ubs:ignore -- synthetic test credential.
            ..Default::default()
        };
        let _profile = EnvVarGuard::set("CLAUDE_CONFIG_DIR", "../other-profile");
        assert!(AgentPlatform::Claude.config_actions(&params).is_empty());
        let results = run_setup(&params);
        assert!(matches!(
            results[0].actions[0].outcome,
            ActionOutcome::Failed(_)
        ));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
        let status = check_status(&params);
        assert_eq!(status[0].config_files.len(), 1);
        assert_eq!(
            status[0].config_files[0].primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert_eq!(status[0].config_files[0].status_observations.len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn claude_non_utf8_profile_is_rejected_without_writes() {
        use std::os::unix::ffi::OsStringExt;

        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Claude);
        let _profile = EnvVarGuard::set_os(
            "CLAUDE_CONFIG_DIR",
            OsString::from_vec(vec![b'/', b'p', 0xff]),
        );
        assert!(AgentPlatform::Claude.config_actions(&params).is_empty());
        assert!(matches!(
            run_setup(&params)[0].actions[0].outcome,
            ActionOutcome::Failed(_)
        ));
        let status = check_status(&params);
        assert_eq!(
            status[0].config_files[0].primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(serde_json::to_string(&status).is_ok());
    }

    #[test]
    fn claude_profile_in_project_refuses_tracked_secret_write() {
        let tmp = setup_real_tempdir();
        let profile = tmp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let path = profile.join(".claude.json");
        let original = "{}\n";
        std::fs::write(&path, original).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(["add", "--", "profile/.claude.json"])
                .status()
                .unwrap()
                .success()
        );
        let _profile = EnvVarGuard::set("CLAUDE_CONFIG_DIR", profile.as_os_str());
        let params = SetupParams {
            project_dir: tmp.path().to_path_buf(),
            home_dir_override: Some(tmp.path().join("home")),
            agents: Some(vec![AgentPlatform::Claude]),
            token: "must-not-enter-index".into(), // ubs:ignore -- synthetic test credential.
            skip_hooks: true,
            ..Default::default()
        };
        let result = run_setup(&params);
        assert!(
            result[0]
                .actions
                .iter()
                .all(|action| matches!(action.outcome, ActionOutcome::Failed(_)))
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        assert_eq!(std::fs::read_dir(profile).unwrap().count(), 1);
    }

    #[test]
    fn run_setup_dry_run_produces_skipped_outcomes() {
        let tmp = tempfile::tempdir().unwrap();
        let params = SetupParams {
            token: "tok".into(),
            project_dir: tmp.path().to_path_buf(),
            agents: Some(vec![AgentPlatform::Cline]),
            dry_run: true,
            ..Default::default()
        };
        let results = run_setup(&params);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].platform, "Cline");
        for action in &results[0].actions {
            assert_eq!(action.outcome, ActionOutcome::Skipped);
        }
    }

    #[test]
    fn run_setup_creates_gitignore_entries() {
        let tmp = setup_real_tempdir();
        let home = tmp.path().join("home");
        // Cline writes a token-bearing project-local file (cline.mcp.json) that
        // must be gitignored; pair it with Claude to exercise both.
        let params = SetupParams {
            token: "tok".into(),
            project_dir: tmp.path().to_path_buf(),
            // home_dir_override keeps the Claude write (GH#168: ~/.claude.json)
            // off the real home during tests.
            home_dir_override: Some(home.clone()),
            agents: Some(vec![AgentPlatform::Claude, AgentPlatform::Cline]),
            skip_user_config: true,
            skip_hooks: true,
            project_slug: "test".into(),
            agent_name: "RedFox".into(),
            ..Default::default()
        };
        let _ = run_setup(&params);
        let gi = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap_or_default();
        assert!(gi.contains(".env"));
        // Cline's project-local token file is still gitignored.
        assert!(gi.contains("cline.mcp.json"));
        // GH#168: Claude's secret-bearing MCP config lands in ~/.claude.json
        // (under the tmp home), NOT the project dir, and carries the token.
        let claude_json = std::fs::read_to_string(home.join(".claude.json")).unwrap();
        assert!(claude_json.contains("\"tok\"") || claude_json.contains("Bearer tok"));
        assert!(claude_json.contains("mcp-agent-mail"));
        // And nothing token-bearing was written into the project's .claude dir.
        assert!(
            !tmp.path()
                .join(".claude")
                .join("settings.local.json")
                .exists()
        );
    }

    #[test]
    fn hook_is_ours_detects_all_markers() {
        assert!(hook_is_ours(&json!({"command": "mcp-agent-mail serve"})));
        assert!(hook_is_ours(
            &json!({"command": "am file_reservations active proj"})
        ));
        assert!(hook_is_ours(
            &json!({"command": "am acks pending proj agent"})
        ));
        assert!(hook_is_ours(
            &json!({"command": "am mail inbox --project proj"})
        ));
        assert!(!hook_is_ours(&json!({"command": "echo hello"})));
        assert!(!hook_is_ours(&json!({"command": "cargo build"})));
    }

    #[test]
    fn check_config_file_httpurl_key() {
        // Gemini uses httpUrl instead of url
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = merge_mcp_server(
            None,
            "mcpServers",
            "mcp-agent-mail",
            json!({"httpUrl": "http://127.0.0.1:8765/mcp/"}),
        )
        .unwrap();
        std::fs::write(&path, &content).unwrap();
        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(url_matches);
    }

    #[test]
    fn check_config_file_distinguishes_api_and_mcp_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = merge_mcp_server(
            None,
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://127.0.0.1:8765/api/"}),
        )
        .unwrap();
        std::fs::write(&path, &content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(!url_matches);
    }

    #[test]
    fn check_config_file_treats_localhost_as_loopback_equivalent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = merge_mcp_server(
            None,
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://localhost:8765/mcp/"}),
        )
        .unwrap();
        std::fs::write(&path, &content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(url_matches);

        assert!(urls_match_for_status(
            "http://localhost:8765/mcp/",
            "http://[::1]:8765/mcp/"
        ));
    }

    #[test]
    fn check_config_file_keeps_ipv4_and_ipv6_loopback_literals_distinct() {
        assert!(!urls_match_for_status(
            "http://[::1]:8765/mcp/",
            "http://127.0.0.1:8765/mcp/"
        ));
        assert!(!urls_match_for_status(
            "http://127.0.0.1:8765/mcp/",
            "http://[::1]:8765/mcp/"
        ));
    }

    #[test]
    fn check_config_file_custom_path_stays_strict() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.json");
        let content = merge_mcp_server(
            None,
            "mcpServers",
            "mcp-agent-mail",
            json!({"url": "http://127.0.0.1:8765/custom/"}),
        )
        .unwrap();
        std::fs::write(&path, &content).unwrap();

        let (has_server, url_matches) = check_config_file(&path, "http://127.0.0.1:8765/mcp/");
        assert!(has_server);
        assert!(!url_matches);
    }

    #[test]
    fn check_config_file_nonexistent_returns_false() {
        let (has, matches) = check_config_file(Path::new("/nonexistent/config.json"), "http://a");
        assert!(!has);
        assert!(!matches);
    }

    #[test]
    fn check_config_file_invalid_json_returns_false() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bad.json");
        std::fs::write(&path, "not json").unwrap();
        let (has, matches) = check_config_file(&path, "http://a");
        assert!(!has);
        assert!(!matches);
    }

    #[test]
    fn check_status_reports_ok_for_all_supported_platforms_in_temp_config_homes() {
        let tmp = setup_real_tempdir();
        let project_dir = tmp.path().join("project");
        let home_dir = tmp.path().join("home");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let params = SetupParams {
            token: "tok".into(),
            project_dir,
            home_dir_override: Some(home_dir.clone()),
            skip_hooks: true,
            ..Default::default()
        };

        for platform in AgentPlatform::ALL {
            for action in platform.config_actions(&params) {
                if matches!(action.content, ConfigContent::HooksMerge { .. }) {
                    continue;
                }
                write_config_atomic(&action, false).unwrap();
            }
        }

        let statuses = check_status(&params);
        assert_eq!(statuses.len(), AgentPlatform::ALL.len());
        for status in statuses {
            assert!(
                !status.config_files.is_empty(),
                "{} should have config files",
                status.slug
            );
            for file in &status.config_files {
                assert!(file.exists, "{status:?}");
                assert!(file.has_server_entry, "{file:?}");
                assert!(file.url_matches, "{file:?}");
                assert_eq!(file.primary_drift_reason, ConfigDriftReason::Ok);
                assert_eq!(file.risk, ConfigDriftRisk::None);
                assert_eq!(file.remediation, "no action");
                assert!(
                    !serde_json::to_string(&file).unwrap().contains("tok"),
                    "status JSON must redact bearer tokens"
                );
                if file.path.starts_with(&home_dir.display().to_string()) {
                    assert!(
                        file.redacted_path.starts_with("~/"),
                        "home path should be redacted: {}",
                        file.redacted_path
                    );
                }
            }
        }
    }

    #[test]
    fn check_status_reports_missing_file_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        let file = first_setup_status_file(&params);
        assert_eq!(file.primary_drift_reason, ConfigDriftReason::MissingFile);
        assert!(file.drift_reasons.contains(&ConfigDriftReason::MissingFile));
        assert_eq!(file.risk, ConfigDriftRisk::Medium);
    }

    #[test]
    fn check_status_ignores_project_omp_runtime_lists_when_transport_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "disabledServers": ["mcp-agent-mail"],
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true
    }
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);
        assert!(file.url_matches);
        assert!(
            file.drift_reasons.is_empty(),
            "OMP ignores disabledServers outside the active user mcp.json: {file:?}"
        );
        assert_eq!(file.primary_drift_reason, ConfigDriftReason::Ok);
        assert_eq!(file.risk, ConfigDriftRisk::None);
    }

    #[test]
    fn check_status_accepts_native_omp_enabled_true_string_coercions() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();

        for enabled in ["true", "1"] {
            std::fs::write(
                &config,
                format!(
                    r#"{{"mcpServers":{{"mcp-agent-mail":{{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{{"Authorization":"Bearer tok"}},"enabled":"{enabled}"}}}}}}"#
                ),
            )
            .unwrap();

            let file = first_setup_status_file(&params);
            assert!(
                file.drift_reasons.is_empty(),
                "OMP-native enabled={enabled:?} is coerced to true by the runtime: {file:?}"
            );
        }
    }

    #[test]
    fn check_status_project_only_honors_active_omp_user_denylist() {
        let tmp = tempfile::tempdir().unwrap();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        std::fs::write(
            &project_config,
            r#"{
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true
    }
  }
}"#,
        )
        .unwrap();

        let home = params.home_dir_override.clone().unwrap();
        let default_user_config = home.join(".omp/agent/mcp.json");
        let active_user_config = home.join(".omp/profiles/work/agent/mcp.json");
        std::fs::create_dir_all(default_user_config.parent().unwrap()).unwrap();
        std::fs::create_dir_all(active_user_config.parent().unwrap()).unwrap();
        std::fs::write(
            default_user_config,
            r#"{"disabledServers":["mcp-agent-mail"]}"#,
        )
        .unwrap();
        std::fs::write(&active_user_config, r#"{"disabledServers":["other"]}"#).unwrap();
        params.omp_user_config_path_override = Some(active_user_config.clone());

        let healthy = first_setup_status_file(&params);
        assert!(healthy.exists && healthy.has_server_entry && healthy.url_matches);
        assert!(
            healthy.drift_reasons.is_empty(),
            "the selected profile, not the default profile, is authoritative"
        );

        std::fs::write(
            &active_user_config,
            r#"{"disabledServers":["mcp-agent-mail"]}"#,
        )
        .unwrap();
        let disabled = first_setup_status_file(&params);
        assert!(
            disabled
                .drift_reasons
                .contains(&ConfigDriftReason::DisabledServer)
        );
        assert_eq!(
            disabled.primary_drift_reason,
            ConfigDriftReason::DisabledServer
        );
        assert_eq!(disabled.risk, ConfigDriftRisk::Medium);
        assert!(
            disabled
                .remediation
                .contains("~/.omp/profiles/work/agent/mcp.json")
        );
        assert!(
            !disabled.remediation.contains("--no-user-config"),
            "repair must include the globally authoritative user config"
        );

        std::fs::write(
            active_user_config,
            r#"{"disabledServers":["mcp-agent-mail",7]}"#,
        )
        .unwrap();
        let malformed = first_setup_status_file(&params);
        assert_eq!(
            malformed.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(
            malformed
                .drift_reasons
                .contains(&ConfigDriftReason::DisabledServer)
        );
        assert!(malformed.remediation.starts_with(
            "inspect unsupported active OMP user config ~/.omp/profiles/work/agent/mcp.json"
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn check_status_omp_secondary_sources_shadow_same_name_but_reject_distinct_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_primary = params.project_dir.join(".omp/mcp.json");
        let project_secondary = params.project_dir.join(".omp/.mcp.json");
        let user_primary = omp_active_user_config_path(&params).unwrap();
        let user_secondary = user_primary.parent().unwrap().join(".mcp.json");
        let root_primary = params.project_dir.join("mcp.json");
        let root_secondary = params.project_dir.join(".mcp.json");
        for path in [
            &project_primary,
            &project_secondary,
            &user_primary,
            &user_secondary,
            &root_primary,
            &root_secondary,
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        let canonical = |url: &str| {
            format!(
                r#"{{"mcpServers":{{"mcp-agent-mail":{{"type":"http","url":"{url}","headers":{{"Authorization":"Bearer tok"}},"enabled":true}}}}}}"#
            )
        };
        std::fs::write(&project_primary, canonical("http://127.0.0.1:8765/mcp/")).unwrap();
        for path in [
            &project_secondary,
            &user_primary,
            &user_secondary,
            &root_primary,
            &root_secondary,
        ] {
            std::fs::write(path, canonical("http://stale.example/mcp")).unwrap();
        }

        let same_name_shadowed = first_setup_status_file(&params);
        assert!(
            same_name_shadowed.drift_reasons.is_empty(),
            "later canonical names are shadowed by the first project mcp.json definition"
        );
        assert!(!same_name_shadowed.omp_mcp_alias_drift);

        std::fs::write(
            &user_secondary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let hidden_user_alias = first_setup_status_file(&params);
        assert_eq!(
            hidden_user_alias.primary_drift_reason,
            ConfigDriftReason::DuplicateServerEntries
        );
        assert!(hidden_user_alias.omp_mcp_alias_drift);
        assert!(
            hidden_user_alias
                .remediation
                .contains("~/.omp/agent/.mcp.json")
        );
        assert!(!hidden_user_alias.remediation.contains("--no-user-config"));

        std::fs::write(&user_secondary, canonical("http://stale.example/mcp")).unwrap();
        std::fs::write(
            &user_primary,
            r#"{"mcpServers":{"agent-mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let primary_user_alias = first_setup_status_file(&params);
        assert!(primary_user_alias.omp_mcp_alias_drift);
        assert!(
            primary_user_alias
                .remediation
                .contains("~/.omp/agent/mcp.json")
        );

        std::fs::write(&user_primary, canonical("http://stale.example/mcp")).unwrap();
        std::fs::write(
            &project_secondary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let hidden_project_alias = first_setup_status_file(&params);
        assert!(hidden_project_alias.omp_mcp_alias_drift);
        assert!(hidden_project_alias.remediation.contains(".omp/.mcp.json"));

        std::fs::write(&project_secondary, canonical("http://stale.example/mcp")).unwrap();
        std::fs::write(
            &root_primary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let root_alias = first_setup_status_file(&params);
        assert!(root_alias.omp_mcp_alias_drift);
        assert!(root_alias.remediation.contains("mcp.json"));

        for disabled in [
            Value::Bool(false),
            Value::String("false".to_string()),
            Value::String("0".to_string()),
        ] {
            std::fs::write(&root_primary, canonical("http://stale.example/mcp")).unwrap();
            std::fs::write(
                &user_secondary,
                serde_json::to_string(&json!({
                    "mcpServers": {
                        "mcp_agent_mail": {
                            "type": "http",
                            "url": "http://stale.example/mcp",
                            "enabled": disabled.clone(),
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            let disabled_alias = first_setup_status_file(&params);
            assert!(
                !disabled_alias.omp_mcp_alias_drift,
                "OMP-native disabled alias {disabled:?} must not be reported as a live duplicate"
            );
        }

        std::fs::write(&user_secondary, canonical("http://stale.example/mcp")).unwrap();
        std::fs::write(
            &root_primary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp","enabled":false}}}"#,
        )
        .unwrap();
        assert!(!first_setup_status_file(&params).omp_mcp_alias_drift);

        std::fs::write(
            &root_primary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp","enabled":"false"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "standalone mcp-json ignores non-boolean enabled values instead of coercing them"
        );

        std::fs::write(
            &root_primary,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","command":"stale"}}}"#,
        )
        .unwrap();
        assert!(
            !first_setup_status_file(&params).omp_mcp_alias_drift,
            "transport/endpoint mismatches cannot become a live connection"
        );
    }

    #[test]
    fn omp_unsupported_provider_authorities_are_never_probed_or_fingerprinted() {
        // Ordinary Windows paths preserve the raw parent component; joining
        // a verbatim path would normalize it away before the authority check.
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);

        let intermediate = params.project_dir.join("intermediate");
        std::fs::create_dir_all(&intermediate).unwrap();
        let unsafe_target = params.project_dir.join("unsafe-claude-authority");
        std::fs::write(
            &unsafe_target,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let unsafe_override = intermediate.join("../unsafe-claude-authority");
        let claude_override =
            EnvVarGuard::set("CLAUDE_CONFIG_DIR", unsafe_override.display().to_string());

        assert!(
            unsafe_override.is_file(),
            "the no-probe control must be real"
        );
        assert!(
            !omp_mcp_authority_paths(&params).contains(&unsafe_override),
            "unsafe raw override must never enter cache fingerprints"
        );
        let unsafe_status = first_setup_status_file(&params);
        assert_eq!(
            unsafe_status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(
            unsafe_status
                .status_observations
                .iter()
                .all(|observation| observation.path != unsafe_override.display().to_string()),
            "unsupported raw authority must not be read or observed"
        );
        assert!(
            !unsafe_status
                .drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries),
            "bytes at the rejected raw path must not influence alias liveness"
        );

        drop(claude_override);
        let missing_home_tmp = setup_real_tempdir();
        let project_dir = missing_home_tmp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let missing_home_params = SetupParams {
            token: "tok".to_string(),
            project_dir: project_dir.clone(),
            omp_user_config_path_override: Some(
                missing_home_tmp.path().join("active/agent/mcp.json"),
            ),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..SetupParams::default()
        };
        write_healthy_omp_project_config(&missing_home_params);
        let sentinel = project_dir.join("<unresolved-claude-user-home>");
        // This diagnostic placeholder is a legal filename only on Unix.
        #[cfg(unix)]
        std::fs::write(
            &sentinel,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let _missing_home = EnvVarGuard::unset(TEST_OMP_HOME_DIR_OVERRIDE_KEY);

        assert!(!omp_mcp_authority_paths(&missing_home_params).contains(&sentinel));
        let missing_home_status = first_setup_status_file(&missing_home_params);
        assert_eq!(
            missing_home_status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(
            missing_home_status
                .status_observations
                .iter()
                .all(|observation| observation.path != sentinel.display().to_string())
        );
        assert!(
            !missing_home_status
                .drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries)
        );
    }

    #[test]
    fn omp_global_runtime_lists_apply_exact_names_deny_wins_and_force_enable() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let root_alias = params.project_dir.join("mcp.json");
        std::fs::write(
            &root_alias,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://stale.example/mcp","enabled":false}}}"#,
        )
        .unwrap();
        let user = omp_active_user_config_path(&params).unwrap();
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();

        std::fs::write(
            &user,
            r#"{"disabledServers":["mcp_agent_mail"],"enabledServers":["mcp_agent_mail"]}"#,
        )
        .unwrap();
        let deny_wins = first_setup_status_file(&params);
        assert!(!deny_wins.omp_mcp_alias_drift);
        assert_eq!(deny_wins.drift_reasons, Vec::<ConfigDriftReason>::new());

        std::fs::write(&user, r#"{"enabledServers":["mcp_agent_mail"]}"#).unwrap();
        let forced_live = first_setup_status_file(&params);
        assert!(forced_live.omp_mcp_alias_drift);
        assert!(
            forced_live
                .drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries)
        );

        std::fs::write(&user, r#"{"disabledServers":["mcp_agent_mail"]}"#).unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );

        std::fs::write(&user, "{}\n").unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "entry-level enabled=false remains suppressed without a force-enable override"
        );
    }

    #[test]
    fn omp_installed_plugins_reveal_distinct_aliases_and_observe_runtime_switches() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let root = write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let mcp = root.join(".mcp.json");
        let original = std::fs::read(&mcp).unwrap();
        let live = first_setup_status_file(&params);
        assert_eq!(
            live.primary_drift_reason,
            ConfigDriftReason::DuplicateServerEntries
        );
        assert!(live.omp_mcp_alias_drift);
        for path in [
            plugins.join("package.json"),
            plugins.join("omp-plugins.lock.json"),
            root.join("package.json"),
            root.join("plugin.json"),
            mcp.clone(),
        ] {
            assert!(
                omp_mcp_authority_paths(&params).contains(&path),
                "missing authority {path:?}"
            );
            assert!(
                live.status_observations
                    .iter()
                    .any(|entry| entry.path == path.display().to_string())
            );
        }
        std::fs::write(
            plugins.join("omp-plugins.lock.json"),
            r#"{"plugins":{"mail-plugin":{"enabled":false}}}"#,
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(!omp_mcp_authority_paths(&params).contains(&mcp));
        std::fs::write(
            plugins.join("omp-plugins.lock.json"),
            r#"{"plugins":{"mail-plugin":{"enabled":true}}}"#,
        )
        .unwrap();
        assert!(first_setup_status_file(&params).omp_mcp_alias_drift);
        let override_path = params.project_dir.join(".omp/plugin-overrides.json");
        std::fs::write(&override_path, r#"{"disabled":["mail-plugin"]}"#).unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(omp_mcp_authority_paths(&params).contains(&override_path));
        assert_eq!(
            std::fs::read(mcp).unwrap(),
            original,
            "status must never repair imported plugin files"
        );
    }

    #[test]
    fn omp_installed_plugins_apply_enabled_project_package_shadowing() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let user = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let project = params.project_dir.join(".omp/plugins");
        let user_package = write_omp_installed_plugin(
            &user,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let project_package = write_omp_installed_plugin(
            &project,
            "mail-plugin",
            "mcp-agent-mail",
            "http://other.example/mcp",
        );
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "project package replaces user package, then native exact-name entry wins"
        );
        assert!(!omp_mcp_authority_paths(&params).contains(&user_package.join(".mcp.json")));
        std::fs::write(
            project.join("omp-plugins.lock.json"),
            r#"{"plugins":{"mail-plugin":{"enabled":false}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "disabled project package must not suppress the enabled user package"
        );
        std::fs::write(
            project.join("omp-plugins.lock.json"),
            r#"{"plugins":{"mail-plugin":{"enabled":true}}}"#,
        )
        .unwrap();
        std::fs::write(
            project_package.join(".mcp.json"),
            r#"{"mcpServers":{"mcp_agent_mail":{"url":"http://other.example/mcp"}}}"#,
        )
        .unwrap();
        assert!(first_setup_status_file(&params).omp_mcp_alias_drift);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "mcp:\n  enableProjectConfig: false\n",
        )
        .unwrap();
        assert!(
            !first_setup_status_file(&params).omp_mcp_alias_drift,
            "project package keeps project scope after shadowing"
        );
    }

    #[test]
    fn omp_installed_plugins_follow_configured_roots_and_dependency_insertion_order() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        write_omp_installed_plugin(
            &plugins,
            "z-first",
            "agent-mail",
            "http://stale.example/mcp",
        );
        write_omp_installed_plugin(
            &plugins,
            "a-second",
            "agent-mail",
            "http://127.0.0.1:8765/mcp/",
        );
        std::fs::write(
            plugins.join("package.json"),
            r#"{"dependencies":{"z-first":"*","a-second":"*"}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "JSON insertion order, not alphabetical package order, decides first key"
        );
        write_omp_installed_plugin(&plugins, "2", "agent-mail", "http://stale.example/mcp");
        write_omp_installed_plugin(&plugins, "1", "agent-mail", "http://127.0.0.1:8765/mcp/");
        std::fs::write(
            plugins.join("package.json"),
            r#"{"dependencies":{"2":"*","1":"*"}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "JavaScript enumerates canonical numeric package names in index order"
        );
        std::fs::write(
            plugins.join("package.json"),
            r#"{"dependencies":{"z-first":"*","a-second":"*"}}"#,
        )
        .unwrap();
        let configured = params.project_dir.join("configured");
        std::fs::create_dir(&configured).unwrap();
        std::fs::write(configured.join(".mcp.json"), r#"{"mcpServers":{"agent-mail":{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}}}}"#).unwrap();
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./configured]\n",
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "configured packages precede installed packages, equivalent connection dedupes"
        );
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "disabledProviders: [omp-plugins]\n",
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(!omp_mcp_authority_paths(&params).contains(&plugins.join("package.json")));
    }

    #[test]
    fn omp_installed_plugins_byte_changes_invalidate_absent_and_disabled_authority() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let before = first_setup_status_file(&params);
        assert!(before.status_observations.iter().any(|entry| entry.path
            == plugins.join("node_modules").display().to_string()
            && !entry.exists));
        let root = write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let manifest = root.join("package.json");
        std::fs::write(&manifest, r#"{"name":"mail-plugin","omp":null}"#).unwrap();
        let inactive = first_setup_status_file(&params);
        assert_eq!(inactive.drift_reasons, Vec::<ConfigDriftReason>::new());
        let inactive_hash = inactive
            .status_observations
            .iter()
            .find(|entry| entry.path == manifest.display().to_string())
            .unwrap()
            .content_sha256
            .clone();
        std::fs::write(&manifest, r#"{"name":"mail-plugin","omp":{}  }"#).unwrap();
        let active = first_setup_status_file(&params);
        assert!(active.omp_mcp_alias_drift);
        assert_ne!(
            inactive_hash,
            active
                .status_observations
                .iter()
                .find(|entry| entry.path == manifest.display().to_string())
                .unwrap()
                .content_sha256
        );
        let lock = plugins.join("omp-plugins.lock.json");
        std::fs::write(
            &lock,
            r#"{"plugins":{"mail-plugin":{"enabled":false}},"revision":"a"}"#,
        )
        .unwrap();
        let first = first_setup_status_file(&params);
        std::fs::write(
            &lock,
            r#"{"plugins":{"mail-plugin":{"enabled":false}},"revision":"b"}"#,
        )
        .unwrap();
        let second = first_setup_status_file(&params);
        let observed = |status: &ConfigFileStatus| {
            status
                .status_observations
                .iter()
                .find(|entry| entry.path == lock.display().to_string())
                .unwrap()
                .content_sha256
                .clone()
        };
        assert!(first.drift_reasons.is_empty() && second.drift_reasons.is_empty());
        assert_ne!(
            observed(&first),
            observed(&second),
            "equal-sized lockfile bytes remain cache authority even while disabled"
        );
    }

    #[cfg(unix)]
    #[test]
    fn omp_installed_plugins_load_lock_only_links_and_track_canonical_retargets() {
        use std::os::unix::fs::symlink;
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let installed =
            write_omp_installed_plugin(&plugins, "stale", "agent-mail", "http://stale.example/mcp");
        std::fs::write(plugins.join("package.json"), r#"{"dependencies":{}}"#).unwrap();
        std::fs::write(
            plugins.join("omp-plugins.lock.json"),
            r#"{"plugins":{"stale":{"enabled":true},"linked":{"enabled":true}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "a stale lock-only ordinary npm directory does not load"
        );
        let link = plugins.join("node_modules/linked");
        symlink(&installed, &link).unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "lock-only npm link is a live package"
        );
        assert!(omp_mcp_authority_paths(&params).contains(&installed.join(".mcp.json")));
        let alternate_plugins = tmp.path().join("alternate-plugins");
        let alternate = write_omp_installed_plugin(
            &alternate_plugins,
            "other",
            "mcp-agent-mail",
            "http://other.example/mcp",
        );
        std::fs::rename(&link, plugins.join("node_modules/previous-link")).unwrap();
        symlink(&alternate, &link).unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        let paths = omp_mcp_authority_paths(&params);
        assert!(paths.contains(&alternate.join(".mcp.json")));
        assert!(!paths.contains(&installed.join(".mcp.json")));
        let settings = inspect_omp_settings_authority(&params);
        let sources = inspect_omp_configured_extensions(&params, &settings);
        let source = sources
            .sources
            .iter()
            .find(|source| source.path == alternate.join(".mcp.json"))
            .unwrap();
        let prepared = prepare_omp_extension_mcp_content(
            r#"{"mcpServers":{"agent-mail":{"command":"./server","cwd":"${OMP_PLUGIN_ROOT}"}}}"#
                .to_string(),
            source,
        )
        .unwrap();
        let prepared: Value = serde_json::from_str(&prepared).unwrap();
        assert_eq!(
            prepared["mcpServers"]["agent-mail"]["cwd"],
            link.display().to_string()
        );
        assert_eq!(
            prepared["mcpServers"]["agent-mail"]["command"],
            link.join("server").display().to_string()
        );
    }

    #[test]
    fn omp_installed_plugins_exclude_standard_and_active_marketplace_roots() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let root = write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let manifest = root.join("plugin.json");
        std::fs::write(
            &manifest,
            r#"{"$schema":"https://agent-plugins.org/schemas/plugin.json","name":"mail"}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "standard plugin MCP names are qualified"
        );
        std::fs::write(&manifest, "{}").unwrap();
        let registry = plugins.join("installed_plugins.json");
        let registered = |enabled| json!({"version": 2, "plugins": {"mail@local": [{"installPath":root,"enabled":enabled}]}});
        std::fs::write(&registry, serde_json::to_string(&registered(true)).unwrap()).unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "active marketplace root is handled by the namespaced provider"
        );
        assert!(omp_mcp_authority_paths(&params).contains(&registry));
        std::fs::write(
            &registry,
            serde_json::to_string(&registered(false)).unwrap(),
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "disabled marketplace registration no longer suppresses the independently enabled npm package"
        );
        std::fs::write(
            &registry,
            serde_json::to_string(
                &json!({"version":2,"plugins":{"@local":[{"installPath":root,"enabled":true}]}}),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params)
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig),
            "an empty marketplace plugin name leaves MCP aliases unqualified and cannot grant an exclusion"
        );
        std::fs::write(
            &registry,
            serde_json::to_string(
                &json!({"version":2,"plugins":{"@local":[{"installPath":root,"enabled":false}]}}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).primary_drift_reason,
            ConfigDriftReason::DuplicateServerEntries,
            "disabled malformed entries are inert; the independently enabled npm alias remains visible"
        );
    }

    #[test]
    fn omp_status_respects_mcp_provider_switches_before_alias_deduplication() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let settings = params.project_dir.join(".omp/config.yml");
        let root = params.project_dir.join("mcp.json");
        let cursor = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        let alias = r#"{"mcpServers":{"agent-mail":{"url":"http://localhost:9999/mcp/"}}}"#;
        std::fs::write(&root, alias).unwrap();
        std::fs::write(&cursor, alias).unwrap();
        for (config, root_active, user_active) in [
            ("disabledProviders: [mcp-json]", false, false),
            ("disabledProviders: []", true, false),
            (
                "disabledProviders: [mcp-json]\nenabledProviders: [cursor]",
                false,
                true,
            ),
            (
                "disabledProviders: [mcp-json, cursor]\nenabledProviders: ['*']",
                false,
                false,
            ),
        ] {
            std::fs::write(&settings, config).unwrap();
            let paths = omp_mcp_authority_paths(&params);
            assert_eq!(paths.contains(&root), root_active, "{config}");
            assert_eq!(paths.contains(&cursor), user_active, "{config}");
            assert_eq!(
                first_setup_status_file(&params).omp_mcp_alias_drift,
                root_active || user_active,
                "{config}"
            );
        }
        std::fs::write(&settings, "disabledProviders: [native]").unwrap();
        let status = first_setup_status_file(&params);
        assert!(
            status
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
        assert!(status.remediation.contains(".omp/config.yml"));
    }

    #[test]
    fn omp_marketplace_only_registry_is_authoritative_without_npm_packages() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let home = params.home_dir_override.as_ref().unwrap();
        let registry = home.join(".omp/plugins/installed_plugins.json");
        let claude = home.join(".claude/plugins/installed_plugins.json");
        let root = params.project_dir.join("market-plugin");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"agent-mail":{"url":"http://localhost:9999/mcp/"}}}"#,
        )
        .unwrap();
        let install = |enabled| {
            serde_json::to_string(&json!({
                "version": 2, "plugins": {"@local": [{"installPath": root, "enabled": enabled}]}
            }))
            .unwrap()
        };
        let check = || first_setup_status_file(&params);
        assert!(omp_mcp_authority_paths(&params).contains(&registry));
        for path in [&claude, &registry] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        let settings = params.project_dir.join(".omp/config.yml");
        std::fs::write(&settings, "enabledProviders: [claude]\n").unwrap();
        std::fs::write(&claude, install(true)).unwrap();
        assert!(
            check()
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
        std::fs::write(&registry, install(false)).unwrap();
        assert!(
            check().drift_reasons.is_empty(),
            "disabled OMP registration overrides the Claude install"
        );
        std::fs::write(&registry, install(true)).unwrap();
        std::fs::write(&settings, "disabledProviders: [omp-plugins]\n").unwrap();
        let active = check();
        assert!(
            active
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
        assert!(active.remediation.contains("installed_plugins.json"));
        std::fs::write(&settings, "disabledProviders: [claude-plugins]\n").unwrap();
        assert!(
            check().drift_reasons.is_empty(),
            "the disabled marketplace cannot expose an alias"
        );
    }

    #[test]
    fn omp_installed_plugins_preserve_missing_project_marketplace_precedence() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let root = write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let registry = plugins.join("installed_plugins.json");
        std::fs::write(&registry, serde_json::to_string(&json!({"version":2,"plugins":{"mail@local":[{"installPath":root,"enabled":true}]}})).unwrap()).unwrap();
        let project_registry = params
            .project_dir
            .join(".omp/plugins/installed_plugins.json");
        std::fs::create_dir_all(project_registry.parent().unwrap()).unwrap();
        let missing = params.project_dir.join("missing-marketplace-install");
        let project_registered = |enabled| json!({"version":2,"plugins":{"mail@local":[{"installPath":missing,"enabled":enabled}]}});
        std::fs::write(
            &project_registry,
            serde_json::to_string(&project_registered(true)).unwrap(),
        )
        .unwrap();
        let project_shadow = first_setup_status_file(&params);
        assert!(
            project_shadow.omp_mcp_alias_drift,
            "an enabled missing project install still shadows the user registration, leaving the independent npm alias visible"
        );
        assert!(
            project_shadow
                .status_observations
                .iter()
                .any(
                    |observation| observation.path == missing.display().to_string()
                        && !observation.exists
                )
        );
        assert!(omp_mcp_authority_paths(&params).contains(&project_registry));
        std::fs::write(
            &project_registry,
            serde_json::to_string(&project_registered(false)).unwrap(),
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "disabled project entries do not shadow the active user marketplace install"
        );
    }

    #[test]
    fn omp_installed_plugins_reject_unsafe_and_malformed_authority_without_disclosing_bytes() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let plugins = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        let package = plugins.join("package.json");
        std::fs::write(
            &package,
            r#"{"dependencies":{"../outside":"secret-registry-token"}}"#,
        )
        .unwrap();
        let status = first_setup_status_file(&params);
        assert!(
            status
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("secret-registry-token")
        );
        assert!(!omp_mcp_authority_paths(&params).iter().any(|path| {
            path.components()
                .any(|component| component == Component::ParentDir)
        }));
        std::fs::write(&package, r#"{"dependencies":{"mail-plugin":"*"}}"#).unwrap();
        std::fs::write(
            plugins.join("omp-plugins.lock.json"),
            r#"{"plugins":"secret-registry-token"}"#,
        )
        .unwrap();
        let malformed = first_setup_status_file(&params);
        assert!(
            malformed
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
        assert!(
            !serde_json::to_string(&malformed)
                .unwrap()
                .contains("secret-registry-token")
        );
    }

    #[test]
    fn omp_installed_plugins_resolve_parent_project_anchors_and_first_override_file() {
        let tmp = setup_real_tempdir();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_root = params.project_dir.clone();
        let plugins = project_root.join(".omp/plugins");
        let package = write_omp_installed_plugin(
            &plugins,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        params.project_dir = project_root.join("subdirectory");
        std::fs::create_dir(&params.project_dir).unwrap();
        let settings = inspect_omp_settings_authority(&params);
        let inspection = inspect_omp_configured_extensions(&params, &settings);
        assert!(
            inspection
                .sources
                .iter()
                .any(|source| source.path == package.join(".mcp.json") && source.project_level)
        );
        let claude = params.project_dir.join(".claude");
        std::fs::create_dir(&claude).unwrap();
        std::fs::write(
            claude.join("plugin-overrides.json"),
            r#"{"disabled":["mail-plugin"]}"#,
        )
        .unwrap();
        assert!(
            inspect_omp_configured_extensions(&params, &settings)
                .sources
                .is_empty()
        );
        let omp = params.project_dir.join(".omp");
        std::fs::create_dir(&omp).unwrap();
        std::fs::write(omp.join("plugin-overrides.json"), "{}").unwrap();
        // Creating a nearer .omp also changes the installed project root;
        // the old parent package is no longer a live provider.
        assert!(
            inspect_omp_configured_extensions(&params, &settings)
                .sources
                .is_empty()
        );
        let user = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/plugins");
        let user_package = write_omp_installed_plugin(
            &user,
            "mail-plugin",
            "agent-mail",
            "http://stale.example/mcp",
        );
        assert!(
            inspect_omp_configured_extensions(&params, &settings)
                .sources
                .iter()
                .any(|source| source.path == user_package.join(".mcp.json")),
            "first parsed override file wins over lower-priority disabled list"
        );
    }

    fn write_omp_installed_plugin(plugins: &Path, name: &str, alias: &str, url: &str) -> PathBuf {
        let root = plugins.join("node_modules").join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            plugins.join("package.json"),
            serde_json::to_string(&json!({"dependencies":{name:"*"}})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            serde_json::to_string(&json!({"name":name,"omp":{}})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            serde_json::to_string(
                &json!({"mcpServers":{alias:{"url":url,"headers":{"Authorization":"Bearer tok"}}}}),
            )
            .unwrap(),
        )
        .unwrap();
        root
    }

    #[test]
    fn omp_configured_extensions_participate_in_provider_precedence() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let settings = params.project_dir.join(".omp/config.yml");
        std::fs::write(&settings, "extensions: [./mail-extension]\n").unwrap();
        let root = params.project_dir.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        let hidden = root.join(".mcp.json");
        let primary = root.join("mcp.json");
        std::fs::write(
            &hidden,
            r#"{"mcpServers":{"mcp-agent-mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "native OMP configuration takes priority over extension packages"
        );

        std::fs::write(
            &hidden,
            r#"{"mcpServers":{"mcp_agent_mail":{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        std::fs::write(
            &primary,
            r#"{"mcpServers":{"mcp_agent_mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let claude = params.project_dir.join(".claude/.mcp.json");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(
            &claude,
            r#"{"mcpServers":{"mcp_agent_mail":{"url":"http://imported.example/mcp"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "extension priority 90 shadows imported Claude priority 80; the hidden extension file wins, then equivalent connections dedupe"
        );

        let alias_bytes = r#"{"mcpServers":{"agent-mail":{"url":"http://stale.example/mcp"}}}"#;
        std::fs::write(&primary, alias_bytes).unwrap();
        let duplicate = first_setup_status_file(&params);
        assert_eq!(
            duplicate.primary_drift_reason,
            ConfigDriftReason::DuplicateServerEntries
        );
        assert!(duplicate.remediation.contains("mail-extension/mcp.json"));
        assert_eq!(std::fs::read_to_string(&primary).unwrap(), alias_bytes);
        for path in [&settings, &hidden, &primary, &root.join("plugin.json")] {
            assert!(
                omp_mcp_authority_paths(&params).contains(path),
                "the cache must fingerprint every extension discovery authority: {path:?}"
            );
            assert!(
                duplicate
                    .status_observations
                    .iter()
                    .any(|observation| { observation.path == path.display().to_string() })
            );
        }
    }

    #[test]
    fn omp_configured_extensions_follow_profile_project_and_overlay_layers() {
        let tmp = setup_real_tempdir();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let home = params.home_dir_override.as_ref().unwrap().clone();
        let user_mcp = home.join(".omp/profiles/work/agent/mcp.json");
        std::fs::create_dir_all(user_mcp.parent().unwrap()).unwrap();
        params.omp_user_config_path_override = Some(user_mcp.clone());
        let root = home.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"agent-mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            user_mcp.parent().unwrap().join("config.yml"),
            "extensions: [~/mail-extension]\nmcp:\n  enableProjectConfig: false\n",
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "an active-profile user extension remains live when project MCP discovery is disabled"
        );

        let project_settings = params.project_dir.join(".omp/settings.json");
        std::fs::write(&project_settings, r#"{"extensions":[]}"#).unwrap();
        assert!(
            !first_setup_status_file(&params).omp_mcp_alias_drift,
            "project arrays replace the user array, including an explicit empty array"
        );
        let foreign_settings = params.project_dir.join(".claude/settings.json");
        std::fs::create_dir_all(foreign_settings.parent().unwrap()).unwrap();
        std::fs::write(&foreign_settings, r#"{"extensions":["~/mail-extension"]}"#).unwrap();
        assert!(
            !first_setup_status_file(&params).omp_mcp_alias_drift,
            "foreign project providers retain project scope, so their extension MCP is disabled"
        );
        let overlay = params.project_dir.join("session.yml");
        std::fs::write(&overlay, "extensions: [~/mail-extension]\n").unwrap();
        params.omp_settings_overlay_paths.push(overlay.clone());
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "explicit overlays supply user-scoped extensions, matching OMP settings provenance"
        );
        std::fs::write(&overlay, "extensions: []\n").unwrap();
        assert!(!first_setup_status_file(&params).omp_mcp_alias_drift);
    }

    #[test]
    fn omp_configured_extensions_honor_effective_provider_disables_before_shadowing() {
        let tmp = setup_real_tempdir();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let user = omp_active_user_config_path(&params).unwrap();
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(
            user.parent().unwrap().join("config.yml"),
            "disabledProviders: [omp-plugins]\n",
        )
        .unwrap();
        let settings = params.project_dir.join(".omp/config.yml");
        std::fs::write(&settings, "extensions: [./mail-extension]\n").unwrap();
        let root = params.project_dir.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        let mcp = root.join(".mcp.json");
        std::fs::write(
            &mcp,
            r#"{"mcpServers":{"agent-mail":{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        let claude = params.project_dir.join(".claude/.mcp.json");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(
            &claude,
            r#"{"mcpServers":{"agent-mail":{"url":"http://imported.example/mcp"}}}"#,
        )
        .unwrap();
        let disabled = first_setup_status_file(&params);
        assert!(disabled.omp_mcp_alias_drift);
        assert!(disabled.remediation.contains(".claude/.mcp.json"));
        assert!(!omp_mcp_authority_paths(&params).contains(&mcp));

        std::fs::write(
            &settings,
            "extensions: [./mail-extension]\ndisabledProviders: []\n",
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(omp_mcp_authority_paths(&params).contains(&mcp));
        let overlay = params.project_dir.join("providers.yml");
        std::fs::write(&overlay, "disabledProviders: [omp-plugins]\n").unwrap();
        params.omp_settings_overlay_paths.push(overlay.clone());
        assert!(first_setup_status_file(&params).omp_mcp_alias_drift);
        assert!(omp_mcp_authority_paths(&params).contains(&overlay));

        std::fs::write(&overlay, "disabledProviders: {providers: [omp-plugins]}\n").unwrap();
        assert!(
            first_setup_status_file(&params)
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig)
        );
    }

    #[test]
    fn omp_configured_extensions_manifest_changes_invalidate_alias_authority() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./mail-extension]\n",
        )
        .unwrap();
        let root = params.project_dir.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        let manifest = root.join("plugin.json");
        let mcp = root.join(".mcp.json");
        std::fs::write(
            &manifest,
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"mail-extension"}"#,
        )
        .unwrap();
        std::fs::write(
            &mcp,
            r#"{"mcpServers":{"agent-mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let standard = first_setup_status_file(&params);
        assert_eq!(standard.drift_reasons, Vec::<ConfigDriftReason>::new());
        assert!(omp_mcp_authority_paths(&params).contains(&manifest));
        assert!(
            !omp_mcp_authority_paths(&params).contains(&mcp),
            "standard plugin manifests suppress legacy unnamespaced MCP discovery"
        );

        std::fs::write(&manifest, "{}\n").unwrap();
        let legacy = first_setup_status_file(&params);
        assert!(legacy.omp_mcp_alias_drift);
        let manifest_observation = |status: &ConfigFileStatus| {
            status
                .status_observations
                .iter()
                .find(|observation| observation.path == manifest.display().to_string())
                .unwrap()
                .content_sha256
                .clone()
        };
        assert_ne!(
            manifest_observation(&standard),
            manifest_observation(&legacy)
        );
    }

    #[test]
    fn omp_configured_extensions_skip_entries_without_endpoints_before_shadowing() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./mail-extension]\n",
        )
        .unwrap();
        let root = params.project_dir.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"agent-mail":{"args":["unused"]}}}"#,
        )
        .unwrap();
        let claude = params.project_dir.join(".claude/.mcp.json");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(
            &claude,
            r#"{"mcpServers":{"agent-mail":{"url":"http://imported.example/mcp"}}}"#,
        )
        .unwrap();
        let status = first_setup_status_file(&params);
        assert!(status.omp_mcp_alias_drift);
        assert!(status.remediation.contains(".claude/.mcp.json"));
    }

    #[test]
    fn omp_configured_extensions_ignore_file_entrypoints_and_reject_unsafe_roots() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let settings = params.project_dir.join(".omp/config.yml");
        let entrypoint = params.project_dir.join("extension.ts");
        std::fs::write(&entrypoint, "export default function () {}\n").unwrap();
        std::fs::write(&settings, "extensions: [./extension.ts]\n").unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(!omp_mcp_authority_paths(&params).contains(&entrypoint.join("mcp.json")));

        let unsafe_root = params.project_dir.join("../outside");
        std::fs::write(&settings, "extensions: [../outside]\n").unwrap();
        let unsupported = first_setup_status_file(&params);
        assert_eq!(
            unsupported.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(unsupported.remediation.contains(".omp/config.yml"));
        assert!(
            unsupported
                .status_observations
                .iter()
                .all(|observation| { !Path::new(&observation.path).starts_with(&unsafe_root) }),
            "rejected raw roots are never read or included in fingerprint authorities"
        );
    }

    #[test]
    fn omp_configured_extensions_resolve_package_paths_and_keep_runtime_controls() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./mail-extension]\n",
        )
        .unwrap();
        let root = params.project_dir.join("mail-extension");
        std::fs::create_dir(&root).unwrap();
        let native = params.project_dir.join(".omp/mcp.json");
        let mut native_config: Value =
            serde_json::from_str(&std::fs::read_to_string(&native).unwrap()).unwrap();
        native_config["mcpServers"]["bridge-helper"] = json!({
            "command": root.join("bin/bridge").display().to_string(),
            "cwd": root.join("work").display().to_string(),
            "args": [root.join("data").display().to_string()],
        });
        std::fs::write(&native, serde_json::to_string(&native_config).unwrap()).unwrap();
        let mcp = root.join(".mcp.json");
        let package_config = r#"{"mcpServers":{"agent-mail":{"command":"./bin/bridge","cwd":"work","args":["${OMP_PLUGIN_ROOT}/data"]}}}"#;
        std::fs::write(&mcp, package_config).unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "root substitution and relative command/cwd resolution must precede connection equivalence"
        );
        assert_eq!(std::fs::read_to_string(&mcp).unwrap(), package_config);

        std::fs::write(
            &mcp,
            r#"{"mcpServers":{"agent-mail":{"command":"other-bridge","enabled":false}}}"#,
        )
        .unwrap();
        assert!(!first_setup_status_file(&params).omp_mcp_alias_drift);
        let user = omp_active_user_config_path(&params).unwrap();
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, r#"{"enabledServers":["agent-mail"]}"#).unwrap();
        assert!(first_setup_status_file(&params).omp_mcp_alias_drift);
        std::fs::write(
            &user,
            r#"{"enabledServers":["agent-mail"],"disabledServers":["agent-mail"]}"#,
        )
        .unwrap();
        assert!(!first_setup_status_file(&params).omp_mcp_alias_drift);

        std::fs::write(
            &mcp,
            r#"{"mcpServers":{"agent-mail":{"url":"${MAIL_ENDPOINT}"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params)
                .drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig),
            "an environment-dependent connection cannot certify a reusable clean status"
        );
    }

    #[test]
    fn omp_configured_extensions_refuse_recursive_placeholder_roots() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let root = params.project_dir.join("mail-${CLAUDE_PLUGIN_ROOT}");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            serde_json::to_string(&json!({
                "extensions": [root.display().to_string()]
            }))
            .unwrap(),
        )
        .unwrap();
        let mcp = root.join(".mcp.json");
        let content = r#"{"mcpServers":{"agent-mail":{"command":"${OMP_PLUGIN_ROOT}/bridge"}}}"#;
        std::fs::write(&mcp, content).unwrap();
        let status = first_setup_status_file(&params);
        assert_eq!(
            status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(
            status
                .remediation
                .contains("mail-${CLAUDE_PLUGIN_ROOT}/.mcp.json")
        );
        assert_eq!(std::fs::read_to_string(mcp).unwrap(), content);
    }

    #[test]
    fn omp_configured_extensions_observe_absent_packages_and_sibling_configs() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./mail-extension]\n",
        )
        .unwrap();
        let root = params.project_dir.join("mail-extension");
        let mcp = root.join(".mcp.json");
        let absent = first_setup_status_file(&params);
        assert_eq!(absent.drift_reasons, Vec::<ConfigDriftReason>::new());
        for path in [root.join("plugin.json"), mcp.clone(), root.join("mcp.json")] {
            assert!(omp_mcp_authority_paths(&params).contains(&path));
            assert!(absent.status_observations.iter().any(|observation| {
                observation.path == path.display().to_string() && !observation.exists
            }));
        }

        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            &mcp,
            r#"{"mcpServers":{"agent-mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let installed = first_setup_status_file(&params);
        assert!(installed.omp_mcp_alias_drift);
        assert!(installed.status_observations.iter().any(|observation| {
            observation.path == mcp.display().to_string()
                && observation.exists
                && observation.content_sha256.is_some()
        }));
    }

    #[cfg(unix)]
    #[test]
    fn omp_configured_extensions_do_not_follow_symlinked_packages() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "extensions: [./mail-extension]\n",
        )
        .unwrap();
        let external = tmp.path().join("external-package");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(
            external.join(".mcp.json"),
            r#"{"mcpServers":{"agent-mail":{"url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        let linked = params.project_dir.join("mail-extension");
        std::os::unix::fs::symlink(&external, &linked).unwrap();
        let status = first_setup_status_file(&params);
        assert_eq!(
            status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(status.status_observations.iter().all(|observation| {
            !Path::new(&observation.path).starts_with(&linked)
                && !Path::new(&observation.path).starts_with(&external)
        }));
        assert!(
            omp_mcp_authority_paths(&params)
                .iter()
                .all(|path| !path.starts_with(&linked) && !path.starts_with(&external))
        );
    }

    #[test]
    fn omp_semantic_equivalence_and_provider_transport_filter_match_runtime() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let root = params.project_dir.join("mcp.json");

        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "an exact connection alias is equivalence-shadowed by the canonical entry"
        );

        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok","X-Route":"other"}}}}"#,
        )
        .unwrap();
        assert!(first_setup_status_file(&params).omp_mcp_alias_drift);

        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"future-stdio","command":"stale-agent-mail"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).omp_mcp_alias_drift,
            "standalone importers preserve an unknown transport and OMP falls back to stdio when a command exists"
        );

        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"future-http","url":"http://stale.example/mcp"}}}"#,
        )
        .unwrap();
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "an unknown transport with only a URL fails OMP's runtime validation and cannot claim a live alias"
        );

        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://stale.example/shadowed"}}}"#,
        )
        .unwrap();
        let vscode = params.project_dir.join(".vscode/mcp.json");
        std::fs::create_dir_all(vscode.parent().unwrap()).unwrap();
        std::fs::write(
            &vscode,
            r#"{"mcp":{"servers":{"mcp_agent_mail":{"transport":"future-http","url":"http://stale.example/mcp"}}}}"#,
        )
        .unwrap();
        let inferred_http = first_setup_status_file(&params);
        assert!(
            inferred_http.omp_mcp_alias_drift,
            "VS Code drops an unknown transport and then infers HTTP from url"
        );
        assert!(inferred_http.remediation.contains(".vscode/mcp.json"));

        std::fs::write(&vscode, "{}\n").unwrap();
        let _claude_overlap = EnvVarGuard::set(
            "CLAUDE_CONFIG_DIR",
            params.project_dir.display().to_string(),
        );
        std::fs::write(
            params.project_dir.join(".claude.json"),
            r#"{"mcpServers":{"unrelated":{"command":"node"}}}"#,
        )
        .unwrap();
        std::fs::write(
            &root,
            r#"{"mcpServers":{"mcp_agent_mail":{"type":"http","url":"http://standalone.example/mcp"}}}"#,
        )
        .unwrap();
        assert_eq!(
            omp_mcp_authority_paths(&params)
                .iter()
                .filter(|path| **path == root)
                .count(),
            1,
            "cache fingerprints dedupe a physical path even when provider identities do not"
        );
        let overlapping_provider_path = first_setup_status_file(&params);
        assert!(
            overlapping_provider_path.omp_mcp_alias_drift,
            "Claude's skipped overlapping alternative must not erase the later standalone provider identity"
        );
    }

    #[test]
    fn omp_opencode_empty_commands_preserve_status_and_remote_alias_detection() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let imported = params.project_dir.join("opencode.jsonc");

        for (entry, expected_conflict) in [
            (serde_json::json!({"type": "local", "command": []}), false),
            (
                serde_json::json!({"type": "local", "command": [null]}),
                false,
            ),
            (
                serde_json::json!({"type": "remote", "command": [], "url": "http://stale.example/mcp"}),
                true,
            ),
            (
                serde_json::json!({"type": "remote", "command": false, "url": "http://stale.example/mcp"}),
                true,
            ),
            (
                serde_json::json!({"type": "local", "command": ["mail-server"], "args": "ignored", "url": false}),
                true,
            ),
        ] {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "mcp": {
                    "unrelated": {"type": "local", "command": []},
                    "mcp_agent_mail": entry,
                },
            }))
            .unwrap();
            std::fs::write(&imported, &bytes).unwrap();
            let status = first_setup_status_file(&params);
            assert_eq!(status.omp_mcp_alias_drift, expected_conflict, "{entry}");
            if expected_conflict {
                assert!(status.remediation.contains("opencode.jsonc"));
            } else {
                assert!(status.drift_reasons.is_empty(), "{status:?}");
            }
            assert_eq!(std::fs::read(&imported).unwrap(), bytes);
        }
    }

    #[test]
    fn omp_opencode_oauth_and_inferred_transport_keep_distinct_connections_visible() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let imported = params.project_dir.join("opencode.json");
        for (oauth, expected_conflict) in [
            (Value::Null, false),
            (serde_json::json!({}), false),
            (serde_json::json!({"clientId": 17, "scope": false}), false),
            (serde_json::json!({"clientId": "alternate-client"}), true),
            (serde_json::json!({"clientSecret": "fixture-only"}), true),
            (serde_json::json!({"scope": "mail.read"}), true),
            (
                serde_json::json!({"redirectUri": "http://localhost/callback"}),
                true,
            ),
            (serde_json::json!({"callbackPort": 7654}), true),
        ] {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "mcp": {"mcp_agent_mail": {
                    "type": "remote",
                    "url": params.server_url(),
                    "headers": {"Authorization": "Bearer tok"},
                    "oauth": oauth,
                }},
            }))
            .unwrap();
            std::fs::write(&imported, &bytes).unwrap();
            let status = first_setup_status_file(&params);
            assert_eq!(status.omp_mcp_alias_drift, expected_conflict, "{oauth}");
            assert_eq!(std::fs::read(&imported).unwrap(), bytes);
        }

        let bytes = serde_json::to_vec(&serde_json::json!({
            "mcp": {"mcp_agent_mail": {
                // With no explicit type, OpenCode prefers the URL even
                // when a command is also present.
                "command": ["unused-server"],
                "url": params.server_url(),
                "headers": {"Authorization": "Bearer tok"},
            }},
        }))
        .unwrap();
        std::fs::write(&imported, &bytes).unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            [] as [ConfigDriftReason; 0]
        );
        assert_eq!(std::fs::read(&imported).unwrap(), bytes);
    }

    #[test]
    fn omp_opencode_command_and_environment_normalization_matches_connection_dedup() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        std::fs::write(
            params.project_dir.join(".omp/.mcp.json"),
            r#"{"mcpServers":{"helper":{"command":"mail-server","args":["serve","--quiet"],"env":{"KEPT":"yes"}}}}"#,
        )
        .unwrap();
        let imported = params.project_dir.join("opencode.json");
        for (argument, expected_conflict) in [("--quiet", false), ("--other", true)] {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "mcp": {"mcp_agent_mail": {
                    "type": "local",
                    "command": ["mail-server", "serve"],
                    "args": [argument],
                    // Invalid environment values make OMP use the valid env
                    // fallback as a complete record, not partially merge it.
                    "environment": {"IGNORED": 0},
                    "env": {"KEPT": "yes"},
                }},
            }))
            .unwrap();
            std::fs::write(&imported, &bytes).unwrap();
            let status = first_setup_status_file(&params);
            assert_eq!(status.omp_mcp_alias_drift, expected_conflict, "{argument}");
            assert_eq!(std::fs::read(&imported).unwrap(), bytes);
        }
    }

    #[test]
    fn omp_opencode_layers_deep_merge_and_project_filter_before_dedupe() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let home = params.home_dir_override.as_ref().unwrap();
        let user_layer = home.join(".config/opencode/opencode.json");
        let project_layer = params.project_dir.join("opencode.jsonc");
        std::fs::create_dir_all(user_layer.parent().unwrap()).unwrap();
        std::fs::write(
            &user_layer,
            r#"{"mcp":{"mcp_agent_mail":{"type":"remote","url":"http://stale.example/mcp","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        std::fs::write(
            &project_layer,
            "{\n  // Partial project override inherits the user endpoint.\n  \"mcp\": {\"mcp_agent_mail\": {\"headers\": {\"X-Layer\": \"project\"},},},\n}\n",
        )
        .unwrap();

        assert!(
            !first_setup_status_file(&params).omp_mcp_alias_drift,
            "without the user opt-in, the project layer has no endpoint to inherit"
        );
        std::fs::write(
            params.project_dir.join(".omp/config.yml"),
            "enabledProviders: [opencode]\n",
        )
        .unwrap();
        let merged = first_setup_status_file(&params);
        assert!(merged.omp_mcp_alias_drift);
        assert!(merged.remediation.contains("opencode.jsonc"));

        let user_settings = home.join(".omp/agent/config.yml");
        std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        std::fs::write(&user_settings, "mcp:\n  enableProjectConfig: false\n").unwrap();
        let project_filtered = first_setup_status_file(&params);
        assert!(!project_filtered.omp_mcp_alias_drift);
        assert!(
            !project_filtered
                .drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries),
            "the merged OpenCode item is project-level because its highest contributing layer is project-level"
        );
        assert_eq!(
            project_filtered.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled
        );
    }

    #[test]
    fn omp_public_planning_and_direct_setup_honor_active_environment_authority() {
        let tmp = setup_real_tempdir();
        let invalid = SetupParams {
            project_dir: tmp.path().join("invalid-project"),
            home_dir_override: Some(PathBuf::from("relative-home")),
            agents: Some(vec![AgentPlatform::Omp]),
            token: "must-not-be-planned".to_string(), // ubs:ignore -- synthetic test credential.
            skip_hooks: true,
            ..SetupParams::default()
        };
        assert!(AgentPlatform::Omp.config_actions(&invalid).is_empty());
        let invalid_status = first_setup_status_file(&invalid);
        assert_eq!(
            invalid_status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );

        let home = tmp.path().join("home");
        let named_project = tmp.path().join("named-project");
        std::fs::create_dir_all(&named_project).unwrap();
        {
            let _home =
                EnvVarGuard::set(TEST_OMP_HOME_DIR_OVERRIDE_KEY, home.display().to_string());
            let _omp_profile = EnvVarGuard::set("OMP_PROFILE", "work");
            let _pi_profile = EnvVarGuard::unset("PI_PROFILE");
            let _config_dir = EnvVarGuard::set("PI_CONFIG_DIR", ".custom-omp");
            let _agent_dir = EnvVarGuard::set(
                "PI_CODING_AGENT_DIR",
                tmp.path().join("ignored-agent").display().to_string(),
            );
            let params = SetupParams {
                project_dir: named_project,
                agents: Some(vec![AgentPlatform::Omp]),
                token: "named-profile-token".to_string(), // ubs:ignore -- synthetic test credential.
                skip_hooks: true,
                ..SetupParams::default()
            };
            let results = run_setup(&params);
            assert!(
                results
                    .iter()
                    .flat_map(|result| &result.actions)
                    .all(|action| { !matches!(action.outcome, ActionOutcome::Failed(_)) })
            );
        }
        let named_authority = home.join(".custom-omp/profiles/work/agent/mcp.json");
        assert!(named_authority.is_file());
        assert!(!home.join(".omp/agent/mcp.json").exists());

        let custom_project = tmp.path().join("custom-agent-project");
        let custom_agent = tmp.path().join("custom-agent");
        std::fs::create_dir_all(&custom_project).unwrap();
        {
            let _home =
                EnvVarGuard::set(TEST_OMP_HOME_DIR_OVERRIDE_KEY, home.display().to_string());
            let _omp_profile = EnvVarGuard::unset("OMP_PROFILE");
            let _pi_profile = EnvVarGuard::unset("PI_PROFILE");
            let _config_dir = EnvVarGuard::unset("PI_CONFIG_DIR");
            let _agent_dir =
                EnvVarGuard::set("PI_CODING_AGENT_DIR", custom_agent.display().to_string());
            let params = SetupParams {
                project_dir: custom_project,
                agents: Some(vec![AgentPlatform::Omp]),
                token: "custom-agent-token".to_string(), // ubs:ignore -- synthetic test credential.
                skip_hooks: true,
                ..SetupParams::default()
            };
            let results = run_setup(&params);
            assert!(
                results
                    .iter()
                    .flat_map(|result| &result.actions)
                    .all(|action| { !matches!(action.outcome, ActionOutcome::Failed(_)) })
            );
        }
        assert!(custom_agent.join("mcp.json").is_file());
        assert!(!home.join(".omp/agent/mcp.json").exists());
    }

    #[test]
    fn check_status_project_only_honors_effective_omp_project_config_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_mcp = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(project_mcp.parent().unwrap()).unwrap();
        std::fs::write(
            &project_mcp,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}}}"#,
        )
        .unwrap();
        let user_settings = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/agent/config.yml");
        let project_settings = params.project_dir.join(".omp/config.yml");
        std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();

        let default_enabled = first_setup_status_file(&params);
        assert_eq!(
            default_enabled.drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );
        assert!(!default_enabled.omp_settings_config_drift);
        assert!(
            default_enabled
                .status_observations
                .iter()
                .any(|observation| {
                    observation.path == project_settings.display().to_string()
                        && !observation.exists
                })
        );

        std::fs::write(&user_settings, "mcp:\n  enableProjectConfig: false\n").unwrap();
        let user_disabled = first_setup_status_file(&params);
        assert_eq!(
            user_disabled.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled
        );
        assert!(user_disabled.omp_settings_config_drift);
        assert!(user_disabled.remediation.contains(
            "effective OMP setting mcp.enableProjectConfig=false from ~/.omp/agent/config.yml"
        ));
        assert!(!user_disabled.remediation.contains("--no-user-config"));

        std::fs::write(&project_settings, "mcp:\n  enableProjectConfig: true\n").unwrap();
        let project_override = first_setup_status_file(&params);
        assert!(
            project_override.drift_reasons.is_empty(),
            "project settings override the active profile's global setting"
        );

        std::fs::write(&project_settings, "mcp:\n  enableProjectConfig: false\n").unwrap();
        let project_disabled = first_setup_status_file(&params);
        assert_eq!(
            project_disabled.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled
        );
        assert!(project_disabled.remediation.contains(".omp/config.yml"));

        let first_overlay = tmp.path().join("first-overlay.yml");
        let second_overlay = tmp.path().join("second overlay.yml");
        std::fs::write(&first_overlay, "mcp:\n  enableProjectConfig: true\n").unwrap();
        std::fs::write(&second_overlay, "mcp:\n  enableProjectConfig: false\n").unwrap();
        params.omp_settings_overlay_paths = vec![first_overlay, second_overlay.clone()];
        let overlay_disabled = first_setup_status_file(&params);
        assert_eq!(
            overlay_disabled.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled
        );
        assert!(overlay_disabled.remediation.contains("second overlay.yml"));

        std::fs::write(&second_overlay, "mcp:\n  enableProjectConfig: true\n").unwrap();
        let final_overlay_override = first_setup_status_file(&params);
        assert!(
            final_overlay_override.drift_reasons.is_empty(),
            "later overlays override project and earlier overlay settings"
        );
    }

    #[test]
    fn check_status_omp_settings_fallback_profile_and_parse_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_mcp = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(project_mcp.parent().unwrap()).unwrap();
        std::fs::write(
            project_mcp,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}}}"#,
        )
        .unwrap();
        let home = params.home_dir_override.as_ref().unwrap();
        let default_settings = home.join(".omp/agent/config.yml");
        let active_user_mcp = home.join(".omp/profiles/work/agent/mcp.json");
        let preferred_settings = home.join(".omp/profiles/work/agent/config.yml");
        let fallback_settings = home.join(".omp/profiles/work/agent/config.yaml");
        std::fs::create_dir_all(default_settings.parent().unwrap()).unwrap();
        std::fs::create_dir_all(fallback_settings.parent().unwrap()).unwrap();
        std::fs::write(&default_settings, "mcp:\n  enableProjectConfig: true\n").unwrap();
        std::fs::write(&fallback_settings, "mcp:\n  enableProjectConfig: false\n").unwrap();
        params.omp_user_config_path_override = Some(active_user_mcp);

        let named_fallback = first_setup_status_file(&params);
        assert_eq!(
            named_fallback.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled
        );
        assert!(
            named_fallback
                .remediation
                .contains("~/.omp/profiles/work/agent/config.yaml")
        );

        std::fs::write(&preferred_settings, "mcp:\n  enableProjectConfig: true\n").unwrap();
        assert_eq!(
            first_setup_status_file(&params).drift_reasons,
            Vec::<ConfigDriftReason>::new()
        );

        std::fs::write(
            &preferred_settings,
            "defaults: &disabled\n  enableProjectConfig: false\nmcp:\n  <<: *disabled\n",
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled,
            "YAML merge keys must affect the same effective leaf as OMP's Bun YAML loader"
        );

        std::fs::write(&preferred_settings, "mcp: [\n").unwrap();
        let malformed = first_setup_status_file(&params);
        assert_eq!(
            malformed.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(malformed.omp_settings_config_drift);
        assert!(malformed.remediation.contains("config.yml"));

        std::fs::write(&preferred_settings, "mcp:\n  enableProjectConfig: true\n").unwrap();
        let missing_overlay = tmp.path().join("missing-overlay.yml");
        params.omp_settings_overlay_paths = vec![missing_overlay.clone()];
        let missing = first_setup_status_file(&params);
        assert_eq!(
            missing.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert!(
            missing
                .remediation
                .contains(&missing_overlay.display().to_string().replace('\\', "/"))
        );

        params.agents = Some(vec![AgentPlatform::Cline]);
        let non_omp = first_setup_status_file(&params);
        assert!(!non_omp.omp_settings_config_drift);
        assert!(
            !non_omp
                .status_observations
                .iter()
                .any(|observation| { observation.path == missing_overlay.display().to_string() })
        );
    }

    #[test]
    fn check_status_omp_legacy_user_settings_fail_closed_until_main_yaml_exists() {
        for legacy_name in ["settings.json", "agent.db"] {
            let tmp = setup_real_tempdir();
            let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
            write_healthy_omp_project_config(&params);
            let agent_dir = params
                .home_dir_override
                .as_ref()
                .unwrap()
                .join(".omp/agent");
            std::fs::create_dir_all(&agent_dir).unwrap();
            let legacy_settings = agent_dir.join("settings.json");
            let legacy_db = agent_dir.join("agent.db");
            let legacy_path = agent_dir.join(legacy_name);
            std::fs::write(&legacy_path, "legacy migration authority").unwrap();

            let status = first_setup_status_file(&params);

            assert_eq!(
                status.primary_drift_reason,
                ConfigDriftReason::UnsupportedConfig,
                "readable legacy authority {legacy_name} must fail closed when both main YAML files are absent"
            );
            assert!(status.remediation.contains(legacy_name));
            for path in [&legacy_settings, &legacy_db] {
                assert!(
                    status.status_observations.iter().any(|observation| {
                        observation.path == path.display().to_string()
                            && observation.exists == (path == &legacy_path)
                    }),
                    "both legacy migration inputs must be observed for a stable cache"
                );
                assert!(omp_settings_authority_paths(&params).contains(path));
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let agent_dir = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".omp/agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let legacy_settings = agent_dir.join("settings.json");
        let legacy_db = agent_dir.join("agent.db");
        std::fs::write(&legacy_settings, "legacy settings bytes").unwrap();
        std::fs::write(&legacy_db, "legacy database bytes").unwrap();
        std::fs::write(
            agent_dir.join("config.yml"),
            "mcp:\n  enableProjectConfig: true\n",
        )
        .unwrap();

        let status = first_setup_status_file(&params);

        assert!(
            status.drift_reasons.is_empty(),
            "an existing main YAML file suppresses legacy migration inputs"
        );
        for path in [&legacy_settings, &legacy_db] {
            assert!(
                !status
                    .status_observations
                    .iter()
                    .any(|observation| observation.path == path.display().to_string())
            );
            assert!(!omp_settings_authority_paths(&params).contains(path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_status_omp_foreign_settings_symlink_fails_closed_instead_of_skipping() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        write_healthy_omp_project_config(&params);
        let codex = params.project_dir.join(".codex/config.toml");
        let cursor = params.project_dir.join(".cursor/settings.json");
        let target = tmp.path().join("readable-cursor-settings.json");
        std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(&codex, "[mcp]\nenableProjectConfig = false\n").unwrap();
        std::fs::write(&target, r#"{"mcp":{"enableProjectConfig":true}}"#).unwrap();
        symlink(&target, &cursor).unwrap();

        let status = first_setup_status_file(&params);

        assert_eq!(
            status.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig,
            "an unreadable/unsafe provider authority is not a skippable parse failure"
        );
        assert!(status.remediation.contains(".cursor/settings.json"));
        assert!(status.status_observations.iter().any(|observation| {
            observation.path == cursor.display().to_string()
                && observation.exists
                && observation.content_sha256.is_none()
        }));
    }

    #[test]
    fn check_status_omp_honors_every_project_settings_provider_format() {
        let cases = [
            (
                ".omp/settings.json",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
            (".omp/config.yml", "mcp:\n  enableProjectConfig: false\n"),
            (
                ".claude/settings.json",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
            (".codex/config.toml", "[mcp]\nenableProjectConfig = false\n"),
            (
                ".gemini/settings.json",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
            (
                "opencode.json",
                "{\n  // JSONC is accepted even with a .json name\n  \"mcp\": {\"enableProjectConfig\": false,},\n}\n",
            ),
            ("opencode.jsonc", r#"{"mcp":{"enableProjectConfig":false}}"#),
            (
                ".opencode/opencode.json",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
            (
                ".opencode/opencode.jsonc",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
            (
                ".cursor/settings.json",
                r#"{"mcp":{"enableProjectConfig":false}}"#,
            ),
        ];

        for (relative_path, settings) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
            let project_mcp = params.project_dir.join(".omp/mcp.json");
            std::fs::create_dir_all(project_mcp.parent().unwrap()).unwrap();
            std::fs::write(
                project_mcp,
                r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}}}"#,
            )
            .unwrap();
            let source = params.project_dir.join(relative_path);
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(&source, settings).unwrap();

            let status = first_setup_status_file(&params);
            assert_eq!(
                status.primary_drift_reason,
                ConfigDriftReason::ProjectConfigDisabled,
                "provider source {relative_path} must govern the effective OMP setting"
            );
            assert!(status.omp_settings_config_drift);
            assert!(status.remediation.contains(relative_path));
            assert!(status.status_observations.iter().any(|observation| {
                observation.path == source.display().to_string() && observation.exists
            }));
        }
    }

    #[test]
    fn check_status_omp_project_provider_precedence_and_invalid_skip_match_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let project_mcp = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(project_mcp.parent().unwrap()).unwrap();
        std::fs::write(
            project_mcp,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}}}"#,
        )
        .unwrap();
        let native_legacy = params.project_dir.join(".omp/settings.json");
        let native_yaml = params.project_dir.join(".omp/config.yml");
        let codex = params.project_dir.join(".codex/config.toml");
        let cursor = params.project_dir.join(".cursor/settings.json");
        for path in [&native_legacy, &native_yaml, &codex, &cursor] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::write(&native_legacy, r#"{"mcp":{"enableProjectConfig":false}}"#).unwrap();
        std::fs::write(&native_yaml, "mcp:\n  enableProjectConfig: true\n").unwrap();
        std::fs::write(&codex, "[mcp]\nenableProjectConfig = false\n").unwrap();
        std::fs::write(&cursor, r#"{"mcp":{"enableProjectConfig":true}}"#).unwrap();

        let cursor_wins = first_setup_status_file(&params);
        assert!(
            cursor_wins.drift_reasons.is_empty(),
            "lower-priority providers are merged later, so Cursor overrides Codex and native settings"
        );

        std::fs::write(&cursor, "not json").unwrap();
        let invalid_cursor_is_skipped = first_setup_status_file(&params);
        assert_eq!(
            invalid_cursor_is_skipped.primary_drift_reason,
            ConfigDriftReason::ProjectConfigDisabled,
            "foreign-provider parse failures are warned and skipped, exposing the prior Codex value"
        );
        assert!(
            invalid_cursor_is_skipped
                .remediation
                .contains(".codex/config.toml")
        );

        let opencode = params.project_dir.join("opencode.jsonc");
        std::fs::write(
            &opencode,
            concat!(
                r#"{"mcp":{"enableProjectConfig":"{"#,
                "env:OMP_PROJECT_CONFIG",
                r#"}"}}"#
            ),
        )
        .unwrap();
        let dynamic_authority = first_setup_status_file(&params);
        assert_eq!(
            dynamic_authority.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig,
            "a dynamic OpenCode value that can change project-source authority must fail closed rather than enter the cache"
        );

        std::fs::write(
            &opencode,
            concat!(
                r#"{"apiKey":"{"#,
                "env:UNRELATED_KEY",
                r#"}","mcp":{"enableProjectConfig":true}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            first_setup_status_file(&params).primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig,
            "even currently unrelated substitutions can change parsed structure and must not enter the cache without dependency fingerprints"
        );

        std::fs::write(
            &opencode,
            r#"{"apiKey":"literal","mcp":{"enableProjectConfig":true}}"#,
        )
        .unwrap();
        let overlay = tmp.path().join("overlay.yml");
        std::fs::write(&overlay, "mcp:\n  enableProjectConfig: true\n").unwrap();
        params.omp_settings_overlay_paths = vec![overlay];
        assert!(
            first_setup_status_file(&params).drift_reasons.is_empty(),
            "PI_CONFIG_FILES overlays merge after every project provider"
        );
    }

    #[test]
    fn setup_status_remediation_shell_quotes_untrusted_arguments() {
        let temp = setup_real_tempdir();
        let home = temp.path().join("home");
        let params = SetupParams {
            host: "host;$(touch bad)".to_string(),
            path: "/mcp path/$HOME/'".to_string(),
            project_dir: home.join("project dir/$(touch bad)'"),
            home_dir_override: Some(home),
            agents: Some(vec![AgentPlatform::Omp]),
            skip_user_config: true,
            skip_hooks: true,
            ..SetupParams::default()
        };
        let action = AgentPlatform::Omp
            .config_actions(&params)
            .into_iter()
            .next()
            .expect("OMP project config action");
        let args = setup_status_command_args(&action, &params, true);
        let quoted_host = shell_quote_status_arg(&params.host);
        let quoted_path = shell_quote_status_arg(&params.path);
        let quoted_project = shell_quote_status_path("~/project dir/$(touch bad)'");

        assert_eq!(quoted_host, "'host;$(touch bad)'");
        assert_eq!(quoted_path, "'/mcp path/$HOME/'\"'\"''");
        assert_eq!(quoted_project, "~/'project dir/$(touch bad)'\"'\"''");
        assert!(args.contains(&format!("--host {quoted_host} ")));
        assert!(args.contains(&format!("--path {quoted_path} ")));
        assert!(args.contains(&format!("--project-dir {quoted_project} ")));
        assert!(args.ends_with("--no-user-config --no-hooks"));
        assert_eq!(shell_quote_status_path("~"), "~");
        assert_eq!(shell_quote_status_path("~/safe/path"), "~/safe/path");
    }

    #[test]
    fn check_status_rejects_legacy_only_omp_container() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "servers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"}
    }
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);
        assert!(!file.has_server_entry);
        assert!(!file.url_matches);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::MissingServerEntry
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::MissingServerEntry)
        );
    }

    #[test]
    fn check_status_requires_the_canonical_omp_native_server_name() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "mcpServers": {
    "agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true
    }
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);
        assert!(file.has_server_entry && file.url_matches);
        assert_eq!(file.entry_locations, vec!["mcpServers.agent-mail"]);
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::UnsupportedConfig),
            "historical alias must remain migration input, not healthy authority"
        );
    }

    #[test]
    fn check_status_reports_omp_native_and_legacy_alias_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true
    },
    "agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true
    }
  },
  "servers": {
    "agent-mail": {"command": "stale"}
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);
        assert_eq!(
            file.entry_locations,
            vec!["mcpServers.mcp-agent-mail", "mcpServers.agent-mail"]
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries)
        );
    }

    #[test]
    fn check_status_uses_only_omp_native_entry_for_url_and_auth_health() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:9999/wrong/",
      "headers": {"Authorization": "Bearer stale"},
      "enabled": true
    }
  },
  "servers": {
    "mcp_agent_mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"}
    }
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);
        assert!(
            !file.url_matches,
            "ignored legacy entry must not satisfy URL health"
        );
        assert_eq!(
            file.actual_url.as_deref(),
            Some("http://127.0.0.1:9999/wrong/")
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::DuplicateServerEntries)
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::StaleHttpPath)
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::WrongBearerHeader)
        );
        assert_eq!(
            file.current_entry
                .as_ref()
                .and_then(|entry| entry.get("container"))
                .and_then(Value::as_str),
            Some("mcpServers")
        );
    }

    #[test]
    fn check_status_omp_requires_expected_live_http_transport() {
        let cases = [
            (
                "inferred HTTP",
                r#"{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                false,
                true,
            ),
            (
                "explicit HTTP",
                r#"{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                false,
                true,
            ),
            (
                "unknown URL transport",
                r#"{"type":"future-http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                true,
                true,
            ),
            (
                "stdio with URL",
                r#"{"type":"stdio","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                true,
                true,
            ),
            (
                "SSE with URL",
                r#"{"type":"sse","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                true,
                true,
            ),
            (
                "non-string transport",
                r#"{"type":7,"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                true,
                true,
            ),
            (
                "non-string URL",
                r#"{"type":"http","url":7,"headers":{"Authorization":"Bearer tok"},"enabled":true}"#,
                true,
                false,
            ),
        ];

        for (label, entry, expect_unsupported, expect_url_match) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
            let config = params.project_dir.join(".omp/mcp.json");
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(
                config,
                format!(r#"{{"mcpServers":{{"mcp-agent-mail":{entry}}}}}"#),
            )
            .unwrap();

            let file = first_setup_status_file(&params);

            assert_eq!(file.url_matches, expect_url_match, "{label}");
            assert_eq!(
                file.drift_reasons
                    .contains(&ConfigDriftReason::UnsupportedConfig),
                expect_unsupported,
                "{label} must reflect the transport OMP will actually open"
            );
            if !expect_unsupported {
                assert!(file.drift_reasons.is_empty(), "{label}");
            }
        }
    }

    #[test]
    fn check_status_omp_rejects_duplicate_case_insensitive_authorization_headers() {
        let cases = [
            r#""Authorization":"Bearer tok","authorization":"Bearer stale""#,
            r#""authorization":"Bearer stale","Authorization":"Bearer tok""#,
            r#""Authorization":"Bearer tok","authorization":7"#,
        ];

        for headers in cases {
            let tmp = tempfile::tempdir().unwrap();
            let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
            let config = params.project_dir.join(".omp/mcp.json");
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(
                config,
                format!(
                    r#"{{"mcpServers":{{"mcp-agent-mail":{{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{{{headers}}},"enabled":true}}}}}}"#
                ),
            )
            .unwrap();

            let file = first_setup_status_file(&params);

            assert!(file.url_matches);
            assert_eq!(
                file.primary_drift_reason,
                ConfigDriftReason::WrongBearerHeader
            );
            assert!(
                file.drift_reasons
                    .contains(&ConfigDriftReason::WrongBearerHeader)
            );
            let serialized = serde_json::to_string(&file).unwrap();
            assert!(!serialized.contains("Bearer tok"));
            assert!(!serialized.contains("Bearer stale"));
        }
    }

    #[test]
    fn check_status_reports_omp_oauth_override_even_when_bearer_matches() {
        let tmp = setup_real_tempdir();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Omp);
        let config = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            r#"{
  "mcpServers": {
    "mcp-agent-mail": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp/",
      "headers": {"Authorization": "Bearer tok"},
      "enabled": true,
      "auth": {"type": "oauth", "credentialId": "stale-credential"},
      "oauth": {"clientId": "stale-client"}
    }
  }
}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);

        assert!(file.url_matches);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::WrongBearerHeader
        );
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::WrongBearerHeader),
            "OMP OAuth metadata can replace a matching file bearer at runtime"
        );
    }

    #[test]
    fn check_status_reports_legacy_stdio_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        std::fs::write(
            params.project_dir.join("cline.mcp.json"),
            r#"{"mcpServers":{"mcp-agent-mail":{"command":"mcp-agent-mail","args":[],"transport":"stdio"}}}"#,
        )
        .unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(file.primary_drift_reason, ConfigDriftReason::LegacyStdio);
        assert!(file.drift_reasons.contains(&ConfigDriftReason::LegacyStdio));
        assert!(!file.url_matches);
        assert!(file.remediation.contains("am setup run --dry-run"));
        assert!(file.remediation.contains("am setup run --yes"));
    }

    #[test]
    fn check_status_reports_stale_http_path_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        std::fs::write(
            params.project_dir.join("cline.mcp.json"),
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/api/","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(file.primary_drift_reason, ConfigDriftReason::StaleHttpPath);
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::StaleHttpPath)
        );
        assert_eq!(
            file.actual_url.as_deref(),
            Some("http://127.0.0.1:8765/api/")
        );
    }

    #[test]
    fn check_status_reports_wrong_bearer_header_drift_with_redacted_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        std::fs::write(
            params.project_dir.join("cline.mcp.json"),
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer wrong"}}}}"#,
        )
        .unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::WrongBearerHeader
        );
        assert_eq!(file.risk, ConfigDriftRisk::High);
        let serialized = serde_json::to_string(&file).unwrap();
        assert!(serialized.contains("Bearer <redacted>"));
        assert!(!serialized.contains("Bearer wrong"));
        assert!(!serialized.contains("Bearer tok"));
    }

    #[test]
    fn check_status_reports_unexpected_bearer_header_in_no_auth_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let mut params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        params.token.clear();
        std::fs::write(
            params.project_dir.join("cline.mcp.json"),
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"authorization":"Bearer stale"}}}}"#,
        )
        .unwrap();

        let file = first_setup_status_file(&params);

        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::WrongBearerHeader
        );
        assert!(file.url_matches);
        let serialized = serde_json::to_string(&file).unwrap();
        assert!(serialized.contains("Bearer <redacted>"));
        assert!(!serialized.contains("Bearer stale"));
    }

    #[test]
    fn check_status_reports_duplicate_server_entries_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        std::fs::write(
            params.project_dir.join("cline.mcp.json"),
            r#"{"mcpServers":{"mcp-agent-mail":{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}},"mcp_agent_mail":{"url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"}}}}"#,
        )
        .unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::DuplicateServerEntries
        );
        assert_eq!(file.entry_locations.len(), 2);
    }

    #[test]
    fn setup_normalizes_quoted_toml_server_name_alias() {
        let merged = merge_toml_section(
            Some(
                "[mcp_servers.\"mcp-agent-mail\"]\n\
                 url = \"http://127.0.0.1:8765/api/\"\n\
                 startup_timeout_sec = 5\n",
            ),
            "[mcp_servers.mcp_agent_mail]",
            &[
                (
                    "url".to_string(),
                    "\"http://127.0.0.1:8765/mcp/\"".to_string(),
                ),
                ("startup_timeout_sec".to_string(), "15".to_string()),
            ],
        )
        .unwrap();

        assert!(merged.contains("[mcp_servers.mcp_agent_mail]"));
        assert!(!merged.contains("mcp-agent-mail"));
        assert!(merged.contains("url = \"http://127.0.0.1:8765/mcp/\""));
        assert!(merged.contains("startup_timeout_sec = 15"));
    }

    #[test]
    fn setup_toml_http_migration_removes_stale_transport_and_auth_keys() {
        let merged = merge_toml_section(
            Some(
                "[mcp_servers.mcp_agent_mail]\n\
                 command = \"mcp-agent-mail\"\n\
                 args = [\"serve\"]\n\
                 cwd = \"/stale\"\n\
                 env = { TOKEN = \"stale\" }\n\
                 transport = \"stdio\"\n\
                 http_headers = { Authorization = \"Bearer stale\" }\n\
                 env_http_headers = { Authorization = \"TOKEN_ENV\" }\n\
                 bearer_token_env_var = \"TOKEN_ENV\"\n\
                 tool_timeout_sec = 45\n",
            ),
            "[mcp_servers.mcp_agent_mail]",
            &[
                (
                    "url".to_string(),
                    "\"http://127.0.0.1:8765/mcp/\"".to_string(),
                ),
                ("startup_timeout_sec".to_string(), "30".to_string()),
            ],
        )
        .unwrap();

        for stale_key in [
            "command",
            "args",
            "cwd",
            "env",
            "transport",
            "http_headers",
            "env_http_headers",
            "bearer_token_env_var",
        ] {
            assert!(
                !merged.lines().any(|line| {
                    line.split_once('=')
                        .is_some_and(|(key, _)| key.trim() == stale_key)
                }),
                "stale setup-owned key remained: {stale_key}\n{merged}"
            );
        }
        assert!(merged.contains("url = \"http://127.0.0.1:8765/mcp/\""));
        assert!(merged.contains("startup_timeout_sec = 30"));
        assert!(merged.contains("tool_timeout_sec = 45"));
    }

    #[test]
    fn setup_coalesces_both_toml_server_name_aliases_without_duplicate_table_headers() {
        let merged = merge_toml_section(
            Some(
                "[mcp_servers.mcp_agent_mail]\n\
                 url = \"http://127.0.0.1:8765/old/\"\n\
                 custom_setting = \"keep-first\"\n\
                 \n\
                 [mcp_servers.\"mcp-agent-mail\"]\n\
                 url = \"http://127.0.0.1:8765/stale/\"\n\
                 custom_setting = \"drop-duplicate\"\n\
                 \n\
                 [other]\n\
                 enabled = true\n",
            ),
            "[mcp_servers.mcp_agent_mail]",
            &[
                (
                    "url".to_string(),
                    "\"http://127.0.0.1:8765/mcp/\"".to_string(),
                ),
                ("startup_timeout_sec".to_string(), "15".to_string()),
            ],
        )
        .unwrap();

        // TOML rejects a table header when the same table was already
        // declared. One canonical header proves setup did not emit the invalid
        // duplicate-table form that prompted this regression.
        assert_eq!(
            merged.matches("[mcp_servers.mcp_agent_mail]").count(),
            1,
            "only the canonical table header may remain"
        );
        assert!(!merged.contains("[mcp_servers.\"mcp-agent-mail\"]"));
        let sections = collect_toml_server_sections(&merged);
        assert_eq!(sections.len(), 1, "setup status must find one server entry");
        let canonical = &sections[0];
        assert_eq!(canonical.url.as_deref(), Some("http://127.0.0.1:8765/mcp/"));
        assert_eq!(canonical.startup_timeout, Some(15));
        assert!(merged.contains("custom_setting = \"keep-first\""));
        assert!(!merged.contains("custom_setting = \"drop-duplicate\""));
        assert!(merged.contains("[other]\nenabled = true"));
    }

    /// Codex re-serializes every server entry through its own TOML writer on
    /// `codex mcp add`/`remove`, turning `http_headers = { ... }` into a
    /// standard sub-table. Setup must replace that sub-table instead of
    /// leaving it behind next to a fresh inline key (GH #328).
    const CODEX_RESERIALIZED_CONFIG: &str = "\
[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/mcp/\"
startup_timeout_sec = 30

[mcp_servers.mcp_agent_mail.http_headers]
Authorization = \"Bearer scratch\"

[mcp_servers.mcp_agent_mail.tools.send_message]
approval = \"never\"

[mcp_servers.context7]
command = \"true\"
";

    fn codex_http_key_values(token: &str) -> Vec<(String, String)> {
        vec![
            (
                "url".to_string(),
                "\"http://127.0.0.1:8766/mcp/\"".to_string(),
            ),
            ("startup_timeout_sec".to_string(), "30".to_string()),
            (
                "http_headers".to_string(),
                format!("{{ Authorization = \"Bearer {token}\" }}"),
            ),
        ]
    }

    fn count_toml_key(merged: &str, key: &str) -> usize {
        merged
            .lines()
            .filter(|line| {
                let line = line.trim();
                line.split_once('=')
                    .is_some_and(|(lhs, _)| lhs.trim() == key)
                    || line.ends_with(&format!(".{key}]"))
            })
            .count()
    }

    #[test]
    fn setup_replaces_codex_sub_table_http_headers_without_duplicate_keys() {
        let merged = merge_toml_section(
            Some(CODEX_RESERIALIZED_CONFIG),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("rotated"),
        )
        .unwrap();

        let parsed: toml::Value = toml::from_str(&merged)
            .unwrap_or_else(|error| panic!("merged config must parse: {error}\n{merged}"));
        let entry = &parsed["mcp_servers"]["mcp_agent_mail"];
        assert_eq!(
            entry["http_headers"]["Authorization"].as_str(),
            Some("Bearer rotated")
        );
        assert_eq!(entry["url"].as_str(), Some("http://127.0.0.1:8766/mcp/"));
        assert_eq!(entry["startup_timeout_sec"].as_integer(), Some(30));
        assert_eq!(
            count_toml_key(&merged, "http_headers"),
            1,
            "exactly one http_headers definition may remain\n{merged}"
        );
        assert!(!merged.contains("Bearer scratch"), "{merged}");
        // Unmanaged descendants and unrelated servers survive untouched.
        assert_eq!(
            entry["tools"]["send_message"]["approval"].as_str(),
            Some("never")
        );
        assert_eq!(
            parsed["mcp_servers"]["context7"]["command"].as_str(),
            Some("true")
        );

        let sections = collect_toml_server_sections(&merged);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].authorization.as_deref(), Some("Bearer rotated"));
    }

    #[test]
    fn setup_repairs_document_with_duplicated_http_headers_definition() {
        // The exact shape an earlier setup wrote in GH #328: a sub-table left
        // at its old position plus a fresh inline key. Codex refuses to load
        // this file, and toml_edit refuses to parse it, so the line-oriented
        // fallback has to converge on a valid document.
        let corrupted = "\
[mcp_servers.mcp_agent_mail.http_headers]
Authorization = \"Bearer scratch\"

[mcp_servers.context7]
command = \"true\"

[mcp_servers.mcp_agent_mail]

url = \"http://127.0.0.1:8766/mcp/\"
startup_timeout_sec = 30
http_headers = { Authorization = \"Bearer scratch\" }
";
        assert!(toml::from_str::<toml::Value>(corrupted).is_err());

        let merged = merge_toml_section(
            Some(corrupted),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("scratch"),
        )
        .unwrap();

        let parsed: toml::Value = toml::from_str(&merged)
            .unwrap_or_else(|error| panic!("repaired config must parse: {error}\n{merged}"));
        assert_eq!(
            parsed["mcp_servers"]["mcp_agent_mail"]["http_headers"]["Authorization"].as_str(),
            Some("Bearer scratch")
        );
        assert_eq!(
            parsed["mcp_servers"]["context7"]["command"].as_str(),
            Some("true")
        );
        assert_eq!(count_toml_key(&merged, "http_headers"), 1, "{merged}");
    }

    #[test]
    fn setup_line_fallback_keeps_unmanaged_descendant_tables_and_drops_alias_headers() {
        // Unparseable input (duplicate key in an unrelated table) forces the
        // fallback; it must still keep `tools.*` and fold the alias spelling.
        let corrupted = "\
[other]
enabled = true

[mcp_servers.\"mcp-agent-mail\"]
url = \"http://127.0.0.1:8766/old/\"
url = \"http://127.0.0.1:8766/older/\"
custom_setting = \"keep\"

[mcp_servers.\"mcp-agent-mail\".http_headers]
Authorization = \"Bearer stale\"

[mcp_servers.\"mcp-agent-mail\".tools.send_message]
approval = \"never\"
";
        assert!(toml::from_str::<toml::Value>(corrupted).is_err());

        let merged = merge_toml_section(
            Some(corrupted),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();

        assert!(!merged.contains("mcp-agent-mail"), "{merged}");
        assert!(!merged.contains("Bearer stale"), "{merged}");
        assert!(merged.contains("custom_setting = \"keep\""), "{merged}");
        assert!(
            merged
                .contains("[mcp_servers.mcp_agent_mail.tools.send_message]\napproval = \"never\""),
            "{merged}"
        );
        assert_eq!(count_toml_key(&merged, "http_headers"), 1, "{merged}");
        assert!(merged.contains("[other]\nenabled = true"), "{merged}");
        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["mcp_agent_mail"]["url"].as_str(),
            Some("http://127.0.0.1:8766/mcp/")
        );
    }

    #[test]
    fn setup_refuses_to_rewrite_config_corrupt_outside_its_section() {
        let corrupted = "\
[other]
enabled = true
enabled = false

[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/old/\"
";
        let error = merge_toml_section(
            Some(corrupted),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("not valid TOML"), "{message}");
        assert!(message.contains("duplicate key"), "{message}");
    }

    #[test]
    fn setup_toml_refusal_never_echoes_existing_or_generated_credentials() {
        let existing_secret = generate_token().unwrap();
        let replacement = generate_token().unwrap();
        let corrupted = format!(
            "[other]\n\
             http_headers = {{ Authorization = \"Bearer {existing_secret}\" }}\n\
             http_headers = {{ Authorization = \"Bearer {existing_secret}\" }}\n"
        );
        let error = merge_toml_section(
            Some(&corrupted),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values(&replacement),
        )
        .expect_err("unmanaged duplicate keys must still refuse publication");
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(message.contains("not valid TOML"), "{message}");
            assert!(message.contains("duplicate key"), "{message}");
            assert!(message.contains("bytes "), "{message}");
            assert!(!message.contains(&existing_secret), "{message}");
            assert!(!message.contains(&replacement), "{message}");
        }

        let generated_secret = generate_token().unwrap();
        let invalid_value =
            format!("{{ Authorization = \"Bearer {generated_secret}\", invalid = }}");
        let error = merge_toml_section(
            Some("[other]\nenabled = true\n"),
            "[mcp_servers.mcp_agent_mail]",
            &[("http_headers".to_string(), invalid_value)],
        )
        .expect_err("invalid generated TOML must still refuse publication");
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(message.contains("merged TOML does not parse"), "{message}");
            assert!(message.contains("bytes "), "{message}");
            assert!(!message.contains(&generated_secret), "{message}");
        }
    }

    #[test]
    fn setup_replaces_dotted_key_http_headers() {
        let merged = merge_toml_section(
            Some(
                "[mcp_servers.mcp_agent_mail]\n\
                 url = \"http://127.0.0.1:8766/mcp/\"\n\
                 http_headers.Authorization = \"Bearer stale\"\n\
                 http_headers.X-Extra = \"keep-me-not\"\n",
            ),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();

        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        let headers = parsed["mcp_servers"]["mcp_agent_mail"]["http_headers"]
            .as_table()
            .unwrap();
        assert_eq!(headers.len(), 1, "{merged}");
        assert_eq!(headers["Authorization"].as_str(), Some("Bearer fresh"));
    }

    #[test]
    fn setup_structural_merge_preserves_comments_and_unrelated_layout() {
        let existing = "\
# global settings
model = \"gpt-5\" # keep this comment

[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/old/\" # stale
tool_timeout_sec = 45

[projects.\"/tmp/x\"]
trust_level = \"trusted\"
";
        let merged = merge_toml_section(
            Some(existing),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();

        assert!(merged.starts_with("# global settings\nmodel = \"gpt-5\" # keep this comment\n"));
        assert!(
            merged.contains("[projects.\"/tmp/x\"]\ntrust_level = \"trusted\""),
            "{merged}"
        );
        assert!(merged.contains("tool_timeout_sec = 45"), "{merged}");
        assert!(!merged.contains("/old/"), "{merged}");
        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["mcp_agent_mail"]["url"].as_str(),
            Some("http://127.0.0.1:8766/mcp/")
        );
    }

    #[test]
    fn setup_creates_server_table_when_only_other_servers_exist() {
        let merged = merge_toml_section(
            Some("[mcp_servers.context7]\ncommand = \"true\"\n"),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();
        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["context7"]["command"].as_str(),
            Some("true")
        );
        assert_eq!(
            parsed["mcp_servers"]["mcp_agent_mail"]["http_headers"]["Authorization"].as_str(),
            Some("Bearer fresh")
        );
        assert_eq!(
            merged.matches("[mcp_servers.mcp_agent_mail]").count(),
            1,
            "{merged}"
        );
    }

    #[test]
    fn setup_appends_server_table_to_document_without_mcp_servers() {
        let merged = merge_toml_section(
            Some("model = \"gpt-5\"\n\n[projects.\"/tmp/x\"]\ntrust_level = \"trusted\"\n"),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();
        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        assert_eq!(parsed["model"].as_str(), Some("gpt-5"));
        assert_eq!(
            parsed["projects"]["/tmp/x"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            parsed["mcp_servers"]["mcp_agent_mail"]["url"].as_str(),
            Some("http://127.0.0.1:8766/mcp/")
        );
        assert_eq!(
            merged.matches("[mcp_servers.mcp_agent_mail]").count(),
            1,
            "{merged}"
        );
        assert!(!merged.contains("[mcp_servers]\n"), "{merged}");
        let sections = collect_toml_server_sections(&merged);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].authorization.as_deref(), Some("Bearer fresh"));
    }

    #[test]
    fn setup_replaces_root_level_dotted_server_keys() {
        let merged = merge_toml_section(
            Some(
                "mcp_servers.mcp_agent_mail.url = \"http://127.0.0.1:8766/old/\"\n\
                 mcp_servers.mcp_agent_mail.http_headers = { Authorization = \"Bearer stale\" }\n\
                 mcp_servers.mcp_agent_mail.tool_timeout_sec = 45\n",
            ),
            "[mcp_servers.mcp_agent_mail]",
            &codex_http_key_values("fresh"),
        )
        .unwrap();
        let parsed: toml::Value = toml::from_str(&merged).unwrap();
        let entry = &parsed["mcp_servers"]["mcp_agent_mail"];
        assert_eq!(entry["url"].as_str(), Some("http://127.0.0.1:8766/mcp/"));
        assert_eq!(
            entry["http_headers"]["Authorization"].as_str(),
            Some("Bearer fresh")
        );
        assert_eq!(entry["tool_timeout_sec"].as_integer(), Some(45));
        assert!(!merged.contains("stale"), "{merged}");
    }

    #[test]
    fn setup_status_reads_codex_sub_table_http_headers_without_drift() {
        let analysis = analyze_toml_config_content(
            CODEX_RESERIALIZED_CONFIG,
            "http://127.0.0.1:8766/mcp/",
            Some("Bearer scratch"),
            Some(30),
            None,
        );
        assert!(analysis.has_server_entry);
        assert!(analysis.url_matches);
        assert!(
            analysis.drift_reasons.is_empty(),
            "Codex's own serialization must not read as drift: {:?}",
            analysis.drift_reasons
        );
        assert_eq!(analysis.entry_locations, vec!["mcp_servers.mcp_agent_mail"]);
        let entry = analysis.current_entry.unwrap();
        assert_eq!(
            entry["entry"]["http_headers"]["Authorization"].as_str(),
            Some("Bearer <redacted>")
        );
    }

    #[test]
    fn setup_status_adopts_sub_table_declared_before_its_parent_header() {
        let content = "\
[mcp_servers.mcp_agent_mail.http_headers]
Authorization = \"Bearer scratch\"

[mcp_servers.context7]
command = \"true\"

[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/mcp/\"
startup_timeout_sec = 30
";
        let sections = collect_toml_server_sections(content);
        assert_eq!(sections.len(), 1, "{sections:?}");
        assert_eq!(sections[0].authorization.as_deref(), Some("Bearer scratch"));
        assert_eq!(
            sections[0].url.as_deref(),
            Some("http://127.0.0.1:8766/mcp/")
        );
        assert_eq!(sections[0].startup_timeout, Some(30));
    }

    #[test]
    fn setup_status_still_reports_repeated_server_headers_as_duplicates() {
        let content = "\
[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/mcp/\"

[mcp_servers.mcp_agent_mail]
url = \"http://127.0.0.1:8766/other/\"
";
        let sections = collect_toml_server_sections(content);
        assert_eq!(sections.len(), 2, "{sections:?}");
    }

    #[test]
    fn check_status_reports_unsupported_config_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Cline);
        std::fs::write(params.project_dir.join("cline.mcp.json"), "not json").unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::UnsupportedConfig
        );
        assert_eq!(file.risk, ConfigDriftRisk::High);
        assert!(file.remediation.starts_with("inspect unsupported config"));
    }

    #[test]
    fn check_status_reports_wrong_codex_timeout_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let params = setup_status_test_params(tmp.path(), AgentPlatform::Codex);
        let codex_config = params
            .home_dir_override
            .as_ref()
            .unwrap()
            .join(".codex")
            .join("config.toml");
        std::fs::create_dir_all(codex_config.parent().unwrap()).unwrap();
        std::fs::write(
            codex_config,
            r#"[mcp_servers.mcp_agent_mail]
url = "http://127.0.0.1:8765/mcp/"
startup_timeout_sec = 5
http_headers = { Authorization = "Bearer tok" }
"#,
        )
        .unwrap();
        let file = first_setup_status_file(&params);
        assert_eq!(
            file.primary_drift_reason,
            ConfigDriftReason::WrongStartupTimeout
        );
        assert_eq!(file.risk, ConfigDriftRisk::Low);
        assert!(
            file.drift_reasons
                .contains(&ConfigDriftReason::WrongStartupTimeout)
        );
    }

    fn setup_status_test_params(root: &Path, platform: AgentPlatform) -> SetupParams {
        let project_dir = root.join("project");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        SetupParams {
            token: "tok".into(),
            project_dir,
            home_dir_override: Some(home_dir),
            agents: Some(vec![platform]),
            skip_user_config: true,
            skip_hooks: true,
            ..Default::default()
        }
    }

    fn write_healthy_omp_project_config(params: &SetupParams) {
        let path = params.project_dir.join(".omp/mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            r#"{"mcpServers":{"mcp-agent-mail":{"type":"http","url":"http://127.0.0.1:8765/mcp/","headers":{"Authorization":"Bearer tok"},"enabled":true}}}"#,
        )
        .unwrap();
    }

    fn first_setup_status_file(params: &SetupParams) -> ConfigFileStatus {
        let mut statuses = check_status(params);
        let status = statuses.pop().unwrap();
        status.config_files.into_iter().next().unwrap()
    }

    #[test]
    fn setup_error_display() {
        let io_err = SetupError::Io(std::io::Error::other("disk full"));
        assert!(io_err.to_string().contains("disk full"));

        let json_err: serde_json::Error = serde_json::from_str::<i32>("bad").unwrap_err();
        let json_setup_err = SetupError::Json(json_err);
        assert!(json_setup_err.to_string().contains("json parse error"));

        assert_eq!(
            SetupError::NotJsonObject.to_string(),
            "expected JSON object at top level or servers key"
        );

        assert!(
            SetupError::UnknownPlatform("foo".into())
                .to_string()
                .contains("foo")
        );

        assert_eq!(SetupError::Other("oops".into()).to_string(), "oops");
    }

    #[test]
    fn agent_platform_serde_roundtrip() {
        for &p in AgentPlatform::ALL {
            let json = serde_json::to_string(&p).unwrap();
            let back: AgentPlatform = serde_json::from_str(&json).unwrap();
            assert_eq!(back, p, "serde roundtrip failed for {json}");
        }
    }

    #[test]
    fn agent_platform_serde_kebab_case() {
        assert_eq!(
            serde_json::to_string(&AgentPlatform::GithubCopilot).unwrap(),
            "\"github-copilot\""
        );
        assert_eq!(
            serde_json::to_string(&AgentPlatform::FactoryDroid).unwrap(),
            "\"factory-droid\""
        );
        assert_eq!(
            serde_json::to_string(&AgentPlatform::OpenCode).unwrap(),
            "\"open-code\""
        );
        assert_eq!(
            serde_json::to_string(&AgentPlatform::Omp).unwrap(),
            "\"omp\""
        );
    }

    // ── Sender identity verification helpers (issue #42) ─────────────

    #[test]
    fn generate_registration_token_is_43_chars_base64url() {
        let token = generate_registration_token().expect("token generation should succeed");
        // 32 bytes => ceil(32*4/3) = 43 chars without padding
        assert_eq!(token.len(), 43);
        // Only base64url characters (no +, /, or =)
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn generate_registration_token_unique() {
        let a = generate_registration_token().expect("first token generation should succeed");
        let b = generate_registration_token().expect("second token generation should succeed");
        assert_ne!(a, b, "two consecutive tokens must differ");
    }

    #[test]
    fn generate_registration_token_reports_rng_failure() {
        let _guard = RandomFailureGuard::enable();
        let error = generate_registration_token().expect_err("rng failure should surface");
        assert!(error.to_string().contains("CSPRNG failure"));
    }

    #[test]
    fn constant_time_eq_equal_slices() {
        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn constant_time_eq_different_slices() {
        assert!(!constant_time_eq(b"hello", b"world"));
        assert!(!constant_time_eq(b"hello", b"hellx"));
    }

    #[test]
    fn constant_time_eq_different_lengths() {
        assert!(!constant_time_eq(b"hello", b"hell"));
        assert!(!constant_time_eq(b"hi", b"hello"));
    }

    #[test]
    fn constant_time_str_eq_works() {
        assert!(constant_time_str_eq("abc123", "abc123"));
        assert!(!constant_time_str_eq("abc123", "abc124"));
        assert!(!constant_time_str_eq("abc123", "abc12"));
    }

    #[test]
    fn base64url_encode_nopad_known_vector() {
        // Known test vector: [0, 1, 2] => "AAEC" (standard base64)
        // In base64url: same since no + or / needed
        let result = base64url_encode_nopad(&[0, 1, 2]);
        assert_eq!(result, "AAEC");
    }

    #[test]
    fn base64url_encode_nopad_empty() {
        assert_eq!(base64url_encode_nopad(&[]), "");
    }

    #[test]
    fn base64url_encode_nopad_single_byte() {
        // 0xFF => base64url of [255] = "/w" in standard, "_w" in url-safe
        let result = base64url_encode_nopad(&[0xFF]);
        assert_eq!(result, "_w");
    }
}
