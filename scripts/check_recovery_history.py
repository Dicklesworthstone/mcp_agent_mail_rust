"""Compare private synthetic mail with its independent recovery sources (br-kp1in.138).

Run from the repository root with python3 -B -m scripts.check_recovery_history.
With --am the harness creates its own empty mailbox. With --join it checks
private, already captured E2E witnesses without opening a live mailbox.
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
import stat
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


# A client case is local to the recorder. It is never a message subject, a
# retry key, or a server parameter. Resolve parent cases through actual replies.
DELIVERY = ("project", "thread", "sender", "recipient", "role", "attachment_sha256")
LEASE_STATE = ("lease_id", "holder", "lease_path", "lease_generation", "released")
STORE = DELIVERY + LEASE_STATE + ("read", "ack")
RECOVERABLE = {
    "delivery": DELIVERY,
    "reader": DELIVERY + ("read", "ack", "read_after", "ack_after"),
    "db": STORE + ("retry_key",),
    "git": STORE,
    "backup": STORE + ("retry_key",),
}


def write_intent(directory, run, suite, timestamp, fixture_fingerprint_sha256,
                 candidate_sha256, cases, readers, backup_cutoff):
    """Call before dispatch. Retain the returned pin outside the producer directory."""
    intent = dict(schema_version=1, run=run, suite=suite, timestamp=timestamp,
                  fixture_fingerprint_sha256=fixture_fingerprint_sha256,
                  candidate_sha256=candidate_sha256, cases=cases, readers=readers,
                  backup_cutoff=backup_cutoff, recorded_ns=time.time_ns())
    raw = json.dumps(intent, sort_keys=True, allow_nan=False).encode()
    fd = os.open(directory / "history-intent.json", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(raw)
        stream.flush()
        os.fsync(stream.fileno())
    return hashlib.sha256(raw).hexdigest()


def pinned_json(path, sha256, size=None):
    # Only fixed filenames under the supplied root. Never follow a manifest's
    # arbitrary paths, including symlinks and FIFOs, or hash then reopen.
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), "file")
        limit = 16 * 1024 * 1024
        raw = stream.read(limit + 1)
    require(len(raw) <= limit and (size is None or len(raw) == size), "size")
    require(hmac.compare_digest(hashlib.sha256(raw).hexdigest(), sha256), "digest")
    return json.loads(raw, object_pairs_hook=unique_object)


def sha(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value) is not None


def oid(value):
    return isinstance(value, str) and re.fullmatch("(?:[0-9a-f]{40}|[0-9a-f]{64})", value) is not None


def names(record, *keys):
    return all(isinstance(record[k], str) and record[k] for k in keys)


def join_inputs(directory, bundle_hash, intent_hash):
    bundle = pinned_json(directory / "bundle.json", bundle_hash)
    schema = bundle["schema"]
    require(type(schema["major"]) is type(schema["minor"]) is int and
            schema == dict(name="mcp-agent-mail-artifacts", major=1, minor=0), "schema")
    counts = bundle["counts"]
    require(all(type(counts[k]) is int for k in ("total", "pass", "fail", "skip")) and counts["total"] > 0 and
            counts == {"total": counts["total"], "pass": counts["total"], "fail": 0, "skip": 0},
            "incomplete suite")

    def read(name):
        entry, = (item for item in bundle["files"] if item["path"] == name)
        require(type(entry["bytes"]) is int and entry["bytes"] > 0, "size")
        if name == "history-intent.json":
            require(hmac.compare_digest(entry["sha256"], intent_hash), "intent")
        return pinned_json(directory / name, entry["sha256"], entry["bytes"])

    intent = read("history-intent.json")
    observed = read("history-observations.json")
    for name in ("summary", "fixtures"):
        path = name + ".json"
        require(bundle["artifacts"][name] == dict(path=path, schema=name + ".v1"), "artifact")
        artifact = read(path)
        require(type(artifact["schema_version"]) is int and artifact["schema_version"] == 1 and
                all(artifact[k] == bundle[k] for k in ("suite", "timestamp")), "mixed bundle")
        if name == "summary":
            require(all(type(artifact[k]) is int and artifact[k] == counts[k] for k in counts) and
                    all(artifact[k] == bundle[k] for k in ("started_at", "ended_at")), "summary")
        else:
            require(artifact["fixture_ids"] == [intent["fixture_fingerprint_sha256"]], "fixture")
    run = intent["run"]  # RunReport.evidence (ReleaseRunEvidence)
    revision = run["source_inputs"]["revision"]
    require(type(intent["schema_version"]) is type(observed["schema_version"]) is int and
            intent["schema_version"] == observed["schema_version"] == 1 and
            names(intent, "suite", "timestamp") and intent["suite"] == bundle["suite"] and
            isinstance(run["required_suites"], list) and intent["suite"] in run["required_suites"] and
            intent["timestamp"] == bundle["timestamp"] and names(run, "run_id", "target", "directory") and
            isinstance(run["features"], list) and isinstance(run["required_incident_cases"], dict) and
            oid(revision) and revision == bundle["git"]["commit"] and
            sha(run["source_inputs"]["overlay_sha256"]) and sha(run["runner_executable_sha256"]) and
            sha(intent["fixture_fingerprint_sha256"]) and sha(intent["candidate_sha256"]), "identity")
    return intent, observed


def client_cases(cases, readers):
    expected = {}
    for case in cases:
        key = case["case"]
        require(names(case, "case", "project", "thread", "sender", "recipient", "holder", "lease_path")
                and key not in expected and (case["parent"] is None or case["parent"] in expected),
                "client case")
        require(case["role"] in ("to", "cc", "bcc") and type(case["released"]) is bool and
                (case["attachment_sha256"] is None or sha(case["attachment_sha256"])) and
                (case["retry_key"] is None or names(case, "retry_key")), "fields")
        checked_message_id(case["lease_id"])
        checked_message_id(case["lease_generation"])
        expected[key] = dict(case, read=False, ack=False)
    seen = set()
    for plan in readers:
        require(names(plan, "interface", "agent", "project") and isinstance(plan["hidden"], list)
                and isinstance(plan["effects"], dict), "reader")
        hidden = set(plan["hidden"])
        visible = expected.keys() - hidden
        require(hidden <= expected.keys() and plan["effects"].keys() <= visible and
                all(effect in ("read", "ack") for effect in plan["effects"].values()), "effects")
        seen.update(visible)
    require(seen == expected.keys(), "no authorized reader")
    return expected


def join_history(directory, bundle_hash, intent_hash):
    """Join client-authorized rows, in dispatch and then observation order."""
    start = time.monotonic()
    report = {"schema_version": 1, "verdict": "indeterminate", "layer": "bundle",
              "field": "identity", "totals": {"pass": 0, "fail": 0, "unrun": 0},
              "git_unknown": ["retry_key"], "readers": []}
    totals = report["totals"]
    try:
        intent, observed = join_inputs(directory, bundle_hash, intent_hash)
        report.update(bundle_sha256=bundle_hash, revision=intent["run"]["source_inputs"]["revision"])
        report.update(layer="client", field="cases")
        cases = intent["cases"]
        readers = intent["readers"]
        cutoff = intent["backup_cutoff"]
        require(isinstance(cases, list) and cases and isinstance(readers, list) and readers
                and type(cutoff) is int and 0 < cutoff <= len(cases), "empty history")
        totals["unrun"] = len(cases) * (3 + len(readers)) + cutoff
        expected = client_cases(cases, readers)
        report.update(layer="sources", field="pins")
        pins = observed["pins"]
        generation = pins["db_generation"]
        require(isinstance(generation, str) and generation and oid(pins["git_oid"]) and
                sha(pins["db_sha256"]) and sha(pins["backup_sha256"]), "source pins")
        ids, delivered = {}, set()
        recorded = intent["recorded_ns"]
        require(type(recorded) is int and recorded > 0, "clock")

        def check(layer, witness, wanted, *, after=None, reader=None):
            report.update(layer=layer, field="complete")
            require(witness["complete"] is True, "incomplete witness")
            report["field"] = "identity"
            require(witness["intent_sha256"] == intent_hash and
                    witness["candidate_sha256"] == intent["candidate_sha256"] and
                    witness["run_id"] == intent["run"]["run_id"], "mixed run")
            report["field"] = "db_generation"
            require(witness["db_generation"] == generation, "stale generation")
            report["field"] = "cutoff"
            require(type(witness["cutoff"]) is int and witness["cutoff"] == len(wanted), "cutoff")
            if layer in ("db", "git", "backup"):
                pin = {"git": "git_oid", "db": "db_sha256", "backup": "backup_sha256"}[layer]
                report["field"] = pin
                require(witness[pin] == pins[pin], "unbound source")
            if layer in ("delivery", "reader"):
                report["field"] = "timing"
                begin, end = witness["start_ns"], witness["end_ns"]
                require(type(begin) is type(end) is int and after <= begin <= end, "stale read")
            if reader is not None:
                report["field"] = "reader"
                require(all(witness[k] == reader[k] for k in ("interface", "agent", "project")) and
                        type(witness["consumes"]) is bool and witness["consumes"] == bool(reader["effects"]),
                        "reader")
                report["readers"].append(dict(elapsed_ns=end - begin, consumes=witness["consumes"]))
            report["field"] = "cases"
            rows = witness["rows"]
            indexed = {row["case"]: row for row in rows}
            require(wanted.keys() <= indexed.keys(), "missing case")
            if len(rows) != len(wanted):
                return False
            for ordinal, (key, case) in enumerate(wanted.items(), 1):
                report["case_number"] = ordinal
                row = indexed[key]
                fields = RECOVERABLE[layer]
                if layer == "delivery":
                    report["field"] = "message_id"
                    mid = checked_message_id(row["message_id"])
                    if mid in delivered:
                        return False
                    delivered.add(mid)
                    ids[key] = mid
                if reader is not None:
                    visible = key not in reader["hidden"]
                    report["field"] = "visible"
                    if row["visible"] is not visible:
                        return False
                    if not visible:
                        if set(row) != {"case", "visible"}:
                            return False
                        totals["pass"] += 1
                        totals["unrun"] -= 1
                        continue
                    effect = reader["effects"].get(key)
                    case["read_after"] = case["read"] or effect in ("read", "ack")
                    case["ack_after"] = case["ack"] or effect == "ack"
                target = dict(case, message_id=ids[key], parent_id=ids.get(case["parent"]))
                for name in ("message_id", "parent_id", *fields):
                    report["field"] = name
                    if type(row[name]) is not type(target[name]) or row[name] != target[name]:
                        return False
                allowed = {"case", "message_id", "parent_id", *fields}
                if reader is not None:
                    allowed.add("visible")
                if row.keys() - allowed:
                    report["field"] = "retry_key" if "retry_key" in row and layer == "git" else "extra_fields"
                    return False
                if reader is not None:
                    case.update(read=case["read_after"], ack=case["ack_after"])
                totals["pass"] += 1
                totals["unrun"] -= 1
            report.pop("case_number", None)
            return True

        # The backup barrier precedes consuming readers. Freeze its prefix,
        # including receipt state, even when the live image advances later.
        backup = deepcopy(dict(list(expected.items())[:cutoff]))
        report.update(layer="delivery", field="coverage")
        matched = check("delivery", observed["delivery"], expected, after=recorded)
        if matched:
            finished = observed["delivery"]["end_ns"]
            report.update(layer="reader", field="coverage")
            require(isinstance(observed["readers"], list) and
                    len(readers) == len(observed["readers"]), "unavailable reader")
            for index, (plan, witness) in enumerate(zip(readers, observed["readers"], strict=True), 1):
                report["reader_number"] = index
                if not check("reader", witness, expected, after=finished, reader=plan):
                    matched = False
                    break
                finished = witness["end_ns"]
            if matched:
                report.pop("reader_number", None)
        for layer in ("db", "git", "backup"):
            if matched:
                report.update(layer=layer, field="coverage")
                matched = check(layer, observed[layer], backup if layer == "backup" else expected)
        if matched:
            require(totals["unrun"] == 0, "incomplete")
            report.update(verdict="match", layer=None, field=None)
        else:
            totals["fail"] += 1
            totals["unrun"] -= 1
            report["verdict"] = "mismatch"
    except (AssertionError, KeyError, IndexError, OSError, TypeError, ValueError, RecursionError):
        # Diagnostic strings may contain raw payloads, agent names or filenames.
        pass
    report["elapsed_ms"] = round((time.monotonic() - start) * 1000)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--am", type=Path)
    mode.add_argument("--join", type=Path, help="directory containing a pinned native E2E bundle")
    parser.add_argument("--intent-sha256", help="client pin retained before dispatch")
    parser.add_argument("--sha256", required=True)
    args = parser.parse_args()
    if args.join is not None:
        if not sha(args.intent_sha256) or not sha(args.sha256):
            parser.error("supply --intent-sha256 and --sha256 for --join")
        report = join_history(args.join, args.sha256, args.intent_sha256)
        print(json.dumps(report, sort_keys=True))
        return {"match": 0, "mismatch": 1, "indeterminate": 2}[report["verdict"]]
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
