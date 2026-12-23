//! Delivery facts for a selected conversation or outbox page. Keep the
//! project address in the recipient display and count individual obligations
//! without materializing a list of names.

use super::{MAX_IN_CLAUSE_ITEMS, VISIBLE_TO_VIEWER_SQL, project_mailbox_address};
use crate::{DbError, mail_explorer::ExplorerQuery, pool::SyncQuery};
use sqlmodel_core::Value;
use std::{collections::HashMap, sync::Arc};

#[derive(Debug)]
pub struct SharedRecipientSummary {
    pub recipient_count: i64,
    pub acked_count: i64,
    address: Arc<str>,
    cc: bool,
    direct_to: bool,
}

impl SharedRecipientSummary {
    /// Direct recipient views prefer primary recipients and use labelled
    /// CC/BCC only as a fallback. A primary project address also takes
    /// precedence over that fallback.
    pub fn add_address(&self, to: &mut Vec<String>) {
        if self.cc {
            to.push(format!("cc: {}", self.address));
        } else {
            if !self.direct_to {
                to.clear();
            }
            to.push(self.address.to_string());
        }
    }

    #[must_use]
    pub fn display_bytes(&self) -> usize {
        self.address.len() + if self.cc { 4 } else { 0 }
    }
}

/// Fetch shared receipt counts for the supplied message IDs in the caller's
/// read snapshot.
///
/// Direct recipients are excluded by the ordinary inbox
/// visibility predicate. A delivery with zero eligible agents still has a
/// real project address.
pub fn shared_recipient_summaries(
    conn: &impl SyncQuery,
    project_id: i64,
    ids: &[i64],
) -> Result<HashMap<i64, SharedRecipientSummary>, DbError> {
    let mut summaries = HashMap::new();
    if ids.is_empty() || !ExplorerQuery::shared_mailbox_schema_available(conn)? {
        return Ok(summaries);
    }
    let db_error = |error: sqlmodel_core::Error| DbError::Sqlite(error.to_string());
    let mut address: Option<Arc<str>> = None;
    for chunk in ids.chunks(MAX_IN_CLAUSE_ITEMS) {
        // Few messages are shared mail, and the join below reads the whole
        // mailbox whatever it is asked for (br-nk0bk).
        let shared = conn
            .query_sync(
                &format!(
                    "SELECT message_id FROM project_mailbox_deliveries WHERE message_id IN ({})",
                    vec!["?"; chunk.len()].join(",")
                ),
                &chunk.iter().copied().map(Value::BigInt).collect::<Vec<_>>(),
            )
            .map_err(db_error)?;
        let params = shared
            .iter()
            .map(|row| row.get_as::<i64>(0).map(Value::BigInt))
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        if params.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; params.len()].join(",");
        let sql = format!(
            "SELECT d.message_id, d.project_id, m.project_id AS message_project, d.kind, \
                    COUNT(viewer.id) AS eligible, COUNT(pr.ack_ts) AS acked, \
                    EXISTS(SELECT 1 FROM message_recipients direct_to \
                           WHERE direct_to.message_id = d.message_id AND direct_to.kind = 'to') AS direct_to \
             FROM project_mailbox_deliveries d \
             LEFT JOIN messages m ON m.id = d.message_id \
             LEFT JOIN agents viewer ON {VISIBLE_TO_VIEWER_SQL} \
             LEFT JOIN project_mailbox_receipts pr ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
             WHERE d.message_id IN ({placeholders}) GROUP BY d.message_id, d.project_id, m.project_id, d.kind"
        );
        for row in conn.query_sync(&sql, &params).map_err(db_error)? {
            let kind = row.get_named::<String>("kind").map_err(db_error)?;
            if row.get_named::<i64>("project_id").map_err(db_error)? != project_id
                || row.get_named::<i64>("message_project").map_err(db_error)? != project_id
                || !matches!(kind.as_str(), "to" | "cc")
            {
                return Err(DbError::Internal("invalid project mailbox delivery".into()));
            }
            let address = if let Some(address) = &address {
                Arc::clone(address)
            } else {
                let projects = conn
                    .query_sync(
                        "SELECT slug FROM projects WHERE id = ?",
                        &[Value::BigInt(project_id)],
                    )
                    .map_err(db_error)?;
                let slug = projects
                    .first()
                    .ok_or_else(|| DbError::not_found("Project", project_id.to_string()))?
                    .get_named::<String>("slug")
                    .map_err(db_error)?;
                if slug.trim().is_empty() {
                    return Err(DbError::Internal("empty project mailbox slug".into()));
                }
                Arc::clone(address.insert(Arc::from(project_mailbox_address(&slug))))
            };
            let id = row.get_named::<i64>("message_id").map_err(db_error)?;
            let summary = SharedRecipientSummary {
                recipient_count: row.get_named("eligible").map_err(db_error)?,
                acked_count: row.get_named("acked").map_err(db_error)?,
                address,
                cc: kind == "cc",
                direct_to: row.get_named::<i64>("direct_to").map_err(db_error)? != 0,
            };
            if summaries.insert(id, summary).is_some() {
                return Err(DbError::Internal(
                    "duplicate shared context delivery".into(),
                ));
            }
        }
    }
    Ok(summaries)
}
