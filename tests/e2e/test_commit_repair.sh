#!/usr/bin/env bash
# Authenticated HTTP, real WBQ and Git faults, and an ordinary console shutdown.
# AM_E2E_AM_BIN=/absolute/path/to/am am e2e run --project . commit_repair
set -euo pipefail
CDPATH= cd -- "$(dirname -- "$0")/../.." || exit 1
export AM_E2E_AM_BIN="${AM_E2E_AM_BIN:-${CARGO_TARGET_DIR:-$PWD/target}/debug/am}"
python3 -B - <<'PY'
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import stat
import subprocess
import tempfile
import time
from contextlib import closing

from scripts.check_stdio_mailbox import (
    call_suppressed, check_message_copy, checked_message_id, error_signals,
    ordinary_parent, read_catalog, require, session,
)


binary = Path(os.environ["AM_E2E_AM_BIN"]).absolute()
require(binary.name == "am" and binary.is_file(), "set AM_E2E_AM_BIN to the candidate am")


def pin():
    checksum = hashlib.sha256()
    with binary.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(chunk)
    return checksum.hexdigest()


sha = pin()
require(sha == os.environ.get("AM_EXPECT_BINARY_SHA256", sha), "am digest mismatch")
home = Path(tempfile.mkdtemp(prefix="am-commit-", dir=ordinary_parent())).resolve()
root, project, scratch = home / "archive", home / "ordinary", home / "scratch"
db = home / "mail.sqlite3"
journal = root / ".git/agent-mail-commit-repair"
for path in (root, project, scratch):
    path.mkdir()
env = dict(HOME=str(home), PATH=os.environ["PATH"], TMPDIR=str(scratch),
           DATABASE_URL=f"sqlite:///{db}", STORAGE_ROOT=str(root),
           GIT_CONFIG_NOSYSTEM="1", AM_NO_UPDATE_CHECK="1", AM_ARCHIVE_BATCH_MS="2500",
           HTTP_HOST="127.0.0.1", HTTP_PORT="0")
for key in ("DATA", "CONFIG", "STATE", "CACHE"):
    env[f"XDG_{key}_HOME"] = str(home / key.lower())
command = [str(binary), "serve-http"]
report = dict(case="commit-repair")
receipts = {}
started = time.monotonic()
passed = []
artifacts = Path(os.environ.get("AM_E2E_ARTIFACT_DIR", home))
artifacts.mkdir(parents=True, exist_ok=True)
log = artifacts / "commit-repair.jsonl"


def event(case, **data):
    row = dict(case=case, seconds=round(time.monotonic() - started, 3), sha256=sha, **data)
    with log.open("a") as stream:
        print(json.dumps(row), file=stream)
    print(json.dumps(row), flush=True)
    if data.get("status") == "pass":
        passed.append(case)


def git(*args):
    return subprocess.check_output(["git", "-C", root, *args], timeout=15, env=env)


def wait_for(label, predicate, seconds=25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.15)
    raise AssertionError(f"deadline exceeded waiting for {label}")


def entries():
    return list(journal.glob("*.json"))


def queue():
    return call("health_check")["queues"]["commit_coalescer"]


def send(subject):
    body = "Delivery " + str(len(receipts))
    sent = call("send_message", project_key=slug, sender_name="GreenLake", to=["RedStone"],
                subject=subject, body_md=body)
    delivery, = sent["deliveries"]
    mid = checked_message_id(delivery["payload"]["id"])
    require(mid not in receipts, "duplicate receipt")
    receipts[mid] = (subject, body)
    return mid


def committed(mid):
    paths = git("ls-tree", "-r", "--name-only", "HEAD", f"projects/{slug}/messages")
    return any(p.endswith(f"__{mid}.md") for p in paths.decode().splitlines())


def verify_history():
    git("fsck", "--full")
    head = git("rev-parse", "HEAD").decode().strip()
    files = git("ls-tree", "-r", "--name-only", head).decode().splitlines()
    # Both calls are after graceful shutdown. Even read-only stock SQLite
    # may create a shared-memory sidecar, so examine a private family copy.
    copy = Path(tempfile.mkdtemp(dir=scratch)) / db.name
    shutil.copyfile(db, copy)
    wal = db.with_name(db.name + "-wal")
    if wal.is_file():
        shutil.copyfile(wal, copy.with_name(wal.name))
    with closing(sqlite3.connect(copy.as_uri() + "?mode=ro", uri=True)) as conn:
        require(conn.execute("PRAGMA integrity_check").fetchall() == [("ok",)], "SQLite integrity")
        messages = {mid: (subject, body) for mid, subject, body in
                    conn.execute("SELECT id,subject,body_md FROM messages")}
        reservations = conn.execute(
            "SELECT id,path_pattern,released_ts IS NOT NULL FROM file_reservations").fetchall()
        require(reservations == [(lease["id"], "src/held.rs", 1)], "wrong reservation history")
    archived = json.loads(git("show", f"{head}:{path.relative_to(root)}"))
    require(archived["id"] == lease["id"] and archived["released_ts"], "uncommitted release")
    for mid, delivery in receipts.items():
        require(messages[mid] == delivery, "SQLite receipt mismatch")
    for folder in ("messages/", "agents/GreenLake/outbox/", "agents/RedStone/inbox/"):
        copies = [p for p in files if p.startswith(f"projects/{slug}/{folder}") and p.endswith(".md")]
        ids = [int(p.rsplit("__", 1)[1][:-3]) for p in copies]
        require(sorted(ids) == sorted(messages), "Git and SQLite message IDs differ")
        for filename, mid in zip(copies, ids):
            check_message_copy(git("show", f"{head}:{filename}"), mid, *messages[mid], slug, project, folder)
    return len(messages)


def cli(*args):
    output = subprocess.check_output([binary, *args, "--json"], cwd=project, env=env, timeout=60)
    return json.loads(output)


event("start", fixture=str(home))
with session(command, project, env, report) as (request, call):
    catalog = read_catalog(request)
    slug = call("ensure_project", human_key=str(project))["slug"]
    for name in ("GreenLake", "RedStone"):
        call_suppressed(call, catalog, "register_agent", project_key=slug, name=name,
                        program="codex-cli", model="test")
    rejected = request("tools/call", name="file_reservation_paths", arguments=dict(
        project_key=slug, agent_name="GreenLake", paths=["bad\0.rs"], ttl_seconds=3600))
    require(rejected.get("isError") and "nul_in_path" in error_signals(json.dumps(rejected).encode()),
            "NUL reservation did not produce the expected rejection")
    marker = send("Before\0After")
    wait_for("NUL message", lambda: committed(marker))
    require("Before␀After" in git("log", "--format=%B").decode(), "NUL rendered incorrectly")
    git("fsck", "--full")
    event("nul", status="pass", message_id=marker)

    # An exclusive obstruction on the current branch is a repository fault.
    # It must not consume the per-request poison budget.
    ref = git("symbolic-ref", "HEAD").decode().strip()
    require(ref.startswith("refs/heads/") and ".." not in ref, "unexpected private branch")
    lock = root / ".git" / (ref + ".lock")
    wait_for("initial drain", lambda: queue()["pending_requests"] == 0)
    baseline = queue()
    lock.mkdir()
    try:
        retained = send("Temporary ref outage")
        wait_for("repository failure", lambda: queue()["errors_total"] > baseline["errors_total"])
        stalled = queue()
        require(stalled["pending_requests"] > 0 and stalled["retired_requests_total"] == 0
                and not entries() and not committed(retained), "lost or parked outage work")
    finally:
        lock.rename(scratch / "retained-ref-obstruction")
    wait_for("automatic retry", lambda: committed(retained))
    wait_for("outage drain", lambda: queue()["pending_requests"] == 0)
    require(not entries(), "a transient outage wrote a repair record")
    event("outage", status="pass", message_id=retained)

    # Preserve the real reservation, then obstruct its individual commit
    # source while healthy mail is submitted to the same coalescer.
    reservation = call("file_reservation_paths", project_key=slug, agent_name="GreenLake",
                       paths=["src/held.rs"], ttl_seconds=3600, exclusive=True)
    lease, = reservation["granted"]
    reservations = root / f"projects/{slug}/file_reservations"
    path, = wait_for("reservation publication", lambda: list(reservations.glob("id-*.json")))
    require(json.loads(path.read_bytes())["id"] == lease["id"], "wrong reservation artifact")
    saved = scratch / "original-reservation"
    path.rename(saved)
    path.mkdir()
    try:
        peer = send("Healthy peer")
        wait_for("healthy commit during obstruction", lambda: committed(peer))
        require(not entries() and queue()["pending_requests"] > 0,
                "healthy commit did not precede retirement")
        event("peer", status="pass", message_id=peer)
        record, = wait_for("private repair file", entries, 120)
        mode = record.lstat().st_mode
        require(stat.S_IMODE(mode) == 0o600 and stat.S_ISREG(mode), "unsafe repair file")
        evidence = json.loads(record.read_bytes())
        require(evidence["version"] == 1 and record.stem == evidence["request_id"]
                and str(path.relative_to(root)) in evidence["rel_paths"]
                and evidence["request_or_author_failures"] == 8, "wrong repair attribution")
        wait_for("retirement", lambda: queue()["retired_requests_total"] == 1)
        parked = queue()
        require(parked["pending_requests"] == 0 and parked["warning"]
                and parked["enqueued_total"] == parked["drained_total"] + 1,
                "parking incorrectly credited as a successful drain")
        event("parked", status="pass", failures=evidence["request_or_author_failures"])
    finally:
        path.rename(scratch / "retained-source-obstruction")
        saved.rename(path)
    require(call("health_check")["queues"]["wbq"]["drained_total"] > 0, "WBQ never drained")
    call("release_file_reservations", project_key=slug, agent_name="GreenLake",
         file_reservation_ids=[lease["id"]])

before = verify_history()
with session(command, project, env, report) as (_, call):
    after = queue()
    event("restart", current_retirements=after["retired_requests_total"],
          inventory=after.get("repair_inventory"), warning=after["warning"])
    require(after["retired_requests_total"] == 0 and after["warning"]
            and after.get("repair_inventory") == {"record_files": 1, "complete": True},
            "restart lost retained evidence or inflated current counters")
    later = send("Write after restart")
    wait_for("post-restart delivery", lambda: committed(later))
require(report["exits"] == [0, 0] and report["unauthenticated"] == [401, 401], "transport error")
require(verify_history() == before + 1, "restart changed acknowledged history")
require(json.loads(record.read_bytes()) == evidence, "repair evidence changed")
robot = cli("robot", "health")
require(any(p["name"] == "commit_repair" and p["status"] == "degraded"
            for p in robot["probes"]), "offline health missed repair evidence")
check = cli("doctor", "check")
checks = {item["check"]: item["status"] for item in check["checks"]}
require(all(checks.get(name) == "ok" for name in
            ("archive_db_parity", "archive_hygiene", "storage_root_git_repo"))
        and "agent-mail-commit-repair" not in json.dumps(check["checks"]),
        "doctor classified private repair metadata as archive damage")
require(cli("doctor", "archive-verify")["finding_count"] == 0, "doctor archive mismatch")
require(pin() == sha, "binary changed during verification")
event("recovery", status="pass", messages=before + 1, doctor_healthy=check["healthy"],
      robot_overall=robot["overall"])
print(f"Pass: {len(passed)}  Fail: 0  Skip: 0")
PY
