"""Compare private synthetic mail with its independent recovery sources (br-kp1in.138).

Run from the repository root with python3 -B -m scripts.check_recovery_history.
Only the executable is supplied. The harness creates its own empty mailbox.
"""

import argparse
from collections import Counter
from contextlib import closing
from copy import deepcopy
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import hmac
import json
import os
from pathlib import Path
import platform
import re
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time

from scripts.check_backup_health import inspect, stamp, unique_object, valid_claim
from scripts.check_stdio_mailbox import (
    checked_message_id, read_catalog, require, select_command, session, supports_suppression,
)
from tests.e2e.lib.release_smoke import ArchiveCommitSnapshot, archive_file_bytes, archive_routing


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def fingerprint(value):
    return hashlib.sha256(json.dumps(value, separators=(",", ":"), sort_keys=True).encode()).hexdigest()


def micros(value):
    delta = datetime.fromisoformat(value) - datetime(1970, 1, 1, tzinfo=timezone.utc)
    return (delta.days * 86400 + delta.seconds) * 1_000_000 + delta.microseconds


@dataclass
class History:
    generation: str
    cutoff: int
    facts: Counter = field(default_factory=Counter)

    def add(self, kind, *identity):
        # Keep multiplicity. A second copy of A does not replace a missing B.
        self.facts[kind, fingerprint(identity)] += 1

    def message(self, project, mid, sender, thread, parent, subject, body, ack, created):
        self.add("message", project, mid, sender, thread, parent, subject, body.strip(), ack, created)

    def delivery(self, project, mid, target, role="to"):
        self.add("delivery", project, mid, target, role)

    def receipt(self, project, mid, target, read, ack):
        if read or ack:
            self.add("receipt", project, mid, target, read, ack)

    def lease(self, project, lid, holder, path, exclusive, released, revision=1):
        self.add("lease", project, lid, holder, path, exclusive, released, revision)

    def projection(self, archive):
        # The archive promises delivery copies, but no replay of DB retry keys.
        absent = {"retry"} if archive else {"inbox", "outbox"}
        return History(self.generation, self.cutoff, Counter(
            {key: n for key, n in self.facts.items() if key[0] not in absent}))


def compare(expected, observed, *, stable=True, pending=None, latest=None):
    """Compare at the promised cutoff. Freshness relative to now is a separate fact."""
    result = {
        "generation": fingerprint(observed.generation) if observed.generation else None,
        "cutoff": observed.cutoff,
        "behind_latest": latest is not None and observed.cutoff < latest,
        "pending": pending, "counts": dict(Counter(k for k, _ in observed.facts.elements())),
    }
    if not stable:
        return dict(result, verdict="indeterminate", reason="moving_snapshot")
    if not observed.generation or not expected.generation:
        return dict(result, verdict="indeterminate", reason="missing_generation")
    if expected.generation != observed.generation:
        return dict(result, verdict="wrong_generation")
    if expected.cutoff != observed.cutoff:
        return dict(result, verdict="wrong_cutoff")
    missing = sorted((expected.facts - observed.facts).elements())
    extra = sorted((observed.facts - expected.facts).elements())
    if not missing and not extra:
        return dict(result, verdict="match")
    verdict = "pending" if pending and pending > 0 and not extra else "mismatch"
    return dict(result, verdict=verdict, missing=missing, extra=extra)


def database_history(path, cutoff):
    """Read an independent standalone image without adjacent WAL state."""
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        require(db.execute("PRAGMA integrity_check").fetchall() == [("ok",)], "bad image")
        require(not db.execute("PRAGMA foreign_key_check").fetchall(), "broken foreign key")
        (generation,), = db.execute("SELECT generation_id FROM db_identity")
        history = History(generation, cutoff)
        projects = dict(db.execute("SELECT id,slug FROM projects"))
        for slug, path in db.execute("SELECT slug,human_key FROM projects"):
            history.add("project", slug, path)
        agents = {(p, aid): name for p, aid, name in db.execute("SELECT project_id,id,name FROM agents")}
        messages = {}
        for mid, project, sender, thread, subject, body, ack, created, metadata in db.execute(
                "SELECT id,project_id,sender_id,thread_id,subject,body_md,ack_required,created_ts,"
                "archive_metadata_json FROM messages"):
            lineage = json.loads(metadata, object_pairs_hook=unique_object)
            require(isinstance(lineage, dict) and set(lineage) <= {"reply_to"}, "unknown parent")
            history.message(projects[project], mid, agents[project, sender], thread,
                            lineage.get("reply_to"), subject, body, bool(ack), created)
            messages[mid] = project
        for mid, aid, kind, read, ack in db.execute(
                "SELECT message_id,agent_id,kind,read_ts,ack_ts FROM message_recipients"):
            project = messages[mid]
            target = agents[project, aid]
            history.delivery(projects[project], mid, target, kind)
            history.receipt(projects[project], mid, target, read is not None, ack is not None)
        for mid, project, kind in db.execute("SELECT message_id,project_id,kind FROM project_mailbox_deliveries"):
            history.delivery(projects[messages[mid]], mid, "project:" + projects[project], kind)
        for mid, aid, read, ack in db.execute("SELECT message_id,agent_id,read_ts,ack_ts FROM project_mailbox_receipts"):
            project = messages[mid]
            history.receipt(projects[project], mid, agents[project, aid], read is not None, ack is not None)
        for lid, project, aid, pattern, exclusive, released, revision in db.execute(
                "SELECT f.id,f.project_id,f.agent_id,f.path_pattern,f.exclusive,"
                "COALESCE(r.released_ts,f.released_ts),f.revision FROM file_reservations f "
                "LEFT JOIN file_reservation_releases r ON r.reservation_id=f.id"):
            history.lease(projects[project], lid, agents[project, aid], pattern, bool(exclusive),
                          released is not None, revision)
        for project, tool, key, payload in db.execute(
                "SELECT project_id,tool,idempotency_key,result_json FROM idempotency_keys"):
            stored = json.loads(payload, object_pairs_hook=unique_object)
            require(stored["project_id"] == project, "cross-project retry")
            history.add("retry", projects[project], tool, key, checked_message_id(stored["id"]))
        return history


def archive_history(files, cutoff):
    """Decode each source independently, including copies not named by a canonical file."""
    def document(raw):
        return json.loads(raw, object_pairs_hook=unique_object)

    active = document(files.get("recovery-state/active.json", b"{}"))
    generation = active.get("generation", "")
    history = History(generation, cutoff)
    prefix = f"recovery-state/g{generation}/"
    receipts = []
    if generation:
        baseline = files[prefix + "baseline.jsonl"]
        require(hmac.compare_digest(hashlib.sha256(baseline).hexdigest(), active["baseline_sha256"]),
                "baseline digest")
        for line in baseline.splitlines():
            record = document(line)
            if record["kind"] == "receipt":
                receipts.append(record["state"])
    canonical, identities, copies, leases = {}, {}, [], {}
    projects = {}
    for name, raw in files.items():
        if re.fullmatch(r"projects/[^/]+/project\.json", name):
            meta = document(raw)
            require(meta["slug"] == Path(name).parent.name, "project path")
            projects[meta["slug"]] = meta["human_key"]
            history.add("project", meta["slug"], meta["human_key"])
    for name, raw in files.items():
        path = Path(name)
        if name.startswith(prefix + "receipt-") and name.endswith(".json"):
            wrapper = document(raw)
            require(wrapper["generation"] == generation and wrapper["record"]["kind"] == "receipt",
                    "unrelated receipt")
            receipts.append(wrapper["record"]["state"])
        if not name.startswith("projects/"):
            continue
        _, project, folder, *rest = path.parts
        if folder == "file_reservations" and path.suffix == ".json":
            lease = document(raw)
            require(lease["project"] == projects[project], "lease project")
            if generation and lease["db_generation"] != generation:
                raise ValueError("unrelated lease")
            key = project, lease["id"]
            if path.name.startswith("id-"):
                require(path.name == f"id-{key[1]}-g{lease['db_generation']}.json", "lease name")
                history.lease(project, key[1], lease["agent"], lease["path_pattern"],
                              lease["exclusive"], lease.get("released_ts") is not None, lease["revision"])
            require(leases.setdefault(key, lease) == lease, "conflicting lease copies")
        if path.suffix != ".md" or folder not in ("messages", "agents") or rest[0] == "threads":
            continue
        header, sep, body = raw.partition(b"\n---\n")
        require(header.startswith(b"---json\n") and sep, "missing envelope")
        msg = document(header.removeprefix(b"---json\n"))
        mid = checked_message_id(msg["id"])
        require(project == msg["project_slug"] and msg["project"] == projects[project]
                and name.endswith(f"__{mid}.md"), "wrong copy path")
        if folder == "agents":
            owner, box = rest[:2]
            require(box in ("inbox", "outbox"), "unexpected mailbox folder")
            history.add(box, project, mid, owner)
            copies.append(((project, mid), raw))
        else:
            canonical[project, mid] = raw
            created = micros(msg["created"])
            identities[project, mid] = (created, msg["subject"])
            history.message(project, mid, msg["from"], msg["thread_id"], msg.get("reply_to"),
                            msg["subject"], body.decode(), msg["ack_required"], created)
            for role, recipients in archive_routing(msg).items():
                for recipient in recipients:
                    history.delivery(project, mid, recipient, role)
    for key, raw in copies:
        require(canonical.get(key) == raw, "mailbox copy differs from canonical message")
    for receipt in receipts:
        agent = receipt["agent"]
        project = receipt["message_project"]
        mid = receipt["message_id"]
        require(agent["project"] == project and project["human_key"] == projects[project["slug"]]
                and identities.get((project["slug"], mid)) ==
                (receipt["message_created_ts"], receipt["message_subject"]), "orphan receipt")
        history.receipt(project["slug"], mid, agent["name"], receipt.get("read_ts") is not None,
                        receipt.get("ack_ts") is not None)
    return history


def inventory(root):
    paths = [root / "storage.sqlite3", root / "storage.sqlite3-wal"]
    for folder in ("projects", "recovery-state"):
        paths.extend((root / folder).rglob("*"))
    return {p.relative_to(root).as_posix(): stamp(p.lstat()) for p in paths if p.is_file()}


def capture(root, dest, *, between=None):
    """Freeze the DB family and working files, bracketed by file identities and Git HEAD."""
    dest.mkdir()
    deadline = time.monotonic() + 30
    before = inventory(root)
    with closing(ArchiveCommitSnapshot(root, deadline, subtree=".")) as git:
        work, committed = {}, {}
        for name in before:
            raw = archive_file_bytes(root, root / name, deadline)
            if name.startswith(("projects/", "recovery-state/")):
                work[name] = raw
            path = dest / "working" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(raw)
        for name, (mode, kind, oid) in git.entries.items():
            if name.startswith(("projects/", "recovery-state/")):
                require(mode in ("100644", "100755") and kind == "blob", "non-file archive entry")
                committed[name] = git.run("cat-file", "blob", oid)
        if between:
            between()
        stable = before == inventory(root) and git.run("rev-parse", "HEAD").decode().strip() == git.head
        if not stable:
            return {"stable": False, "oid": git.head}
        # SQLite may create a shared-memory file. Give it a private copy,
        # including any WAL bytes, never a handle to the server's database.
        source = dest / "working/storage.sqlite3"
        snapshot = dest / "image.sqlite3"
        with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as db, \
                closing(sqlite3.connect(snapshot)) as output:
            db.backup(output)
        return dict(stable=True, oid=git.head, work=work, git=committed, image=snapshot)


def queue_state(call):
    health = call("health_check")
    queues = health["queues"]
    lag = queues["archive_lag"]
    return {"wbq": queues["wbq"]["depth"], "commits": queues["commit_coalescer"]["pending_requests"],
            "backlog": lag["backlog_depth"], "warning": lag["warning"], "level": health["health_level"]}


def pending(queue):
    return queue["wbq"] + queue["commits"] + queue["backlog"]


def environment(home, root, port):
    scratch = home / "scratch"
    scratch.mkdir(exist_ok=True)
    return dict(HOME=str(home), PATH="/usr/bin:/bin", TMPDIR=str(scratch),
                STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{root}/storage.sqlite3",
                HTTP_HOST="127.0.0.1", HTTP_PORT=str(port), TUI_ENABLED="false",
                AM_NO_UPDATE_CHECK="1", GIT_CONFIG_NOSYSTEM="1",
                INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS="1",
                AM_COALESCER_ADAPTIVE_FLUSH_ENABLED="false", AM_COALESCER_FLUSH_MS="5000")


SENDER, READER = "GreenLake", "RedStone"
THREAD, LEASE = "history-138", "src/lease.rs"


def deliver(call, expected, slug, *, parent=None, shared=False, subject="Root", body="fixture"):
    sender, target = (READER, SENDER) if parent else (SENDER, READER)
    if shared:
        target = "project:" + slug
    if parent:
        message = call("reply_message", project_key=slug, sender_name=sender,
                       message_id=parent, body_md=body)
        require(message["reply_to"] == parent, "reply parent changed")
    else:
        key = "history-138-" + subject
        result = call("send_message", project_key=slug, sender_name=sender, to=[target],
                      thread_id=THREAD, subject=subject, body_md=body, ack_required=not shared,
                      idempotency_key=key)
        delivery, = result["deliveries"]
        message = delivery["payload"]
    mid = checked_message_id(message["id"])
    if not parent:
        expected.add("retry", slug, "send_message", key, mid)
    require(message["subject"] == subject and message["thread_id"] == THREAD
            and message["body_md"] == body and message["from"] == sender
            and message["to"] == [target] and message["ack_required"] is (not shared),
            "unexpected delivery response")
    expected.message(slug, mid, sender, THREAD, parent, subject, body, not shared, micros(message["created_ts"]))
    expected.delivery(slug, mid, target)
    expected.add("outbox", slug, mid, sender)
    if not shared:
        expected.add("inbox", slug, mid, target)
    expected.cutoff += 1
    return mid


def seed(request, call, projects):
    catalog = read_catalog(request)
    quiet = {"return_registration_token": False} if supports_suppression(catalog, "register_agent") else {}
    expected, slugs = History("", 0), []
    for project in projects:
        slug = call("ensure_project", human_key=str(project))["slug"]
        require(slug not in slugs, "aliased projects")
        slugs.append(slug)
        expected.add("project", slug, str(project))
        for name in (SENDER, READER):
            call("register_agent", project_key=slug, program="codex-cli", model="test", name=name, **quiet)
            call("set_contact_policy", project_key=slug, agent_name=name, policy="open")
        lease = call("file_reservation_paths", project_key=slug, agent_name=SENDER,
                     paths=[LEASE], exclusive=True, ttl_seconds=3600)
        grant, = lease["granted"]
        require(not lease["conflicts"], "lease conflict")
        first = len(slugs) == 1
        if first:
            result = call("release_file_reservations", project_key=slug, agent_name=SENDER, paths=[LEASE])
            require(result["released"] == 1, "lease release")
        # A release writes the ledger. Creation starts at revision one and
        # only changing the grant or renewing it increments the revision.
        expected.lease(slug, grant["id"], SENDER, LEASE, True, first)
    # Preserve the audit's ACK on message 2 and shared delivery on message 4.
    other = deliver(call, expected, slugs[1])
    first = deliver(call, expected, slugs[0])
    ack = call("acknowledge_message", project_key=slugs[0], agent_name=READER, message_id=first)
    require(ack["acknowledged"] and ack["message_id"] == first, "ACK receipt")
    expected.receipt(slugs[0], first, READER, True, True)
    for slug, root in zip(slugs, (first, other), strict=True):
        deliver(call, expected, slug, parent=root, subject="Re: Root", body="response")
        deliver(call, expected, slug, shared=slug == slugs[0], subject="Followup", body="next")
    return expected, slugs


def restore(snapshot, source, root):
    """Start a new store from the observed image, files and exact commit."""
    root.mkdir()
    # Fetch just the pinned history into a new repository. The saved
    # working files may be ahead of the commit, so never check out over them.
    def git_new(*args):
        subprocess.run(["git", "-C", root, *args],
                       env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)

    git_new("init", "--quiet", "--initial-branch=main")
    git_new("fetch", "--no-tags", "--quiet", str(source), snapshot["oid"])
    git_new("branch", "main", snapshot["oid"])
    with closing(ArchiveCommitSnapshot(root, time.monotonic() + 10)) as git:
        require(git.head == snapshot["oid"], "wrong restored commit")
        git.run("read-tree", snapshot["oid"])
    for name, raw in snapshot["work"].items():
        path = root / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_bytes(raw)
    for name in (".gitignore", ".gitattributes"):
        if (source / name).is_file():
            shutil.copyfile(source / name, root / name)
    shutil.copyfile(snapshot["image"], root / "storage.sqlite3")


def backup_history(root, cutoff, report, label):
    path = root / "storage.sqlite3"
    backup = root / "storage.sqlite3.bak"
    meta = root / "storage.sqlite3.bak.meta.json"
    metadata_hash = digest(meta)
    metadata = json.loads(meta.read_bytes(), object_pairs_hook=unique_object)
    bound = digest(backup)
    require(valid_claim(metadata, path) and hmac.compare_digest(metadata["snapshot_sha256"], bound)
            and metadata["snapshot_size_bytes"] == backup.stat().st_size, "unverified backup")
    checks = inspect(path)
    require(backup.name in checks["backups"]["matching_snapshot_images"], "unbound image")
    history = database_history(backup, cutoff)
    require(hmac.compare_digest(digest(backup), bound) and hmac.compare_digest(digest(meta), metadata_hash)
            and metadata["row_counts"]["messages"] == cutoff, "backup moved")
    report["backups"][label] = dict(sha256=bound, meta_sha256=metadata_hash,
                                    age_us=time.time_ns() // 1000 - metadata["created_us"],
                                    created_us=metadata["created_us"])
    return history


def doctor(binary, env, project):
    result = subprocess.run([binary, "doctor", "health"], env=env, cwd=project,
                            capture_output=True, timeout=30)
    text = result.stdout.decode(errors="replace")
    require("database_target: live_server" not in text, "unexpected live probe")
    statuses = dict(re.findall(r"^(backup_retention|proactive_backup|reservation_parity): "
                               r"(ok|warn|fail|unavailable)\b", text, re.M))
    return {"exit": result.returncode, "checks": statuses}


def wait_for_backup(root):
    deadline = time.monotonic() + 15
    while not (root / "storage.sqlite3.bak.meta.json").is_file():
        require(time.monotonic() < deadline, "missing proactive backup")
        time.sleep(0.1)


def substitute(files, old, new):
    """Change one logical message in every physical copy of a detached fixture."""
    changed = {}
    for name, raw in files.items():
        if name.endswith(f"__{old}.md"):
            header, body = raw.split(b"\n---\n", 1)
            payload = json.loads(header.removeprefix(b"---json\n"))
            require(payload["id"] == old, "bad substitution input")
            payload["id"] = new
            name = name.removesuffix(f"__{old}.md") + f"__{new}.md"
            raw = b"---json\n" + json.dumps(payload).encode() + b"\n---\n" + body
        changed[name] = raw
    return changed


CASES = ("seed_db", "seed_work", "seed_git", "substitution", "missing_inbox", "generation",
         "inflight_db", "inflight_work", "inflight_git", "work_ahead", "older_backup",
         "wrong_cutoff", "stale_full", "restart_db", "restart_work", "restart_git",
         "fresh_backup", "moving", "doctor_retention", "idle_publication")


def check(report, name, expected, observed, verdict="match", **options):
    result = compare(expected, observed, **options)
    report["cases"][name] = dict(result, expected=verdict, passed=result["verdict"] == verdict)


def barrier(report, name, snapshot, expected, *, git_cutoff=None):
    if not snapshot["stable"]:
        report["barriers"][name] = {"verdict": "indeterminate", "commit": snapshot["oid"]}
        raise ValueError("indeterminate barrier")
    database = database_history(snapshot["image"], expected.cutoff)
    if not expected.generation:
        expected.generation = database.generation
    archive = expected.projection(True)
    pinned = git_cutoff or expected
    report["barriers"][name] = {"commit": snapshot["oid"], "db_sha256": digest(snapshot["image"])}
    check(report, name + "_db", expected.projection(False), database)
    check(report, name + "_work", archive, archive_history(snapshot["work"], expected.cutoff))
    check(report, name + "_git", pinned.projection(True), archive_history(snapshot["git"], pinned.cutoff),
          latest=expected.cutoff)


def idle_publication(root, inflight):
    """Observe Git alone across a normal 60 s repair interval and 15 s publication allowance."""
    wanted = {name: raw for name, raw in inflight["work"].items() if name.endswith("__7.md")}
    require(len(wanted) == 3 and not wanted.keys() & inflight["git"].keys(), "no deferred delivery")
    start = time.monotonic()
    deadline = start + 75
    transitions = []
    published = False
    while True:
        with closing(ArchiveCommitSnapshot(root, deadline + 5)) as git:
            if not transitions or git.head != transitions[-1]["commit"]:
                copies = sum(git.verify(root / name, raw) for name, raw in wanted.items())
                transitions.append({"commit": git.head, "copies": copies,
                                    "elapsed_ms": round((time.monotonic() - start) * 1000)})
                published = copies == len(wanted)
        if published or time.monotonic() >= deadline:
            break
        time.sleep(0.5)
    return {"passed": published, "observations": transitions, "bound_seconds": 75}


def exercise(command, home, port, report):
    projects = [home / "alpha", home / "beta"]
    source, live, restarted = home / "seed", home / "live", home / "restart"
    for directory in [source, *projects]:
        directory.mkdir()
    with session(command, projects[0], environment(home, source, port), report) as (request, call):
        early, slugs = seed(request, call, projects)
        report["queues"]["seed"] = queue_state(call)
    first = capture(source, home / "first")
    barrier(report, "seed", first, early)
    expected = early.projection(True)
    altered = substitute(first["git"], 6, 106)
    check(report, "substitution", expected, archive_history(altered, 6), "mismatch")
    short = {p: raw for p, raw in first["git"].items() if not ("/inbox/" in p and p.endswith("__6.md"))}
    check(report, "missing_inbox", expected, archive_history(short, 6), "mismatch")
    other = deepcopy(expected)
    other.generation = "unrelated"
    check(report, "generation", expected, other, "wrong_generation")

    restore(first, source, live)
    env = environment(home, live, port)
    latest = deepcopy(early)
    with session(command, projects[0], env, report) as (_, call):
        wait_for_backup(live)
        deliver(call, latest, slugs[0], subject="After", body="after backup")
        queue = queue_state(call)
        report["queues"]["inflight"] = queue
        inflight = capture(live, home / "inflight")
        report["queues"]["captured"] = queue_state(call)
    barrier(report, "inflight", inflight, latest, git_cutoff=early)
    check(report, "work_ahead", latest.projection(True), archive_history(inflight["git"], 7),
          "pending", pending=pending(queue))
    backup = backup_history(live, early.cutoff, report, "older")
    check(report, "older_backup", early.projection(False), backup, latest=latest.cutoff)
    check(report, "wrong_cutoff", latest.projection(False), backup, "wrong_cutoff")
    report["doctor"]["before"] = doctor(command[0], env, projects[0])
    # Populate only the synthetic store with independent images. Age is
    # advanced at the inspection boundary, never in the signed metadata.
    for index in range(5):
        shutil.copyfile(live / "storage.sqlite3.bak", live / f"storage.sqlite3.bak.2026010{index+1}_000000")
    future = report["backups"]["older"]["created_us"] + 2 * 86400 * 1_000_000
    retention = inspect(live / "storage.sqlite3", now_us=future)
    codes = sorted(finding["code"] for finding in retention["findings"])
    report["doctor"]["full"] = doctor(command[0], env, projects[0])
    before, full = report["doctor"]["before"], report["doctor"]["full"]
    report["cases"]["doctor_retention"] = {
        "passed": (before["exit"] == 0 and before["checks"].get("backup_retention") == "ok"
                   and full["exit"] == 1 and full["checks"].get("backup_retention") == "fail"),
    }
    report["cases"]["stale_full"] = {
        "clock_advance_seconds": 172800, "findings": codes, "images": retention["backups"]["count"],
        "passed": codes == ["retained_backup_count", "snapshot_stale"],
    }

    restore(inflight, live, restarted)
    env = environment(home, restarted, port)
    with session(command, projects[0], env, report) as (_, call):
        wait_for_backup(restarted)
        report["queues"]["resume"] = queue_state(call)
        report["cases"]["idle_publication"] = idle_publication(restarted, inflight)
        report["queues"]["quiet"] = queue_state(call)
    last = capture(restarted, home / "last")
    barrier(report, "restart", last, latest)
    check(report, "fresh_backup", latest.projection(False),
          backup_history(restarted, latest.cutoff, report, "fresh"), latest=latest.cutoff)
    report["doctor"]["after"] = doctor(command[0], env, projects[0])
    # A change between enumeration and completion must invalidate the barrier.
    moving = home / "moving"
    restore(last, restarted, moving)
    race = capture(moving, home / "race", between=lambda: (moving / "projects/changed").touch(exist_ok=False))
    check(report, "moving", latest, latest, "indeterminate", stable=race["stable"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--am", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    args = parser.parse_args()
    command = select_command([str(args.am), "serve-stdio"])
    if not re.fullmatch("[0-9a-f]{64}", args.sha256) or not hmac.compare_digest(digest(args.am), args.sha256):
        parser.error("binary digest mismatch")
    os.umask(0o077)
    home = Path(tempfile.mkdtemp(prefix="am-recovery-")).resolve()
    print(f"Evidence: {home}", flush=True)
    started = time.monotonic()
    report = {"case": "recovery", "binary_sha256": args.sha256, "script_sha256": digest(Path(__file__)),
              "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True, timeout=10).strip(),
              "platform": platform.platform(), "seed": 138,
              "queues": {}, "barriers": {}, "backups": {}, "doctor": {}, "cases": {}}
    try:
        # Reserve an unlistening port to prevent doctor discovering a shared HTTP service.
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            exercise(command, home, sock.getsockname()[1], report)
        require(hmac.compare_digest(digest(args.am), args.sha256), "binary changed")
    except Exception as exc:
        # No traceback, environment, SQL, RPC payloads or native diagnostics in evidence.
        import traceback
        report["error"] = {"type": type(exc).__name__,
                           "at": [[frame.name, frame.lineno] for frame in traceback.extract_tb(exc.__traceback__)]}
    cases = report["cases"]
    report["unrun"] = sorted(set(CASES) - cases.keys())
    report["totals"] = {"pass": sum(c["passed"] for c in cases.values()),
                        "fail": sum(not c["passed"] for c in cases.values()),
                        "unrun": len(report["unrun"])}
    report["elapsed_ms"] = round((time.monotonic() - started) * 1000)
    (home / "report.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
    print(report["totals"])
    return int("error" in report or cases.keys() != set(CASES) or bool(report["totals"]["fail"]))


if __name__ == "__main__":
    raise SystemExit(main())
