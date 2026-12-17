"""Independent negative controls for recovery-history comparisons."""

from contextlib import closing
from copy import deepcopy
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

from scripts.check_recovery_history import (
    History, archive_history, compare, digest, fingerprint, join_history, write_intent,
)


def baseline(*, other="beta", parent=1, ack=True, first_lease=1, inbox=True, reply=2,
             created=1234, revision=1):
    history = History("generation-one", 9)
    # Local identifiers, paths and names can repeat in a different project.
    for project in ("alpha", other):
        history.message(project, 1, "GreenLake", "shared", None, "private", "prose", True, created)
        history.delivery(project, 1, "RedStone")
        history.lease(project, first_lease, "GreenLake", "same.rs", True, project == "alpha", revision)
    history.receipt("alpha", 1, "RedStone", True, ack)
    history.message("alpha", reply, "RedStone", "shared", parent, "reply", "text", False, 4567)
    history.delivery("alpha", reply, "GreenLake")
    if inbox:
        history.add("inbox", "alpha", reply, "GreenLake")
    return history


class RecoveryHistoryTests(unittest.TestCase):
    def test_matching_history_and_equal_count_substitutions(self):
        expected = baseline()
        self.assertEqual(compare(expected, baseline())["verdict"], "match")
        for changes in (dict(other="alpha"), dict(parent=7), dict(ack=False),
                        dict(first_lease=9), dict(reply=99), dict(created=1235), dict(revision=2)):
            with self.subTest(changes=changes):
                damaged = baseline(**changes)
                self.assertEqual(expected.facts.total(), damaged.facts.total())
                result = compare(expected, damaged)
                self.assertEqual(result["verdict"], "mismatch")
                self.assertTrue(result["extra"] and result["missing"])
                for private in ("private", "alpha", "GreenLake", "prose", "same.rs"):
                    self.assertNotIn(private, json.dumps(result))

    def test_missing_recipient_pending_and_quiet_restart(self):
        expected, short = baseline(), baseline(inbox=False)
        self.assertEqual(compare(expected, short, pending=1)["verdict"], "pending")
        quiet = compare(expected, short, pending=0)
        self.assertEqual(quiet["verdict"], "mismatch")
        self.assertEqual([kind for kind, _ in quiet["missing"]], ["inbox"])
        self.assertEqual(compare(expected, baseline(), pending=0)["verdict"], "match")
        self.assertEqual(compare(expected, baseline(reply=99), pending=1)["verdict"], "mismatch")

    def test_pinned_commit_and_backup_have_independent_cutoffs(self):
        early, late = baseline(), baseline()
        late.message("alpha", 3, "GreenLake", "shared", None, "next", "payload", False, 5678)
        late.cutoff += 1
        self.assertEqual(compare(late, early)["verdict"], "wrong_cutoff")
        stale = compare(early, early, latest=late.cutoff)
        self.assertEqual(stale["verdict"], "match")
        self.assertTrue(stale["behind_latest"])
        self.assertEqual(compare(early, baseline(reply=7), latest=late.cutoff)["verdict"], "mismatch")
        self.assertFalse(compare(late, late, latest=late.cutoff)["behind_latest"])

    def test_unstable_or_unrelated_inputs_never_pass(self):
        expected, actual = baseline(), baseline()
        self.assertEqual(compare(expected, actual, stable=False)["verdict"], "indeterminate")
        actual.generation = "generation-two"
        self.assertEqual(compare(expected, actual)["verdict"], "wrong_generation")
        actual.generation = ""
        unavailable = compare(expected, actual)
        self.assertEqual(unavailable["verdict"], "indeterminate")
        self.assertEqual(unavailable["reason"], "missing_generation")
        self.assertIsNone(unavailable["generation"])

    def test_archive_without_active_manifest_cannot_attest_a_generation(self):
        files = {"projects/alpha/project.json": b'{"slug":"alpha","human_key":"/fixture"}'}
        actual = archive_history(files, 0)
        expected = History("generation-one", 0)
        expected.add("project", "alpha", "/fixture")
        self.assertEqual(actual.facts, expected.facts)
        self.assertEqual(compare(expected, actual)["verdict"], "indeterminate")

    def test_retry_claims_belong_to_the_database_and_identify_a_result(self):
        sent, altered = baseline(), baseline()
        sent.add("retry", "alpha", "send_message", "shared-key", 1)
        altered.add("retry", "alpha", "send_message", "shared-key", 2)
        self.assertEqual(compare(sent.projection(True), altered.projection(True))["verdict"], "match")
        failed = compare(sent.projection(False), altered.projection(False))
        self.assertEqual(failed["verdict"], "mismatch")
        self.assertEqual([kind for kind, _ in failed["missing"]], ["retry"])
        self.assertNotIn("inbox", failed["counts"])
        self.assertNotIn("shared-key", json.dumps(failed))


def fixture(root):
    """Small independent SQL and Git witnesses, without invoking a mail server."""
    run = dict(run_id="private-159", directory=str(root), required_suites=["incident"],
               required_incident_cases={}, runner_executable_sha256=digest(Path(sys.executable)),
               source_inputs=dict(revision=subprocess.check_output(
                   ["git", "rev-parse", "HEAD"], text=True, timeout=10).strip(),
                   overlay_sha256=digest(Path(__file__))),
               target=sys.platform, features=[])
    candidate = digest(Path(__file__))
    attachment = hashlib.sha256(b"private bytes").hexdigest()
    cases = [dict(case=name, project="alpha", sender="GreenLake", recipient="RedStone",
                  role="to", thread="private-topic", parent=parent, attachment_sha256=attachment,
                  lease_id=19, holder="GreenLake", lease_path="private.rs", lease_generation=2,
                  released=False, retry_key=retry)
             for name, parent, retry in (("one", None, "retry-A"), ("two", "one", "retry-B"),
                                         ("three", "two", "retry-C"), ("four", "one", "retry-D"))]
    readers = [
        dict(interface="sql", agent="RedStone", project="alpha", effects={}, hidden=[]),
        dict(interface="sql", agent="RedStone", project="beta", effects={},
             hidden=[case["case"] for case in cases]),
        dict(interface="sql", agent="RedStone", project="alpha", effects={"one": "read"}, hidden=[]),
        dict(interface="sql", agent="RedStone", project="alpha", effects={"one": "ack"}, hidden=[]),
    ]
    suite = dict(suite="incident", timestamp="20261217_080000")
    directory = root / "bundle"
    directory.mkdir()
    intent = write_intent(directory, run, **suite, fixture_fingerprint_sha256=fingerprint(cases),
                          candidate_sha256=candidate, cases=cases, readers=readers, backup_cutoff=3)
    identity = dict(intent_sha256=intent, run_id=run["run_id"], candidate_sha256=candidate, complete=True)
    live, backup = root / "live.sqlite3", root / "earlier.sqlite3"
    archive = root / "archive"
    archive.mkdir()

    def git(*args, binary=False):
        output = subprocess.check_output(
            ["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Private",
             "-c", "user.email=private@example.invalid", *args], cwd=archive,
            env={"PATH": os.environ["PATH"], "HOME": str(root), "GIT_CONFIG_NOSYSTEM": "1"},
            timeout=10)
        return output if binary else output.decode().strip()

    def label(row):
        # The client maintains this map. Neither store receives a case label.
        return dict(row, case=labels[row["message_id"]])

    def store(db, **pin):
        generation, = db.execute("SELECT generation_id FROM db_identity").fetchone()
        rows = db.execute("SELECT messages.*, leases.* FROM messages CROSS JOIN leases ORDER BY message_id")
        return dict(identity, db_generation=generation, cutoff=db.execute(
            "SELECT count(*) FROM messages").fetchone()[0], **pin,
            rows=[label(dict(row, released=bool(row["released"]), read=bool(row["read"]),
                             ack=bool(row["ack"]))) for row in rows])

    labels, deliveries, captures = {}, [], []
    with closing(sqlite3.connect(live)) as db:
        db.row_factory = sqlite3.Row
        db.executescript("""
            CREATE TABLE db_identity(generation_id);
            INSERT INTO db_identity VALUES ('generation-seven');
            CREATE TABLE leases(lease_id, holder, lease_path, lease_generation, released);
            INSERT INTO leases VALUES (19,'GreenLake','private.rs',2,0);
            CREATE TABLE messages(message_id INTEGER PRIMARY KEY, parent_id, project, thread,
                sender, recipient, role, attachment_sha256, retry_key, read DEFAULT 0, ack DEFAULT 0);
        """)
        generation, = db.execute("SELECT generation_id FROM db_identity").fetchone()
        begin = time.time_ns()
        for key, parent in (("one", None), ("two", 41), ("three", 42), ("four", 41)):
            row = db.execute("""
                INSERT INTO messages(message_id, parent_id, project, thread, sender, recipient, role,
                                     attachment_sha256, retry_key)
                VALUES (?, ?, 'alpha', 'private-topic', 'GreenLake', 'RedStone', 'to', ?, ?)
                RETURNING message_id, parent_id, project, thread, sender, recipient, role, attachment_sha256
            """, (41 + len(labels), parent, attachment, "retry-" + "ABCD"[len(labels)])).fetchone()
            labels[row["message_id"]] = key
            deliveries.append(label(row))
            db.commit()
            if key == "three":
                with closing(sqlite3.connect(backup)) as earlier:
                    db.backup(earlier)
        delivery = dict(identity, db_generation=generation, start_ns=begin, end_ns=time.time_ns(),
                        cutoff=len(deliveries), rows=deliveries)
        for project, action in (("alpha", None), ("beta", None), ("alpha", "read"), ("alpha", "ack")):
            begin = time.time_ns()
            rows = db.execute("""
                SELECT message_id, parent_id, project, thread, sender, recipient, role,
                       attachment_sha256, read, ack FROM messages WHERE project=? AND recipient='RedStone'
            """, (project,)).fetchall()
            if action:
                db.execute("UPDATE messages SET read=1, ack=? WHERE message_id=41", (action == "ack",))
                db.commit()
            visible = {}
            for row in rows:
                after = db.execute("SELECT read,ack FROM messages WHERE message_id=?",
                                   (row["message_id"],)).fetchone()
                visible[row["message_id"]] = label(dict(
                    row, visible=True, read=bool(row["read"]), ack=bool(row["ack"]),
                    read_after=bool(after["read"]), ack_after=bool(after["ack"])))
            captures.append(dict(identity, db_generation=generation, interface="sql", agent="RedStone",
                                 project=project, consumes=bool(action), start_ns=begin, end_ns=time.time_ns(),
                                 cutoff=len(labels), rows=[visible.get(mid, dict(case=key, visible=False))
                                                          for mid, key in labels.items()]))
        sql = store(db, db_sha256=digest(live))
    with closing(sqlite3.connect(backup)) as db:
        db.row_factory = sqlite3.Row
        earlier = store(db, backup_sha256=digest(backup))

    # Commit an independently authored archive projection. Only read it by
    # object ID, including the attachment bytes and receipt transitions.
    git("init", "-q", "-b", "main")
    (archive / "attachment").write_bytes(b"private bytes")
    (archive / "generation").write_text("generation-seven")
    (archive / "messages.json").write_text(json.dumps([
        dict(message_id=mid, parent_id=parent, project="alpha", thread="private-topic",
             sender="GreenLake", recipient="RedStone", role="to", read=mid == 41, ack=mid == 41,
             lease_id=19, holder="GreenLake", lease_path="private.rs", lease_generation=2, released=False)
        for mid, parent in [(41, None), (42, 41), (43, 42), (44, 41)]]))
    git("add", "messages.json", "attachment", "generation")
    git("commit", "-q", "-m", "private fixture")
    oid = git("rev-parse", "HEAD")
    committed = json.loads(git("show", oid + ":messages.json"))
    blob = hashlib.sha256(git("show", oid + ":attachment", binary=True)).hexdigest()
    saved = dict(identity, db_generation=git("show", oid + ":generation"), git_oid=oid,
                 cutoff=len(committed), rows=[label(dict(row, attachment_sha256=blob)) for row in committed])
    pins = dict(db_generation=generation, db_sha256=digest(live), backup_sha256=digest(backup), git_oid=oid)
    observed = dict(schema_version=1, pins=pins, delivery=delivery, readers=captures,
                    db=sql, git=saved, backup=earlier)
    (directory / "history-observations.json").write_text(json.dumps(observed))
    # Exercise the repository's actual bundle writer. Only the negative
    # controls below re-seal individual files to reach semantic comparisons.
    subprocess.run(["bash", "-c", """
        source scripts/e2e_lib.sh
        e2e_case_banner backup
        e2e_assert_eq cutoff 3 "$1"
        e2e_case_banner git
        e2e_assert_eq deliveries 4 "$2"
        E2E_RUN_ENDED_AT="$(_e2e_now_rfc3339)"
        e2e_write_summary_json
        e2e_write_fixture_ids_json
        e2e_write_bundle_manifest
    """, "history", str(earlier["cutoff"]), str(saved["cutoff"])], check=True, timeout=15,
        capture_output=True, env=dict(PATH=os.environ["PATH"], HOME=str(root), TMPDIR=str(root),
            AM_E2E_KEEP_TMP="1", AM_E2E_ARTIFACT_DIR=str(directory), E2E_TIMESTAMP=suite["timestamp"],
            E2E_SUITE=suite["suite"], E2E_FIXTURE_IDS=fingerprint(cases), RCH_REQUIRE_REMOTE="1"))
    bundle = json.loads((directory / "bundle.json").read_bytes())
    return intent, observed, bundle


class WitnessTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix="private-history-"))
        cls.intent, cls.observed, cls.bundle = fixture(cls.root)

    def emit(self, observed, bundle=None, **substitutions):
        directory = Path(tempfile.mkdtemp(dir=self.root))
        manifest = deepcopy(bundle or self.bundle)
        for entry in manifest["files"]:
            path = directory / entry["path"]
            path.parent.mkdir(exist_ok=True, parents=True)
            path.write_bytes((self.root / "bundle" / entry["path"]).read_bytes())
        (directory / "history-observations.json").write_text(json.dumps(observed))
        for name, values in substitutions.items():
            path = directory / (name + ".json")
            path.write_text(json.dumps(dict(json.loads(path.read_bytes()), **values)))
        for entry in manifest["files"]:
            path = directory / entry["path"]
            entry.update(bytes=path.stat().st_size, sha256=digest(path))
        path = directory / "bundle.json"
        path.write_text(json.dumps(manifest))
        return directory, digest(path), self.intent

    def test_join_pinned_sql_git_and_real_earlier_backup(self):
        directory = self.root / "bundle"
        args = directory, digest(directory / "bundle.json"), self.intent
        result = join_history(*args)
        self.assertEqual(result["verdict"], "match", result)
        self.assertEqual(result["totals"], {"pass": 31, "fail": 0, "unrun": 0})
        self.assertEqual(result["git_unknown"], ["retry_key"])
        self.assertEqual([r["consumes"] for r in result["readers"]], [False, False, True, True])
        self.assertEqual((directory / "history-intent.json").stat().st_mode & 0o777, 0o600)
        with self.assertRaises(FileExistsError):
            write_intent(directory, {}, "", "", "", "", [], [], 0)
        for secret in ("GreenLake", "RedStone", "alpha", "private", "retry-A", self.intent):
            self.assertNotIn(secret, json.dumps(result))
        directory, bundle, intent = args
        command = [sys.executable, "-B", "-m", "scripts.check_recovery_history", "--join",
                   str(directory), "--sha256", bundle, "--intent-sha256", intent]
        output = subprocess.check_output(command, timeout=10)
        self.assertEqual(json.loads(output)["totals"], result["totals"])

    def test_equal_counts_do_not_hide_substitutions(self):
        for layer, field, value in (
            ("db", "recipient", "BlueHill"), ("db", "lease_generation", 3),
            ("git", "holder", "BlueHill"), ("git", "role", "bcc"),
            ("git", "attachment_sha256", "0" * 64), ("git", "retry_key", "invented"),
            ("backup", "ack", True), ("delivery", "sender", "BlueHill"),
            ("reader", "read_after", True), ("reader", "message_id", True),
        ):
            with self.subTest(layer=layer, field=field):
                observed = deepcopy(self.observed)
                witness = observed["readers"][0] if layer == "reader" else observed[layer]
                witness["rows"][0][field] = value
                result = join_history(*self.emit(observed))
                self.assertEqual((result["verdict"], result["layer"], result["field"]),
                                 ("mismatch", layer, field), result)
                self.assertEqual(result["totals"]["fail"], 1)
                self.assertNotIn("BlueHill", json.dumps(result))
        observed = deepcopy(self.observed)
        rows = observed["git"]["rows"]
        rows[2]["parent_id"], rows[3]["parent_id"] = rows[3]["parent_id"], rows[2]["parent_id"]
        result = join_history(*self.emit(observed))
        self.assertEqual((result["verdict"], result["layer"], result["field"], result["case_number"]),
                         ("mismatch", "git", "parent_id", 3))

    def test_visibility_and_hidden_duplicates(self):
        observed = deepcopy(self.observed)
        outsider = observed["readers"][1]["rows"]
        outsider[0]["visible"] = True
        result = join_history(*self.emit(observed))
        self.assertEqual((result["verdict"], result["layer"], result["field"]),
                         ("mismatch", "reader", "visible"))
        observed = deepcopy(self.observed)
        observed["db"]["rows"].append(observed["db"]["rows"][0])
        result = join_history(*self.emit(observed))
        self.assertEqual((result["verdict"], result["field"]), ("mismatch", "cases"))

    def test_missing_stale_and_mixed_witnesses_never_get_a_verdict(self):
        for layer, key, value, field in (
            ("backup", "cutoff", 4, "cutoff"), ("backup", "backup_sha256", "f" * 64, "backup_sha256"),
            ("git", "git_oid", "0" * 40, "git_oid"), ("db", "db_generation", "old", "db_generation"),
            ("reader", "start_ns", 1, "timing"), ("reader", "db_generation", "old", "db_generation"),
            ("reader", "complete", False, "complete"), ("reader", "project", "beta", "reader"),
            ("reader", "consumes", True, "reader"), ("reader", "rows", [], "cases"),
            ("reader", "run_id", "other", "identity"), ("db", "candidate_sha256", "b" * 64, "identity"),
            ("delivery", "intent_sha256", "c" * 64, "identity"),
        ):
            with self.subTest(layer=layer, field=field):
                observed = deepcopy(self.observed)
                witness = observed["readers"][0] if layer == "reader" else observed[layer]
                witness[key] = value
                result = join_history(*self.emit(observed))
                self.assertEqual((result["verdict"], result["layer"], result["field"]),
                                 ("indeterminate", layer, field), result)
                self.assertGreater(result["totals"]["unrun"], 0)
        observed = deepcopy(self.observed)
        observed["readers"].pop()
        result = join_history(*self.emit(observed))
        self.assertEqual((result["verdict"], result["layer"], result["field"]),
                         ("indeterminate", "reader", "coverage"))

    def test_refuse_substitution_even_with_equal_file_length(self):
        directory, bundle, intent = self.emit(self.observed)
        self.assertEqual(join_history(directory, "0" * 64, intent)["verdict"], "indeterminate")
        self.assertEqual(join_history(directory, bundle, "0" * 64)["verdict"], "indeterminate")
        path = directory / "history-observations.json"
        path.write_bytes(path.read_bytes().replace(b"GreenLake", b"WrongLake"))
        self.assertEqual(join_history(directory, bundle, intent)["verdict"], "indeterminate")
        for bad in [dict(timestamp="different"), dict(counts={"total": 0, "pass": 0, "fail": 0, "skip": 0})]:
            self.assertEqual(join_history(*self.emit(self.observed, dict(self.bundle, **bad)))["verdict"],
                             "indeterminate")
        for swapped in (dict(fixtures=dict(fixture_ids=["0" * 64])), dict(summary=dict(fail=1))):
            result = join_history(*self.emit(self.observed, **swapped))
            self.assertEqual((result["verdict"], result["layer"]), ("indeterminate", "bundle"))

    def test_malformed_and_ambiguous_evidence_fails_closed(self):
        for payload in (b'{"secret":', b'{"x":1,"x":2}', b'[]', b'null'):
            directory, _, intent = self.emit(self.observed)
            manifest = directory / "bundle.json"
            manifest.write_bytes(payload)
            result = join_history(directory, digest(manifest), intent)
            self.assertEqual(result["verdict"], "indeterminate")
            self.assertNotIn("secret", json.dumps(result))
        directory, _, intent = self.emit(self.observed)
        manifest = directory / "bundle.json"
        bundle = json.loads(manifest.read_bytes())
        bundle["files"].append(next(item for item in bundle["files"] if item["path"] == "fixtures.json"))
        manifest.write_text(json.dumps(bundle))
        self.assertEqual(join_history(directory, digest(manifest), intent)["verdict"], "indeterminate")
        directory, bundle, intent = self.emit(self.observed)
        link = Path(tempfile.mkdtemp(dir=self.root))
        for path in directory.iterdir():
            (link / path.name).symlink_to(path)
        self.assertEqual(join_history(link, bundle, intent)["verdict"], "indeterminate")
