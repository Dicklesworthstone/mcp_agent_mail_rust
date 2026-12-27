//! Authenticated reservation reads through the running MCP server.
//!
//! A fresh CLI database connection can be refused while the server's admitted
//! pool remains healthy (GH#368). Automatic reads verify the configured local
//! mailbox; explicit server reads select their own authority. This module never
//! opens a database, repairs a mailbox, or guesses from an archive. Project
//! identity and the complete response are checked before returning reservations.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use mcp_agent_mail_core::Config;
use serde_json::Value;

use crate::context::ResolvedProject;
use crate::message_read::{ProjectSelection, project_resource_uri, read_project_descriptor};
use crate::{CliError, CliResult};

// The opt-in snapshot resource proves completeness in one database read scope.
// Its bounds are shared with the server; independent pages cannot prove this.
use mcp_agent_mail_db::queries::{
    FILE_RESERVATION_PAGED_MAX_BYTES, FILE_RESERVATION_PAGED_MAX_ROWS,
    FILE_RESERVATION_SNAPSHOT_MAX_BYTES, FILE_RESERVATION_SNAPSHOT_MAX_ROWS,
};
// Older running servers expose only capped resource pages. A short first page
// can prove completeness, but a full page cannot distinguish 250 from 251 rows.
const LEGACY_RESOURCE_PAGE_MAX: usize = 250;
const RESOURCE_TIMEOUT_SECONDS: u64 = 30;
const MAILBOX_PROBE_TIMEOUT_SECONDS: u64 = 2;
const MAILBOX_CONFIG_RESOURCE: &str = "resource://config/environment";
const RESOURCE_ERROR_MESSAGE_MAX_CHARS: usize = 1024;
const PAGED_SNAPSHOT_MAX_PAGES: usize = 1024;
const PAGED_SNAPSHOT_TIMEOUT_SECONDS: u64 = 300;
const PAGED_SNAPSHOT_RELEASE_TIMEOUT_SECONDS: u64 = 2;

/// Only an authenticated, well-formed capacity refusal permits negotiation of
/// a larger snapshot. Other failures retain their original trust boundary.
#[derive(Debug)]
struct ResourceReadError {
    error: CliError,
    snapshot_limit: bool,
}

impl From<CliError> for ResourceReadError {
    fn from(error: CliError) -> Self {
        Self {
            error,
            snapshot_limit: false,
        }
    }
}

impl From<ResourceReadError> for CliError {
    fn from(error: ResourceReadError) -> Self {
        error.error
    }
}

/// A pinned, authenticated resource authority shared by explicit server reads.
pub(crate) struct ServerResourceSession {
    client: asupersync::http::h1::HttpClient,
    server_url: String,
    bearer: Option<String>,
    ancestor_resolution: bool,
    inbox_priority_snapshot: bool,
    search_recipient_kind: bool,
    search_cursor_scope: bool,
    timeline_snapshot: bool,
    overview_counts: bool,
    overview_snapshot: bool,
}

impl ServerResourceSession {
    pub(crate) fn new(config: &Config) -> CliResult<Self> {
        let server_url = crate::local_server_url(config)?;
        let bearer = mcp_agent_mail_core::config::env_value("AGENT_MAIL_TOKEN")
            .filter(|token| !token.trim().is_empty())
            .or_else(|| crate::local_server_bearer_token(config))
            .map(|token| token.trim().to_string());
        Self::at_endpoint(server_url, bearer)
    }

    /// Use an already selected endpoint and credential without rediscovering
    /// either from the environment during a multi-request read.
    pub(crate) fn at_endpoint(server_url: String, bearer: Option<String>) -> CliResult<Self> {
        if bearer.as_deref().is_some_and(|token| {
            token
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        }) {
            return Err(CliError::InvalidArgument(
                "server bearer token contains invalid whitespace or control characters".to_string(),
            ));
        }
        Ok(Self {
            client: asupersync::http::h1::HttpClient::builder()
                .no_redirects()
                .no_retries()
                .build(),
            server_url,
            bearer,
            ancestor_resolution: false,
            inbox_priority_snapshot: false,
            search_recipient_kind: false,
            search_cursor_scope: false,
            timeline_snapshot: false,
            overview_counts: false,
            overview_snapshot: false,
        })
    }

    pub(crate) async fn read(&self, uri: &str) -> CliResult<Value> {
        read_resource_json(
            &self.client,
            &self.server_url,
            self.bearer.as_deref(),
            uri,
            RESOURCE_TIMEOUT_SECONDS,
        )
        .await
        .map(|(payload, _)| payload)
        .map_err(CliError::from)
    }

    /// Select the daemon only when its authenticated configuration names the
    /// same SQLite/archive pair. This probe reads configuration, not health or
    /// database state, so ordinary CLI reads do not open a second mailbox or
    /// pay for an archive inventory. Only an unavailable endpoint, an older
    /// server without archive identity, or a different mailbox permits local
    /// fallback; authentication and malformed responses remain errors.
    pub(crate) async fn for_local_mailbox(config: &Config) -> CliResult<Option<Self>> {
        let mut session = Self::new(config)?;
        // Equal path strings on different machines do not establish mailbox
        // identity. Remote authority is selected explicitly with --server.
        if !is_local_mailbox_endpoint(&session.server_url)? {
            return Ok(None);
        }
        let id = crate::resource_read_request_id(MAILBOX_CONFIG_RESOURCE);
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": &id,
            "method": "resources/read",
            "params": { "uri": MAILBOX_CONFIG_RESOURCE },
        });
        let response = match crate::post_jsonrpc_request_with_client(
            &session.server_url,
            session.bearer.as_deref(),
            &request,
            MAILBOX_PROBE_TIMEOUT_SECONDS,
            &session.client,
            crate::JsonRpcHttpResponsePolicy::RequireHttpSuccess,
        )
        .await
        {
            Ok(response) => response,
            Err(error) if crate::server_tool_error_is_unavailable(&error) => return Ok(None),
            Err(error) => return Err(sanitize_transport_error(error)),
        };
        let payload = validate_resource_response(
            &response,
            &id,
            MAILBOX_CONFIG_RESOURCE,
            &[session.bearer.as_deref().unwrap_or(""), &session.server_url],
        )?;
        if !mailbox_config_matches(&payload, config)? {
            return Ok(None);
        }
        session.ancestor_resolution = supports_ancestor_resolution(&payload)?;
        session.inbox_priority_snapshot = supports_inbox_priority_snapshot(&payload)?;
        session.search_recipient_kind = supports_search_recipient_kind(&payload)?;
        session.search_cursor_scope = supports_search_cursor_scope(&payload)?;
        session.timeline_snapshot = supports_timeline_snapshot(&payload)?;
        session.overview_counts = supports_overview_counts(&payload)?;
        session.overview_snapshot = supports_overview_snapshot(&payload)?;
        Ok(Some(session))
    }

    pub(crate) const fn supports_ancestor_resolution(&self) -> bool {
        self.ancestor_resolution
    }

    pub(crate) const fn supports_inbox_priority_snapshot(&self) -> bool {
        self.inbox_priority_snapshot
    }

    pub(crate) const fn supports_search_recipient_kind(&self) -> bool {
        self.search_recipient_kind
    }

    pub(crate) const fn supports_search_cursor_scope(&self) -> bool {
        self.search_cursor_scope
    }

    pub(crate) const fn supports_timeline_snapshot(&self) -> bool {
        self.timeline_snapshot
    }

    pub(crate) const fn supports_overview_counts(&self) -> bool {
        self.overview_counts
    }

    pub(crate) const fn supports_overview_snapshot(&self) -> bool {
        self.overview_snapshot
    }

    pub(crate) async fn verify_local_mailbox(&self, config: &Config) -> CliResult<()> {
        if !is_local_mailbox_endpoint(&self.server_url)? {
            return Err(invalid_response(
                "remote endpoint cannot establish local mailbox identity",
            ));
        }
        let (payload, _) = read_resource_json(
            &self.client,
            &self.server_url,
            self.bearer.as_deref(),
            MAILBOX_CONFIG_RESOURCE,
            MAILBOX_PROBE_TIMEOUT_SECONDS,
        )
        .await?;
        if !mailbox_config_matches(&payload, config)?
            || (self.ancestor_resolution && !supports_ancestor_resolution(&payload)?)
            || (self.inbox_priority_snapshot && !supports_inbox_priority_snapshot(&payload)?)
            || (self.search_recipient_kind && !supports_search_recipient_kind(&payload)?)
            || (self.search_cursor_scope && !supports_search_cursor_scope(&payload)?)
            || (self.timeline_snapshot && !supports_timeline_snapshot(&payload)?)
            || (self.overview_counts && !supports_overview_counts(&payload)?)
            || (self.overview_snapshot && !supports_overview_snapshot(&payload)?)
        {
            return Err(invalid_response(
                "mailbox identity changed during server read",
            ));
        }
        Ok(())
    }

    /// A tool read on the same pinned endpoint and credential as the resource
    /// identity checks. Never follow a redirect or reinterpret a rejection as
    /// permission to read a local mailbox.
    pub(crate) async fn call_tool(&self, tool: &str, arguments: Value) -> CliResult<Value> {
        self.call_tool_with_timeout(tool, arguments, RESOURCE_TIMEOUT_SECONDS)
            .await
    }

    pub(crate) async fn call_tool_with_timeout(
        &self,
        tool: &str,
        arguments: Value,
        timeout_seconds: u64,
    ) -> CliResult<Value> {
        let response = self
            .call_tool_response(tool, arguments, timeout_seconds)
            .await?;
        if Self::is_tool_rejection(&response) {
            return Err(self.tool_rejection(&response));
        }
        Self::tool_payload(&response)
    }

    /// Retain a well-formed tool rejection for callers with typed recovery
    /// coordinates. HTTP authentication, redirects and malformed envelopes are
    /// still errors and never authorize another endpoint or a local fallback.
    pub(crate) async fn call_tool_response(
        &self,
        tool: &str,
        arguments: Value,
        timeout_seconds: u64,
    ) -> CliResult<Value> {
        let id = format!("cli-read-{tool}");
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": &id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let response = crate::post_jsonrpc_request_with_client(
            &self.server_url,
            self.bearer.as_deref(),
            &request,
            timeout_seconds,
            &self.client,
            crate::JsonRpcHttpResponsePolicy::RequireHttpSuccess,
        )
        .await
        .map_err(sanitize_transport_error)?;
        if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || response.get("id").and_then(Value::as_str) != Some(id.as_str())
        {
            return Err(invalid_response("tool read request identity mismatched"));
        }
        if let Some(error) = response.get("error") {
            if response.get("result").is_some()
                || error.get("code").and_then(Value::as_i64).is_none()
                || error.get("message").and_then(Value::as_str).is_none()
            {
                return Err(invalid_response("malformed tool error envelope"));
            }
        } else if Self::tool_error_payload(&response)?.is_none() {
            Self::tool_payload(&response)?;
        }
        Ok(response)
    }

    /// A server refuses a tool call with a JSON-RPC error or with a result
    /// marked `isError`.
    pub(crate) fn is_tool_rejection(response: &Value) -> bool {
        response.get("error").is_some() || matches!(Self::tool_error_payload(response), Ok(Some(_)))
    }

    pub(crate) fn tool_rejection(&self, response: &Value) -> CliError {
        let secrets = [
            self.bearer.as_deref().unwrap_or(""),
            self.server_url.as_str(),
        ];
        if let Ok(Some(refused)) = Self::tool_error_payload(response) {
            let reason = ["type", "message"]
                .iter()
                .filter_map(|part| refused["error"][part].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            return CliError::Other(if reason.is_empty() {
                "server rejected tool read without a reason".to_string()
            } else {
                format!(
                    "server rejected tool read: {}",
                    resource_error_detail(&reason, &secrets)
                )
            });
        }
        let error = &response["error"];
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("tool read rejected");
        let reason = error
            .pointer("/data/error/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        CliError::Other(format!(
            "server rejected tool read (JSON-RPC error {code}): {} {}",
            resource_error_detail(reason, &secrets),
            resource_error_detail(message, &secrets),
        ))
    }

    pub(crate) fn tool_payload(response: &Value) -> CliResult<Value> {
        let result = response
            .get("result")
            .filter(|result| result.is_object())
            .ok_or_else(|| invalid_response("missing tool result object"))?;
        if result
            .get("isError")
            .is_some_and(|value| value != &Value::Bool(false))
        {
            return Err(invalid_response("server rejected the tool read"));
        }
        Self::tool_result_content(result)
    }

    pub(crate) fn tool_error_payload(response: &Value) -> CliResult<Option<Value>> {
        response
            .get("result")
            .filter(|result| result.get("isError") == Some(&Value::Bool(true)))
            .map(Self::tool_result_content)
            .transpose()
    }

    fn tool_result_content(result: &Value) -> CliResult<Value> {
        let content = result
            .get("content")
            .and_then(Value::as_array)
            .filter(|items| items.len() == 1)
            .ok_or_else(|| invalid_response("expected exactly one tool text content item"))?;
        if content[0].get("type").and_then(Value::as_str) != Some("text") {
            return Err(invalid_response("tool read did not return text content"));
        }
        let text = content[0]
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| text.len() <= FILE_RESERVATION_SNAPSHOT_MAX_BYTES)
            .ok_or_else(|| invalid_response("tool text is missing or exceeds the read limit"))?;
        let payload: Value = serde_json::from_str(text)
            .map_err(|_| invalid_response("tool text is not valid JSON"))?;
        for key in ["structuredContent", "structured_content"] {
            if result
                .get(key)
                .is_some_and(|structured| structured != &payload)
            {
                return Err(invalid_response(
                    "tool text and structured content disagree",
                ));
            }
        }
        Ok(payload)
    }
}

fn supports_ancestor_resolution(value: &Value) -> CliResult<bool> {
    match value.get("project_path_resolution") {
        None => Ok(false),
        Some(Value::String(capability)) => Ok(capability == "nearest_ancestor_v1"),
        Some(_) => Err(invalid_response(
            "invalid project path resolution capability",
        )),
    }
}

fn supports_inbox_priority_snapshot(value: &Value) -> CliResult<bool> {
    match value.get("inbox_priority_snapshot") {
        None => Ok(false),
        Some(Value::String(capability)) => Ok(capability == "priority_v1"),
        Some(_) => Err(invalid_response(
            "invalid inbox priority snapshot capability",
        )),
    }
}

fn supports_search_recipient_kind(value: &Value) -> CliResult<bool> {
    match value.get("search_recipient_kind") {
        None => Ok(false),
        Some(Value::String(capability)) => Ok(capability == "delivery_v1"),
        Some(_) => Err(invalid_response("invalid search recipient-kind capability")),
    }
}

fn supports_search_cursor_scope(value: &Value) -> CliResult<bool> {
    use mcp_agent_mail_db::search_planner::MessageSearchCursorScope;
    match value.get("search_cursor_scope") {
        None => Ok(false),
        Some(Value::String(capability)) => Ok(capability == MessageSearchCursorScope::CAPABILITY),
        Some(_) => Err(invalid_response("invalid search cursor scope capability")),
    }
}

fn supports_timeline_snapshot(value: &Value) -> CliResult<bool> {
    match value.get("timeline_snapshot") {
        None => Ok(false),
        Some(Value::String(capability)) => {
            Ok(capability == mcp_agent_mail_db::sync::PROJECT_TIMELINE_CAPABILITY)
        }
        Some(_) => Err(invalid_response("invalid timeline snapshot capability")),
    }
}

fn supports_overview_counts(value: &Value) -> CliResult<bool> {
    match value.get("overview_counts") {
        None => Ok(false),
        Some(Value::String(capability)) => {
            Ok(capability == mcp_agent_mail_db::overview::OVERVIEW_COUNTS_CAPABILITY)
        }
        Some(_) => Err(invalid_response("invalid overview counts capability")),
    }
}

fn supports_overview_snapshot(value: &Value) -> CliResult<bool> {
    match value.get("overview_snapshot") {
        None => Ok(false),
        Some(Value::String(capability)) => {
            Ok(capability == mcp_agent_mail_db::overview::OVERVIEW_SNAPSHOT_CAPABILITY)
        }
        Some(_) => Err(invalid_response(
            "invalid full overview snapshot capability",
        )),
    }
}

fn is_local_mailbox_endpoint(endpoint: &str) -> CliResult<bool> {
    let parsed = asupersync::http::h1::ParsedUrl::parse(endpoint)
        .map_err(|_| invalid_response("invalid MCP endpoint URL"))?;
    let host = parsed.host.trim_start_matches('[').trim_end_matches(']');
    Ok(host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback()))
}

pub(crate) fn mailbox_config_matches(value: &Value, config: &Config) -> CliResult<bool> {
    let database_url = nonempty_text(value, "database_url")?;
    // Older servers do not expose the archive root. They cannot authorize an
    // automatic switch from the selected local mailbox to this endpoint.
    if value.get("storage_root").is_none() {
        return Ok(false);
    }
    let storage_root = nonempty_text(value, "storage_root")?;
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url)
        || mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url)
    {
        return Ok(false);
    }
    // A relative path belongs to the daemon's working directory, which is not
    // established by this resource. Do not resolve it against the CLI's CWD.
    if !Path::new(storage_root).is_absolute()
        || mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(database_url)
            .is_none_or(|path| !path.is_absolute())
    {
        return Ok(false);
    }
    let database_identity = |url: &str| {
        mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(url)
            .map(|resolved| resolved.canonical_path)
    };
    let expected_database = database_identity(&config.database_url)
        .map_err(|_| invalid_response("selected mailbox database URL is invalid"))?;
    let actual_database = database_identity(database_url)
        .map_err(|_| invalid_response("server mailbox database URL is invalid"))?;
    let path_identity =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(expected_database == actual_database
        && path_identity(&config.storage_root) == path_identity(Path::new(storage_root)))
}

#[derive(Debug, Clone)]
pub(crate) struct ServerReservation {
    pub id: i64,
    pub agent: String,
    pub path_pattern: String,
    pub exclusive: bool,
    pub reason: String,
    pub created_ts: i64,
    pub expires_ts: i64,
    pub released_ts: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct ServerReservationRead {
    pub project: ResolvedProject,
    pub agent_names: Vec<String>,
    pub reservations: Vec<ServerReservation>,
}

/// Read reservations without admitting a new connection to the local mailbox.
///
/// Always require a complete listing. Large snapshots may use immutable pages
/// captured by the server in one database snapshot; independent OFFSET reads
/// cannot prove completeness. Native CLI ordering and pagination are applied
/// only after the complete response has been verified.
pub(crate) fn read_server(
    config: &Config,
    project_key: &str,
    active_only: bool,
    agent: Option<&str>,
) -> CliResult<ServerReservationRead> {
    let project_key = project_key.trim();
    if project_key.is_empty() {
        return Err(CliError::InvalidArgument(
            "server reservation reads require a project path or slug".to_string(),
        ));
    }

    // Pin the endpoint and credential for every read. In particular, never
    // retry an authentication rejection on a different endpoint or in SQLite.
    let session = ServerResourceSession::new(config)?;
    let selection = ProjectSelection::Exact(project_key.to_string());
    // An explicit remote authority may use different filesystem aliases.
    // Preserve its original exact selector instead of canonicalizing locally.
    let project_uri = format!(
        "resource://project/{}?format=json",
        encode_resource_component(project_key)
    );
    crate::context::run_async(read_reservations_session(
        &session,
        &selection,
        &project_uri,
        active_only,
        agent,
    ))
}

/// Prefer a matching local daemon without opening a second mailbox. Only
/// unsupported scope or unavailable/unmatched authority allows local fallback.
pub(crate) fn try_read_local_mailbox(
    config: &Config,
    selection: &ProjectSelection,
    active_only: bool,
    agent: Option<&str>,
) -> CliResult<Option<ServerReservationRead>> {
    if !selection.permits_automatic_read(config) {
        return Ok(None);
    }
    let project_uri = project_resource_uri(selection)?;
    crate::context::run_async(async {
        let Some(session) = ServerResourceSession::for_local_mailbox(config).await? else {
            return Ok(None);
        };
        if !selection.supported_by(&session) {
            return Ok(None);
        }
        let result =
            read_reservations_session(&session, selection, &project_uri, active_only, agent)
                .await?;
        session.verify_local_mailbox(config).await?;
        Ok(Some(result))
    })
}

async fn read_reservations_session(
    session: &ServerResourceSession,
    selection: &ProjectSelection,
    project_uri: &str,
    active_only: bool,
    agent: Option<&str>,
) -> CliResult<ServerReservationRead> {
    // Unscoped reads need the project's identity and the snapshot's holders.
    // Agent selection also needs the selected agent's registered identity
    // when it holds no current lease. Only that name is asked for (GH #423):
    // `agent=` narrows the roster to it, so a project with thousands of
    // identities cannot push the witness past the snapshot limit. A server
    // that predates the filter ignores it and returns the whole roster,
    // which is checked as before.
    let identity_uri;
    let project_uri = match agent.map(str::trim) {
        None => {
            identity_uri = format!("{project_uri}&identity_only=true");
            &identity_uri
        }
        Some(name) if !name.is_empty() => {
            identity_uri = format!("{project_uri}&agent={}", encode_resource_component(name));
            &identity_uri
        }
        Some(_) => project_uri,
    };
    let (project, before) = read_project_descriptor(session, project_uri, selection).await?;
    let agent_roster = reservation_directory(&before, project.id, agent.is_none())?;

    let (mut holder_roster, reservations) =
        read_reservation_snapshot(session, &project, agent_roster.as_ref(), active_only).await?;
    // Snapshot identities describe the returned holders, not the full project
    // directory. Keep registered agents without leases available to --agent,
    // and retired holders available through the atomic snapshot. An identity
    // present in both authorities must still have the same name.
    holder_roster.extend_from_slice(agent_roster.as_deref().unwrap_or_default());
    holder_roster.sort();
    if holder_roster
        .windows(2)
        .any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1)
    {
        return Err(invalid_response(
            "snapshot holder disagrees with the registered project identity",
        ));
    }
    holder_roster.dedup();

    // Revalidate the stored project (and ancestor witness, when selected),
    // creation epoch, and roster so recreation or a newly nearer project
    // cannot lend authority to a stale reservation response.
    let (after_project, after) = read_project_descriptor(session, project_uri, selection).await?;
    let after_agent_roster = reservation_directory(&after, after_project.id, agent.is_none())?;
    if !same_project(&project, &after_project) || agent_roster != after_agent_roster {
        return Err(CliError::Other(
            "server project identity or agent roster changed during reservation read; refusing unverified reservation data"
                .to_string(),
        ));
    }

    Ok(ServerReservationRead {
        project,
        agent_names: holder_roster.into_iter().map(|(_, name)| name).collect(),
        reservations,
    })
}

fn reservation_directory(
    descriptor: &Value,
    project_id: i64,
    identity_requested: bool,
) -> CliResult<Option<AgentRoster>> {
    match descriptor.get("identity_only") {
        // Older servers ignore the projection. Retain all directory checks.
        None => validate_agent_roster(descriptor, project_id).map(Some),
        Some(Value::Bool(true)) if identity_requested && descriptor.get("agents").is_none() => {
            Ok(None)
        }
        _ => Err(invalid_response("invalid project identity projection")),
    }
}

async fn read_reservation_snapshot(
    session: &ServerResourceSession,
    project: &ResolvedProject,
    agent_roster: Option<&AgentRoster>,
    active_only: bool,
) -> CliResult<(AgentRoster, Vec<ServerReservation>)> {
    let reservation_uri = format!(
        "resource://file_reservations/{}?snapshot=true&active_only={active_only}&format=json",
        encode_resource_component(&project.slug)
    );
    let payload = match read_resource_json(
        &session.client,
        &session.server_url,
        session.bearer.as_deref(),
        &reservation_uri,
        RESOURCE_TIMEOUT_SECONDS,
    )
    .await
    {
        Ok((payload, _)) => payload,
        Err(error) if error.snapshot_limit => {
            // Negotiate only after a precise capacity refusal, retaining the
            // requested active/history scope in one immutable DB snapshot.
            // Keep the original refusal if negotiation fails.
            return read_paged_reservation_snapshot(session, project, active_only)
                .await
                .map_err(|paged_error| {
                    CliError::Other(format!(
                        "{}; paged reservation snapshot failed: {paged_error}",
                        error.error
                    ))
                });
        }
        Err(error) => return Err(error.into()),
    };
    if payload.is_array() {
        // v0.3.39 ignores the unknown snapshot parameter and returns its
        // ordinary default page (20 rows). That page is only a protocol
        // signal, never evidence of a complete listing. Validate it before
        // negotiating, then discard it and request the explicit page bound
        // from the same authenticated authority. Do not negotiate after an
        // HTTP/RPC error, invalid envelope, or malformed snapshot object.
        validate_legacy_reservation_page(&payload, active_only)?;
        let agent_roster = agent_roster.ok_or_else(|| {
            invalid_response("legacy reservation pages require a verified project directory")
        })?;
        let legacy_uri = format!(
            "resource://file_reservations/{}?active_only={active_only}&limit={LEGACY_RESOURCE_PAGE_MAX}&offset=0&format=json",
            encode_resource_component(&project.slug)
        );
        let legacy_payload = session.read(&legacy_uri).await?;
        let reservations = validate_complete_legacy_reservations(&legacy_payload, active_only)?;
        // Legacy pages identify holders by name, not ID. Preserve those
        // names in the rows, while explicit --agent resolution continues
        // to use the independently verified available-agent directory.
        Ok((agent_roster.clone(), reservations))
    } else {
        validate_snapshot(&payload, project, active_only)
    }
}

async fn read_paged_reservation_snapshot(
    session: &ServerResourceSession,
    project: &ResolvedProject,
    active_only: bool,
) -> CliResult<(AgentRoster, Vec<ServerReservation>)> {
    let base_uri = format!(
        "resource://file_reservations/{}?snapshot_pages=true&active_only={active_only}&format=json",
        encode_resource_component(&project.slug)
    );
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(PAGED_SNAPSHOT_TIMEOUT_SECONDS);
    let mut state = PagedReservationRead {
        active_only,
        ..PagedReservationRead::default()
    };
    let result: CliResult<()> = async {
        let mut uri = base_uri.clone();
        for _ in 0..PAGED_SNAPSHOT_MAX_PAGES {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(|| {
                    invalid_response("paged reservation snapshot deadline exceeded; retry the read")
                })?;
            let (payload, text_bytes) = read_resource_json(
                &session.client,
                &session.server_url,
                session.bearer.as_deref(),
                &uri,
                RESOURCE_TIMEOUT_SECONDS.min(remaining.as_secs().max(1)),
            )
            .await?;
            if state.accept_page(&payload, project, text_bytes)? {
                return Ok(());
            }
            uri = format!(
                "{base_uri}&snapshot_token={}&offset={}",
                state.token,
                state.reservations.len()
            );
        }
        Err(invalid_response(
            "paged reservation snapshot exceeds the page request limit",
        ))
    }
    .await;

    if state.supports_release && !state.token.is_empty() {
        // Finished and failed reads must not occupy a cache slot for the full
        // TTL. Release only the original validated identity, and only when
        // that snapshot advertised the operation: older servers may ignore
        // unknown query flags. Cleanup cannot change the read's outcome.
        let release_uri = format!(
            "{base_uri}&snapshot_token={}&snapshot_release=true",
            state.token
        );
        let _ = read_resource_json(
            &session.client,
            &session.server_url,
            session.bearer.as_deref(),
            &release_uri,
            PAGED_SNAPSHOT_RELEASE_TIMEOUT_SECONDS,
        )
        .await;
    }
    result?;
    Ok((state.roster, state.reservations))
}

pub(crate) fn encode_resource_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

async fn read_resource_json(
    client: &asupersync::http::h1::HttpClient,
    server_url: &str,
    bearer: Option<&str>,
    uri: &str,
    timeout_seconds: u64,
) -> Result<(Value, usize), ResourceReadError> {
    let id = crate::resource_read_request_id(uri);
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": &id,
        "method": "resources/read",
        "params": { "uri": uri },
    });
    let response = crate::post_jsonrpc_request_with_client(
        server_url,
        bearer,
        &request,
        timeout_seconds,
        client,
        crate::JsonRpcHttpResponsePolicy::RequireHttpSuccess,
    )
    .await
    .map_err(sanitize_transport_error)?;
    validate_resource_response(&response, &id, uri, &[bearer.unwrap_or(""), server_url])
        .map(|payload| {
            let text_bytes = response["result"]["contents"][0]["text"]
                .as_str()
                .expect("validated resource text")
                .len();
            (payload, text_bytes)
        })
        .map_err(|error| ResourceReadError {
            error,
            snapshot_limit: response.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && response.get("id").and_then(Value::as_str) == Some(id.as_str())
                && response.get("result").is_none()
                && response
                    .get("error")
                    .is_some_and(is_snapshot_limit_rejection),
        })
}

fn is_snapshot_limit_rejection(error: &Value) -> bool {
    if !matches!(
        error.get("code").and_then(Value::as_i64),
        Some(-32000 | -32602)
    ) || error.get("message").and_then(Value::as_str).is_none()
    {
        return false;
    }
    // v0.3.40 uses the generic INVALID_ARGUMENT envelope for the DB preflight,
    // and a plain InvalidParams message for JSON escape expansion. Recognize
    // only its exact capacity reasons, never arbitrary errors mentioning size.
    let detail = match error.pointer("/data/error/type") {
        Some(Value::String(kind)) if kind == "FILE_RESERVATION_SNAPSHOT_TOO_LARGE" => {
            return true;
        }
        Some(Value::String(kind))
            if kind == "INVALID_ARGUMENT"
                && matches!(
                    error
                        .pointer("/data/error/data/field")
                        .and_then(Value::as_str),
                    Some("snapshot" | "snapshot_limit")
                ) =>
        {
            error
                .pointer("/data/error/data/error_detail")
                .and_then(Value::as_str)
        }
        // An explicit authentication, permission, or other semantic refusal
        // must never be reclassified by capacity-looking text in its message.
        Some(_) => return false,
        None => error.get("message").and_then(Value::as_str),
    };
    matches!(
        detail,
        Some(
            "complete reservation snapshot exceeds the 10000-row or 4 MiB limit; narrow to active_only=true or use explicit resource pages"
                | "reservation snapshot byte limit exceeded"
                | "complete reservation snapshot exceeds the 4 MiB limit"
                | "complete reservation snapshot exceeds the 4 MiB JSON limit; narrow to active_only=true or use explicit resource pages"
        )
    )
}

pub(crate) fn sanitize_transport_error(error: CliError) -> CliError {
    // The generic transport annotates errors with the endpoint, and a malformed
    // HTTP status line can include peer text. Neither is safe to repeat here:
    // URLs can contain credentials and peer text may reflect our bearer token.
    let message = error.to_string();
    if message.starts_with("authentication failed") {
        return CliError::Other(
            "server resource read authentication failed; check AGENT_MAIL_TOKEN/HTTP_BEARER_TOKEN"
                .to_string(),
        );
    }
    if let Some(status) = message
        .strip_prefix("unexpected HTTP status ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|status| status.parse::<u16>().ok())
    {
        return CliError::Other(if (300..400).contains(&status) {
            format!(
                "server resource read refused an HTTP redirect ({status}); configure the final trusted AGENT_MAIL_URL explicitly"
            )
        } else {
            format!("server resource read failed with HTTP status {status}")
        });
    }
    if matches!(error, CliError::Io(_))
        || message.starts_with("transport failure calling ")
        || message.starts_with("request to ")
    {
        return CliError::Other(
            "server resource unavailable or timed out; check AGENT_MAIL_URL/HTTP_HOST/HTTP_PORT/HTTP_PATH"
                .to_string(),
        );
    }
    CliError::Other(
        "server resource read failed because the endpoint configuration or HTTP/JSON response was invalid; no data accepted"
            .to_string(),
    )
}

fn invalid_response(detail: &str) -> CliError {
    CliError::Other(format!(
        "invalid server resource response: {detail}; refusing unverified data"
    ))
}

/// Preserve an actionable server reason without echoing the selected endpoint,
/// credential, terminal controls, or arbitrary structured mailbox data.
fn resource_error_detail(message: &str, secrets: &[&str]) -> String {
    let mut redacted = message.to_string();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        redacted = redacted.replace(*secret, "[redacted]");
        redacted = redacted.replace(&encode_resource_component(secret), "[redacted]");
    }
    let mut detail = String::new();
    // A rejection may reflect a URL with userinfo, query credentials, or a
    // different spelling of the endpoint. Omit URLs rather than guessing which
    // URL components are safe to put in a diagnostic.
    for word in redacted.split_whitespace() {
        if !detail.is_empty() {
            detail.push(' ');
        }
        if word.contains("://") {
            detail.push_str("[redacted URL]");
        } else {
            for ch in word.chars() {
                if ch.is_control()
                    || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    detail.extend(ch.escape_unicode());
                } else {
                    detail.push(ch);
                }
            }
        }
    }
    if let Some((end, _)) = detail.char_indices().nth(RESOURCE_ERROR_MESSAGE_MAX_CHARS) {
        detail.truncate(end);
        detail.push_str(" [truncated]");
    }
    detail
}

/// Validate the transport envelope before interpreting its resource contents.
/// Rejection messages are bounded and sanitized; response bodies and arbitrary
/// error.data fields are never copied into diagnostics.
fn validate_resource_response(
    response: &Value,
    id: &str,
    uri: &str,
    secrets: &[&str],
) -> CliResult<Value> {
    if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || response.get("id").and_then(Value::as_str) != Some(id)
    {
        return Err(invalid_response("JSON-RPC version or request id mismatch"));
    }
    if response.get("error").is_some() {
        if response.get("result").is_some() {
            return Err(invalid_response(
                "both JSON-RPC result and error are present",
            ));
        }
        let error = &response["error"];
        let code = error.get("code").and_then(Value::as_i64);
        let message = error.get("message").and_then(Value::as_str);
        let (Some(code), Some(message)) = (code, message) else {
            return Err(invalid_response("malformed JSON-RPC error"));
        };
        let reason = error
            .pointer("/data/error/type")
            .and_then(Value::as_str)
            .filter(|reason| {
                !reason.is_empty()
                    && reason.len() <= 80
                    && reason
                        .bytes()
                        .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == b'_')
            })
            .map_or_else(String::new, |reason| {
                format!(", {}", resource_error_detail(reason, secrets))
            });
        return Err(CliError::Other(format!(
            "server rejected resource read (JSON-RPC error {code}{reason}): {}",
            resource_error_detail(message, secrets)
        )));
    }
    let result = response
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_response("missing JSON-RPC result object"))?;
    if result.get("isError").is_some() {
        return Err(invalid_response("tool result returned for resources/read"));
    }
    let contents = result
        .get("contents")
        .and_then(Value::as_array)
        .filter(|contents| contents.len() == 1)
        .ok_or_else(|| invalid_response("expected exactly one resource content item"))?;
    let content = &contents[0];
    if content.get("uri").and_then(Value::as_str) != Some(uri) {
        return Err(invalid_response("resource URI mismatch"));
    }
    if content.get("blob").is_some() {
        return Err(invalid_response(
            "binary content returned for JSON resource",
        ));
    }
    let text = content
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_response("missing resource text"))?;
    if text.len() > FILE_RESERVATION_SNAPSHOT_MAX_BYTES {
        return Err(invalid_response(
            "resource text exceeds the 4 MiB snapshot limit",
        ));
    }
    serde_json::from_str(text).map_err(|_| invalid_response("resource text is not valid JSON"))
}

fn required_text<'a>(value: &'a Value, key: &str) -> CliResult<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_response(&format!("missing or non-string {key}")))
}

fn nonempty_text<'a>(value: &'a Value, key: &str) -> CliResult<&'a str> {
    let text = required_text(value, key)?;
    if text.trim().is_empty() {
        return Err(invalid_response(&format!("empty {key}")));
    }
    Ok(text)
}

fn positive_id(value: &Value) -> CliResult<i64> {
    value
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid_response("missing or invalid positive id"))
}

fn timestamp(value: &Value, key: &str) -> CliResult<i64> {
    mcp_agent_mail_core::timestamps::iso_to_micros(required_text(value, key)?)
        .ok_or_else(|| invalid_response(&format!("invalid {key} timestamp")))
}

pub(crate) fn validate_project(value: &Value, requested_key: &str) -> CliResult<ResolvedProject> {
    let project = ResolvedProject {
        id: positive_id(value)?,
        slug: nonempty_text(value, "slug")?.to_string(),
        human_key: nonempty_text(value, "human_key")?.to_string(),
        created_at: timestamp(value, "created_at")?,
    };
    verify_project_selector(&project, requested_key)?;
    Ok(project)
}

/// Verify an additional CLI or resource selector against the stored project.
/// Every explicit selector must agree; a URI slug must not override a
/// conflicting `--project` path or query selector.
pub(crate) fn verify_project_selector(project: &ResolvedProject, selector: &str) -> CliResult<()> {
    let requested_key = selector.trim();
    let matches = if Path::new(requested_key).is_absolute() {
        // Compare the actual directory identity without Git identity discovery:
        // resolve_project_identity can create .git/agent-mail/project-id under
        // worktree identity modes, which a reservation read must never do.
        // Exact paths remain valid when the project is not mounted locally.
        if Path::new(&project.human_key).is_absolute() {
            requested_key == project.human_key
                || std::fs::canonicalize(requested_key)
                    .ok()
                    .zip(std::fs::canonicalize(&project.human_key).ok())
                    .is_some_and(|(requested, actual)| requested == actual)
        } else {
            false
        }
    } else {
        project.slug.eq_ignore_ascii_case(requested_key) || project.human_key == requested_key
    };
    if !matches {
        return Err(CliError::Other(
            "server project identity does not match the requested project; refusing unverified data"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn same_project(left: &ResolvedProject, right: &ResolvedProject) -> bool {
    left.id == right.id
        && left.slug == right.slug
        && left.human_key == right.human_key
        && left.created_at == right.created_at
}

type AgentRoster = Vec<(i64, String)>;

fn validate_agent_roster(value: &Value, project_id: i64) -> CliResult<AgentRoster> {
    validate_roster(value, project_id, false)
}

fn validate_roster(
    value: &Value,
    project_id: i64,
    allow_legacy_ids: bool,
) -> CliResult<AgentRoster> {
    // Unlike the reservation resource, project details returns its entire
    // registered-agent roster. Validate this authority separately from lease
    // holders: an agent with no reservations is still a valid --agent scope.
    let agents = value
        .get("agents")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("missing or invalid project agent roster"))?;
    let mut ids = HashSet::with_capacity(agents.len());
    let mut roster = Vec::with_capacity(agents.len());
    for agent in agents {
        if agent.get("project_id").and_then(Value::as_i64) != Some(project_id) {
            return Err(invalid_response(
                "agent roster belongs to a different project",
            ));
        }
        let id = if allow_legacy_ids {
            agent
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid_response("missing or invalid holder id"))?
        } else {
            positive_id(agent)?
        };
        if !ids.insert(id) {
            return Err(invalid_response("duplicate agent id in project roster"));
        }
        roster.push((id, nonempty_text(agent, "name")?.to_string()));
    }
    roster.sort();
    Ok(roster)
}

fn validate_reservations(value: &Value, active_only: bool) -> CliResult<Vec<ServerReservation>> {
    let rows = value
        .as_array()
        .ok_or_else(|| invalid_response("reservation content is not an array"))?;
    if rows.len() > FILE_RESERVATION_SNAPSHOT_MAX_ROWS {
        return Err(invalid_response(
            "reservation snapshot exceeds the row limit",
        ));
    }
    let mut ids = HashSet::with_capacity(rows.len());
    let mut reservations = Vec::with_capacity(rows.len());
    for row in rows {
        let id = positive_id(row)?;
        if !ids.insert(id) {
            return Err(invalid_response("duplicate reservation id"));
        }
        let released_ts = match row.get("released_ts") {
            Some(Value::Null) => None,
            Some(Value::String(_)) => Some(timestamp(row, "released_ts")?),
            _ => return Err(invalid_response("missing or invalid released_ts")),
        };
        if active_only && released_ts.is_some_and(|ts| ts > 0) {
            return Err(invalid_response(
                "released reservation in active-only response",
            ));
        }
        let exclusive = row
            .get("exclusive")
            .and_then(Value::as_bool)
            .ok_or_else(|| invalid_response("missing or non-boolean exclusive flag"))?;
        let reservation = ServerReservation {
            id,
            agent: nonempty_text(row, "agent")?.to_string(),
            path_pattern: nonempty_text(row, "path_pattern")?.to_string(),
            exclusive,
            reason: required_text(row, "reason")?.to_string(),
            created_ts: timestamp(row, "created_ts")?,
            expires_ts: timestamp(row, "expires_ts")?,
            released_ts,
        };
        if reservation.expires_ts < reservation.created_ts {
            return Err(invalid_response("reservation expires before its creation"));
        }
        reservations.push(reservation);
    }
    Ok(reservations)
}

fn validate_legacy_reservation_page(
    value: &Value,
    active_only: bool,
) -> CliResult<Vec<ServerReservation>> {
    let rows = value
        .as_array()
        .ok_or_else(|| invalid_response("legacy reservation content is not an array"))?;
    if rows.len() > LEGACY_RESOURCE_PAGE_MAX {
        return Err(invalid_response(
            "legacy reservation response exceeds the requested page",
        ));
    }
    validate_reservations(value, active_only)
}

fn validate_complete_legacy_reservations(
    value: &Value,
    active_only: bool,
) -> CliResult<Vec<ServerReservation>> {
    let reservations = validate_legacy_reservation_page(value, active_only)?;
    if reservations.len() == LEGACY_RESOURCE_PAGE_MAX {
        return Err(CliError::Other(format!(
            "server returned a full {LEGACY_RESOURCE_PAGE_MAX}-row legacy reservation page; \
             a complete reservation list cannot be verified. A successful direct CLI read \
             or a server with complete snapshot support is required; independent resource \
             pages are not a complete snapshot"
        )));
    }
    Ok(reservations)
}

fn validate_snapshot(
    value: &Value,
    project: &ResolvedProject,
    active_only: bool,
) -> CliResult<(AgentRoster, Vec<ServerReservation>)> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(1)
        || value.get("complete").and_then(Value::as_bool) != Some(true)
        || value.get("active_only").and_then(Value::as_bool) != Some(active_only)
    {
        return Err(invalid_response(
            "server did not return a valid complete reservation snapshot",
        ));
    }
    validate_snapshot_rows(
        value,
        project,
        active_only,
        FILE_RESERVATION_SNAPSHOT_MAX_ROWS,
    )
}

/// Shared row and identity validation for a complete response or one page of
/// an explicitly framed immutable snapshot. Page completeness is checked by
/// `PagedReservationRead`, never inferred from a short array.
fn validate_snapshot_rows(
    value: &Value,
    project: &ResolvedProject,
    active_only: bool,
    holder_limit: usize,
) -> CliResult<(AgentRoster, Vec<ServerReservation>)> {
    let snapshot_project = validate_project(
        value
            .get("project")
            .ok_or_else(|| invalid_response("missing snapshot project"))?,
        &project.slug,
    )?;
    if !same_project(project, &snapshot_project) {
        return Err(invalid_response("snapshot project identity mismatch"));
    }
    let captured_ts = timestamp(value, "captured_ts")?;
    let agents = value
        .get("agents")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response("missing snapshot holder identities"))?;
    if agents.len() > holder_limit {
        return Err(invalid_response(
            "snapshot holder count exceeds the row limit",
        ));
    }
    // The project directory advertises active recipients; this authority also
    // includes retired holders so historical leases keep their original names.
    let roster = validate_roster(value, project.id, true)?;
    let rows = value
        .get("reservations")
        .ok_or_else(|| invalid_response("missing snapshot reservations"))?;
    let reservations = validate_reservations(rows, active_only)?;
    if value.get("count").and_then(Value::as_u64) != u64::try_from(reservations.len()).ok() {
        return Err(invalid_response(
            "snapshot count does not match its complete row set",
        ));
    }
    let holders: std::collections::HashMap<_, _> = roster
        .iter()
        .map(|(id, name)| (*id, name.as_str()))
        .collect();
    for (row, reservation) in rows
        .as_array()
        .expect("validated reservation array")
        .iter()
        .zip(&reservations)
    {
        if row.get("project_id").and_then(Value::as_i64) != Some(project.id) {
            return Err(invalid_response(
                "reservation belongs to a different project",
            ));
        }
        let holder = row
            .get("agent_id")
            .and_then(Value::as_i64)
            .and_then(|id| holders.get(&id));
        if holder.copied() != Some(reservation.agent.as_str()) {
            return Err(invalid_response("reservation holder identity mismatch"));
        }
        if active_only && reservation.expires_ts <= captured_ts {
            return Err(invalid_response(
                "expired reservation in active-only snapshot",
            ));
        }
    }
    Ok((roster, reservations))
}

#[derive(Default)]
struct PagedReservationRead {
    active_only: bool,
    token: String,
    supports_release: bool,
    captured_ts: i64,
    total_count: usize,
    text_bytes: usize,
    roster: AgentRoster,
    reservations: Vec<ServerReservation>,
    ids: HashSet<i64>,
    complete: bool,
}

impl PagedReservationRead {
    /// Accept exactly the next page of the same captured state. No caller sees
    /// accumulated rows until the explicit terminal page proves completeness.
    fn accept_page(
        &mut self,
        value: &Value,
        project: &ResolvedProject,
        text_bytes: usize,
    ) -> CliResult<bool> {
        if self.complete {
            return Err(invalid_response(
                "page received after the snapshot was complete",
            ));
        }
        if value.is_array() {
            return Err(invalid_response(
                "server does not support materialized reservation snapshot pages; upgrade and restart the server",
            ));
        }
        if value.get("schema_version").and_then(Value::as_u64) != Some(1)
            || value.get("consistency").and_then(Value::as_str) != Some("materialized_snapshot")
            || value.get("active_only").and_then(Value::as_bool) != Some(self.active_only)
            || value
                .get("complete")
                .is_some_and(|complete| complete != &Value::Bool(false))
        {
            return Err(invalid_response(
                "invalid materialized reservation snapshot page",
            ));
        }
        let token = required_text(value, "snapshot_token")?;
        if token.len() != 64
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(invalid_response("invalid reservation snapshot token"));
        }
        let captured_ts = timestamp(value, "captured_ts")?;
        let supports_release = match value.get("supports_release") {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) => true,
            Some(_) => {
                return Err(invalid_response(
                    "invalid reservation snapshot release capability",
                ));
            }
        };
        let total_count = page_count(value, "total_count")?;
        if total_count > FILE_RESERVATION_PAGED_MAX_ROWS {
            return Err(invalid_response(
                "paged reservation snapshot exceeds the total row limit",
            ));
        }
        let offset = page_count(value, "offset")?;
        let count = page_count(value, "count")?;
        if offset != self.reservations.len() || count > LEGACY_RESOURCE_PAGE_MAX {
            return Err(invalid_response(
                "reservation page offset or row bound mismatch",
            ));
        }
        let end = offset
            .checked_add(count)
            .filter(|end| *end <= total_count)
            .ok_or_else(|| {
                invalid_response("reservation page extends beyond the snapshot total")
            })?;
        let terminal = match value.get("next_offset") {
            Some(Value::Null) if end == total_count => true,
            Some(next)
                if count > 0 && end < total_count && next.as_u64() == u64::try_from(end).ok() =>
            {
                false
            }
            _ => {
                return Err(invalid_response(
                    "reservation page has missing, premature, or non-progressing continuation",
                ));
            }
        };
        self.text_bytes = self
            .text_bytes
            .checked_add(text_bytes)
            .filter(|bytes| *bytes <= FILE_RESERVATION_PAGED_MAX_BYTES)
            .ok_or_else(|| {
                invalid_response("paged reservation snapshot exceeds the total byte limit")
            })?;
        if text_bytes > FILE_RESERVATION_SNAPSHOT_MAX_BYTES {
            return Err(invalid_response(
                "reservation page exceeds the response byte limit",
            ));
        }
        let (roster, reservations) = validate_snapshot_rows(
            value,
            project,
            self.active_only,
            FILE_RESERVATION_PAGED_MAX_ROWS,
        )?;
        let first_page = self.token.is_empty();
        if !first_page
            && (self.token != token
                || self.supports_release != supports_release
                || self.captured_ts != captured_ts
                || self.total_count != total_count
                || self.roster != roster)
        {
            return Err(invalid_response(
                "reservation snapshot identity changed between pages",
            ));
        }
        let mut previous = self.reservations.last().map(|row| (row.created_ts, row.id));
        for row in &reservations {
            let key = (row.created_ts, row.id);
            if previous.is_some_and(|previous| previous >= key) || !self.ids.insert(row.id) {
                return Err(invalid_response(
                    "duplicate or out-of-order reservation across snapshot pages",
                ));
            }
            previous = Some(key);
        }
        if first_page {
            self.token = token.to_string();
            self.supports_release = supports_release;
            self.captured_ts = captured_ts;
            self.total_count = total_count;
            self.roster = roster;
        }
        self.reservations.extend(reservations);
        self.complete = terminal;
        Ok(terminal)
    }
}

fn page_count(value: &Value, key: &str) -> CliResult<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| invalid_response(&format!("missing or invalid page {key}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn resource_request_ids_fit_the_real_protocol_for_long_resource_uris() {
        let uris = [
            MAILBOX_CONFIG_RESOURCE.to_string(),
            format!("resource://project/{}?format=json", "deep%2F".repeat(100)),
            format!(
                "resource://thread/{}?include_bodies=true",
                "日本語🦀".repeat(80)
            ),
        ];
        let mut identities = HashSet::new();
        for uri in uris {
            let id = crate::resource_read_request_id(&uri);
            let encoded = serde_json::to_string(&id).unwrap();
            assert!(encoded.len() <= fastmcp::MAX_JSONRPC_STRING_ID_ENCODED_BYTES);
            let decoded: fastmcp::RequestId = serde_json::from_str(&encoded)
                .expect("the actual FastMCP decoder must accept the generated identity");
            assert_eq!(decoded, fastmcp::RequestId::String(id.clone()));
            assert_eq!(crate::resource_read_request_id(&uri), id);
            assert!(identities.insert(id));
            if uri.len() > fastmcp::MAX_JSONRPC_STRING_ID_ENCODED_BYTES {
                let old = serde_json::to_string(&format!("cli-resource-read-{uri}")).unwrap();
                assert!(
                    serde_json::from_str::<fastmcp::RequestId>(&old).is_err(),
                    "the old unbounded ID must fail the same protocol boundary"
                );
            }
        }
    }

    pub(crate) enum TestReply {
        Resource(Value),
        Tool(Value),
        Raw(u16, Value),
    }

    /// Exercise the real HTTP and JSON-RPC client without requiring a local
    /// mailbox. Scripted peer data challenges routing and trust decisions;
    /// the complete conversation resource has separate real DB coverage.
    pub(crate) fn with_test_server<R>(
        replies: impl FnOnce(&Config) -> Vec<TestReply>,
        run: impl FnOnce(&Config) -> R,
    ) -> (R, Vec<Value>) {
        use std::io::{BufRead as _, Read as _, Write as _};
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                &directory.path().join("never-opened.sqlite3"),
            ),
            storage_root: directory.path().join("never-opened-archive"),
            http_host: "127.0.0.1".into(),
            http_port: port,
            http_path: "/mcp/".into(),
            http_bearer_token: Some("read-test-token".into()),
            ..Config::default()
        };
        let replies = replies(&config);
        let endpoint = format!("http://127.0.0.1:{port}/mcp/");
        let outcome = std::thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let mut requests = Vec::new();
                for reply in replies {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let (mut stream, _) = loop {
                        match listener.accept() {
                            Ok(connection) => break connection,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(Instant::now() < deadline, "missing scripted request");
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(error) => panic!("accept failed: {error}"),
                        }
                    };
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    let mut reader = std::io::BufReader::new(&mut stream);
                    let mut length = None;
                    let mut authenticated = false;
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                length = Some(value.trim().parse::<usize>().unwrap());
                            }
                            if name.eq_ignore_ascii_case("authorization") {
                                authenticated = value.trim() == "Bearer read-test-token";
                            }
                        }
                    }
                    assert!(authenticated, "the pinned credential must be sent");
                    let mut bytes = vec![0; length.unwrap()];
                    reader.read_exact(&mut bytes).unwrap();
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    let (status, body) = match reply {
                        TestReply::Resource(payload) => {
                            assert_eq!(request["method"], "resources/read");
                            (200, serde_json::json!({
                                "jsonrpc":"2.0", "id":request["id"],
                                "result":{"contents":[{"uri":request["params"]["uri"],
                                    "mimeType":"application/json", "text":payload.to_string()}]}
                            }))
                        }
                        TestReply::Tool(payload) => {
                            assert_eq!(request["method"], "tools/call");
                            (200, serde_json::json!({
                                "jsonrpc":"2.0", "id":request["id"],
                                "result":{"isError":false,"content":[{"type":"text","text":payload.to_string()}]}
                            }))
                        }
                        TestReply::Raw(status, mut payload) => {
                            if let Some(object) = payload.as_object_mut() {
                                object.entry("id").or_insert_with(|| request["id"].clone());
                            }
                            (status, payload)
                        }
                    };
                    let body = body.to_string();
                    write!(stream,
                        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                    ).unwrap();
                    requests.push(request);
                }
                requests
            });
            let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    ("AGENT_MAIL_URL", &endpoint),
                    ("AGENT_MAIL_TOKEN", "read-test-token"),
                    ("DATABASE_URL", &config.database_url),
                    ("STORAGE_ROOT", config.storage_root.to_str().unwrap()),
                    ("WORKTREES_ENABLED", "false"),
                ],
                || run(&config),
            );
            (result, peer.join().unwrap())
        });
        assert!(
            !config.storage_root.exists(),
            "routing must not initialize an archive"
        );
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            0,
            "routing must not initialize a DB, sidecar or lock"
        );
        outcome
    }

    pub(crate) fn mailbox_payload(config: &Config) -> Value {
        serde_json::json!({"database_url": config.database_url, "storage_root": config.storage_root})
    }

    pub(crate) fn ancestor_mailbox_payload(config: &Config) -> Value {
        let mut payload = mailbox_payload(config);
        payload["project_path_resolution"] = "nearest_ancestor_v1".into();
        payload
    }

    #[test]
    fn automatic_mailbox_identity_never_equates_paths_on_different_hosts() {
        for endpoint in [
            "http://localhost:8765/mcp/",
            "http://127.0.0.1:8765/mcp/",
            "https://[::1]/mcp/",
        ] {
            assert!(is_local_mailbox_endpoint(endpoint).unwrap(), "{endpoint}");
        }
        for endpoint in [
            "https://mail.example/mcp/",
            "http://192.0.2.1/mcp/",
            "http://localhost.example/mcp/",
        ] {
            assert!(!is_local_mailbox_endpoint(endpoint).unwrap(), "{endpoint}");
        }
        assert!(is_local_mailbox_endpoint("http://localhost@evil.example/mcp/").is_err());
    }

    #[test]
    fn tool_reads_refuse_malformed_or_contradictory_success_envelopes() {
        for result in [
            serde_json::json!({"isError":"false","content":[{"type":"text","text":"{}"}]}),
            serde_json::json!({"isError":true,"content":[{"type":"text","text":"{}"}]}),
            serde_json::json!({"content":[{"type":"image","text":"{}"}]}),
            serde_json::json!({"content":[{"type":"text","text":"{}"}],"structuredContent":{"different":true}}),
            serde_json::json!({"content":[]}),
        ] {
            let (result, _) = with_test_server(
                |config| {
                    vec![
                        TestReply::Resource(mailbox_payload(config)),
                        TestReply::Raw(200, serde_json::json!({"jsonrpc":"2.0","result":result})),
                    ]
                },
                |config| {
                    crate::context::run_async(async {
                        let session = ServerResourceSession::for_local_mailbox(config)
                            .await?
                            .unwrap();
                        session
                            .call_tool("search_messages", serde_json::json!({}))
                            .await
                    })
                },
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn health_probe_pins_the_mailbox_without_opening_local_storage() {
        let (result, requests) = with_test_server(
            |config| {
                vec![
                    TestReply::Resource(mailbox_payload(config)),
                    TestReply::Tool(mailbox_payload(config)),
                    TestReply::Resource(mailbox_payload(config)),
                ]
            },
            crate::probe_local_jsonrpc_health_with_latency,
        );
        let (payload, latency) = result.unwrap().expect("verified daemon health");
        assert!(payload["database_url"].is_string());
        assert!(latency >= 0.0);
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["params"]["uri"], MAILBOX_CONFIG_RESOURCE);
        assert_eq!(requests[1]["params"]["name"], "health_check");
        assert_eq!(requests[2]["params"]["uri"], MAILBOX_CONFIG_RESOURCE);

        // Doctor explicitly adopts the daemon's advertised mailbox when its
        // default XDG mailbox differs. The health probe must use that target.
        let (result, requests) = with_test_server(
            |config| {
                vec![
                    TestReply::Resource(mailbox_payload(config)),
                    TestReply::Tool(mailbox_payload(config)),
                    TestReply::Resource(mailbox_payload(config)),
                ]
            },
            |config| {
                let mut cli_config = config.clone();
                cli_config.database_url = "sqlite:////different/xdg/default.db".into();
                cli_config.storage_root = "/different/xdg/archive".into();
                crate::robot::probe_live_server_mailbox_health(
                    &cli_config,
                    &config.database_url,
                    &config.storage_root,
                )
            },
        );
        // Minimal peer data proves routing, never a healthy database verdict
        // or permission to silently fall back after a malformed health reply.
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("incomplete health evidence")
        );
        assert_eq!(requests.len(), 3, "doctor must probe its selected mailbox");
    }

    #[test]
    fn health_probe_refuses_rejections_malformed_replies_and_identity_drift() {
        for status in [401, 403, 307] {
            let (result, requests) = with_test_server(
                |_| {
                    vec![TestReply::Raw(
                        status,
                        serde_json::json!({"error":"private-token"}),
                    )]
                },
                crate::probe_local_jsonrpc_health_with_latency,
            );
            let error = result.unwrap_err().to_string();
            assert!(!error.contains("private-token"));
            assert_eq!(requests.len(), 1);
        }
        for response in [
            serde_json::json!({"jsonrpc":"2.0","id":"wrong-request","result":{}}),
            serde_json::json!({"jsonrpc":"1.0","result":{}}),
            // The server's reason is shown, without our credential and URLs.
            serde_json::json!({"jsonrpc":"2.0","error":{"code":-32603,
                "message":"refused read-test-token at http://user:private-token@peer/"}}),
            serde_json::json!({"jsonrpc":"2.0","result":{"isError":true,"content":[{"type":"text","text":"{}"}]}}),
            serde_json::json!({"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"{}"}],"structuredContent":{"different":true}}}),
            serde_json::json!({"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"x".repeat(FILE_RESERVATION_SNAPSHOT_MAX_BYTES + 1)}]}}),
        ] {
            let (result, requests) = with_test_server(
                |config| {
                    vec![
                        TestReply::Resource(mailbox_payload(config)),
                        TestReply::Raw(200, response),
                    ]
                },
                crate::probe_local_jsonrpc_health_with_latency,
            );
            let error = result.unwrap_err().to_string();
            assert!(!error.contains("private-token"));
            assert!(!error.contains("read-test-token"));
            assert_eq!(requests.len(), 2);
        }
        for drift_in_health in [true, false] {
            let (result, requests) = with_test_server(
                |config| {
                    let mut other = mailbox_payload(config);
                    other["database_url"] = "sqlite:////another/mailbox.db".into();
                    let mut replies = vec![TestReply::Resource(mailbox_payload(config))];
                    if drift_in_health {
                        replies.push(TestReply::Tool(other));
                    } else {
                        replies.push(TestReply::Tool(mailbox_payload(config)));
                        replies.push(TestReply::Resource(other));
                    }
                    replies
                },
                crate::probe_local_jsonrpc_health_with_latency,
            );
            assert!(result.is_err(), "changed mailbox must not permit fallback");
            assert_eq!(requests.len(), if drift_in_health { 2 } else { 3 });
        }

        let (result, requests) = with_test_server(
            |config| {
                let mut other = mailbox_payload(config);
                other["storage_root"] = "/other/mailbox".into();
                vec![TestReply::Resource(other)]
            },
            crate::probe_local_jsonrpc_health_with_latency,
        );
        assert!(
            result.unwrap().is_none(),
            "unselected daemon permits local reads"
        );
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn automatic_mailbox_selection_requires_both_file_authorities() {
        let (result, requests) = with_test_server(
            |config| vec![TestReply::Resource(mailbox_payload(config))],
            |config| {
                crate::context::run_async(ServerResourceSession::for_local_mailbox(config))
                    .map(|session| session.is_some())
            },
        );
        assert!(result.unwrap());
        assert_eq!(requests[0]["params"]["uri"], MAILBOX_CONFIG_RESOURCE);

        for variant in ["database", "archive", "legacy", "relative", "memory"] {
            let (result, _) = with_test_server(
                |config| {
                    let mut payload = mailbox_payload(config);
                    match variant {
                        "database" => {
                            payload["database_url"] = "sqlite:////unrelated/mail.db".into()
                        }
                        "archive" => payload["storage_root"] = "/unrelated/archive".into(),
                        "legacy" => {
                            payload.as_object_mut().unwrap().remove("storage_root");
                        }
                        "relative" => payload["database_url"] = "sqlite:///relative.db".into(),
                        "memory" => payload["database_url"] = "sqlite:///:memory:".into(),
                        _ => unreachable!(),
                    }
                    vec![TestReply::Resource(payload)]
                },
                |config| {
                    crate::context::run_async(ServerResourceSession::for_local_mailbox(config))
                        .map(|session| session.is_none())
                },
            );
            assert!(result.unwrap(), "{variant} must not select the daemon");
        }
    }

    #[test]
    fn automatic_mailbox_selection_does_not_fall_back_after_rejection_or_bad_identity() {
        for status in [200, 401, 403, 307] {
            let (result, _) = with_test_server(
                |_| {
                    vec![TestReply::Raw(
                        status,
                        serde_json::json!({
                            "jsonrpc":"2.0", "error":{"code":-32001,"message":"read-test-token"}
                        }),
                    )]
                },
                |config| {
                    crate::context::run_async(ServerResourceSession::for_local_mailbox(config))
                        .map(|session| session.is_some())
                },
            );
            let error = result.unwrap_err().to_string();
            assert!(!error.contains("read-test-token"), "HTTP {status}: {error}");
        }
        let (result, _) = with_test_server(
            |config| {
                let mut payload = mailbox_payload(config);
                payload["storage_root"] = Value::Null;
                vec![TestReply::Resource(payload)]
            },
            |config| {
                crate::context::run_async(ServerResourceSession::for_local_mailbox(config))
                    .map(|session| session.is_some())
            },
        );
        assert!(result.is_err());
    }

    fn project() -> Value {
        serde_json::json!({
            "id": 7,
            "slug": "test-project",
            "human_key": "/tmp/agent-mail-reservation-reader-project",
            "created_at": "2026-10-26T01:00:00Z",
            "agents": [],
        })
    }

    fn reservation(id: i64) -> Value {
        serde_json::json!({
            "id": id,
            "project_id": 7,
            "agent_id": 12,
            "agent": "BlueLake",
            "path_pattern": "src/**",
            "exclusive": true,
            "reason": "issue #368",
            "created_ts": "2026-10-26T01:00:00Z",
            "expires_ts": "2026-10-26T02:00:00Z",
            "released_ts": null,
        })
    }

    fn snapshot(rows: Vec<Value>, active_only: bool) -> Value {
        serde_json::json!({
            "schema_version": 1, "complete": true, "project": project(),
            "agents": [{"id": 12, "project_id": 7, "name": "BlueLake"}],
            "captured_ts": "2026-10-26T01:15:00Z", "active_only": active_only,
            "count": rows.len(), "reservations": rows,
        })
    }

    fn snapshot_limit_reply() -> TestReply {
        TestReply::Raw(
            200,
            serde_json::json!({
                "jsonrpc":"2.0",
                "error": {
                    "code": -32602,
                    "message": "complete reservation snapshot exceeds the 10000-row or 4 MiB limit",
                    "data": {"error":{"type":"FILE_RESERVATION_SNAPSHOT_TOO_LARGE"}}
                }
            }),
        )
    }

    fn snapshot_page(rows: Vec<Value>, offset: usize, total: usize) -> Value {
        let end = offset + rows.len();
        let mut value = snapshot(rows, false);
        value.as_object_mut().unwrap().remove("complete");
        value["consistency"] = "materialized_snapshot".into();
        value["snapshot_token"] = "a".repeat(64).into();
        value["offset"] = offset.into();
        value["total_count"] = total.into();
        value["next_offset"] = if end < total { end.into() } else { Value::Null };
        value
    }

    #[test]
    fn materialized_history_reads_cross_both_original_snapshot_limits_over_authenticated_http() {
        let total = 10_001_usize;
        let (result, requests) = with_test_server(
            |_| {
                let mut replies = vec![TestReply::Resource(project()), snapshot_limit_reply()];
                for offset in (0..total).step_by(LEGACY_RESOURCE_PAGE_MAX) {
                    let end = (offset + LEGACY_RESOURCE_PAGE_MAX).min(total);
                    let rows = (offset..end)
                        .map(|index| {
                            let mut row = reservation(i64::try_from(index + 1).unwrap());
                            row["reason"] = "history".repeat(100).into();
                            row["released_ts"] = "2026-10-26T01:30:00Z".into();
                            row
                        })
                        .collect();
                    replies.push(TestReply::Resource(snapshot_page(rows, offset, total)));
                }
                replies.push(TestReply::Resource(project()));
                replies
            },
            |config| read_server(config, "test-project", false, None),
        );
        let read = result.unwrap();
        assert_eq!(read.reservations.len(), total);
        assert!(read.reservations.iter().enumerate().all(|(index, row)| {
            row.id == i64::try_from(index + 1).unwrap() && row.released_ts.is_some()
        }));
        assert_eq!(requests.len(), 44);
        assert_eq!(
            requests[2]["params"]["uri"],
            "resource://file_reservations/test-project?snapshot_pages=true&active_only=false&format=json"
        );
        assert!(
            requests[3]["params"]["uri"]
                .as_str()
                .unwrap()
                .ends_with(&format!("snapshot_token={}&offset=250", "a".repeat(64)))
        );
        assert!(
            requests[42]["params"]["uri"]
                .as_str()
                .unwrap()
                .ends_with("offset=10000")
        );
    }

    #[test]
    fn materialized_history_pages_cover_empty_exact_and_partial_boundaries() {
        let project = validate_project(&project(), "test-project").unwrap();
        for total in [0, 1, 249, 250, 251, 500, 10_000, 10_001] {
            let mut state = PagedReservationRead::default();
            if total == 0 {
                let page = snapshot_page(vec![], 0, 0);
                assert!(
                    state
                        .accept_page(&page, &project, page.to_string().len())
                        .unwrap()
                );
            } else {
                for offset in (0..total).step_by(LEGACY_RESOURCE_PAGE_MAX) {
                    let end = (offset + LEGACY_RESOURCE_PAGE_MAX).min(total);
                    let page = snapshot_page(
                        (offset..end)
                            .map(|index| reservation(i64::try_from(index + 1).unwrap()))
                            .collect(),
                        offset,
                        total,
                    );
                    assert_eq!(
                        state
                            .accept_page(&page, &project, page.to_string().len())
                            .unwrap(),
                        end == total
                    );
                }
            }
            assert_eq!(state.reservations.len(), total);
            assert_eq!(state.ids.len(), total);
            assert!(state.complete);
        }

        // A byte-limited short page is not terminal: follow the explicit
        // continuation, not the length of the reservation array.
        let mut state = PagedReservationRead::default();
        let first = snapshot_page(vec![reservation(1)], 0, 3);
        assert!(
            !state
                .accept_page(&first, &project, first.to_string().len())
                .unwrap()
        );
        let last = snapshot_page(vec![reservation(2), reservation(3)], 1, 3);
        assert!(
            state
                .accept_page(&last, &project, last.to_string().len())
                .unwrap()
        );
        assert_eq!(state.reservations.len(), 3);
    }

    #[test]
    fn materialized_history_rejects_gaps_duplicates_and_changed_snapshots() {
        let project = validate_project(&project(), "test-project").unwrap();
        for (pointer, replacement) in [
            ("/offset", serde_json::json!(0)),
            ("/count", serde_json::json!(0)),
            ("/total_count", serde_json::json!(3)),
            ("/snapshot_token", serde_json::json!("b".repeat(64))),
            ("/captured_ts", serde_json::json!("2026-10-26T01:16:00Z")),
            ("/consistency", serde_json::json!("independent_pages")),
            ("/active_only", serde_json::json!(true)),
            (
                "/project/created_at",
                serde_json::json!("2026-10-27T01:00:00Z"),
            ),
            ("/agents/0/name", serde_json::json!("ChangedHolder")),
            ("/reservations/0/id", serde_json::json!(1)),
            ("/reservations/0/project_id", serde_json::json!(8)),
            ("/reservations/0/agent_id", serde_json::json!(999)),
            (
                "/reservations/0/created_ts",
                serde_json::json!("2026-10-25T01:00:00Z"),
            ),
            ("/next_offset", serde_json::json!(2)),
        ] {
            let mut state = PagedReservationRead::default();
            let first = snapshot_page(vec![reservation(1)], 0, 2);
            assert!(
                !state
                    .accept_page(&first, &project, first.to_string().len())
                    .unwrap()
            );
            let mut second = snapshot_page(vec![reservation(2)], 1, 2);
            *second.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                state
                    .accept_page(&second, &project, second.to_string().len())
                    .is_err(),
                "{pointer}"
            );
            assert!(!state.complete);
        }
    }

    #[test]
    fn materialized_history_rejects_empty_nonterminal_premature_terminal_and_unbounded_pages() {
        let project = validate_project(&project(), "test-project").unwrap();
        let mut premature = snapshot_page(vec![reservation(1)], 0, 2);
        premature["next_offset"] = Value::Null;
        let mut missing = snapshot_page(vec![reservation(1)], 0, 2);
        missing.as_object_mut().unwrap().remove("next_offset");
        let mut wrong_next = snapshot_page(vec![reservation(1)], 0, 2);
        wrong_next["next_offset"] = 2.into();
        for page in [
            snapshot_page(vec![], 0, 1),
            premature,
            missing,
            wrong_next,
            snapshot_page((1..=251).map(reservation).collect(), 0, 251),
            snapshot_page(vec![reservation(1)], 0, FILE_RESERVATION_PAGED_MAX_ROWS + 1),
        ] {
            assert!(
                PagedReservationRead::default()
                    .accept_page(&page, &project, page.to_string().len())
                    .is_err()
            );
        }
        let page = snapshot_page(vec![reservation(1)], 0, 1);
        assert!(
            PagedReservationRead::default()
                .accept_page(&page, &project, FILE_RESERVATION_SNAPSHOT_MAX_BYTES + 1)
                .is_err()
        );
        let mut state = PagedReservationRead {
            text_bytes: FILE_RESERVATION_PAGED_MAX_BYTES,
            ..PagedReservationRead::default()
        };
        assert!(state.accept_page(&page, &project, 1).is_err());
    }

    #[test]
    fn snapshot_pagination_never_negotiates_after_authentication_or_unrelated_rpc_errors() {
        for active_only in [false, true] {
            for status in [200, 401, 403] {
                let (result, requests) = with_test_server(
                    |_| {
                        vec![
                            TestReply::Resource(project()),
                            TestReply::Raw(
                                status,
                                serde_json::json!({
                                    "jsonrpc":"2.0", "error":{"code":-32000,"message":"maintenance window; retry later"}
                                }),
                            ),
                        ]
                    },
                    |config| read_server(config, "test-project", active_only, None),
                );
                let error = result.unwrap_err().to_string();
                assert_eq!(requests.len(), 2);
                if status == 200 {
                    assert!(error.contains("maintenance window"));
                    assert!(!error.contains("authentication"));
                } else {
                    assert!(
                        error.contains("authentication failed"),
                        "HTTP {status}: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn snapshot_capacity_negotiation_requires_an_unambiguous_valid_rejection() {
        let capacity_message = "complete reservation snapshot exceeds the 4 MiB JSON limit; narrow to active_only=true or use explicit resource pages";
        let plain = serde_json::json!({"code":-32602,"message":capacity_message});
        assert!(is_snapshot_limit_rejection(&plain));
        for kind in [
            "AUTHENTICATION_FAILED",
            "PERMISSION_DENIED",
            "NOT_FOUND",
            "INVALID_ARGUMENT",
        ] {
            let mut error = plain.clone();
            error["data"] = serde_json::json!({"error":{"type":kind}});
            assert!(!is_snapshot_limit_rejection(&error));
        }
        for error in [
            serde_json::json!({"code":-32001,"message":capacity_message}),
            serde_json::json!({"code":"-32602","message":capacity_message}),
            serde_json::json!({"code":-32602,"message":42}),
            serde_json::json!({"code":-32602,"message":"reservation snapshot holder identity mismatch"}),
        ] {
            assert!(!is_snapshot_limit_rejection(&error));
        }
        let (result, requests) = with_test_server(
            |_| {
                vec![
                    TestReply::Resource(project()),
                    TestReply::Raw(
                        200,
                        serde_json::json!({
                            "jsonrpc":"2.0", "id":"wrong-request",
                            "error":plain
                        }),
                    ),
                ]
            },
            |config| read_server(config, "test-project", false, None),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("request id mismatch")
        );
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn materialized_history_failures_discard_partial_rows_and_preserve_server_rejections() {
        for status in [200, 401, 403] {
            let (result, requests) = with_test_server(
                |_| {
                    vec![
                        TestReply::Resource(project()),
                        snapshot_limit_reply(),
                        TestReply::Resource(snapshot_page(vec![reservation(1)], 0, 2)),
                        TestReply::Raw(
                            status,
                            serde_json::json!({
                                "jsonrpc":"2.0", "error":{"code":-32602,"message":"snapshot expired; retry the history read"}
                            }),
                        ),
                    ]
                },
                |config| read_server(config, "test-project", false, None),
            );
            let error = result.unwrap_err().to_string();
            assert_eq!(requests.len(), 4);
            assert!(error.contains("10000-row"), "initial refusal is retained");
            if status == 200 {
                assert!(error.contains("snapshot expired"));
            } else {
                assert!(
                    error.contains("authentication failed"),
                    "HTTP {status}: {error}"
                );
            }
        }
    }

    fn releasable_snapshot_page(rows: Vec<Value>, offset: usize, total: usize) -> Value {
        let mut page = snapshot_page(rows, offset, total);
        page["supports_release"] = true.into();
        page
    }

    #[test]
    fn active_snapshot_capacity_uses_immutable_pages_and_releases_the_active_token() {
        let total = 251;
        let holder_count = FILE_RESERVATION_SNAPSHOT_MAX_ROWS + 1;
        let (result, requests) = with_test_server(
            |_| {
                let mut replies = vec![TestReply::Resource(project()), snapshot_limit_reply()];
                // Older servers materialize the whole roster even when very
                // few agents hold reservations (GH#423). Accept their bounded
                // paged snapshot without changing the requested active scope.
                let agents = serde_json::json!(
                    (0..holder_count)
                        .map(|index| serde_json::json!({
                            "id": index + 12, "project_id": 7,
                            "name": if index == 0 { "BlueLake".to_string() } else { format!("RetiredHolder{index}") },
                        }))
                        .collect::<Vec<_>>()
                );
                for offset in (0..total).step_by(LEGACY_RESOURCE_PAGE_MAX) {
                    let end = (offset + LEGACY_RESOURCE_PAGE_MAX).min(total);
                    let rows = (offset..end)
                        .map(|index| reservation(i64::try_from(index + 1).unwrap()))
                        .collect();
                    let mut page = releasable_snapshot_page(rows, offset, total);
                    page["active_only"] = true.into();
                    page["agents"] = agents.clone();
                    replies.push(TestReply::Resource(page));
                }
                replies.push(TestReply::Resource(serde_json::json!({
                    "schema_version":1, "snapshot_token":"a".repeat(64), "released":true
                })));
                replies.push(TestReply::Resource(project()));
                replies
            },
            |config| read_server(config, "test-project", true, None),
        );
        let read = result.unwrap();
        assert_eq!(read.reservations.len(), total);
        assert_eq!(read.agent_names.len(), holder_count);
        assert!(read.reservations.iter().all(|row| row.agent == "BlueLake"));
        assert_eq!(requests.len(), 6);
        let base_uri = "resource://file_reservations/test-project?snapshot_pages=true&active_only=true&format=json";
        assert_eq!(requests[2]["params"]["uri"], base_uri);
        assert_eq!(
            requests[3]["params"]["uri"],
            format!("{base_uri}&snapshot_token={}&offset=250", "a".repeat(64))
        );
        assert_eq!(
            requests[4]["params"]["uri"],
            format!(
                "{base_uri}&snapshot_token={}&snapshot_release=true",
                "a".repeat(64)
            )
        );
    }

    #[test]
    fn active_snapshot_pages_reject_released_expired_or_wrong_scope_rows() {
        for failure in ["released", "expired", "scope"] {
            let (result, requests) = with_test_server(
                |_| {
                    let mut first = releasable_snapshot_page(vec![reservation(1)], 0, 2);
                    first["active_only"] = true.into();
                    let mut second = releasable_snapshot_page(vec![reservation(2)], 1, 2);
                    second["active_only"] = true.into();
                    match failure {
                        "released" => {
                            second["reservations"][0]["released_ts"] =
                                "2026-10-26T01:10:00Z".into();
                        }
                        "expired" => {
                            second["reservations"][0]["expires_ts"] = second["captured_ts"].clone();
                        }
                        "scope" => second["active_only"] = false.into(),
                        _ => unreachable!(),
                    }
                    vec![
                        TestReply::Resource(project()),
                        snapshot_limit_reply(),
                        TestReply::Resource(first),
                        TestReply::Resource(second),
                        TestReply::Resource(serde_json::json!({
                            "schema_version":1, "snapshot_token":"a".repeat(64), "released":true
                        })),
                    ]
                },
                |config| read_server(config, "test-project", true, None),
            );
            let error = result.unwrap_err().to_string();
            assert!(error.contains("10000-row"), "{failure}: {error}");
            assert!(error.contains(match failure {
                "released" => "released reservation in active-only response",
                "expired" => "expired reservation in active-only snapshot",
                "scope" => "invalid materialized reservation snapshot page",
                _ => unreachable!(),
            }));
            assert_eq!(requests.len(), 5);
            assert_eq!(
                requests[4]["params"]["uri"],
                format!(
                    "resource://file_reservations/test-project?snapshot_pages=true&active_only=true&format=json&snapshot_token={}&snapshot_release=true",
                    "a".repeat(64)
                )
            );
        }
    }

    #[test]
    fn materialized_history_releases_completed_empty_and_paged_reads() {
        for total in [0, 2] {
            let (result, requests) = with_test_server(
                |_| {
                    let mut replies = vec![TestReply::Resource(project()), snapshot_limit_reply()];
                    if total == 0 {
                        replies.push(TestReply::Resource(releasable_snapshot_page(vec![], 0, 0)));
                    } else {
                        for offset in 0..total {
                            replies.push(TestReply::Resource(releasable_snapshot_page(
                                vec![reservation(i64::try_from(offset + 1).unwrap())],
                                offset,
                                total,
                            )));
                        }
                    }
                    replies.push(TestReply::Resource(serde_json::json!({
                        "schema_version":1, "snapshot_token":"a".repeat(64), "released":true
                    })));
                    replies.push(TestReply::Resource(project()));
                    replies
                },
                |config| read_server(config, "test-project", false, None),
            );
            assert_eq!(result.unwrap().reservations.len(), total);
            let release_uri = requests[requests.len() - 2]["params"]["uri"]
                .as_str()
                .unwrap();
            assert_eq!(
                release_uri,
                format!(
                    "resource://file_reservations/test-project?snapshot_pages=true&active_only=false&format=json&snapshot_token={}&snapshot_release=true",
                    "a".repeat(64)
                )
            );
            assert!(!release_uri.contains("offset="));
        }
    }

    #[test]
    fn materialized_history_release_failure_does_not_replace_a_complete_result() {
        for status in [200, 401, 403, 503] {
            let (result, requests) = with_test_server(
                |_| {
                    vec![
                        TestReply::Resource(project()),
                        snapshot_limit_reply(),
                        TestReply::Resource(releasable_snapshot_page(vec![reservation(1)], 0, 1)),
                        TestReply::Raw(
                            status,
                            serde_json::json!({
                                "jsonrpc":"2.0", "error":{"code":-32602,"message":"cleanup unavailable"}
                            }),
                        ),
                        TestReply::Resource(project()),
                    ]
                },
                |config| read_server(config, "test-project", false, None),
            );
            assert_eq!(result.unwrap().reservations.len(), 1);
            assert_eq!(requests.len(), 5);
            assert!(
                requests[3]["params"]["uri"]
                    .as_str()
                    .unwrap()
                    .ends_with("snapshot_release=true")
            );
        }
    }

    #[test]
    fn materialized_history_releases_original_identity_after_continuation_failure() {
        for failure in ["token", "capability", "authentication"] {
            let (result, requests) = with_test_server(
                |_| {
                    let failed_page = if failure == "authentication" {
                        TestReply::Raw(401, serde_json::json!({"error":"denied"}))
                    } else {
                        let mut page = releasable_snapshot_page(vec![reservation(2)], 1, 2);
                        if failure == "token" {
                            page["snapshot_token"] = "b".repeat(64).into();
                        } else {
                            page["supports_release"] = false.into();
                        }
                        TestReply::Resource(page)
                    };
                    vec![
                        TestReply::Resource(project()),
                        snapshot_limit_reply(),
                        TestReply::Resource(releasable_snapshot_page(vec![reservation(1)], 0, 2)),
                        failed_page,
                        TestReply::Raw(503, serde_json::json!({"error":"cleanup unavailable"})),
                    ]
                },
                |config| read_server(config, "test-project", false, None),
            );
            let error = result.unwrap_err().to_string();
            assert!(error.contains("10000-row"));
            assert!(error.contains(if failure == "authentication" {
                "authentication failed"
            } else {
                "snapshot identity changed"
            }));
            assert!(!error.contains("cleanup unavailable"));
            assert_eq!(requests.len(), 5);
            assert!(
                requests[4]["params"]["uri"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!(
                        "snapshot_token={}&snapshot_release=true",
                        "a".repeat(64)
                    ))
            );
        }
    }

    #[test]
    fn materialized_history_release_capability_must_be_boolean_and_pinned() {
        let project = validate_project(&project(), "test-project").unwrap();
        for capability in [Value::Null, 1.into(), "true".into(), serde_json::json!({})] {
            let mut state = PagedReservationRead::default();
            let mut page = snapshot_page(vec![reservation(1)], 0, 1);
            page["supports_release"] = capability;
            assert!(
                state
                    .accept_page(&page, &project, page.to_string().len())
                    .is_err()
            );
            assert!(!state.supports_release);
            assert!(state.token.is_empty());
        }
        let mut state = PagedReservationRead::default();
        let unordered = releasable_snapshot_page(vec![reservation(2), reservation(1)], 0, 2);
        assert!(
            state
                .accept_page(&unordered, &project, unordered.to_string().len())
                .is_err()
        );
        assert!(
            state.token.is_empty(),
            "a rejected first page grants no cleanup authority"
        );
        assert!(!state.supports_release);
        // The earlier paged protocol did not advertise release. A later page
        // cannot retroactively authorize a new operation on that token.
        let mut state = PagedReservationRead::default();
        let first = snapshot_page(vec![reservation(1)], 0, 2);
        assert!(
            !state
                .accept_page(&first, &project, first.to_string().len())
                .unwrap()
        );
        let second = releasable_snapshot_page(vec![reservation(2)], 1, 2);
        assert!(
            state
                .accept_page(&second, &project, second.to_string().len())
                .is_err()
        );
        assert!(!state.supports_release);
    }

    #[test]
    fn older_servers_preserve_capacity_detail_and_require_upgrade_for_large_histories() {
        let legacy_error = serde_json::json!({
            "code": -32000, "message":"Invalid argument value: snapshot: complete reservation snapshot exceeds the 10000-row or 4 MiB limit",
            "data":{"error":{"type":"INVALID_ARGUMENT", "data":{
                "field":"snapshot", "error_detail":"complete reservation snapshot exceeds the 10000-row or 4 MiB limit; narrow to active_only=true or use explicit resource pages"
            }}}
        });
        assert!(is_snapshot_limit_rejection(&legacy_error));
        let (result, requests) = with_test_server(
            |_| {
                vec![
                    TestReply::Resource(project()),
                    TestReply::Raw(
                        200,
                        serde_json::json!({
                            "jsonrpc":"2.0", "error":legacy_error
                        }),
                    ),
                    TestReply::Resource(serde_json::json!([reservation(1)])),
                ]
            },
            |config| read_server(config, "test-project", false, None),
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("10000-row or 4 MiB"));
        assert!(error.contains("upgrade and restart"));
        assert!(!error.contains("authentication"));
        assert_eq!(requests.len(), 3);
    }

    pub(crate) fn reservation_read_fixture() -> (Value, Value) {
        let mut project = project();
        project["agents"] = serde_json::json!([
            {"id":12,"project_id":7,"name":"BlueLake"}
        ]);
        let mut snapshot = snapshot(vec![reservation(1)], true);
        snapshot["project"] = project.clone();
        (project, snapshot)
    }

    #[test]
    fn reservation_identity_only_requires_stable_project_and_atomic_holders() {
        let (directory, snapshot) = reservation_read_fixture();
        let mut identity = directory.clone();
        identity.as_object_mut().unwrap().remove("agents");
        identity["identity_only"] = true.into();
        let (result, requests) = with_test_server(
            |_| {
                vec![
                    TestReply::Resource(identity.clone()),
                    TestReply::Resource(snapshot.clone()),
                    TestReply::Resource(identity.clone()),
                ]
            },
            |config| read_server(config, "test-project", true, None),
        );
        let read = result.unwrap();
        assert_eq!(read.agent_names, ["BlueLake"]);
        assert_eq!(read.reservations[0].id, 1);
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0]["params"]["uri"],
            "resource://project/test-project?format=json&identity_only=true"
        );
        assert_eq!(requests[0]["params"], requests[2]["params"]);

        let mut recreated = identity.clone();
        recreated["created_at"] = "2024-01-01T00:00:00Z".into();
        for after in [recreated, directory] {
            let (result, requests) = with_test_server(
                |_| {
                    vec![
                        TestReply::Resource(identity.clone()),
                        TestReply::Resource(snapshot.clone()),
                        TestReply::Resource(after),
                    ]
                },
                |config| read_server(config, "test-project", true, None),
            );
            assert!(result.unwrap_err().to_string().contains("changed"));
            assert_eq!(requests.len(), 3);
        }
        let (legacy, requests) = with_test_server(
            |_| {
                vec![
                    TestReply::Resource(identity.clone()),
                    TestReply::Resource(serde_json::json!([])),
                ]
            },
            |config| read_server(config, "test-project", true, None),
        );
        assert!(
            legacy
                .unwrap_err()
                .to_string()
                .contains("verified project directory")
        );
        assert_eq!(requests.len(), 2);
        let (scoped, requests) = with_test_server(
            |_| vec![TestReply::Resource(identity.clone())],
            |config| read_server(config, "test-project", true, Some("BlueLake")),
        );
        assert!(scoped.unwrap_err().to_string().contains("projection"));
        assert_eq!(
            requests[0]["params"]["uri"],
            "resource://project/test-project?format=json&agent=BlueLake"
        );
        identity["agents"] = serde_json::json!([]);
        assert!(reservation_directory(&identity, 7, true).is_err());
        assert!(reservation_directory(&serde_json::json!({}), 7, true).is_err());
    }

    #[test]
    fn automatic_reservation_reads_keep_complete_snapshots_and_registered_agents() {
        let (mut project, mut snapshot) = reservation_read_fixture();
        let idle_agent = serde_json::json!({"id":13,"project_id":7,"name":"IdleAgent"});
        project["agents"].as_array_mut().unwrap().push(idle_agent);
        snapshot["reservations"] =
            serde_json::json!((1..=300).map(reservation).collect::<Vec<_>>());
        snapshot["count"] = 300.into();
        let (result, requests) = with_test_server(
            |config| {
                vec![
                    TestReply::Resource(mailbox_payload(config)),
                    TestReply::Resource(project.clone()),
                    TestReply::Resource(snapshot),
                    TestReply::Resource(project),
                    TestReply::Resource(mailbox_payload(config)),
                ]
            },
            |config| {
                try_read_local_mailbox(
                    config,
                    &ProjectSelection::Exact("test-project".into()),
                    true,
                    Some("IdleAgent"),
                )
            },
        );
        let read = result.unwrap().expect("matching daemon selected");
        assert_eq!(read.reservations.len(), 300);
        assert_eq!(read.agent_names, vec!["BlueLake", "IdleAgent"]);
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests[2]["params"]["uri"],
            "resource://file_reservations/test-project?snapshot=true&active_only=true&format=json"
        );
    }

    #[test]
    fn agent_scoped_reservation_reads_ask_only_for_that_agents_identity_gh423() {
        // A server that honours `agent=` returns only the selected name's
        // roster rows; the snapshot's holders still come from the snapshot.
        let (_, snapshot) = reservation_read_fixture();
        let mut scoped = project();
        scoped["agents"] = serde_json::json!([
            {"id":13,"project_id":7,"name":"IdleAgent"},
        ]);
        let (result, requests) = with_test_server(
            |_| {
                vec![
                    TestReply::Resource(scoped.clone()),
                    TestReply::Resource(snapshot),
                    TestReply::Resource(scoped),
                ]
            },
            |config| read_server(config, "test-project", true, Some(" IdleAgent ")),
        );
        let read = result.unwrap();
        assert_eq!(read.agent_names, vec!["BlueLake", "IdleAgent"]);
        assert_eq!(read.reservations.len(), 1);
        assert_eq!(requests.len(), 3);
        for witness in [&requests[0], &requests[2]] {
            assert_eq!(
                witness["params"]["uri"],
                "resource://project/test-project?format=json&agent=IdleAgent"
            );
        }

        // A name that needs escaping stays one query value.
        let (_, requests) = with_test_server(
            |_| vec![TestReply::Resource(project())],
            |config| read_server(config, "test-project", true, Some("Blue&Lake")),
        );
        assert_eq!(
            requests[0]["params"]["uri"],
            format!(
                "resource://project/test-project?format=json&agent={}",
                encode_resource_component("Blue&Lake")
            )
        );
        assert!(
            !requests[0]["params"]["uri"]
                .as_str()
                .unwrap()
                .contains("Blue&Lake")
        );
    }

    #[test]
    fn holder_only_snapshots_keep_registered_agents_and_retired_holders_resolvable() {
        for active_only in [false, true] {
            for with_holder in [false, true] {
                let mut project = project();
                project["agents"] = serde_json::json!([
                    {"id":12,"project_id":7,"name":"BlueLake"},
                    {"id":13,"project_id":7,"name":"IdleAgent"},
                ]);
                let mut snapshot = snapshot(vec![], active_only);
                snapshot["agents"] = serde_json::json!([]);
                if with_holder {
                    let mut row = reservation(1);
                    row["agent_id"] = 14.into();
                    row["agent"] = "RetiredHolder".into();
                    if !active_only {
                        row["released_ts"] = "2026-10-26T01:10:00Z".into();
                    }
                    snapshot["agents"] = serde_json::json!([
                        {"id":14,"project_id":7,"name":"RetiredHolder"},
                    ]);
                    snapshot["reservations"] = serde_json::json!([row]);
                    snapshot["count"] = 1.into();
                }
                let (result, requests) = with_test_server(
                    |_| {
                        vec![
                            TestReply::Resource(project.clone()),
                            TestReply::Resource(snapshot),
                            TestReply::Resource(project),
                        ]
                    },
                    |config| read_server(config, "test-project", active_only, Some("IdleAgent")),
                );
                let read = result.unwrap();
                let mut expected_names = vec!["BlueLake", "IdleAgent"];
                if with_holder {
                    expected_names.push("RetiredHolder");
                    assert_eq!(read.reservations[0].agent, "RetiredHolder");
                }
                assert_eq!(read.agent_names, expected_names);
                assert_eq!(read.reservations.len(), usize::from(with_holder));
                assert_eq!(requests.len(), 3);
            }
        }
    }

    #[test]
    fn holder_only_snapshots_reject_conflicting_registered_holder_names() {
        let (project, mut snapshot) = reservation_read_fixture();
        // The row and snapshot agree internally, but conflict with the same
        // registered identity from the independent project descriptor.
        snapshot["agents"][0]["name"] = "ReboundHolder".into();
        snapshot["reservations"][0]["agent"] = "ReboundHolder".into();
        let (result, requests) = with_test_server(
            |_| vec![TestReply::Resource(project), TestReply::Resource(snapshot)],
            |config| read_server(config, "test-project", true, Some("BlueLake")),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("snapshot holder disagrees with the registered project identity")
        );
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn automatic_reservations_resolve_nested_scope_only_with_the_ancestor_contract() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        let root = mcp_agent_mail_core::resolve_project_path(&directory.path().to_string_lossy())
            .to_string_lossy()
            .into_owned();
        let requested = mcp_agent_mail_core::resolve_project_path(&nested.to_string_lossy())
            .to_string_lossy()
            .into_owned();
        let selection = ProjectSelection::Ancestors(requested.clone());
        let (mut project, mut snapshot) = reservation_read_fixture();
        project["human_key"] = root.clone().into();
        snapshot["project"] = project.clone();
        project["resolution"] =
            serde_json::json!({"kind":"nearest_ancestor","requested_path":requested});
        let (result, requests) = with_test_server(
            |config| {
                vec![
                    TestReply::Resource(ancestor_mailbox_payload(config)),
                    TestReply::Resource(project.clone()),
                    TestReply::Resource(snapshot),
                    TestReply::Resource(project),
                    TestReply::Resource(ancestor_mailbox_payload(config)),
                ]
            },
            |config| try_read_local_mailbox(config, &selection, true, None),
        );
        assert_eq!(result.unwrap().unwrap().project.human_key, root);
        assert_eq!(
            requests[1]["params"]["uri"],
            format!(
                "{}&identity_only=true",
                project_resource_uri(&selection).unwrap()
            )
        );
        assert_eq!(requests[1]["params"]["uri"], requests[3]["params"]["uri"]);
        let (result, requests) = with_test_server(
            |config| vec![TestReply::Resource(mailbox_payload(config))],
            |config| try_read_local_mailbox(config, &selection, true, None),
        );
        assert!(
            result.unwrap().is_none(),
            "older daemon keeps existing local scope resolution"
        );
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn automatic_reservations_refuse_changed_authority_or_incomplete_data() {
        for variant in [
            "roster",
            "project",
            "mailbox",
            "incomplete",
            "missing_project",
        ] {
            let (project, mut snapshot) = reservation_read_fixture();
            let (result, _) =
                with_test_server(
                    |config| {
                        let mut replies = vec![TestReply::Resource(mailbox_payload(config))];
                        if variant == "missing_project" {
                            replies.push(TestReply::Raw(200, serde_json::json!({
                            "jsonrpc":"2.0", "error":{"code":-32002,"message":"not registered"}
                        })));
                            return replies;
                        }
                        replies.push(TestReply::Resource(project.clone()));
                        if variant == "incomplete" {
                            snapshot["complete"] = false.into();
                        }
                        replies.push(TestReply::Resource(snapshot));
                        if variant == "incomplete" {
                            return replies;
                        }
                        let mut after = project;
                        match variant {
                            "roster" => after["agents"][0]["name"] = "RecreatedAgent".into(),
                            "project" => after["created_at"] = "2026-10-27T00:00:00Z".into(),
                            _ => (),
                        }
                        replies.push(TestReply::Resource(after));
                        if variant == "mailbox" {
                            let mut changed = mailbox_payload(config);
                            changed["storage_root"] = "/another/archive".into();
                            replies.push(TestReply::Resource(changed));
                        }
                        replies
                    },
                    |config| {
                        try_read_local_mailbox(
                            config,
                            &ProjectSelection::Exact("test-project".into()),
                            true,
                            None,
                        )
                    },
                );
            assert!(
                result.is_err(),
                "{variant} must never fall back or report empty success"
            );
        }
    }

    #[test]
    fn automatic_reservations_preserve_the_legacy_completeness_bound() {
        for count in [20, LEGACY_RESOURCE_PAGE_MAX] {
            let (project, _) = reservation_read_fixture();
            let (result, requests) = with_test_server(
                |config| {
                    let mut replies = vec![
                        TestReply::Resource(mailbox_payload(config)),
                        TestReply::Resource(project.clone()),
                        TestReply::Resource(serde_json::json!([reservation(1)])),
                        TestReply::Resource(serde_json::json!(
                            (1..=i64::try_from(count).unwrap())
                                .map(reservation)
                                .collect::<Vec<_>>()
                        )),
                    ];
                    if count < LEGACY_RESOURCE_PAGE_MAX {
                        replies.extend([
                            TestReply::Resource(project),
                            TestReply::Resource(mailbox_payload(config)),
                        ]);
                    }
                    replies
                },
                |config| {
                    try_read_local_mailbox(
                        config,
                        &ProjectSelection::Exact("test-project".into()),
                        true,
                        None,
                    )
                },
            );
            assert!(
                requests[3]["params"]["uri"]
                    .as_str()
                    .unwrap()
                    .contains("limit=250&offset=0")
            );
            if count < LEGACY_RESOURCE_PAGE_MAX {
                assert_eq!(result.unwrap().unwrap().reservations.len(), count);
            } else {
                assert!(
                    result.is_err(),
                    "a full legacy page cannot prove a complete listing"
                );
            }
        }
    }

    fn response(uri: &str, value: &Value) -> Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "request-1",
            "result": { "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": value.to_string(),
            }] },
        })
    }

    #[test]
    fn resource_component_encoding_preserves_one_component() {
        assert_eq!(
            encode_resource_component("/tmp/repo?active_only=false#x%2f ü"),
            "%2Ftmp%2Frepo%3Factive_only%3Dfalse%23x%252f%20%C3%BC"
        );
        assert_eq!(encode_resource_component("repo-a_1.~"), "repo-a_1.~");
    }

    #[test]
    fn valid_resource_response_and_empty_list_are_accepted() {
        let uri = "resource://file_reservations/test?format=json";
        let value = serde_json::json!([]);
        assert_eq!(
            validate_resource_response(&response(uri, &value), "request-1", uri, &[]).unwrap(),
            value
        );
        assert!(validate_reservations(&value, true).unwrap().is_empty());
    }

    #[test]
    fn malformed_or_mismatched_resource_envelopes_fail_closed() {
        let uri = "resource://file_reservations/test?format=json";
        let base = response(uri, &serde_json::json!([]));
        let mut bad = Vec::new();
        let mut value = base.clone();
        value["jsonrpc"] = serde_json::json!("1.0");
        bad.push(value);
        let mut value = base.clone();
        value["id"] = serde_json::json!("old-request");
        bad.push(value);
        let mut value = base.clone();
        value["result"]["contents"][0]["uri"] = serde_json::json!("resource://other");
        bad.push(value);
        let mut value = base.clone();
        value["result"]["contents"][0]["text"] = serde_json::json!("not-json");
        bad.push(value);
        let mut value = base.clone();
        value["result"]["contents"] = serde_json::json!([]);
        bad.push(value);
        let mut value = base.clone();
        value["result"]["contents"]
            .as_array_mut()
            .unwrap()
            .push(base["result"]["contents"][0].clone());
        bad.push(value);
        let mut value = base.clone();
        value["result"]["contents"][0]["blob"] = serde_json::json!("ZXJyb3I=");
        bad.push(value);
        let mut value = base.clone();
        value["result"]["isError"] = serde_json::json!(true);
        bad.push(value);
        let mut value = base;
        value["error"] = serde_json::json!({ "code": -32603, "message": "secret" });
        bad.push(value);
        for value in bad {
            assert!(validate_resource_response(&value, "request-1", uri, &[]).is_err());
        }
    }

    #[test]
    fn rpc_rejection_preserves_the_reason_without_credentials_or_terminal_controls() {
        let value = serde_json::json!({
            "jsonrpc": "2.0", "id": "request-1",
            "error": { "code": -32001,
                "message": "project is unavailable: read-test-token https://user:secret@example/mcp/ \u{1b}[31m\nretry later",
                "data": {"private_body":"private-body-must-not-appear"}
            },
        });
        let error =
            validate_resource_response(&value, "request-1", "resource://x", &["read-test-token"])
                .unwrap_err()
                .to_string();
        assert!(error.contains("-32001"));
        assert!(error.contains("project is unavailable"));
        assert!(error.contains("retry later"));
        assert!(!error.contains("read-test-token"));
        assert!(!error.contains("user:secret"));
        assert!(!error.contains("private-body"));
        assert!(!error.contains('\u{1b}'));
        assert!(!error.contains('\n'));
        assert!(!error.contains("authentication"));

        let bounded = resource_error_detail(&"🦀".repeat(2000), &[]);
        assert!(bounded.ends_with("[truncated]"));
        assert!(bounded.chars().count() < RESOURCE_ERROR_MESSAGE_MAX_CHARS + 20);
        let encoded = encode_resource_component("secret/+value");
        assert!(!resource_error_detail(&encoded, &["secret/+value"]).contains(&encoded));
    }

    #[test]
    fn transport_diagnostics_never_echo_urls_credentials_or_peer_bodies() {
        for (message, expected) in [
            (
                "authentication failed (HTTP 403) while calling https://private-token.example/mcp/",
                "authentication failed",
            ),
            (
                "unexpected HTTP status 307 from https://private-token.example/mcp/",
                "refused an HTTP redirect",
            ),
            (
                "unexpected HTTP status 503 from https://private-token.example/mcp/",
                "HTTP status 503",
            ),
            (
                "transport failure calling https://private-token.example/mcp/: reflected-private-body",
                "unavailable or timed out",
            ),
            (
                "request to https://private-token.example/mcp/ timed out after 30s",
                "unavailable or timed out",
            ),
            (
                "malformed HTTP response from https://private-token.example/mcp/: reflected-private-body",
                "HTTP/JSON response was invalid",
            ),
        ] {
            let error = sanitize_transport_error(CliError::Other(message.to_string())).to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private-token"), "{error}");
            assert!(!error.contains("private-body"), "{error}");
        }
    }

    #[test]
    fn project_requires_stored_identity_not_only_a_computed_slug() {
        let value = project();
        assert!(validate_project(&value, "TEST-PROJECT").is_ok());
        assert!(validate_project(&value, "/tmp/agent-mail-reservation-reader-project").is_ok());
        assert!(validate_project(&value, "other-project").is_err());
        assert!(validate_project(&value, "/tmp/agent/mail/reservation/reader/project").is_err());
        let mut missing_epoch = value.clone();
        missing_epoch.as_object_mut().unwrap().remove("created_at");
        assert!(validate_project(&missing_epoch, "test-project").is_err());
        let mut missing_id = value;
        missing_id["id"] = serde_json::json!(0);
        assert!(validate_project(&missing_id, "test-project").is_err());
    }

    #[test]
    fn additional_project_selectors_must_agree_with_the_server_descriptor() {
        let stored = validate_project(&project(), "test-project").unwrap();
        assert!(verify_project_selector(&stored, "test-project").is_ok());
        assert!(
            verify_project_selector(&stored, " /tmp/agent-mail-reservation-reader-project ")
                .is_ok()
        );
        assert!(verify_project_selector(&stored, "different-project").is_err());
        assert!(verify_project_selector(&stored, "").is_err());
    }

    #[test]
    fn canonical_path_aliases_are_verified_without_git_identity_discovery() {
        let cwd = std::env::current_dir().unwrap();
        let mut stored = validate_project(&project(), "test-project").unwrap();
        stored.human_key = std::fs::canonicalize(&cwd)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // Only existing-directory canonicalization is needed; the reader must
        // not discover/create worktree project IDs to accept this alias.
        let alias = cwd.join(".").to_string_lossy().into_owned();
        assert!(verify_project_selector(&stored, &alias).is_ok());
        let missing = cwd
            .join("gh368-unregistered-distinct-project")
            .to_string_lossy()
            .into_owned();
        assert!(verify_project_selector(&stored, &missing).is_err());
    }

    #[test]
    fn rebound_or_recreated_projects_do_not_match() {
        let before = validate_project(&project(), "test-project").unwrap();
        assert!(same_project(&before, &before));
        for (key, replacement) in [
            ("id", serde_json::json!(8)),
            (
                "human_key",
                serde_json::json!("/tmp/different-mailbox-project"),
            ),
            ("created_at", serde_json::json!("2026-10-26T02:00:00Z")),
        ] {
            let mut changed = project();
            changed[key] = replacement;
            let after = validate_project(&changed, "test-project").unwrap();
            assert!(!same_project(&before, &after));
        }
    }

    #[test]
    fn project_roster_keeps_registered_agents_without_leases_and_ambiguities() {
        let mut value = project();
        value["agents"] = serde_json::json!([
            { "id": 12, "name": "BlueLake", "project_id": 7 },
            { "id": 11, "name": "NoLease", "project_id": 7 },
            { "id": 13, "name": "bluelake", "project_id": 7 },
        ]);
        let roster = validate_agent_roster(&value, 7).unwrap();
        assert_eq!(
            roster,
            vec![
                (11, "NoLease".into()),
                (12, "BlueLake".into()),
                (13, "bluelake".into())
            ]
        );

        let mut recreated = value.clone();
        recreated["agents"][0]["id"] = serde_json::json!(14);
        assert_ne!(roster, validate_agent_roster(&recreated, 7).unwrap());
        for bad in [
            serde_json::json!(null),
            serde_json::json!([{ "id": 1, "name": "BlueLake", "project_id": 8 }]),
            serde_json::json!([{ "id": 1, "name": "", "project_id": 7 }]),
            serde_json::json!([{ "name": "BlueLake", "project_id": 7 }]),
            serde_json::json!([
                { "id": 1, "name": "BlueLake", "project_id": 7 },
                { "id": 1, "name": "NoLease", "project_id": 7 },
            ]),
        ] {
            value["agents"] = bad;
            assert!(validate_agent_roster(&value, 7).is_err());
        }
    }

    #[test]
    fn valid_rows_preserve_exclusivity_and_timestamps() {
        let mut shared = reservation(2);
        shared["exclusive"] = serde_json::json!(false);
        shared["released_ts"] = serde_json::json!("2026-10-26T01:30:00Z");
        let rows =
            validate_reservations(&serde_json::json!([reservation(1), shared]), false).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].exclusive);
        assert_eq!(rows[0].released_ts, None);
        assert!(!rows[1].exclusive);
        assert_eq!(
            rows[1].released_ts,
            Some(rows[1].created_ts + 1_800_000_000)
        );
        assert_eq!(rows[1].expires_ts - rows[1].created_ts, 3_600_000_000);
    }

    #[test]
    fn malformed_rows_are_never_silently_dropped_or_defaulted() {
        for key in [
            "id",
            "agent",
            "path_pattern",
            "exclusive",
            "reason",
            "created_ts",
            "expires_ts",
            "released_ts",
        ] {
            let mut row = reservation(1);
            row.as_object_mut().unwrap().remove(key);
            assert!(
                validate_reservations(&serde_json::json!([row]), true).is_err(),
                "missing {key}"
            );
        }
        for (key, replacement) in [
            ("id", serde_json::json!(0)),
            ("id", serde_json::json!("1")),
            ("agent", serde_json::json!("")),
            ("path_pattern", serde_json::json!("")),
            ("exclusive", serde_json::json!(1)),
            ("reason", serde_json::json!(null)),
            ("created_ts", serde_json::json!("bad-date")),
            ("expires_ts", serde_json::json!("2026-10-25T00:00:00Z")),
            ("released_ts", serde_json::json!(42)),
            ("released_ts", serde_json::json!("2026-10-26T01:30:00Z")),
        ] {
            let mut row = reservation(1);
            row[key] = replacement;
            assert!(
                validate_reservations(&serde_json::json!([row]), true).is_err(),
                "invalid {key}"
            );
        }
        assert!(validate_reservations(&serde_json::json!({ "reservations": [] }), true).is_err());
        assert!(
            validate_reservations(&serde_json::json!([reservation(1), reservation(1)]), true,)
                .is_err()
        );
    }

    #[test]
    fn complete_snapshots_cross_the_page_limit_and_keep_retired_holders() {
        let project = validate_project(&project(), "test-project").unwrap();
        let mut value = snapshot((1..=300).map(reservation).collect(), false);
        // The active directory omits this retired identity, but the atomic
        // snapshot still resolves its historical lease by the original ID.
        value["agents"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": 13, "project_id": 7, "name": "RetiredHolder",
            }));
        value["reservations"][299]["agent_id"] = serde_json::json!(13);
        value["reservations"][299]["agent"] = serde_json::json!("RetiredHolder");
        value["reservations"][299]["released_ts"] = serde_json::json!("2026-10-26T01:10:00Z");
        let (holders, rows) = validate_snapshot(&value, &project, false).unwrap();
        assert_eq!(holders.len(), 2);
        assert_eq!(rows.len(), 300);
        assert_eq!(rows[299].agent, "RetiredHolder");
        for legacy_id in [0, -1] {
            value["agents"][1]["id"] = serde_json::json!(legacy_id);
            value["reservations"][299]["agent_id"] = serde_json::json!(legacy_id);
            assert!(validate_snapshot(&value, &project, false).is_ok());
        }
        let oversized = snapshot((1..=10_001).map(reservation).collect(), true);
        assert!(validate_snapshot(&oversized, &project, true).is_err());
    }

    #[test]
    fn legacy_complete_reads_require_a_short_explicit_page() {
        for count in [0, 20, 27, LEGACY_RESOURCE_PAGE_MAX - 1] {
            let value = serde_json::json!(
                (1..=i64::try_from(count).unwrap())
                    .map(reservation)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                validate_complete_legacy_reservations(&value, true)
                    .unwrap()
                    .len(),
                count
            );
        }
        let full = serde_json::json!((1..=250).map(reservation).collect::<Vec<_>>());
        assert!(validate_legacy_reservation_page(&full, true).is_ok());
        let error = validate_complete_legacy_reservations(&full, true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("full 250-row legacy reservation page")
        );
        let oversized = serde_json::json!((1..=251).map(reservation).collect::<Vec<_>>());
        assert!(validate_legacy_reservation_page(&oversized, true).is_err());
        assert!(validate_complete_legacy_reservations(&oversized, true).is_err());
    }

    #[test]
    fn legacy_protocol_requires_valid_rows_and_never_accepts_an_envelope_as_a_page() {
        let mut row = reservation(1);
        // The released server does not return snapshot-only holder/project IDs.
        let fields = row.as_object_mut().unwrap();
        fields.remove("agent_id");
        fields.remove("project_id");
        row["agent"] = serde_json::json!("RetiredHolder");
        let rows =
            validate_complete_legacy_reservations(&serde_json::json!([row.clone()]), true).unwrap();
        assert_eq!(rows[0].agent, "RetiredHolder");
        row["exclusive"] = serde_json::json!("true");
        assert!(validate_legacy_reservation_page(&serde_json::json!([row]), true).is_err());
        for value in [
            serde_json::json!(null),
            snapshot(vec![reservation(1)], true),
            serde_json::json!({"reservations": []}),
            serde_json::json!([reservation(1), reservation(1)]),
        ] {
            assert!(validate_complete_legacy_reservations(&value, true).is_err());
        }
    }

    #[test]
    fn snapshot_authority_rejects_partial_foreign_and_stale_rows() {
        let project = validate_project(&project(), "test-project").unwrap();
        let valid = snapshot(vec![reservation(1)], true);
        assert!(validate_snapshot(&valid, &project, true).is_ok());
        assert!(validate_snapshot(&serde_json::json!([reservation(1)]), &project, true).is_err());
        for (pointer, replacement) in [
            ("/schema_version", serde_json::json!(2)),
            ("/complete", serde_json::json!(false)),
            ("/active_only", serde_json::json!(false)),
            ("/count", serde_json::json!(2)),
            ("/captured_ts", serde_json::json!("not-a-timestamp")),
            ("/captured_ts", serde_json::json!("2026-10-26T02:00:00Z")),
            (
                "/project/created_at",
                serde_json::json!("2026-10-26T02:00:00Z"),
            ),
            ("/agents/0/project_id", serde_json::json!(8)),
            ("/reservations/0/project_id", serde_json::json!(8)),
            ("/reservations/0/agent_id", serde_json::json!(99)),
            ("/reservations/0/agent", serde_json::json!("AnotherHolder")),
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                validate_snapshot(&invalid, &project, true).is_err(),
                "{pointer}"
            );
        }
        let uri = "resource://file_reservations/test-project?snapshot=true";
        let mut oversized = response(uri, &valid);
        oversized["result"]["contents"][0]["text"] =
            serde_json::json!(" ".repeat(FILE_RESERVATION_SNAPSHOT_MAX_BYTES + 1));
        assert!(validate_resource_response(&oversized, "request-1", uri, &[]).is_err());
    }
}
