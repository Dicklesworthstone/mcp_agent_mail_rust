#!/usr/bin/env python3
"""Queued work happens once, whatever is lost on the way (br-kp1in.148).

Runs one real `am` server on a private mailbox and cuts queued sends,
acknowledgements and lease releases at chosen points:

  send     the server stores the message and its answer is lost; the client is
           killed between the send and its receipt; two replays run at once;
           the same words are queued in a second outage; the artifact is torn,
           or older than the server's retry record
  hangup   the server closes the connection in the middle of its answer
  ack      the database is locked; the server is killed after it applied the
           acknowledgement but before it recorded that
  release  the same two cuts, with another agent holding the path afterwards;
           the leases are also read from Git and the guard is asked
  together one outage queues all three, one crash falls after all three took
           effect and before any was recorded; meanwhile a new session of the
           same agent has taken the path again
  refused  acknowledgements that can never be applied: two share one key, the
           message is gone, the record was altered or has a newer version

Every outcome is read back from SQLite, Git and the journals with this script's
own code, not from what the program printed.

Usage: queued_work_once.py <am> <new work directory> [send|hangup|ack|release|together|refused ...]
Exit 0: every check passed. 1: a check failed. 2: usage.
"""

from __future__ import annotations

import fcntl
import hashlib
import http.client
import http.server
import json
import os
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import threading
import time
from contextlib import ExitStack, contextmanager
from datetime import datetime, timedelta, timezone
from pathlib import Path

from release_smoke import Arm, check, log, verdict

SENDER, READER, OTHER = "BlueLake", "RedPeak", "GreenStone"
# The server looks for queued work every 30 s.
WORKER_WAIT_S = 100


class Proxy:
    """Sits between the command line and the server and loses what it is told to.

    mode: "pass"; "refuse" resets a tool call without forwarding it; "lose"
    forwards it and resets instead of answering; "hangup" forwards it and closes
    half way through the answer; "hold" keeps the answer until `release` is set."""

    def __init__(self, server_port: int):
        self.mode = "pass"
        self.answered = 0
        self.release = threading.Event()
        self.lock = threading.Lock()
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args) -> None:
                pass

            def reset(self) -> None:
                # Without lingering, closing sends RST rather than FIN.
                self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                                           struct.pack("ii", 1, 0))
                self.connection.close()
                self.close_connection = True

            def do_POST(self) -> None:  # noqa: N802 (http.server's name)
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                mode = proxy.mode if b'"tools/call"' in body else "pass"
                if mode == "refuse":
                    self.reset()
                    return
                upstream = http.client.HTTPConnection("127.0.0.1", server_port, timeout=120)
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() not in ("host", "connection", "content-length")}
                upstream.request("POST", self.path, body=body, headers=headers)
                answer = upstream.getresponse()
                data = answer.read()
                if mode != "pass":
                    with proxy.lock:
                        proxy.answered += 1
                if mode == "hold":
                    proxy.release.wait(120)
                if mode == "lose":
                    self.reset()
                    return
                try:
                    self.send_response(answer.status)
                    for name, value in answer.getheaders():
                        if name.lower() not in ("transfer-encoding", "connection",
                                                "content-length"):
                            self.send_header(name, value)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data[: len(data) // 2] if mode == "hangup" else data)
                    self.close_connection |= mode == "hangup"
                except OSError:
                    self.close_connection = True

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def set(self, mode: str) -> None:
        self.answered = 0
        self.release.clear()
        self.mode = mode

    def wait_answers(self, count: int, seconds: float) -> int:
        deadline = time.monotonic() + seconds
        while self.answered < count and time.monotonic() < deadline:
            time.sleep(0.05)
        return self.answered


class Bench:
    def __init__(self, binary: Path, root: Path):
        self.arm = Arm("queued-work", binary, root)
        self.arm.start(wait_for_readiness=True)
        self.proxy = Proxy(self.arm.port)
        self.queue = root / "storage" / "pending_sends"
        self.journals = root / "storage" / "degraded_intents"

    # -- what is really stored ---------------------------------------------
    def rows(self, sql: str, *params) -> list:
        with sqlite3.connect(f"file:{self.arm.db_path}?mode=ro", uri=True, timeout=30) as conn:
            return conn.execute(sql, params).fetchall()

    def delivered(self, subject: str) -> int:
        return self.rows(
            "SELECT COUNT(*) FROM messages m JOIN message_recipients r ON r.message_id = m.id "
            "JOIN agents a ON a.id = r.agent_id WHERE m.subject = ? AND a.name = ?",
            subject, READER)[0][0]

    def journal(self, name: str) -> list[dict]:
        path = self.journals / name
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def until(self, probe, seconds: float = WORKER_WAIT_S):
        deadline = time.monotonic() + seconds
        while True:
            value = probe()
            if value or time.monotonic() > deadline:
                return value
            time.sleep(0.25)

    # -- the program ---------------------------------------------------------
    def spawn(self, *args: str) -> subprocess.Popen:
        env = self.arm.env() | {
            "AGENT_MAIL_URL": f"http://127.0.0.1:{self.proxy.port}/mcp/",
            "HTTP_HOST": "127.0.0.1", "HTTP_PORT": str(self.proxy.port)}
        return subprocess.Popen([str(self.arm.binary), *args], cwd=self.arm.root, env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def run(self, *args: str) -> tuple[int, str, str]:
        proc = self.spawn(*args)
        out, err = proc.communicate(timeout=150)
        return proc.returncode, out, err

    def send(self, subject: str) -> tuple[int, str, str]:
        return self.run("mail", "send", "-p", self.arm.proj1, "--from", SENDER, "--to", READER,
                        "--subject", subject, "--body", "queued work", "--format", "json")

    def replay(self, artifact: Path) -> tuple[int, str, str]:
        return self.run("mail", "replay-queued", "--artifact", str(artifact), "--format", "json")

    def listed(self, kind: str) -> list[dict]:
        code, out, err = self.run("robot", "status", "--project", self.arm.proj1, "--agent",
                                  SENDER, "--format", "json")
        if code != 0:
            raise RuntimeError(f"robot status exited {code}: {err[:300]}")
        return [i for i in json.loads(out).get("queued_intents", []) if i["kind"] == kind]

    def artifacts(self) -> set[Path]:
        return {p for p in self.queue.glob("*.json")
                if not p.name.endswith((".sent.json", ".discarded.json"))}

    def queue_send(self, subject: str, mode: str) -> Path:
        """Fail one send in the given way and return the artifact it left."""
        before = self.artifacts()
        self.proxy.set(mode)
        code, _, err = self.send(subject)
        self.proxy.set("pass")
        new = self.artifacts() - before
        if code == 0 or len(new) != 1:
            raise RuntimeError(f"send was not queued: exit {code}, {len(new)} new: {err[:400]}")
        return new.pop()

    # -- cuts ------------------------------------------------------------------
    @contextmanager
    def database_locked(self):
        """Hold SQLite's writer lock from outside, as another process would."""
        conn = sqlite3.connect(self.arm.db_path, timeout=30, isolation_level=None)
        try:
            conn.execute("BEGIN IMMEDIATE")
            yield
        finally:
            conn.close()

    @contextmanager
    def journal_locked(self, name: str):
        """Hold a journal's lock, so finished work cannot be recorded in it."""
        with (self.journals / f".{name}.lock").open("a+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            yield

    # -- the archive and the guard -------------------------------------------
    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-C", str(self.arm.root / "storage"), *args], check=True,
                              capture_output=True, text=True, timeout=60).stdout

    def committed_leases(self, *leases: int) -> tuple[str, list[dict]]:
        """The leases as one commit records them; {} for one it does not hold."""
        commit = self.git("rev-parse", "HEAD").strip()
        names = self.git("ls-tree", "-r", "--name-only", commit, "projects").splitlines()
        found = []
        for lease in leases:
            mine = [n for n in names if f"/file_reservations/id-{lease}-g" in n]
            found.append(json.loads(self.git("show", f"{commit}:{mine[0]}"))
                         if len(mine) == 1 else {})
        return commit, found

    def guard(self, agent: str, path: str) -> tuple[int, str]:
        done = subprocess.run([str(self.arm.binary), "guard", "check", "--repo", self.arm.proj1],
                              input=path + "\n", env=self.arm.env() | {"AGENT_NAME": agent},
                              capture_output=True, text=True, timeout=60, check=False)
        return done.returncode, done.stdout + done.stderr

    def crash_and_restart(self) -> None:
        self.arm.kill(signal.SIGKILL)
        self.arm.start(wait_for_readiness=True)


def phase_send(b: Bench, c: list) -> None:
    receipt = lambda path: path.with_name(path.stem + ".sent.json")

    log("send: the server stored it, the answer was lost")
    lost = b.queue_send("answer lost", "lose")
    check(c, "a send whose answer was lost was stored", b.delivered("answer lost") == 1)
    check(c, "and is still listed as queued", len(b.listed("send_message")) == 1)
    code, out, err = b.replay(lost)
    check(c, "its replay succeeds", code == 0, err)
    check(c, "its replay does not deliver it again", b.delivered("answer lost") == 1,
          b.delivered("answer lost"))
    check(c, "it is no longer queued", receipt(lost).exists() and not b.listed("send_message"))
    code, _, err = b.replay(lost)
    check(c, "a repeated approval is a no-op", code == 0 and b.delivered("answer lost") == 1, err)

    log("send: killed between the send and its receipt")
    cut = b.queue_send("killed before receipt", "refuse")
    check(c, "a refused send stored nothing", b.delivered("killed before receipt") == 0)
    b.proxy.set("hold")
    client = b.spawn("mail", "replay-queued", "--artifact", str(cut), "--format", "json")
    reached = b.proxy.wait_answers(1, 60)
    client.kill()
    client.communicate()
    b.proxy.release.set()
    b.proxy.set("pass")
    check(c, "the cut fell after the send and before the receipt",
          reached == 1 and b.delivered("killed before receipt") == 1 and not receipt(cut).exists(),
          f"answers={reached} stored={b.delivered('killed before receipt')}")
    check(c, "the uncertain send is still listed", len(b.listed("send_message")) == 1)
    code, _, err = b.replay(cut)
    check(c, "the next replay settles it without a second copy",
          code == 0 and b.delivered("killed before receipt") == 1,
          f"exit={code} stored={b.delivered('killed before receipt')} {err}")

    log("send: two replays at once")
    raced = b.queue_send("two replays", "refuse")
    b.proxy.set("hold")
    clients = [b.spawn("mail", "replay-queued", "--artifact", str(raced), "--format", "json")
               for _ in range(2)]
    together = b.proxy.wait_answers(2, 6)
    b.proxy.release.set()
    codes = []
    for client in clients:
        _, err = client.communicate(timeout=150)
        codes.append((client.returncode, err[-200:]))
    b.proxy.set("pass")
    check(c, "two replays at once deliver one copy", b.delivered("two replays") == 1,
          f"stored={b.delivered('two replays')} sent together={together}")
    check(c, "both report success", all(code == 0 for code, _ in codes), codes)

    log("send: the same words in a second outage, and on purpose")
    again = b.queue_send("two replays", "refuse")
    check(c, "a second outage queues in its own slot", again != raced and receipt(raced).exists())
    code, _, err = b.replay(again)
    check(c, "and is delivered once more", code == 0 and b.delivered("two replays") == 2,
          f"stored={b.delivered('two replays')} {err}")
    code, _, err = b.send("two replays")
    check(c, "a deliberate repeat is a new message", code == 0 and b.delivered("two replays") == 3,
          f"stored={b.delivered('two replays')} {err}")

    log("send: older than the server's retry record")
    for subject, mode, stored in (("old and stored", "lose", 1), ("old and not stored", "refuse", 0)):
        old = b.queue_send(subject, mode)
        artifact = json.loads(old.read_text())
        artifact["created_ts"] = (datetime.now(timezone.utc) - timedelta(days=3)).isoformat()
        old.write_text(json.dumps(artifact))
        code, _, err = b.replay(old)
        if stored:
            check(c, "an old artifact with a stored match is refused, naming the message",
                  code != 0 and "may already have been delivered" in err, f"exit={code} {err}")
            check(c, "and stays queued", not receipt(old).exists()
                  and any(i["path"] == str(old) for i in b.listed("send_message")))
            code, _, err = b.run("mail", "discard-queued", "--artifact", str(old), "--reason",
                                 "delivered already", "--format", "json")
            check(c, "an audited discard retires it", code == 0 and not b.listed("send_message"),
                  err)
        check(c, f"{subject}: one copy", b.delivered(subject) == 1,
              f"exit={code} stored={b.delivered(subject)}")

    log("send: a torn artifact")
    torn = b.queue_send("torn", "refuse")
    whole = torn.read_bytes()
    torn.write_bytes(whole[: len(whole) // 2])
    listed = b.listed("send_message")
    check(c, "a torn artifact is listed as unreadable, not as delivered",
          len(listed) == 1 and listed[0]["summary"].startswith("UNREADABLE"), listed)
    code, _, _ = b.replay(torn)
    check(c, "its replay is refused and sends nothing", code != 0 and b.delivered("torn") == 0)
    later = b.queue_send("torn", "refuse")
    code, _, err = b.replay(later)
    check(c, "the same message can still be queued and delivered",
          later != torn and code == 0 and b.delivered("torn") == 1, err)
    check(c, "the torn artifact is left as evidence",
          torn.read_bytes() == whole[: len(whole) // 2])


def phase_hangup(b: Bench, c: list) -> None:
    log("hangup: the server stored it and closed half way through its answer")
    cut = b.queue_send("half an answer", "hangup")
    check(c, "a send whose answer was cut short was stored", b.delivered("half an answer") == 1)
    check(c, "and is listed as queued", len(b.listed("send_message")) == 1)
    code, _, err = b.replay(cut)
    check(c, "its replay settles it without a second copy",
          code == 0 and b.delivered("half an answer") == 1 and not b.listed("send_message"),
          f"exit={code} stored={b.delivered('half an answer')} {err}")


def markers(b: Bench, name: str, intent: dict) -> list[str]:
    return [r["status"] for r in b.journal(name) if r["kind"].endswith("_replay")
            and r["intent_id"] == intent["intent_id"]
            and r["intent_content_sha256"] == intent["content_sha256"]]


def new_intent(b: Bench, name: str, tool: str, args: dict, c: list) -> dict:
    """Queue one action behind a locked database and return its record."""
    known = {r["intent_id"] for r in b.journal(name) if r["kind"].endswith("_intent")}
    with b.database_locked():
        is_error, payload = b.arm.call(tool, args, timeout=120)
        found = [r for r in b.journal(name) if r["kind"].endswith("_intent")
                 and r["intent_id"] not in known]
    if is_error or len(found) != 1:
        raise RuntimeError(f"{tool} was not queued: {str(payload)[:400]}")
    check(c, f"{tool}: the answer says queued, not done", "queued" in json.dumps(payload).lower(),
          payload)
    return found[0]


def to_acknowledge(b: Bench, subject: str) -> int:
    is_error, payload = b.arm.call("send_message", {
        "project_key": b.arm.proj1, "sender_name": SENDER, "to": [READER],
        "subject": subject, "body_md": "please confirm", "ack_required": True})
    if is_error:
        raise RuntimeError(f"send failed: {payload}")
    return b.rows("SELECT id FROM messages WHERE subject = ?", subject)[0][0]


def acked(b: Bench, message_id: int):
    return b.rows("SELECT ack_ts FROM message_recipients WHERE message_id = ?", message_id)[0][0]


def phase_ack(b: Bench, c: list) -> None:
    name = "acknowledge_message.jsonl"

    for cut in (False, True):
        for key in (None, f"ack-key-{cut}"):
            label = f"{'killed before its marker' if cut else 'plain'}, {'keyed' if key else 'unkeyed'}"
            log(f"ack: {label}")
            message_id = to_acknowledge(b, f"ack {label}")
            args = {"project_key": b.arm.proj1, "agent_name": READER, "message_id": message_id}
            if key:
                args["idempotency_key"] = key
            intent = new_intent(b, name, "acknowledge_message", args, c)
            check(c, f"{label}: nothing is acknowledged while it is queued",
                  acked(b, message_id) is None)
            if cut:
                with b.journal_locked(name):
                    first = b.until(lambda: acked(b, message_id))
                    check(c, f"{label}: the cut fell after the effect and before the marker",
                          bool(first) and "replayed" not in markers(b, name, intent),
                          f"ack_ts={first} markers={markers(b, name, intent)}")
                    b.arm.kill(signal.SIGKILL)
                b.arm.start(wait_for_readiness=True)
            done = b.until(lambda: "replayed" in markers(b, name, intent))
            after = acked(b, message_id)
            check(c, f"{label}: it is applied and recorded", bool(done) and after is not None,
                  f"ack_ts={after} markers={markers(b, name, intent)}")
            if cut:
                check(c, f"{label}: replaying it kept the first acknowledgement time",
                      after == first, f"{first} -> {after}")
            check(c, f"{label}: it is recorded once and no longer queued",
                  markers(b, name, intent).count("replayed") == 1
                  and not b.listed("acknowledge_message"), markers(b, name, intent))


def phase_release(b: Bench, c: list) -> None:
    name = "release_file_reservations.jsonl"

    def reserve(agent: str, path: str) -> int:
        is_error, payload = b.arm.call("file_reservation_paths", {
            "project_key": b.arm.proj1, "agent_name": agent, "paths": [path],
            "ttl_seconds": 3600, "exclusive": True, "reason": "br-kp1in.148"})
        granted = payload.get("granted", []) if isinstance(payload, dict) else []
        if is_error or len(granted) != 1 or payload.get("conflicts"):
            raise RuntimeError(f"{agent} could not reserve {path}: {str(payload)[:400]}")
        return granted[0]["id"]

    def released(lease: int):
        rows = b.rows("SELECT COALESCE(r.released_ts, f.released_ts) FROM file_reservations f "
                      "LEFT JOIN file_reservation_releases r ON r.reservation_id = f.id "
                      "WHERE f.id = ?", lease)
        return rows[0][0]

    for cut in (False, True):
        label = "killed before its marker" if cut else "plain"
        log(f"release: {label}")
        path = f"src/{'cut' if cut else 'plain'}.rs"
        lease = reserve(SENDER, path)
        intent = new_intent(b, name, "release_file_reservations", {
            "project_key": b.arm.proj1, "agent_name": SENDER, "paths": [path]}, c)
        check(c, f"{label}: the lease is held while its release is queued",
              released(lease) is None)
        with b.journal_locked(name):
            first = b.until(lambda: released(lease))
            check(c, f"{label}: the lease is released with no marker yet",
                  bool(first) and "replayed" not in markers(b, name, intent),
                  f"released={first} markers={markers(b, name, intent)}")
            # The path is free, so another agent takes it before the old
            # release is known to be finished.
            newer = reserve(OTHER, path)
            if cut:
                b.arm.kill(signal.SIGKILL)
        if cut:
            b.arm.start(wait_for_readiness=True)
        done = b.until(lambda: "replayed" in markers(b, name, intent))
        check(c, f"{label}: it is recorded once and no longer queued",
              bool(done) and markers(b, name, intent).count("replayed") == 1
              and not b.listed("release_file_reservations"), markers(b, name, intent))
        check(c, f"{label}: replaying it kept the first release time", released(lease) == first,
              f"{first} -> {released(lease)}")
        check(c, f"{label}: the newer holder keeps the path", released(newer) is None,
              released(newer))

        def committed():
            commit, (old, new) = b.committed_leases(lease, newer)
            return (commit, old, new) if old.get("released_ts") and new else None

        in_git = b.until(committed)
        check(c, f"{label}: one commit holds the released lease and the newer one",
              bool(in_git) and in_git[1]["agent"] == SENDER and in_git[2]["agent"] == OTHER
              and in_git[1]["path_pattern"] == in_git[2]["path_pattern"] == path
              and in_git[2].get("released_ts") is None,
              in_git or b.committed_leases(lease, newer))
        generation = b.rows("SELECT generation_id FROM db_identity WHERE singleton = 0")[0][0]
        check(c, f"{label}: both name the generation of this database",
              bool(in_git and generation)
              and [each.get("db_generation") for each in in_git[1:]] == [generation] * 2,
              (generation, in_git))
        code, said = b.guard(SENDER, path)
        check(c, f"{label}: the guard stops the former holder and names the newer one",
              code == 1 and OTHER in said, f"exit={code} {said[:300]}")
        code, said = b.guard(OTHER, path)
        check(c, f"{label}: the guard lets the newer holder through", code == 0,
              f"exit={code} {said[:300]}")


def effects(b: Bench) -> dict[str, set]:
    """Everything queued work can change, as sets to subtract from each other."""
    return {
        "messages": {r[0] for r in b.rows("SELECT id FROM messages")},
        "acknowledged": set(b.rows("SELECT message_id, agent_id, ack_ts FROM message_recipients "
                                   "WHERE ack_ts IS NOT NULL")),
        "leases": {r[0] for r in b.rows("SELECT id FROM file_reservations")},
        "released": set(b.rows(
            "SELECT f.id, COALESCE(r.released_ts, f.released_ts) FROM file_reservations f "
            "LEFT JOIN file_reservation_releases r ON r.reservation_id = f.id "
            "WHERE COALESCE(r.released_ts, f.released_ts) IS NOT NULL")),
    }


def phase_together(b: Bench, c: list) -> None:
    acks, releases = "acknowledge_message.jsonl", "release_file_reservations.jsonl"
    kinds = ("send_message", "acknowledge_message", "release_file_reservations")
    path = "src/together.rs"

    def session() -> None:
        is_error, payload = b.arm.call("register_agent", {
            "project_key": b.arm.proj1, "program": "codex", "model": "gpt-5", "name": SENDER})
        if is_error:
            raise RuntimeError(f"register {SENDER}: {payload}")

    def reserve() -> int:
        is_error, payload = b.arm.call("file_reservation_paths", {
            "project_key": b.arm.proj1, "agent_name": SENDER, "paths": [path],
            "ttl_seconds": 3600, "exclusive": True, "reason": "br-kp1in.148"})
        granted = payload.get("granted", []) if isinstance(payload, dict) else []
        if is_error or len(granted) != 1:
            raise RuntimeError(f"could not reserve {path}: {str(payload)[:400]}")
        return granted[0]["id"]

    def waiting() -> list[int]:
        return [len(b.listed(kind)) for kind in kinds]

    log("together: one outage, one crash, and a new session of the same agent")
    message_id, lease = to_acknowledge(b, "together, to acknowledge"), reserve()
    # Another phase may have left a torn send behind on purpose.
    before, waiting_before = effects(b), waiting()
    with ExitStack() as journals:
        with b.database_locked():
            known = {name: len(b.journal(name)) for name in (acks, releases)}
            b.arm.call("acknowledge_message", {
                "project_key": b.arm.proj1, "agent_name": READER, "message_id": message_id},
                timeout=120)
            b.arm.call("release_file_reservations", {
                "project_key": b.arm.proj1, "agent_name": SENDER, "paths": [path]}, timeout=120)
            artifact = b.queue_send("together", "refuse")
            queued = {name: b.journal(name)[count:] for name, count in known.items()}
            now = waiting()
            check(c, "together: all three are queued", now == [n + 1 for n in waiting_before]
                  and [len(records) for records in queued.values()] == [1, 1],
                  (waiting_before, now, queued))
            check(c, "together: nothing took effect while they are", effects(b) == before)
            for name in known:
                journals.enter_context(b.journal_locked(name))
        done = b.until(lambda: acked(b, message_id)
                       and lease in {row[0] for row in effects(b)["released"]})
        b.proxy.set("lose")
        b.replay(artifact)
        b.proxy.set("pass")
        session()
        newer = reserve()
        cut = effects(b)
        b.arm.kill(signal.SIGKILL)
    intents = {name: records[0] for name, records in queued.items()}
    new = {what: cut[what] - before[what] for what in cut}
    check(c, "together: the crash fell after all three effects and before any record of them",
          bool(done) and newer != lease and b.delivered("together") == 1
          and not artifact.with_name(artifact.stem + ".sent.json").exists()
          and not any(markers(b, name, intent) for name, intent in intents.items()),
          f"done={done} leases={lease},{newer} new={new}")
    check(c, "together: exactly one message, one acknowledgement, one release and one new lease",
          len(new["messages"]) == 1 and [r[0] for r in new["acknowledged"]] == [message_id]
          and [r[0] for r in new["released"]] == [lease] and new["leases"] == {newer}, new)

    b.arm.start(wait_for_readiness=True)
    clients = [b.spawn("mail", "replay-queued", "--artifact", str(artifact), "--format", "json")
               for _ in range(2)]
    codes = []
    for client in clients:
        _, err = client.communicate(timeout=150)
        codes.append((client.returncode, err[-200:]))
    recorded = b.until(lambda: all("replayed" in markers(b, name, intent)
                                   for name, intent in intents.items()))
    after = effects(b)
    check(c, "together: both replays of the send succeed", all(code == 0 for code, _ in codes), codes)
    check(c, "together: doing it all again changed nothing", after == cut,
          {what: (after[what] ^ cut[what]) for what in cut})
    check(c, "together: the new session of the same agent keeps the path it took",
          newer not in {row[0] for row in after["released"]})
    check(c, "together: each is recorded once and none is queued any more",
          bool(recorded) and all(markers(b, name, intent) == ["replayed"]
                                 for name, intent in intents.items())
          and waiting() == waiting_before,
          (waiting_before, waiting(),
           {name: markers(b, name, intent) for name, intent in intents.items()}))


def phase_refused(b: Bench, c: list) -> None:
    name = "acknowledge_message.jsonl"

    def args(message_id: int, key: str | None = None) -> dict:
        given = {"project_key": b.arm.proj1, "agent_name": READER, "message_id": message_id}
        return given | ({"idempotency_key": key} if key else {})

    log("refused: one key for two acknowledgements")
    first, second = to_acknowledge(b, "shared key, first"), to_acknowledge(b, "shared key, second")
    known = len(b.journal(name))
    with b.database_locked():
        for message_id in (first, second):
            b.arm.call("acknowledge_message", args(message_id, "shared"), timeout=120)
        queued = [r for r in b.journal(name)[known:] if r["kind"].endswith("_intent")]
    if [r["message_id"] for r in queued] != [first, second]:
        raise RuntimeError(f"not queued in order: {queued}")
    b.until(lambda: all(markers(b, name, r) for r in queued))
    reasons = [r.get("error_detail") for r in b.journal(name)
               if r["kind"].endswith("_replay") and r["intent_id"] == queued[1]["intent_id"]]
    check(c, "shared key: the first is applied, the second given up with the reason",
          [markers(b, name, r) for r in queued] == [["replayed"], ["abandoned"]]
          and "IDEMPOTENCY_KEY_CONFLICT" in str(reasons),
          ([markers(b, name, r) for r in queued], reasons))
    check(c, "shared key: only the first message is acknowledged",
          acked(b, first) is not None and acked(b, second) is None,
          (acked(b, first), acked(b, second)))
    check(c, "shared key: no longer queued", not b.listed("acknowledge_message"))
    known = len(b.journal(name))
    with b.database_locked():
        is_error, payload = b.arm.call("acknowledge_message", args(second, "shared"), timeout=120)
    check(c, "shared key: a third call is refused at once and not queued",
          is_error and "IDEMPOTENCY_KEY_CONFLICT" in json.dumps(payload)
          and len(b.journal(name)) == known, payload)

    log("refused: the message is gone, and a record was altered")
    # The server refuses an unknown message at once, so such a record only
    # meets a database that has lost the message since.
    real, other = to_acknowledge(b, "altered, original"), to_acknowledge(b, "altered, target")
    path = b.journals / name
    with b.database_locked():
        b.arm.call("acknowledge_message", args(real), timeout=120)
        b.arm.kill(signal.SIGKILL)
    lines = path.read_text().splitlines()
    record = json.loads(lines[-1])
    if record.get("message_id") != real or signed(record) != record:
        raise RuntimeError(f"not the queued record, or another checksum: {lines[-1][:300]}")
    missing = b.rows("SELECT MAX(id) FROM messages")[0][0] + 1_000_000
    hopeless = signed(record | {"message_id": missing})
    altered = record | {"message_id": other}
    path.write_text("\n".join([*lines[:-1], json.dumps(hopeless), json.dumps(altered)]) + "\n")
    b.arm.start(wait_for_readiness=True)
    behind = to_acknowledge(b, "behind both")
    good = new_intent(b, name, "acknowledge_message", args(behind), c)
    done = b.until(lambda: "replayed" in markers(b, name, good))
    check(c, "gone or altered: a later acknowledgement is still applied",
          bool(done) and acked(b, behind) is not None, markers(b, name, good))
    b.crash_and_restart()
    time.sleep(35)  # one more round of the server
    left = b.listed("acknowledge_message")
    check(c, "gone message: it stays queued and visible, also after a crash",
          not markers(b, name, hopeless) and [i["id"] for i in left] == [hopeless["intent_id"]],
          f"markers={markers(b, name, hopeless)} listed={left}")
    check(c, "gone message: no row was made up for it",
          b.rows("SELECT COUNT(*) FROM message_recipients WHERE message_id = ?",
                 missing)[0][0] == 0)
    check(c, "altered record: it acknowledged neither message",
          acked(b, real) is None and acked(b, other) is None and not markers(b, name, altered),
          f"{acked(b, real)} {acked(b, other)} {markers(b, name, altered)}")

    log("refused: a record of a newer version")
    # From here on this journal stays stopped, so nothing may follow.
    with path.open("a") as journal:
        journal.write(json.dumps({"kind": "acknowledge_message_intent",
                                  "schema_version": 999}) + "\n")
    left = b.listed("acknowledge_message")
    check(c, "newer version: the status names the unreadable journal, not an empty queue",
          len(left) == 1 and left[0]["summary"].startswith("UNREADABLE journal"), left)


def signed(record: dict) -> dict:
    """The acknowledgement with the checksum the program gives it."""
    fields = ["schema_version", "kind", "created_ts", "project_key", "agent_name", "message_id",
              "failure"] + (["idempotency"] if record["schema_version"] == 2 else [])
    digest = hashlib.sha256(json.dumps({f: record[f] for f in fields}, separators=(",", ":"),
                                       ensure_ascii=False).encode()).hexdigest()
    return record | {"intent_id": digest[:16], "content_sha256": digest}


PHASES = {"hangup": phase_hangup, "send": phase_send, "ack": phase_ack,
          "release": phase_release, "together": phase_together, "refused": phase_refused}


def main() -> int:
    if len(sys.argv) < 3 or any(p not in PHASES for p in sys.argv[3:]):
        print(__doc__, file=sys.stderr)
        return 2
    binary, root = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    if binary.name != "am":
        # The program finds a mailbox's owner by this name (pool.rs).
        print("the program must be called am", file=sys.stderr)
        return 2
    root.mkdir(parents=True)
    checks: list = []
    started = time.monotonic()
    bench = Bench(binary, root)
    try:
        for project, name in ((bench.arm.proj1, SENDER), (bench.arm.proj1, READER),
                              (bench.arm.proj1, OTHER)):
            is_error, payload = bench.arm.call("register_agent", {
                "project_key": project, "program": "codex", "model": "gpt-5", "name": name})
            if is_error:
                raise RuntimeError(f"register {name}: {payload}")
            bench.arm.call("set_contact_policy", {
                "project_key": project, "agent_name": name, "policy": "open"})
        for phase in sys.argv[3:] or PHASES:
            try:
                PHASES[phase](bench, checks)
            except Exception as error:  # one phase must not hide the others
                check(checks, f"{phase}: ran to its end", False, repr(error))
    finally:
        bench.arm.kill(signal.SIGTERM)
        bench.proxy.release.set()
    report = {"binary": str(binary), "verdict": verdict(checks), "checks": checks,
              "passed": sum(k["ok"] for k in checks), "failed": sum(not k["ok"] for k in checks),
              "seconds": round(time.monotonic() - started, 1)}
    (root / "out" / "report.json").write_text(json.dumps(report, indent=1))
    log(f"{report['verdict']}: {report['passed']} passed, {report['failed']} failed, "
        f"{report['seconds']} s; {root / 'out' / 'report.json'}")
    return 0 if report["verdict"] == "PASS" else 1


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(main())
