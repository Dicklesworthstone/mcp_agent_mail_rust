"""Negative controls for the stdio inspector, using real Git objects and SQLite."""

from contextlib import closing
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import tempfile
import unittest

from scripts.check_stdio_mailbox import contains_credential, inspect_store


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

    def test_credentials_in_structured_and_text_results_are_detected(self):
        sentinel = {"registration_token": secrets.token_hex(16)}
        self.assertTrue(contains_credential({"structuredContent": sentinel}))
        self.assertTrue(contains_credential({"content": [{"text": json.dumps(sentinel)}]}))
        self.assertFalse(contains_credential({"registration_token_returned": False}))
