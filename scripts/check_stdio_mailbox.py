"""Check stdio and authenticated HTTP mailboxes without recording RPC payloads."""

import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import select
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import ExitStack, closing, contextmanager


ATTACHMENT = b"Synthetic delivery attachment\n"
LEASE = "src/alpha.rs"
CONTACT = "Contact approved: GreenLake -> RedStone"
SUPPRESSION_TOOLS = ("register_agent", "create_agent_identity", "macro_start_session",
                     "macro_prepare_thread", "rotate_agent_token")
REFUSALS = {
    "missing-parent": (b"does not exist", b"no such file or directory"),
    "directory-alias": (b"symlink", b"not a directory"),
    "permission": (b"permission denied", b"read-only", b"not writable"),
    "inaccessible": (b"permission denied", b"access denied"),
    "locked": (b"[db-lock]", b"exclusively locked"),
    "damaged": (b"corrupt", b"not a database", b"integrity check failed", b"malformed"),
}


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def contains_credential(value):
    if isinstance(value, dict):
        return "registration_token" in value or any(map(contains_credential, value.values()))
    if isinstance(value, list):
        return any(map(contains_credential, value))
    if isinstance(value, str):
        if value.lstrip().startswith(("{", "[", '"')):
            try:
                return contains_credential(json.loads(value))
            except ValueError:
                pass
        return re.search(r"\bregistration_token\b", value) is not None
    return False


def verify_omission(tool, reply, result):
    require(not contains_credential(reply), "unexpected credential in a private-only reply")
    nested = tool in ("macro_start_session", "macro_prepare_thread")
    agent = result.get("agent") if nested else result
    require(isinstance(agent, dict) and agent.get("registration_token_returned") is False,
            "token omission marker missing")


def error_signals(sample):
    text = sample.lower()
    return [tag for tag in ("timed out", "timeout", "deadline", "pool exhausted",
                            "busy", "overload", "load shedding", "cancelled", "pressure",
                            "permission denied", "disk full", "corrupt_no_lock", "panic",
                            "database is locked", "too many open files", "not initialized",
                            "database_initializing", "connection setup started", "nul_in_path",
                            "blocking_dispatch_unattributed")
            if tag.encode() in text]


def record_startup(report, sample):
    # Never persist console bytes, command lines, or RPC error text.
    sample = re.sub(rb"\x1b\[[0-9;]*m", b"", sample)
    phases = re.findall(rb'startup_phase_finished phase="([a-z-]{1,40})"', sample)
    report.setdefault("phases", []).append([phase.decode("ascii") for phase in phases])
    report.setdefault("console_signals", []).append(error_signals(sample))
    if report["case"] == "escalation":
        report.setdefault("console_events", []).append({
            event: sample.count(f'event="{event}"'.encode()) for event in (
                "ack_escalation_deferred", "ack_ttl_scan", "quota_exceeded", "ack_overdue")})
        report["pages"] = [
            dict(cutoff_us=int(cutoff), scanned=int(scanned), consumed=int(consumed),
                 incomplete=incomplete == b"true")
            for cutoff, scanned, consumed, incomplete in re.findall(
                rb'event="ack_ttl_page" overdue_before_us=(\d{1,19}) scanned=(\d{1,6}) '
                rb'consumed=(\d{1,6}) lap_incomplete=(true|false)\b', sample)
        ]
    if report["case"] in REFUSALS:
        text = sample.lower()
        report["diagnosed"] = any(marker in text for marker in REFUSALS[report["case"]])
        report["unsafe_advice"] = any(marker in text for marker in (
            b"doctor repair --yes", b"kill ", b"stop the process holding",
        ))
        report["reported_corruption"] = b"corrupt_no_lock" in text


def record_workers(process, report):
    if report.get("case") != "workers":
        return
    # Only inspect our child. Linux truncates thread names to 15 bytes.
    counts = dict.fromkeys(("ack-ttl-scan", "tool-metrics-em", "file-res-cleanu",
                            "active-lease-re", "degraded-acknow", "degraded-releas", "degraded-replay"), 0)
    for entry in Path(f"/proc/{process.pid}/task").iterdir():
        try:
            name = (entry / "comm").read_text().strip()
        except FileNotFoundError:
            continue
        if name in counts:
            counts[name] += 1
    report.setdefault("worker_counts", []).append(counts)


@contextmanager
def stdio_exchange(command, project, env, report):
    process = subprocess.Popen(
        command, cwd=project, env=env, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    sample = bytearray()

    def drain():
        while chunk := process.stderr.read(16384):
            if len(sample) < 65536:
                sample.extend(chunk)

    reader = threading.Thread(target=drain, daemon=True)
    reader.start()

    def exchange(payload):
        process.stdin.write(json.dumps(payload).encode() + b"\n")
        process.stdin.flush()
        if "id" not in payload:
            return None
        require(select.select([process.stdout], [], [], 30)[0], "stdio response timed out")
        line = process.stdout.readline()
        require(line, f"EOF during {payload['method']}")
        return json.loads(line)

    try:
        yield exchange
        record_workers(process, report)
    finally:
        # A preflight refusal can close the pipe before initialize is flushed.
        # Even when close retries that write, collect the actual exit and
        # diagnostics. A broken pipe alone is never proof of a safe refusal.
        try:
            process.stdin.close()
        finally:
            exit_code = process.wait(timeout=30)
            process.stdout.close()
            reader.join(timeout=2)
            require(not reader.is_alive(), "stdio diagnostics did not drain")
            process.stderr.close()
            record_startup(report, sample)
            report.setdefault("exits", []).append(exit_code)
            require(exit_code == 0, f"stdio exit {exit_code}")


@contextmanager
def http_exchange(command, project, env, report, *, client_env=None):
    """Use the private server's console to request its ordinary graceful shutdown."""
    import fcntl
    import struct
    import termios

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    token = secrets.token_hex(32)
    if client_env is not None:
        client_env.update(HTTP_HOST="127.0.0.1", HTTP_PORT=str(port), HTTP_PATH="/mcp/",
                          AGENT_MAIL_TOKEN=token)
    child_env = dict(env, HTTP_BEARER_TOKEN=token, HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED="false",
                     TUI_ENABLED="true", TERM="xterm-256color", LANG="C.UTF-8")
    # A controlling terminal lets the real TUI flush the workers on 'q'.
    # Start the drain thread only after spawning, and join it before reopening.
    terminal, slave = os.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 140, 0, 0))

        def take_terminal():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        process = subprocess.Popen(
            [*command, "--host", "127.0.0.1", "--port", str(port), "--path", "/mcp/"],
            cwd=project, env=child_env, stdin=slave, stdout=slave, stderr=slave,
            preexec_fn=take_terminal,
        )
    except BaseException:
        os.close(terminal)
        raise
    finally:
        os.close(slave)

    read_errors = []
    sample = bytearray()

    def drain():
        try:
            while chunk := os.read(terminal, 16384):
                if len(sample) < 65536:
                    sample.extend(chunk)
        except OSError as error:
            # A closed PTY reports EIO on Linux.
            if error.errno != errno.EIO:
                read_errors.append(error.errno)

    reader = threading.Thread(target=drain, daemon=True)
    reader.start()

    def post(payload, authenticated):
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
                   "User-Agent": "mcp_agent_mail_rust-agent (mailbox verification)"}
        if authenticated:
            headers["Authorization"] = "Bearer " + token
        with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=30)) as connection:
            connection.request("POST", "/mcp/", json.dumps(payload).encode(), headers)
            response = connection.getresponse()
            return response.status, response.read()

    def exchange(payload):
        if payload["method"] == "initialize":
            deadline = time.monotonic() + 30
            while True:
                require(process.poll() is None, "HTTP server exited during startup")
                require(time.monotonic() < deadline, "HTTP startup timed out")
                try:
                    status, _ = post(payload, False)
                except ConnectionRefusedError:
                    time.sleep(0.1)
                    continue
                if status != 503:
                    break
                time.sleep(0.1)
            report.setdefault("unauthenticated", []).append(status)
            require(status == 401, "HTTP accepted or misclassified unauthenticated initialize")
        status, body = post(payload, True)
        if "id" not in payload:
            require(status in (200, 202, 204), "HTTP notification rejected")
            return None
        require(status == 200, f"HTTP status {status} during {payload['method']}")
        return json.loads(body)

    try:
        yield exchange
        record_workers(process, report)
    finally:
        try:
            if process.poll() is None:
                os.write(terminal, b"q")
            code = process.wait(timeout=45)
            report.setdefault("exits", []).append(code)
            require(code == 0, f"HTTP exit {code}")
        finally:
            reader.join(timeout=2)
            os.close(terminal)
            record_startup(report, sample)
            require(not reader.is_alive() and not read_errors, "HTTP console did not drain")


def rpc_result(response, sequence, operation, report):
    # Only the locally chosen operation and known error categories are safe to
    # print. A rejected request can echo credentials in any response field.
    if (isinstance(response, dict) and response.get("jsonrpc") == "2.0"
            and type(response.get("id")) is int and response["id"] == sequence
            and "error" not in response and isinstance(response.get("result"), dict)):
        return response["result"]
    error = response.get("error") if isinstance(response, dict) else None
    if isinstance(error, dict):
        report["rpc_error_signals"] = error_signals(json.dumps(error).encode())
        code = error.get("code")
        if type(code) is int and -32768 <= code <= -32000:
            report["rpc_error_code"] = code
    raise AssertionError(f"{operation} failed")


def uses_http(command):
    return command[1:] in (["serve"], ["serve-http"])


@contextmanager
def session(command, project, env, report, *, client_env=None):
    if uses_http(command):
        transport = http_exchange(command, project, env, report, client_env=client_env)
    else:
        transport = stdio_exchange(command, project, env, report)
    with transport as exchange:
        sequence = 0

        def request(method, **params):
            nonlocal sequence
            sequence += 1
            operation = params["name"] if method == "tools/call" else method
            started = time.monotonic()
            try:
                response = exchange(dict(jsonrpc="2.0", method=method, params=params, id=sequence))
                return rpc_result(response, sequence, operation, report)
            finally:
                if operation in ("fetch_inbox", "search_messages"):
                    report.setdefault("mailbox_calls", []).append(dict(
                        operation=operation, session=1 + len(report.get("exits", [])),
                        seconds=round(time.monotonic() - started, 4)))

        def call(tool, *, reject=False, **args):
            reply = request("tools/call", name=tool, arguments=args)
            if reject:
                require(reply.get("isError") and "isolated mailbox" in str(reply),
                        f"{tool} did not refuse a shared write")
                return None
            if reply.get("isError"):
                report["tool_error_signals"] = error_signals(json.dumps(reply).encode())
                raise AssertionError(f"{tool} failed")
            result = json.loads(reply["content"][0]["text"])
            if args.get("return_registration_token") is False or tool == "revoke_agent_token":
                verify_omission(tool, reply, result)
            return result

        info = request("initialize", protocolVersion="2024-11-05", capabilities={},
                       clientInfo=dict(name="mailbox-test", version="1"))
        report["version"] = info["serverInfo"]["version"]
        report["first_response"] = "initialize"
        exchange(dict(jsonrpc="2.0", method="notifications/initialized"))
        yield request, call


def read_catalog(request):
    catalog = {}
    cursors = set()
    page = request("tools/list")
    while True:
        require(isinstance(page, dict) and isinstance(page.get("tools"), list),
                "invalid tools/list page")
        for tool in page["tools"]:
            require(isinstance(tool, dict) and isinstance(tool.get("name"), str)
                    and tool["name"].strip(), "invalid tool name")
            require(tool["name"] not in catalog, "duplicate tool in tools/list")
            schema = tool.get("inputSchema")
            require(isinstance(schema, dict) and isinstance(schema.get("properties", {}), dict),
                    "invalid tool input schema")
            catalog[tool["name"]] = schema.get("properties", {})
        cursor = page.get("nextCursor")
        if cursor is None:
            return catalog
        require(isinstance(cursor, str) and cursor and cursor not in cursors and page["tools"],
                "tools/list pagination stopped making progress")
        cursors.add(cursor)
        page = request("tools/list", cursor=cursor)


def supports_suppression(catalog, tool):
    """Accept only the boolean and nullable boolean shapes used by this server."""
    properties = catalog.get(tool)
    if not isinstance(properties, dict):
        return False
    option = properties.get("return_registration_token")
    if not isinstance(option, dict) or option.keys() - {"type", "description", "title", "default"}:
        return False
    return option.get("type") in ("boolean", ["boolean"], ["boolean", "null"], ["null", "boolean"])


def call_suppressed(call, catalog, tool, **args):
    require(supports_suppression(catalog, tool), f"{tool} suppression unavailable on this build")
    return call(tool, return_registration_token=False, **args)


def check_identity(request, call, catalog, project, report):
    """Never expose raw replies. Even the legacy negative control stays in memory."""
    supported = report["suppression"]
    key = str(project)
    identity = dict(program="codex-cli", model="test")
    options = dict(project_key=key, **identity)
    name = "GreenLake"
    call("ensure_project", human_key=key)
    if supported["register_agent"]:
        first = call_suppressed(call, catalog, "register_agent", name=name, **options)
        updated = call_suppressed(call, catalog, "register_agent", name=name,
                                  task_description="updated", **options)
        require(first["id"] == updated["id"] and updated["task_description"] == "updated",
                "registration did not update the same agent")
        report["register_create_update"] = True
    else:
        # Separate, private compatibility probe. An old server can accept an
        # unknown false option and still put a bearer credential in its reply.
        reply = request("tools/call", name="register_agent",
                        arguments=dict(name=name, return_registration_token=False, **options))
        report["legacy_returned_credential"] = contains_credential(reply)
        report["legacy_rejected"] = bool(reply.get("isError"))
    if supported["create_agent_identity"]:
        created = call_suppressed(call, catalog, "create_agent_identity",
                                  name_hint="RedStone", **options)
        require(created["name"] == "RedStone", "wrong created agent")
        report["create_omitted"] = True
    if supported["macro_start_session"]:
        session_payload = call_suppressed(call, catalog, "macro_start_session", human_key=key,
                                          agent_name="BlueLake", **identity)
        require(session_payload["agent"]["name"] == "BlueLake", "wrong session agent")
        report["session_omitted"] = True
    if supported["macro_prepare_thread"]:
        for register in [True, False]:
            thread = call_suppressed(call, catalog, "macro_prepare_thread", thread_id="test-thread",
                                     agent_name="GreenCastle", register_if_missing=register,
                                     llm_mode=False, **options)
            require(thread["agent"]["name"] == "GreenCastle", "wrong thread agent")
        report["thread_omitted"] = True
    report["revoke_available"] = "revoke_agent_token" in catalog
    if supported["rotate_agent_token"] and report["revoke_available"]:
        # Only this private client handles current tokens. Re-register after
        # suppression so the replacement need not be read from the database.
        target = dict(project_key=key, agent_name=name)
        original = call("register_agent", name=name, **options)["registration_token"]
        rotated = call_suppressed(call, catalog, "rotate_agent_token",
                                  registration_token=original, **target)
        require(rotated["token_status"] == "rotated", "rotation failed")
        current = call("register_agent", name=name, **options)["registration_token"]
        exported = call("rotate_agent_token", registration_token=current,
                        return_registration_token=True, **target)
        token = exported["registration_token"]
        require(exported["registration_token_returned"] is True and token
                and not any(secrets.compare_digest(token, old) for old in (original, current)),
                "missing replacement credential")
        revoked = call("revoke_agent_token", registration_token=token, **target)
        require(revoked["token_status"] == "revoked", "revocation failed")
        report["rotated_and_revoked"] = True
    require(all(supported.values()) and report["revoke_available"],
            "incomplete credential operation support")


def check_cli_help(executable, project, env, report):
    flags = {}
    for command, option in [
        ("agents register", "--show-token"), ("agents create", "--show-token"),
        ("macros start-session", "--show-token"), ("macros prepare-thread", "--show-token"),
        ("agents rotate-token", "--show-token"), ("agents revoke-token", "--agent"),
        ("inbox-events", "--timeout-seconds"),
    ]:
        help_page = subprocess.run([executable, *command.split(), "--help"], cwd=project, env=env,
                                   capture_output=True, timeout=20)
        flags[command] = help_page.returncode == 0 and option.encode() in help_page.stdout.split()
    report["help_flags"] = flags
    return flags


def check_private_cli(executable, project, env, root, report):
    flags = check_cli_help(executable, project, env, report)
    states = report["cli_output"] = {}
    # A bound, non-listening port prevents fallback to an operator's daemon.
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        local = dict(env, HTTP_HOST="127.0.0.1", HTTP_PORT=str(reserved.getsockname()[1]),
                     STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{root}/storage.sqlite3",
                     MESSAGING_FAIL_CLOSED_SEND_PROFILE="true")

        def run(args, **overrides):
            return subprocess.run([executable, *args, "--project", str(project), "--json"],
                                  env=dict(local, **overrides), cwd=project,
                                  capture_output=True, timeout=45)

        def saved(name):
            records = []
            for path in (root / ".identity").glob("*.json"):
                require(not path.is_symlink() and path.stat().st_mode & 0o077 == 0,
                        "sender state permissions are not private")
                record = json.loads(path.read_bytes())
                if record["agent_name"].lower() == name.lower():
                    records.append(record["sender_token"])
            require(len(records) == 1 and records[0], "missing private sender credential")
            return records[0]

        def register(verb, name, label, show=False):
            args = [*verb.split(), "-n", name, "--program", "codex-cli", "--model", "test"]
            if verb == "macros prepare-thread":
                args.extend(["--thread-id", "test-thread"])
            if show:
                args.append("--show-token")
            result = run(args)
            require(result.returncode == 0, f"{label} failed")
            payload = json.loads(result.stdout)
            agent = payload.get("agent", payload)
            require(agent["name"] == name, f"{label} wrong identity")
            present = contains_credential(payload)
            omitted = agent.get("registration_token_returned") is False
            states[label] = dict(present=present, omitted=omitted)
            if not flags[verb]:
                return None
            token = saved(name)
            require(token.encode() not in result.stderr, f"{label} credential in stderr")
            if show:
                require(present and not omitted and token.encode() in result.stdout
                        and secrets.compare_digest(agent.get("registration_token", ""), token),
                        f"{label} exported the wrong credential")
            else:
                require(omitted and not present and token.encode() not in result.stdout,
                        f"{label} credential output mismatch")
            return token

        first = register("agents register", "GreenLake", "register")
        second = register("agents register", "GreenLake", "update")
        register("agents create", "RedStone", "create")
        if first and second:
            require(not secrets.compare_digest(first, second), "repeat registration did not rotate the token")
            send = ["mail", "send", "--from", "GreenLake", "--to", "GreenLake",
                    "--subject", "test", "--body", "test delivery"]
            denied = run(send, AGENT_MAIL_SENDER_TOKEN=first)
            accepted = run(send)
            for result in [denied, accepted]:
                require(all(t.encode() not in result.stdout + result.stderr for t in (first, second)),
                        "sender credential visible in send output")
            require(denied.returncode != 0 and accepted.returncode == 0
                    and json.loads(accepted.stdout).get("verified_sender") is True,
                    "stale or persisted sender proof misclassified")
            report["private_send"] = True
            register("agents register", "GreenLake", "register_export", True)
        if flags["agents create"]:
            register("agents create", "BlueLake", "create_export", True)
        for verb, name, other in [("start-session", "GreenCastle", "RedLake"),
                                  ("prepare-thread", "BlueCastle", "RedPeak")]:
            if flags[f"macros {verb}"]:
                register(f"macros {verb}", name, verb)
                register(f"macros {verb}", other, f"{verb}_export", True)
    require(all(flags.values()), "missing command or option in CLI help")


def unread_projection_matches(counted, omitted, expected):
    names = {"GreenLake", "RedStone"}
    if any(not isinstance(rows, list) or len(rows) != len(names)
           or {row["name"] for row in rows} != names
           for rows in (counted, omitted)):
        return False
    return (all(type(row.get("unread_count")) is int for row in counted)
            and {row["name"]: row["unread_count"] for row in counted}
            == {"GreenLake": 0, "RedStone": expected}
            and all("unread_count" not in row for row in omitted))


def check_message_copy(data, mid, subject, text, slug, project, folder):
    header, separator, body = data.partition(b"\n---\n")
    require(separator and header.startswith(b"---json\n"), "invalid message front matter")
    envelope = json.loads(header.removeprefix(b"---json\n"))
    require(isinstance(envelope, dict) and checked_message_id(envelope.get("id")) == mid
            and envelope["project_slug"] == slug and envelope["project"] == str(project)
            and envelope["from"] == "GreenLake" and envelope["to"] == ["RedStone"]
            and envelope["subject"] == subject and body.strip() == text.encode().strip(),
            f"incorrect committed {folder} copy")
    return envelope


def check_archive(command, project, env, home, root, report):
    """Restore committed messages from two projects without using the live working tree."""
    sibling = home / "second"
    sibling.mkdir()
    sent = {}
    with session(command, project, env, report) as (request, call):
        catalog = read_catalog(request)
        for location in [project, sibling]:
            slug = call("ensure_project", human_key=str(location))["slug"]
            require(slug not in sent, "two projects resolved to one slug")
            for name in ["GreenLake", "RedStone"]:
                # A legacy reply stays in the private sink, including on old builds.
                args = dict(project_key=slug, program="codex-cli", model="test", name=name)
                if supports_suppression(catalog, "register_agent"):
                    call_suppressed(call, catalog, "register_agent", **args)
                else:
                    call("register_agent", **args)
            delivery = call("send_message", project_key=slug, sender_name="GreenLake",
                            to=["RedStone"], subject="Archive probe", body_md=location.name)
            require(len(delivery["deliveries"]) == 1, "wrong archive delivery count")
            mid = checked_message_id(delivery["deliveries"][0]["payload"]["id"])
            inbox = call("fetch_inbox", agent_name="RedStone", project_key=slug,
                         include_bodies=True, mark_read=False)
            require(len(inbox) == 2 and {row["subject"] for row in inbox} == {CONTACT, "Archive probe"},
                    "expected one approval and one archive delivery")
            messages = {checked_message_id(row["id"]): (row["subject"], row["body_md"])
                        for row in inbox}
            require(len(messages) == 2 and messages.get(mid) == ("Archive probe", location.name),
                    "archive inbox delivery mismatch")
            sent[slug] = (location, mid, messages)

        # Give identically named agents different counts. Reading the last
        # project's roster twice must not pass a project isolation check.
        first_slug = next(iter(sent))
        read_id = sent[first_slug][1]
        receipt = call("mark_message_read", project_key=first_slug, agent_name="RedStone",
                       message_id=read_id)
        require(checked_message_id(receipt["message_id"]) == read_id
                and receipt["read"] is True and receipt["read_at"], "archive read receipt mismatch")

        def roster(slug, unread):
            uri = f"resource://agents/{slug}?unread={unread}&format=json"
            payload = request("resources/read", uri=uri)["contents"][0]["text"]
            return json.loads(payload)["agents"]

        projections = [unread_projection_matches(roster(slug, "true"), roster(slug, "false"),
                                                 1 if slug == first_slug else 2)
                       for slug in sent]
        report["unread_by_project"] = projections
        report["unread"] = all(projections)

    def git(directory, *args):
        return subprocess.check_output(["git", "-C", directory, *args], env=env,
                                       stderr=subprocess.PIPE, timeout=30).decode().strip()

    restored = home / "restored"
    require(Path(git(root, "rev-parse", "--show-toplevel")).resolve() == root,
            "wrong archive top level")
    commit = git(root, "rev-parse", "HEAD")
    git(home, "clone", "--quiet", "--no-local", str(root), str(restored))
    require(git(restored, "rev-parse", "HEAD") == commit, "restore lost archive history")
    paths = set(git(restored, "ls-tree", "-r", "--name-only", "HEAD").splitlines())
    require(not (restored / "storage.sqlite3").exists(), "archive unexpectedly includes database")
    require({path for path in paths if path.endswith("/project.json")}
            == {f"projects/{slug}/project.json" for slug in sent}, "wrong committed project set")
    copies = {path for path in paths if re.match(
        r"^projects/[^/]+/(?:messages|agents/[^/]+/(?:inbox|outbox))/.+\.md$", path)}
    url = (root / "storage.sqlite3").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(url, uri=True)) as db:
        expected_ids = [mid for _, _, messages in sent.values() for mid in messages]
        require(len(set(expected_ids)) == 4, "message IDs reused across projects")
        check_ids(report, "sql", [row[0] for row in db.execute("SELECT id FROM messages")],
                  expected_ids)
        check_ids(report, "recipients", [row[0] for row in db.execute(
            "SELECT message_id FROM message_recipients")], expected_ids)
        for slug, (location, _, messages) in sent.items():
            prefix = f"projects/{slug}"
            top = git(root / prefix, "rev-parse", "--show-toplevel")
            require(Path(top).resolve() == root, "project has a separate history")
            metadata = json.loads((restored / prefix / "project.json").read_bytes())
            require(metadata["slug"] == slug and metadata["human_key"] == str(location),
                    "restored the wrong project")
            rows = db.execute(
                "SELECT m.id,m.subject,m.body_md,d.read_ts IS NOT NULL FROM messages m "
                "JOIN projects p ON p.id=m.project_id "
                "JOIN agents a ON a.id=m.sender_id AND a.project_id=p.id "
                "JOIN message_recipients d ON d.message_id=m.id "
                "JOIN agents r ON r.id=d.agent_id AND r.project_id=p.id "
                "WHERE p.slug=? AND p.human_key=? AND a.name='GreenLake' AND r.name='RedStone' "
                "AND d.kind='to' AND d.ack_ts IS NULL ORDER BY m.id", (slug, str(location)))
            require(list(rows) == sorted((mid, subject, body, int(mid == read_id))
                                         for mid, (subject, body) in messages.items()),
                    "database delivery or read receipt mismatch")
            for folder in ("messages", "agents/GreenLake/outbox", "agents/RedStone/inbox"):
                entries = {path: int(path.rsplit("__", 1)[1][:-3]) for path in copies
                           if path.startswith(f"{prefix}/{folder}/")}
                check_ids(report, f"{location.name}/{folder}", entries.values(), messages)
                copies.difference_update(entries)
                for path, mid in entries.items():
                    subject, text = messages[mid]
                    check_message_copy((restored / path).read_bytes(), mid, subject, text,
                                       slug, location, folder)
    require(not copies, "message copied to an unexpected project or agent")
    report.update(commit=commit, restored_projects=len(sent), shared_history=True)
    require(report["unread"], "unread projection ignored or wrong counts")


def check_tooling(request, catalog, report):
    """Compare the advertised tools with the resources delivered on this connection."""
    def read(name):
        contents = request("resources/read", uri=f"resource://tooling/{name}")["contents"]
        require(len(contents) == 1, f"{name} returned multiple or missing payloads")
        return json.loads(contents[0]["text"])

    directory = read("directory")
    metrics = read("metrics")["tools"]
    core = read("metrics_core")
    diagnostics = read("diagnostics")
    groups = directory["clusters"]
    entries = [tool for group in groups for tool in group["tools"]]
    names = set(catalog)
    counts = {group["name"]: len(group["tools"]) for group in groups}
    require(len(counts) == len(groups), "duplicate directory section")
    for label, rows in [("directory", entries), ("metrics", metrics)]:
        require(len(rows) == len(names) and {row["name"] for row in rows} == names,
                f"{label} differs from tools/list")
    require(all(set(tool["related"]) <= names for tool in entries),
            "directory suggests an unavailable tool")
    require(all(book["sequence"] and set(book["sequence"]) <= names
                for book in directory["playbooks"]),
            "directory suggests an incomplete workflow")
    cached = core["read_cache"]["entry_counts"]["inbox_stats"]
    require(core["health_level"] in ("green", "yellow", "red")
            and type(cached) is int and cached >= 0,
            "invalid core metrics")
    by_name = {tool["name"]: tool for tool in metrics}
    detail = diagnostics["tools_detail"]
    slow = diagnostics["slow_tools"]
    require(isinstance(detail, list) and isinstance(slow, list),
            "invalid diagnostic tool lists")
    # This private server receives no other tool calls between these reads.
    # Comparing the two inventories catches missing, duplicate and hidden rows.
    require(all(type(row["calls"]) is int and row["calls"] >= 0
                for rows in (metrics, detail) for row in rows), "invalid tool counter")
    called = {name: row["calls"] for name, row in by_name.items() if row["calls"]}
    require(len(detail) == len(called)
            and {row["name"]: row["calls"] for row in detail} == called,
            "diagnostics differs from called tools")
    require(all("latency" not in row or (isinstance(row["latency"], dict)
                and type(row["latency"].get("is_slow")) is bool) for row in detail),
            "invalid diagnostic latency")
    require(slow == [row for row in detail if row.get("latency", {}).get("is_slow") is True],
            "slow tools differ from diagnostics")
    for name in ("rotate_agent_token", "revoke_agent_token"):
        if name in names:
            entry = by_name[name]
            require(entry["cluster"] == "identity" and entry["complexity"] == "medium"
                    and entry["capabilities"] == ["identity", "write"], f"{name} metadata drift")
    if "set_contact_policy" in names:
        require(any(group["name"] == "Contact Governance" and
                    any(tool["name"] == "set_contact_policy" for tool in group["tools"])
                    for group in groups), "contact policy in wrong directory section")
    # Only write validated values to the report, even on a failed probe.
    report["tooling"] = dict(directory=len(entries), metrics=len(metrics),
                             identity=counts.get("Identity & Directory", 0),
                             contacts=counts.get("Contact Governance", 0),
                             playbooks=len(directory["playbooks"]),
                             health=core["health_level"], slow=len(slow),
                             project_calls=called.get("ensure_project", 0))


def empty_recovery_state(root):
    """A database with no projects has recovery metadata but no Git repository yet."""
    state = root / "recovery-state"
    manifest = (state / "active.json").read_bytes()
    metadata = json.loads(manifest)
    baseline = state / ("g" + metadata["generation"]) / "baseline.jsonl"
    require(all(metadata[key] == 0 for key in ("projects", "agents", "receipts", "contacts"))
            and baseline.read_bytes() == b"", "nonempty recovery state after denial")
    journal = (state / ".git-pending.jsonl").read_bytes()
    return hashlib.sha256(manifest).hexdigest(), hashlib.sha256(journal).hexdigest()


def inventory(home, root, report, *, empty_start=None):
    """Locate shadow stores even when the database has an unexpected filename."""
    stores = []
    backups = []
    pending = {}
    indexes = []
    for entry in home.rglob("*"):
        if ".git" in entry.parts or entry.is_symlink():
            continue
        name = entry.name
        relative = str(entry.relative_to(home))
        if entry.is_dir():
            if name == "search_index":
                indexes.append(relative)
            continue
        if not entry.is_file():
            continue
        if "pending" in name and name.endswith(".jsonl"):
            pending[relative] = entry.stat().st_size
        with entry.open("rb") as reader:
            if reader.read(16) == b"SQLite format 3\x00":
                if name.startswith("storage.sqlite3.bak"):
                    backups.append(relative)
                else:
                    stores.append(relative)
    report.update(sqlite_files=sorted(stores), backups=sorted(backups),
                  pending=pending, indexes=sorted(indexes))
    require(stores == [str((root / "storage.sqlite3").relative_to(home))],
            "unexpected SQLite store")
    require(all((home / path).is_relative_to(root) for path in [*indexes, *pending, *backups]),
            "index, pending journal or backup outside selected store")
    if empty_start is None:
        require(not any(pending.values()), "undrained publication journal")
    else:
        journal = str((root / "recovery-state/.git-pending.jsonl").relative_to(home))
        require(set(pending) == {journal} and empty_recovery_state(root) == empty_start,
                "denied operation changed startup recovery state")
        report["unchanged_startup_journal_sha256"] = empty_start[1]


def checked_message_id(value):
    # bool compares equal to 0/1 in Python. Reject it and any non-ID payload
    # before comparing counters or retaining values in the report.
    require(type(value) is int and value > 0, "invalid message ID")
    return value


def check_search_pages(command, project, env, report):
    """Compare pages to synthetic deliveries, never to another search result."""
    env = dict(env, WORKTREES_ENABLED="1", MESSAGING_SESSION_IDENTITY="0",
               AM_SEARCH_ENGINE="lexical", AM_SEARCH_ENGINE_FOR_SEARCH_MESSAGES="lexical")
    projects = [project, project.parent / "beta", project.parent / "outside"]
    for directory in projects[1:]:
        directory.mkdir()
    product = dict(product_key="Compass")
    query = dict(query="Purpleberry", ranking="recency")
    local = dict(project_key=str(project), **query)
    linked = dict(**product, **query)

    def record(route, args, expected, result, rejected, *, cli=False):
        pages = report.setdefault("search_pages", [])
        cursor = args.get("cursor")
        generation = len(report.get("exits", [])) + 1
        if route == "ms2":
            generation = 1 + sum(row["route"] == "ms2" for row in pages)
        row = dict(request=len(pages) + 1, route=route, generation=generation,
                   client="robot" if cli else "mcp",
                   cursor_sha256=hashlib.sha256(cursor.encode()).hexdigest() if cursor else None,
                   expected=expected, reason="INVALID_ARGUMENT" if rejected else "page")
        pages.append(row)
        if rejected:
            require(expected is None, f"{route} rejected a valid request")
            return None
        hits = result["results" if cli else "result"]
        row["ids"] = [checked_message_id(hit["id"]) for hit in hits]
        if expected is None:
            # Preserve every false success in the control, including silent
            # exhaustion. Never pass its cursor on to another request.
            report.setdefault("accepted_invalid_cursors", []).append(row["request"])
            return None
        require(row["ids"] == expected, f"{route} returned the wrong ordered page")
        require("BlueHill" not in json.dumps(hits), "BCC name exposed in search results")
        token = result.get("next_cursor")
        if token is not None:
            require(isinstance(token, str) and token.startswith(route + ":") and token != cursor,
                    f"{route} returned a repeated or foreign cursor")
        return token

    def page(request, args, expected, **overrides):
        args = dict(args, **overrides)
        is_product = "product_key" in args
        tool = "search_messages_product" if is_product else "search_messages"
        reply = request("tools/call", name=tool, arguments=args)
        result = json.loads(reply["content"][0]["text"])
        rejected = reply.get("isError", False)
        if rejected:
            error = result["error"]
            require(error["type"] == "INVALID_ARGUMENT" and error["data"]["field"] == "cursor"
                    and "result" not in result, f"{tool} returned the wrong error")
        if expected == []:
            require(result["diagnostics"]["budget_exhausted"] is True,
                    "bounded empty page did not explain unfinished work")
        return record("pl2" if is_product else "ml2", args, expected,
                      None if rejected else result, rejected)

    def robot(cli_env, route, expected, cursor=None, text="Purpleberry"):
        continuation = () if cursor is None else (f"--cursor={cursor}",)
        proc = subprocess.run(
            (command[0], "robot", "search", text, "--project", str(project),
             "--json", "--limit", "1" if cursor is None else "10", *continuation),
            cwd=project, env=cli_env, capture_output=True, timeout=30, check=False,
        )
        result = None
        if proc.returncode:
            require(proc.returncode == 1 and b"invalid search cursor" in proc.stderr
                    and not proc.stdout, "unexpected CLI search failure")
        else:
            result = json.loads(proc.stdout)
            require((result.get("served_by") == "server") == (route == "ml2"),
                    "robot search used the wrong source")
        return record(route, dict(cursor=cursor), expected, result, bool(proc.returncode), cli=True)

    def register(request, call, directory):
        key = str(directory)
        result = call("ensure_project", human_key=key)
        catalog = read_catalog(request)
        for name in ("GreenLake", "RedStone", "BlueHill"):
            call_suppressed(call, catalog, "register_agent", project_key=key,
                            name=name, program="codex-cli", model="test")
        return result["id"]

    live_client = dict(env) if uses_http(command) and Path(command[0]).name == "am" else None
    with session(command, project, env, report, client_env=live_client) as (request, call):
        project_ids = [register(request, call, p) for p in projects]
        require(len(set(project_ids)) == 3, "project identities overlapped")
        call("ensure_product", **product)
        for directory in projects[:2]:
            call("products_link", project_key=str(directory), **product)
        ids = []
        for index in (0, 1, 0, 0, 1, 2):
            sent = call("send_message", project_key=str(projects[index]), sender_name="GreenLake",
                        to=["RedStone"], bcc=["BlueHill"] if index == 0 else [],
                        subject=query["query"], body_md="Synthetic history")
            ids.append(checked_message_id(sent["deliveries"][0]["payload"]["id"]))
        require(len(set(ids)) == 6, "duplicate delivery IDs")
        alpha = [ids[0], ids[2], ids[3]]
        first = page(request, local, alpha[-1:], limit=1)
        cross = page(request, linked, [ids[4], ids[3]], limit=2)
        require(first and cross, "missing first-page continuation")
        if live_client is not None:
            live = robot(live_client, "ml2", alpha[:1])
            require(live, "missing live robot cursor")

    with session(command, project, env, report, client_env=live_client) as (request, call):
        if live_client is not None:
            require(robot(live_client, "ml2", alpha[1:], live) is None, "live robot traversal failed")
        require(page(request, local, [alpha[1], alpha[0]], limit=10, cursor=first) is None,
                "project traversal did not end")
        require(page(request, linked, ids[2::-1], limit=10, cursor=cross) is None,
                "product traversal did not end")
        for change in (dict(query="Apricot"), dict(project_key=str(projects[1])),
                       dict(ranking="relevance"), dict(recipient_kind="bcc")):
            page(request, local, None, cursor=first, **change)
        for token in ("invalid", cross, first.split(":", 2)[2]):
            page(request, local, None, cursor=token)
        page(request, linked, None, cursor=first)
        call("products_link", project_key=str(projects[2]), **product)
        page(request, linked, None, cursor=cross)
        require(page(request, linked, ids[::-1], limit=10) is None,
                "fresh search did not cover the expanded product")
        page(request, local, None, cursor=first.rsplit(":i", 1)[0] + ":i99999")

    if Path(command[0]).name == "am":
        # A bound, non-listening port keeps the CLI on a private snapshot.
        # Each invocation acquires a new copy of the same source.
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            cli_env = dict(env, HTTP_HOST="127.0.0.1", HTTP_PORT=str(listener.getsockname()[1]))

            snapshot = robot(cli_env, "ms2", alpha[:1])
            require(snapshot and robot(cli_env, "ms2", alpha[1:], snapshot) is None,
                    "snapshot traversal failed")
            robot(cli_env, "ms2", None, snapshot, "Apricot")
            robot(cli_env, "ms2", None, first)
            robot(cli_env, "ms2", None, snapshot.rsplit(":i", 1)[0] + ":i99999")

    # Same project, numeric identity and query in a different mailbox. Only
    # this offline synthetic fixture needs tied timestamps and a sparse BCC.
    root = project.parent / "independent"
    root.mkdir()
    database = root / "storage.sqlite3"
    other = dict(env, STORAGE_ROOT=str(root), DATABASE_URL="sqlite:///" + str(database))
    with session(command, project, other, report) as (request, call):
        require(register(request, call, project) == project_ids[0], "project IDs differ")
    with closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True)) as db, db:
        agents = dict(db.execute("SELECT name,id FROM agents WHERE project_id=?", (project_ids[0],)))
        for mid in range(101, 167):
            db.execute("INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) "
                       "VALUES(?,?,?,'Purpleberry','Synthetic history',1700000000000000)",
                       (mid, project_ids[0], agents["GreenLake"]))
            db.execute("INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                       (mid, agents["RedStone"]))
        db.execute("INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(166,?,'bcc')",
                   (agents["BlueHill"],))
    with session(command, project, other, report) as (request, _):
        page(request, local, None, cursor=first)
        tied = page(request, local, [101], limit=1)
        require(tied and page(request, local, list(range(102, 167)), limit=100, cursor=tied) is None,
                "tied search traversal failed")
        sparse = dict(local, recipient_kind="bcc", limit=1)
        partial = page(request, sparse, [])
        require(partial and page(request, sparse, [166], cursor=partial) is None,
                "empty partial page lost the final BCC")
    accepted = report.get("accepted_invalid_cursors", [])
    require(not accepted, f"invalid cursors accepted on requests {accepted}")


def check_ids(report, layer, observed, expected):
    """Retain exact differences on failures. A duplicate is an extra ID."""
    from collections import Counter

    actual = Counter(map(checked_message_id, observed))
    wanted = Counter(map(checked_message_id, expected))
    report.setdefault("ids", {})[layer] = sorted(actual.elements())
    if actual != wanted:
        report.setdefault("differences", {})[layer] = {
            "missing": sorted((wanted - actual).elements()),
            "extra": sorted((actual - wanted).elements()),
        }
        raise AssertionError(f"{layer} message IDs differ")


def verify_sql_state(db, project, message_id, report):
    rows = db.execute(
        "SELECT m.id,m.subject,m.ack_required,m.attachments,m.body_md,p.human_key,a.name "
        "FROM messages m LEFT JOIN projects p ON p.id=m.project_id "
        "LEFT JOIN agents a ON a.id=m.sender_id AND a.project_id=m.project_id ORDER BY m.id"
    ).fetchall()
    check_ids(report, "sql", [row[0] for row in rows], report["ids"]["inbox"])
    require([row[1] for row in rows] == [CONTACT, "Citrine"]
            and all(row[5:] == (str(project), "GreenLake") for row in rows),
            "unexpected SQL message or project")
    require(rows[1][0] == message_id and rows[1][2] == 1, "wrong ACK target")
    require(rows[0][2] == 0 and json.loads(rows[0][3]) == []
            and json.loads(rows[1][3]) == [report["attachment"]], "SQL attachment mismatch")
    recipients = db.execute(
        "SELECT d.message_id,a.name,d.kind,d.read_ts,d.ack_ts,p.human_key FROM message_recipients d "
        "LEFT JOIN agents a ON a.id=d.agent_id LEFT JOIN projects p ON p.id=a.project_id "
        "ORDER BY d.message_id"
    ).fetchall()
    check_ids(report, "recipients", [row[0] for row in recipients], report["ids"]["sql"])
    require(all(row[1:3] == ("RedStone", "to") and row[5] == str(project) for row in recipients)
            and recipients[1][3] and recipients[1][4], "missing read or ACK receipt")
    leases = db.execute(
        "SELECT f.id,p.human_key,a.name,f.path_pattern,f.exclusive,f.released_ts "
        "FROM file_reservations f LEFT JOIN agents a ON a.id=f.agent_id AND a.project_id=f.project_id "
        "LEFT JOIN projects p ON p.id=f.project_id"
    ).fetchall()
    require(leases == [(report["lease_id"], str(project), "GreenLake", LEASE, 1, None)],
            "lease did not survive in the selected database")
    return {row[0]: (row[1], row[4]) for row in rows}


def inspect_store(home, root, project, slug, message_id, env, report):
    databases = sorted(home.rglob("storage.sqlite3"))
    archives = sorted(path.parent for path in home.rglob(".git"))
    report["databases"] = [str(path.relative_to(home)) for path in databases]
    report["archives"] = [str(path.relative_to(home)) for path in archives]
    require(databases == [root / "storage.sqlite3"], "database outside selected mailbox")
    require(archives == [root], "missing or split Git history")
    extra = report.get("ordinary_project")
    projects = [(slug, str(project))]
    if extra:
        projects.append((extra["slug"], extra["path"]))
    if "lease_id" in report:
        inventory(home, root, report)
    db = sqlite3.connect(databases[0].as_uri() + "?mode=ro", uri=True)
    try:
        require(sorted(db.execute("SELECT slug, human_key FROM projects")) == sorted(projects),
                "wrong SQL project")
        require(db.execute("SELECT name FROM agents ORDER BY name").fetchall()
                == [("GreenLake",), ("RedStone",)], "wrong SQL identities")
        rows = db.execute(
            "SELECT m.id, a.name, r.name FROM messages m JOIN agents a ON a.id=m.sender_id "
            "JOIN message_recipients d ON d.message_id=m.id JOIN agents r ON r.id=d.agent_id "
            "WHERE m.subject='Citrine' AND m.body_md='Synthetic delivery'"
        ).fetchall()
        require(rows == [(message_id, "GreenLake", "RedStone")], "SQL delivery mismatch")
        if "lease_id" in report:
            deliveries = verify_sql_state(db, project, message_id, report)
        else:
            deliveries = {message_id: ("Citrine", "Synthetic delivery")}
    finally:
        db.close()

    def git(*args):
        return subprocess.check_output(["git", "-C", root, *args], env=env, timeout=30)

    oid = git("rev-parse", "HEAD").decode().strip()
    report["commit"] = oid
    paths = git("ls-tree", "-r", "--name-only", oid).decode().splitlines()
    prefix = f"projects/{slug}/"

    def committed(path):
        require(path in paths, "missing committed artifact")
        return git("show", f"{oid}:{path}")

    require({p for p in paths if p.endswith("/project.json")}
            == {f"projects/{key}/project.json" for key, _ in projects},
            "unexpected committed projects")
    for key, location in projects:
        metadata = json.loads(committed(f"projects/{key}/project.json"))
        require(metadata["slug"] == key and metadata["human_key"] == location,
                "committed project mismatch")
    for name in ["GreenLake", "RedStone"]:
        profile = json.loads(committed(prefix + f"agents/{name}/profile.json"))
        require(profile["name"] == name, "committed profile mismatch")
    for folder in ["messages/", "agents/GreenLake/outbox/", "agents/RedStone/inbox/"]:
        copies = [p for p in paths if p.startswith(prefix + folder) and p.endswith(".md")]
        if "lease_id" in report:
            check_ids(report, folder, [int(p.rsplit("__", 1)[1][:-3]) for p in copies],
                      report["ids"]["sql"])
        else:
            copies = [p for p in copies if p.endswith(f"__{message_id}.md")]
            require(len(copies) == 1, f"missing or duplicate {folder} copy")
        for path in copies:
            copy_id = int(path.rsplit("__", 1)[1][:-3])
            subject, text = deliveries[copy_id]
            envelope = check_message_copy(committed(path), copy_id, subject, text, slug, project, folder)
            if "lease_id" in report:
                attachments = [report["attachment"]] if copy_id == message_id else []
                require(envelope["attachments"] == attachments
                        and envelope["ack_required"] == (copy_id == message_id),
                        f"incorrect attachment or ACK flag in {folder}")
    if "lease_id" in report:
        attachment_path = report["attachment"]["path"]
        require(attachment_path.startswith(prefix + "attachments/files/")
                and committed(attachment_path) == ATTACHMENT, "committed attachment mismatch")
        leases = [json.loads(committed(p)) for p in paths
                  if p.startswith(prefix + "file_reservations/") and p.endswith(".json")]
        require(leases and all(lease["id"] == report["lease_id"] and lease["agent"] == "GreenLake"
                               and lease["project"] == str(project) and lease["path_pattern"] == LEASE
                               and lease["exclusive"] and not lease.get("released_ts")
                               for lease in leases), "committed lease mismatch")


def ordinary_parent():
    # The child has a cleared environment and a separate TMPDIR below its HOME.
    # Keep the ordinary control out of all other path tiers in core/ephemeral.rs.
    for parent in (Path(tempfile.gettempdir()).resolve(), Path.home().resolve()):
        if any(parent.is_relative_to(p) for p in
               ("/tmp", "/var/tmp", "/dev/shm", "/private/tmp", "/var/folders", "/home/runner/work")):
            continue
        if any(p.startswith(("test_", "test-", "repro-", "repro_", ".tmp", ".temp", "ntm-session-"))
               or p.endswith(("_test", "-test")) or p in ("tests", "reproduction", ".ntm")
               for p in parent.parts):
            continue
        return parent
    raise AssertionError("need an ordinary parent outside temporary and test paths")


def check_signal(home, root, slug, message_id, report):
    signal = root / "signals/projects" / slug / "agents/RedStone.signal"
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        if signal.is_file():
            value = json.loads(signal.read_bytes())
            if value.get("message_id") == message_id:
                require(value["project"] == slug and value["agent"] == "RedStone",
                        "wrong notification target")
                require(list(home.rglob("*.signal")) == [signal], "unexpected notification location")
                report["signal"] = str(signal.relative_to(home))
                return
        time.sleep(0.05)
    raise AssertionError("missing delivery notification")


PUBLIC_ROLES = {"RedStone": "to", "BlueBear": "cc"}
BLIND = "PurpleCat"
SIGNAL_CASES = ("signals-default", "signals-metadata", "signals-minimal", "signals-debounce", "signals-reload",
                "workers", "escalation", "replay")


def signal_path(root, slug, agent):
    return root / "signals/projects" / slug / "agents" / (agent + ".signal")


def check_public_receipt(receipt, root, slug, mid, signaled, acknowledged=()):
    require(checked_message_id(receipt["message_id"]) == mid and receipt["persisted"] is True,
            "wrong message receipt")
    require(BLIND not in json.dumps(receipt), "blind recipient in public delivery receipt")
    recipients = receipt["recipients"]
    require(len(recipients) == len(PUBLIC_ROLES) and
            {row["recipient"]: row["kind"] for row in recipients} == PUBLIC_ROLES, "public roles")
    for row in recipients:
        name = row["recipient"]
        events = row["signal_receipts"]
        require(row["persisted"] is True and row["signaled"] is (name in signaled)
                and row["acknowledged"] is (name in acknowledged)
                and bool(row["acknowledged_at"]) == (name in acknowledged)
                and len(events) == int(name in signaled), "wrong receipt state")
        if events:
            path = signal_path(root, slug, name)
            require(events[0]["delivery_route"] == "filesystem_signal" and events[0]["observed_at"]
                    and events[0]["signal_path_digest"] == hashlib.sha256(str(path).encode()).hexdigest(),
                    "signal receipt belongs to another target")


def inspect_signals(home, root, expected, metadata):
    paths = {signal_path(root, slug, agent) for slug, agent in expected}
    require(set(home.rglob("*.signal")) == paths, "unexpected or missing recipient signal")
    for (slug, name), mid in expected.items():
        path = signal_path(root, slug, name)
        require(path.is_file() and path.resolve() == path, "signal redirected")
        value = json.loads(path.read_bytes())
        require(isinstance(value.pop("timestamp"), str) and checked_message_id(value["message_id"]) == mid,
                "signal identity")
        wanted = dict(project=slug, agent=name, message_id=mid)
        if metadata:
            wanted["message"] = dict(id=mid, subject="Notice", importance="normal", **{"from": "GreenLake"})
        require(value == wanted, "signal field disclosure or identity mismatch")


def register_signal_projects(request, call, project):
    catalog = read_catalog(request)
    quiet = {"return_registration_token": False} if supports_suppression(catalog, "register_agent") else {}
    other = project.parent / "sibling"
    other.mkdir()
    slugs = []
    for path in (project, other):
        slug = call("ensure_project", human_key=str(path))["slug"]
        require(slug not in slugs, "projects collapsed")
        slugs.append(slug)
        for name in ("GreenLake", *PUBLIC_ROLES, BLIND):
            call("register_agent", project_key=slug, program="codex-cli", model="test", name=name, **quiet)
            call("set_contact_policy", project_key=slug, agent_name=name, policy="open")
    return slugs


def check_notifications(command, project, env, home, root, report):
    case = report["case"]
    enabled = case not in ("signals-default", "signals-reload")
    metadata = case != "signals-minimal"
    debounce = case == "signals-debounce"
    if enabled:
        env.update(NOTIFICATIONS_ENABLED="true", NOTIFICATIONS_SIGNALS_DIR=str(root / "signals"),
                   NOTIFICATIONS_DEBOUNCE_MS="120000" if debounce else "0")
    if not metadata:
        env["NOTIFICATIONS_INCLUDE_METADATA"] = "false"
    expected = {}

    def receipt(call, slug, mid, signaled, acknowledged=()):
        value = call("get_message_delivery_receipt", project_key=slug, message_id=mid)
        check_public_receipt(value, root, slug, mid, signaled, acknowledged)
        report["receipts"] = report.get("receipts", 0) + 1

    def send(call, slug):
        result = call("send_message", project_key=slug, sender_name="GreenLake", to=["RedStone"],
                      cc=["BlueBear"], bcc=[BLIND], subject="Notice", body_md="private body", ack_required=True)
        delivery, = result["deliveries"]
        mid = checked_message_id(delivery["payload"]["id"])
        emitted = set()
        for name in PUBLIC_ROLES:
            if enabled and (not debounce or (slug, name) not in expected):
                expected[slug, name] = mid
                emitted.add(name)
        inspect_signals(home, root, expected, metadata)
        receipt(call, slug, mid, emitted)
        return mid

    with session(command, project, env, report) as (request, call):
        first, second = register_signal_projects(request, call, project)
        original = send(call, first)
        sibling = send(call, second)
        require(original != sibling, "aliased deliveries")
        report["signals_before_restart"] = len(expected)

    public = set(PUBLIC_ROLES) if enabled else set()
    if case == "signals-reload":
        enabled = True
        env.update(NOTIFICATIONS_ENABLED="true", NOTIFICATIONS_SIGNALS_DIR=str(root / "signals"),
                   NOTIFICATIONS_DEBOUNCE_MS="0")
    with session(command, project, env, report) as (_, call):
        inspect_signals(home, root, expected, metadata)
        newest = send(call, first)
        target = dict(project_key=first, agent_name="RedStone")
        for args, ids in ((dict(mark_read=False), [newest, original]), (dict(limit=1), [newest]),
                          ({}, [newest, original])):
            inbox = call("fetch_inbox", **target, **args)
            require([checked_message_id(item["id"]) for item in inbox] == ids, "wrong inbox history")
            if not args:
                expected.pop((first, "RedStone"), None)
            inspect_signals(home, root, expected, metadata)
        # Reading is distinct from ACK. Clearing a file must not erase the
        # immutable receipt or debounce another project's same-name agent.
        receipt(call, first, original, public)
        result = call("acknowledge_message", message_id=original, **target)
        require(result["acknowledged"] is True, "missing ACK")
        receipt(call, first, original, public, {"RedStone"})
        receipt(call, second, sibling, public)
        final = send(call, first)
        for name in (*PUBLIC_ROLES, BLIND):
            inbox = call("fetch_inbox", project_key=first, agent_name=name)
            require([item["id"] for item in inbox] == [final, newest, original], "delivery history")
            expected.pop((first, name), None)
            inspect_signals(home, root, expected, metadata)
        report["signals_after_drain"] = len(expected)


def check_workers(command, project, env, root, report):
    """Check real scanner effects and persistence after the child has exited."""
    require(sys.platform == "linux", "worker proof requires Linux thread observations")
    env.update(ACK_TTL_ENABLED="true", ACK_TTL_SECONDS="3", ACK_TTL_SCAN_INTERVAL_SECONDS="5",
               ACK_ESCALATION_ENABLED="true", ACK_ESCALATION_MODE="file_reservation",
               ACK_ESCALATION_CLAIM_TTL_SECONDS="300", FILE_RESERVATIONS_CLEANUP_ENABLED="true",
               TOOL_METRICS_EMIT_ENABLED="true", TOOL_METRICS_EMIT_INTERVAL_SECONDS="5",
               QUOTA_ENABLED="false", MESSAGES_RETENTION_DAYS="0")
    with session(command, project, env, report) as (request, call):
        pending, settled = register_signal_projects(request, call, project)
        outstanding = []
        for slug in (pending, settled):
            result = call("send_message", project_key=slug, sender_name="GreenLake", to=["RedStone"],
                          subject="Notice", body_md="private body", ack_required=True)
            mid = checked_message_id(result["deliveries"][0]["payload"]["id"])
            if slug == settled:
                ack = call("acknowledge_message", project_key=slug, agent_name="RedStone", message_id=mid)
                require(ack["acknowledged"] is True, "control ACK failed")
            else:
                outstanding.append(mid)
        # Even if both sends missed the initial sweep, allow two full
        # five-second intervals for cutoff advancement and publication.
        time.sleep(11)

    def evidence():
        path = root / "storage.sqlite3"
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
            claims = db.execute("""
                SELECT f.id, p.slug, a.name, f.path_pattern, f.reason, f.created_ts, f.expires_ts,
                       f.revision, coalesce(r.released_ts, f.released_ts)
                FROM file_reservations f JOIN projects p ON f.project_id=p.id
                JOIN agents a ON a.id=f.agent_id AND a.project_id=p.id
                LEFT JOIN file_reservation_releases r ON r.reservation_id=f.id
            """).fetchall()
            metrics = db.execute("""
                SELECT max(calls), max(errors) FROM tool_metrics_snapshots WHERE tool_name='send_message'
            """).fetchone() if db.execute(
                "SELECT 1 FROM sqlite_master WHERE name='tool_metrics_snapshots'").fetchone() else (None, None)
            pending_rows = db.execute("""
                SELECT m.id, m.created_ts, strftime('%Y/%m', m.created_ts/1000000, 'unixepoch')
                FROM messages m JOIN message_recipients r ON r.message_id=m.id
                WHERE m.ack_required=1 AND r.ack_ts IS NULL
            """).fetchall()
        report.setdefault("sweeps", []).append(dict(claims=len(claims), sends=metrics[0],
            errors=metrics[1], outstanding=[row[0] for row in pending_rows]))
        require([row[0] for row in pending_rows] == outstanding, "unexpected pending ACKs")
        require(all(count == 1 for count in report["worker_counts"][-1].values()),
                "missing or duplicate mailbox worker")
        require(metrics == (2, 0), "missing or incorrect persisted tool counts")
        require(len(claims) == 1, "missing or duplicate escalation")
        _, created, month = pending_rows[0]
        lid, slug, name, pattern, reason, granted, expires, revision, released = claims[0]
        report["sweeps"][-1]["grant_after_us"] = granted - created
        require((slug, name, pattern, reason) == (pending, "RedStone", f"agents/RedStone/inbox/{month}/*.md",
                                                  "ack-overdue"), "escalated wrong identity")
        require(granted - created >= 3_000_000 and expires - granted == 300_000_000
                and revision == 1 and released is None, "grant timing or revision")
        return checked_message_id(lid)

    original = evidence()
    with session(command, project, env, report) as (_, call):
        inbox = call("fetch_inbox", project_key=pending, agent_name="RedStone", mark_read=False)
        require([row["id"] for row in inbox] == outstanding, "pending ACK did not survive restart")
        time.sleep(7)
    require(evidence() == original, "restart replaced a covering lease")


def check_scan_progress(report, released_us):
    events, = report["console_events"]
    require(events["ack_escalation_deferred"] >= 4 and events["quota_exceeded"] >= 2,
            "missing repeated conflicts or quota warnings")
    completed, consumed, cutoff = [], 0, None
    for page in report["pages"]:
        if cutoff is None:
            cutoff = page["cutoff_us"]
            require(not completed or cutoff > completed[-1][0], "scan cutoff did not advance")
        require(cutoff == page["cutoff_us"] and 0 <= page["consumed"] <= page["scanned"],
                "invalid scan continuation")
        consumed += page["consumed"]
        if not page["incomplete"]:
            completed.append((cutoff, consumed))
            consumed, cutoff = 0, None
    # TTL is one second. Use the frozen cutoff, never a wall-clock estimate
    # from the test harness, to place observations relative to release.
    require(sum(ts + 1_000_000 < released_us and rows == 4 for ts, rows in completed) >= 2,
            "two complete blocked scans required")
    require(any(ts + 1_000_000 >= released_us and rows == 2 for ts, rows in completed),
            "no complete recovery scan")


def check_escalation(command, project, env, root, report):
    """Exercise blocked scans, then settle only one project's ACK before release."""
    env.update(ACK_TTL_ENABLED="true", ACK_TTL_SECONDS="1", ACK_TTL_SCAN_INTERVAL_SECONDS="5",
               ACK_ESCALATION_ENABLED="true", ACK_ESCALATION_MODE="file_reservation",
               ACK_ESCALATION_CLAIM_EXCLUSIVE="true", QUOTA_ENABLED="true", QUOTA_INBOX_LIMIT_COUNT="1",
               RETENTION_REPORT_INTERVAL_SECONDS="5", MESSAGES_RETENTION_DAYS="0",
               AM_ALLOW_DEBUG_STARTUP_LOGS="1",
               RUST_LOG="error,mcp_agent_mail_server::ack_ttl=debug,maintenance=warn")
    path = "agents/RedStone/inbox/**"
    blockers, messages = {}, {}
    with session(command, project, env, report) as (request, call):
        first, second = register_signal_projects(request, call, project)
        for slug in (first, second):
            grant = call("file_reservation_paths", project_key=slug, agent_name="GreenLake",
                         paths=[path], exclusive=True, ttl_seconds=300)
            require(not grant["conflicts"], "fixture reservation conflict")
            blockers[slug] = checked_message_id(grant["granted"][0]["id"])
            messages[slug] = []
            for _ in range(2):
                result = call("send_message", project_key=slug, sender_name="GreenLake", to=["RedStone"],
                              subject="Notice", body_md="private body", ack_required=True)
                messages[slug].append(checked_message_id(result["deliveries"][0]["payload"]["id"]))
        time.sleep(15)
        for mid in messages[second]:
            ack = call("acknowledge_message", project_key=second, agent_name="RedStone", message_id=mid)
            require(ack["acknowledged"] is True, "failed to settle blocked recipient")
        for slug, lid in blockers.items():
            release = call("release_file_reservations", project_key=slug, agent_name="GreenLake",
                           file_reservation_ids=[lid])
            require(release["released"] == 1, "release did not target blocker")
        time.sleep(7)

    database = root / "storage.sqlite3"
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        rows = db.execute("""
            SELECT p.slug, a.name, f.id, f.reason, f.created_ts, coalesce(r.released_ts, f.released_ts)
            FROM file_reservations f JOIN projects p ON f.project_id=p.id
            JOIN agents a ON f.agent_id=a.id AND a.project_id=p.id
            LEFT JOIN file_reservation_releases r ON r.reservation_id=f.id ORDER BY f.id
        """).fetchall()
        pending = db.execute("""
            SELECT message_id FROM message_recipients WHERE ack_ts IS NULL ORDER BY message_id
        """).fetchall()
    report.update(grants=len(rows), outstanding=[mid for mid, in pending])
    require(report["outstanding"] == messages[first], "ACK crossed project boundary")
    require(len(rows) == 3, "missing, duplicate or stale escalation after release")
    for row, slug in zip(rows[:2], (first, second), strict=True):
        require(row[:3] == (slug, "GreenLake", blockers[slug]) and row[5] is not None,
                "lost or superseded blocking lease")
    slug, holder, _, reason, created, released = rows[-1]
    require((slug, holder, reason, released) == (first, "RedStone", "ack-overdue", None)
            and created >= rows[0][5], "escalation bypassed a lease or revived an ACK")
    if not uses_http(command):  # The HTTP test's interactive console suppresses tracing.
        check_scan_progress(report, rows[0][5])


def check_replay(command, project, env, root, report):
    """Seed pending ACK and missing lease evidence on a stopped private copy."""
    with session(command, project, env, report) as (request, call):
        first, second = register_signal_projects(request, call, project)
        messages = []
        for slug in (first, second):
            result = call("send_message", project_key=slug, sender_name="GreenLake", to=["RedStone"],
                          subject="Notice", body_md="private body", ack_required=True)
            messages.append(checked_message_id(result["deliveries"][0]["payload"]["id"]))
        grant = call("file_reservation_paths", project_key=first, agent_name="RedStone",
                     paths=[LEASE], exclusive=True, ttl_seconds=600)
        lid = checked_message_id(grant["granted"][0]["id"])
    leases = root / "projects" / first / "file_reservations"
    original, = leases.glob(f"id-{lid}-g*.json")
    expected = json.loads(original.read_bytes())
    copy = root.parent / "replay"
    shutil.copytree(root, copy, symlinks=True, ignore=shutil.ignore_patterns("file_reservations"))
    repaired = copy / original.relative_to(root)
    require(not repaired.exists(), "lease fixture already repaired")
    # Record the unkeyed v1 journal exactly in writer order. This is a
    # synthetic pending input, not proof of a live failed foreground write.
    intent = dict(schema_version=1, kind="acknowledge_message_intent", created_ts=time.time_ns() // 1000,
                  project_key=first, agent_name="RedStone", message_id=messages[0],
                  failure=dict(stage="synthetic", error_detail="private fixture"))
    checksum = hashlib.sha256(json.dumps(intent, separators=(",", ":")).encode()).hexdigest()
    intent.update(intent_id=checksum[:16], content_sha256=checksum)
    journal = copy / "degraded_intents/acknowledge_message.jsonl"
    journal.parent.mkdir(exist_ok=True)
    with journal.open("x") as stream:
        stream.write(json.dumps(intent) + "\n")
    database = copy / "storage.sqlite3"
    env.update(STORAGE_ROOT=str(copy), DATABASE_URL=f"sqlite:///{database}",
               MESSAGES_RETENTION_DAYS="0", QUOTA_ENABLED="false",
               AM_ATC_ENABLED="true", AM_ATC_EXECUTOR_MODE="shadow")
    with session(command, project, env, report):
        # No inbox, lease or ACK calls during the idle recovery interval.
        started = time.monotonic()
        while not (repaired.is_file() and len(journal.read_bytes().splitlines()) >= 2):
            require(time.monotonic() - started < 40, "idle repair or ACK replay timed out")
            time.sleep(0.1)
        report["idle_ms"] = round((time.monotonic() - started) * 1000)
    record, marker = (json.loads(line) for line in journal.read_bytes().splitlines())
    marker_digest = marker.pop("content_sha256")
    require(record == intent and marker["kind"] == "acknowledge_message_replay"
            and marker["intent_content_sha256"] == checksum and marker["intent_id"] == checksum[:16]
            and marker["status"] == "replayed" and marker["replayed_ts"] >= intent["created_ts"]
            and marker_digest == hashlib.sha256(json.dumps(marker, separators=(",", ":")).encode()).hexdigest(),
            "incorrect replay marker")
    actual = json.loads(repaired.read_bytes())
    require(all(actual[k] == expected[k] for k in ("project", "id", "agent", "exclusive", "path_pattern",
                                                  "db_generation", "revision", "expires_ts"))
            and actual.get("released_ts") is None, "wrong repaired lease generation")
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        rows = db.execute("""
            SELECT p.slug, a.name, m.id, r.read_ts IS NOT NULL, r.ack_ts IS NOT NULL
            FROM messages m JOIN projects p ON m.project_id=p.id
            JOIN message_recipients r ON m.id=r.message_id
            JOIN agents a ON r.agent_id=a.id AND a.project_id=p.id ORDER BY m.id
        """).fetchall()
    require(rows == [(first, "RedStone", messages[0], 1, 1), (second, "RedStone", messages[1], 0, 0)],
            "unexpected replay or shadow effect")
    report.update(replayed=1, repaired=1, outstanding=messages[1:])


def check_inbox(call, slug, message_id, report, layer):
    inbox = call("fetch_inbox", agent_name="RedStone", project_key=slug, include_bodies=True)
    ids = [m["id"] for m in inbox if m["body_md"] == "Synthetic delivery"]
    check_ids(report, f"{layer}_delivery", ids, [message_id])
    if "lease_id" in report:
        require(sorted(m["subject"] for m in inbox) == sorted([CONTACT, "Citrine"]),
                f"{layer} expected contact approval and delivery")
        actual = [checked_message_id(m["id"]) for m in inbox]
        require(len(set(actual)) == 2, "duplicate inbox ID")
        if layer == "inbox":
            report.setdefault("ids", {})[layer] = sorted(actual)
        else:
            check_ids(report, layer, actual, report["ids"]["inbox"])


def check_initial_state(home, root, fresh, report):
    parents = [home / "data", root.parent, root]
    modes = {str(p.relative_to(home)): p.lstat().st_mode & 0o777 for p in parents if p.exists()}
    report["initial_modes"] = modes
    if fresh:
        require(not modes and not any(p.is_symlink() for p in parents),
                "fresh fixture already contains a mailbox parent")
    else:
        require(root.is_dir() and not root.is_symlink() and not any(root.iterdir()),
                "expected an empty mailbox")


def snapshot(root):
    if not root.exists() and not root.is_symlink():
        return {}
    state = {}
    for path in [root, *root.rglob("*")]:
        item = {"mode": oct(path.lstat().st_mode & 0o777)}
        if path.is_symlink():
            item["link"] = str(path.readlink())
        elif path.is_file():
            item["sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
        state[str(path.relative_to(root))] = item
    return state


def check_refusal(command, project, env, root, report):
    import fcntl

    case = report["case"]
    db = root / "storage.sqlite3"
    home = Path(env["HOME"])
    with ExitStack() as stack:
        if case == "missing-parent":
            env.update(STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{home}/missing/mail.sqlite3")
        elif case == "directory-alias":
            root.parent.mkdir(parents=True)
            root.symlink_to(home / "missing", target_is_directory=True)
        elif case in ("permission", "inaccessible"):
            require(os.geteuid() != 0, "permission probe requires a non-root process")
            if case == "permission":
                root.chmod(0o500)
        elif case == "locked":
            with closing(sqlite3.connect(db)) as conn:
                conn.execute("CREATE TABLE owner_marker (id INTEGER)")
            owner = stack.enter_context(db.open("rb"))
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        elif case == "damaged":
            db.write_bytes(b"invalid fixture" * 300)
        before = snapshot(root)
        report["before"] = before
        if case == "inaccessible":
            ancestor_mode = root.parent.stat().st_mode & 0o777
            root.parent.chmod(0)
        try:
            with session(command, project, env, report):
                raise AssertionError("unsafe mailbox reached initialize")
        except (AssertionError, BrokenPipeError, ConnectionResetError):
            if report.get("exits") != [1] or "first_response" in report:
                raise
        finally:
            if case == "inaccessible":
                observed = root.parent.stat().st_mode & 0o777
                root.parent.chmod(ancestor_mode)
                require(observed == 0, "startup changed ancestor permissions")
        report["first_response"] = "refused"
        after = snapshot(root)
        report["added"] = sorted(after.keys() - before.keys())
        report["changed"] = sorted(p for p, state in before.items() if after.get(p) != state)
        require(not report["changed"], "startup changed the original fixture")
        # Genuine damage may create diagnostic evidence and a durable breaker.
        if case != "damaged":
            require(not report["added"] and not (home / "missing").exists(),
                    "startup created artifacts before refusal")
            require(not report["reported_corruption"], "preflight error misreported as corruption")
        require(report["diagnosed"], "startup did not explain the refusal")
        require(not report["unsafe_advice"], "unsafe remediation advice")


def exercise(command, case, report, full=False):
    neutral = case in REFUSALS or case in ("cold", "empty", "diagnostic", "diagnostic-damaged",
                                          "identity", "archive", "cli-private", "search", *SIGNAL_CASES)
    parent = ordinary_parent() if full or neutral else None
    home = Path(tempfile.mkdtemp(prefix="am-session-", dir=parent)).resolve()
    report["fixture"] = home.name
    scratch = home / "scratch" if full or neutral else home
    ordinary = home / "ordinary"
    temporary = scratch / "alpha"
    temporary.mkdir(parents=True)
    ordinary.mkdir()
    project = ordinary if case == "ordinary" or neutral else temporary
    default = home / "data/mcp-agent-mail/git_mailbox_repo"
    private = home / "private"
    root = default
    env = dict(HOME=str(home), PATH=os.environ["PATH"], TMPDIR=str(scratch),
               AM_EPHEMERAL_ROOT=str(private), TUI_ENABLED="false",
               AM_NO_UPDATE_CHECK="1", GIT_CONFIG_NOSYSTEM="1")
    for key in ["DATA", "CONFIG", "STATE", "CACHE"]:
        env[f"XDG_{key}_HOME"] = str(home / key.lower())
    precreate = case not in ("fresh", "cold", "directory-alias", "diagnostic")
    if precreate:
        default.mkdir(parents=True)
    require(default.exists() == precreate, "incorrect initial mailbox state")
    report["preexisting_default"] = default.exists()
    if neutral:
        report["fixture"] = str(home)
        if case in REFUSALS:
            check_refusal(command, project, env, default, report)
            return
        check_initial_state(home, default, not precreate, report)
        if case in SIGNAL_CASES:
            root = home / "chosen"
            root.mkdir()
            env.update(STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{root}/storage.sqlite3",
                       RETENTION_REPORT_ENABLED="false", AM_ATC_ENABLED="false")
            if case == "workers":
                check_workers(command, project, env, root, report)
            elif case == "escalation":
                check_escalation(command, project, env, root, report)
            elif case == "replay":
                check_replay(command, project, env, root, report)
            else:
                check_notifications(command, project, env, home, root, report)
            return
        if case == "cli-private":
            check_private_cli(command[0], project, env, root, report)
            return
        if case == "archive":
            check_archive(command, project, env, home, root, report)
            return
        if case == "search":
            check_search_pages(command, project, env, report)
            return
        if case in ("diagnostic", "diagnostic-damaged"):
            if case == "diagnostic-damaged":
                (default / "storage.sqlite3").write_bytes(b"invalid fixture" * 300)
            before = snapshot(home / "data")
            diagnostic = subprocess.run([command[0], "doctor", "locks", "--json"], cwd=project,
                                        env=env, capture_output=True, check=True, timeout=30)
            require(isinstance(json.loads(diagnostic.stdout), dict), "missing diagnostic response")
            report["exits"] = [diagnostic.returncode]
            require(snapshot(home / "data") == before, "read-only inspection changed mailbox")
            return
    if case in ("share", "fresh"):
        env["ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE"] = "1"
    elif case == "explicit":
        root = home / "chosen"
        root.mkdir()
        env.update(STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{root}/storage.sqlite3")
    elif case in ("auto", "force", "deny"):
        env["AM_EPHEMERAL_MODE"] = case
    if full:
        require(temporary.is_relative_to(scratch) and not ordinary.is_relative_to(scratch),
                "ordinary and ephemeral controls must be distinct")
        source = project / "payload.txt"
        source.write_bytes(ATTACHMENT)
        # Auto and force must override this default signal destination.
        env.update(NOTIFICATIONS_ENABLED="true", NOTIFICATIONS_DEBOUNCE_MS="0",
                   NOTIFICATIONS_SIGNALS_DIR=str(root / "signals"),
                   ALLOW_ABSOLUTE_ATTACHMENT_PATHS="true")
        report["fixture"] = str(home)
        if case == "deny":
            # Compare with an actual idle startup on the same database. Even before
            # any writes, recovery queues the active manifest and its empty baseline.
            with session(command, project, env, report) as (request, _):
                request("tools/list")
            empty_start = empty_recovery_state(default)

    with session(command, project, env, report) as (request, call):
        catalog = read_catalog(request)
        report["tools"] = len(catalog)
        report["suppression"] = {tool: supports_suppression(catalog, tool) for tool in SUPPRESSION_TOOLS}
        if case == "identity":
            check_identity(request, call, catalog, project, report)
            return
        identity = dict(program="codex-cli", model="test")
        if case == "deny":
            call("ensure_project", reject=True, human_key=str(project))
            call("register_agent", reject=True, project_key=str(project), name="GreenLake", **identity)
        else:
            slug = call("ensure_project", human_key=str(project))["slug"]
            report["first_write"] = "ensure_project"
            if full and case == "ordinary":
                check_tooling(request, catalog, report)
                require(report["tooling"]["project_calls"] == 1, "missing first project call")
                require(len(catalog) == 47 and report["tooling"]["identity"] == 11
                        and report["tooling"]["contacts"] == 4, "full tool inventory drift")
                require({"set_contact_policy", "rotate_agent_token", "revoke_agent_token"}
                        <= catalog.keys(), "missing contact or credential tools")
            if case in ("auto", "force"):
                roots = list(private.iterdir()) if private.is_dir() else []
                require(len(roots) == 1, "expected one isolated store")
                root = roots[0]
                if full:
                    other = call("ensure_project", human_key=str(ordinary))
                    require(other["slug"] != slug, "ordinary project aliased the temporary one")
                    report["ordinary_project"] = dict(slug=other["slug"], path=str(ordinary))
            if case == "ordinary":
                call("ensure_project", reject=True, human_key=str(temporary))
                call("macro_start_session", reject=True, human_key=str(temporary),
                     agent_name="BlueCloud", **identity)
            if full:
                require(report["suppression"]["register_agent"],
                        "registration suppression unavailable on this build")
            for name, key in [("GreenLake", str(project)), ("RedStone", slug)]:
                # Legacy responses stay in this private process and never enter the report.
                if full or report["suppression"]["register_agent"]:
                    result = call_suppressed(call, catalog, "register_agent", project_key=key,
                                             name=name, **identity)
                else:
                    result = call("register_agent", project_key=key, name=name, **identity)
                require(result["name"] == name, "unexpected registration")
            send = dict(project_key=slug, sender_name="GreenLake", to=["RedStone"],
                        subject="Citrine", body_md="Synthetic delivery")
            if full:
                lease = call("file_reservation_paths", project_key=slug, agent_name="GreenLake",
                             paths=[LEASE], exclusive=True, ttl_seconds=3600, reason="Delivery test")
                require(len(lease["granted"]) == 1 and not lease["conflicts"], "lease not granted")
                report["lease_id"] = lease["granted"][0]["id"]
                send.update(ack_required=True, attachment_paths=[str(source)], convert_images=False,
                            idempotency_key="delivery-proof")
            sent = call("send_message", **send)
            require(len(sent["deliveries"]) == 1, "unexpected delivery count")
            message = sent["deliveries"][0]["payload"]
            message_id = checked_message_id(message["id"])
            report["message_id"] = message_id
            if full:
                attachment, = message["attachments"]
                require(attachment["content_sha256"] == hashlib.sha256(ATTACHMENT).hexdigest()
                        and attachment["bytes"] == len(ATTACHMENT), "attachment payload mismatch")
                report["attachment"] = {key: attachment[key] for key in
                                        ("type", "media_type", "bytes", "sha1", "content_sha256",
                                         "width", "height", "path")}
                check_signal(home, root, slug, message_id, report)
                check_inbox(call, slug, message_id, report, "inbox")
                ack = call("acknowledge_message", project_key=slug, agent_name="RedStone",
                           message_id=message_id)
                require(ack["acknowledged"] and ack["message_id"] == message_id,
                        "ACK not accepted")

    if case == "deny":
        url = (default / "storage.sqlite3").as_uri() + "?mode=ro"
        with closing(sqlite3.connect(url, uri=True)) as db:
            require(not db.execute("SELECT 1 FROM projects").fetchall(), "denied project persisted")
            if full:
                for table in ("agents", "messages", "message_recipients", "file_reservations"):
                    require(not db.execute(f"SELECT 1 FROM {table}").fetchall(), "denied row persisted")
                inventory(home, default, report, empty_start=empty_start)
                require(not list(home.rglob(".git")) and not list(home.rglob("*.signal")),
                        "denied operation created an archive or notification")
        require(not list(home.rglob("project.json")), "denied project archived")
        return
    with session(command, project, env, report) as (request, call):
        check_inbox(call, slug, message_id, report, "reopened")
        if full:
            replay = call("send_message", **send)
            require(replay.get("idempotent_replay") is True, "send was not replayed")
            check_ids(report, "replay", [d["payload"]["id"] for d in replay["deliveries"]],
                      [message_id])
            conflicts = call("check_file_reservation_conflicts", project_key=slug,
                             agent_name="RedStone", paths=[LEASE])
            require(not conflicts["conflict_free"]
                    and conflicts["conflicts"][0]["holders"][0]["agent"] == "GreenLake",
                    "lease no longer excludes another agent")
            results = call("search_messages", project_key=slug, query="Citrine")
            check_ids(report, "search", [m["id"] for m in results["result"]], [message_id])
            if "ordinary_project" in report:
                other = report["ordinary_project"]
                resource = request("resources/read", uri=f"resource://agents/{other['slug']}?format=json")
                metadata = json.loads(resource["contents"][0]["text"])["project"]
                require(metadata["human_key"] == str(ordinary), "ordinary project lost at restart")
    inspect_store(home, root, project, slug, message_id, env, report)
    if neutral:
        report["modes"] = {str(p.relative_to(home)): oct(p.stat().st_mode & 0o777)
                           for p in [home / "data", root.parent, root, root / "storage.sqlite3"]}
        require((root / "storage.sqlite3").stat().st_mode & 0o077 == 0,
                "new database accessible to group or other users")
        if case == "cold":
            require(all(p.stat().st_mode & 0o777 == 0o700 for p in [home / "data", root.parent, root]),
                    "fresh mailbox directories are not private")
    if root != default:
        require(not list(default.iterdir()), "default store changed")


def select_command(argv):
    """Require the requested build to match a trusted PATH or workspace binary."""
    requested = Path(argv[0])
    if requested.name == "am" and argv[1:] == ["serve-stdio"]:
        name, args = "am", ["serve-stdio"]
    elif requested.name == "am" and argv[1:] == ["serve-http"] and os.name == "posix":
        name, args = "am", ["serve-http"]
    elif requested.name == "mcp-agent-mail" and not argv[1:]:
        name, args = "mcp-agent-mail", []
    elif requested.name == "mcp-agent-mail" and argv[1:] == ["serve"] and os.name == "posix":
        name, args = "mcp-agent-mail", ["serve"]
    else:
        raise SystemExit("expected mcp-agent-mail, am serve-stdio, or on POSIX, mcp-agent-mail serve or am serve-http")
    target = Path(__file__).resolve().parents[1] / "target"
    candidates = [target / profile / name for profile in ("debug", "release")]
    installed = shutil.which(name)
    if installed and Path(installed).is_absolute():
        candidates.append(Path(installed))
    # Preserve argv[0] when both installed names link to one executable.
    for candidate in candidates:
        if requested == candidate and candidate.is_file() and os.access(candidate, os.X_OK):
            return [str(candidate), *args]
    raise SystemExit("use an absolute workspace executable or put its trusted directory first in PATH")


def main(argv):
    full = argv[:1] == ["--full"]
    startup = argv[:1] == ["--startup"]
    identity = argv[:1] == ["--identity"]
    search = argv[:1] == ["--search"]
    signals = argv[:1] == ["--signals"]
    if full or startup or identity or search or signals:
        argv = argv[1:]
    if not argv:
        raise SystemExit("usage: check_stdio_mailbox.py [--full|--startup|--identity|--search|--signals] /path/to/mcp-agent-mail [serve] | /path/to/am {serve-stdio,serve-http}")
    command = select_command(argv)
    executable = Path(command[0])
    before = executable.stat()
    checksum = hashlib.sha256()
    with executable.open("rb") as binary:
        for chunk in iter(lambda: binary.read(1024 * 1024), b""):
            checksum.update(chunk)
    digest = checksum.hexdigest()
    expected = os.environ.get("AM_EXPECT_BINARY_SHA256")
    if expected is not None and expected != digest:
        raise SystemExit("requested binary digest mismatch")
    failures = 0
    cases = [] if startup else ["explicit", "share", "auto", "force", "deny", "fresh"]
    if identity:
        cases = ["identity", "archive"]
        if executable.name == "am":
            cases.append("cli-private")
    if search:
        cases = ["search"]
    if signals:
        cases = SIGNAL_CASES
    if full:
        # Both existing transport suites exercise BCC privacy and immutable
        # receipts. The full worker matrix also needs Linux and real TTL waits.
        cases.extend(["ordinary", "search", "signals-debounce"])
    if startup or full:
        cases.extend(["cold", "empty", *REFUSALS])
        if executable.name == "am":
            cases.extend(["diagnostic", "diagnostic-damaged"])
    for case in cases:
        report = dict(case=case, binary_sha256=digest, full=full,
                      transport="http" if uses_http(command) else "stdio")
        started = time.monotonic()
        try:
            require(os.path.samestat(before, executable.stat()), "executable replaced before probe")
            exercise(command, case, report, full)
            after = executable.stat()
            require(os.path.samestat(before, after) and before.st_ctime_ns == after.st_ctime_ns
                    and before.st_size == after.st_size, "executable changed during probe")
            report["status"] = "pass"
        except (AssertionError, OSError, ValueError, KeyError, IndexError,
                TypeError, sqlite3.Error, subprocess.SubprocessError, http.client.HTTPException) as error:
            failures += 1
            report["status"] = "fail"
            report["reason"] = str(error) if isinstance(error, AssertionError) else type(error).__name__
        report["seconds"] = round(time.monotonic() - started, 3)
        if identity or case in SIGNAL_CASES:
            report.pop("fixture", None)
        print(json.dumps(report), flush=True)
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
