"""Exercise a real stdio executable in fresh private homes, without logging RPCs."""

import hashlib
import json
import os
from pathlib import Path
import select
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing, contextmanager


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def contains_credential(value):
    if isinstance(value, dict):
        return "registration_token" in value or any(map(contains_credential, value.values()))
    if isinstance(value, list):
        return any(map(contains_credential, value))
    if isinstance(value, str) and value.lstrip().startswith(("{", "[")):
        try:
            return contains_credential(json.loads(value))
        except ValueError:
            return "registration_token" in value
    return False


@contextmanager
def session(command, project, env, report):
    process = subprocess.Popen(
        command, cwd=project, env=env, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    sequence = 0

    def request(method, **params):
        nonlocal sequence
        sequence += 1
        payload = dict(jsonrpc="2.0", method=method, params=params, id=sequence)
        process.stdin.write(json.dumps(payload).encode() + b"\n")
        process.stdin.flush()
        require(select.select([process.stdout], [], [], 30)[0], f"{method} timed out")
        line = process.stdout.readline()
        require(line, f"EOF during {method}")
        response = json.loads(line)
        require(response.get("id") == sequence and "result" in response, f"{method} failed")
        return response["result"]

    def call(tool, *, reject=False, **args):
        reply = request("tools/call", name=tool, arguments=args)
        if reject:
            require(reply.get("isError") and "isolated mailbox" in str(reply),
                    f"{tool} did not refuse a shared write")
            return None
        require(not reply.get("isError"), f"{tool} failed")
        result = json.loads(reply["content"][0]["text"])
        if args.get("return_registration_token") is False:
            require(not contains_credential(reply)
                    and result.get("registration_token_returned") is False,
                    "token suppression contract failed")
        return result

    try:
        info = request("initialize", protocolVersion="2024-11-05", capabilities={},
                       clientInfo=dict(name="mailbox-test", version="1"))
        report["version"] = info["serverInfo"]["version"]
        process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        process.stdin.flush()
        yield request, call
    finally:
        process.stdin.close()
        exit_code = process.wait(timeout=30)
        process.stdout.close()
        report.setdefault("exits", []).append(exit_code)
        require(exit_code == 0, f"stdio exit {exit_code}")


def inspect_store(home, root, project, slug, message_id, env, report):
    databases = sorted(home.rglob("storage.sqlite3"))
    archives = sorted(path.parent for path in home.rglob(".git"))
    report["databases"] = [str(path.relative_to(home)) for path in databases]
    report["archives"] = [str(path.relative_to(home)) for path in archives]
    require(databases == [root / "storage.sqlite3"], "database outside selected mailbox")
    require(archives == [root], "missing or split Git history")
    db = sqlite3.connect(databases[0].as_uri() + "?mode=ro", uri=True)
    try:
        require(db.execute("SELECT slug, human_key FROM projects").fetchall()
                == [(slug, str(project))], "wrong SQL project")
        require(db.execute("SELECT name FROM agents ORDER BY name").fetchall()
                == [("GreenLake",), ("RedStone",)], "wrong SQL identities")
        rows = db.execute(
            "SELECT m.id, a.name, r.name FROM messages m JOIN agents a ON a.id=m.sender_id "
            "JOIN message_recipients d ON d.message_id=m.id JOIN agents r ON r.id=d.agent_id "
            "WHERE m.subject='Citrine' AND m.body_md='Synthetic delivery'"
        ).fetchall()
        require(rows == [(message_id, "GreenLake", "RedStone")], "SQL delivery mismatch")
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

    metadata = json.loads(committed(prefix + "project.json"))
    require(metadata["slug"] == slug and metadata["human_key"] == str(project),
            "committed project mismatch")
    for name in ["GreenLake", "RedStone"]:
        profile = json.loads(committed(prefix + f"agents/{name}/profile.json"))
        require(profile["name"] == name, "committed profile mismatch")
    for folder in ["messages/", "agents/GreenLake/outbox/", "agents/RedStone/inbox/"]:
        copies = [p for p in paths if p.startswith(prefix + folder)
                  and p.endswith(f"__{message_id}.md")]
        require(len(copies) == 1, f"missing or duplicate {folder} copy")
        header, _, body = committed(copies[0]).partition(b"\n---\n")
        envelope = json.loads(header.removeprefix(b"---json\n"))
        expected = dict(id=message_id, subject="Citrine", project_slug=slug,
                        project=str(project), to=["RedStone"])
        require(all(envelope.get(k) == v for k, v in expected.items())
                and envelope["from"] == "GreenLake" and body.strip() == b"Synthetic delivery",
                f"incorrect committed {folder} copy")


def exercise(command, case, report):
    home = Path(tempfile.mkdtemp(prefix="am-session-")).resolve()
    report["fixture"] = home.name
    project = home / "alpha"
    project.mkdir()
    default = home / "data/mcp-agent-mail/git_mailbox_repo"
    private = home / "private"
    root = default
    env = dict(HOME=str(home), PATH=os.environ["PATH"], TMPDIR=str(home),
               AM_EPHEMERAL_ROOT=str(private), TUI_ENABLED="false",
               AM_NO_UPDATE_CHECK="1", GIT_CONFIG_NOSYSTEM="1")
    for key in ["DATA", "CONFIG", "STATE", "CACHE"]:
        env[f"XDG_{key}_HOME"] = str(home / key.lower())
    if case != "fresh":
        default.mkdir(parents=True)
    if case in ("share", "fresh"):
        env["ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE"] = "1"
    elif case == "explicit":
        root = home / "chosen"
        root.mkdir()
        env.update(STORAGE_ROOT=str(root), DATABASE_URL=f"sqlite:///{root}/storage.sqlite3")
    else:
        env["AM_EPHEMERAL_MODE"] = case

    with session(command, project, env, report) as (request, call):
        catalog = {}
        page = request("tools/list")
        while True:
            catalog.update((tool["name"], tool["inputSchema"].get("properties", {}))
                           for tool in page["tools"])
            if not page.get("nextCursor"):
                break
            page = request("tools/list", cursor=page["nextCursor"])
        report["tools"] = len(catalog)
        report["suppression"] = {
            tool: "return_registration_token" in catalog[tool]
            for tool in ["register_agent", "create_agent_identity"]
        }
        identity = dict(program="codex-cli", model="test")
        if case == "deny":
            call("ensure_project", reject=True, human_key=str(project))
            call("register_agent", reject=True, project_key=str(project), name="GreenLake", **identity)
        else:
            slug = call("ensure_project", human_key=str(project))["slug"]
            for name, key in [("GreenLake", str(project)), ("RedStone", slug)]:
                # Legacy responses stay in this private process and never enter the report.
                if report["suppression"]["register_agent"]:
                    identity["return_registration_token"] = False
                result = call("register_agent", project_key=key, name=name, **identity)
                require(result["name"] == name, "unexpected registration")
            sent = call("send_message", project_key=slug, sender_name="GreenLake",
                        to=["RedStone"], subject="Citrine", body_md="Synthetic delivery")
            message_id = sent["deliveries"][0]["payload"]["id"]
            report["message_id"] = message_id

    if case == "deny":
        url = (default / "storage.sqlite3").as_uri() + "?mode=ro"
        with closing(sqlite3.connect(url, uri=True)) as db:
            require(not db.execute("SELECT 1 FROM projects").fetchall(), "denied project persisted")
        require(not list(home.rglob("project.json")), "denied project archived")
        return
    with session(command, project, env, report) as (_, call):
        inbox = call("fetch_inbox", agent_name="RedStone", project_key=slug, include_bodies=True)
        ids = [m["id"] for m in inbox if m["body_md"] == "Synthetic delivery"]
        require(ids == [message_id], "reopened inbox mismatch")
    if case in ("auto", "force"):
        roots = list(private.iterdir()) if private.is_dir() else []
        require(len(roots) == 1, "expected one isolated store")
        root = roots[0]
    inspect_store(home, root, project, slug, message_id, env, report)
    if root != default:
        require(not list(default.iterdir()), "default store changed")


def main(argv):
    if not argv:
        raise SystemExit("usage: check_stdio_mailbox.py /path/to/mcp-agent-mail | /path/to/am serve-stdio")
    executable = Path(argv[0])
    if not executable.is_absolute() or not executable.is_file() or not os.access(executable, os.X_OK):
        raise SystemExit("select an executable by absolute path")
    # Preserve argv[0] for installations where both names link to one binary.
    if executable.name == "am" and argv[1:] == ["serve-stdio"]:
        command = [str(executable), "serve-stdio"]
    elif executable.name == "mcp-agent-mail" and not argv[1:]:
        command = [str(executable)]
    else:
        raise SystemExit("only mcp-agent-mail or am serve-stdio can be exercised")
    checksum = hashlib.sha256()
    with executable.open("rb") as binary:
        for chunk in iter(lambda: binary.read(1024 * 1024), b""):
            checksum.update(chunk)
    digest = checksum.hexdigest()
    failures = 0
    for case in ("explicit", "share", "auto", "force", "deny", "fresh"):
        report = dict(case=case, binary_sha256=digest)
        started = time.monotonic()
        try:
            exercise(command, case, report)
            report["status"] = "pass"
        except (AssertionError, OSError, ValueError, KeyError, IndexError,
                TypeError, sqlite3.Error, subprocess.SubprocessError) as error:
            failures += 1
            report["status"] = "fail"
            report["reason"] = str(error) if isinstance(error, AssertionError) else type(error).__name__
        report["seconds"] = round(time.monotonic() - started, 3)
        print(json.dumps(report), flush=True)
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
