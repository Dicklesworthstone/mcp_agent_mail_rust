"""Independent negative controls for recovery-history comparisons."""

import json
import unittest

from scripts.check_recovery_history import History, archive_history, compare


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
