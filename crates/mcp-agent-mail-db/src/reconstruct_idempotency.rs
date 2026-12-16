//! Preserve committed mutation retry receipts when a readable database is salvaged.
//!
//! Canonical archives do not contain idempotency claims. Losing a live claim
//! can make a timeout retry send twice or renew/reacquire a historical lease.
//! This lane runs inside reconstruction's existing merge transaction, after
//! project, agent, message, recipient and reservation identities have settled.

use crate::error::{DbError, DbResult};
use crate::idempotency::{MailboxAcknowledgementDelivery, MailboxAcknowledgementReceipt};
use crate::models::{FileReservationRow, MessageRow};
use crate::pool::SyncQuery;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use sqlmodel_core::{Row, Value};
use std::collections::{HashMap, HashSet};

const ERROR_PREFIX: &str = "send idempotency recovery refused: ";
const METADATA_BATCH_ROWS: usize = 128;
const MAILBOX_SEND_TOOL: &str = "mailbox/send_message";
const MAILBOX_REPLY_TOOL: &str = "mailbox/reply_message";
const MAILBOX_RESERVATION_TOOL: &str = "mailbox/file_reservation_paths";
const MAILBOX_ACKNOWLEDGEMENT_TOOL: &str = "mailbox/acknowledge_message";
// Public keys allow 255 Unicode characters (up to 1020 UTF-8 bytes). The DB
// accepts opaque fingerprints, so leave room beyond the usual 64 hex bytes.
const MAX_CLAIM_METADATA_BYTES: i64 = 4096;

pub struct SendClaimRecovery {
    has_live_claims: bool,
    cutoff: i64,
    source_has_topic: bool,
}

impl SendClaimRecovery {
    pub(crate) fn protect_merge<T>(&self, result: DbResult<T>) -> DbResult<T> {
        if self.has_live_claims {
            result.map_err(protect_error)
        } else {
            result
        }
    }
}

pub fn protect_error(error: DbError) -> DbError {
    if is_refusal(&error) {
        error
    } else {
        refusal("merge must retain committed mutation receipts", error)
    }
}

pub fn is_refusal(error: &DbError) -> bool {
    matches!(error, DbError::Internal(message) if message.starts_with(ERROR_PREFIX))
}

fn refusal(context: &str, detail: impl std::fmt::Display) -> DbError {
    DbError::Internal(format!(
        "{ERROR_PREFIX}{context}: {detail}; retry protection could not be preserved"
    ))
}

fn query(conn: &impl SyncQuery, sql: &str, params: &[Value]) -> DbResult<Vec<Row>> {
    conn.query_sync(sql, params)
        .map_err(|error| refusal("read required state", error))
}

fn one<'a>(rows: &'a [Row], context: &str) -> DbResult<&'a Row> {
    if rows.len() == 1 {
        Ok(&rows[0])
    } else {
        Err(refusal(context, "expected exactly one matching identity"))
    }
}

macro_rules! field {
    ($row:expr, $name:literal, $ty:ty) => {
        $row.get_named::<$ty>($name)
            .map_err(|error| refusal(concat!("decode ", $name), error))?
    };
}

fn real_table_exists(source: &impl SyncQuery, name: &str) -> DbResult<bool> {
    let rows = query(
        source,
        "SELECT type FROM sqlite_master WHERE name = ? COLLATE NOCASE",
        &[Value::Text(name.to_string())],
    )?;
    if rows.is_empty() {
        return Ok(false);
    }
    if field!(one(&rows, "recovery schema")?, "type", String) != "table" {
        return Err(refusal("recovery schema", "expected a real table"));
    }
    Ok(true)
}

fn migration_applied(source: &impl SyncQuery, id: &str) -> DbResult<bool> {
    if !real_table_exists(source, crate::schema::MIGRATIONS_TABLE_NAME)? {
        return Ok(false);
    }
    let rows = query(
        source,
        "SELECT 1 AS applied FROM mcp_agent_mail_migrations WHERE id = ? LIMIT 1",
        &[Value::Text(id.to_string())],
    )?;
    Ok(!rows.is_empty())
}

/// Establish retry authority before *any* merge work can fall back to an
/// archive-only candidate. The source has already passed integrity admission;
/// losing a table or failing this probe is not evidence of a legacy database.
pub fn inspect_source_at(source: &impl SyncQuery, cutoff: i64) -> DbResult<SendClaimRecovery> {
    let mut recovery = SendClaimRecovery {
        has_live_claims: false,
        cutoff,
        source_has_topic: false,
    };
    if !real_table_exists(source, "idempotency_keys")? {
        if migration_applied(source, "v1_create_table_idempotency_keys")? {
            return Err(refusal(
                "idempotency schema",
                "migration ledger requires the missing idempotency_keys table",
            ));
        }
        return Ok(recovery);
    }

    // SQLite comparisons of text and integer timestamps do not establish
    // retention. Inspect storage types before selecting live claims.
    if !query(
        source,
        "SELECT 1 AS invalid FROM idempotency_keys \
         WHERE tool IN ('send_message', 'reply_message', 'file_reservation_paths', \
                        'mailbox/send_message', 'mailbox/reply_message', \
                        'mailbox/file_reservation_paths', \
                        'mailbox/acknowledge_message') \
           AND typeof(expires_ts) <> 'integer' LIMIT 1",
        &[],
    )?
    .is_empty()
    {
        return Err(refusal("retention", "expiry is not an integer timestamp"));
    }
    recovery.has_live_claims = !query(
        source,
        "SELECT 1 AS live FROM idempotency_keys \
         WHERE tool IN ('send_message', 'reply_message', 'file_reservation_paths', \
                        'mailbox/send_message', 'mailbox/reply_message', \
                        'mailbox/file_reservation_paths', \
                        'mailbox/acknowledge_message') \
           AND expires_ts >= ? LIMIT 1",
        &[Value::BigInt(cutoff)],
    )?
    .is_empty();
    if !recovery.has_live_claims {
        return Ok(recovery);
    }

    // Reservation-only receipts do not require message schema authority.
    // Their lease identities are checked when the bounded result is read.
    if query(
        source,
        "SELECT 1 AS live FROM idempotency_keys \
         WHERE tool IN ('send_message', 'reply_message', \
                        'mailbox/send_message', 'mailbox/reply_message', \
                        'mailbox/acknowledge_message') \
           AND expires_ts >= ? LIMIT 1",
        &[Value::BigInt(cutoff)],
    )?
    .is_empty()
    {
        return Ok(recovery);
    }

    if !real_table_exists(source, "messages")? {
        return Err(refusal(
            "message schema",
            "live message receipts require the missing messages table",
        ));
    }
    let columns = query(source, "PRAGMA table_info(messages)", &[])?;
    for column in &columns {
        if field!(column, "name", String).eq_ignore_ascii_case("topic") {
            recovery.source_has_topic = true;
        }
    }
    if !recovery.source_has_topic && migration_applied(source, "v27_add_topic_to_messages")? {
        return Err(refusal(
            "message schema",
            "migration ledger requires the missing messages.topic column",
        ));
    }
    Ok(recovery)
}

fn mapped_id(map: &HashMap<i64, i64>, source_id: i64, context: &str) -> DbResult<i64> {
    map.get(&source_id)
        .copied()
        .filter(|id| source_id > 0 && *id > 0)
        .ok_or_else(|| {
            refusal(
                context,
                "recorded identity was not carried into the candidate",
            )
        })
}

fn verify_project(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    source_id: i64,
    target_id: i64,
) -> DbResult<()> {
    let sql = "SELECT slug, human_key FROM projects WHERE id = ?";
    let before = query(source, sql, &[Value::BigInt(source_id)])?;
    let after = query(target, sql, &[Value::BigInt(target_id)])?;
    let before = one(&before, "source project")?;
    let after = one(&after, "target project")?;
    let source_slug = field!(before, "slug", String);
    let target_slug = field!(after, "slug", String);
    let source_key = field!(before, "human_key", String);
    let target_key = field!(after, "human_key", String);
    // These are the same exact identities the salvage merger admits. A
    // basename, generated numeric id, or fuzzy path match is insufficient.
    if (!source_slug.trim().is_empty() && source_slug.trim() == target_slug.trim())
        || (!source_key.trim().is_empty() && source_key.trim() == target_key.trim())
    {
        Ok(())
    } else {
        Err(refusal(
            "project mapping",
            "stable project identity differs",
        ))
    }
}

fn verify_sender(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    source_sender: i64,
    target_sender: i64,
    source_scope: i64,
    target_scope: i64,
) -> DbResult<()> {
    let sql = "SELECT project_id, name FROM agents WHERE id = ?";
    let before = query(source, sql, &[Value::BigInt(source_sender)])?;
    let after = query(target, sql, &[Value::BigInt(target_sender)])?;
    let before = one(&before, "source sender")?;
    let after = one(&after, "target sender")?;
    let source_name = field!(before, "name", String);
    let target_name = field!(after, "name", String);
    if field!(before, "project_id", i64) != source_scope
        || field!(after, "project_id", i64) != target_scope
        || source_name.trim().is_empty()
        || !source_name.eq_ignore_ascii_case(&target_name)
    {
        return Err(refusal(
            "sender mapping",
            "sender identity does not belong to the claim's project",
        ));
    }
    Ok(())
}

/// Actor-scoped keys contain a database identity, unlike opaque tool keys.
/// Translate that identity only after proving the same project/name mapping
/// and actor incarnation, including when an empty grant contains no holder.
/// The client suffix stays opaque, including slashes, Unicode and an empty key.
fn mapped_mailbox_claim_key(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    key: &str,
    source_scope: i64,
    target_scope: i64,
    agent_ids: &HashMap<i64, i64>,
) -> DbResult<(i64, String)> {
    let (actor, suffix) = key
        .strip_prefix("mailbox/v1/")
        .and_then(|key| key.split_once('/'))
        .ok_or_else(|| refusal("mailbox actor key", "missing versioned actor prefix"))?;
    let source_actor = actor
        .parse::<i64>()
        .map_err(|_| refusal("mailbox actor key", "actor is not a positive integer"))?;
    if source_actor <= 0 || actor != source_actor.to_string() {
        return Err(refusal(
            "mailbox actor key",
            "actor prefix is not a canonical positive identity",
        ));
    }
    let target_actor = mapped_id(agent_ids, source_actor, "mailbox actor")?;
    verify_sender(
        source,
        target,
        source_actor,
        target_actor,
        source_scope,
        target_scope,
    )?;
    let sql =
        "SELECT inception_ts, typeof(inception_ts) AS inception_type FROM agents WHERE id = ?";
    let before = query(source, sql, &[Value::BigInt(source_actor)])?;
    let after = query(target, sql, &[Value::BigInt(target_actor)])?;
    let before = one(&before, "source mailbox actor")?;
    let after = one(&after, "target mailbox actor")?;
    if field!(before, "inception_type", String) != "integer"
        || field!(after, "inception_type", String) != "integer"
        || field!(before, "inception_ts", i64) != field!(after, "inception_ts", i64)
    {
        return Err(refusal(
            "mailbox claim actor",
            "authenticated actor incarnation differs",
        ));
    }
    let target_key = format!("mailbox/v1/{target_actor}/{suffix}");
    if i64::try_from(target_key.len()).unwrap_or(i64::MAX) > MAX_CLAIM_METADATA_BYTES {
        return Err(refusal(
            "mailbox actor key",
            "mapped key exceeds the recovery metadata bound",
        ));
    }
    Ok((source_actor, target_key))
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Recipients {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
}

fn recipients(raw: &str) -> DbResult<Recipients> {
    if !raw.trim_start().starts_with('{') {
        return Err(refusal("recipient result", "expected a recipient object"));
    }
    let mut result: Recipients =
        serde_json::from_str(raw).map_err(|error| refusal("recipient result", error))?;
    if result.to.is_empty() && result.cc.is_empty() && result.bcc.is_empty() {
        return Err(refusal("recipient result", "no recorded delivery"));
    }
    for names in [&mut result.to, &mut result.cc, &mut result.bcc] {
        for name in names.iter_mut() {
            if name.trim().is_empty() {
                return Err(refusal("recipient result", "empty recipient identity"));
            }
            // Agent identity is ASCII case-insensitive. Preserve the original
            // spelling in the receipt; normalize only this comparison.
            name.make_ascii_lowercase();
        }
        names.sort_unstable();
    }
    Ok(result)
}

fn attachments(raw: &str) -> DbResult<JsonValue> {
    let result: JsonValue =
        serde_json::from_str(raw).map_err(|error| refusal("attachment result", error))?;
    if !result.is_array() {
        return Err(refusal("attachment result", "expected an attachment array"));
    }
    Ok(result)
}

fn delivery_rows(conn: &impl SyncQuery, message_id: i64) -> DbResult<Vec<Row>> {
    let limit = crate::queries::MESSAGE_ARCHIVE_MAX_RECIPIENTS;
    let rows = query(
        conn,
        &format!(
            "SELECT mr.agent_id, a.project_id, \
             CASE WHEN length(CAST(a.name AS BLOB)) <= {} THEN a.name END AS name, \
             CASE WHEN length(CAST(mr.kind AS BLOB)) <= 3 THEN mr.kind END AS kind \
             FROM message_recipients mr LEFT JOIN agents a ON a.id = mr.agent_id \
             WHERE mr.message_id = ? LIMIT {}",
            crate::queries::MESSAGE_ARCHIVE_MAX_RECIPIENT_NAME_BYTES,
            limit + 1
        ),
        &[Value::BigInt(message_id)],
    )?;
    if rows.len() > limit {
        return Err(refusal(
            "delivery mapping",
            "exceeds archive recipient limit",
        ));
    }
    Ok(rows)
}

fn shared_delivery(conn: &impl SyncQuery, message_id: i64) -> DbResult<Vec<Row>> {
    if !real_table_exists(conn, "project_mailbox_deliveries")? {
        return Ok(Vec::new());
    }
    query(
        conn,
        "SELECT project_id, \
         CASE WHEN length(CAST(kind AS BLOB)) <= 3 THEN kind END AS kind \
         FROM project_mailbox_deliveries WHERE message_id = ? LIMIT 2",
        &[Value::BigInt(message_id)],
    )
}

#[allow(clippy::too_many_lines)]
fn verify_deliveries(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    source_message: i64,
    target_message: i64,
    project_ids: &HashMap<i64, i64>,
    agent_ids: &HashMap<i64, i64>,
) -> DbResult<()> {
    let before = delivery_rows(source, source_message)?;
    let after = delivery_rows(target, target_message)?;
    if before.len() != after.len() {
        return Err(refusal("delivery mapping", "recipient count differs"));
    }
    let mut target_by_id = HashMap::new();
    for row in &after {
        target_by_id.insert(field!(row, "agent_id", i64), row);
    }
    let mut mapped = HashSet::new();
    for row in &before {
        let source_agent = field!(row, "agent_id", i64);
        let target_agent = mapped_id(agent_ids, source_agent, "recipient agent")?;
        if !mapped.insert(target_agent) {
            return Err(refusal("delivery mapping", "distinct recipients collapsed"));
        }
        let target_row = target_by_id
            .get(&target_agent)
            .ok_or_else(|| refusal("delivery mapping", "mapped recipient is missing"))?;
        let source_project = field!(row, "project_id", i64);
        let target_project = mapped_id(project_ids, source_project, "recipient project")?;
        let source_name = field!(row, "name", String);
        let target_name = field!(target_row, "name", String);
        let kind = field!(row, "kind", String);
        if field!(target_row, "project_id", i64) != target_project
            || source_name.trim().is_empty()
            || !source_name.eq_ignore_ascii_case(&target_name)
            || !matches!(kind.as_str(), "to" | "cc" | "bcc")
            || field!(target_row, "kind", String) != kind
        {
            return Err(refusal(
                "delivery mapping",
                "recipient identity or role differs",
            ));
        }
        verify_project(source, target, source_project, target_project)?;
    }

    // A project address is one shared delivery, not a recipient row per agent.
    // Keep it independent so project-mailbox-only sends remain recoverable.
    let source_shared = shared_delivery(source, source_message)?;
    let target_shared = shared_delivery(target, target_message)?;
    if source_shared.is_empty() && target_shared.is_empty() {
        if before.is_empty() {
            return Err(refusal("delivery mapping", "no durable delivery exists"));
        }
        return Ok(());
    }
    let source_shared = one(&source_shared, "source shared delivery")?;
    let target_shared = one(&target_shared, "target shared delivery")?;
    let source_project = field!(source_shared, "project_id", i64);
    let target_project = mapped_id(project_ids, source_project, "shared delivery project")?;
    let kind = field!(source_shared, "kind", String);
    if field!(target_shared, "project_id", i64) != target_project
        || !matches!(kind.as_str(), "to" | "cc")
        || field!(target_shared, "kind", String) != kind
    {
        return Err(refusal(
            "delivery mapping",
            "shared project or role differs",
        ));
    }
    verify_project(source, target, source_project, target_project)
}

fn verify_message(
    conn: &impl SyncQuery,
    expected: &MessageRow,
    reconstructed: bool,
    has_topic: bool,
) -> DbResult<()> {
    let id = expected
        .id
        .filter(|id| *id > 0)
        .ok_or_else(|| refusal("message result", "missing positive message id"))?;
    // Full payloads are read one at a time and share the archive reader's cap.
    // A damaged target row must not defeat that bound during identity checks.
    let topic = if has_topic { "topic" } else { "NULL" };
    let rows = query(
        conn,
        &format!(
            "SELECT project_id, sender_id, {topic} AS topic, subject, body_md, importance, \
         ack_required, created_ts, recipients_json, attachments FROM messages \
         WHERE id = ? AND \
         length(CAST(subject AS BLOB)) + length(CAST(body_md AS BLOB)) + \
         COALESCE(length(CAST({topic} AS BLOB)), 0) + length(CAST(importance AS BLOB)) + \
         length(CAST(attachments AS BLOB)) + length(CAST(recipients_json AS BLOB)) <= ?"
        ),
        &[
            Value::BigInt(id),
            Value::BigInt(
                i64::try_from(crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES).unwrap_or(i64::MAX),
            ),
        ],
    )?;
    let row = one(
        &rows,
        "message missing, ambiguous, or beyond archive size limit",
    )?;
    let body = field!(row, "body_md", String);
    // render_message_bundle_content appends the body without a trailing
    // newline; extract_body_after_frontmatter removes only leading CR/LF.
    // Allow precisely that existing archive projection in the target. The
    // accepted result must match the source body byte-for-byte.
    let body_matches = body == expected.body_md
        || (reconstructed && body == expected.body_md.trim_start_matches(['\n', '\r']));
    if field!(row, "project_id", i64) != expected.project_id
        || field!(row, "sender_id", i64) != expected.sender_id
        || field!(row, "created_ts", i64) != expected.created_ts
        || field!(row, "subject", String) != expected.subject
        || field!(row, "topic", Option<String>) != expected.topic
        || field!(row, "importance", String) != expected.importance
        || field!(row, "ack_required", i64) != expected.ack_required
        || !body_matches
        || recipients(&field!(row, "recipients_json", String))?
            != recipients(&expected.recipients_json)?
        || attachments(&field!(row, "attachments", String))? != attachments(&expected.attachments)?
    {
        return Err(refusal(
            "message identity",
            "recorded immutable content or delivery differs",
        ));
    }
    // thread_id is mutable: a TUI reassignment must not invalidate a frozen
    // send receipt or replace its original response with the current thread.
    Ok(())
}

fn reply_parent(conn: &impl SyncQuery, message_id: i64) -> DbResult<i64> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Lineage {
        reply_to: i64,
    }

    // The opaque reply fingerprint includes the caller's numeric parent. It
    // cannot be recovered from a thread id or guessed from message ordering.
    // An absent, oversized or ambiguous lineage is not an unkeyed reply.
    let rows = query(
        conn,
        "SELECT archive_metadata_json FROM messages WHERE id = ? \
         AND length(CAST(archive_metadata_json AS BLOB)) <= 128 \
         AND thread_id IS NOT NULL AND thread_id != ''",
        &[Value::BigInt(message_id)],
    )?;
    let raw = field!(
        one(&rows, "reply parent metadata missing or invalid")?,
        "archive_metadata_json",
        String
    );
    if !raw.trim_start().starts_with('{') {
        return Err(refusal("reply parent", "expected a lineage object"));
    }
    let lineage: Lineage =
        serde_json::from_str(&raw).map_err(|error| refusal("reply parent", error))?;
    if lineage.reply_to <= 0 || lineage.reply_to == message_id {
        return Err(refusal("reply parent", "invalid immediate parent identity"));
    }
    Ok(lineage.reply_to)
}

fn stored_message(
    source: &impl SyncQuery,
    message_id: i64,
    has_topic: bool,
) -> DbResult<MessageRow> {
    let topic = if has_topic { "topic" } else { "NULL" };
    let rows = query(
        source,
        &format!(
            "SELECT project_id, sender_id, {topic} AS topic, subject, body_md, importance, \
             ack_required, created_ts, recipients_json, attachments FROM messages \
             WHERE id = ? AND \
             length(CAST(subject AS BLOB)) + length(CAST(body_md AS BLOB)) + \
             COALESCE(length(CAST({topic} AS BLOB)), 0) + length(CAST(importance AS BLOB)) + \
             length(CAST(attachments AS BLOB)) + length(CAST(recipients_json AS BLOB)) <= ?"
        ),
        &[
            Value::BigInt(message_id),
            Value::BigInt(
                i64::try_from(crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES).unwrap_or(i64::MAX),
            ),
        ],
    )?;
    let row = one(&rows, "message missing or beyond archive size limit")?;
    Ok(MessageRow {
        id: Some(message_id),
        project_id: field!(row, "project_id", i64),
        sender_id: field!(row, "sender_id", i64),
        // Thread assignment is mutable and is not the message's identity.
        thread_id: None,
        topic: field!(row, "topic", Option<String>),
        subject: field!(row, "subject", String),
        body_md: field!(row, "body_md", String),
        importance: field!(row, "importance", String),
        ack_required: field!(row, "ack_required", i64),
        created_ts: field!(row, "created_ts", i64),
        recipients_json: field!(row, "recipients_json", String),
        attachments: field!(row, "attachments", String),
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_reply_parent(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    source_message: i64,
    target_message: i64,
    project_ids: &HashMap<i64, i64>,
    agent_ids: &HashMap<i64, i64>,
    message_ids: &HashMap<i64, i64>,
    has_topic: bool,
) -> DbResult<()> {
    let parent_id = reply_parent(source, source_message)?;
    if mapped_id(message_ids, parent_id, "reply parent")? != parent_id {
        return Err(refusal(
            "reply parent mapping",
            "numeric request identity changed; the original fingerprint cannot be retargeted",
        ));
    }
    if reply_parent(target, target_message)? != parent_id {
        return Err(refusal(
            "reply parent mapping",
            "candidate lineage differs from the committed reply",
        ));
    }

    // The numeric id alone is not authority: reconstruction can retain a row
    // at that number while the old content belongs elsewhere. Prove the same
    // bounded immutable parent and its stable project/sender/deliveries too.
    let mut parent = stored_message(source, parent_id, has_topic)?;
    let target_project = mapped_id(project_ids, parent.project_id, "reply parent project")?;
    verify_project(source, target, parent.project_id, target_project)?;
    let sender_rows = query(
        source,
        "SELECT project_id FROM agents WHERE id = ?",
        &[Value::BigInt(parent.sender_id)],
    )?;
    let source_sender_scope = field!(one(&sender_rows, "reply parent sender")?, "project_id", i64);
    let target_sender_scope = mapped_id(
        project_ids,
        source_sender_scope,
        "reply parent sender project",
    )?;
    let target_sender = mapped_id(agent_ids, parent.sender_id, "reply parent sender")?;
    verify_project(source, target, source_sender_scope, target_sender_scope)?;
    verify_sender(
        source,
        target,
        parent.sender_id,
        target_sender,
        source_sender_scope,
        target_sender_scope,
    )?;
    verify_deliveries(source, target, parent_id, parent_id, project_ids, agent_ids)?;
    parent.project_id = target_project;
    parent.sender_id = target_sender;
    verify_message(target, &parent, true, true)
}

fn verify_acknowledgement_state(
    conn: &impl SyncQuery,
    receipt: &MailboxAcknowledgementReceipt,
    project_id: i64,
) -> DbResult<()> {
    let identities = query(
        conn,
        "SELECT a.project_id AS actor_project, \
         CASE WHEN typeof(a.inception_ts) = 'integer' THEN a.inception_ts END AS inception_ts, \
         typeof(a.inception_ts) AS inception_type, m.project_id AS message_project, m.sender_id, \
         CASE WHEN typeof(m.created_ts) = 'integer' THEN m.created_ts END AS created_ts, \
         typeof(m.created_ts) AS created_type \
         FROM agents a JOIN messages m ON m.id = ? WHERE a.id = ?",
        &[
            Value::BigInt(receipt.message_id),
            Value::BigInt(receipt.agent_id),
        ],
    )?;
    let identity = one(&identities, "acknowledgement identity")?;
    if field!(identity, "actor_project", i64) != project_id
        || field!(identity, "message_project", i64) != project_id
        || field!(identity, "inception_type", String) != "integer"
        || field!(identity, "created_type", String) != "integer"
        || field!(identity, "inception_ts", i64) != receipt.agent_inception_ts
        || field!(identity, "created_ts", i64) != receipt.message_created_ts
    {
        return Err(refusal(
            "acknowledgement identity",
            "recorded actor incarnation, message identity or project differs",
        ));
    }

    let direct = query(
        conn,
        "SELECT CASE WHEN length(CAST(kind AS BLOB)) <= 3 THEN kind END AS kind, \
         CASE WHEN typeof(read_ts) = 'integer' THEN read_ts END AS read_ts, \
         CASE WHEN typeof(ack_ts) = 'integer' THEN ack_ts END AS ack_ts, \
         typeof(read_ts) AS read_type, \
         typeof(ack_ts) AS ack_type FROM message_recipients \
         WHERE message_id = ? AND agent_id = ? LIMIT 2",
        &[
            Value::BigInt(receipt.message_id),
            Value::BigInt(receipt.agent_id),
        ],
    )?;
    let shared;
    let delivery = match receipt.delivery {
        MailboxAcknowledgementDelivery::Direct => one(&direct, "direct acknowledgement")?,
        MailboxAcknowledgementDelivery::Project => {
            if receipt.agent_inception_ts > receipt.message_created_ts
                || field!(identity, "sender_id", i64) == receipt.agent_id
            {
                return Err(refusal(
                    "shared acknowledgement",
                    "the actor was not an eligible original shared recipient",
                ));
            }
            // A direct delivery takes precedence at ACK time. Do not migrate
            // a shared receipt onto a direct recipient, even if timestamps agree.
            if !direct.is_empty() {
                return Err(refusal(
                    "shared acknowledgement",
                    "a direct delivery now takes precedence",
                ));
            }
            shared = query(
                conn,
                "SELECT CASE WHEN length(CAST(d.kind AS BLOB)) <= 3 THEN d.kind END AS kind, \
                 CASE WHEN typeof(r.read_ts) = 'integer' THEN r.read_ts END AS read_ts, \
                 CASE WHEN typeof(r.ack_ts) = 'integer' THEN r.ack_ts END AS ack_ts, \
                 typeof(r.read_ts) AS read_type, typeof(r.ack_ts) AS ack_type \
                 FROM project_mailbox_deliveries d \
                 JOIN project_mailbox_receipts r ON r.message_id = d.message_id \
                 WHERE d.message_id = ? AND d.project_id = ? AND r.agent_id = ? LIMIT 2",
                &[
                    Value::BigInt(receipt.message_id),
                    Value::BigInt(project_id),
                    Value::BigInt(receipt.agent_id),
                ],
            )?;
            one(&shared, "shared acknowledgement")?
        }
    };
    if field!(delivery, "kind", String) != receipt.delivery_kind
        || field!(delivery, "read_type", String) != "integer"
        || field!(delivery, "ack_type", String) != "integer"
        || field!(delivery, "read_ts", i64) != receipt.read_ts
        || field!(delivery, "ack_ts", i64) != receipt.ack_ts
    {
        return Err(refusal(
            "acknowledgement delivery",
            "recorded delivery role or receipt timestamps differ",
        ));
    }
    Ok(())
}

fn acknowledgement_message_metadata(
    conn: &impl SyncQuery,
    message_id: i64,
) -> DbResult<Option<JsonValue>> {
    let rows = query(
        conn,
        "SELECT archive_metadata_json FROM messages WHERE id = ? \
         AND (archive_metadata_json IS NULL OR length(CAST(archive_metadata_json AS BLOB)) <= ?)",
        &[
            Value::BigInt(message_id),
            Value::BigInt(
                i64::try_from(crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES).unwrap_or(i64::MAX),
            ),
        ],
    )?;
    let raw = field!(
        one(
            &rows,
            "acknowledged metadata missing or beyond archive size limit"
        )?,
        "archive_metadata_json",
        Option<String>
    );
    raw.map(|raw| {
        serde_json::from_str(&raw).map_err(|error| refusal("acknowledged message metadata", error))
    })
    .transpose()
}

#[allow(clippy::too_many_arguments)]
fn mapped_acknowledgement_result(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    raw: &str,
    source_scope: i64,
    target_scope: i64,
    source_actor: i64,
    project_ids: &HashMap<i64, i64>,
    agent_ids: &HashMap<i64, i64>,
    message_ids: &HashMap<i64, i64>,
    source_has_topic: bool,
) -> DbResult<JsonValue> {
    if !raw.trim_start().starts_with('{') {
        return Err(refusal(
            "acknowledgement result",
            "legacy timestamps do not identify the acknowledged message",
        ));
    }
    let mut receipt: MailboxAcknowledgementReceipt =
        serde_json::from_str(raw).map_err(|error| refusal("acknowledgement result", error))?;
    receipt
        .validate()
        .map_err(|error| refusal("acknowledgement result", error))?;
    if receipt.agent_id != source_actor {
        return Err(refusal(
            "acknowledgement actor",
            "recorded recipient differs from the actor-scoped key",
        ));
    }
    let message_id = receipt.message_id;
    if mapped_id(message_ids, message_id, "acknowledged message")? != message_id {
        return Err(refusal(
            "acknowledged message mapping",
            "numeric request identity changed; the original fingerprint cannot be retargeted",
        ));
    }
    verify_acknowledgement_state(source, &receipt, source_scope)?;

    // Timestamps and numeric IDs alone cannot prove that a surviving row is
    // the acknowledged message. Compare its bounded immutable content, stable
    // sender identity and all deliveries against the reconstructed candidate.
    let mut message = stored_message(source, message_id, source_has_topic)?;
    let target_project = mapped_id(project_ids, message.project_id, "acknowledged project")?;
    verify_project(source, target, message.project_id, target_project)?;
    let sender_rows = query(
        source,
        "SELECT project_id FROM agents WHERE id = ?",
        &[Value::BigInt(message.sender_id)],
    )?;
    let sender_scope = field!(one(&sender_rows, "acknowledged sender")?, "project_id", i64);
    let target_sender_scope = mapped_id(project_ids, sender_scope, "acknowledged sender project")?;
    let target_sender = mapped_id(agent_ids, message.sender_id, "acknowledged sender")?;
    verify_project(source, target, sender_scope, target_sender_scope)?;
    verify_sender(
        source,
        target,
        message.sender_id,
        target_sender,
        sender_scope,
        target_sender_scope,
    )?;
    verify_deliveries(
        source,
        target,
        message_id,
        message_id,
        project_ids,
        agent_ids,
    )?;
    message.project_id = target_project;
    message.sender_id = target_sender;
    verify_message(target, &message, true, true)?;
    if acknowledgement_message_metadata(source, message_id)?
        != acknowledgement_message_metadata(target, message_id)?
    {
        return Err(refusal(
            "acknowledged message metadata",
            "immutable archive metadata differs",
        ));
    }

    // The actor key and result translate together. Neither the message ID,
    // accepted timestamps, nor the caller's opaque fingerprint may change.
    receipt.agent_id = mapped_id(agent_ids, source_actor, "acknowledgement actor")?;
    verify_acknowledgement_state(target, &receipt, target_scope)?;
    serde_json::to_value(receipt).map_err(|error| refusal("encode acknowledgement result", error))
}

fn reservation_schema(conn: &impl SyncQuery) -> DbResult<(bool, bool)> {
    if !real_table_exists(conn, "file_reservations")? {
        return Err(refusal(
            "reservation schema",
            "recorded leases require their table",
        ));
    }
    let mut has_revision = false;
    for column in query(conn, "PRAGMA table_info(file_reservations)", &[])? {
        if field!(column, "name", String).eq_ignore_ascii_case("revision") {
            has_revision = true;
        }
    }
    if !has_revision && migration_applied(conn, "v37_file_reservations_revision")? {
        return Err(refusal(
            "reservation schema",
            "migration ledger requires the missing revision column",
        ));
    }
    let has_release_ledger = real_table_exists(conn, "file_reservation_releases")?;
    if !has_release_ledger && migration_applied(conn, "v14_create_file_reservation_releases")? {
        return Err(refusal(
            "reservation schema",
            "migration ledger requires the missing release ledger",
        ));
    }
    Ok((has_revision, has_release_ledger))
}

fn verify_reservation(
    conn: &impl SyncQuery,
    expected: &FileReservationRow,
    schema: (bool, bool),
) -> DbResult<bool> {
    let id = expected
        .id
        .filter(|id| *id > 0)
        .ok_or_else(|| refusal("reservation result", "missing positive reservation id"))?;
    if expected.path_pattern.trim().is_empty()
        || !matches!(expected.exclusive, 0 | 1)
        || expected.revision < 0
    {
        return Err(refusal("reservation result", "invalid recorded lease"));
    }
    let revision = if schema.0 { "revision" } else { "0" };
    let active = if schema.1 {
        crate::queries::ACTIVE_RESERVATION_PREDICATE
    } else {
        crate::queries::ACTIVE_RESERVATION_LEGACY_PREDICATE
    };
    let rows = query(
        conn,
        &format!(
            "SELECT project_id, agent_id, path_pattern, created_ts, exclusive, reason, expires_ts, \
             {revision} AS revision, CASE WHEN ({active}) THEN 0 ELSE 1 END AS terminal \
             FROM file_reservations \
             WHERE id = ? AND length(CAST(path_pattern AS BLOB)) + length(CAST(reason AS BLOB)) <= ?"
        ),
        &[
            Value::BigInt(id),
            Value::BigInt(
                i64::try_from(crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES).unwrap_or(i64::MAX),
            ),
        ],
    )?;
    let row = one(&rows, "reservation missing or beyond archive size limit")?;
    if field!(row, "project_id", i64) != expected.project_id
        || field!(row, "agent_id", i64) != expected.agent_id
        || field!(row, "path_pattern", String) != expected.path_pattern
        || field!(row, "created_ts", i64) != expected.created_ts
    {
        return Err(refusal(
            "reservation identity",
            "recorded immutable lease identity differs",
        ));
    }
    let current_revision = field!(row, "revision", i64);
    if current_revision < expected.revision
        || (expected.revision > 0
            && current_revision == expected.revision
            && (field!(row, "exclusive", i64) != expected.exclusive
                || field!(row, "reason", String) != expected.reason
                || field!(row, "expires_ts", i64) != expected.expires_ts))
    {
        return Err(refusal(
            "reservation revision",
            "recorded grant contradicts the current lease revision",
        ));
    }
    // Renewals, mode/reason changes and terminal releases may postdate the
    // original grant. The receipt keeps its historical result; it must never
    // copy that state back over the reconstructed lease or its release ledger.
    Ok(field!(row, "terminal", i64) != 0)
}

#[allow(clippy::too_many_arguments)]
fn mapped_reservation_result(
    source: &impl SyncQuery,
    target: &impl SyncQuery,
    raw: &str,
    source_scope: i64,
    target_scope: i64,
    expected_source_owner: Option<i64>,
    agent_ids: &HashMap<i64, i64>,
    reservation_ids: &HashMap<i64, i64>,
    coalesced_reservation_targets: &HashSet<i64>,
) -> DbResult<JsonValue> {
    // Deserialize typed rows first: duplicate known identity fields must not
    // be silently collapsed by serde_json::Value before validation.
    let receipts: Vec<FileReservationRow> =
        serde_json::from_str(raw).map_err(|error| refusal("reservation result", error))?;
    let mut result: JsonValue =
        serde_json::from_str(raw).map_err(|error| refusal("reservation result", error))?;
    let objects = result
        .as_array_mut()
        .ok_or_else(|| refusal("reservation result", "expected a JSON array"))?;
    if receipts.is_empty() {
        // [] is a committed empty grant, not an absent claim. Retaining it needs
        // only the verified project scope for ordinary tools. Actor-scoped
        // claims also verify the key's holder before entering this helper.
        // Neither may acquire leases on retry after old conflicts disappear.
        return Ok(result);
    }
    let source_schema = reservation_schema(source)?;
    let target_schema = reservation_schema(target)?;
    let source_owner =
        expected_source_owner.or_else(|| receipts.first().map(|receipt| receipt.agent_id));
    for (mut receipt, object) in receipts.into_iter().zip(objects) {
        if receipt.project_id != source_scope || Some(receipt.agent_id) != source_owner {
            return Err(refusal(
                "reservation scope",
                "grant contains a different project or holder",
            ));
        }
        let source_terminal = verify_reservation(source, &receipt, source_schema)?;
        let target_owner = mapped_id(agent_ids, receipt.agent_id, "reservation holder")?;
        let target_reservation =
            mapped_id(reservation_ids, receipt.id.unwrap_or(0), "reservation")?;
        if coalesced_reservation_targets.contains(&target_reservation) {
            return Err(refusal(
                "reservation mapping",
                "distinct or unproven lease identities coalesced",
            ));
        }
        verify_sender(
            source,
            target,
            receipt.agent_id,
            target_owner,
            source_scope,
            target_scope,
        )?;
        receipt.id = Some(target_reservation);
        receipt.project_id = target_scope;
        receipt.agent_id = target_owner;
        let target_terminal = verify_reservation(target, &receipt, target_schema)?;
        if source_terminal && !target_terminal {
            return Err(refusal(
                "reservation release authority",
                "a terminal source lease became active in the candidate",
            ));
        }

        let object = object
            .as_object_mut()
            .ok_or_else(|| refusal("reservation result", "expected a lease object"))?;
        object.insert("id".to_string(), JsonValue::from(target_reservation));
        object.insert("project_id".to_string(), JsonValue::from(target_scope));
        object.insert("agent_id".to_string(), JsonValue::from(target_owner));
    }
    Ok(result)
}

/// Restore unexpired message and reservation claims in the merge transaction.
///
/// Other tools have different recorded-result and request-identity contracts.
/// A reply additionally requires its exact numeric parent to retain the same
/// identity. Its opaque fingerprint is never rewritten during an id remap.
/// Authenticated mailbox claims also remap their actor-key prefix and bind the
/// recorded message sender, acknowledgement recipient or every grant holder
/// to that verified actor. Acknowledgements require versioned identity evidence
/// and an unchanged numeric message ID; timestamps alone are not authority.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn salvage_send_claims(
    source: &impl SyncQuery,
    target: &crate::CanonicalDbConn,
    project_ids: &HashMap<i64, i64>,
    agent_ids: &HashMap<i64, i64>,
    message_ids: &HashMap<i64, i64>,
    reservation_ids: &HashMap<i64, i64>,
    coalesced_reservation_targets: &HashSet<i64>,
    recovery: &SendClaimRecovery,
) -> DbResult<()> {
    if !recovery.has_live_claims {
        return Ok(());
    }

    let mut coalesced_reservation_targets = coalesced_reservation_targets.clone();
    let mut unique_reservation_targets = HashSet::new();
    for target_id in reservation_ids.values() {
        if !unique_reservation_targets.insert(*target_id) {
            coalesced_reservation_targets.insert(*target_id);
        }
    }

    let mut after: Option<(i64, String, String)> = None;
    loop {
        let mut params = Vec::new();
        let continuation = if let Some((project, tool, key)) = &after {
            params.extend([
                Value::BigInt(*project),
                Value::BigInt(*project),
                Value::Text(tool.clone()),
                Value::BigInt(*project),
                Value::Text(tool.clone()),
                Value::Text(key.clone()),
            ]);
            " AND (idempotency_keys.project_id > ? OR \
                   (idempotency_keys.project_id = ? AND idempotency_keys.tool > ?) OR \
                   (idempotency_keys.project_id = ? AND idempotency_keys.tool = ? \
                    AND idempotency_keys.idempotency_key > ?))"
        } else {
            ""
        };
        // inspect_source checked the storage type of every supported expiry before
        // this filter. Expired orphaned claims need no identity mapping.
        // Payloads contain entire messages; page only metadata and fetch one
        // bounded result separately. CASE bounds even corrupt key/fingerprint
        // strings before the driver can materialize them into a metadata page.
        params.insert(0, Value::BigInt(recovery.cutoff));
        let rows = query(
            source,
            &format!(
                "SELECT project_id, tool, \
                 CASE WHEN length(CAST(idempotency_key AS BLOB)) <= {MAX_CLAIM_METADATA_BYTES} \
                      THEN idempotency_key END AS idempotency_key, \
                 CASE WHEN length(CAST(payload_fingerprint AS BLOB)) <= {MAX_CLAIM_METADATA_BYTES} \
                      THEN payload_fingerprint END AS payload_fingerprint, \
                 length(CAST(idempotency_key AS BLOB)) AS key_bytes, \
                 length(CAST(payload_fingerprint AS BLOB)) AS fingerprint_bytes, \
                 created_ts, expires_ts, \
                 typeof(expires_ts) AS expires_type, typeof(created_ts) AS created_type, \
                 length(CAST(result_json AS BLOB)) AS result_bytes \
                 FROM idempotency_keys \
                 WHERE tool IN ('send_message', 'reply_message', 'file_reservation_paths', \
                                'mailbox/send_message', 'mailbox/reply_message', \
                                'mailbox/file_reservation_paths', \
                                'mailbox/acknowledge_message') \
                   AND expires_ts >= ?{continuation} \
                 ORDER BY idempotency_keys.project_id, idempotency_keys.tool, idempotency_keys.idempotency_key \
                 LIMIT {METADATA_BATCH_ROWS}"
            ),
            &params,
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let tool = field!(row, "tool", String);
            let mailbox_claim = matches!(
                tool.as_str(),
                MAILBOX_SEND_TOOL
                    | MAILBOX_REPLY_TOOL
                    | MAILBOX_RESERVATION_TOOL
                    | MAILBOX_ACKNOWLEDGEMENT_TOOL
            );
            // The proof-bearing DB entrypoints already accept empty opaque
            // fingerprints. Preserve those claims without relaxing ordinary
            // tool validation or the bounded metadata projection.
            let min_fingerprint_bytes = i64::from(!mailbox_claim);
            if !(1..=MAX_CLAIM_METADATA_BYTES).contains(&field!(row, "key_bytes", i64))
                || !(min_fingerprint_bytes..=MAX_CLAIM_METADATA_BYTES).contains(&field!(
                    row,
                    "fingerprint_bytes",
                    i64
                ))
            {
                return Err(refusal(
                    "claim metadata",
                    "empty or oversized key/fingerprint",
                ));
            }
            let source_scope = field!(row, "project_id", i64);
            if !matches!(
                tool.as_str(),
                "send_message"
                    | "reply_message"
                    | "file_reservation_paths"
                    | MAILBOX_SEND_TOOL
                    | MAILBOX_REPLY_TOOL
                    | MAILBOX_RESERVATION_TOOL
                    | MAILBOX_ACKNOWLEDGEMENT_TOOL
            ) {
                return Err(refusal("claim metadata", "unexpected mutation tool"));
            }
            let key = field!(row, "idempotency_key", String);
            after = Some((source_scope, tool.clone(), key.clone()));
            if field!(row, "expires_type", String) != "integer" {
                return Err(refusal("retention", "expiry is not an integer timestamp"));
            }
            let expires = field!(row, "expires_ts", i64);
            if expires < recovery.cutoff {
                return Err(refusal("retention", "source changed during salvage"));
            }
            let created = field!(row, "created_ts", i64);
            let fingerprint = field!(row, "payload_fingerprint", String);
            let result_bytes = field!(row, "result_bytes", i64);
            if field!(row, "created_type", String) != "integer"
                || created > expires
                || key.trim().is_empty()
                || (!mailbox_claim && fingerprint.is_empty())
            {
                return Err(refusal("claim metadata", "invalid live claim"));
            }
            let result_limit = if tool == MAILBOX_ACKNOWLEDGEMENT_TOOL {
                u64::try_from(MAX_CLAIM_METADATA_BYTES).unwrap_or(u64::MAX)
            } else {
                crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES
            };
            if result_bytes < 0 || u64::try_from(result_bytes).unwrap_or(u64::MAX) > result_limit {
                return Err(refusal("recorded result", "exceeds archive size limit"));
            }

            let original = query(
                source,
                "SELECT result_json FROM idempotency_keys \
                 WHERE project_id = ? AND tool = ? AND idempotency_key = ? \
                 AND length(CAST(result_json AS BLOB)) <= ?",
                &[
                    Value::BigInt(source_scope),
                    Value::Text(tool.clone()),
                    Value::Text(key.clone()),
                    Value::BigInt(i64::try_from(result_limit).unwrap_or(i64::MAX)),
                ],
            )?;
            let raw = field!(one(&original, "recorded result")?, "result_json", String);
            let target_scope = mapped_id(project_ids, source_scope, "claim project")?;
            verify_project(source, target, source_scope, target_scope)?;
            let (source_actor, target_key) = if mailbox_claim {
                let (actor, mapped_key) = mapped_mailbox_claim_key(
                    source,
                    target,
                    &key,
                    source_scope,
                    target_scope,
                    agent_ids,
                )?;
                (Some(actor), mapped_key)
            } else {
                (None, key.clone())
            };
            // `after` retains the original source key: translating its actor
            // prefix must not skip or repeat source rows on the next page.
            let result = if tool == MAILBOX_ACKNOWLEDGEMENT_TOOL {
                mapped_acknowledgement_result(
                    source,
                    target,
                    &raw,
                    source_scope,
                    target_scope,
                    source_actor
                        .ok_or_else(|| refusal("acknowledgement actor", "missing actor key"))?,
                    project_ids,
                    agent_ids,
                    message_ids,
                    recovery.source_has_topic,
                )?
            } else if matches!(
                tool.as_str(),
                "file_reservation_paths" | MAILBOX_RESERVATION_TOOL
            ) {
                mapped_reservation_result(
                    source,
                    target,
                    &raw,
                    source_scope,
                    target_scope,
                    source_actor,
                    agent_ids,
                    reservation_ids,
                    &coalesced_reservation_targets,
                )?
            } else {
                // Deserialize the typed row directly so duplicate known identity
                // fields are rejected before building the editable JSON object.
                let mut receipt: MessageRow = serde_json::from_str(&raw)
                    .map_err(|error| refusal("recorded result", error))?;
                if source_actor.is_some_and(|actor| actor != receipt.sender_id) {
                    return Err(refusal(
                        "mailbox message actor",
                        "recorded sender differs from the actor-scoped key",
                    ));
                }
                verify_message(source, &receipt, false, recovery.source_has_topic)?;

                let target_project =
                    mapped_id(project_ids, receipt.project_id, "delivery project")?;
                let target_sender = mapped_id(agent_ids, receipt.sender_id, "sender")?;
                let target_message = mapped_id(message_ids, receipt.id.unwrap_or(0), "message")?;
                verify_project(source, target, receipt.project_id, target_project)?;
                // Cross-project sends are scoped to the sender's project while
                // their MessageRow belongs to the recipient's delivery project.
                verify_sender(
                    source,
                    target,
                    receipt.sender_id,
                    target_sender,
                    source_scope,
                    target_scope,
                )?;
                verify_deliveries(
                    source,
                    target,
                    receipt.id.unwrap_or(0),
                    target_message,
                    project_ids,
                    agent_ids,
                )?;
                if matches!(tool.as_str(), "reply_message" | MAILBOX_REPLY_TOOL) {
                    verify_reply_parent(
                        source,
                        target,
                        receipt.id.unwrap_or(0),
                        target_message,
                        project_ids,
                        agent_ids,
                        message_ids,
                        recovery.source_has_topic,
                    )?;
                }
                receipt.id = Some(target_message);
                receipt.project_id = target_project;
                receipt.sender_id = target_sender;
                verify_message(target, &receipt, true, true)?;

                // Preserve the original payload, including thread_id, list order,
                // nested JSON strings and any future receipt fields. Only the
                // three database identity fields need translation.
                let mut result: JsonValue = serde_json::from_str(&raw)
                    .map_err(|error| refusal("recorded result", error))?;
                let object = result
                    .as_object_mut()
                    .ok_or_else(|| refusal("recorded result", "expected a JSON object"))?;
                object.insert("id".to_string(), JsonValue::from(target_message));
                object.insert("project_id".to_string(), JsonValue::from(target_project));
                object.insert("sender_id".to_string(), JsonValue::from(target_sender));
                result
            };
            let result = serde_json::to_string(&result)
                .map_err(|error| refusal("encode mapped result", error))?;
            // Never ignore a key collision introduced by coalesced projects.
            // The entire caller-owned salvage transaction rolls back on error.
            target
                .execute_sync(
                    "INSERT INTO idempotency_keys \
                     (project_id, tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                    &[
                        Value::BigInt(target_scope),
                        Value::Text(tool),
                        Value::Text(target_key),
                        Value::Text(fingerprint),
                        Value::Text(result),
                        Value::BigInt(created),
                        Value::BigInt(expires),
                    ],
                )
                .map_err(|error| refusal("insert mapped claim", error))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalDbConn;

    fn inspect_source(source: &impl SyncQuery) -> DbResult<SendClaimRecovery> {
        inspect_source_at(source, crate::timestamps::now_micros())
    }

    fn mailbox(offset: i64, has_topic: bool) -> (CanonicalDbConn, MessageRow) {
        let conn = CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(&crate::schema::init_schema_sql_base())
            .unwrap();
        if !has_topic {
            conn.execute_raw(
                "DROP INDEX idx_messages_project_topic; ALTER TABLE messages DROP COLUMN topic;",
            )
            .unwrap();
        }
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, 'mailbox', '/mailbox', 1)",
            &[Value::BigInt(offset + 1)],
        )
        .unwrap();
        for (id, name) in [(2, "RedFox"), (3, "BlueLake")] {
            conn.execute_sync(
                "INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) \
                 VALUES (?, ?, ?, 'test', 'test', 1, 1)",
                &[
                    Value::BigInt(offset + id),
                    Value::BigInt(offset + 1),
                    Value::Text(name.to_string()),
                ],
            )
            .unwrap();
        }
        let message = MessageRow {
            id: Some(offset + 4),
            project_id: offset + 1,
            sender_id: offset + 2,
            thread_id: Some("original-thread".to_string()),
            topic: None,
            subject: "original subject".to_string(),
            body_md: "\r\noriginal body\n".to_string(),
            importance: "normal".to_string(),
            ack_required: 1,
            created_ts: 42,
            recipients_json: r#"{"to":["BlueLake"],"cc":[],"bcc":[]}"#.to_string(),
            attachments: r#"[{"type":"image","path":"attachments/example.png"}]"#.to_string(),
        };
        conn.execute_sync(
            "INSERT INTO messages \
             (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, recipients_json, attachments) \
             VALUES (?, ?, ?, 'current-thread', ?, ?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(offset + 4),
                Value::BigInt(message.project_id),
                Value::BigInt(message.sender_id),
                Value::Text(message.subject.clone()),
                Value::Text(message.body_md.clone()),
                Value::Text(message.importance.clone()),
                Value::BigInt(message.ack_required),
                Value::BigInt(message.created_ts),
                Value::Text(message.recipients_json.clone()),
                Value::Text(message.attachments.clone()),
            ],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?, ?, 'to')",
            &[Value::BigInt(offset + 4), Value::BigInt(offset + 3)],
        )
        .unwrap();
        (conn, message)
    }

    fn record(conn: &CanonicalDbConn, message: &MessageRow, key: &str, expires: i64) {
        record_tool(conn, message, "send_message", key, expires);
    }

    fn record_tool(
        conn: &CanonicalDbConn,
        message: &MessageRow,
        tool: &str,
        key: &str,
        expires: i64,
    ) {
        conn.execute_sync(
            "INSERT INTO idempotency_keys \
             (project_id, tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts) \
             VALUES (?, ?, ?, 'opaque-fingerprint', ?, 1, ?)",
            &[
                Value::BigInt(message.project_id),
                Value::Text(tool.to_string()),
                Value::Text(key.to_string()),
                Value::Text(serde_json::to_string(message).unwrap()),
                Value::BigInt(expires),
            ],
        )
        .unwrap();
    }

    fn restore(source: &CanonicalDbConn, target: &CanonicalDbConn) -> DbResult<()> {
        let recovery = inspect_source(source)?;
        salvage_send_claims(
            source,
            target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
    }

    fn reply_mailboxes() -> (CanonicalDbConn, CanonicalDbConn, MessageRow) {
        let (source, original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        for (conn, offset) in [(&source, 100), (&target, 0)] {
            conn.execute_sync(
                "INSERT INTO messages \
                 (id, project_id, sender_id, thread_id, subject, body_md, importance, \
                  ack_required, created_ts, recipients_json, attachments, archive_metadata_json) \
                 VALUES (7, ?, ?, 'parent-thread', 'parent subject', 'parent body', 'normal', \
                         0, 40, '{\"to\":[\"RedFox\"],\"cc\":[],\"bcc\":[]}', '[]', '{}')",
                &[Value::BigInt(offset + 1), Value::BigInt(offset + 3)],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (7, ?, 'to')",
                &[Value::BigInt(offset + 2)],
            )
            .unwrap();
            conn.execute_sync(
                "UPDATE messages SET archive_metadata_json = '{\"reply_to\":7}' WHERE id = ?",
                &[Value::BigInt(offset + 4)],
            )
            .unwrap();
        }
        (source, target, original)
    }

    fn restore_replies(source: &CanonicalDbConn, target: &CanonicalDbConn) -> DbResult<()> {
        let recovery = inspect_source(source)?;
        salvage_send_claims(
            source,
            target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4), (7, 7)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
    }

    fn reservation_mailboxes() -> (CanonicalDbConn, CanonicalDbConn, FileReservationRow) {
        let (source, _) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        for (conn, offset) in [(&source, 100), (&target, 0)] {
            conn.execute_sync(
                "INSERT INTO file_reservations \
                 (id, project_id, agent_id, path_pattern, exclusive, reason, \
                  created_ts, expires_ts, released_ts, revision) \
                 VALUES (?, ?, ?, 'src/**', 0, 'newer intent', 42, 2000, NULL, 3)",
                &[
                    Value::BigInt(offset + 5),
                    Value::BigInt(offset + 1),
                    Value::BigInt(offset + 2),
                ],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (?, 77)",
                &[Value::BigInt(offset + 5)],
            )
            .unwrap();
        }
        let original = FileReservationRow {
            id: Some(105),
            project_id: 101,
            agent_id: 102,
            path_pattern: "src/**".to_string(),
            exclusive: 1,
            reason: "original intent".to_string(),
            created_ts: 42,
            expires_ts: 1000,
            released_ts: None,
            revision: 1,
        };
        (source, target, original)
    }

    fn record_reservation(conn: &CanonicalDbConn, raw: &str, key: &str, expires: i64) {
        conn.execute_sync(
            "INSERT INTO idempotency_keys \
             (project_id, tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts) \
             VALUES (101, 'file_reservation_paths', ?, 'reservation-fingerprint', ?, 1, ?)",
            &[
                Value::Text(key.to_string()),
                Value::Text(raw.to_string()),
                Value::BigInt(expires),
            ],
        )
        .unwrap();
    }

    fn restore_reservations(
        source: &CanonicalDbConn,
        target: &CanonicalDbConn,
        ids: &HashMap<i64, i64>,
        coalesced: &HashSet<i64>,
    ) -> DbResult<()> {
        let recovery = inspect_source(source)?;
        salvage_send_claims(
            source,
            target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4)]),
            ids,
            coalesced,
            &recovery,
        )
    }

    fn record_mailbox_claim(
        conn: &CanonicalDbConn,
        tool: &str,
        key: &str,
        raw: &str,
        expires: i64,
    ) {
        conn.execute_sync(
            "INSERT INTO idempotency_keys \
             (project_id, tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts) \
             VALUES (101, ?, ?, 'mailbox-fingerprint', ?, 1, ?)",
            &[
                Value::Text(tool.to_string()),
                Value::Text(key.to_string()),
                Value::Text(raw.to_string()),
                Value::BigInt(expires),
            ],
        )
        .unwrap();
    }

    fn empty_grant_mailbox(project: i64, actor: i64, peer: i64) -> CanonicalDbConn {
        let conn = CanonicalDbConn::open_memory().unwrap();
        // Empty grants need identity authority, but neither messages nor leases.
        conn.execute_raw(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT); \
             CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, inception_ts INTEGER); \
             CREATE TABLE idempotency_keys \
             (project_id INTEGER, tool TEXT, idempotency_key TEXT, payload_fingerprint TEXT, \
              result_json TEXT, created_ts INTEGER, expires_ts INTEGER, \
              PRIMARY KEY (project_id, tool, idempotency_key));",
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO projects VALUES (?, 'mailbox', '/mailbox')",
            &[Value::BigInt(project)],
        )
        .unwrap();
        for (id, name) in [(actor, "RedFox"), (peer, "BlueLake")] {
            conn.execute_sync(
                "INSERT INTO agents VALUES (?, ?, ?, 1)",
                &[
                    Value::BigInt(id),
                    Value::BigInt(project),
                    Value::Text(name.to_string()),
                ],
            )
            .unwrap();
        }
        conn
    }

    fn acknowledgement_mailboxes(
        shared: bool,
        read_ts: i64,
        ack_ts: i64,
    ) -> (
        CanonicalDbConn,
        CanonicalDbConn,
        MailboxAcknowledgementReceipt,
    ) {
        let (source, _) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        // A message ID is part of the original authenticated ACK request.
        // Its project, sender and recipient may remap; this number must survive.
        target
            .execute_raw(
                "INSERT INTO messages \
                 (id, project_id, sender_id, thread_id, topic, subject, body_md, importance, \
                  ack_required, created_ts, recipients_json, attachments, archive_metadata_json) \
                 SELECT 104, project_id, sender_id, thread_id, topic, subject, body_md, importance, \
                        ack_required, created_ts, recipients_json, attachments, archive_metadata_json \
                 FROM messages WHERE id = 4; \
                 UPDATE message_recipients SET message_id = 104 WHERE message_id = 4;",
            )
            .unwrap();
        for (conn, project_id, actor_id) in [(&source, 101, 103), (&target, 1, 3)] {
            if shared {
                conn.execute_raw(
                    "DELETE FROM message_recipients WHERE message_id = 104; \
                     UPDATE messages SET recipients_json = \
                     '{\"to\":[],\"cc\":[\"project:mailbox\"],\"bcc\":[]}' WHERE id = 104;",
                )
                .unwrap();
                conn.execute_sync(
                    "INSERT INTO project_mailbox_deliveries \
                     (message_id, project_id, kind, delivered_ts) VALUES (104, ?, 'cc', 42)",
                    &[Value::BigInt(project_id)],
                )
                .unwrap();
                conn.execute_sync(
                    "INSERT INTO project_mailbox_receipts \
                     (message_id, agent_id, read_ts, ack_ts) VALUES (104, ?, ?, ?)",
                    &[
                        Value::BigInt(actor_id),
                        Value::BigInt(read_ts),
                        Value::BigInt(ack_ts),
                    ],
                )
                .unwrap();
            } else {
                conn.execute_sync(
                    "UPDATE message_recipients SET read_ts = ?, ack_ts = ? \
                     WHERE message_id = 104 AND agent_id = ?",
                    &[
                        Value::BigInt(read_ts),
                        Value::BigInt(ack_ts),
                        Value::BigInt(actor_id),
                    ],
                )
                .unwrap();
            }
        }
        let receipt = MailboxAcknowledgementReceipt {
            version: 1,
            agent_id: 103,
            agent_inception_ts: 1,
            message_id: 104,
            message_created_ts: 42,
            delivery: if shared {
                MailboxAcknowledgementDelivery::Project
            } else {
                MailboxAcknowledgementDelivery::Direct
            },
            delivery_kind: if shared { "cc" } else { "to" }.to_string(),
            read_ts,
            ack_ts,
        };
        (source, target, receipt)
    }

    fn restore_acknowledgements(
        source: &CanonicalDbConn,
        target: &CanonicalDbConn,
    ) -> DbResult<()> {
        let recovery = inspect_source(source)?;
        salvage_send_claims(
            source,
            target,
            &HashMap::from([(101, 1), (111, 11)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 104)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
    }

    fn record_acknowledgement(
        source: &CanonicalDbConn,
        receipt: &MailboxAcknowledgementReceipt,
        key: &str,
    ) {
        record_mailbox_claim(
            source,
            MAILBOX_ACKNOWLEDGEMENT_TOOL,
            key,
            &serde_json::to_string(receipt).unwrap(),
            i64::MAX,
        );
    }

    #[test]
    fn mailbox_acknowledgement_recovery_preserves_direct_and_shared_retry_identity() {
        for (shared, read_ts, ack_ts) in [(false, -17, 0), (true, 61, 73)] {
            let (source, target, mut receipt) = acknowledgement_mailboxes(shared, read_ts, ack_ts);
            record_acknowledgement(&source, &receipt, "mailbox/v1/103/retry/雪");
            source
                .execute_raw("UPDATE idempotency_keys SET payload_fingerprint = ''")
                .unwrap();
            // Thread assignment and later shared-mail contact preferences do
            // not change the historical acknowledgement's identity.
            target
                .execute_raw(
                    "UPDATE messages SET thread_id = 'reassigned', body_md = 'original body\n' \
                     WHERE id = 104; \
                     UPDATE agents SET contact_policy = 'block_all' WHERE id = 3;",
                )
                .unwrap();
            restore_acknowledgements(&source, &target).unwrap();
            let rows = target
                .query_sync(
                    "SELECT idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts \
                     FROM idempotency_keys WHERE tool = 'mailbox/acknowledge_message'",
                    &[],
                )
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].get_named::<String>("idempotency_key").unwrap(),
                "mailbox/v1/3/retry/雪"
            );
            assert_eq!(
                rows[0].get_named::<String>("payload_fingerprint").unwrap(),
                ""
            );
            let restored: MailboxAcknowledgementReceipt =
                serde_json::from_str(&rows[0].get_named::<String>("result_json").unwrap()).unwrap();
            receipt.agent_id = 3;
            assert_eq!(restored, receipt);
            assert_eq!(restored.result(), (read_ts, ack_ts));
            assert_eq!(rows[0].get_named::<i64>("created_ts").unwrap(), 1);
            assert_eq!(rows[0].get_named::<i64>("expires_ts").unwrap(), i64::MAX);
            let original = source
                .query_sync("SELECT result_json FROM idempotency_keys", &[])
                .unwrap();
            let original: MailboxAcknowledgementReceipt =
                serde_json::from_str(&original[0].get_as::<String>(0).unwrap()).unwrap();
            assert_eq!(original.agent_id, 103);
            assert_eq!(original.message_id, 104);
            assert_eq!(original.result(), (read_ts, ack_ts));
        }
    }

    #[test]
    fn mailbox_acknowledgement_recovery_accepts_a_sender_from_another_project() {
        for shared in [false, true] {
            let (source, target, receipt) = acknowledgement_mailboxes(shared, 61, 73);
            for (conn, project, sender) in [(&source, 111, 102), (&target, 11, 2)] {
                conn.execute_sync(
                    "INSERT INTO projects (id, slug, human_key, created_at) \
                     VALUES (?, 'upstream', '/upstream', 1)",
                    &[Value::BigInt(project)],
                )
                .unwrap();
                conn.execute_sync(
                    "UPDATE agents SET project_id = ? WHERE id = ?",
                    &[Value::BigInt(project), Value::BigInt(sender)],
                )
                .unwrap();
                conn.execute_raw(
                    "UPDATE messages SET archive_metadata_json = '{\"reply_to\":7}' \
                     WHERE id = 104;",
                )
                .unwrap();
            }
            record_acknowledgement(&source, &receipt, "mailbox/v1/103/cross-project");
            restore_acknowledgements(&source, &target).unwrap();
            let claims = target
                .query_sync(
                    "SELECT project_id, payload_fingerprint, result_json FROM idempotency_keys",
                    &[],
                )
                .unwrap();
            assert_eq!(claims.len(), 1);
            assert_eq!(claims[0].get_named::<i64>("project_id").unwrap(), 1);
            assert_eq!(
                claims[0]
                    .get_named::<String>("payload_fingerprint")
                    .unwrap(),
                "mailbox-fingerprint"
            );
            let restored: MailboxAcknowledgementReceipt =
                serde_json::from_str(&claims[0].get_named::<String>("result_json").unwrap())
                    .unwrap();
            assert_eq!(restored.agent_id, 3);
            assert_eq!(restored.message_id, 104);
            assert_eq!(restored.delivery, receipt.delivery);
            assert_eq!(restored.result(), (61, 73));
        }
    }

    #[test]
    fn mailbox_acknowledgement_recovery_refuses_changed_message_or_actor_identity() {
        for shared in [false, true] {
            for (change_source, mutation) in [
                (true, "UPDATE agents SET inception_ts = 2 WHERE id = 103"),
                (false, "UPDATE agents SET inception_ts = 2 WHERE id = 3"),
                (
                    true,
                    "UPDATE agents SET inception_ts = 'unknown' WHERE id = 103",
                ),
                (false, "UPDATE agents SET name = 'OtherAgent' WHERE id = 3"),
                (false, "UPDATE agents SET name = 'OtherSender' WHERE id = 2"),
                (true, "UPDATE messages SET created_ts = 43 WHERE id = 104"),
                (false, "UPDATE messages SET created_ts = 43 WHERE id = 104"),
                (
                    true,
                    "UPDATE messages SET created_ts = 'unknown' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET subject = 'different message' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET body_md = 'different body' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET topic = 'different-topic' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET importance = 'urgent' WHERE id = 104",
                ),
                (false, "UPDATE messages SET ack_required = 0 WHERE id = 104"),
                (
                    false,
                    "UPDATE messages SET attachments = '[]' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET recipients_json = '{}' WHERE id = 104",
                ),
                (
                    false,
                    "UPDATE messages SET archive_metadata_json = '{\"reply_to\":7}' WHERE id = 104",
                ),
            ] {
                let (source, target, receipt) = acknowledgement_mailboxes(shared, 61, 73);
                record_acknowledgement(&source, &receipt, "mailbox/v1/103/identity");
                let changed = if change_source { &source } else { &target };
                changed.execute_raw(mutation).unwrap();
                let error = restore_acknowledgements(&source, &target).unwrap_err();
                assert!(is_refusal(&error), "shared={shared}, {mutation}: {error}");
                assert!(
                    target
                        .query_sync("SELECT 1 FROM idempotency_keys", &[])
                        .unwrap()
                        .is_empty(),
                    "a refused receipt must not appear in the candidate"
                );
            }

            // Equal new incarnations in both databases are still not the
            // incarnation frozen in the committed acknowledgement receipt.
            let (source, target, receipt) = acknowledgement_mailboxes(shared, 61, 73);
            record_acknowledgement(&source, &receipt, "mailbox/v1/103/replaced");
            source
                .execute_raw("UPDATE agents SET inception_ts = 2 WHERE id = 103")
                .unwrap();
            target
                .execute_raw("UPDATE agents SET inception_ts = 2 WHERE id = 3")
                .unwrap();
            let error = restore_acknowledgements(&source, &target).unwrap_err();
            assert!(is_refusal(&error));
            assert!(error.to_string().contains("actor incarnation"), "{error}");
        }
    }

    #[test]
    fn mailbox_acknowledgement_recovery_requires_exact_delivery_and_integer_receipts() {
        for shared in [false, true] {
            let receipt_table = if shared {
                "project_mailbox_receipts"
            } else {
                "message_recipients"
            };
            for change_source in [false, true] {
                for assignment in [
                    "read_ts = NULL",
                    "ack_ts = NULL",
                    "read_ts = 62",
                    "ack_ts = 74",
                    "read_ts = 'invalid'",
                    "ack_ts = 73.5",
                ] {
                    let (source, target, receipt) = acknowledgement_mailboxes(shared, 61, 73);
                    record_acknowledgement(&source, &receipt, "mailbox/v1/103/receipt");
                    let changed = if change_source { &source } else { &target };
                    changed
                        .execute_raw(&format!(
                            "UPDATE {receipt_table} SET {assignment} WHERE message_id = 104"
                        ))
                        .unwrap();
                    let error = restore_acknowledgements(&source, &target).unwrap_err();
                    assert!(
                        is_refusal(&error),
                        "shared={shared}, source={change_source}, {assignment}: {error}"
                    );
                }
            }
            let (source, target, receipt) = acknowledgement_mailboxes(shared, 61, 73);
            record_acknowledgement(&source, &receipt, "mailbox/v1/103/role");
            let delivery_table = if shared {
                "project_mailbox_deliveries"
            } else {
                "message_recipients"
            };
            // Even when source and candidate agree, a different role cannot
            // impersonate the delivery frozen in the original retry result.
            for conn in [&source, &target] {
                conn.execute_raw(&format!(
                    "UPDATE {delivery_table} SET kind = 'bcc' WHERE message_id = 104"
                ))
                .unwrap();
            }
            assert!(is_refusal(
                &restore_acknowledgements(&source, &target).unwrap_err()
            ));
        }

        let (source, target, receipt) = acknowledgement_mailboxes(true, 61, 73);
        record_acknowledgement(&source, &receipt, "mailbox/v1/103/precedence");
        for (conn, actor) in [(&source, 103), (&target, 3)] {
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) \
                 VALUES (104, ?, 'cc', 61, 73)",
                &[Value::BigInt(actor)],
            )
            .unwrap();
        }
        let error = restore_acknowledgements(&source, &target).unwrap_err();
        assert!(is_refusal(&error));
        assert!(error.to_string().contains("takes precedence"), "{error}");

        for after_message in [false, true] {
            let (source, target, mut receipt) = acknowledgement_mailboxes(true, 61, 73);
            if after_message {
                receipt.agent_inception_ts = 43;
                for (conn, actor) in [(&source, 103), (&target, 3)] {
                    conn.execute_sync(
                        "UPDATE agents SET inception_ts = 43 WHERE id = ?",
                        &[Value::BigInt(actor)],
                    )
                    .unwrap();
                }
            } else {
                for (conn, actor) in [(&source, 103), (&target, 3)] {
                    conn.execute_sync(
                        "UPDATE messages SET sender_id = ? WHERE id = 104",
                        &[Value::BigInt(actor)],
                    )
                    .unwrap();
                }
            }
            record_acknowledgement(&source, &receipt, "mailbox/v1/103/shared-viewer");
            let error = restore_acknowledgements(&source, &target).unwrap_err();
            assert!(is_refusal(&error));
            assert!(
                error
                    .to_string()
                    .contains("eligible original shared recipient"),
                "{error}"
            );
        }
    }

    #[test]
    fn mailbox_acknowledgement_recovery_refuses_unbound_legacy_and_malformed_results() {
        let (_, _, receipt) = acknowledgement_mailboxes(false, 61, 73);
        let valid = serde_json::to_string(&receipt).unwrap();
        let mut results = vec![
            "[61,73]".to_string(),
            "null".to_string(),
            valid.replacen(
                "\"message_id\":104",
                "\"message_id\":104,\"message_id\":104",
                1,
            ),
            format!("{{\"padding\":\"{}\"}}", "x".repeat(4096)),
        ];
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("agent_id", serde_json::json!(102)),
            ("agent_inception_ts", serde_json::json!(2)),
            ("message_id", serde_json::json!(0)),
            ("message_created_ts", serde_json::json!(43)),
            ("delivery", serde_json::json!("project")),
            ("delivery_kind", serde_json::json!("other")),
            ("read_ts", serde_json::json!(61.5)),
            ("ack_ts", serde_json::json!("73")),
            ("future_identity", serde_json::json!(104)),
        ] {
            let mut changed = serde_json::to_value(&receipt).unwrap();
            changed[field] = value;
            results.push(changed.to_string());
        }
        let mut missing = serde_json::to_value(&receipt).unwrap();
        missing.as_object_mut().unwrap().remove("message_id");
        results.push(missing.to_string());
        for raw in results {
            let (source, target, _) = acknowledgement_mailboxes(false, 61, 73);
            record_mailbox_claim(
                &source,
                MAILBOX_ACKNOWLEDGEMENT_TOOL,
                "mailbox/v1/103/invalid",
                &raw,
                i64::MAX,
            );
            let recovery = inspect_source(&source).unwrap();
            assert!(recovery.has_live_claims);
            let error = restore_acknowledgements(&source, &target).unwrap_err();
            assert!(is_refusal(&error), "{raw}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn mailbox_acknowledgement_recovery_never_retargets_the_numeric_request_identity() {
        let (source, target, receipt) = acknowledgement_mailboxes(false, 61, 73);
        record_acknowledgement(&source, &receipt, "mailbox/v1/103/remapped");
        let recovery = inspect_source(&source).unwrap();
        let error = salvage_send_claims(
            &source,
            &target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
        .unwrap_err();
        assert!(is_refusal(&error));
        assert!(
            error
                .to_string()
                .contains("numeric request identity changed"),
            "{error}"
        );
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn mailbox_acknowledgement_recovery_preserves_retention_and_merge_atomicity() {
        let (source, target, receipt) = acknowledgement_mailboxes(false, 61, 73);
        record_acknowledgement(&source, &receipt, "mailbox/v1/103/a-valid");
        record_mailbox_claim(
            &source,
            MAILBOX_ACKNOWLEDGEMENT_TOOL,
            "mailbox/v1/103/z-legacy",
            "[61,73]",
            i64::MAX,
        );
        target.execute_raw("BEGIN IMMEDIATE").unwrap();
        let error = restore_acknowledgements(&source, &target).unwrap_err();
        assert!(is_refusal(&error));
        assert_eq!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .len(),
            1,
            "the first claim was staged before the later unprovable receipt"
        );
        target.execute_raw("ROLLBACK").unwrap();
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty(),
            "the caller-owned merge rolls back the complete candidate"
        );

        let (source, target, _) = acknowledgement_mailboxes(false, 61, 73);
        record_mailbox_claim(
            &source,
            MAILBOX_ACKNOWLEDGEMENT_TOOL,
            "mailbox/v1/103/expired",
            "[61,73]",
            1,
        );
        assert!(!inspect_source(&source).unwrap().has_live_claims);
        restore_acknowledgements(&source, &target).unwrap();
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );
        source
            .execute_raw("UPDATE idempotency_keys SET expires_ts = 'unknown'")
            .unwrap();
        assert!(is_refusal(&inspect_source(&source).err().unwrap()));
    }

    #[test]
    fn mailbox_claim_recovery_preserves_empty_fingerprints_and_opaque_keys() {
        for tool in [MAILBOX_RESERVATION_TOOL, MAILBOX_SEND_TOOL] {
            for client_key in ["", " ", "/a/b/雪"] {
                let (source, target, _) = reservation_mailboxes();
                let raw = if tool == MAILBOX_SEND_TOOL {
                    serde_json::to_string(&stored_message(&source, 104, true).unwrap()).unwrap()
                } else {
                    "[]".to_string()
                };
                record_mailbox_claim(
                    &source,
                    tool,
                    &format!("mailbox/v1/102/{client_key}"),
                    &raw,
                    i64::MAX,
                );
                source
                    .execute_raw("UPDATE idempotency_keys SET payload_fingerprint = ''")
                    .unwrap();
                restore_reservations(&source, &target, &HashMap::new(), &HashSet::new()).unwrap();
                let rows = target
                    .query_sync(
                        "SELECT idempotency_key, result_json, payload_fingerprint FROM idempotency_keys",
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    rows[0].get_as::<String>(0).unwrap(),
                    format!("mailbox/v1/2/{client_key}")
                );
                let mut expected: JsonValue = serde_json::from_str(&raw).unwrap();
                if tool == MAILBOX_SEND_TOOL {
                    expected["id"] = JsonValue::from(4);
                    expected["project_id"] = JsonValue::from(1);
                    expected["sender_id"] = JsonValue::from(2);
                }
                assert_eq!(
                    serde_json::from_str::<JsonValue>(&rows[0].get_as::<String>(1).unwrap())
                        .unwrap(),
                    expected
                );
                assert_eq!(rows[0].get_as::<String>(2).unwrap(), "");
            }
        }
        let (source, target, _) = reservation_mailboxes();
        record_reservation(&source, "[]", "ordinary-key", i64::MAX);
        source
            .execute_raw("UPDATE idempotency_keys SET payload_fingerprint = ''")
            .unwrap();
        let error =
            restore_reservations(&source, &target, &HashMap::new(), &HashSet::new()).unwrap_err();
        assert!(is_refusal(&error));
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty(),
            "accepted mailbox fingerprints must not relax ordinary tool validation"
        );
    }

    #[test]
    fn mailbox_claim_recovery_requires_the_same_actor_incarnation() {
        for tool in [MAILBOX_RESERVATION_TOOL, MAILBOX_SEND_TOOL] {
            for (change_source, mutation) in [
                (
                    true,
                    "UPDATE agents SET inception_ts = inception_ts + 1 WHERE id = 102",
                ),
                (
                    false,
                    "UPDATE agents SET inception_ts = inception_ts + 1 WHERE id = 2",
                ),
                (
                    true,
                    "UPDATE agents SET inception_ts = 'unknown' WHERE id = 102",
                ),
                (
                    false,
                    "UPDATE agents SET inception_ts = 'unknown' WHERE id = 2",
                ),
            ] {
                let (source, target, _) = reservation_mailboxes();
                let raw = if tool == MAILBOX_SEND_TOOL {
                    serde_json::to_string(&stored_message(&source, 104, true).unwrap()).unwrap()
                } else {
                    "[]".to_string()
                };
                record_mailbox_claim(&source, tool, "mailbox/v1/102/incarnation", &raw, i64::MAX);
                let changed = if change_source { &source } else { &target };
                changed.execute_raw(mutation).unwrap();
                let error =
                    restore_reservations(&source, &target, &HashMap::new(), &HashSet::new())
                        .unwrap_err();
                assert!(is_refusal(&error), "{tool}, {mutation}: {error}");
                assert!(error.to_string().contains("actor incarnation"), "{error}");
                assert!(
                    target
                        .query_sync("SELECT 1 FROM idempotency_keys", &[])
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn mailbox_reservation_receipt_remaps_actor_key_and_preserves_release_history() {
        let (source, target, original) = reservation_mailboxes();
        let key = "mailbox/v1/102/retry/界";
        let mut expected = serde_json::json!([original]);
        expected[0]["future_result_field"] = serde_json::json!({"preserve": [2, 1]});
        record_mailbox_claim(
            &source,
            MAILBOX_RESERVATION_TOOL,
            key,
            &expected.to_string(),
            i64::MAX,
        );
        assert!(inspect_source(&source).unwrap().has_live_claims);
        // An ordinary client may use the same spelling as the mapped key.
        // Its separate tool namespace and opaque key must stay untouched.
        record_reservation(
            &source,
            &expected.to_string(),
            "mailbox/v1/2/retry/界",
            i64::MAX,
        );
        restore_reservations(
            &source,
            &target,
            &HashMap::from([(105, 5)]),
            &HashSet::new(),
        )
        .unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, idempotency_key, result_json, payload_fingerprint, created_ts, expires_ts \
                 FROM idempotency_keys ORDER BY tool",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get_as::<String>(0).unwrap(),
            "file_reservation_paths"
        );
        assert_eq!(
            rows[1].get_as::<String>(0).unwrap(),
            MAILBOX_RESERVATION_TOOL
        );
        for row in &rows {
            assert_eq!(row.get_as::<String>(1).unwrap(), "mailbox/v1/2/retry/界");
        }
        expected[0]["id"] = JsonValue::from(5);
        expected[0]["project_id"] = JsonValue::from(1);
        expected[0]["agent_id"] = JsonValue::from(2);
        assert_eq!(
            serde_json::from_str::<JsonValue>(&rows[1].get_as::<String>(2).unwrap()).unwrap(),
            expected
        );
        assert_eq!(rows[1].get_as::<String>(3).unwrap(), "mailbox-fingerprint");
        assert_eq!(rows[1].get_as::<i64>(4).unwrap(), 1);
        assert_eq!(rows[1].get_as::<i64>(5).unwrap(), i64::MAX);
        let state = target
            .query_sync(
                "SELECT r.revision, r.reason, l.released_ts \
                 FROM file_reservations r JOIN file_reservation_releases l ON l.reservation_id = r.id \
                 WHERE r.id = 5",
                &[],
            )
            .unwrap();
        assert_eq!(state[0].get_as::<i64>(0).unwrap(), 3);
        assert_eq!(state[0].get_as::<String>(1).unwrap(), "newer intent");
        assert_eq!(state[0].get_as::<i64>(2).unwrap(), 77);
        assert_eq!(
            source
                .query_sync(
                    "SELECT idempotency_key FROM idempotency_keys WHERE tool = ?",
                    &[Value::Text(MAILBOX_RESERVATION_TOOL.to_string())],
                )
                .unwrap()[0]
                .get_as::<String>(0)
                .unwrap(),
            key
        );
    }

    #[test]
    fn mailbox_send_receipt_remaps_actor_key_and_keeps_frozen_message() {
        let (source, original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        let mut expected = serde_json::to_value(&original).unwrap();
        expected["future_result_field"] = serde_json::json!(["preserve", "order"]);
        record_mailbox_claim(
            &source,
            MAILBOX_SEND_TOOL,
            "mailbox/v1/102/message/é",
            &expected.to_string(),
            i64::MAX,
        );
        let recovery = inspect_source(&source).unwrap();
        assert!(recovery.has_live_claims);
        assert!(recovery.source_has_topic);
        restore(&source, &target).unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, idempotency_key, result_json, payload_fingerprint, created_ts, expires_ts \
                 FROM idempotency_keys",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_as::<String>(0).unwrap(), MAILBOX_SEND_TOOL);
        assert_eq!(
            rows[0].get_as::<String>(1).unwrap(),
            "mailbox/v1/2/message/é"
        );
        expected["id"] = JsonValue::from(4);
        expected["project_id"] = JsonValue::from(1);
        expected["sender_id"] = JsonValue::from(2);
        assert_eq!(
            serde_json::from_str::<JsonValue>(&rows[0].get_as::<String>(2).unwrap()).unwrap(),
            expected
        );
        assert_eq!(rows[0].get_as::<String>(3).unwrap(), "mailbox-fingerprint");
        assert_eq!(rows[0].get_as::<i64>(4).unwrap(), 1);
        assert_eq!(rows[0].get_as::<i64>(5).unwrap(), i64::MAX);
    }

    #[test]
    fn mailbox_claims_refuse_malformed_actor_keys_and_mismatched_result_owners() {
        for tool in [MAILBOX_RESERVATION_TOOL, MAILBOX_SEND_TOOL] {
            for key in [
                "plain-key",
                "mailbox/v2/102/key",
                "mailbox/v1/0/key",
                "mailbox/v1/-102/key",
                "mailbox/v1/+102/key",
                "mailbox/v1/0102/key",
                "mailbox/v1/9223372036854775808/key",
                "mailbox/v1/102",
                "mailbox/v1//key",
                "mailbox/v1/999/key",
                "mailbox/v1/103/key",
            ] {
                let (source, target, reservation) = reservation_mailboxes();
                let raw = if tool == MAILBOX_SEND_TOOL {
                    serde_json::to_string(&stored_message(&source, 104, true).unwrap()).unwrap()
                } else {
                    serde_json::json!([reservation]).to_string()
                };
                record_mailbox_claim(&source, tool, key, &raw, i64::MAX);
                let error = restore_reservations(
                    &source,
                    &target,
                    &HashMap::from([(105, 5)]),
                    &HashSet::new(),
                )
                .unwrap_err();
                assert!(is_refusal(&error), "{tool}, {key}: {error}");
                assert!(
                    target
                        .query_sync("SELECT 1 FROM idempotency_keys", &[])
                        .unwrap()
                        .is_empty(),
                    "refused authority must not create a retry key"
                );
            }
        }
    }

    #[test]
    fn mailbox_empty_grants_require_proven_actor_identity() {
        for damaged in [
            "source_name",
            "target_name",
            "source_project",
            "target_project",
            "missing_source_actor",
            "missing_target_actor",
            "unmapped_actor",
        ] {
            let source = empty_grant_mailbox(101, 102, 103);
            let target = empty_grant_mailbox(1, 2, 3);
            let mut agent_ids = HashMap::from([(102, 2), (103, 3)]);
            match damaged {
                "source_name" => source
                    .execute_raw("UPDATE agents SET name = 'OtherAgent' WHERE id = 102")
                    .unwrap(),
                "target_name" => target
                    .execute_raw("UPDATE agents SET name = 'OtherAgent' WHERE id = 2")
                    .unwrap(),
                "source_project" => source
                    .execute_raw("UPDATE agents SET project_id = 999 WHERE id = 102")
                    .unwrap(),
                "target_project" => target
                    .execute_raw("UPDATE agents SET project_id = 999 WHERE id = 2")
                    .unwrap(),
                "missing_source_actor" => source
                    .execute_raw("DELETE FROM agents WHERE id = 102")
                    .unwrap(),
                "missing_target_actor" => target
                    .execute_raw("DELETE FROM agents WHERE id = 2")
                    .unwrap(),
                _ => {
                    agent_ids.remove(&102);
                }
            }
            record_mailbox_claim(
                &source,
                MAILBOX_RESERVATION_TOOL,
                "mailbox/v1/102/empty",
                "[]",
                i64::MAX,
            );
            let recovery = inspect_source(&source).unwrap();
            let error = salvage_send_claims(
                &source,
                &target,
                &HashMap::from([(101, 1)]),
                &agent_ids,
                &HashMap::new(),
                &HashMap::new(),
                &HashSet::new(),
                &recovery,
            )
            .unwrap_err();
            assert!(is_refusal(&error), "{damaged}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn mailbox_empty_grant_pagination_uses_source_keys_and_keeps_opaque_suffixes() {
        let source = empty_grant_mailbox(101, 102, 103);
        let target = empty_grant_mailbox(1, 2, 3);
        for index in 0..=METADATA_BATCH_ROWS {
            record_mailbox_claim(
                &source,
                MAILBOX_RESERVATION_TOOL,
                &format!("mailbox/v1/102/page/{index:03}/é"),
                "[]",
                i64::MAX,
            );
        }
        // The raw suffix is opaque; an empty suffix was accepted by the
        // authenticated DB entrypoint and must not be discarded on recovery.
        for key in ["mailbox/v1/102/", "mailbox/v1/103/page/000/é"] {
            record_mailbox_claim(&source, MAILBOX_RESERVATION_TOOL, key, "[]", i64::MAX);
        }
        // Expired malformed authority must not hide valid live claims.
        record_mailbox_claim(&source, MAILBOX_RESERVATION_TOOL, "expired", "not JSON", 1);
        restore_reservations(&source, &target, &HashMap::new(), &HashSet::new()).unwrap();
        let rows = target
            .query_sync("SELECT idempotency_key, result_json FROM idempotency_keys ORDER BY idempotency_key", &[])
            .unwrap();
        let mut expected = vec!["mailbox/v1/2/".to_string()];
        expected.extend(
            (0..=METADATA_BATCH_ROWS).map(|index| format!("mailbox/v1/2/page/{index:03}/é")),
        );
        expected.push("mailbox/v1/3/page/000/é".to_string());
        assert_eq!(
            rows.iter()
                .map(|row| row.get_as::<String>(0).unwrap())
                .collect::<Vec<_>>(),
            expected,
            "remapping 102 to 2 must not change the source's page boundary"
        );
        assert!(
            rows.iter()
                .all(|row| row.get_as::<String>(1).unwrap() == "[]")
        );
    }

    #[test]
    fn mailbox_claim_collisions_refuse_and_allow_the_merge_transaction_to_roll_back() {
        let source = empty_grant_mailbox(101, 102, 103);
        let target = empty_grant_mailbox(1, 2, 3);
        for key in ["mailbox/v1/102/a-new", "mailbox/v1/102/z-collision"] {
            record_mailbox_claim(&source, MAILBOX_RESERVATION_TOOL, key, "[]", i64::MAX);
        }
        target
            .execute_sync(
                "INSERT INTO idempotency_keys VALUES \
                 (1, ?, 'mailbox/v1/2/z-collision', 'incumbent-fingerprint', '[]', 2, ?)",
                &[
                    Value::Text(MAILBOX_RESERVATION_TOOL.to_string()),
                    Value::BigInt(i64::MAX),
                ],
            )
            .unwrap();
        let snapshot = || {
            target
                .query_sync(
                    "SELECT * FROM idempotency_keys ORDER BY idempotency_key",
                    &[],
                )
                .unwrap()
                .into_iter()
                .map(|row| row.values().cloned().collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        let before = snapshot();
        target.execute_raw("BEGIN").unwrap();
        let error =
            restore_reservations(&source, &target, &HashMap::new(), &HashSet::new()).unwrap_err();
        assert!(is_refusal(&error));
        assert!(error.to_string().contains("insert mapped claim"));
        assert_eq!(
            snapshot().len(),
            2,
            "the earlier claim reached this transaction"
        );
        target.execute_raw("ROLLBACK").unwrap();
        assert_eq!(
            snapshot(),
            before,
            "a collision must never overwrite or partially merge keys"
        );
    }

    #[test]
    fn mailbox_claims_reject_invalid_retention_and_mapped_key_growth() {
        for tool in [MAILBOX_RESERVATION_TOOL, MAILBOX_SEND_TOOL] {
            let source = empty_grant_mailbox(101, 102, 103);
            record_mailbox_claim(&source, tool, "mailbox/v1/102/expiry", "[]", 1);
            assert!(!inspect_source(&source).unwrap().has_live_claims);
            source
                .execute_raw("UPDATE idempotency_keys SET expires_ts = 'not-a-time'")
                .unwrap();
            let error = inspect_source(&source).err().expect("malformed expiry");
            assert!(is_refusal(&error));
            assert!(error.to_string().contains("retention"));
        }

        let source = empty_grant_mailbox(101, 102, 103);
        let target = empty_grant_mailbox(1, i64::MAX, 3);
        let prefix = "mailbox/v1/102/";
        let max_bytes = usize::try_from(MAX_CLAIM_METADATA_BYTES).unwrap();
        let key = format!("{prefix}{}", "x".repeat(max_bytes - prefix.len()));
        record_mailbox_claim(&source, MAILBOX_RESERVATION_TOOL, &key, "[]", i64::MAX);
        let recovery = inspect_source(&source).unwrap();
        let error = salvage_send_claims(
            &source,
            &target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, i64::MAX)]),
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
        .unwrap_err();
        assert!(is_refusal(&error));
        assert!(error.to_string().contains("mapped key exceeds"));
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reservation_receipt_remaps_identity_and_keeps_historical_released_grant() {
        let (source, target, original) = reservation_mailboxes();
        let mut expected = serde_json::json!([original]);
        expected[0]["future_result_field"] = serde_json::json!({"preserve": [2, 1]});
        record_reservation(&source, &expected.to_string(), "same-key", i64::MAX);
        record(
            &source,
            &stored_message(&source, 104, true).unwrap(),
            "same-key",
            i64::MAX,
        );
        restore_reservations(
            &source,
            &target,
            &HashMap::from([(105, 5)]),
            &HashSet::new(),
        )
        .unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, result_json, payload_fingerprint, created_ts, expires_ts \
                 FROM idempotency_keys ORDER BY tool",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get_as::<String>(0).unwrap(),
            "file_reservation_paths"
        );
        assert_eq!(rows[1].get_as::<String>(0).unwrap(), "send_message");
        expected[0]["id"] = JsonValue::from(5);
        expected[0]["project_id"] = JsonValue::from(1);
        expected[0]["agent_id"] = JsonValue::from(2);
        assert_eq!(
            serde_json::from_str::<JsonValue>(&rows[0].get_as::<String>(1).unwrap()).unwrap(),
            expected
        );
        assert_eq!(
            rows[0].get_as::<String>(2).unwrap(),
            "reservation-fingerprint"
        );
        assert_eq!(rows[0].get_as::<i64>(3).unwrap(), 1);
        assert_eq!(rows[0].get_as::<i64>(4).unwrap(), i64::MAX);
        let state = target
            .query_sync(
                "SELECT r.exclusive, r.reason, r.expires_ts, r.revision, l.released_ts \
                 FROM file_reservations r JOIN file_reservation_releases l ON l.reservation_id = r.id \
                 WHERE r.id = 5",
                &[],
            )
            .unwrap();
        assert_eq!(state[0].get_as::<i64>(0).unwrap(), 0);
        assert_eq!(state[0].get_as::<String>(1).unwrap(), "newer intent");
        assert_eq!(state[0].get_as::<i64>(2).unwrap(), 2000);
        assert_eq!(state[0].get_as::<i64>(3).unwrap(), 3);
        assert_eq!(state[0].get_as::<i64>(4).unwrap(), 77);
    }

    #[test]
    fn reservation_receipt_refuses_missing_or_coalesced_lease_mapping() {
        for (ids, coalesced) in [
            (HashMap::new(), HashSet::new()),
            (HashMap::from([(105, 5)]), HashSet::from([5])),
            (HashMap::from([(105, 5), (106, 5)]), HashSet::new()),
            (HashMap::from([(105, 99)]), HashSet::new()),
        ] {
            let (source, target, original) = reservation_mailboxes();
            record_reservation(
                &source,
                &serde_json::json!([original]).to_string(),
                "ambiguous",
                i64::MAX,
            );
            let error = restore_reservations(&source, &target, &ids, &coalesced).unwrap_err();
            assert!(is_refusal(&error), "{ids:?}, {coalesced:?}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn reservation_receipt_refuses_changed_immutable_identity_on_either_side() {
        for target_side in [false, true] {
            for mutation in [
                "UPDATE file_reservations SET path_pattern = 'different/**'",
                "UPDATE file_reservations SET created_ts = 43",
                "UPDATE agents SET name = 'DifferentOwner' WHERE name = 'RedFox'",
            ] {
                let (source, target, original) = reservation_mailboxes();
                record_reservation(
                    &source,
                    &serde_json::json!([original]).to_string(),
                    "changed",
                    i64::MAX,
                );
                if target_side { &target } else { &source }
                    .execute_raw(mutation)
                    .unwrap();
                let error = restore_reservations(
                    &source,
                    &target,
                    &HashMap::from([(105, 5)]),
                    &HashSet::new(),
                )
                .unwrap_err();
                assert!(
                    is_refusal(&error),
                    "target={target_side}, {mutation}: {error}"
                );
                assert!(
                    target
                        .query_sync("SELECT 1 FROM idempotency_keys", &[])
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn reservation_receipt_preserves_terminal_ledger_membership_not_timestamp_guessing() {
        for released in [0, -1, 77] {
            let (source, target, original) = reservation_mailboxes();
            record_reservation(
                &source,
                &serde_json::json!([original]).to_string(),
                "terminal",
                i64::MAX,
            );
            source
                .execute_sync(
                    "UPDATE file_reservation_releases SET released_ts = ?",
                    &[Value::BigInt(released)],
                )
                .unwrap();
            target
                .execute_raw("DELETE FROM file_reservation_releases")
                .unwrap();
            let error = restore_reservations(
                &source,
                &target,
                &HashMap::from([(105, 5)]),
                &HashSet::new(),
            )
            .unwrap_err();
            assert!(is_refusal(&error));
            assert!(
                error
                    .to_string()
                    .contains("terminal source lease became active")
            );
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty()
            );
            target
                .execute_raw("INSERT INTO file_reservation_releases VALUES (5, 0)")
                .unwrap();
            restore_reservations(
                &source,
                &target,
                &HashMap::from([(105, 5)]),
                &HashSet::new(),
            )
            .unwrap();
        }
    }

    #[test]
    fn reservation_receipt_refuses_revision_contradictions_but_admits_legacy_rows() {
        for target_side in [false, true] {
            for mutation in [
                "UPDATE file_reservations SET revision = 0",
                "UPDATE file_reservations SET revision = 1",
            ] {
                let (source, target, original) = reservation_mailboxes();
                record_reservation(
                    &source,
                    &serde_json::json!([original]).to_string(),
                    "revision",
                    i64::MAX,
                );
                if target_side { &target } else { &source }
                    .execute_raw(mutation)
                    .unwrap();
                let error = restore_reservations(
                    &source,
                    &target,
                    &HashMap::from([(105, 5)]),
                    &HashSet::new(),
                )
                .unwrap_err();
                assert!(error.to_string().contains("reservation revision"));
            }
        }
        let (source, target, mut original) = reservation_mailboxes();
        original.revision = 0;
        source
            .execute_raw("ALTER TABLE file_reservations DROP COLUMN revision")
            .unwrap();
        record_reservation(
            &source,
            &serde_json::json!([original]).to_string(),
            "legacy",
            i64::MAX,
        );
        restore_reservations(
            &source,
            &target,
            &HashMap::from([(105, 5)]),
            &HashSet::new(),
        )
        .unwrap();
        source
            .execute_raw(
                "CREATE TABLE mcp_agent_mail_migrations (id TEXT PRIMARY KEY); \
             INSERT INTO mcp_agent_mail_migrations VALUES ('v37_file_reservations_revision');",
            )
            .unwrap();
        let error = restore_reservations(
            &source,
            &target,
            &HashMap::from([(105, 5)]),
            &HashSet::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing revision column"));
    }

    #[test]
    fn reservation_empty_grant_pagination_needs_no_message_or_lease_schema() {
        let source = CanonicalDbConn::open_memory().unwrap();
        let (target, _) = mailbox(0, true);
        source
            .execute_raw(
                "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT); \
             INSERT INTO projects VALUES (101, 'mailbox', '/mailbox'); \
             CREATE TABLE idempotency_keys \
             (project_id INTEGER, tool TEXT, idempotency_key TEXT, payload_fingerprint TEXT, \
              result_json TEXT, created_ts INTEGER, expires_ts INTEGER, \
              PRIMARY KEY (project_id, tool, idempotency_key));",
            )
            .unwrap();
        for index in 0..=METADATA_BATCH_ROWS {
            record_reservation(&source, "[]", &format!("empty-{index:03}"), i64::MAX);
        }
        // An expired orphan is ignored before its payload or owner is decoded.
        record_reservation(&source, "not JSON", "expired", 1);
        restore_reservations(&source, &target, &HashMap::new(), &HashSet::new()).unwrap();
        let rows = target
            .query_sync(
                "SELECT COUNT(*) AS count FROM idempotency_keys \
             WHERE tool = 'file_reservation_paths' AND result_json = '[]'",
                &[],
            )
            .unwrap();
        assert_eq!(
            rows[0].get_named::<i64>("count").unwrap(),
            i64::try_from(METADATA_BATCH_ROWS + 1).unwrap()
        );
        source.execute_raw("UPDATE idempotency_keys SET expires_ts = 'invalid' WHERE idempotency_key = 'expired'").unwrap();
        assert!(is_refusal(
            &inspect_source(&source).err().expect("invalid expiry")
        ));
    }

    #[test]
    fn reservation_receipt_rejects_duplicate_identity_and_mixed_holders() {
        let (source, target, original) = reservation_mailboxes();
        let raw = serde_json::to_string(&original).unwrap();
        let duplicate = format!("[{{\"id\":105,{}}}]", &raw[1..raw.len() - 1]);
        let mut wrong_scope = serde_json::json!([original]);
        wrong_scope[0]["project_id"] = JsonValue::from(1);
        let mut mixed = serde_json::json!([original, original]);
        mixed[1]["agent_id"] = JsonValue::from(103);
        for raw in [duplicate, wrong_scope.to_string(), mixed.to_string()] {
            source.execute_raw("DELETE FROM idempotency_keys").unwrap();
            record_reservation(&source, &raw, "malformed", i64::MAX);
            let error = restore_reservations(
                &source,
                &target,
                &HashMap::from([(105, 5)]),
                &HashSet::new(),
            )
            .unwrap_err();
            assert!(is_refusal(&error), "{raw}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn missing_key_table_is_legacy_only_without_migration_authority() {
        let source = CanonicalDbConn::open_memory().unwrap();
        assert!(!inspect_source(&source).unwrap().has_live_claims);
        source
            .execute_raw(
                "CREATE TABLE mcp_agent_mail_migrations (id TEXT PRIMARY KEY); \
             INSERT INTO mcp_agent_mail_migrations VALUES ('v1_create_table_idempotency_keys');",
            )
            .unwrap();
        let error = inspect_source(&source)
            .err()
            .expect("missing authoritative table");
        assert!(is_refusal(&error));
        assert!(error.to_string().contains("migration ledger"));
    }

    #[test]
    fn legacy_topic_and_exact_archive_projection_preserve_frozen_response() {
        let (source, original) = mailbox(100, false);
        let (target, _) = mailbox(0, true);
        record(&source, &original, "legacy-topic", i64::MAX);
        target
            .execute_raw(
                "UPDATE messages SET body_md = 'original body' || char(10), \
             attachments = '[{\"path\":\"attachments/example.png\",\"type\":\"image\"}]'",
            )
            .unwrap();
        restore(&source, &target).unwrap();
        let result = target
            .query_sync("SELECT result_json FROM idempotency_keys", &[])
            .unwrap();
        let result: JsonValue =
            serde_json::from_str(&result[0].get_as::<String>(0).unwrap()).unwrap();
        let mut expected = serde_json::to_value(&original).unwrap();
        expected["id"] = JsonValue::from(4);
        expected["project_id"] = JsonValue::from(1);
        expected["sender_id"] = JsonValue::from(2);
        assert_eq!(result, expected);

        source
            .execute_raw(
                "CREATE TABLE mcp_agent_mail_migrations (id TEXT PRIMARY KEY); \
             INSERT INTO mcp_agent_mail_migrations VALUES ('v27_add_topic_to_messages');",
            )
            .unwrap();
        assert!(is_refusal(
            &inspect_source(&source).err().expect("missing modern topic")
        ));
    }

    #[test]
    fn altered_body_and_same_name_wrong_recipient_project_refuse_replay() {
        let (source, original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        record(&source, &original, "identity", i64::MAX);
        target
            .execute_raw("UPDATE messages SET body_md = 'original body'")
            .unwrap();
        let error = restore(&source, &target).unwrap_err();
        assert!(error.to_string().contains("immutable content"));
        target
            .execute_sync(
                "UPDATE messages SET body_md = ?",
                &[Value::Text(original.body_md.clone())],
            )
            .unwrap();
        target.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (9, 'other', '/other', 1); \
             UPDATE agents SET project_id = 9 WHERE name = 'BlueLake';",
        ).unwrap();
        let error = restore(&source, &target).unwrap_err();
        assert!(error.to_string().contains("recipient identity"));
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn malformed_expiry_and_oversized_metadata_refuse_instead_of_disappearing() {
        let (source, original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        record(&source, &original, "malformed", i64::MAX);
        source
            .execute_raw("UPDATE idempotency_keys SET expires_ts = 'not-a-timestamp'")
            .unwrap();
        assert!(is_refusal(
            &inspect_source(&source).err().expect("invalid expiry")
        ));
        source
            .execute_sync(
                "UPDATE idempotency_keys SET expires_ts = ?, payload_fingerprint = ?",
                &[Value::BigInt(i64::MAX), Value::Text("x".repeat(4097))],
            )
            .unwrap();
        let error = restore(&source, &target).unwrap_err();
        assert!(error.to_string().contains("oversized key/fingerprint"));
    }

    #[test]
    fn project_mailbox_only_receipt_keeps_shared_delivery_identity() {
        let (source, mut original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        original.recipients_json = r#"{"to":["project:mailbox"],"cc":[],"bcc":[]}"#.to_string();
        for (conn, offset) in [(&source, 100), (&target, 0)] {
            conn.execute_raw("DELETE FROM message_recipients").unwrap();
            conn.execute_sync(
                "UPDATE messages SET recipients_json = ?",
                &[Value::Text(original.recipients_json.clone())],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts) \
                 VALUES (?, ?, 'to', 42)",
                &[Value::BigInt(offset + 4), Value::BigInt(offset + 1)],
            ).unwrap();
        }
        record(&source, &original, "shared", i64::MAX);
        restore(&source, &target).unwrap();
        assert_eq!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn metadata_pagination_keeps_unicode_keys_and_expiry_boundary() {
        let (source, original) = mailbox(100, true);
        let (target, _) = mailbox(0, true);
        for number in 0..=METADATA_BATCH_ROWS {
            record(&source, &original, &format!("key-{number:03}"), 7);
        }
        record(&source, &original, &"🔑".repeat(255), 7);
        let recovery = SendClaimRecovery {
            has_live_claims: true,
            cutoff: 7,
            source_has_topic: true,
        };
        salvage_send_claims(
            &source,
            &target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
        .unwrap();
        let rows = target
            .query_sync(
                "SELECT COUNT(*) AS count, MIN(expires_ts) AS expiry FROM idempotency_keys",
                &[],
            )
            .unwrap();
        assert_eq!(
            rows[0].get_named::<i64>("count").unwrap(),
            i64::try_from(METADATA_BATCH_ROWS + 2).unwrap()
        );
        assert_eq!(rows[0].get_named::<i64>("expiry").unwrap(), 7);
    }

    #[test]
    fn reply_receipts_preserve_parent_identity_and_separate_send_key_namespace() {
        let (source, target, original) = reply_mailboxes();
        record_tool(&source, &original, "reply_message", "same-key", i64::MAX);
        let mut parent = stored_message(&source, 7, true).unwrap();
        parent.thread_id = Some("parent-thread".to_string());
        record(&source, &parent, "same-key", i64::MAX);

        restore_replies(&source, &target).unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts \
                 FROM idempotency_keys ORDER BY tool",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (row, tool, expected_id) in [
            (&rows[0], "reply_message", 4),
            (&rows[1], "send_message", 7),
        ] {
            assert_eq!(row.get_named::<String>("tool").unwrap(), tool);
            assert_eq!(
                row.get_named::<String>("idempotency_key").unwrap(),
                "same-key"
            );
            assert_eq!(
                row.get_named::<String>("payload_fingerprint").unwrap(),
                "opaque-fingerprint"
            );
            assert_eq!(row.get_named::<i64>("created_ts").unwrap(), 1);
            assert_eq!(row.get_named::<i64>("expires_ts").unwrap(), i64::MAX);
            let receipt: MessageRow =
                serde_json::from_str(&row.get_named::<String>("result_json").unwrap()).unwrap();
            assert_eq!(receipt.id, Some(expected_id));
            assert_eq!(receipt.project_id, 1);
            if tool == "reply_message" {
                assert_eq!(receipt.sender_id, 2);
                assert_eq!(receipt.thread_id, original.thread_id);
                assert_eq!(receipt.body_md, original.body_md);
            }
        }
        assert_eq!(reply_parent(&target, 4).unwrap(), 7);
        assert_eq!(
            target
                .query_sync("SELECT COUNT(*) AS count FROM messages", &[])
                .unwrap()[0]
                .get_named::<i64>("count")
                .unwrap(),
            2
        );
    }

    #[test]
    fn mailbox_reply_receipt_preserves_actor_and_exact_parent_through_salvage() {
        let (source, target, original) = reply_mailboxes();
        let mut saved = serde_json::to_value(&original).unwrap();
        saved["opaque_extension"] = serde_json::json!({"retained": true});
        record_mailbox_claim(
            &source,
            MAILBOX_REPLY_TOOL,
            "mailbox/v1/102/reply/opaque-key",
            &saved.to_string(),
            i64::MAX,
        );
        restore_replies(&source, &target).unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, idempotency_key, payload_fingerprint, result_json \
                 FROM idempotency_keys",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_named::<String>("tool").unwrap(),
            MAILBOX_REPLY_TOOL
        );
        assert_eq!(
            rows[0].get_named::<String>("idempotency_key").unwrap(),
            "mailbox/v1/2/reply/opaque-key"
        );
        assert_eq!(
            rows[0].get_named::<String>("payload_fingerprint").unwrap(),
            "mailbox-fingerprint"
        );
        saved["id"] = JsonValue::from(4);
        saved["project_id"] = JsonValue::from(1);
        saved["sender_id"] = JsonValue::from(2);
        let restored: JsonValue =
            serde_json::from_str(&rows[0].get_named::<String>("result_json").unwrap()).unwrap();
        assert_eq!(restored, saved);
        assert_eq!(reply_parent(&target, 4).unwrap(), 7);
    }

    #[test]
    fn mailbox_reply_recovery_refuses_retargeted_parent_or_replaced_actor() {
        for mutation in ["parent", "actor", "lineage", "expiry"] {
            let (source, target, original) = reply_mailboxes();
            record_mailbox_claim(
                &source,
                MAILBOX_REPLY_TOOL,
                "mailbox/v1/102/retry",
                &serde_json::to_string(&original).unwrap(),
                i64::MAX,
            );
            match mutation {
                "parent" => {
                    target
                        .execute_raw(
                            "UPDATE messages SET body_md = 'different parent' WHERE id = 7",
                        )
                        .unwrap();
                }
                "actor" => {
                    target
                        .execute_raw("UPDATE agents SET inception_ts = 2 WHERE id = 2")
                        .unwrap();
                }
                "lineage" => {
                    target
                        .execute_raw(
                            "UPDATE messages SET archive_metadata_json = '{}' WHERE id = 4",
                        )
                        .unwrap();
                }
                "expiry" => {
                    source
                        .execute_raw("UPDATE idempotency_keys SET expires_ts = 'unknown'")
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let error = restore_replies(&source, &target).unwrap_err();
            assert!(is_refusal(&error), "{mutation}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty(),
                "{mutation}: unsafe retry authority must not be restored"
            );
        }
        let (source, target, original) = reply_mailboxes();
        record_mailbox_claim(
            &source,
            MAILBOX_REPLY_TOOL,
            "mailbox/v1/102/remapped-parent",
            &serde_json::to_string(&original).unwrap(),
            i64::MAX,
        );
        let recovery = inspect_source(&source).unwrap();
        let error = salvage_send_claims(
            &source,
            &target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4), (7, 8)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("numeric request identity changed")
        );
    }

    #[test]
    fn reply_parent_remap_refuses_instead_of_retargeting_a_retry() {
        let (source, target, original) = reply_mailboxes();
        record_tool(
            &source,
            &original,
            "reply_message",
            "remapped-parent",
            i64::MAX,
        );
        target
            .execute_raw(
                "INSERT INTO messages \
                 (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, \
                  created_ts, recipients_json, attachments, archive_metadata_json) \
                 SELECT 8, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, \
                        created_ts, recipients_json, attachments, archive_metadata_json \
                 FROM messages WHERE id = 7; \
                 INSERT INTO message_recipients (message_id, agent_id, kind) \
                 SELECT 8, agent_id, kind FROM message_recipients WHERE message_id = 7; \
                 UPDATE messages SET archive_metadata_json = '{\"reply_to\":8}' WHERE id = 4;",
            )
            .unwrap();
        let recovery = inspect_source(&source).unwrap();
        assert!(recovery.has_live_claims);
        let error = salvage_send_claims(
            &source,
            &target,
            &HashMap::from([(101, 1)]),
            &HashMap::from([(102, 2), (103, 3)]),
            &HashMap::from([(104, 4), (7, 8)]),
            &HashMap::new(),
            &HashSet::new(),
            &recovery,
        )
        .unwrap_err();
        assert!(is_refusal(&error));
        assert!(
            error
                .to_string()
                .contains("numeric request identity changed")
        );
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn malformed_or_ambiguous_reply_lineage_refuses_before_claim_restore() {
        let mut invalid_metadata = vec![
            "{}".to_string(),
            "null".to_string(),
            "[]".to_string(),
            "{\"reply_to\":null}".to_string(),
            "{\"reply_to\":\"7\"}".to_string(),
            "{\"reply_to\":0}".to_string(),
            "{\"reply_to\":-7}".to_string(),
            "{\"reply_to\":7,\"reply_to\":8}".to_string(),
            "{\"reply_to\":7,\"unknown\":1}".to_string(),
        ];
        invalid_metadata.push(format!("{}{{\"reply_to\":7}}", " ".repeat(129)));
        for target_side in [false, true] {
            for metadata in &invalid_metadata {
                let (source, target, original) = reply_mailboxes();
                record_tool(&source, &original, "reply_message", "bad-lineage", i64::MAX);
                let (conn, message_id) = if target_side {
                    (&target, 4)
                } else {
                    (&source, 104)
                };
                conn.execute_sync(
                    "UPDATE messages SET archive_metadata_json = ? WHERE id = ?",
                    &[Value::Text(metadata.clone()), Value::BigInt(message_id)],
                )
                .unwrap();
                let error = restore_replies(&source, &target).unwrap_err();
                assert!(
                    is_refusal(&error),
                    "target={target_side}, metadata={metadata}: {error}"
                );
                assert!(
                    target
                        .query_sync("SELECT 1 FROM idempotency_keys", &[])
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn expired_reply_claims_are_ignored_but_invalid_expiry_refuses() {
        let (source, target, original) = reply_mailboxes();
        record_tool(&source, &original, "reply_message", "expired-reply", 1);
        source
            .execute_raw("UPDATE messages SET archive_metadata_json = '{}' WHERE id = 104")
            .unwrap();
        assert!(!inspect_source(&source).unwrap().has_live_claims);
        restore_replies(&source, &target).unwrap();
        assert!(
            target
                .query_sync("SELECT 1 FROM idempotency_keys", &[])
                .unwrap()
                .is_empty()
        );

        source
            .execute_raw(
                "UPDATE idempotency_keys SET expires_ts = 'unknown' WHERE tool = 'reply_message'",
            )
            .unwrap();
        let error = inspect_source(&source).err().expect("invalid reply expiry");
        assert!(is_refusal(&error));
    }

    #[test]
    fn message_claim_pagination_keeps_both_tool_namespaces() {
        let (source, target, original) = reply_mailboxes();
        let mut parent = stored_message(&source, 7, true).unwrap();
        parent.thread_id = Some("parent-thread".to_string());
        // More than one scanner page per tool, with keys shared across tools.
        for index in 0..130 {
            let key = format!("same-key-{index:03}");
            record_tool(&source, &original, "reply_message", &key, i64::MAX);
            record(&source, &parent, &key, i64::MAX);
        }
        restore_replies(&source, &target).unwrap();
        let rows = target
            .query_sync(
                "SELECT tool, COUNT(*) AS count FROM idempotency_keys GROUP BY tool ORDER BY tool",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (row, tool) in [(&rows[0], "reply_message"), (&rows[1], "send_message")] {
            assert_eq!(row.get_named::<String>("tool").unwrap(), tool);
            assert_eq!(row.get_named::<i64>("count").unwrap(), 130);
        }
    }

    #[test]
    fn reply_parent_reused_id_or_changed_lineage_refuses_the_merge() {
        for mutation in [
            "UPDATE messages SET body_md = 'unrelated parent at the same id' WHERE id = 7",
            "UPDATE messages SET archive_metadata_json = '{\"reply_to\":8}' WHERE id = 4",
            "UPDATE messages SET sender_id = 2 WHERE id = 7",
            "UPDATE message_recipients SET kind = 'bcc' WHERE message_id = 7",
            "UPDATE messages SET archive_metadata_json = '{\"reply_to\":4}' WHERE id = 4",
            "UPDATE messages SET archive_metadata_json = NULL WHERE id = 4",
            "UPDATE messages SET thread_id = NULL WHERE id = 4",
        ] {
            let (source, target, original) = reply_mailboxes();
            record_tool(
                &source,
                &original,
                "reply_message",
                "parent-identity",
                i64::MAX,
            );
            target.execute_raw(mutation).unwrap();
            let error = restore_replies(&source, &target).unwrap_err();
            assert!(is_refusal(&error), "{mutation}: {error}");
            assert!(
                target
                    .query_sync("SELECT 1 FROM idempotency_keys", &[])
                    .unwrap()
                    .is_empty(),
                "{mutation}"
            );
        }
    }
}
