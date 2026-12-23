//! Step 3: Scrub snapshot — per-preset redaction of secrets, ack state, etc.
//!
//! Three presets: `standard`, `strict`, `archive`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use mcp_agent_mail_db::DbConn;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlmodel_core::Value as SqlValue;

use crate::{ScrubPreset, ShareError};

type Conn = DbConn;

#[derive(Debug, Clone)]
struct ProjectPathRedaction {
    original: String,
    replacement: String,
    /// Set for a slug, which is not replaced from the middle of a word: the
    /// project `/a/b` does not change `extra-bold`.
    slug: Option<Regex>,
}

/// Keys to remove from attachment metadata dicts during scrubbing.
const ATTACHMENT_REDACT_KEYS: &[&str] = &[
    "download_url",
    "headers",
    "authorization",
    "signed_url",
    "bearer_token",
];

/// Compiled secret-detection regexes (built once, reused).
static SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        // GitHub tokens
        Regex::new(r"(?i)ghp_[A-Za-z0-9]{36,}").unwrap_or_else(|_| unreachable!()),
        Regex::new(r"(?i)github_pat_[A-Za-z0-9_]{20,}").unwrap_or_else(|_| unreachable!()),
        // Slack tokens
        Regex::new(r"(?i)xox[baprs]-[A-Za-z0-9\-]{10,}").unwrap_or_else(|_| unreachable!()),
        // Anthropic API keys (must precede generic sk- pattern)
        Regex::new(r"(?i)sk-ant-[A-Za-z0-9\-]{20,}").unwrap_or_else(|_| unreachable!()),
        // Stripe API keys
        Regex::new(r"(?i)(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}")
            .unwrap_or_else(|_| unreachable!()),
        // OpenAI / generic sk- keys
        Regex::new(r"(?i)sk-[A-Za-z0-9]{20,}").unwrap_or_else(|_| unreachable!()),
        // Bearer tokens
        Regex::new(r"(?i)bearer\s+[A-Za-z0-9_\-\./+=]{16,}").unwrap_or_else(|_| unreachable!()),
        // URL-embedded basic auth credentials (broader URI support)
        Regex::new(r"(?i)[a-z][a-z0-9+.-]*://[^/\s@]+:[^@\s/]+@")
            .unwrap_or_else(|_| unreachable!()),
        // Environment-variable references likely to contain secrets
        Regex::new(r"(?i)\$[A-Z_][A-Z0-9_]*(?:SECRET|TOKEN|KEY|PASSWORD)[A-Z0-9_]*")
            .unwrap_or_else(|_| unreachable!()),
        // JWTs (three base64url segments)
        Regex::new(r"eyJ[0-9A-Za-z_-]+\.[0-9A-Za-z_-]+\.[0-9A-Za-z_-]+")
            .unwrap_or_else(|_| unreachable!()),
        // AWS access key IDs (always start with AKIA)
        Regex::new(r"AKIA[0-9A-Z]{16}").unwrap_or_else(|_| unreachable!()),
        // Azure connection strings
        Regex::new(r"(?i)(?:AccountKey|SharedAccessKey)=[A-Za-z0-9+/=]{20,}")
            .unwrap_or_else(|_| unreachable!()),
        // GCP service-account private key IDs
        Regex::new(r#""private_key_id"\s*:\s*"[a-f0-9]{40}""#).unwrap_or_else(|_| unreachable!()),
        // Google API keys
        Regex::new(r"AIza[0-9A-Za-z\-_]{35}").unwrap_or_else(|_| unreachable!()),
        // npm tokens
        Regex::new(r"(?i)npm_[A-Za-z0-9]{36,}").unwrap_or_else(|_| unreachable!()),
        // PEM private keys (multi-line block)
        Regex::new(r"(?s)-----BEGIN[A-Z ]* PRIVATE KEY-----.*?-----END[A-Z ]* PRIVATE KEY-----")
            .unwrap_or_else(|_| unreachable!()),
        // GitLab tokens
        Regex::new(r"glpat-[A-Za-z0-9\-_]{20,}").unwrap_or_else(|_| unreachable!()),
        // Secret assignments: `HTTP_BEARER_TOKEN=...`, `sender_token: ...`,
        // `"api_key": "..."` (a pasted .env line, an agent's own sender token).
        // The name must end in a secret word, so `token_count=...` is not one;
        // the value needs 16+ characters, so prose like "token: required"
        // survives; and `[` is excluded so an earlier `[REDACTED]` is final.
        // Kept last: specific patterns above redact first.
        Regex::new(
            r#"(?i)\b[a-z0-9_\-]*(?:secret|token|password|passwd|api[_\-]?key|private[_\-]?key|access[_\-]?key)["']?\s*[:=]\s*["']?[^\s"',;\[\]]{16,}"#,
        )
        .unwrap_or_else(|_| unreachable!()),
    ]
});

fn normalize_redact_key(key: &str) -> String {
    key.chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '\0')
        .flat_map(char::to_lowercase)
        .collect()
}

static NORMALIZED_ATTACHMENT_REDACT_KEYS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    ATTACHMENT_REDACT_KEYS
        .iter()
        .map(|k| normalize_redact_key(k))
        .collect()
});

/// Per-preset configuration flags.
struct ScrubConfig {
    redact_body: bool,
    body_placeholder: Option<&'static str>,
    drop_attachments: bool,
    scrub_secrets: bool,
    redact_project_paths: bool,
    clear_ack_state: bool,
    clear_recipient_state: bool,
    drop_recipient_metadata: bool,
    /// Remove BCC recipients, whom only the sender and they themselves may know.
    drop_blind_copies: bool,
    clear_file_reservations: bool,
    clear_agent_links: bool,
    /// Drop the global `tool_metrics_snapshots` telemetry. This table is not
    /// keyed by project, so it survives project scoping and would otherwise ship
    /// cross-project tool usage (names, capabilities, latencies, call/error
    /// counts) in a shared bundle. Cleared for sharing presets; kept for the
    /// full-fidelity archive preset.
    clear_tool_metrics: bool,
}

const fn preset_config(preset: ScrubPreset) -> ScrubConfig {
    match preset {
        ScrubPreset::Standard => ScrubConfig {
            redact_body: false,
            body_placeholder: None,
            drop_attachments: false,
            scrub_secrets: true,
            redact_project_paths: true,
            clear_ack_state: true,
            clear_recipient_state: true,
            drop_recipient_metadata: false,
            drop_blind_copies: true,
            clear_file_reservations: true,
            clear_agent_links: true,
            clear_tool_metrics: true,
        },
        ScrubPreset::Strict => ScrubConfig {
            redact_body: true,
            body_placeholder: Some("[Message body redacted]"),
            drop_attachments: true,
            scrub_secrets: true,
            redact_project_paths: true,
            clear_ack_state: true,
            clear_recipient_state: false,
            drop_recipient_metadata: true,
            drop_blind_copies: true,
            clear_file_reservations: true,
            clear_agent_links: true,
            clear_tool_metrics: true,
        },
        ScrubPreset::Archive => ScrubConfig {
            redact_body: false,
            body_placeholder: None,
            drop_attachments: false,
            scrub_secrets: false,
            redact_project_paths: false,
            clear_ack_state: false,
            clear_recipient_state: false,
            drop_recipient_metadata: false,
            drop_blind_copies: false,
            clear_file_reservations: false,
            clear_agent_links: false,
            clear_tool_metrics: false,
        },
    }
}

/// Summary of scrub operations performed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrubSummary {
    pub preset: String,
    pub pseudonym_salt: String,
    pub agents_total: i64,
    pub agents_pseudonymized: i64,
    pub ack_flags_cleared: i64,
    pub recipients_cleared: i64,
    pub file_reservations_removed: i64,
    pub agent_links_removed: i64,
    pub secrets_replaced: i64,
    pub attachments_sanitized: i64,
    pub bodies_redacted: i64,
    pub attachments_cleared: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DerivedExportArtifacts {
    has_search_index: bool,
    has_materialized_views: bool,
    has_fts_overview: bool,
    has_shadow_columns: bool,
}

impl DerivedExportArtifacts {
    pub(crate) const fn any(self) -> bool {
        self.has_search_index
            || self.has_materialized_views
            || self.has_fts_overview
            || self.has_shadow_columns
    }
}

/// Apply scrub operations to a snapshot database according to the given preset.
///
/// Operates in-place on the provided snapshot file.
///
/// Null every agent's registration token in a snapshot.
///
/// Share exports run this whatever the scrub preset: the tokens are sender
/// credentials and a published bundle is public, while the `archive` preset
/// otherwise keeps them so a private `archive save` restores losslessly.
/// Returns the number of tokens removed.
///
/// # Errors
///
/// - [`ShareError::Sqlite`] on any SQLite error.
pub fn clear_registration_tokens(snapshot_path: &Path) -> Result<i64, ShareError> {
    let snapshot_path = crate::require_real_share_sqlite_path(snapshot_path)?;
    let path_str = snapshot_path.display().to_string();
    let conn = Conn::open_file(&path_str).map_err(|e| ShareError::Sqlite {
        message: format!("cannot open snapshot {path_str}: {e}"),
    })?;
    conn.execute_raw("BEGIN IMMEDIATE")
        .map_err(|_| ShareError::Sqlite {
            message: "cannot begin registration-token cleanup".to_string(),
        })?;
    let result = clear_registration_tokens_from_conn(&conn).and_then(|cleared| {
        conn.execute_raw("COMMIT").map_err(|_| ShareError::Sqlite {
            message: "cannot commit registration-token cleanup".to_string(),
        })?;
        Ok(cleared)
    });
    if result.is_err() {
        let _ = conn.execute_raw("ROLLBACK");
    }
    result
}

/// The caller owns the transaction, including catalog inspection and readback.
/// Identifier case is not credential absence. Nor does an affected-row count
/// prove that a trigger or driver actually removed every token.
fn clear_registration_tokens_from_conn(conn: &Conn) -> Result<i64, ShareError> {
    if !private_export_table_exists(conn, "agents")? {
        return Ok(0);
    }
    let columns = conn
        .query_sync("PRAGMA table_info(agents)", &[])
        .map_err(|_| ShareError::Sqlite {
            message: "cannot inspect registration-token columns".to_string(),
        })?;
    if columns.is_empty() {
        return Err(ShareError::Validation {
            message: "cannot establish registration-token column authority".to_string(),
        });
    }
    let mut token_columns = 0;
    for column in columns {
        let name = column
            .get_named::<String>("name")
            .map_err(|_| ShareError::Validation {
                message: "invalid registration-token column metadata".to_string(),
            })?;
        if name.eq_ignore_ascii_case("registration_token") {
            token_columns += 1;
        }
    }
    if token_columns == 0 {
        return Ok(0);
    }
    if token_columns != 1 {
        return Err(ShareError::Validation {
            message: "ambiguous registration-token column authority".to_string(),
        });
    }
    let cleared = exec_count(
        conn,
        "UPDATE agents SET registration_token = NULL WHERE registration_token IS NOT NULL",
        &[],
    )
    .map_err(|_| ShareError::Sqlite {
        message: "registration-token cleanup failed".to_string(),
    })?;
    let remaining = conn
        .query_sync(
            "SELECT 1 FROM agents WHERE registration_token IS NOT NULL LIMIT 1",
            &[],
        )
        .map_err(|_| ShareError::Sqlite {
            message: "cannot verify registration-token cleanup".to_string(),
        })?;
    if !remaining.is_empty() {
        return Err(ShareError::Validation {
            message: "registration tokens were not cleared; export refused".to_string(),
        });
    }
    Ok(cleared)
}

/// # Errors
///
/// - [`ShareError::Sqlite`] on any SQLite error.
pub fn scrub_snapshot(
    snapshot_path: &Path,
    preset: ScrubPreset,
) -> Result<ScrubSummary, ShareError> {
    scrub_snapshot_redacting(snapshot_path, preset, &[])
}

/// [`scrub_snapshot`], also redacting the paths of `scoped_out_projects`
/// (`(slug, human_key)` pairs). Project scoping deletes the other projects
/// before the scrub runs, so their paths would otherwise drop off the
/// redaction list while kept messages can still mention them.
///
/// # Errors
///
/// - [`ShareError::Sqlite`] on any SQLite error.
pub fn scrub_snapshot_redacting(
    snapshot_path: &Path,
    preset: ScrubPreset,
    scoped_out_projects: &[(String, String)],
) -> Result<ScrubSummary, ShareError> {
    let cfg = preset_config(preset);
    let snapshot_path = crate::require_real_share_sqlite_path(snapshot_path)?;
    let path_str = snapshot_path.display().to_string();
    let conn = Conn::open_file(&path_str).map_err(|e| ShareError::Sqlite {
        message: format!("cannot open snapshot {path_str}: {e}"),
    })?;
    let derived_artifacts = detect_derived_export_artifacts(&conn)?;

    conn.execute_raw("PRAGMA foreign_keys = ON")
        .map_err(|e| ShareError::Sqlite {
            message: format!("PRAGMA foreign_keys failed: {e}"),
        })?;

    conn.execute_raw("BEGIN IMMEDIATE")
        .map_err(|e| ShareError::Sqlite {
            message: format!("BEGIN transaction failed: {e}"),
        })?;

    let result = (|| {
        // Count agents
        let agents_total = count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM agents")?;

        // Clear ack state
        let ack_flags_cleared = if cfg.clear_ack_state {
            exec_count(&conn, "UPDATE messages SET ack_required = 0", &[])?
        } else {
            0
        };

        // Standard exports preserve the visible recipients but clear per-recipient
        // read/ack state. Strict exports must remove recipient metadata entirely
        // from the bundled database, not merely hide it in rendered HTML.
        let blind_copies_removed = if cfg.drop_blind_copies {
            drop_blind_copies(&conn)?
        } else {
            0
        };
        let other_recipients_cleared = if cfg.drop_recipient_metadata {
            let removed = exec_count(&conn, "DELETE FROM message_recipients", &[])?;
            if column_exists(&conn, "messages", "recipients_json")? {
                exec_count(
                    &conn,
                    "UPDATE messages SET recipients_json = ?",
                    &[SqlValue::Text(empty_recipients_json())],
                )?;
            }
            if table_exists(&conn, "inbox_stats")? {
                // These aggregates are computed from recipient rows, so keeping
                // them after strict recipient scrubbing would leak recipient
                // activity despite the row-level metadata being removed.
                exec_count(&conn, "DELETE FROM inbox_stats", &[])?;
            }
            removed
        } else if cfg.clear_recipient_state {
            if table_exists(&conn, "inbox_stats")? {
                // Per-agent unread and ack-pending counts are that same
                // read/ack state in aggregate (and project scoping rebuilt
                // them from the unscrubbed rows), so they go with it.
                exec_count(&conn, "DELETE FROM inbox_stats", &[])?;
            }
            exec_count(
                &conn,
                "UPDATE message_recipients SET read_ts = NULL, ack_ts = NULL",
                &[],
            )?
        } else {
            0
        };
        let recipients_cleared = blind_copies_removed + other_recipients_cleared;

        // Delete file reservations (child table first to satisfy FK constraint)
        let file_reservations_removed = if cfg.clear_file_reservations {
            if table_exists(&conn, "file_reservation_releases")? {
                exec_count(&conn, "DELETE FROM file_reservation_releases", &[])?;
            }
            exec_count(&conn, "DELETE FROM file_reservations", &[])?
        } else {
            0
        };

        // Delete agent links
        let agent_links_removed = if cfg.clear_agent_links {
            if table_exists(&conn, "agent_links")? {
                exec_count(&conn, "DELETE FROM agent_links", &[])?
            } else {
                0
            }
        } else {
            0
        };

        // Drop global tool telemetry. `tool_metrics_snapshots` is not keyed by
        // project, so project scoping never filters it; left in place it would
        // ship cross-project tool usage (names, capabilities, latencies, call /
        // error counts) inside a shared bundle. Cleared for sharing presets.
        if cfg.clear_tool_metrics && table_exists(&conn, "tool_metrics_snapshots")? {
            exec_count(&conn, "DELETE FROM tool_metrics_snapshots", &[])?;
        }

        let project_path_redactions = if cfg.redact_project_paths {
            redact_project_paths(&conn, scoped_out_projects)?
        } else {
            Vec::new()
        };
        if !project_path_redactions.is_empty() {
            for column in [
                RedactTextColumn::AgentTaskDescription,
                RedactTextColumn::SiblingSuggestionRationale,
                // These cannot hold a path, but they can hold a slug.
                RedactTextColumn::MessageThreadId,
                RedactTextColumn::MessageTopic,
                RedactTextColumn::MessageRecipients,
            ] {
                redact_project_paths_in_text_column(&conn, column, &project_path_redactions)?;
            }
        }

        // Iterate messages and scrub in chunks to avoid OOM
        let mut secrets_replaced: i64 = 0;
        // Strict means no attachment metadata, including malformed JSON, SQL
        // NULL/BLOB values, or a JSON value with the wrong shape. Parsing first
        // used to classify all of these as an empty array and leave the raw
        // value in the downloadable database. Clear the column independently
        // of decoding, inside the same transaction as the other redactions.
        let attachments_cleared = if cfg.drop_attachments {
            let count = count_scalar(
                &conn,
                "SELECT COUNT(*) AS cnt FROM messages \
                 WHERE attachments IS NULL OR attachments != '[]'",
            )?;
            exec_count(&conn, "UPDATE messages SET attachments = '[]'", &[])?;
            if !conn
                .query_sync(
                    "SELECT 1 FROM messages WHERE attachments IS NULL OR attachments != '[]' LIMIT 1",
                    &[],
                )
                .map_err(|error| ShareError::Sqlite {
                    message: format!("verify strict attachment redaction: {error}"),
                })?
                .is_empty()
            {
                return Err(ShareError::Validation {
                    message: "strict attachment redaction did not clear every message".to_string(),
                });
            }
            count
        } else {
            0
        };
        let mut attachments_sanitized: i64 = attachments_cleared;
        let mut bodies_redacted: i64 = 0;

        // Legacy imports can contain zero or negative IDs. The first page has
        // no lower bound, rather than silently skipping their private content.
        let mut last_id: Option<i64> = None;
        while scrub_mutates_export_artifacts(&cfg) {
            let (sql, params) = match last_id {
                Some(id) => (
                    "SELECT id, subject, body_md, attachments, typeof(subject) AS subject_type, typeof(body_md) AS body_md_type, typeof(attachments) AS attachments_type FROM messages WHERE id > ? ORDER BY id ASC LIMIT 500",
                    vec![SqlValue::BigInt(id)],
                ),
                None => (
                    "SELECT id, subject, body_md, attachments, typeof(subject) AS subject_type, typeof(body_md) AS body_md_type, typeof(attachments) AS attachments_type FROM messages ORDER BY id ASC LIMIT 500",
                    Vec::new(),
                ),
            };
            let message_rows = conn
                .query_sync(sql, &params)
                .map_err(|e| ShareError::Sqlite {
                    message: format!("SELECT messages failed: {e}"),
                })?;

            if message_rows.is_empty() {
                break;
            }

            // Collect messages to process (avoid borrowing conn during iteration)
            let messages: Vec<(i64, String, String, String)> = message_rows
                .iter()
                .map(|row| {
                    let id = row
                        .get_named::<i64>("id")
                        .map_err(|_| ShareError::Validation {
                            message: "message export requires an integer identity".to_string(),
                        })?;
                    let text = |column: &str| {
                        let storage_type = row
                            .get_named::<String>(&format!("{column}_type"))
                            .map_err(|_| ShareError::Validation {
                                message: format!(
                                    "cannot inspect message {id} export column {column}"
                                ),
                            })?;
                        if !matches!(storage_type.as_str(), "text" | "null") {
                            return Err(ShareError::Validation {
                                message: format!(
                                    "message {id} has non-text export column {column}"
                                ),
                            });
                        }
                        row.get_named::<Option<String>>(column)
                            .map(Option::unwrap_or_default)
                            .map_err(|_| ShareError::Validation {
                                message: format!(
                                    "message {id} has non-text export column {column}"
                                ),
                            })
                    };
                    Ok((id, text("subject")?, text("body_md")?, text("attachments")?))
                })
                .collect::<Result<_, ShareError>>()?;

            for (msg_id, subject_original, body_original, attachments_value) in &messages {
                last_id = Some(*msg_id);
                let mut subject = subject_original.clone();
                let mut body = body_original.clone();
                let mut subj_replacements: i64 = 0;
                let mut body_replacements: i64 = 0;

                if cfg.scrub_secrets {
                    let (s, sr) = scrub_text(&subject);
                    subject = s;
                    subj_replacements = sr;
                    let (b, br) = scrub_text(&body);
                    body = b;
                    body_replacements = br;
                }
                if !project_path_redactions.is_empty() {
                    subject = redact_project_paths_in_text(&subject, &project_path_redactions);
                    body = redact_project_paths_in_text(&body, &project_path_redactions);
                }
                secrets_replaced += subj_replacements + body_replacements;

                // Parse attachments JSON
                let mut attachments_data = parse_attachments_json(attachments_value).map_err(|()| {
                    ShareError::Validation {
                        // Do not put the raw metadata or parse error in logs:
                        // either can contain the very secret being scrubbed.
                        message: format!("message {msg_id} has invalid attachment metadata; sharing export refused"),
                    }
                })?;
                let mut attachments_updated = false;
                let mut attachment_replacements: i64 = 0;

                // Scrub secrets in attachment structure
                if cfg.scrub_secrets && !attachments_data.is_empty() {
                    let (sanitized, rep_count, keys_removed) =
                        scrub_structure(&Value::Array(attachments_data.clone()), 0);
                    attachment_replacements += rep_count;
                    if let Value::Array(arr) = sanitized
                        && arr != attachments_data
                    {
                        attachments_data = arr;
                        attachments_updated = true;
                    }
                    if keys_removed > 0 {
                        attachments_updated = true;
                    }
                }
                if !project_path_redactions.is_empty() && !attachments_data.is_empty() {
                    let sanitized = redact_project_paths_in_value(
                        &Value::Array(attachments_data.clone()),
                        0,
                        &project_path_redactions,
                    );
                    if let Value::Array(arr) = sanitized
                        && arr != attachments_data
                    {
                        attachments_data = arr;
                        attachments_updated = true;
                    }
                }

                // Publish the representation actually inspected, even when no
                // decoded value changed. JSON object parsing discards shadowed
                // duplicate keys: leaving the original bytes would retain their
                // uninspected private values. This also normalizes the supported
                // legacy string-encoded array instead of retaining a second
                // representation that downstream readers may interpret differently.
                let sanitized_json = crate::encode_json(
                    &attachments_data,
                    "scrubbed attachments serialization failed",
                )?;
                if sanitized_json != *attachments_value {
                    attachments_updated = true;
                    exec_count(
                        &conn,
                        "UPDATE messages SET attachments = ? WHERE id = ?",
                        &[SqlValue::Text(sanitized_json), SqlValue::BigInt(*msg_id)],
                    )?;
                }

                // Write back subject changes
                if subject != *subject_original {
                    exec_count(
                        &conn,
                        "UPDATE messages SET subject = ? WHERE id = ?",
                        &[SqlValue::Text(subject), SqlValue::BigInt(*msg_id)],
                    )?;
                }

                // Redact body or write back secret-scrubbed body
                if cfg.redact_body {
                    let placeholder = cfg
                        .body_placeholder
                        .unwrap_or("[Message body redacted]")
                        .to_string();
                    if *body_original != placeholder {
                        bodies_redacted += 1;
                        exec_count(
                            &conn,
                            "UPDATE messages SET body_md = ? WHERE id = ?",
                            &[SqlValue::Text(placeholder), SqlValue::BigInt(*msg_id)],
                        )?;
                    }
                } else if body != *body_original {
                    exec_count(
                        &conn,
                        "UPDATE messages SET body_md = ? WHERE id = ?",
                        &[SqlValue::Text(body), SqlValue::BigInt(*msg_id)],
                    )?;
                }

                secrets_replaced += attachment_replacements;
                if attachments_updated || attachment_replacements > 0 {
                    attachments_sanitized += 1;
                }
            }
        }

        // Secret-scrub the free-text columns that aren't message bodies. Agent
        // task descriptions and sibling-suggestion rationales can carry tokens /
        // keys just like a message body (e.g. "deploying with ghp_… to prod"),
        // and the in-browser viewer loads the raw DB, so the static-HTML defense
        // doesn't protect them. Path redaction already ran on these columns
        // above; this applies the same secret scanning messages get.
        if cfg.scrub_secrets {
            secrets_replaced +=
                scrub_secrets_in_text_column(&conn, RedactTextColumn::AgentTaskDescription)?;
            secrets_replaced +=
                scrub_secrets_in_text_column(&conn, RedactTextColumn::SiblingSuggestionRationale)?;
            // The viewer also uses the thread ID as a page name and in links.
            secrets_replaced +=
                scrub_secrets_in_text_column(&conn, RedactTextColumn::MessageThreadId)?;
            secrets_replaced +=
                scrub_secrets_in_text_column(&conn, RedactTextColumn::MessageTopic)?;
            // Sharing presets clear credentials regardless of their spelling or
            // encoding. Verify within this transaction so a refused cleanup also
            // rolls back bodies, recipients, paths, and other scrub mutations.
            // The private Archive preset never enters this secret-scrub branch.
            secrets_replaced += clear_registration_tokens_from_conn(&conn)?;
            // The replay cache and recovery envelope retain pre-scrub copies
            // of bodies, recipients, attachments and credentials. They are not
            // viewer data. Full bundle rebuilding already omits these fields;
            // the public scrub API must also remove them when handed a raw
            // snapshot directly. Remove them in this same transaction.
            clear_private_runtime_state(&conn, cfg.drop_recipient_metadata)?;
        }

        // Generate a stable salt for pseudonymization reproducibility (matches Python).
        let pseudonym_salt = preset.as_str().to_string();
        Ok(ScrubSummary {
            preset: preset.as_str().to_string(),
            pseudonym_salt,
            agents_total,
            agents_pseudonymized: 0,
            ack_flags_cleared,
            recipients_cleared,
            file_reservations_removed,
            agent_links_removed,
            secrets_replaced,
            attachments_sanitized,
            bodies_redacted,
            attachments_cleared,
        })
    })();

    match result {
        Ok(summary) => {
            conn.execute_raw("COMMIT").map_err(|e| ShareError::Sqlite {
                message: format!("COMMIT failed: {e}"),
            })?;
            if scrub_mutates_export_artifacts(&cfg) && derived_artifacts.any() {
                refresh_derived_export_artifacts(&snapshot_path, derived_artifacts)?;
            }
            Ok(summary)
        }
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            Err(err)
        }
    }
}

/// Remove operational payloads when directly scrubbing a raw sharing snapshot.
/// The caller owns the transaction. Archive scrubbing preserves these values;
/// this does not change the separate bundle rebuild's known-table projection.
fn clear_private_runtime_state(
    conn: &Conn,
    drop_recipient_metadata: bool,
) -> Result<(), ShareError> {
    // Shared receipts are created lazily on reader activity. Even a receipt
    // whose timestamps are NULL discloses which agent accessed the mailbox,
    // so sharing presets must remove the rows, not merely clear read/ack times.
    // Standard retains the shared TO/CC address; strict removes that authority
    // too. Keep events and receipts before delivery parents for FK safety.
    for table in [
        "idempotency_keys",
        "proof_gate_consumed_nonces",
        "inbox_delivery_events",
        // This ledger also identifies recipients and retains observation times
        // and route/path fingerprints after ordinary receipts are scrubbed.
        "message_delivery_signal_receipts",
        "project_mailbox_receipts",
        "project_mailbox_deliveries",
        // Deleting delivery events can create loss markers. Clear these after
        // the events: they retain recipient activity even without event rows.
        "inbox_delivery_cursor_state",
        // Coordination mutations can enqueue complete pre-scrub snapshots.
        // Clear their durable retry payloads after all source state is scrubbed.
        "recovery_receipt_outbox",
        "recovery_contact_outbox",
        "recovery_product_outbox",
    ] {
        if table == "project_mailbox_deliveries" && !drop_recipient_metadata {
            continue;
        }
        if !private_export_table_exists(conn, table)? {
            continue;
        }
        exec_count(conn, &format!("DELETE FROM \"{table}\""), &[])?;
        // Do not use affected-row counts as proof: the runtime engine can
        // report zero for a successful mutation. Read back the actual table.
        let remaining = conn
            .query_sync(&format!("SELECT 1 FROM \"{table}\" LIMIT 1"), &[])
            .map_err(|error| ShareError::Sqlite {
                message: format!("verify private export table {table}: {error}"),
            })?;
        if !remaining.is_empty() {
            return Err(ShareError::Validation {
                message: format!("private export table {table} was not cleared"),
            });
        }
    }

    // Recovery metadata is deliberately opaque and may include fields added
    // by a newer server. Do not attempt to sanitize a partial field allowlist:
    // the normal message columns already supply the static viewer's content.
    let columns = conn
        .query_sync("PRAGMA table_info(messages)", &[])
        .map_err(|error| ShareError::Sqlite {
            message: format!("inspect message recovery metadata for export: {error}"),
        })?;
    if columns.is_empty() {
        return Err(ShareError::Validation {
            message: "cannot inspect message columns for private export cleanup".to_string(),
        });
    }
    let mut has_metadata = false;
    for column in columns {
        let name = column
            .get_named::<String>("name")
            .map_err(|error| ShareError::Sqlite {
                message: format!("read export message column name: {error}"),
            })?;
        has_metadata |= name.eq_ignore_ascii_case("archive_metadata_json");
    }
    if has_metadata {
        exec_count(
            conn,
            "UPDATE messages SET archive_metadata_json = NULL \
             WHERE archive_metadata_json IS NOT NULL",
            &[],
        )?;
        let remaining = conn
            .query_sync(
                "SELECT 1 FROM messages WHERE archive_metadata_json IS NOT NULL LIMIT 1",
                &[],
            )
            .map_err(|error| ShareError::Sqlite {
                message: format!("verify cleared export recovery metadata: {error}"),
            })?;
        if !remaining.is_empty() {
            return Err(ShareError::Validation {
                message: "message recovery metadata was not cleared for export".to_string(),
            });
        }
    }
    Ok(())
}

/// Missing legacy tables are allowed; failed inspection is not proof of absence.
/// Reject a view masquerading as runtime state instead of silently skipping it.
fn private_export_table_exists(conn: &Conn, table: &str) -> Result<bool, ShareError> {
    let rows = conn
        .query_sync(
            "SELECT type FROM sqlite_master WHERE name = ? COLLATE NOCASE",
            &[SqlValue::Text(table.to_string())],
        )
        .map_err(|error| ShareError::Sqlite {
            message: format!("inspect private export table {table}: {error}"),
        })?;
    if rows.is_empty() {
        return Ok(false);
    }
    if rows.len() != 1
        || rows[0]
            .get_named::<String>("type")
            .map_err(|error| ShareError::Sqlite {
                message: format!("read private export table type for {table}: {error}"),
            })?
            != "table"
    {
        return Err(ShareError::Validation {
            message: format!("private export object {table} must be a table"),
        });
    }
    Ok(true)
}

/// Scan text for secret patterns and replace with `[REDACTED]`.
///
/// Returns `(scrubbed_text, replacement_count)`.
///
/// This is the same scanner used by `scrub_snapshot` but exposed for
/// use by the static rendering pipeline as a defense-in-depth measure.
#[must_use]
pub fn scan_for_secrets(input: &str) -> (String, i64) {
    scrub_text(input)
}

/// Replace secret patterns in text with `[REDACTED]`.
/// Returns `(scrubbed_text, replacement_count)`.
fn scrub_text(input: &str) -> (String, i64) {
    let mut result = input.to_string();
    let mut count: i64 = 0;
    for pattern in SECRET_PATTERNS.iter() {
        // Optimization: check count first to avoid unnecessary allocation/replacement
        // logic if the pattern is not present.
        let matches = pattern.find_iter(&result).count();
        if matches > 0 {
            count += matches as i64;
            result = pattern.replace_all(&result, "[REDACTED]").to_string();
        }
    }
    (result, count)
}

/// Parse attachments field as JSON array, handling string-encoded JSON.
fn parse_attachments_json(value: &str) -> Result<Vec<Value>, ()> {
    if value.trim().is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_str::<Value>(value) {
        Ok(Value::Array(arr)) => Ok(arr),
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(Value::Array(arr)) => Ok(arr),
            _ => Err(()),
        },
        _ => Err(()),
    }
}

/// Recursively scrub secrets in a JSON structure.
/// Returns `(scrubbed_value, secret_replacement_count, keys_removed_count)`.
fn scrub_structure(value: &Value, depth: usize) -> (Value, i64, i64) {
    // Cap recursion at a high hard limit to avoid stack blow-ups on malicious
    // payloads while still scrubbing realistically deep JSON structures.
    // Return the value as-is rather than Null to avoid data corruption.
    if depth > 256 {
        return (value.clone(), 0, 0);
    }
    match value {
        Value::String(s) => {
            let (scrubbed, count) = scrub_text(s);
            (Value::String(scrubbed), count, 0)
        }
        Value::Array(arr) => {
            let mut total_reps: i64 = 0;
            let mut total_keys: i64 = 0;
            let new_arr: Vec<Value> = arr
                .iter()
                .map(|item| {
                    let (v, r, k) = scrub_structure(item, depth + 1);
                    total_reps += r;
                    total_keys += k;
                    v
                })
                .collect();
            (Value::Array(new_arr), total_reps, total_keys)
        }
        Value::Object(obj) => {
            let mut new_obj = serde_json::Map::new();
            let mut total_reps: i64 = 0;
            let mut total_keys: i64 = 0;
            for (key, val) in obj {
                if NORMALIZED_ATTACHMENT_REDACT_KEYS.contains(&normalize_redact_key(key)) {
                    // Only count as removed if value is non-empty
                    if !is_empty_value(val) {
                        total_keys += 1;
                    }
                    // Remove the key entirely (don't add to new_obj)
                    continue;
                }
                let (v, r, k) = scrub_structure(val, depth + 1);
                total_reps += r;
                total_keys += k;
                new_obj.insert(key.clone(), v);
            }
            (Value::Object(new_obj), total_reps, total_keys)
        }
        other => (other.clone(), 0, 0),
    }
}

/// Check if a JSON value is "empty" (null, empty string, empty array, empty object).
fn is_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn count_scalar(conn: &Conn, sql: &str) -> Result<i64, ShareError> {
    let rows = conn.query_sync(sql, &[]).map_err(|e| ShareError::Sqlite {
        message: format!("scalar query failed: {e}"),
    })?;
    Ok(rows
        .first()
        .and_then(|r| r.get_named::<i64>("cnt").ok())
        .unwrap_or(0))
}

fn exec_count(conn: &Conn, sql: &str, params: &[SqlValue]) -> Result<i64, ShareError> {
    let n = conn
        .execute_sync(sql, params)
        .map_err(|e| ShareError::Sqlite {
            message: format!("exec failed: {e}"),
        })?;
    Ok(i64::try_from(n).unwrap_or(0))
}

/// Check if a table exists. Uses a direct SELECT probe because
/// `FrankenConnection` does not support `sqlite_master` queries.
fn table_exists(conn: &Conn, name: &str) -> Result<bool, ShareError> {
    let probe = format!("SELECT 1 FROM \"{name}\" LIMIT 0");
    match conn.query_sync(&probe, &[]) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

fn column_exists(conn: &Conn, table: &str, column: &str) -> Result<bool, ShareError> {
    // A bare `SELECT "col" FROM t LIMIT 0` probe cannot be trusted here:
    // when the identifier does not resolve, SQLite's double-quoted-string
    // misfeature (honored by fsqlite 0.3.8+) reinterprets it as a string
    // literal, the query succeeds, and a phantom column is reported.
    // PRAGMA table_info is unambiguous; keep the SELECT probe only as a
    // fallback for engines whose table_info yields no rows.
    let rows = conn
        .query_sync(&format!("PRAGMA table_info({table})"), &[])
        .map_err(|e| ShareError::Sqlite {
            message: format!("PRAGMA table_info({table}) failed: {e}"),
        })?;
    if !rows.is_empty() {
        for row in &rows {
            let name: String = row.get_named("name").unwrap_or_default();
            if name == column {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let probe = format!("SELECT \"{column}\" FROM \"{table}\" LIMIT 0");
    match conn.query_sync(&probe, &[]) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

pub(crate) fn detect_derived_export_artifacts(
    conn: &Conn,
) -> Result<DerivedExportArtifacts, ShareError> {
    Ok(DerivedExportArtifacts {
        has_search_index: table_exists(conn, "fts_messages")?,
        has_materialized_views: table_exists(conn, "message_overview_mv")?
            || table_exists(conn, "attachments_by_message_mv")?,
        has_fts_overview: table_exists(conn, "fts_search_overview_mv")?,
        has_shadow_columns: column_exists(conn, "messages", "subject_lower")?
            || column_exists(conn, "messages", "sender_lower")?,
    })
}

const fn scrub_mutates_export_artifacts(cfg: &ScrubConfig) -> bool {
    cfg.redact_body
        || cfg.drop_attachments
        || cfg.scrub_secrets
        || cfg.redact_project_paths
        || cfg.clear_ack_state
        || cfg.clear_recipient_state
        || cfg.drop_recipient_metadata
}

pub(crate) fn refresh_derived_export_artifacts(
    snapshot_path: &Path,
    artifacts: DerivedExportArtifacts,
) -> Result<(), ShareError> {
    let path_str = snapshot_path.display().to_string();
    let conn = Conn::open_file(&path_str).map_err(|e| ShareError::Sqlite {
        message: format!("cannot reopen snapshot {path_str} for artifact refresh: {e}"),
    })?;

    if artifacts.has_materialized_views {
        conn.execute_raw("DROP TABLE IF EXISTS message_overview_mv")
            .map_err(|e| ShareError::Sqlite {
                message: format!("drop stale message_overview_mv failed: {e}"),
            })?;
        conn.execute_raw("DROP TABLE IF EXISTS attachments_by_message_mv")
            .map_err(|e| ShareError::Sqlite {
                message: format!("drop stale attachments_by_message_mv failed: {e}"),
            })?;
    }
    if artifacts.has_fts_overview {
        conn.execute_raw("DROP TABLE IF EXISTS fts_search_overview_mv")
            .map_err(|e| ShareError::Sqlite {
                message: format!("drop stale fts_search_overview_mv failed: {e}"),
            })?;
    }
    if artifacts.has_search_index {
        conn.execute_raw("DROP TABLE IF EXISTS fts_messages")
            .map_err(|e| ShareError::Sqlite {
                message: format!("drop stale fts_messages failed: {e}"),
            })?;
    }

    let fts_enabled = if artifacts.has_search_index || artifacts.has_fts_overview {
        crate::build_search_indexes(snapshot_path)?
    } else {
        false
    };

    if artifacts.has_materialized_views || artifacts.has_fts_overview {
        crate::build_materialized_views(snapshot_path, fts_enabled)?;
    }
    if artifacts.has_shadow_columns {
        crate::create_performance_indexes(snapshot_path)?;
    }

    Ok(())
}

/// Remove BCC recipients from an export meant for other readers.
///
/// The viewer lists every row of `message_recipients` as an ordinary recipient,
/// so the deliveries go together with the names in the message itself. Returns
/// the number of deliveries removed.
fn drop_blind_copies(conn: &Conn) -> Result<i64, ShareError> {
    let mut removed = 0;
    if column_exists(conn, "message_recipients", "kind")? {
        removed = exec_count(
            conn,
            "DELETE FROM message_recipients WHERE LOWER(TRIM(kind)) = 'bcc'",
            &[],
        )?;
        let remaining = conn
            .query_sync(
                "SELECT 1 FROM message_recipients WHERE LOWER(TRIM(kind)) = 'bcc' LIMIT 1",
                &[],
            )
            .map_err(|error| ShareError::Sqlite {
                message: format!("verify blind-copy removal: {error}"),
            })?;
        if !remaining.is_empty() {
            return Err(ShareError::Validation {
                message: "blind-copy recipients were not removed; export refused".to_string(),
            });
        }
    }
    if !column_exists(conn, "messages", "recipients_json")? {
        return Ok(removed);
    }

    let rows = conn
        .query_sync(
            "SELECT id, recipients_json FROM messages ORDER BY id ASC",
            &[],
        )
        .map_err(|error| ShareError::Sqlite {
            message: format!("read message recipient lists for export: {error}"),
        })?;
    let mut lists = Vec::with_capacity(rows.len());
    for row in &rows {
        let id = row
            .get_named::<i64>("id")
            .map_err(|_| ShareError::Validation {
                message: "message export requires an integer identity".to_string(),
            })?;
        let list = row
            .get_named::<Option<String>>("recipients_json")
            .ok()
            .flatten()
            .unwrap_or_default();
        lists.push((id, list));
    }
    for (id, original) in lists {
        // Store what was inspected, as for attachments: the decoded object has
        // no shadowed duplicate `bcc` key, while the original text might.
        let visible = match serde_json::from_str::<Value>(&original) {
            Ok(Value::Object(mut list)) => {
                for (key, names) in &mut list {
                    if normalize_redact_key(key) == "bcc" {
                        *names = Value::Array(Vec::new());
                    }
                }
                Value::Object(list).to_string()
            }
            // No reader can use such a list, and it may still hold a name.
            _ => empty_recipients_json(),
        };
        if visible != original {
            exec_count(
                conn,
                "UPDATE messages SET recipients_json = ? WHERE id = ?",
                &[SqlValue::Text(visible), SqlValue::BigInt(id)],
            )?;
        }
    }
    Ok(removed)
}

fn empty_recipients_json() -> String {
    serde_json::json!({
        "to": Vec::<String>::new(),
        "cc": Vec::<String>::new(),
        "bcc": Vec::<String>::new(),
    })
    .to_string()
}

pub(crate) fn redacted_project_human_key(slug: &str) -> String {
    let slug = slug.trim();
    if slug.is_empty() {
        "[project path redacted]".to_string()
    } else {
        format!("[project path redacted: {slug}]")
    }
}

/// Name the projects in `scope`, which was read before the scrub, as the
/// scrubbed snapshot names them.
pub(crate) fn publish_scope_projects(
    snapshot_path: &Path,
    scope: &mut crate::scope::ProjectScopeResult,
) -> Result<(), ShareError> {
    let published = crate::scope::snapshot_projects(snapshot_path)?;
    for project in &mut scope.projects {
        if let Some(record) = published.iter().find(|record| record.id == project.id) {
            for identifier in &mut scope.identifiers {
                if identifier.trim().eq_ignore_ascii_case(&project.slug) {
                    identifier.clone_from(&record.slug);
                }
            }
            project.slug.clone_from(&record.slug);
        }
        project.human_key = redacted_project_human_key(&project.slug);
    }
    Ok(())
}

/// The part of a slug that a shared copy may show. By default a slug is the
/// whole path with hyphens (`home-alice-clients-acme`), which names the very
/// directories that the path redaction hides, so only the last one is kept.
/// `None` if the slug does not start with the project's parent directories.
fn slug_without_parent_directories(slug: &str, human_key: &str) -> Option<String> {
    let path = human_key.trim().trim_end_matches(['/', '\\']);
    let (parents, _) = path.rsplit_once(['/', '\\'])?;
    if !parents.contains(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    let rest = slug.strip_prefix(&mcp_agent_mail_core::identity::slugify(parents))?;
    if rest.is_empty() {
        // The last directory has no letter or digit that a slug can show.
        return Some("project".to_string());
    }
    rest.strip_prefix('-')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The slug that a shared copy uses for each of `projects` (`(slug,
/// human_key)` in the order of their ids). Projects that would get the same one
/// are numbered in that order, so a later project does not rename an earlier
/// one, and `am share update` keeps the names that are already published.
fn published_slugs(projects: &[(String, String)]) -> Vec<String> {
    let mut taken: HashSet<String> = projects
        .iter()
        .map(|(slug, _)| slug.to_ascii_lowercase())
        .collect();
    projects
        .iter()
        .map(|(slug, human_key)| {
            let Some(name) = slug_without_parent_directories(slug, human_key) else {
                return slug.clone();
            };
            let mut published = name.clone();
            let mut copies = 1;
            while !taken.insert(published.to_ascii_lowercase()) {
                copies += 1;
                published = format!("{name}-{copies}");
            }
            published
        })
        .collect()
}

pub(crate) fn redact_manifest_project_identifier(identifier: &str) -> String {
    let trimmed = identifier.trim();
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.starts_with('~') {
        "[project identifier redacted]".to_string()
    } else {
        identifier.to_string()
    }
}

fn project_path_redaction_for(slug: &str, human_key: &str) -> Option<ProjectPathRedaction> {
    let original = human_key.trim();
    if original.is_empty()
        || original == "/"
        || original == "\\"
        || !(original.contains('/') || original.contains('\\') || original.starts_with('~'))
    {
        return None;
    }

    let replacement = redacted_project_human_key(slug);
    if original == replacement {
        return None;
    }

    Some(ProjectPathRedaction {
        original: original.to_string(),
        replacement,
        slug: None,
    })
}

fn project_slug_redaction(slug: &str, published: &str) -> Result<ProjectPathRedaction, ShareError> {
    let pattern = format!(r"(?i)(^|[^\p{{L}}\p{{N}}]){}", regex::escape(slug));
    Ok(ProjectPathRedaction {
        original: slug.to_string(),
        replacement: published.to_string(),
        slug: Some(
            Regex::new(&pattern).map_err(|error| ShareError::Validation {
                message: format!("a project slug cannot be redacted: {error}"),
            })?,
        ),
    })
}

fn redact_project_paths_in_text<'a>(
    input: &str,
    redactions: impl IntoIterator<Item = &'a ProjectPathRedaction>,
) -> String {
    let mut out = input.to_string();
    for redaction in redactions {
        out = match &redaction.slug {
            None => out.replace(&redaction.original, &redaction.replacement),
            Some(slug) => slug
                .replace_all(&out, |found: &regex::Captures<'_>| {
                    format!("{}{}", &found[1], redaction.replacement)
                })
                .into_owned(),
        };
    }
    out
}

fn redact_project_paths_in_value(
    value: &Value,
    depth: usize,
    redactions: &[ProjectPathRedaction],
) -> Value {
    if depth > 256 {
        return value.clone();
    }
    match value {
        Value::String(s) => Value::String(redact_project_paths_in_text(s, redactions)),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| redact_project_paths_in_value(item, depth + 1, redactions))
                .collect(),
        ),
        Value::Object(obj) => {
            let mut redacted = serde_json::Map::new();
            for (key, val) in obj {
                let val = match val {
                    // An attachment's own path still has to locate the file;
                    // `bundle::publish_attachment_paths` shortens it. Below
                    // that, a path is text like any other.
                    Value::String(path)
                        if depth == 1 && matches!(key.as_str(), "path" | "original_path") =>
                    {
                        Value::String(redact_project_paths_in_text(
                            path,
                            redactions
                                .iter()
                                .filter(|redaction| redaction.slug.is_none()),
                        ))
                    }
                    _ => redact_project_paths_in_value(val, depth + 1, redactions),
                };
                redacted.insert(key.clone(), val);
            }
            Value::Object(redacted)
        }
        other => other.clone(),
    }
}

#[derive(Debug, Clone, Copy)]
enum RedactTextColumn {
    AgentTaskDescription,
    SiblingSuggestionRationale,
    MessageThreadId,
    MessageTopic,
    /// JSON, in which a project's shared mailbox is `project:<slug>`.
    MessageRecipients,
}

impl RedactTextColumn {
    const fn table(self) -> &'static str {
        match self {
            Self::AgentTaskDescription => "agents",
            Self::SiblingSuggestionRationale => "project_sibling_suggestions",
            Self::MessageThreadId | Self::MessageTopic | Self::MessageRecipients => "messages",
        }
    }

    const fn column(self) -> &'static str {
        match self {
            Self::AgentTaskDescription => "task_description",
            Self::SiblingSuggestionRationale => "rationale",
            Self::MessageThreadId => "thread_id",
            Self::MessageTopic => "topic",
            Self::MessageRecipients => "recipients_json",
        }
    }

    const fn select_sql(self) -> &'static str {
        match self {
            Self::AgentTaskDescription => "SELECT id, task_description FROM agents ORDER BY id ASC",
            Self::SiblingSuggestionRationale => {
                "SELECT id, rationale FROM project_sibling_suggestions ORDER BY id ASC"
            }
            Self::MessageThreadId => "SELECT id, thread_id FROM messages ORDER BY id ASC",
            Self::MessageTopic => "SELECT id, topic FROM messages ORDER BY id ASC",
            Self::MessageRecipients => "SELECT id, recipients_json FROM messages ORDER BY id ASC",
        }
    }

    const fn update_sql(self) -> &'static str {
        match self {
            Self::AgentTaskDescription => "UPDATE agents SET task_description = ? WHERE id = ?",
            Self::SiblingSuggestionRationale => {
                "UPDATE project_sibling_suggestions SET rationale = ? WHERE id = ?"
            }
            Self::MessageThreadId => "UPDATE messages SET thread_id = ? WHERE id = ?",
            Self::MessageTopic => "UPDATE messages SET topic = ? WHERE id = ?",
            Self::MessageRecipients => "UPDATE messages SET recipients_json = ? WHERE id = ?",
        }
    }
}

fn redact_project_paths_in_text_column(
    conn: &Conn,
    target: RedactTextColumn,
    redactions: &[ProjectPathRedaction],
) -> Result<(), ShareError> {
    let table = target.table();
    let column = target.column();
    if redactions.is_empty() || !column_exists(conn, table, column)? {
        return Ok(());
    }

    let rows = conn
        .query_sync(target.select_sql(), &[])
        .map_err(|e| ShareError::Sqlite {
            message: format!("SELECT {table}.{column} failed: {e}"),
        })?;

    let values: Vec<(i64, String)> = rows
        .iter()
        .map(|row| {
            let id: i64 = row.get_named("id").unwrap_or(0);
            let value: String = row.get_named(column).unwrap_or_default();
            (id, value)
        })
        .collect();

    for (id, original) in values {
        let redacted = redact_project_paths_in_text(&original, redactions);
        if redacted != original {
            exec_count(
                conn,
                target.update_sql(),
                &[SqlValue::Text(redacted), SqlValue::BigInt(id)],
            )?;
        }
    }

    Ok(())
}

/// Secret-scrub a free-text column (agent `task_description`, sibling-suggestion
/// `rationale`) the same way message subjects/bodies are scrubbed. Returns the
/// number of secret replacements applied so the caller can fold it into the
/// `secrets_replaced` total.
fn scrub_secrets_in_text_column(conn: &Conn, target: RedactTextColumn) -> Result<i64, ShareError> {
    let table = target.table();
    let column = target.column();
    if !column_exists(conn, table, column)? {
        return Ok(0);
    }

    let rows = conn
        .query_sync(target.select_sql(), &[])
        .map_err(|e| ShareError::Sqlite {
            message: format!("SELECT {table}.{column} failed: {e}"),
        })?;

    let values: Vec<(i64, String)> = rows
        .iter()
        .map(|row| {
            let id: i64 = row.get_named("id").unwrap_or(0);
            let value: String = row.get_named(column).unwrap_or_default();
            (id, value)
        })
        .collect();

    let mut replaced = 0i64;
    for (id, original) in values {
        let (scrubbed, count) = scrub_text(&original);
        if count > 0 {
            exec_count(
                conn,
                target.update_sql(),
                &[SqlValue::Text(scrubbed), SqlValue::BigInt(id)],
            )?;
            replaced += count;
        }
    }

    Ok(replaced)
}

/// Give the snapshot's projects their published names. Returns what to replace
/// in the text around them, longest first, including `scoped_out_projects`.
fn redact_project_paths(
    conn: &Conn,
    scoped_out_projects: &[(String, String)],
) -> Result<Vec<ProjectPathRedaction>, ShareError> {
    if !column_exists(conn, "projects", "human_key")? {
        return project_redactions(scoped_out_projects, &published_slugs(scoped_out_projects));
    }

    let has_slug = column_exists(conn, "projects", "slug")?;
    let select_sql = if has_slug {
        "SELECT id, slug, human_key FROM projects ORDER BY id ASC"
    } else {
        "SELECT id, human_key FROM projects ORDER BY id ASC"
    };

    let rows = conn
        .query_sync(select_sql, &[])
        .map_err(|e| ShareError::Sqlite {
            message: format!("SELECT projects failed: {e}"),
        })?;

    let projects: Vec<(i64, String, String)> = rows
        .iter()
        .map(|row| {
            let id: i64 = row.get_named("id").unwrap_or(0);
            let slug = if has_slug {
                row.get_named("slug").unwrap_or_default()
            } else {
                format!("project-{id}")
            };
            let human_key: String = row.get_named("human_key").unwrap_or_default();
            (id, slug, human_key)
        })
        .collect();

    let mut names: Vec<(String, String)> = projects
        .iter()
        .map(|(_, slug, human_key)| (slug.clone(), human_key.clone()))
        .collect();
    for scoped_out in scoped_out_projects {
        if !names
            .iter()
            .any(|(_, human_key)| human_key.trim() == scoped_out.1.trim())
        {
            names.push(scoped_out.clone());
        }
    }
    let published = published_slugs(&names);
    for ((id, slug, human_key), name) in projects.into_iter().zip(&published) {
        let redacted = redacted_project_human_key(name);
        if human_key != redacted {
            exec_count(
                conn,
                "UPDATE projects SET human_key = ? WHERE id = ?",
                &[SqlValue::Text(redacted), SqlValue::BigInt(id)],
            )?;
        }
        if has_slug && slug != *name {
            exec_count(
                conn,
                "UPDATE projects SET slug = ? WHERE id = ?",
                &[SqlValue::Text(name.clone()), SqlValue::BigInt(id)],
            )?;
        }
    }
    project_redactions(&names, &published)
}

fn project_redactions(
    projects: &[(String, String)],
    published: &[String],
) -> Result<Vec<ProjectPathRedaction>, ShareError> {
    let mut redactions = Vec::new();
    for ((slug, human_key), name) in projects.iter().zip(published) {
        redactions.extend(project_path_redaction_for(name, human_key));
        if slug != name {
            redactions.push(project_slug_redaction(slug, name)?);
        }
    }
    redactions.sort_by_key(|redaction| std::cmp::Reverse(redaction.original.len()));
    Ok(redactions)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE_ATTACHMENT: &str = "ATTACHMENT_PRIVATE_SENTINEL_7e5d";

    fn message_text(conn: &Conn, column: &str) -> String {
        conn.query_sync(
            &format!("SELECT {column} AS value FROM messages WHERE id = 1"),
            &[],
        )
        .unwrap()[0]
            .get_named("value")
            .unwrap()
    }

    fn set_attachment_text(db: &Path, text: &str) {
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_sync(
            "UPDATE messages SET attachments = ?, ack_required = 1 WHERE id = 1",
            &[SqlValue::Text(text.to_string())],
        )
        .unwrap();
    }

    #[test]
    fn strict_clears_malformed_and_non_array_attachment_metadata() {
        let cases = [
            format!("{{\"private\":\"{PRIVATE_ATTACHMENT}\""),
            format!("{{\"private\":\"{PRIVATE_ATTACHMENT}\"}}"),
            serde_json::to_string(PRIVATE_ATTACHMENT).unwrap(),
            serde_json::to_string(&format!("{{\"private\":\"{PRIVATE_ATTACHMENT}\"}}")).unwrap(),
            "null".to_string(),
            "false".to_string(),
            "42".to_string(),
            String::new(),
            format!(
                "{}\"{PRIVATE_ATTACHMENT}\"{}",
                "[".repeat(300),
                "]".repeat(300)
            ),
        ];
        for raw in cases {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            set_attachment_text(&db, &raw);
            scrub_snapshot(&db, ScrubPreset::Strict).unwrap();
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            assert_eq!(message_text(&conn, "attachments"), "[]");
            assert_eq!(message_text(&conn, "body_md"), "[Message body redacted]");
        }
    }

    #[test]
    fn standard_refuses_undecodable_attachments_and_rolls_back_redactions() {
        for raw in [
            format!("[{{\"private\":\"{PRIVATE_ATTACHMENT}\""),
            format!("{{\"private\":\"{PRIVATE_ATTACHMENT}\"}}"),
            serde_json::to_string(PRIVATE_ATTACHMENT).unwrap(),
            "null".to_string(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            set_attachment_text(&db, &raw);
            let error = scrub_snapshot(&db, ScrubPreset::Standard).unwrap_err();
            assert!(error.to_string().contains("invalid attachment metadata"));
            assert!(!error.to_string().contains(PRIVATE_ATTACHMENT));
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            assert_eq!(message_text(&conn, "attachments"), raw);
            let rows = conn
                .query_sync("SELECT ack_required FROM messages WHERE id = 1", &[])
                .unwrap();
            assert_eq!(rows[0].get_named::<i64>("ack_required").unwrap(), 1);
            let rows = conn
                .query_sync("SELECT human_key FROM projects WHERE id = 1", &[])
                .unwrap();
            assert_eq!(rows[0].get_named::<String>("human_key").unwrap(), "/test");
        }
    }

    #[test]
    fn attachment_sql_types_do_not_bypass_sharing_policy() {
        for (preset, succeeds) in [
            (ScrubPreset::Standard, false),
            (ScrubPreset::Strict, true),
            (ScrubPreset::Archive, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_sync(
                "UPDATE messages SET attachments = CAST(? AS BLOB) WHERE id = 1",
                &[SqlValue::Text(PRIVATE_ATTACHMENT.to_string())],
            )
            .unwrap();
            drop(conn);
            let result = scrub_snapshot(&db, preset);
            assert_eq!(result.is_ok(), succeeds, "preset={preset:?}");
            if let Err(error) = result {
                assert!(!error.to_string().contains(PRIVATE_ATTACHMENT));
            }
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let rows = conn.query_sync(
                "SELECT typeof(attachments) AS storage_type, CAST(attachments AS TEXT) AS value FROM messages WHERE id = 1",
                &[],
            ).unwrap();
            let strict = matches!(preset, ScrubPreset::Strict);
            assert_eq!(
                rows[0].get_named::<String>("storage_type").unwrap(),
                if strict { "text" } else { "blob" }
            );
            assert_eq!(
                rows[0].get_named::<String>("value").unwrap(),
                if strict { "[]" } else { PRIVATE_ATTACHMENT }
            );
        }
    }

    #[test]
    fn sharing_scrubs_nonpositive_ids_and_continues_across_pages() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        for id in [i64::MIN, -1, 0].into_iter().chain(2..=502) {
            conn.execute_sync(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, attachments) VALUES (?, 1, 1, ?, ?, '[]')",
                &[
                    SqlValue::BigInt(id),
                    SqlValue::Text("Subject sk-abcdef0123456789012345".to_string()),
                    SqlValue::Text("Body sk-abcdef0123456789012345".to_string()),
                ],
            ).unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        drop(conn);
        let summary = scrub_snapshot(&db, ScrubPreset::Standard).unwrap();
        assert_eq!(summary.secrets_replaced, 1008);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        assert_eq!(
            count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM messages").unwrap(),
            505
        );
        assert_eq!(count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM messages WHERE subject LIKE '%sk-%' OR body_md LIKE '%sk-%'").unwrap(), 0);
    }

    #[test]
    fn standard_supports_string_encoded_arrays_and_archive_preserves_invalid_data() {
        let array = serde_json::json!([{"metadata": {"token": "sk-abcdef0123456789012345"}}]);
        for raw in [
            array.to_string(),
            serde_json::to_string(&array.to_string()).unwrap(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            set_attachment_text(&db, &raw);
            scrub_snapshot(&db, ScrubPreset::Standard).unwrap();
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let metadata: Value =
                serde_json::from_str(&message_text(&conn, "attachments")).unwrap();
            assert_eq!(metadata[0]["metadata"]["token"], "[REDACTED]");
        }
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        set_attachment_text(&db, PRIVATE_ATTACHMENT);
        let summary = scrub_snapshot(&db, ScrubPreset::Archive).unwrap();
        assert_eq!(summary.attachments_cleared, 0);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        assert_eq!(message_text(&conn, "attachments"), PRIVATE_ATTACHMENT);
    }

    fn seed_delivery_signal_scrub_state(db: &Path) {
        seed_shared_mailbox_scrub_state(db);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_raw(
            "CREATE TABLE message_delivery_signal_receipts (\
             message_id INTEGER NOT NULL REFERENCES messages(id), \
             agent_id INTEGER NOT NULL REFERENCES agents(id), \
             delivery_route TEXT NOT NULL, signal_path_digest TEXT NOT NULL, \
             observed_ts INTEGER NOT NULL, \
             PRIMARY KEY(message_id, agent_id, delivery_route))",
        )
        .unwrap();
        conn.execute_raw(
            "INSERT INTO message_delivery_signal_receipts VALUES \
             (1, 1, 'inbox', 'private-route-one', 1700000000000001), \
             (1, 1, 'notification', 'private-route-two', 1700000000000002), \
             (1, 2, 'notification', 'private-route-three', 1700000000000003)",
        )
        .unwrap();
    }

    type DeliverySignalScrubRow = (i64, i64, String, String, i64);

    fn delivery_signal_scrub_rows(conn: &Conn) -> Vec<DeliverySignalScrubRow> {
        conn.query_sync(
            "SELECT message_id, agent_id, delivery_route, signal_path_digest, observed_ts \
             FROM message_delivery_signal_receipts \
             ORDER BY message_id, agent_id, delivery_route",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.get_named("message_id").unwrap(),
                row.get_named("agent_id").unwrap(),
                row.get_named("delivery_route").unwrap(),
                row.get_named("signal_path_digest").unwrap(),
                row.get_named("observed_ts").unwrap(),
            )
        })
        .collect()
    }

    #[test]
    fn sharing_scrub_removes_signal_activity_but_archive_preserves_exact_rows() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_delivery_signal_scrub_state(&db);
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let original = delivery_signal_scrub_rows(&conn);
            assert_eq!(original.len(), 3);
            drop(conn);
            for _ in 0..2 {
                scrub_snapshot(&db, preset).unwrap();
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                let actual = delivery_signal_scrub_rows(&conn);
                if preset == ScrubPreset::Archive {
                    assert_eq!(actual, original, "private archive signal fidelity");
                } else {
                    assert!(actual.is_empty(), "signal activity survived {preset:?}");
                }
                assert_eq!(
                    count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM messages").unwrap(),
                    1
                );
                assert!(
                    conn.query_sync("PRAGMA foreign_key_check", &[])
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn signal_cleanup_refusal_rolls_back_the_entire_sharing_scrub() {
        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            for failure in ["view", "ignore", "abort"] {
                let dir = tempfile::tempdir().unwrap();
                let db = create_fixture_db(dir.path());
                seed_delivery_signal_scrub_state(&db);
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                let original = delivery_signal_scrub_rows(&conn);
                let sql = match failure {
                    "view" => {
                        "ALTER TABLE message_delivery_signal_receipts RENAME TO retained_signals; \
                         CREATE VIEW message_delivery_signal_receipts AS SELECT * FROM retained_signals"
                    }
                    "ignore" => {
                        "CREATE TRIGGER refuse_signal_cleanup BEFORE DELETE ON \
                         message_delivery_signal_receipts BEGIN SELECT RAISE(IGNORE); END"
                    }
                    _ => {
                        "CREATE TRIGGER refuse_signal_cleanup BEFORE DELETE ON \
                         message_delivery_signal_receipts BEGIN SELECT RAISE(ABORT, 'blocked'); END"
                    }
                };
                conn.execute_raw(sql).unwrap();
                drop(conn);
                let error = scrub_snapshot(&db, preset).unwrap_err();
                if failure == "view" {
                    assert!(error.to_string().contains("must be a table"));
                } else if failure == "ignore" {
                    assert!(error.to_string().contains("was not cleared"));
                }
                assert!(!error.to_string().contains("private-route-"));
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                assert_eq!(delivery_signal_scrub_rows(&conn), original);
                assert_eq!(message_text(&conn, "body_md"), "Hello world");
                assert_eq!(
                    message_text(&conn, "archive_metadata_json"),
                    PRIVATE_ATTACHMENT
                );
                for (table, expected) in [
                    ("message_recipients", 1),
                    ("project_mailbox_deliveries", 1),
                    ("project_mailbox_receipts", 2),
                    ("idempotency_keys", 2),
                    ("proof_gate_consumed_nonces", 1),
                    ("inbox_delivery_events", 1),
                ] {
                    assert_eq!(
                        count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {table}"))
                            .unwrap(),
                        expected,
                        "rollback: {preset:?}, {failure}, {table}"
                    );
                }
                assert_eq!(
                    count_scalar(
                        &conn,
                        "SELECT COUNT(*) AS cnt FROM messages WHERE ack_required = 1"
                    )
                    .unwrap(),
                    1
                );
            }
        }
    }

    fn seed_private_runtime_state(db: &Path) {
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw("CREATE TABLE idempotency_keys (project_id INTEGER NOT NULL, tool TEXT NOT NULL, idempotency_key TEXT NOT NULL, payload_fingerprint TEXT NOT NULL, result_json TEXT NOT NULL, created_ts INTEGER NOT NULL, expires_ts INTEGER NOT NULL, PRIMARY KEY (project_id, tool, idempotency_key))").unwrap();
        conn.execute_raw("CREATE TABLE proof_gate_consumed_nonces (issuer_key TEXT NOT NULL, nonce TEXT NOT NULL, retain_until INTEGER NOT NULL, consumed_at INTEGER NOT NULL, PRIMARY KEY (issuer_key, nonce))").unwrap();
        for table in [
            "recovery_receipt_outbox",
            "recovery_contact_outbox",
            "recovery_product_outbox",
        ] {
            conn.execute_raw(&format!("CREATE TABLE {table}(record_json TEXT)"))
                .unwrap();
            conn.execute_raw(&format!(
                "INSERT INTO {table} VALUES('private state retained after source deletion')"
            ))
            .unwrap();
        }
        conn.execute_raw("CREATE TABLE inbox_delivery_events (seq INTEGER PRIMARY KEY, project_id INTEGER, agent_id INTEGER, message_id INTEGER, kind TEXT, delivered_ts INTEGER)").unwrap();
        conn.execute_raw(
            "CREATE TABLE inbox_delivery_cursor_state (
                project_id INTEGER NOT NULL, scope TEXT NOT NULL, scope_id INTEGER NOT NULL,
                tail_seq INTEGER NOT NULL, pruned_through_seq INTEGER NOT NULL,
                PRIMARY KEY(project_id, scope, scope_id));
             INSERT INTO inbox_delivery_cursor_state VALUES (1,'agent',1,7,3), (1,'project',1,9,0);
             CREATE TRIGGER record_scrubbed_event_cursor AFTER DELETE ON inbox_delivery_events
             BEGIN
                 INSERT OR REPLACE INTO inbox_delivery_cursor_state
                 VALUES(OLD.project_id,'agent',OLD.agent_id,OLD.seq,OLD.seq);
             END",
        )
        .unwrap();
        conn.execute_raw("ALTER TABLE messages ADD COLUMN archive_metadata_json TEXT")
            .unwrap();
        conn.execute_sync(
            "UPDATE messages SET archive_metadata_json = ?",
            &[SqlValue::Text(PRIVATE_ATTACHMENT.to_string())],
        )
        .unwrap();
        for project_id in [1, 999] {
            conn.execute_sync(
                "INSERT INTO idempotency_keys VALUES (?, 'send_message', 'private-retry-key', 'fingerprint', ?, 1, 999999999)",
                &[SqlValue::BigInt(project_id), SqlValue::Text(PRIVATE_ATTACHMENT.to_string())],
            ).unwrap();
        }
        conn.execute_raw(
            "INSERT INTO proof_gate_consumed_nonces VALUES ('issuer', 'private-nonce', 99, 1)",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO inbox_delivery_events VALUES (1, 1, 1, 1, 'bcc', 1)")
            .unwrap();
    }

    #[test]
    fn cursor_cleanup_refusal_rolls_back_the_entire_sharing_scrub() {
        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            for ignored_delete in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let db = create_fixture_db(dir.path());
                seed_private_runtime_state(&db);
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                if ignored_delete {
                    conn.execute_raw(
                        "CREATE TRIGGER preserve_cursor BEFORE DELETE ON inbox_delivery_cursor_state
                         BEGIN SELECT RAISE(IGNORE); END",
                    )
                    .unwrap();
                } else {
                    conn.execute_raw(
                        "ALTER TABLE inbox_delivery_cursor_state RENAME TO retained_cursor_state;
                         CREATE VIEW inbox_delivery_cursor_state AS SELECT * FROM retained_cursor_state",
                    )
                    .unwrap();
                    // Keep event deletion functional so the refusal comes from
                    // inspecting the cursor authority, not a fixture trigger.
                    conn.execute_raw("DROP TRIGGER record_scrubbed_event_cursor")
                        .unwrap();
                }
                drop(conn);
                let error = scrub_snapshot(&db, preset).unwrap_err();
                assert!(matches!(error, ShareError::Validation { .. }));
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                assert_eq!(
                    count_scalar(
                        &conn,
                        "SELECT COUNT(*) AS cnt FROM inbox_delivery_cursor_state"
                    )
                    .unwrap(),
                    2
                );
                assert_eq!(
                    count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM inbox_delivery_events")
                        .unwrap(),
                    1
                );
                let rows = conn
                    .query_sync(
                        "SELECT tail_seq, pruned_through_seq FROM inbox_delivery_cursor_state
                         WHERE project_id=1 AND scope='agent' AND scope_id=1",
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows[0].get_named::<i64>("tail_seq").unwrap(), 7);
                assert_eq!(rows[0].get_named::<i64>("pruned_through_seq").unwrap(), 3);
                assert_eq!(
                    message_text(&conn, "archive_metadata_json"),
                    PRIVATE_ATTACHMENT
                );
            }
        }
    }

    #[test]
    fn registration_token_cleanup_covers_imported_case_and_preserves_private_archives() {
        for column in [
            "registration_token",
            "REGISTRATION_TOKEN",
            "Registration_Token",
        ] {
            for preset in [
                ScrubPreset::Standard,
                ScrubPreset::Strict,
                ScrubPreset::Archive,
            ] {
                let dir = tempfile::tempdir().unwrap();
                let db = create_fixture_db(dir.path());
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                conn.execute_raw(&format!(
                    "ALTER TABLE agents ADD COLUMN {column} TEXT; \
                     UPDATE agents SET {column} = 'opaque-credential-sentinel' WHERE id = 1"
                ))
                .unwrap();
                drop(conn);
                scrub_snapshot(&db, preset).unwrap();
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                let rows = conn
                    .query_sync(
                        "SELECT registration_token AS token FROM agents WHERE id = 1",
                        &[],
                    )
                    .unwrap();
                assert_eq!(
                    rows[0]
                        .get_named::<Option<String>>("token")
                        .unwrap()
                        .as_deref(),
                    if preset == ScrubPreset::Archive {
                        Some("opaque-credential-sentinel")
                    } else {
                        None
                    },
                    "column={column}, preset={preset:?}"
                );
                drop(conn);
                // Published Archive exports still call this independent cleanup.
                // Verify final state, not the driver's affected-row accounting.
                for _ in 0..2 {
                    clear_registration_tokens(&db).unwrap();
                    let conn = Conn::open_file(db.display().to_string()).unwrap();
                    assert!(
                        conn.query_sync(
                            "SELECT 1 FROM agents WHERE registration_token IS NOT NULL",
                            &[]
                        )
                        .unwrap()
                        .is_empty()
                    );
                }
            }
        }
    }

    #[test]
    fn registration_token_cleanup_refusal_restores_all_credential_and_scrub_state() {
        for preset in [None, Some(ScrubPreset::Standard), Some(ScrubPreset::Strict)] {
            for refusal in ["ignore", "abort", "restore"] {
                let dir = tempfile::tempdir().unwrap();
                let db = create_fixture_db(dir.path());
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                conn.execute_raw(
                    "ALTER TABLE agents ADD COLUMN registration_token TEXT; \
                     INSERT INTO agents(id, project_id, name) VALUES (2, 1, 'SecondAgent'); \
                     UPDATE agents SET registration_token = 'opaque-credential-sentinel'; \
                     UPDATE messages SET ack_required = 1; \
                     UPDATE message_recipients SET read_ts = 'read-before', ack_ts = 'ack-before'",
                )
                .unwrap();
                let trigger = match refusal {
                    "ignore" => {
                        "CREATE TRIGGER refuse_token_cleanup BEFORE UPDATE OF registration_token ON agents WHEN OLD.id = 2 BEGIN SELECT RAISE(IGNORE); END"
                    }
                    "abort" => {
                        "CREATE TRIGGER refuse_token_cleanup BEFORE UPDATE OF registration_token ON agents WHEN OLD.id = 2 BEGIN SELECT RAISE(ABORT, 'blocked'); END"
                    }
                    _ => {
                        "CREATE TRIGGER refuse_token_cleanup AFTER UPDATE OF registration_token ON agents WHEN NEW.id = 2 AND NEW.registration_token IS NULL BEGIN UPDATE agents SET registration_token = 'opaque-credential-sentinel' WHERE id = 2; END"
                    }
                };
                conn.execute_raw(trigger).unwrap();
                drop(conn);
                let result = if let Some(preset) = preset {
                    scrub_snapshot(&db, preset).map(|_| ())
                } else {
                    clear_registration_tokens(&db).map(|_| ())
                };
                let error = result.unwrap_err();
                assert!(!error.to_string().contains("opaque-credential-sentinel"));
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                let rows = conn
                    .query_sync(
                        "SELECT registration_token AS token FROM agents ORDER BY id",
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows.len(), 2);
                assert!(
                    rows.iter()
                        .all(|row| row.get_named::<String>("token").unwrap()
                            == "opaque-credential-sentinel")
                );
                assert_eq!(message_text(&conn, "body_md"), "Hello world");
                assert_eq!(
                    count_scalar(
                        &conn,
                        "SELECT COUNT(*) AS cnt FROM messages WHERE ack_required = 1"
                    )
                    .unwrap(),
                    1
                );
                assert_eq!(count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM message_recipients WHERE read_ts = 'read-before' AND ack_ts = 'ack-before'").unwrap(), 1);
            }
        }
    }

    #[test]
    fn registration_token_cleanup_rejects_a_view_and_allows_proven_legacy_absence() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        assert_eq!(clear_registration_tokens(&db).unwrap(), 0);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw(
            "ALTER TABLE agents ADD COLUMN registration_token TEXT; \
             UPDATE agents SET registration_token = 'opaque-credential-sentinel'; \
             ALTER TABLE agents RENAME TO original_agents; \
             CREATE VIEW agents AS SELECT * FROM original_agents",
        )
        .unwrap();
        drop(conn);
        let error = clear_registration_tokens(&db).unwrap_err();
        assert!(error.to_string().contains("must be a table"));
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        assert_eq!(
            conn.query_sync(
                "SELECT registration_token AS token FROM original_agents",
                &[]
            )
            .unwrap()[0]
                .get_named::<String>("token")
                .unwrap(),
            "opaque-credential-sentinel"
        );
    }

    #[test]
    fn later_private_cleanup_failure_restores_already_cleared_registration_tokens() {
        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_shared_mailbox_scrub_state(&db);
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "ALTER TABLE agents ADD COLUMN REGISTRATION_TOKEN TEXT; \
                 UPDATE agents SET REGISTRATION_TOKEN = 'opaque-credential-sentinel'; \
                 CREATE TRIGGER refuse_receipt_cleanup BEFORE DELETE ON \
                 project_mailbox_receipts BEGIN SELECT RAISE(IGNORE); END",
            )
            .unwrap();
            drop(conn);
            let error = scrub_snapshot(&db, preset).unwrap_err();
            assert!(error.to_string().contains("was not cleared"));
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let tokens = conn
                .query_sync(
                    "SELECT registration_token AS token FROM agents ORDER BY id",
                    &[],
                )
                .unwrap();
            assert_eq!(tokens.len(), 2);
            assert!(tokens.iter().all(
                |row| row.get_named::<String>("token").unwrap() == "opaque-credential-sentinel"
            ));
            assert_eq!(message_text(&conn, "body_md"), "Hello world");
            assert_eq!(
                message_text(&conn, "archive_metadata_json"),
                PRIVATE_ATTACHMENT
            );
            assert_eq!(
                count_scalar(
                    &conn,
                    "SELECT COUNT(*) AS cnt FROM project_mailbox_receipts"
                )
                .unwrap(),
                2
            );
            assert_eq!(
                count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM message_recipients").unwrap(),
                1
            );
        }
    }

    #[test]
    fn sharing_presets_never_name_a_blind_copied_agent() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            for sql in [
                "INSERT INTO agents (id, project_id, name) VALUES (2, 1, 'BlindReader'), (3, 1, 'OpenReader')",
                "INSERT INTO message_recipients VALUES (1, 2, 'bcc', NULL, NULL), (1, 3, 'cc', NULL, NULL)",
                "UPDATE messages SET recipients_json = '{\"to\":[\"TestAgent\"],\"cc\":[\"OpenReader\"],\"bcc\":[\"BlindReader\"]}' WHERE id = 1",
                // The second key hides the first from every JSON reader.
                "INSERT INTO messages (id, project_id, sender_id, recipients_json) VALUES (2, 1, 1, '{\"to\":[\"TestAgent\"],\"cc\":[],\"bcc\":[\"BlindReader\"],\"bcc\":[]}')",
                "INSERT INTO messages (id, project_id, sender_id, recipients_json) VALUES (3, 1, 1, '{\"bcc\":[\"BlindReader\"')",
            ] {
                conn.execute_raw(sql).unwrap();
            }
            drop(conn);
            scrub_snapshot(&db, preset).unwrap();

            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let kinds: Vec<String> = conn
                .query_sync("SELECT kind FROM message_recipients ORDER BY agent_id", &[])
                .unwrap()
                .iter()
                .map(|row| row.get_named("kind").unwrap())
                .collect();
            let lists: Vec<String> = conn
                .query_sync("SELECT recipients_json FROM messages ORDER BY id", &[])
                .unwrap()
                .iter()
                .map(|row| row.get_named("recipients_json").unwrap())
                .collect();
            let first: Value = serde_json::from_str(&lists[0]).unwrap();
            match preset {
                ScrubPreset::Standard => {
                    assert_eq!(kinds, ["to", "cc"]);
                    assert_eq!(
                        first,
                        serde_json::json!({"to": ["TestAgent"], "cc": ["OpenReader"], "bcc": []})
                    );
                }
                ScrubPreset::Strict => {
                    assert!(kinds.is_empty());
                    assert_eq!(first, serde_json::json!({"to": [], "cc": [], "bcc": []}));
                }
                // A private archive restores the mailbox, so it keeps them.
                ScrubPreset::Archive => {
                    assert_eq!(kinds, ["to", "bcc", "cc"]);
                    assert!(lists.iter().all(|list| list.contains("BlindReader")));
                    continue;
                }
            }
            assert!(
                !lists.iter().any(|list| list.contains("BlindReader")),
                "{preset:?}: {lists:?}"
            );
        }
    }

    #[test]
    fn a_blind_copy_that_cannot_be_removed_refuses_the_export() {
        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "UPDATE message_recipients SET kind = 'bcc'; \
                 CREATE TRIGGER keep_blind_copy BEFORE DELETE ON message_recipients \
                 BEGIN SELECT RAISE(IGNORE); END",
            )
            .unwrap();
            drop(conn);
            let error = scrub_snapshot(&db, preset).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("blind-copy recipients were not removed"),
                "{error}"
            );
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            assert_eq!(message_text(&conn, "body_md"), "Hello world");
        }
    }

    #[test]
    fn sharing_presets_scrub_secrets_in_thread_ids_and_topics() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw("ALTER TABLE messages ADD COLUMN topic TEXT")
                .unwrap();
            conn.execute_raw(
                "INSERT INTO messages (id, project_id, sender_id, thread_id, topic) \
                 VALUES (2, 1, 1, 'br-123', 'release')",
            )
            .unwrap();
            conn.execute_sync(
                "UPDATE messages SET thread_id = ?, topic = ? WHERE id = 1",
                &[
                    SqlValue::Text(secret.clone()),
                    SqlValue::Text(format!("deploy-{secret}")),
                ],
            )
            .unwrap();
            drop(conn);
            let summary = scrub_snapshot(&db, preset).unwrap();

            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let labels: Vec<(String, String)> = conn
                .query_sync("SELECT thread_id, topic FROM messages ORDER BY id", &[])
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.get_named("thread_id").unwrap(),
                        row.get_named("topic").unwrap(),
                    )
                })
                .collect();
            let expected = if preset == ScrubPreset::Archive {
                (secret.clone(), format!("deploy-{secret}"))
            } else {
                assert_eq!(summary.secrets_replaced, 2);
                ("[REDACTED]".to_string(), "deploy-[REDACTED]".to_string())
            };
            assert_eq!(
                labels,
                [expected, ("br-123".to_string(), "release".to_string())]
            );
        }
    }

    fn seed_shared_mailbox_scrub_state(db: &Path) {
        seed_private_runtime_state(db);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw("PRAGMA foreign_keys = ON").unwrap();
        for sql in [
            "INSERT INTO agents (id, project_id, name) VALUES (2, 1, 'SharedReader')",
            "CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY REFERENCES messages(id), project_id INTEGER NOT NULL REFERENCES projects(id), kind TEXT NOT NULL, delivered_ts INTEGER NOT NULL)",
            "CREATE TABLE project_mailbox_receipts (message_id INTEGER NOT NULL REFERENCES project_mailbox_deliveries(message_id), agent_id INTEGER NOT NULL REFERENCES agents(id), read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id))",
            "INSERT INTO project_mailbox_deliveries VALUES (1, 1, 'cc', 100)",
            "INSERT INTO project_mailbox_receipts VALUES (1, 1, 17, 19), (1, 2, NULL, NULL)",
            "UPDATE message_recipients SET read_ts = 'read-before', ack_ts = 'ack-before'",
            "UPDATE messages SET ack_required = 1, recipients_json = '{\"to\":[\"TestAgent\"],\"cc\":[\"project:test\"],\"bcc\":[]}' WHERE id = 1",
        ] {
            conn.execute_raw(sql).unwrap();
        }
    }

    #[test]
    fn shared_mailbox_scrub_preserves_routing_but_not_reader_activity() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_shared_mailbox_scrub_state(&db);
            let archive = preset == ScrubPreset::Archive;
            let strict = preset == ScrubPreset::Strict;
            // Repeat to prove that clearing lazy receipts is idempotent and
            // cannot re-create them from the preserved delivery or roster.
            for _ in 0..2 {
                scrub_snapshot(&db, preset).unwrap();
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                for (table, expected) in [
                    ("message_recipients", i64::from(!strict)),
                    ("project_mailbox_deliveries", i64::from(!strict)),
                    ("project_mailbox_receipts", if archive { 2 } else { 0 }),
                    ("inbox_delivery_events", i64::from(archive)),
                ] {
                    assert_eq!(
                        count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {table}"))
                            .unwrap(),
                        expected,
                        "preset={preset:?}, table={table}"
                    );
                }
                let routing: Value =
                    serde_json::from_str(&message_text(&conn, "recipients_json")).unwrap();
                let expected = if strict {
                    serde_json::json!({"to": [], "cc": [], "bcc": []})
                } else {
                    serde_json::json!({"to": ["TestAgent"], "cc": ["project:test"], "bcc": []})
                };
                assert_eq!(routing, expected);
                if !strict {
                    let rows = conn.query_sync(
                        "SELECT kind, delivered_ts FROM project_mailbox_deliveries WHERE message_id = 1", &[],
                    ).unwrap();
                    assert_eq!(rows[0].get_named::<String>("kind").unwrap(), "cc");
                    assert_eq!(rows[0].get_named::<i64>("delivered_ts").unwrap(), 100);
                    let rows = conn
                        .query_sync(
                            "SELECT read_ts, ack_ts FROM message_recipients WHERE message_id = 1",
                            &[],
                        )
                        .unwrap();
                    assert_eq!(
                        rows[0]
                            .get_named::<Option<String>>("read_ts")
                            .unwrap()
                            .as_deref(),
                        if archive { Some("read-before") } else { None }
                    );
                    assert_eq!(
                        rows[0]
                            .get_named::<Option<String>>("ack_ts")
                            .unwrap()
                            .as_deref(),
                        if archive { Some("ack-before") } else { None }
                    );
                }
                if archive {
                    let rows = conn.query_sync(
                        "SELECT agent_id, read_ts, ack_ts FROM project_mailbox_receipts ORDER BY agent_id", &[],
                    ).unwrap();
                    assert_eq!(rows[0].get_named::<i64>("agent_id").unwrap(), 1);
                    assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), 17);
                    assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 19);
                    assert_eq!(rows[1].get_named::<i64>("agent_id").unwrap(), 2);
                    assert_eq!(rows[1].get_named::<Option<i64>>("read_ts").unwrap(), None);
                    assert_eq!(rows[1].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                    assert_eq!(
                        message_text(&conn, "archive_metadata_json"),
                        PRIVATE_ATTACHMENT
                    );
                }
                assert!(
                    conn.query_sync("PRAGMA foreign_key_check", &[])
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn shared_mailbox_cleanup_refusal_rolls_back_all_scrub_mutations() {
        for (preset, table) in [
            (ScrubPreset::Standard, "project_mailbox_receipts"),
            (ScrubPreset::Strict, "project_mailbox_receipts"),
            (ScrubPreset::Strict, "project_mailbox_deliveries"),
        ] {
            for ignored_delete in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let db = create_fixture_db(dir.path());
                seed_shared_mailbox_scrub_state(&db);
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                if ignored_delete {
                    conn.execute_raw(&format!(
                        "CREATE TRIGGER ignore_shared_delete BEFORE DELETE ON {table} BEGIN SELECT RAISE(IGNORE); END",
                    )).unwrap();
                } else {
                    conn.execute_raw(&format!("ALTER TABLE {table} RENAME TO private_original"))
                        .unwrap();
                    conn.execute_raw(&format!(
                        "CREATE VIEW {table} AS SELECT * FROM private_original"
                    ))
                    .unwrap();
                }
                drop(conn);
                let error = scrub_snapshot(&db, preset).unwrap_err();
                assert!(matches!(error, ShareError::Validation { .. }));
                assert!(error.to_string().contains(if ignored_delete {
                    "was not cleared"
                } else {
                    "must be a table"
                }));
                let conn = Conn::open_file(db.display().to_string()).unwrap();
                for (table, expected) in [
                    ("message_recipients", 1),
                    ("project_mailbox_deliveries", 1),
                    ("project_mailbox_receipts", 2),
                    ("idempotency_keys", 2),
                    ("proof_gate_consumed_nonces", 1),
                    ("inbox_delivery_events", 1),
                ] {
                    assert_eq!(
                        count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {table}"))
                            .unwrap(),
                        expected,
                        "rollback preset={preset:?}, table={table}"
                    );
                }
                assert_eq!(message_text(&conn, "body_md"), "Hello world");
                assert_eq!(
                    message_text(&conn, "archive_metadata_json"),
                    PRIVATE_ATTACHMENT
                );
                assert_eq!(
                    serde_json::from_str::<Value>(&message_text(&conn, "recipients_json")).unwrap(),
                    serde_json::json!({"to": ["TestAgent"], "cc": ["project:test"], "bcc": []})
                );
                assert_eq!(
                    conn.query_sync("SELECT ack_required FROM messages WHERE id = 1", &[])
                        .unwrap()[0]
                        .get_named::<i64>("ack_required")
                        .unwrap(),
                    1
                );
                assert_eq!(
                    conn.query_sync("SELECT human_key FROM projects WHERE id = 1", &[])
                        .unwrap()[0]
                        .get_named::<String>("human_key")
                        .unwrap(),
                    "/test"
                );
                let rows = conn
                    .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                    .unwrap();
                assert_eq!(
                    rows[0].get_named::<String>("read_ts").unwrap(),
                    "read-before"
                );
                assert_eq!(rows[0].get_named::<String>("ack_ts").unwrap(), "ack-before");
                let rows = conn
                    .query_sync(
                        "SELECT read_ts, ack_ts FROM project_mailbox_receipts WHERE agent_id = 1",
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), 17);
                assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 19);
            }
        }
    }

    #[test]
    fn direct_scrubbing_clears_private_copies_but_archive_is_lossless() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_private_runtime_state(&db);
            scrub_snapshot(&db, preset).unwrap();
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let archive = matches!(preset, ScrubPreset::Archive);
            for (table, original) in [
                ("idempotency_keys", 2),
                ("proof_gate_consumed_nonces", 1),
                ("inbox_delivery_events", 1),
                ("inbox_delivery_cursor_state", 2),
                ("recovery_receipt_outbox", 1),
                ("recovery_contact_outbox", 1),
                ("recovery_product_outbox", 1),
            ] {
                assert_eq!(
                    count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {table}")).unwrap(),
                    if archive { original } else { 0 }
                );
            }
            let rows = conn
                .query_sync(
                    "SELECT archive_metadata_json FROM messages WHERE id = 1",
                    &[],
                )
                .unwrap();
            let metadata = rows[0]
                .get_named::<Option<String>>("archive_metadata_json")
                .unwrap();
            assert_eq!(
                metadata.as_deref(),
                if archive {
                    Some(PRIVATE_ATTACHMENT)
                } else {
                    None
                }
            );
            if archive {
                let rows = conn
                    .query_sync(
                        "SELECT result_json FROM idempotency_keys ORDER BY project_id",
                        &[],
                    )
                    .unwrap();
                assert!(rows.iter().all(
                    |row| row.get_named::<String>("result_json").unwrap() == PRIVATE_ATTACHMENT
                ));
            }
        }
    }

    #[test]
    fn recovery_outbox_cleanup_follows_receipt_and_contact_mutations() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_shared_mailbox_scrub_state(&db);
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id)
                 VALUES(1,1,1,1,2);
                 CREATE TRIGGER retain_changed_receipt AFTER UPDATE OF read_ts,ack_ts ON message_recipients
                 BEGIN INSERT INTO recovery_receipt_outbox VALUES('read and ack before scrub'); END;
                 CREATE TRIGGER retain_deleted_receipt AFTER DELETE ON message_recipients
                 BEGIN INSERT INTO recovery_receipt_outbox VALUES('direct recipient before scrub'); END;
                 CREATE TRIGGER retain_deleted_shared_receipt AFTER DELETE ON project_mailbox_receipts
                 BEGIN INSERT INTO recovery_receipt_outbox VALUES('shared reader before scrub'); END;
                 CREATE TRIGGER retain_deleted_contact AFTER DELETE ON agent_links
                 BEGIN INSERT INTO recovery_contact_outbox VALUES('contact before scrub'); END",
            )
            .unwrap();
            drop(conn);
            scrub_snapshot(&db, preset).unwrap();
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            for table in [
                "recovery_receipt_outbox",
                "recovery_contact_outbox",
                "recovery_product_outbox",
            ] {
                assert_eq!(
                    count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {table}")).unwrap(),
                    i64::from(preset == ScrubPreset::Archive),
                    "preset={preset:?}, table={table}"
                );
            }
        }
    }

    #[test]
    fn recovery_outbox_cleanup_refusal_rolls_back_the_entire_scrub() {
        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            for table in [
                "recovery_receipt_outbox",
                "recovery_contact_outbox",
                "recovery_product_outbox",
            ] {
                for ignored_delete in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let db = create_fixture_db(dir.path());
                    seed_shared_mailbox_scrub_state(&db);
                    let conn = Conn::open_file(db.display().to_string()).unwrap();
                    if ignored_delete {
                        conn.execute_raw(&format!(
                            "CREATE TRIGGER preserve_recovery_debt BEFORE DELETE ON {table}
                             BEGIN SELECT RAISE(IGNORE); END"
                        ))
                        .unwrap();
                    } else {
                        conn.execute_raw(&format!(
                            "ALTER TABLE {table} RENAME TO retained_recovery_debt;
                             CREATE VIEW {table} AS SELECT * FROM retained_recovery_debt"
                        ))
                        .unwrap();
                    }
                    drop(conn);
                    let error = scrub_snapshot(&db, preset).unwrap_err();
                    assert!(matches!(error, ShareError::Validation { .. }));
                    let conn = Conn::open_file(db.display().to_string()).unwrap();
                    for (name, expected) in [
                        ("message_recipients", 1),
                        ("project_mailbox_receipts", 2),
                        ("recovery_receipt_outbox", 1),
                        ("recovery_contact_outbox", 1),
                        ("recovery_product_outbox", 1),
                        ("idempotency_keys", 2),
                    ] {
                        assert_eq!(
                            count_scalar(&conn, &format!("SELECT COUNT(*) AS cnt FROM {name}"))
                                .unwrap(),
                            expected,
                            "rollback preset={preset:?}, table={table}, observed={name}"
                        );
                    }
                    assert_eq!(message_text(&conn, "body_md"), "Hello world");
                    assert_eq!(
                        message_text(&conn, "archive_metadata_json"),
                        PRIVATE_ATTACHMENT
                    );
                    let receipts = conn
                        .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
                        .unwrap();
                    assert_eq!(
                        receipts[0].get_named::<String>("read_ts").unwrap(),
                        "read-before"
                    );
                    assert_eq!(
                        receipts[0].get_named::<String>("ack_ts").unwrap(),
                        "ack-before"
                    );
                }
            }
        }
    }

    #[test]
    fn private_state_inspection_failure_rolls_back_the_entire_scrub() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        set_attachment_text(&db, PRIVATE_ATTACHMENT);
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_raw("CREATE TABLE idempotency_keys (result_json TEXT)")
            .unwrap();
        conn.execute_sync(
            "INSERT INTO idempotency_keys VALUES (?)",
            &[SqlValue::Text(PRIVATE_ATTACHMENT.to_string())],
        )
        .unwrap();
        conn.execute_raw("CREATE VIEW proof_gate_consumed_nonces AS SELECT 1 AS nonce")
            .unwrap();
        drop(conn);
        let error = scrub_snapshot(&db, ScrubPreset::Strict).unwrap_err();
        assert!(error.to_string().contains("must be a table"));
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        assert_eq!(
            count_scalar(&conn, "SELECT COUNT(*) AS cnt FROM idempotency_keys").unwrap(),
            1
        );
        assert_eq!(message_text(&conn, "attachments"), PRIVATE_ATTACHMENT);
        assert_eq!(message_text(&conn, "body_md"), "Hello world");
        assert_eq!(
            conn.query_sync("SELECT ack_required FROM messages WHERE id = 1", &[])
                .unwrap()[0]
                .get_named::<i64>("ack_required")
                .unwrap(),
            1
        );
    }

    #[test]
    fn strict_snapshot_pipeline_removes_malformed_attachment_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fixture_db(dir.path());
        // Large enough to exercise overflow pages, and deliberately not JSON.
        let private = PRIVATE_ATTACHMENT.repeat(1024);
        set_attachment_text(&source, &private);
        let target = dir.path().join("shared.sqlite3");
        crate::create_snapshot_context(
            &source,
            &target,
            &[],
            ScrubPreset::Strict,
            crate::SnapshotPurpose::Publish,
        )
        .unwrap();
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(target.display().to_string()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT attachments, body_md FROM messages WHERE id = 1",
                &[],
            )
            .unwrap();
        assert_eq!(rows[0].get_named::<String>("attachments").unwrap(), "[]");
        assert_eq!(
            rows[0].get_named::<String>("body_md").unwrap(),
            "[Message body redacted]"
        );
        drop(conn);
        let bytes = std::fs::read(&target).unwrap();
        assert!(
            !bytes
                .windows(PRIVATE_ATTACHMENT.len())
                .any(|window| window == PRIVATE_ATTACHMENT.as_bytes())
        );
        let source_conn = Conn::open_file(source.display().to_string()).unwrap();
        assert_eq!(message_text(&source_conn, "attachments"), private);
    }

    #[test]
    fn standard_rewrites_shadowed_json_values_in_plain_and_encoded_arrays() {
        // The last value is public, so the parsed map looks clean even though
        // the original stored JSON contains private bytes under the same key.
        let raw = format!(
            "[{{\"type\":\"file\",\"path\":\"notes.txt\",\"metadata\":{{\"note\":\"{PRIVATE_ATTACHMENT}\",\"note\":\"public\"}}}}]"
        );
        for value in [raw.clone(), serde_json::to_string(&raw).unwrap()] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            set_attachment_text(&db, &value);
            let summary = scrub_snapshot(&db, ScrubPreset::Standard).unwrap();
            assert_eq!(summary.attachments_sanitized, 1);
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let text = message_text(&conn, "attachments");
            assert!(!text.contains(PRIVATE_ATTACHMENT));
            let parsed: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                parsed,
                serde_json::json!([{
                    "type": "file", "path": "notes.txt", "metadata": {"note": "public"}
                }])
            );
            drop(conn);
            // Normalization is not a perpetual mutation or an inflated count.
            let again = scrub_snapshot(&db, ScrubPreset::Standard).unwrap();
            assert_eq!(again.attachments_sanitized, 0);
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            assert_eq!(message_text(&conn, "attachments"), text);
        }
    }

    #[test]
    fn standard_canonicalization_preserves_public_metadata_and_archive_bytes() {
        let raw = "[ { \"type\": \"file\", \"path\": \"notes.txt\", \"metadata\": { \"unicode\": \"\\u03bb\", \"count\": 2, \"nested\": [null, true] } } ]";
        for preset in [ScrubPreset::Standard, ScrubPreset::Archive] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            set_attachment_text(&db, raw);
            scrub_snapshot(&db, preset).unwrap();
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let text = message_text(&conn, "attachments");
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                serde_json::from_str::<Value>(raw).unwrap()
            );
            if matches!(preset, ScrubPreset::Archive) {
                assert_eq!(text, raw);
            } else {
                assert_eq!(
                    text,
                    crate::encode_json(&serde_json::from_str::<Value>(raw).unwrap(), "test")
                        .unwrap()
                );
            }
        }
    }

    #[test]
    fn standard_snapshot_pipeline_does_not_publish_shadowed_private_json() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fixture_db(dir.path());
        let raw = format!(
            "[{{\"metadata\":{{\"note\":\"{}\"}},\"metadata\":{{\"note\":\"public\"}},\"path\":\"notes.txt\"}}]",
            PRIVATE_ATTACHMENT.repeat(1024)
        );
        set_attachment_text(&source, &raw);
        let target = dir.path().join("shared.sqlite3");
        crate::create_snapshot_context(
            &source,
            &target,
            &[],
            ScrubPreset::Standard,
            crate::SnapshotPurpose::Publish,
        )
        .unwrap();
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(target.display().to_string()).unwrap();
        let rows = conn
            .query_sync("SELECT attachments FROM messages WHERE id = 1", &[])
            .unwrap();
        let text = rows[0].get_named::<String>("attachments").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            serde_json::json!([{
                "metadata": {"note": "public"}, "path": "notes.txt"
            }])
        );
        drop(conn);
        let bytes = std::fs::read(&target).unwrap();
        assert!(
            !bytes
                .windows(PRIVATE_ATTACHMENT.len())
                .any(|window| window == PRIVATE_ATTACHMENT.as_bytes())
        );
        let source_conn = Conn::open_file(source.display().to_string()).unwrap();
        assert_eq!(message_text(&source_conn, "attachments"), raw);
    }

    #[test]
    fn scrub_text_finds_github_pat() {
        let (result, count) = scrub_text("Token: ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
        assert_eq!(result, "Token: [REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_finds_secret_assignments() {
        for (input, expected) in [
            (
                "export HTTP_BEARER_TOKEN=Zm9vYmFyYmF6cXV4MTIzNDU2 now",
                "export [REDACTED] now",
            ),
            (
                "my sender_token: 'Rk9PQkFSQkFaUVVYMTIzNDU2Nzg5MEFCQ0RFRkdISUo'",
                "my [REDACTED]'",
            ),
            (
                r#"{"api_key": "abcdEFGH12345678ijkl"}"#,
                r#"{"[REDACTED]"}"#,
            ),
        ] {
            let (result, count) = scrub_text(input);
            assert_eq!(result, expected, "input: {input}");
            assert_eq!(count, 1, "input: {input}");
        }
        // Not secrets: the name does not end in a secret word, the value is a
        // short word, or an earlier pattern already redacted it.
        for input in [
            "token_count = 12345678901234567890",
            "the sender token: required",
            "the KEY=VALUE pattern",
        ] {
            assert_eq!(scrub_text(input), (input.to_string(), 0), "input: {input}");
        }
        assert_eq!(
            scrub_text("Token: ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"),
            ("Token: [REDACTED]".to_string(), 1)
        );
    }

    #[test]
    fn scrub_text_finds_multiple_patterns() {
        let input = "Use sk-abcdef0123456789012345 and bearer MyToken1234567890123456.";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "Use [REDACTED] and [REDACTED]");
        assert_eq!(count, 2);
    }

    #[test]
    fn scrub_text_jwt() {
        let input = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "[REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_base64_token() {
        let input = "Authorization: Bearer dGVzdF9rZXk6c2VjcmV0L3ZhbHVlKys9";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "Authorization: [REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_multiline_pem_private_key() {
        let input =
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQ\n-----END PRIVATE KEY-----";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "[REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_url_embedded_credentials() {
        let input = "Fetch https://alice:s3cr3t@example.com/path now";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "Fetch [REDACTED]example.com/path now");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_environment_variable_references() {
        let input = "set $SECRET_KEY and $API_TOKEN before launch";
        let (result, count) = scrub_text(input);
        assert_eq!(result, "set [REDACTED] and [REDACTED] before launch");
        assert_eq!(count, 2);
    }

    #[test]
    fn scrub_text_is_idempotent() {
        let input = "Use sk-abcdef0123456789012345 immediately";
        let (once, count_once) = scrub_text(input);
        let (twice, count_twice) = scrub_text(&once);
        assert_eq!(once, "Use [REDACTED] immediately");
        assert_eq!(twice, once);
        assert_eq!(count_once, 1);
        assert_eq!(count_twice, 0);
    }

    #[test]
    fn scrub_text_binary_safe_for_nonsecrets() {
        let input = "\u{0}\u{1}\u{2}plain\u{7f}\u{8}";
        let (result, count) = scrub_text(input);
        assert_eq!(result, input);
        assert_eq!(count, 0);
    }

    #[test]
    fn scrub_structure_removes_redact_keys() {
        let input: Value = serde_json::from_str(
            r#"[{"type":"file","path":"data.json","download_url":"https://secret.example.com","authorization":"Bearer abc"}]"#,
        ).unwrap();
        let (result, _, keys_removed) = scrub_structure(&input, 0);
        let arr = result.as_array().unwrap();
        let obj = arr[0].as_object().unwrap();
        assert!(!obj.contains_key("download_url"));
        assert!(!obj.contains_key("authorization"));
        assert!(obj.contains_key("type"));
        assert!(obj.contains_key("path"));
        assert_eq!(keys_removed, 2);
    }

    #[test]
    fn scrub_structure_nested_secret_recursion() {
        let input: Value = serde_json::json!([{
            "type": "file",
            "metadata": {
                "nested": {
                    "token": "ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"
                },
                "events": [
                    {
                        "payload": "Bearer dGVzdF90b2tlbl9uZXN0ZWQxMjM0NTY3ODkw"
                    }
                ]
            }
        }]);
        let (result, replacements, keys_removed) = scrub_structure(&input, 0);
        assert_eq!(replacements, 2);
        assert_eq!(keys_removed, 0);

        let arr = result.as_array().unwrap();
        let root = arr[0].as_object().unwrap();
        assert_eq!(
            root["metadata"]["nested"]["token"].as_str(),
            Some("[REDACTED]")
        );
        assert_eq!(
            root["metadata"]["events"][0]["payload"].as_str(),
            Some("[REDACTED]")
        );
    }

    #[test]
    fn scrub_structure_scrubs_secrets_deeper_than_20_levels() {
        let mut nested = serde_json::json!("ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
        for _ in 0..25 {
            nested = serde_json::json!({ "nested": nested });
        }
        let input: Value = serde_json::json!([{ "metadata": nested }]);

        let (result, replacements, keys_removed) = scrub_structure(&input, 0);
        assert_eq!(replacements, 1);
        assert_eq!(keys_removed, 0);

        let mut cursor = &result[0]["metadata"];
        for _ in 0..25 {
            cursor = &cursor["nested"];
        }
        assert_eq!(cursor.as_str(), Some("[REDACTED]"));
    }

    #[test]
    fn scrub_structure_multiline_key_removal() {
        let input: Value = serde_json::json!([{
            "type": "file",
            "path": "data.json",
            "authorization\r\n": "Bearer abcdefghijklmnopqrstuvwxyz123456",
            " signed_url ": "https://secret.example.com",
            "headers\t": {"x-trace":"1"}
        }]);
        let (result, replacements, keys_removed) = scrub_structure(&input, 0);
        let arr = result.as_array().unwrap();
        let obj = arr[0].as_object().unwrap();

        assert_eq!(replacements, 0);
        assert_eq!(keys_removed, 3);
        assert!(obj.contains_key("type"));
        assert!(obj.contains_key("path"));
        assert!(!obj.contains_key("authorization\r\n"));
        assert!(!obj.contains_key(" signed_url "));
        assert!(!obj.contains_key("headers\t"));
    }

    #[test]
    fn archive_preset_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let summary = scrub_snapshot(&db, ScrubPreset::Archive).unwrap();
        assert_eq!(summary.ack_flags_cleared, 0);
        assert_eq!(summary.recipients_cleared, 0);
        assert_eq!(summary.file_reservations_removed, 0);
        assert_eq!(summary.agent_links_removed, 0);
        assert_eq!(summary.secrets_replaced, 0);
        assert_eq!(summary.bodies_redacted, 0);
        assert_eq!(summary.attachments_cleared, 0);
    }

    #[test]
    fn sharing_presets_remove_registration_tokens_but_archive_preserves_them() {
        for (preset, expected_token) in [
            (ScrubPreset::Standard, None),
            (ScrubPreset::Strict, None),
            (ScrubPreset::Archive, Some("registration-secret")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw("ALTER TABLE agents ADD COLUMN registration_token TEXT")
                .unwrap();
            conn.execute_raw(
                "UPDATE agents SET registration_token = 'registration-secret' WHERE id = 1",
            )
            .unwrap();
            drop(conn);

            scrub_snapshot(&db, preset).unwrap();

            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let rows = conn
                .query_sync("SELECT registration_token FROM agents WHERE id = 1", &[])
                .unwrap();
            let token = rows[0]
                .get_named::<Option<String>>("registration_token")
                .unwrap();
            assert_eq!(token.as_deref(), expected_token, "preset={preset:?}");
            drop(conn);

            // A share export publishes the bundle, so the token goes even under
            // the lossless archive preset.
            let removed = clear_registration_tokens(&db).unwrap();
            assert_eq!(removed, i64::from(expected_token.is_some()));
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let rows = conn
                .query_sync("SELECT registration_token FROM agents WHERE id = 1", &[])
                .unwrap();
            assert_eq!(
                rows[0]
                    .get_named::<Option<String>>("registration_token")
                    .unwrap(),
                None,
                "published bundles carry no tokens, preset={preset:?}"
            );
        }
    }

    #[test]
    fn scrub_clears_tool_metrics_for_sharing_presets_but_keeps_for_archive() {
        // `tool_metrics_snapshots` is global, not project-keyed, so project
        // scoping never filters it. A sharing export must drop it (it would
        // otherwise leak cross-project tool telemetry); the full-fidelity
        // archive preset must keep it.
        fn seed_tool_metrics(db: &std::path::Path) {
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "CREATE TABLE tool_metrics_snapshots (id INTEGER PRIMARY KEY, tool_name TEXT, capabilities_json TEXT DEFAULT '', calls INTEGER DEFAULT 0)",
            )
            .unwrap();
            conn.execute_raw(
                "INSERT INTO tool_metrics_snapshots (id, tool_name, capabilities_json, calls) VALUES (1, 'send_message', '[\"messaging\"]', 7)",
            )
            .unwrap();
        }
        fn tool_metrics_count(db: &std::path::Path) -> i64 {
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            let rows = conn
                .query_sync("SELECT COUNT(*) AS cnt FROM tool_metrics_snapshots", &[])
                .unwrap();
            rows[0].get_named("cnt").unwrap_or(-1)
        }

        for (preset, expected, label) in [
            (ScrubPreset::Standard, 0, "standard"),
            (ScrubPreset::Strict, 0, "strict"),
            (ScrubPreset::Archive, 1, "archive"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            seed_tool_metrics(&db);
            scrub_snapshot(&db, preset).unwrap();
            assert_eq!(
                tool_metrics_count(&db),
                expected,
                "tool_metrics_snapshots row count after {label} scrub"
            );
        }
    }

    #[test]
    fn scrub_presets_apply_distinct_redaction_levels() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = create_fixture_db(dir.path());
        let source_conn = Conn::open_file(source_db.display().to_string()).unwrap();
        source_conn
            .execute_sync(
                "UPDATE messages SET ack_required = 1, body_md = ?, attachments = ? WHERE id = 1",
                &[
                    SqlValue::Text("body has sk-abcdef0123456789012345".to_string()),
                    SqlValue::Text(
                        r#"[{"type":"file","download_url":"https://secret.example.com","authorization":"Bearer abcdefghijklmnopqrstuvwxyz123456","path":"data.json"}]"#
                            .to_string(),
                    ),
                ],
            )
            .unwrap();

        let standard_db = dir.path().join("standard.sqlite3");
        let strict_db = dir.path().join("strict.sqlite3");
        let archive_db = dir.path().join("archive.sqlite3");
        crate::create_sqlite_snapshot(&source_db, &standard_db, false).unwrap();
        crate::create_sqlite_snapshot(&source_db, &strict_db, false).unwrap();
        crate::create_sqlite_snapshot(&source_db, &archive_db, false).unwrap();

        scrub_snapshot(&standard_db, ScrubPreset::Standard).unwrap();
        scrub_snapshot(&strict_db, ScrubPreset::Strict).unwrap();
        scrub_snapshot(&archive_db, ScrubPreset::Archive).unwrap();

        fn fetch_message_state(db_path: &std::path::Path) -> (i64, String, String, String) {
            let conn = Conn::open_file(db_path.display().to_string()).unwrap();
            let rows = conn
                .query_sync(
                    "SELECT ack_required, body_md, attachments, recipients_json FROM messages WHERE id = 1",
                    &[],
                )
                .unwrap();
            let row = rows.first().unwrap();
            let ack_required: i64 = row.get_named("ack_required").unwrap_or(0);
            let body_md: String = row.get_named("body_md").unwrap_or_default();
            let attachments: String = row.get_named("attachments").unwrap_or_default();
            let recipients_json: String = row.get_named("recipients_json").unwrap_or_default();
            (ack_required, body_md, attachments, recipients_json)
        }

        fn recipient_row_count(db_path: &std::path::Path) -> i64 {
            let conn = Conn::open_file(db_path.display().to_string()).unwrap();
            let rows = conn
                .query_sync("SELECT COUNT(*) AS cnt FROM message_recipients", &[])
                .unwrap();
            rows[0].get_named("cnt").unwrap_or(0)
        }

        let (std_ack, std_body, std_attachments, std_recipients_json) =
            fetch_message_state(&standard_db);
        assert_eq!(std_ack, 0);
        assert_eq!(std_body, "body has [REDACTED]");
        let std_attachment_json: Value = serde_json::from_str(&std_attachments).unwrap();
        let std_obj = std_attachment_json.as_array().unwrap()[0]
            .as_object()
            .unwrap();
        assert!(!std_obj.contains_key("download_url"));
        assert!(!std_obj.contains_key("authorization"));
        assert_eq!(
            std_obj.get("path").and_then(Value::as_str),
            Some("data.json")
        );
        assert_eq!(recipient_row_count(&standard_db), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&std_recipients_json).unwrap(),
            serde_json::json!({"to":["TestAgent"],"cc":[],"bcc":[]})
        );

        let (strict_ack, strict_body, strict_attachments, strict_recipients_json) =
            fetch_message_state(&strict_db);
        assert_eq!(strict_ack, 0);
        assert_eq!(strict_body, "[Message body redacted]");
        assert_eq!(strict_attachments, "[]");
        assert_eq!(recipient_row_count(&strict_db), 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&strict_recipients_json).unwrap(),
            serde_json::json!({"to":[],"cc":[],"bcc":[]})
        );

        let (archive_ack, archive_body, archive_attachments, archive_recipients_json) =
            fetch_message_state(&archive_db);
        assert_eq!(archive_ack, 1);
        assert_eq!(archive_body, "body has sk-abcdef0123456789012345");
        assert!(archive_attachments.contains("download_url"));
        assert!(archive_attachments.contains("authorization"));
        assert_eq!(recipient_row_count(&archive_db), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&archive_recipients_json).unwrap(),
            serde_json::json!({"to":["TestAgent"],"cc":[],"bcc":[]})
        );
    }

    #[test]
    fn strict_scrub_removes_recipient_metadata_from_finalized_views() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());

        scrub_snapshot(&db, ScrubPreset::Strict).unwrap();
        crate::build_materialized_views(&db, false).unwrap();

        let conn = Conn::open_file(db.display().to_string()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT recipients FROM message_overview_mv WHERE id = 1",
                &[],
            )
            .unwrap();
        let recipients: String = rows[0].get_named("recipients").unwrap();
        assert!(
            recipients.is_empty(),
            "strict export must not leak recipients"
        );
    }

    #[test]
    fn scrubbed_read_state_takes_its_inbox_stats_aggregates_with_it() {
        // Standard clears read/ack state and strict drops recipients; both must
        // drop the per-agent unread/ack-pending counts derived from them. The
        // lossless archive preset keeps them.
        for (preset, expected_rows) in [
            (ScrubPreset::Standard, 0),
            (ScrubPreset::Strict, 0),
            (ScrubPreset::Archive, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "CREATE TABLE inbox_stats (
                    agent_id INTEGER PRIMARY KEY,
                    total_count INTEGER NOT NULL DEFAULT 0,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    ack_pending_count INTEGER NOT NULL DEFAULT 0,
                    last_message_ts INTEGER
                )",
            )
            .unwrap();
            conn.execute_raw(
                "INSERT INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts)
                 VALUES (1, 4, 2, 1, 12345)",
            )
            .unwrap();

            scrub_snapshot(&db, preset).unwrap();

            let rows = conn
                .query_sync("SELECT COUNT(*) AS cnt FROM inbox_stats", &[])
                .unwrap();
            let remaining: i64 = rows[0].get_named("cnt").unwrap_or(0);
            assert_eq!(remaining, expected_rows, "preset={preset:?}");
        }
    }

    #[test]
    fn standard_scrub_refreshes_existing_export_shadow_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_sync(
            "UPDATE messages SET subject = ?, body_md = ?, attachments = ? WHERE id = 1",
            &[
                SqlValue::Text("subject sk-abcdef0123456789012345".to_string()),
                SqlValue::Text("body has sk-abcdef0123456789012345".to_string()),
                SqlValue::Text(
                    r#"[{"type":"file","download_url":"https://secret.example.com","path":"data.json"}]"#
                        .to_string(),
                ),
            ],
        )
        .unwrap();

        crate::build_materialized_views(&db, false).unwrap();
        crate::create_performance_indexes(&db).unwrap();

        scrub_snapshot(&db, ScrubPreset::Standard).unwrap();

        let message_rows = conn
            .query_sync(
                "SELECT latest_snippet FROM message_overview_mv WHERE id = 1",
                &[],
            )
            .unwrap();
        let latest_snippet: String = message_rows[0].get_named("latest_snippet").unwrap();
        assert_eq!(latest_snippet, "body has [REDACTED]");

        let lower_rows = conn
            .query_sync("SELECT subject_lower FROM messages WHERE id = 1", &[])
            .unwrap();
        let subject_lower: String = lower_rows[0].get_named("subject_lower").unwrap();
        assert_eq!(subject_lower, "subject [redacted]");
    }

    #[test]
    fn strict_scrub_refreshes_existing_finalized_views_without_manual_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();
        conn.execute_sync(
            "UPDATE messages SET attachments = ? WHERE id = 1",
            &[SqlValue::Text(
                r#"[{"type":"file","path":"data.json","bytes":42}]"#.to_string(),
            )],
        )
        .unwrap();

        crate::build_materialized_views(&db, false).unwrap();
        scrub_snapshot(&db, ScrubPreset::Strict).unwrap();

        let overview_rows = conn
            .query_sync(
                "SELECT recipients, attachment_count FROM message_overview_mv WHERE id = 1",
                &[],
            )
            .unwrap();
        let recipients: String = overview_rows[0].get_named("recipients").unwrap();
        let attachment_count: i64 = overview_rows[0].get_named("attachment_count").unwrap();
        assert_eq!(recipients, "");
        assert_eq!(attachment_count, 0);

        let attachment_rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM attachments_by_message_mv WHERE message_id = 1",
                &[],
            )
            .unwrap();
        let remaining: i64 = attachment_rows[0].get_named("cnt").unwrap_or(0);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn strict_privacy_corpus_redacts_paths_and_preserves_product_proof() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();

        conn.execute_raw(
            "UPDATE projects SET human_key = '/home/ubuntu/private/acme-client' WHERE id = 1",
        )
        .unwrap();
        conn.execute_raw(
            "INSERT INTO agents VALUES (2, 1, 'PeerAgent', '', '', '', '', '', 'auto', 'auto')",
        )
        .unwrap();
        conn.execute_raw(
            "UPDATE messages \
             SET subject = 'Deploy sk-abcdef0123456789012345', \
                 body_md = 'Bearer dGVzdF90b2tlbl9uZXN0ZWQxMjM0NTY3ODkw from /home/ubuntu/private/acme-client', \
                 ack_required = 1, \
                 attachments = '[{\"type\":\"file\",\"path\":\"/home/ubuntu/private/acme-client/secrets.txt\",\"download_url\":\"https://signed.example.com\",\"authorization\":\"Bearer abcdefghijklmnopqrstuvwxyz123456\",\"metadata\":{\"token\":\"ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789\"}}]' \
             WHERE id = 1",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE inbox_stats (
                agent_id INTEGER PRIMARY KEY,
                total_count INTEGER NOT NULL DEFAULT 0,
                unread_count INTEGER NOT NULL DEFAULT 0,
                ack_pending_count INTEGER NOT NULL DEFAULT 0,
                last_message_ts INTEGER
            )",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE file_reservation_releases (
                reservation_id INTEGER PRIMARY KEY,
                released_ts INTEGER NOT NULL
            )",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE products (
                id INTEGER PRIMARY KEY,
                product_uid TEXT NOT NULL,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE product_project_links (
                id INTEGER PRIMARY KEY,
                product_id INTEGER NOT NULL,
                project_id INTEGER NOT NULL,
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO inbox_stats VALUES (1, 9, 4, 2, 123456)")
            .unwrap();
        conn.execute_raw(
            "INSERT INTO file_reservations VALUES (10, 1, 1, '/home/ubuntu/private/acme-client/src/*.rs', 1, 'contains ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789', '', '', NULL)",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO file_reservation_releases VALUES (10, 777)")
            .unwrap();
        conn.execute_raw(
            "INSERT INTO agent_links VALUES (10, 1, 1, 1, 2, 'accepted', 'Contact for /home/ubuntu/private/acme-client', '', '', NULL)",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO products VALUES (10, 'prod-public', 'Public Product', '')")
            .unwrap();
        conn.execute_raw("INSERT INTO product_project_links VALUES (10, 10, 1, '')")
            .unwrap();

        let summary = scrub_snapshot(&db, ScrubPreset::Strict).unwrap();
        assert_eq!(summary.file_reservations_removed, 1);
        assert_eq!(summary.agent_links_removed, 1);
        assert_eq!(summary.recipients_cleared, 1);
        assert_eq!(summary.bodies_redacted, 1);
        assert_eq!(summary.attachments_cleared, 1);

        crate::build_materialized_views(&db, false).unwrap();
        let rows = conn
            .query_sync(
                "SELECT subject, body_md, attachments, recipients_json, p.human_key \
                 FROM messages m JOIN projects p ON p.id = m.project_id \
                 WHERE m.id = 1",
                &[],
            )
            .unwrap();
        let subject: String = rows[0].get_named("subject").unwrap();
        let body_md: String = rows[0].get_named("body_md").unwrap();
        let attachments: String = rows[0].get_named("attachments").unwrap();
        let recipients_json: String = rows[0].get_named("recipients_json").unwrap();
        let human_key: String = rows[0].get_named("human_key").unwrap();
        assert_eq!(subject, "Deploy [REDACTED]");
        assert_eq!(body_md, "[Message body redacted]");
        assert_eq!(attachments, "[]");
        assert_eq!(
            serde_json::from_str::<Value>(&recipients_json).unwrap(),
            serde_json::json!({"to":[],"cc":[],"bcc":[]})
        );
        assert_eq!(human_key, "[project path redacted: test]");

        fn table_count(conn: &Conn, table: &str) -> i64 {
            let rows = conn
                .query_sync(&format!("SELECT COUNT(*) AS cnt FROM {table}"), &[])
                .unwrap();
            rows[0].get_named("cnt").unwrap_or(0)
        }

        assert_eq!(table_count(&conn, "message_recipients"), 0);
        assert_eq!(table_count(&conn, "inbox_stats"), 0);
        assert_eq!(table_count(&conn, "file_reservations"), 0);
        assert_eq!(table_count(&conn, "file_reservation_releases"), 0);
        assert_eq!(table_count(&conn, "agent_links"), 0);

        let product_rows = conn
            .query_sync(
                "SELECT p.product_uid, p.name, l.project_id \
                 FROM products p JOIN product_project_links l ON l.product_id = p.id",
                &[],
            )
            .unwrap();
        assert_eq!(product_rows.len(), 1);
        let product_uid: String = product_rows[0].get_named("product_uid").unwrap();
        let product_name: String = product_rows[0].get_named("name").unwrap();
        let product_project_id: i64 = product_rows[0].get_named("project_id").unwrap();
        assert_eq!(product_uid, "prod-public");
        assert_eq!(product_name, "Public Product");
        assert_eq!(product_project_id, 1);

        let output = dir.path().join("site");
        crate::render_static_site(
            &db,
            &output,
            &crate::StaticRenderConfig {
                redaction: crate::ExportRedactionPolicy::from_preset(ScrubPreset::Strict),
                ..crate::StaticRenderConfig::default()
            },
        )
        .unwrap();
        let rendered_paths = [
            "viewer/pages/projects.html",
            "viewer/pages/projects/test/index.html",
            "viewer/pages/messages/1.html",
            "viewer/data/navigation.json",
            "viewer/data/search_index.json",
        ];
        let rendered = rendered_paths
            .iter()
            .map(|path| std::fs::read_to_string(output.join(path)).unwrap())
            .collect::<Vec<_>>()
            .join("\n");

        for private in [
            "/home/ubuntu/private/acme-client",
            "sk-abcdef0123456789012345",
            "ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789",
            "PeerAgent",
        ] {
            assert!(
                !rendered.contains(private),
                "strict static export leaked private token: {private}"
            );
        }
        assert!(rendered.contains("[project path redacted: test]"));
        assert!(rendered.contains("data-redaction-reason=\"body_redacted\""));
    }

    #[test]
    fn standard_scrub_removes_secrets_from_task_description_and_rationale() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();

        // A GitHub PAT (ghp_ + 36 chars) tucked into an agent's task_description
        // and a sibling-suggestion rationale — neither is a message field, so
        // before the fix these shipped verbatim in a shared bundle's DB.
        let secret_token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
        conn.execute_raw(&format!(
            "UPDATE agents SET task_description = 'Deploy with {secret_token} to prod' WHERE id = 1"
        ))
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE project_sibling_suggestions (
                id INTEGER PRIMARY KEY,
                project_a_id INTEGER NOT NULL,
                project_b_id INTEGER NOT NULL,
                score REAL NOT NULL DEFAULT 0.0,
                status TEXT NOT NULL DEFAULT 'suggested',
                rationale TEXT NOT NULL DEFAULT '',
                created_ts TEXT NOT NULL DEFAULT '',
                evaluated_ts TEXT NOT NULL DEFAULT '',
                confirmed_ts TEXT,
                dismissed_ts TEXT
            )",
        )
        .unwrap();
        conn.execute_raw(&format!(
            "INSERT INTO project_sibling_suggestions (id, project_a_id, project_b_id, score, rationale) \
             VALUES (1, 1, 1, 0.9, 'shared deploy key {secret_token}')"
        ))
        .unwrap();

        let summary = scrub_snapshot(&db, ScrubPreset::Standard).unwrap();

        let task: String = conn
            .query_sync("SELECT task_description FROM agents WHERE id = 1", &[])
            .unwrap()[0]
            .get_named("task_description")
            .unwrap();
        let rationale: String = conn
            .query_sync(
                "SELECT rationale FROM project_sibling_suggestions WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named("rationale")
            .unwrap();

        assert!(
            !task.contains(secret_token),
            "task_description secret must be scrubbed, got {task:?}"
        );
        assert!(
            !rationale.contains(secret_token),
            "sibling-suggestion rationale secret must be scrubbed, got {rationale:?}"
        );
        assert!(
            summary.secrets_replaced >= 2,
            "both non-message-field secrets should be counted, got {}",
            summary.secrets_replaced
        );
    }

    #[test]
    fn scoped_out_project_paths_are_redacted_in_kept_messages() {
        // `--project test` deleted the other project before the scrub ran;
        // a kept message that mentions its path must not ship it.
        let body_after = |scoped_out: &[(String, String)]| {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "UPDATE messages SET body_md = 'Compare with /home/alice/clients/acme-merger/plan.md' \
                 WHERE id = 1",
            )
            .unwrap();
            scrub_snapshot_redacting(&db, ScrubPreset::Standard, scoped_out).unwrap();
            let rows = conn
                .query_sync("SELECT body_md FROM messages WHERE id = 1", &[])
                .unwrap();
            rows[0].get_named::<String>("body_md").unwrap()
        };

        let redacted = body_after(&[(
            "acme-merger".to_string(),
            "/home/alice/clients/acme-merger".to_string(),
        )]);
        assert!(
            !redacted.contains("/home/alice/clients/acme-merger"),
            "{redacted}"
        );
        assert!(redacted.contains("plan.md"), "{redacted}");

        // Without the scoped-out list the path survives (the old behaviour).
        let kept = body_after(&[]);
        assert!(kept.contains("/home/alice/clients/acme-merger"), "{kept}");
    }

    #[test]
    fn published_slugs_keep_only_the_last_directory() {
        let projects = [
            ("home-alice-clients-acme", "/home/alice/clients/acme"),
            ("home-alice-work-acme", "/home/alice/work/Acme/"),
            ("acme-2", "acme-2"),
            ("c-users-alice-repo", r"C:\Users\Alice\Repo"),
            ("opt", "/opt"),
            ("chosen", "/home/alice/other"),
            ("home-alice", "/home/alice/日本"),
        ]
        .map(|(slug, human_key)| (slug.to_string(), human_key.to_string()));
        let names = published_slugs(&projects);
        assert_eq!(
            names,
            [
                "acme", "acme-3", "acme-2", "repo", "opt", "chosen", "project"
            ]
        );

        // A project that is added later takes no published name away.
        let mut later = projects.to_vec();
        later.push(("srv-acme".to_string(), "/srv/acme".to_string()));
        assert_eq!(published_slugs(&later)[..7], names);
        assert_eq!(published_slugs(&later)[7], "acme-4");
    }

    #[test]
    fn sharing_presets_publish_no_parent_directory_as_part_of_a_slug() {
        for preset in [
            ScrubPreset::Standard,
            ScrubPreset::Strict,
            ScrubPreset::Archive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = create_fixture_db(dir.path());
            let conn = Conn::open_file(db.display().to_string()).unwrap();
            conn.execute_raw(
                "UPDATE projects SET slug = 'home-alice-clients-acme', \
                 human_key = '/home/alice/clients/acme' WHERE id = 1; \
                 INSERT INTO projects VALUES \
                 (2, 'home-alice-work-acme', '/home/alice/work/acme', ''); \
                 UPDATE agents SET task_description = 'Builds home-alice-work-acme'; \
                 UPDATE messages SET thread_id = 'home-alice-clients-acme-kickoff', \
                 subject = 'For project:home-alice-clients-acme', \
                 body_md = 'HOME-ALICE-CLIENTS-ACME replaces home-alice-old-plan \
                 in _home-alice-clients-acme_v2', \
                 recipients_json = '{\"to\":[\"project:home-alice-clients-acme\"],\"cc\":[],\"bcc\":[]}', \
                 attachments = '[{\"type\":\"file\",\
                 \"path\":\"projects/home-alice-clients-acme/attachments/a.webp\",\
                 \"note\":\"from home-alice-clients-acme\"}]'",
            )
            .unwrap();

            scrub_snapshot_redacting(
                &db,
                preset,
                &[(
                    "home-alice-old-plan".to_string(),
                    "/home/alice/old/plan".to_string(),
                )],
            )
            .unwrap();

            let text = |sql: &str| {
                conn.query_sync(sql, &[])
                    .unwrap()
                    .iter()
                    .map(|row| row.get_named::<String>("v").unwrap())
                    .collect::<Vec<_>>()
            };
            let slugs = text("SELECT slug AS v FROM projects ORDER BY id");
            let thread = text("SELECT thread_id AS v FROM messages");
            let attachments = text("SELECT attachments AS v FROM messages").concat();
            if preset == ScrubPreset::Archive {
                assert_eq!(slugs, ["home-alice-clients-acme", "home-alice-work-acme"]);
                assert_eq!(thread, ["home-alice-clients-acme-kickoff"]);
                continue;
            }
            assert_eq!(slugs, ["acme", "acme-2"], "{preset}");
            assert_eq!(thread, ["acme-kickoff"], "{preset}");
            let rest = text(
                "SELECT human_key AS v FROM projects UNION ALL \
                 SELECT task_description FROM agents UNION ALL \
                 SELECT subject || ' ' || body_md || ' ' || recipients_json FROM messages",
            )
            .join("\n");
            assert!(!rest.to_lowercase().contains("alice"), "{preset}: {rest}");
            assert!(rest.contains("For project:acme"), "{preset}: {rest}");
            if preset == ScrubPreset::Standard {
                assert!(rest.contains("acme replaces plan in _acme_v2"), "{rest}");
                assert!(rest.contains(r#"{"to":["project:acme"],"#), "{rest}");
                // The bundler reads the file from here and publishes less.
                assert!(
                    attachments.contains("projects/home-alice-clients-acme/attachments/a.webp"),
                    "{attachments}"
                );
                assert!(attachments.contains("from acme"), "{attachments}");
            }
        }
    }

    #[test]
    fn standard_privacy_redacts_project_paths_in_retained_text_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let conn = Conn::open_file(db.display().to_string()).unwrap();

        conn.execute_raw(
            "UPDATE projects SET human_key = '/home/ubuntu/private/acme-client' WHERE id = 1",
        )
        .unwrap();
        conn.execute_raw(
            "UPDATE agents \
             SET task_description = 'Working in /home/ubuntu/private/acme-client' \
             WHERE id = 1",
        )
        .unwrap();
        conn.execute_raw(
            "UPDATE messages \
             SET subject = 'Open /home/ubuntu/private/acme-client', \
                 body_md = 'See /home/ubuntu/private/acme-client/src/lib.rs', \
                 attachments = '[{\"type\":\"file\",\"path\":\"/home/ubuntu/private/acme-client/secrets.txt\",\"metadata\":{\"note\":\"from /home/ubuntu/private/acme-client\"}}]' \
             WHERE id = 1",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE project_sibling_suggestions (
                id INTEGER PRIMARY KEY,
                project_a_id INTEGER NOT NULL,
                project_b_id INTEGER NOT NULL,
                score REAL NOT NULL DEFAULT 0.0,
                status TEXT NOT NULL DEFAULT 'suggested',
                rationale TEXT NOT NULL DEFAULT '',
                created_ts TEXT NOT NULL DEFAULT '',
                evaluated_ts TEXT NOT NULL DEFAULT '',
                confirmed_ts TEXT,
                dismissed_ts TEXT
            )",
        )
        .unwrap();
        conn.execute_raw(
            "INSERT INTO project_sibling_suggestions \
             (id, project_a_id, project_b_id, score, rationale) \
             VALUES (1, 1, 1, 0.9, 'same checkout at /home/ubuntu/private/acme-client')",
        )
        .unwrap();

        scrub_snapshot(&db, ScrubPreset::Standard).unwrap();

        let rows = conn
            .query_sync(
                "SELECT p.human_key, a.task_description, m.subject, m.body_md, m.attachments, s.rationale \
                 FROM projects p \
                 JOIN agents a ON a.project_id = p.id \
                 JOIN messages m ON m.project_id = p.id \
                 JOIN project_sibling_suggestions s ON s.project_a_id = p.id \
                 WHERE p.id = 1",
                &[],
            )
            .unwrap();
        let rendered = [
            rows[0].get_named::<String>("human_key").unwrap(),
            rows[0].get_named::<String>("task_description").unwrap(),
            rows[0].get_named::<String>("subject").unwrap(),
            rows[0].get_named::<String>("body_md").unwrap(),
            rows[0].get_named::<String>("attachments").unwrap(),
            rows[0].get_named::<String>("rationale").unwrap(),
        ]
        .join("\n");

        assert!(
            !rendered.contains("/home/ubuntu/private/acme-client"),
            "standard scrub must not retain raw local project paths: {rendered}"
        );
        assert!(rendered.contains("[project path redacted: test]"));
        assert!(rendered.contains("secrets.txt"));
    }

    /// Conformance test against the Python fixture for all 3 presets.
    #[test]
    fn conformance_scrub_standard() {
        run_conformance_preset(ScrubPreset::Standard, "expected_standard.json");
    }

    #[test]
    fn conformance_scrub_strict() {
        run_conformance_preset(ScrubPreset::Strict, "expected_strict.json");
    }

    #[test]
    fn conformance_scrub_archive() {
        run_conformance_preset(ScrubPreset::Archive, "expected_archive.json");
    }

    fn run_conformance_preset(preset: ScrubPreset, expected_file: &str) {
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../mcp-agent-mail-conformance/tests/conformance/fixtures/share");

        let source = fixture_dir.join("needs_scrub.sqlite3");
        if !source.exists() {
            eprintln!("Skipping: fixture not found");
            return;
        }

        let expected_path = fixture_dir.join(expected_file);
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap();

        // Create a snapshot copy so we don't modify the fixture
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("scrub_test.sqlite3");
        crate::create_sqlite_snapshot(&source, &snapshot, false).unwrap();

        let summary = scrub_snapshot(&snapshot, preset).unwrap();
        let summary_json = serde_json::to_value(&summary).unwrap();
        let expected_summary = &expected["summary"];

        // Compare summary fields
        for key in [
            "preset",
            "pseudonym_salt",
            "agents_total",
            "agents_pseudonymized",
            "ack_flags_cleared",
            "recipients_cleared",
            "file_reservations_removed",
            "agent_links_removed",
            "secrets_replaced",
            "attachments_sanitized",
            "bodies_redacted",
            "attachments_cleared",
        ] {
            assert_eq!(
                summary_json[key], expected_summary[key],
                "summary.{key} mismatch for {preset} preset"
            );
        }

        // Verify message content
        let conn = Conn::open_file(snapshot.display().to_string()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT id, subject, body_md, ack_required, attachments FROM messages ORDER BY id",
                &[],
            )
            .unwrap();

        let expected_msgs = expected["messages_after"].as_array().unwrap();
        assert_eq!(rows.len(), expected_msgs.len(), "message count mismatch");

        for (row, exp) in rows.iter().zip(expected_msgs.iter()) {
            let id: i64 = row.get_named("id").unwrap();
            let subject: String = row.get_named("subject").unwrap_or_default();
            let body_md: String = row.get_named("body_md").unwrap_or_default();
            let ack_required: i64 = row.get_named("ack_required").unwrap_or(0);
            let attachments: String = row.get_named("attachments").unwrap_or_default();

            assert_eq!(id, exp["id"].as_i64().unwrap(), "id mismatch");
            assert_eq!(
                subject,
                exp["subject"].as_str().unwrap(),
                "subject mismatch for msg {id}"
            );
            assert_eq!(
                body_md,
                exp["body_md"].as_str().unwrap(),
                "body_md mismatch for msg {id}"
            );
            assert_eq!(
                ack_required,
                exp["ack_required"].as_i64().unwrap(),
                "ack_required mismatch for msg {id}"
            );
            let actual_attachments: serde_json::Value =
                serde_json::from_str(&attachments).expect("attachments JSON should be valid");
            let expected_attachments: serde_json::Value = serde_json::from_str(
                exp["attachments"]
                    .as_str()
                    .expect("fixture attachments should be a JSON string"),
            )
            .expect("fixture attachments JSON should be valid");
            assert_eq!(
                actual_attachments, expected_attachments,
                "attachments mismatch for msg {id}"
            );
        }
    }

    fn create_fixture_db(dir: &std::path::Path) -> std::path::PathBuf {
        let db_path = dir.join("test.sqlite3");
        let conn = Conn::open_file(db_path.display().to_string()).unwrap();
        conn.execute_raw(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at TEXT DEFAULT '')",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT DEFAULT '', model TEXT DEFAULT '', task_description TEXT DEFAULT '', inception_ts TEXT DEFAULT '', last_active_ts TEXT DEFAULT '', attachments_policy TEXT DEFAULT 'auto', contact_policy TEXT DEFAULT 'auto')",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, thread_id TEXT, subject TEXT DEFAULT '', body_md TEXT DEFAULT '', importance TEXT DEFAULT 'normal', ack_required INTEGER DEFAULT 0, created_ts TEXT DEFAULT '', recipients_json TEXT NOT NULL DEFAULT '{}', attachments TEXT DEFAULT '[]')",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, kind TEXT DEFAULT 'to', read_ts TEXT, ack_ts TEXT, PRIMARY KEY(message_id, agent_id))",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, agent_id INTEGER, path_pattern TEXT, exclusive INTEGER DEFAULT 1, reason TEXT DEFAULT '', created_ts TEXT DEFAULT '', expires_ts TEXT DEFAULT '', released_ts TEXT)",
        )
        .unwrap();
        conn.execute_raw(
            "CREATE TABLE agent_links (id INTEGER PRIMARY KEY, a_project_id INTEGER, a_agent_id INTEGER, b_project_id INTEGER, b_agent_id INTEGER, status TEXT DEFAULT 'pending', reason TEXT DEFAULT '', created_ts TEXT DEFAULT '', updated_ts TEXT DEFAULT '', expires_ts TEXT)",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO projects VALUES (1, 'test', '/test', '')")
            .unwrap();
        conn.execute_raw(
            "INSERT INTO agents VALUES (1, 1, 'TestAgent', '', '', '', '', '', 'auto', 'auto')",
        )
        .unwrap();
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, recipients_json, attachments) \
             VALUES (1, 1, 1, NULL, 'Hi', 'Hello world', 'normal', 0, '', '{\"to\":[\"TestAgent\"],\"cc\":[],\"bcc\":[]}', '[]')",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO message_recipients VALUES (1, 1, 'to', NULL, NULL)")
            .unwrap();
        db_path
    }

    #[cfg(unix)]
    #[test]
    fn scrub_snapshot_rejects_symlinked_snapshot() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let db = create_fixture_db(dir.path());
        let linked = dir.path().join("linked.sqlite3");
        symlink(&db, &linked).unwrap();

        let err = scrub_snapshot(&linked, ScrubPreset::Standard)
            .expect_err("symlinked snapshots must fail validation");
        assert!(matches!(err, ShareError::Validation { .. }));
        assert!(err.to_string().contains("real file"));
    }

    #[test]
    fn scrub_text_finds_stripe_keys() {
        let (result, count) = scrub_text("Use sk_live_abc123def456ghi7 for prod");
        assert_eq!(result, "Use [REDACTED] for prod");
        assert_eq!(count, 1);

        let (result2, count2) = scrub_text("Test pk_test_0123456789abcdef");
        assert_eq!(result2, "Test [REDACTED]");
        assert_eq!(count2, 1);
    }

    #[test]
    fn scrub_text_finds_azure_keys() {
        let (result, count) =
            scrub_text("AccountKey=abc123def456ghi789jkl012mno345pqr678stu901vwx234y+z=");
        assert_eq!(result, "[REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_finds_google_api_keys() {
        let (result, count) = scrub_text("key=AIzaSyA1234567890abcdefghijklmnopqrstuv");
        assert_eq!(result, "key=[REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_finds_npm_tokens() {
        let (result, count) =
            scrub_text("//registry.npmjs.org/:_authToken=npm_abcdefghijklmnopqrstuvwxyz0123456789");
        assert_eq!(result, "//registry.npmjs.org/:_authToken=[REDACTED]");
        assert_eq!(count, 1);
    }

    #[test]
    fn scrub_text_anthropic_before_generic_sk() {
        // sk-ant- should be caught by the Anthropic-specific pattern
        let input = "sk-ant-api03-ABCdefGHIjklMNOpqrSTUvwxyz0123456789";
        let (result, _count) = scrub_text(input);
        assert_eq!(result, "[REDACTED]");
    }
}
