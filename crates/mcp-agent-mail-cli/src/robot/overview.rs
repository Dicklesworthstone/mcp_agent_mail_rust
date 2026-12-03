//! Overview presentation and authenticated reads from the serving mailbox.
//!
//! Both daemon and cold fallback use the database crate's existing bounded
//! collector. Selecting a daemon snapshot never opens another local connection.

use super::{OutputFormat, OverviewProject, RobotEnvelope, format_output};
use crate::CliError;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::overview::{OverviewCounts, OverviewCountsSnapshot, OverviewSnapshot};
use serde::Serialize;

pub(super) fn build(conn: &DbConn) -> Result<Vec<OverviewProject>, CliError> {
    mcp_agent_mail_db::overview::build(conn).map_err(|error| CliError::Other(error.to_string()))
}

pub(super) fn render(
    projects: &[OverviewProject],
    counts: bool,
    format: OutputFormat,
) -> Result<String, CliError> {
    #[derive(Serialize)]
    struct Full<'a> {
        project_count: usize,
        projects: &'a [OverviewProject],
    }
    if counts {
        render_counts(&OverviewCounts::from(projects), format)
    } else {
        format_output(
            &RobotEnvelope::new(
                "robot overview",
                format,
                Full {
                    project_count: projects.len(),
                    projects,
                },
            ),
            format,
        )
    }
}

pub(super) fn render_counts(
    counts: &OverviewCounts,
    format: OutputFormat,
) -> Result<String, CliError> {
    format_output(
        &RobotEnvelope::new("robot overview", format, counts),
        format,
    )
}

pub(super) fn build_counts_output(conn: &DbConn, format: OutputFormat) -> Result<String, CliError> {
    let snapshot = mcp_agent_mail_db::overview::counts_snapshot_from_conn(conn)
        .map_err(|error| CliError::Other(error.to_string()))?;
    render_counts(&snapshot.counts, format)
}

fn counts_from_snapshot(payload: serde_json::Value) -> Result<OverviewCounts, CliError> {
    let snapshot: OverviewCountsSnapshot = serde_json::from_value(payload)
        .map_err(|_| CliError::Other("invalid server overview counts snapshot".to_string()))?;
    if snapshot.schema_version != 1
        || !snapshot.complete
        || snapshot.captured_ts <= 0
        || snapshot.counts.urgent > snapshot.counts.unread
        || (snapshot.counts.project_count == 0
            && (snapshot.counts.unread != 0
                || snapshot.counts.urgent != 0
                || snapshot.counts.ack_overdue != 0))
    {
        return Err(CliError::Other(
            "invalid or incomplete server overview counts snapshot".to_string(),
        ));
    }
    Ok(snapshot.counts)
}

pub(super) fn counts_via_server(config: &Config) -> Result<Option<OverviewCounts>, CliError> {
    crate::context::run_async(async {
        let Some(session) =
            crate::reservation_read::ServerResourceSession::for_local_mailbox(config).await?
        else {
            return Ok(None);
        };
        // An older daemon cannot prove completeness with its capped project
        // list. Negotiate before choosing authority; failures afterward stay
        // failures rather than triggering admission of another local reader.
        if !session.supports_overview_counts() {
            return Ok(None);
        }
        let payload = session.read("resource://projects?overview=counts").await?;
        let counts = counts_from_snapshot(payload)?;
        session.verify_local_mailbox(config).await?;
        Ok(Some(counts))
    })
}

fn full_from_snapshot(payload: serde_json::Value) -> Result<Vec<OverviewProject>, CliError> {
    let snapshot: OverviewSnapshot = serde_json::from_value(payload)
        .map_err(|_| CliError::Other("invalid server full overview snapshot".to_string()))?;
    snapshot
        .validate()
        .map_err(|error| CliError::Other(error.to_string()))?;
    // Transport identities prove ordering and uniqueness, but do not change
    // the established CLI output schema or conflate duplicate display labels.
    Ok(snapshot
        .projects
        .into_iter()
        .map(|row| row.summary)
        .collect())
}

pub(super) fn full_via_server(config: &Config) -> Result<Option<Vec<OverviewProject>>, CliError> {
    crate::context::run_async(async {
        let Some(session) =
            crate::reservation_read::ServerResourceSession::for_local_mailbox(config).await?
        else {
            return Ok(None);
        };
        if !session.supports_overview_snapshot() {
            return Ok(None);
        }
        let payload = session.read("resource://projects?overview=full").await?;
        let projects = full_from_snapshot(payload)?;
        session.verify_local_mailbox(config).await?;
        Ok(Some(projects))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reservation_read::tests::{TestReply, mailbox_payload, with_test_server};

    fn mailbox_with_counts(config: &Config) -> serde_json::Value {
        let mut payload = mailbox_payload(config);
        payload["overview_counts"] = mcp_agent_mail_db::overview::OVERVIEW_COUNTS_CAPABILITY.into();
        payload
    }

    fn mailbox_with_full_overview(config: &Config) -> serde_json::Value {
        let mut payload = mailbox_with_counts(config);
        payload["overview_snapshot"] =
            mcp_agent_mail_db::overview::OVERVIEW_SNAPSHOT_CAPABILITY.into();
        payload
    }

    fn native_overview_snapshots() -> (serde_json::Value, serde_json::Value) {
        let directory = tempfile::tempdir().unwrap();
        let conn = DbConn::open_file(directory.path().join("served.sqlite3").to_str().unwrap())
            .expect("real served database");
        for sql in [
            "CREATE TABLE projects(id INTEGER PRIMARY KEY,slug TEXT NOT NULL)",
            "CREATE TABLE agents(id INTEGER PRIMARY KEY,project_id INTEGER NOT NULL)",
            "CREATE TABLE messages(id INTEGER PRIMARY KEY,project_id INTEGER NOT NULL,importance TEXT,ack_required INTEGER,created_ts INTEGER)",
            "CREATE TABLE message_recipients(message_id INTEGER,read_ts INTEGER,ack_ts INTEGER)",
            "CREATE TABLE file_reservations(id INTEGER PRIMARY KEY,project_id INTEGER,created_ts INTEGER,expires_ts INTEGER)",
            "INSERT INTO projects VALUES(1,'alpha'),(2,'[unknown-project-77]')",
            "INSERT INTO agents VALUES(1,77)",
            "INSERT INTO messages VALUES(1,1,'high',1,1),(2,88,'normal',0,1)",
            "INSERT INTO message_recipients VALUES(1,NULL,NULL),(1,1,NULL)",
            "INSERT INTO file_reservations VALUES(1,99,0,9223372036854775807),(2,100,0,1)",
            "PRAGMA query_only = ON",
        ] {
            conn.execute_sync(sql, &[]).expect(sql);
        }
        let snapshot = mcp_agent_mail_db::overview::counts_snapshot_from_conn(&conn).unwrap();
        assert_eq!(
            snapshot.counts,
            OverviewCounts {
                project_count: 5,
                unread: 1,
                urgent: 1,
                ack_overdue: 2,
            }
        );
        let full = mcp_agent_mail_db::overview::full_snapshot_from_conn(&conn).unwrap();
        let summaries: Vec<_> = full
            .projects
            .iter()
            .map(|row| row.summary.clone())
            .collect();
        assert_eq!(
            summaries,
            mcp_agent_mail_db::overview::build(&conn).unwrap()
        );
        (
            serde_json::to_value(snapshot).unwrap(),
            serde_json::to_value(full).unwrap(),
        )
    }

    fn overview_args() -> crate::robot::RobotArgs {
        crate::robot::RobotArgs {
            format: Some(OutputFormat::Json),
            json: true,
            project: Some("does-not-narrow-global-overview".into()),
            agent: Some("UnrelatedAgent".into()),
            command: crate::robot::RobotSubcommand::Overview { counts: true },
        }
    }

    #[test]
    fn robot_overview_entry_point_uses_daemon_before_local_admission() {
        let (snapshot, _) = native_overview_snapshots();
        let (result, requests) = with_test_server(
            |config| {
                vec![
                    TestReply::Resource(mailbox_with_counts(config)),
                    TestReply::Resource(snapshot),
                    TestReply::Resource(mailbox_with_counts(config)),
                ]
            },
            |_| crate::robot::handle_robot(overview_args()),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0]["params"]["uri"],
            "resource://config/environment"
        );
        assert_eq!(
            requests[1]["params"]["uri"],
            "resource://projects?overview=counts"
        );
        assert_eq!(
            requests[2]["params"]["uri"],
            "resource://config/environment"
        );
        // The shared HTTP harness also proves the configured local DB,
        // archive, sidecars and lock files were never created by this command.
    }

    #[test]
    fn robot_overview_negotiates_support_before_selecting_authority() {
        for fault in [
            "missing",
            "future",
            "other_mailbox",
            "malformed",
            "authentication",
            "unavailable",
        ] {
            let (result, requests) = with_test_server(
                |config| {
                    if matches!(fault, "authentication" | "unavailable") {
                        return vec![TestReply::Raw(
                            if fault == "authentication" { 401 } else { 503 },
                            serde_json::json!({"error":"unavailable"}),
                        )];
                    }
                    let mut payload = mailbox_with_counts(config);
                    match fault {
                        "missing" => {
                            payload.as_object_mut().unwrap().remove("overview_counts");
                        }
                        "future" => payload["overview_counts"] = "counts_v2".into(),
                        "other_mailbox" => payload["storage_root"] = "/another-mailbox".into(),
                        "malformed" => payload["overview_counts"] = true.into(),
                        _ => unreachable!(),
                    }
                    vec![TestReply::Resource(payload)]
                },
                counts_via_server,
            );
            if matches!(fault, "malformed" | "authentication") {
                assert!(result.is_err(), "{fault} must fail closed");
            } else {
                assert!(result.unwrap().is_none(), "{fault} permits cold fallback");
            }
            assert_eq!(requests.len(), 1);
        }
    }

    #[test]
    fn robot_full_overview_entry_point_preserves_schema_without_local_admission() {
        let (_, snapshot) = native_overview_snapshots();
        let projects = full_from_snapshot(snapshot.clone()).unwrap();
        let output: serde_json::Value =
            serde_json::from_str(&render(&projects, false, OutputFormat::Json).unwrap()).unwrap();
        assert_eq!(output["_meta"]["command"], "robot overview");
        assert_eq!(output["project_count"], 5);
        assert_eq!(output["projects"], serde_json::to_value(&projects).unwrap());
        assert!(
            output["projects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row.get("project_id").is_none())
        );
        assert_eq!(
            projects
                .iter()
                .filter(|row| row.slug == "[unknown-project-77]")
                .count(),
            2
        );
        for format in [OutputFormat::Json, OutputFormat::Toon] {
            let (result, requests) = with_test_server(
                |config| {
                    vec![
                        TestReply::Resource(mailbox_with_full_overview(config)),
                        TestReply::Resource(snapshot.clone()),
                        TestReply::Resource(mailbox_with_full_overview(config)),
                    ]
                },
                |_| {
                    let mut args = overview_args();
                    args.command = crate::robot::RobotSubcommand::Overview { counts: false };
                    args.format = Some(format);
                    crate::robot::handle_robot(args)
                },
            );
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(requests.len(), 3);
            assert_eq!(
                requests[1]["params"]["uri"],
                "resource://projects?overview=full"
            );
        }
    }

    #[test]
    fn robot_full_overview_requires_its_own_negotiated_capability() {
        for fault in ["missing", "future", "malformed"] {
            let (result, requests) = with_test_server(
                |config| {
                    let mut payload = mailbox_with_counts(config);
                    match fault {
                        "future" => payload["overview_snapshot"] = "overview_v2".into(),
                        "malformed" => payload["overview_snapshot"] = true.into(),
                        _ => (),
                    }
                    vec![TestReply::Resource(payload)]
                },
                full_via_server,
            );
            if fault == "malformed" {
                assert!(result.is_err());
            } else {
                assert!(
                    result.unwrap().is_none(),
                    "counts capability cannot prove full support"
                );
            }
            assert_eq!(requests.len(), 1);
        }
    }

    fn full_snapshot_fault(fault: &str) -> serde_json::Value {
        let mut snapshot = serde_json::json!({
            "schema_version":1,"complete":true,"captured_ts":1,"project_count":2,
            "projects":[
                {"project_id":1,"summary":{"slug":"alpha","unread":1,"urgent":1,"ack_overdue":2,"reservations":3}},
                {"project_id":2,"summary":{"slug":"beta","unread":0,"urgent":0,"ack_overdue":0,"reservations":0}}
            ]
        });
        match fault {
            "partial" => snapshot["complete"] = false.into(),
            "version" => snapshot["schema_version"] = 2.into(),
            "time" => snapshot["captured_ts"] = 0.into(),
            "count" => snapshot["project_count"] = 3.into(),
            "duplicate_id" => snapshot["projects"][1]["project_id"] = 1.into(),
            "missing_id" => {
                snapshot["projects"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("project_id");
            }
            "order" => snapshot["projects"].as_array_mut().unwrap().swap(0, 1),
            "negative" => snapshot["projects"][0]["summary"]["reservations"] = (-1).into(),
            "urgent" => snapshot["projects"][0]["summary"]["urgent"] = 2.into(),
            _ => (),
        }
        snapshot
    }

    #[test]
    fn robot_full_overview_selected_failures_never_reopen_the_local_mailbox() {
        for fault in [
            "partial",
            "version",
            "time",
            "count",
            "duplicate_id",
            "missing_id",
            "order",
            "negative",
            "urgent",
            "capacity",
            "unavailable",
            "mailbox_changed",
            "capability_changed",
        ] {
            let (result, requests) = with_test_server(
                |config| {
                    let mut replies = vec![TestReply::Resource(mailbox_with_full_overview(config))];
                    if matches!(fault, "capacity" | "unavailable") {
                        replies.push(if fault == "capacity" {
                            TestReply::Raw(200, serde_json::json!({"jsonrpc":"2.0", "error":{
                                "code":-32602,"message":"complete overview exceeds the snapshot limit; use --counts"
                            }}))
                        } else {
                            TestReply::Raw(503, serde_json::json!({"error":"offline"}))
                        });
                        return replies;
                    }
                    replies.push(TestReply::Resource(full_snapshot_fault(fault)));
                    if fault.ends_with("changed") {
                        let mut mailbox = mailbox_with_full_overview(config);
                        if fault == "mailbox_changed" {
                            mailbox["storage_root"] = "/replaced-mailbox".into();
                        } else {
                            mailbox.as_object_mut().unwrap().remove("overview_snapshot");
                        }
                        replies.push(TestReply::Resource(mailbox));
                    }
                    replies
                },
                |_| {
                    let mut args = overview_args();
                    args.command = crate::robot::RobotSubcommand::Overview { counts: false };
                    crate::robot::handle_robot(args)
                },
            );
            assert!(result.is_err(), "{fault} must remain a daemon error");
            assert_eq!(
                requests.len(),
                if fault.ends_with("changed") { 3 } else { 2 }
            );
        }
    }

    #[test]
    fn robot_overview_selected_authority_failures_never_open_local_files() {
        for fault in [
            "partial",
            "version",
            "time",
            "missing",
            "negative",
            "urgent",
            "empty",
            "unavailable",
            "mailbox_changed",
            "capability_changed",
        ] {
            let mut snapshot = serde_json::json!({
                "schema_version":1,"complete":true,"captured_ts":1,
                "counts":{"project_count":1,"unread":1,"urgent":1,"ack_overdue":2}
            });
            let (result, requests) = with_test_server(
                |config| {
                    let mut replies = vec![TestReply::Resource(mailbox_with_counts(config))];
                    match fault {
                        "partial" => snapshot["complete"] = false.into(),
                        "version" => snapshot["schema_version"] = 2.into(),
                        "time" => snapshot["captured_ts"] = 0.into(),
                        "missing" => {
                            snapshot["counts"]
                                .as_object_mut()
                                .unwrap()
                                .remove("ack_overdue");
                        }
                        "negative" => snapshot["counts"]["unread"] = (-1).into(),
                        "urgent" => snapshot["counts"]["urgent"] = 2.into(),
                        "empty" => snapshot["counts"]["project_count"] = 0.into(),
                        "unavailable" => {
                            replies
                                .push(TestReply::Raw(503, serde_json::json!({"error":"offline"})));
                            return replies;
                        }
                        _ => (),
                    }
                    replies.push(TestReply::Resource(snapshot));
                    if matches!(fault, "mailbox_changed" | "capability_changed") {
                        let mut mailbox = mailbox_with_counts(config);
                        if fault == "mailbox_changed" {
                            mailbox["storage_root"] = "/replaced-mailbox".into();
                        } else {
                            mailbox.as_object_mut().unwrap().remove("overview_counts");
                        }
                        replies.push(TestReply::Resource(mailbox));
                    }
                    replies
                },
                |_| crate::robot::handle_robot(overview_args()),
            );
            assert!(result.is_err(), "{fault} must remain a daemon failure");
            assert_eq!(
                requests.len(),
                if fault.ends_with("changed") { 3 } else { 2 }
            );
        }
    }

    #[test]
    fn live_overview_renderer_preserves_counts_and_full_envelopes() {
        let rows = vec![
            OverviewProject {
                slug: "alpha".into(),
                unread: 3,
                urgent: 2,
                ack_overdue: 1,
                reservations: 4,
            },
            OverviewProject {
                slug: "empty".into(),
                unread: 0,
                urgent: 0,
                ack_overdue: 0,
                reservations: 0,
            },
        ];
        let counts: serde_json::Value =
            serde_json::from_str(&render(&rows, true, OutputFormat::Json).expect("counts"))
                .expect("counts JSON");
        let full: serde_json::Value =
            serde_json::from_str(&render(&rows, false, OutputFormat::Json).expect("full"))
                .expect("full JSON");
        assert_eq!(counts["_meta"]["command"], "robot overview");
        assert_eq!(counts["project_count"], 2);
        assert_eq!(counts["unread"], 3);
        assert_eq!(counts["urgent"], 2);
        assert_eq!(counts["ack_overdue"], 1);
        assert!(counts.get("projects").is_none());
        assert!(counts.get("reservations").is_none());
        assert_eq!(full["project_count"], 2);
        assert_eq!(full["projects"], serde_json::to_value(&rows).unwrap());
        assert!(
            !render(&rows, true, OutputFormat::Toon)
                .expect("TOON counts")
                .is_empty()
        );
        let empty: serde_json::Value =
            serde_json::from_str(&render(&[], true, OutputFormat::Json).expect("empty"))
                .expect("empty JSON");
        assert_eq!(empty["project_count"], 0);
        assert_eq!(empty["unread"], 0);
        assert_eq!(empty["urgent"], 0);
        assert_eq!(empty["ack_overdue"], 0);
    }
}
