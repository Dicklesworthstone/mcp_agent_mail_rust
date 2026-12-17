"""Negative controls for the transport inspector, using real Git objects and SQLite."""

from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import unittest

from scripts.check_stdio_mailbox import (
    CONTACT, LEASE, call_suppressed, check_ids, check_inbox, check_initial_state, check_tooling,
    check_public_receipt, check_scan_progress, contains_credential, empty_recovery_state, inspect_signals, inspect_store,
    inventory, read_catalog,
    record_startup, rpc_result, select_command, stdio_exchange, supports_suppression, unread_projection_matches,
    uses_http, verify_omission, verify_sql_state,
)


class ToolingInspectorTests(unittest.TestCase):
    def test_rpc_result_rejects_ambiguous_ids_and_never_records_error_payloads(self):
        sentinel = secrets.token_hex(16)
        report = {}
        response = {"jsonrpc": "2.0", "id": 1, "result": {"private": sentinel}}
        self.assertEqual(rpc_result(response, 1, "fetch_inbox", report), response["result"])
        self.assertEqual(report, {})
        for malformed in (None, [], dict(response, id=True), dict(response, id=1.0),
                          dict(response, id=2), dict(response, result=None),
                          dict(response, jsonrpc="1.0"), dict(response, error=None),
                          dict(response, error={"code": sentinel, "message": sentinel})):
            with self.assertRaisesRegex(AssertionError, "^fetch_inbox failed$"):
                rpc_result(malformed, 1, "fetch_inbox", report)
            self.assertNotIn(sentinel, json.dumps(report))
        error = {"code": -32603, "message": "deadline " + sentinel,
                 "data": {"registration_token": sentinel, "reason": "database_initializing"}}
        with self.assertRaisesRegex(AssertionError, "^fetch_inbox failed$"):
            rpc_result({"jsonrpc": "2.0", "id": 1, "error": error}, 1, "fetch_inbox", report)
        self.assertEqual(report, {"rpc_error_code": -32603,
                                  "rpc_error_signals": ["deadline", "database_initializing"]})

    def test_same_version_wrong_operation_or_schema_refuses_before_registration(self):
        dispatched = []

        def call(tool, **args):
            dispatched.append((tool, args))

        def build(option):
            return {"version": "0.3.41", "tools": [
                {"name": name, "inputSchema": {"properties": properties}}
                for name, properties in [
                    ("create_agent_identity", {"return_registration_token": {"type": "boolean"}}),
                    ("register_agent", option),
                ]
            ]}

        for spec in [None, {}, {"type": "string"}, {"type": ["boolean", "string"]},
                     {"type": "boolean", "enum": [True]}, {"type": "boolean", "const": True}]:
            props = {} if spec is None else {"return_registration_token": spec}
            page = build(props)
            catalog = read_catalog(lambda _: page)
            self.assertTrue(supports_suppression(catalog, "create_agent_identity"))
            for name in ("register_agent", "macro_start_session"):
                with self.assertRaisesRegex(AssertionError, "suppression unavailable"):
                    call_suppressed(call, catalog, name, program="codex-cli")
            self.assertFalse(dispatched)
        page = build({"return_registration_token": {"type": ["boolean", "null"]}})
        call_suppressed(call, read_catalog(lambda _: page), "register_agent", program="codex-cli")
        self.assertEqual(dispatched, [("register_agent", {"program": "codex-cli",
                                                          "return_registration_token": False})])

    def test_catalog_rejects_cycles_and_duplicate_tool_names(self):
        def page(name, cursor):
            return {"tools": [{"name": name, "inputSchema": {}}], "nextCursor": cursor}

        for last, failure in [(page("two", "a"), "pagination"), (page("one", None), "duplicate")]:
            pages = iter([page("one", "a"), last])
            with self.assertRaisesRegex(AssertionError, failure):
                read_catalog(lambda *args, **kwargs: next(pages))

    def test_catalog_does_not_treat_a_malformed_cursor_as_the_last_page(self):
        tool = {"name": "register_agent", "inputSchema": {"properties": {}}}
        for cursor in (False, 0, "", [], {}):
            with self.subTest(cursor=cursor), self.assertRaisesRegex(AssertionError, "pagination"):
                read_catalog(lambda _: {"tools": [tool], "nextCursor": cursor})
        for schema in (None, [], {"properties": "invalid"}):
            with self.subTest(schema=schema), self.assertRaisesRegex(AssertionError, "input schema"):
                read_catalog(lambda _: {"tools": [dict(tool, inputSchema=schema)]})

    def test_unread_projection_distinguishes_projects_and_exact_integer_counts(self):
        omitted = [{"name": name} for name in ("GreenLake", "RedStone")]
        counted = [dict(omitted[0], unread_count=0), dict(omitted[1], unread_count=1)]
        self.assertTrue(unread_projection_matches(counted[::-1], omitted, 1))
        self.assertFalse(unread_projection_matches(counted, omitted, 2))
        self.assertFalse(unread_projection_matches(counted + counted[:1], omitted, 1))
        self.assertFalse(unread_projection_matches(counted, omitted + omitted[:1], 1))
        self.assertFalse(unread_projection_matches(counted, counted, 1))
        for invalid in (True, 1.0, -1, "1", None):
            rows = [counted[0], dict(omitted[1], unread_count=invalid)]
            self.assertFalse(unread_projection_matches(rows, omitted, 1))

    def setUp(self):
        row = dict(name="ensure_project", calls=1, latency={"is_slow": True})
        self.resources = {
            "directory": dict(clusters=[dict(name="Setup", tools=[
                dict(name="ensure_project", related=[])])], playbooks=[]),
            "metrics": dict(tools=[dict(name="ensure_project", calls=1)]),
            "metrics_core": dict(health_level="green", read_cache=dict(entry_counts=dict(inbox_stats=0))),
            "diagnostics": dict(tools_detail=[row], slow_tools=[row]),
        }
        self.report = {}

    def inspect(self):
        def request(method, *, uri):
            self.assertEqual(method, "resources/read")
            data = self.resources[uri.removeprefix("resource://tooling/")]
            return {"contents": [{"text": json.dumps(data)}]}

        check_tooling(request, {"ensure_project": {}}, self.report)

    def test_missing_detail_or_slow_sample_fails(self):
        self.inspect()
        self.assertEqual(self.report["tooling"]["project_calls"], 1)
        diagnostics = self.resources["diagnostics"]
        diagnostics["slow_tools"] = []
        with self.assertRaisesRegex(AssertionError, "slow tools"):
            self.inspect()
        diagnostics["tools_detail"] = []
        with self.assertRaisesRegex(AssertionError, "called tools"):
            self.inspect()

    def test_malformed_telemetry_stays_out_of_report(self):
        core = self.resources["metrics_core"]
        core["health_level"] = {"registration_token": secrets.token_hex(16)}
        with self.assertRaisesRegex(AssertionError, "core metrics"):
            self.inspect()
        self.assertEqual(self.report, {})
        core["health_level"] = "green"
        core["read_cache"]["entry_counts"]["inbox_stats"] = True
        with self.assertRaisesRegex(AssertionError, "core metrics"):
            self.inspect()
        core["read_cache"]["entry_counts"]["inbox_stats"] = 0
        self.resources["metrics"]["tools"][0]["calls"] = True
        with self.assertRaisesRegex(AssertionError, "tool counter"):
            self.inspect()
        self.assertEqual(self.report, {})

    def test_unavailable_recommendations_fail(self):
        directory = self.resources["directory"]
        tool = directory["clusters"][0]["tools"][0]
        tool["related"] = ["hidden"]
        with self.assertRaisesRegex(AssertionError, "unavailable tool"):
            self.inspect()
        tool["related"] = []
        directory["playbooks"] = [{"sequence": ["ensure_project", "hidden"]}]
        with self.assertRaisesRegex(AssertionError, "incomplete workflow"):
            self.inspect()


class MailboxInspectorTests(unittest.TestCase):
    def setUp(self):
        self.home = Path(tempfile.mkdtemp(prefix="am-inspector-")).resolve()
        self.project = self.home / "alpha"
        self.root = self.home / "private"
        self.directory = self.root / "projects" / "alpha"
        self.directory.mkdir(parents=True)
        self.env = dict(HOME=str(self.home), PATH=os.environ["PATH"], GIT_CONFIG_NOSYSTEM="1")
        self.git("init", "-q", "-b", "main")
        self.write("project.json", dict(slug="alpha", human_key=str(self.project)))

    def test_signals_reject_content_and_equal_count_identity_swaps(self):
        path = self.root / "signals/projects/alpha/agents/RedStone.signal"
        path.parent.mkdir(parents=True)
        value = dict(agent="RedStone", project="alpha", message_id=1, timestamp="2026-12-17T00:00:00Z")
        expected = {("alpha", "RedStone"): 1}
        path.write_text(json.dumps(value))
        inspect_signals(self.home, self.root, expected, False)
        for patch in (dict(agent="PurpleCat"), dict(project="beta"), dict(message_id=True),
                      dict(message_id=2), dict(message=dict(subject="private")), dict(body_md="private")):
            path.write_text(json.dumps(dict(value, **patch)))
            with self.assertRaises(AssertionError):
                inspect_signals(self.home, self.root, expected, False)
        with self.assertRaises(AssertionError):
            inspect_signals(self.home, self.root, {}, False)

    def test_public_receipts_exclude_blind_copies_and_bind_real_signal_path(self):
        path = self.root / "signals/projects/alpha/agents/RedStone.signal"
        event = dict(delivery_route="filesystem_signal", observed_at="2026-12-17T00:00:00Z",
                     signal_path_digest=hashlib.sha256(str(path).encode()).hexdigest())
        base = dict(persisted=True, acknowledged=False, acknowledged_at=None)
        to = dict(base, recipient="RedStone", kind="to", signaled=True, signal_receipts=[event])
        cc = dict(base, recipient="BlueBear", kind="cc", signaled=False, signal_receipts=[])
        receipt = dict(message_id=1, persisted=True, recipients=[cc, to])
        check_public_receipt(receipt, self.root, "alpha", 1, {"RedStone"})
        with self.assertRaises(AssertionError):
            check_public_receipt(receipt, self.root, "beta", 1, {"RedStone"})
        for rows in ([to, cc, dict(cc, kind="bcc", recipient="PurpleCat")], [to, to],
                     [cc, dict(to, signal_receipts=[])], [to, dict(cc, signaled=True)],
                     [cc, dict(to, acknowledged=True, acknowledged_at="now")]):
            with self.assertRaises(AssertionError):
                check_public_receipt(dict(receipt, recipients=rows), self.root, "alpha", 1, {"RedStone"})

    def git(self, *args):
        subprocess.run(
            ["git", "-C", self.root, "-c", "user.email=inspector@example.invalid",
             "-c", "user.name=Inspector", *args],
            env=self.env, check=True, capture_output=True, timeout=30,
        )

    def write(self, suffix, data):
        path = self.directory / suffix
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data))

    def publish(self):
        self.git("add", "projects")
        self.git("commit", "-qm", "synthetic inspector fixture")

    def inspect(self):
        report = {}
        inspect_store(self.home, self.root, self.project, "alpha", 7, self.env, report)
        return report

    def test_project_metadata_alone_does_not_establish_isolation(self):
        self.publish()
        with self.assertRaisesRegex(AssertionError, "database outside"):
            self.inspect()

    def test_closed_stdio_peer_still_records_refusal_and_reaps_process(self):
        # The reply synchronizes the second write with an already closed pipe.
        program = """
import os, sys
sys.stdin.readline()
os.close(0)
print("permission denied", file=sys.stderr)
print('{"id": 1}', flush=True)
sys.exit(int(sys.argv[1]))
"""
        for code in (1, 0):
            report = {"case": "permission"}
            command = [sys.executable, "-B", "-c", program, str(code)]
            with self.assertRaises(AssertionError if code else BrokenPipeError) as failure:
                with stdio_exchange(command, self.home, self.env, report) as exchange:
                    reply = exchange({"method": "ping", "id": 1})
                    exchange({"method": "ping", "id": 2})
            self.assertEqual(reply, {"id": 1})
            if code:
                self.assertEqual(str(failure.exception), "stdio exit 1")
            self.assertEqual(report["exits"], [code])
            self.assertTrue(report["diagnosed"])

    def test_precreated_parent_invalidates_first_use_even_without_database(self):
        root = self.home / "data/mcp-agent-mail/git_mailbox_repo"
        check_initial_state(self.home, root, True, {})
        root.parent.mkdir(parents=True)
        with self.assertRaisesRegex(AssertionError, "already contains"):
            check_initial_state(self.home, root, True, {})
        root.mkdir()
        check_initial_state(self.home, root, False, {})
        with self.assertRaisesRegex(AssertionError, "already contains"):
            check_initial_state(self.home, root, True, {})

    def test_diagnostics_flag_false_repair_advice_without_logging_private_values(self):
        report = {"case": "permission"}
        sentinel = secrets.token_hex(16)
        record_startup(report, b'INFO startup_phase_finished \x1b[3mphase\x1b[0m="database"\n'
                       b'Permission denied. Phase: corrupt_no_lock\n'
                       b'Run am doctor repair --yes\n' + sentinel.encode())
        self.assertTrue(report["diagnosed"])
        self.assertTrue(report["reported_corruption"])
        self.assertTrue(report["unsafe_advice"])
        self.assertEqual(report["phases"], [["database"]])
        self.assertEqual(report["console_signals"], [["permission denied", "corrupt_no_lock"]])
        self.assertNotIn(sentinel, json.dumps(report))

    def test_scan_progress_requires_distinct_complete_laps_before_and_after_release(self):
        report = {"case": "escalation"}
        sentinel = secrets.token_hex(16)
        sample = (b'event="ack_escalation_deferred"\n' * 4 + b'event="quota_exceeded"\n' * 2
                  + sentinel.encode() + b'\n')
        for cutoff, scanned, consumed, pending in (
                (1, 4, 1, "true"), (1, 3, 3, "false"), (6, 4, 4, "false"), (11, 2, 2, "false")):
            sample += (f'event="ack_ttl_page" overdue_before_us={cutoff * 1_000_000} '
                       f'scanned={scanned} consumed={consumed} lap_incomplete={pending}\n').encode()
        record_startup(report, sample)
        self.assertNotIn(sentinel, json.dumps(report))
        check_scan_progress(report, 10_000_000)
        pages = report["pages"]
        for bad in (pages[:-1], pages[1:], [*pages[:2], *pages[:2], pages[-1]],
                    [pages[0], dict(pages[1], cutoff_us=2), *pages[2:]]):
            with self.assertRaises(AssertionError):
                check_scan_progress(dict(report, pages=bad), 10_000_000)

    def test_transport_names_match_both_binary_entrypoints(self):
        for cli in (["am", "serve-http"], ["mcp-agent-mail", "serve"]):
            self.assertTrue(uses_http(cli))
        for cli in (["am", "serve-stdio"], ["mcp-agent-mail"]):
            self.assertFalse(uses_http(cli))

    def test_rejects_executable_outside_trusted_search_path_and_extra_flags(self):
        other = self.home / "am"
        other.symlink_to("/bin/true")
        for command in ([str(other), "serve-stdio"], [str(other), "serve-stdio", "--help"],
                        [str(other), "serve-http"], [str(other), "serve-http", "--no-auth"],
                        ["am", "serve-stdio"], ["am", "serve-http"]):
            with self.subTest(command=command), self.assertRaises(SystemExit):
                select_command(command)

    def populate(self, inbox_id=7):
        with closing(sqlite3.connect(self.root / "storage.sqlite3")) as conn:
            conn.executescript("""
                CREATE TABLE projects(slug TEXT, human_key TEXT);
                CREATE TABLE agents(id INTEGER, name TEXT);
                INSERT INTO agents VALUES (1,'GreenLake'), (2,'RedStone');
                CREATE TABLE messages(id INTEGER, sender_id INTEGER, subject TEXT, body_md TEXT);
                INSERT INTO messages VALUES (7,1,'Citrine','Synthetic delivery');
                CREATE TABLE message_recipients(message_id INTEGER, agent_id INTEGER);
                INSERT INTO message_recipients VALUES (7,2);
            """)
            conn.execute("INSERT INTO projects VALUES ('alpha',?)", (str(self.project),))
            conn.commit()
        for name in ("GreenLake", "RedStone"):
            self.write(f"agents/{name}/profile.json", dict(name=name))
        for folder in ("messages", "agents/GreenLake/outbox", "agents/RedStone/inbox"):
            path = self.directory / folder / "2026/12/synthetic__7.md"
            path.parent.mkdir(parents=True)
            header = {"id": inbox_id if folder.endswith("/inbox") else 7,
                      "project": str(self.project), "project_slug": "alpha",
                      "subject": "Citrine", "from": "GreenLake", "to": ["RedStone"]}
            path.write_text("---json\n" + json.dumps(header) + "\n---\n\nSynthetic delivery")
        self.publish()

    def test_exact_delivery_at_head(self):
        self.populate()
        result = self.inspect()
        self.assertEqual(result["archives"], ["private"])
        self.assertTrue(result["commit"])

    def test_equal_count_inbox_substitution_fails(self):
        self.populate(inbox_id=8)
        with self.assertRaisesRegex(AssertionError, "incorrect committed agents/RedStone/inbox"):
            self.inspect()

    def test_non_integer_inbox_id_fails_before_comparison(self):
        self.populate(inbox_id=7.0)
        with self.assertRaisesRegex(AssertionError, "invalid message ID"):
            self.inspect()

    def test_equal_count_duplicate_records_both_differences(self):
        report = {}
        with self.assertRaisesRegex(AssertionError, "reopened message IDs differ"):
            check_ids(report, "reopened", [7, 7], [7, 8])
        self.assertEqual(report["differences"]["reopened"], {"missing": [8], "extra": [7]})

    def test_restart_records_delivery_without_a_lease_and_rejects_invalid_ids(self):
        report = {"message_id": 1}
        inbox = [{"id": 1, "body_md": "Synthetic delivery"}]

        def reopen():
            check_inbox(lambda *args, **kwargs: inbox, "sample", 1, report, "reopened")

        reopen()
        self.assertEqual(report["ids"]["reopened_delivery"], [1])
        inbox[0]["id"] = 8
        with self.assertRaisesRegex(AssertionError, "message IDs differ"):
            reopen()
        self.assertEqual(report["differences"]["reopened_delivery"], {"missing": [1], "extra": [8]})
        for invalid in (True, 1.0, 0, -1, "private response", None):
            inbox[0]["id"] = invalid
            with self.assertRaisesRegex(AssertionError, "invalid message ID"):
                reopen()
            self.assertEqual(report["ids"]["reopened_delivery"], [8])

    def test_unknown_database_filename_cannot_hide_split_storage(self):
        self.populate()
        with closing(sqlite3.connect(self.home / "elsewhere")) as conn:
            conn.execute("CREATE TABLE projects(id INTEGER)")
        report = {}
        with self.assertRaisesRegex(AssertionError, "unexpected SQLite store"):
            inventory(self.home, self.root, report)
        self.assertEqual(report["sqlite_files"], ["elsewhere", "private/storage.sqlite3"])

    def test_search_index_outside_authorized_root_fails(self):
        self.populate()
        (self.home / "search_index").mkdir()
        with self.assertRaisesRegex(AssertionError, "outside selected store"):
            inventory(self.home, self.root, {})

    def test_denial_compares_journal_bytes_and_requires_an_empty_baseline(self):
        self.populate()
        state = self.root / "recovery-state"
        (state / "g1").mkdir(parents=True)
        (state / "active.json").write_text(json.dumps(
            dict(generation="1", projects=0, agents=0, receipts=0, contacts=0)))
        baseline = state / "g1/baseline.jsonl"
        baseline.touch()
        journal = state / ".git-pending.jsonl"
        journal.write_text('{"path":"recovery-state/g1/baseline.jsonl"}\n')
        before = empty_recovery_state(self.root)
        inventory(self.home, self.root, {}, empty_start=before)
        with self.assertRaisesRegex(AssertionError, "undrained publication"):
            inventory(self.home, self.root, {})
        journal.write_text('{"path":"recovery-state/g2/baseline.jsonl"}\n')
        with self.assertRaisesRegex(AssertionError, "changed startup recovery"):
            inventory(self.home, self.root, {}, empty_start=before)
        baseline.write_text('{"project_id":1}\n')
        with self.assertRaisesRegex(AssertionError, "nonempty recovery"):
            empty_recovery_state(self.root)

    def test_sql_requires_receipt_attachment_and_lease_after_restart(self):
        report = dict(ids={"inbox": [6, 7]}, attachment={"bytes": 30}, lease_id=9)
        with closing(sqlite3.connect(self.root / "storage.sqlite3")) as db:
            db.executescript("""
                CREATE TABLE projects(id, human_key);
                CREATE TABLE agents(id, project_id, name);
                INSERT INTO agents VALUES (1,3,'GreenLake'),(2,3,'RedStone');
                CREATE TABLE messages(id, project_id, sender_id, subject, body_md, ack_required, attachments);
                INSERT INTO messages VALUES (7,3,1,'Citrine','Synthetic delivery',1,'[{"bytes":30}]');
                CREATE TABLE message_recipients(message_id, agent_id, kind, read_ts, ack_ts);
                INSERT INTO message_recipients VALUES (6,2,'to',NULL,NULL),(7,2,'to',20,21);
                CREATE TABLE file_reservations(id, agent_id, project_id, path_pattern, exclusive, released_ts);
            """)
            db.execute("INSERT INTO projects VALUES (3, ?)", (str(self.project),))
            db.execute("INSERT INTO messages VALUES (6,3,1,?,'Approved',0,'[]')", (CONTACT,))
            db.execute("INSERT INTO file_reservations VALUES (9,1,3,?,1,NULL)", (LEASE,))
            db.commit()
            verify_sql_state(db, self.project, 7, report)
            for change, reason in (
                ("UPDATE message_recipients SET ack_ts=NULL", "ACK receipt"),
                ("UPDATE messages SET attachments='[]'", "attachment mismatch"),
                ("UPDATE file_reservations SET released_ts=22", "lease did not survive"),
                ("UPDATE agents SET project_id=4 WHERE id=2", "ACK receipt"),
            ):
                with self.subTest(change=change):
                    db.execute(change)
                    with self.assertRaisesRegex(AssertionError, reason):
                        verify_sql_state(db, self.project, 7, report)
                    db.rollback()

    def test_credentials_in_structured_and_text_results_are_detected(self):
        sentinel = {"registration_token": secrets.token_hex(16)}
        self.assertTrue(contains_credential({"structuredContent": sentinel}))
        self.assertTrue(contains_credential({"content": [{"text": json.dumps(sentinel)}]}))
        self.assertFalse(contains_credential({"registration_token_returned": False}))

    def test_nested_opt_out_checks_every_representation_without_logging_the_secret(self):
        public = {"agent": {"registration_token_returned": False}}
        reply = {"content": [{"text": json.dumps(public)}]}
        verify_omission("macro_start_session", reply, public)
        for missing in ({}, {"registration_token_returned": False},
                        {"agent": {"registration_token_returned": 0}}):
            with self.assertRaisesRegex(AssertionError, "marker"):
                verify_omission("macro_start_session", reply, missing)
        secret = secrets.token_hex(32)
        hidden = {"agent": {"registration_token": secret}}
        for extra in (hidden, json.dumps(hidden), json.dumps(json.dumps(hidden)),
                      f"registration_token={secret}"):
            with self.assertRaisesRegex(AssertionError, "unexpected credential") as caught:
                verify_omission("macro_start_session", dict(reply, structuredContent=extra), public)
            self.assertNotIn(secret, str(caught.exception))
