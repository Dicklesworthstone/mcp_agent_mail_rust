"""GH#417. Paired Linux fetch_inbox measurements on one private mailbox image."""

import argparse
import hashlib
import hmac
import json
import os
import platform
import re
import shutil
import signal
import socket
import sqlite3
import statistics
import subprocess
import sys
import tarfile
import threading
import time
from bisect import bisect_left
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
from urllib.error import HTTPError

import release_smoke as smoke


REPO = Path(__file__).resolve().parents[3]
ORDER = ("AA1", "AA2", "A1", "B1", "B2", "A2")
WARMUP, BURST, IDLE = 10, 120, 15
MIB = 1024 * 1024
MAX_RSS_MIB = 350
MAX_GROWTH_MIB_PER_1K = 1
MAX_BIRTHS_PER_SEC = 1


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def write_json(path, data):
    with path.open("x", encoding="utf-8") as output:
        json.dump(data, output, sort_keys=True, indent=2, allow_nan=False)
        output.write("\n")


def target(binary):
    with binary.open("rb") as source:
        return smoke.elf_target(source.read(65536))


def signed_control(binary):
    """Bind the exact am executable to the installer's key and signed release tag."""
    key = re.search(r"(?m)^MINISIGN_PUBLIC_KEY='([^']+)'$", (REPO / "install.sh").read_text())
    require(key, "installer public key unavailable")
    root = binary.parent
    sums = root / "SHA256SUMS"
    verify = subprocess.run(
        ["minisign", "-Vm", str(sums), "-x", str(root / "SHA256SUMS.minisig"),
         "-P", key[1]], capture_output=True, text=True, timeout=30, check=True,
    )
    require("Trusted comment: mcp_agent_mail_rust v0.3.41 SHA256SUMS"
            in (verify.stdout + verify.stderr).splitlines(), "incorrect release tag")
    architecture = platform.machine()
    kind = target(binary)
    require(kind in (f"{architecture}-dynamic", f"{architecture}-static"), "foreign ELF")
    abi = "gnu" if kind.endswith("-dynamic") else "musl"
    archive = root / f"mcp-agent-mail-{architecture}-unknown-linux-{abi}.tar.xz"
    digest = smoke.sha256(archive)
    require(sums.read_text().splitlines().count(f"{digest}  {archive.name}") == 1,
            "control archive checksum mismatch")
    with tarfile.open(archive, "r:xz") as tar:
        members = [m for m in tar if m.name in ("am", "./am")]
        require(len(members) == 1 and members[0].isfile(), "ambiguous control archive")
        with tar.extractfile(members[0]) as source:
            expected = hashlib.file_digest(source, "sha256").hexdigest()
    require(hmac.compare_digest(smoke.sha256(binary), expected), "control differs from signed am")
    return {"sha256": expected, "target": kind, "archive_sha256": digest, "tag": "v0.3.41"}


def storage_digest(storage):
    """Include the WAL, certificates, archive and index in the replay identity."""
    digest = hashlib.sha256()
    for path in sorted(storage.rglob("*")):
        require(not path.is_symlink(), "linked file in mailbox fixture")
        if path.is_file():
            digest.update(os.fsencode(path.relative_to(storage)) + b"\0")
            digest.update(bytes.fromhex(smoke.sha256(path)))
    return digest.hexdigest()


def seed(root, control, digest):
    """Send through the incumbent and checkpoint by normal shutdown before copying."""
    arm = smoke.Arm("seed", control, root)

    def call(tool, **args):
        error, result = arm.call(tool, args, timeout=30)
        require(not error, f"seed failed at {tool}")
        return result

    sent = []
    try:
        arm.start(wait_for_readiness=True)
        require(smoke.sha256(Path(f"/proc/{arm.pid()}/exe")) == digest, "wrong seed executable")
        for project in (arm.proj1, arm.proj2):
            call("ensure_project", human_key=project)
            for agent in ("BlueLake", "GreenPond"):
                registration = call("register_agent", project_key=project, name=agent,
                                    program="codex-cli", model="synthetic")
                require(registration["name"] == agent, "registration identity mismatch")
        for i in range(32):
            mid = smoke.deliveries_id(call(
                "send_message", project_key=arm.proj1, sender_name="BlueLake", to=["GreenPond"],
                subject=f"burst {i}", body_md=f"seed {i} " + "sample " * 8192,
                ack_required=i % 4 == 0,
            ))
            require(type(mid) is int and mid > 0 and mid not in sent, "bad send receipt")
            sent.append(mid)
            if i % 4 == 0:
                call("acknowledge_message", project_key=arm.proj1, agent_name="GreenPond",
                     message_id=mid)
    finally:
        clean = arm.kill(signal.SIGTERM)
    require(clean and arm.proc.returncode == 0, "seed shutdown failed")
    # immutable=1 deliberately ignores the WAL. A seed which still needs
    # uncheckpointed writes is not a standalone comparison image.
    with closing(sqlite3.connect(arm.db_path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        require(db.execute("PRAGMA quick_check").fetchall() == [("ok",)], "bad seed DB")
        rows = db.execute(
            "SELECT m.id, r.ack_ts IS NOT NULL FROM messages m "
            "JOIN message_recipients r ON r.message_id=m.id "
            "JOIN agents a ON a.id=r.agent_id AND a.project_id=m.project_id "
            "JOIN projects p ON p.id=a.project_id "
            "WHERE p.human_key=? AND a.name='GreenPond' AND m.subject LIKE 'burst %' "
            "ORDER BY m.id", (arm.proj1,),
        ).fetchall()
    require(rows == [(mid, i % 4 == 0) for i, mid in enumerate(sent)], "seed delivery drift")
    size = arm.db_path.stat().st_size
    require(2.1 * MIB <= size <= 2.5 * MIB, f"seed size outside target ({size} bytes)")
    return {"bytes": size, "sha256": smoke.sha256(arm.db_path), "sent": sent,
            "storage_sha256": storage_digest(root / "storage"),
            "acks": len(sent[::4]), "project": arm.proj1}


def traced_pid(tracer, binary):
    children = Path(f"/proc/{tracer.pid}/task/{tracer.pid}/children")
    deadline = time.monotonic() + 15
    while tracer.poll() is None and time.monotonic() < deadline:
        for child in children.read_text().split():
            try:
                if Path(f"/proc/{child}/exe").samefile(binary):
                    return int(child)
            except FileNotFoundError:
                continue
        time.sleep(0.01)
    raise RuntimeError("strace did not launch the specified server")


def thread_births(lines, finish):
    """strace -z emits completed successful syscalls, including short-lived tasks."""
    terminated = False
    for line in lines:
        if " --- SIGTERM " in line:
            terminated = float(line.split()[1]) >= finish
        if "clone" not in line:
            continue
        match = re.fullmatch(
            r"\s*\d+\s+(\d+\.\d+)\s+clone3?\((.*)\)\s+=\s+([1-9]\d*)\s*", line)
        require(match, "incomplete or unrecognized clone trace")
        flags = re.search(r"\bflags=([^,}]+)", match[2])
        require(flags, "clone flags missing")
        if "CLONE_THREAD" in flags[1].split("|"):
            yield float(match[1])
    require(terminated, "thread trace ended before shutdown")


def sample(pid):
    proc = Path(f"/proc/{pid}")
    ticks = os.sysconf("SC_CLK_TCK")
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    result = {"cpu_s": (int(stat[11]) + int(stat[12])) / ticks,
              "fds": len(list((proc / "fd").iterdir()))}
    for file, keys in (("status", ("VmRSS", "VmHWM", "Threads")),
                       ("smaps_rollup", ("Rss", "Pss", "Anonymous"))):
        fields = dict(line.split(":", 1) for line in (proc / file).read_text().splitlines()
                      if ":" in line)
        for key in keys:
            result[key] = int(fields[key].split()[0])
    require(0 < result["VmRSS"] < 3 * 1024 * 1024, "server reached the 3 GiB safety limit")
    return result


def mcp_failure(payload):
    """Retain diagnostic error codes without including message bodies in the ledger."""
    code = smoke.error_code(payload)
    if re.fullmatch("[A-Z_]+", code):
        return f"mcp_{code}"
    if isinstance(payload, dict) and type(payload.get("code")) is int:
        return f"rpc_{payload['code']}"
    return smoke.classify_call(True, payload)


def workload(arm, pid, fixture, clients, durations):
    args = {"project_key": fixture["project"], "agent_name": "GreenPond",
            "include_bodies": False, "limit": 20}
    expected = list(reversed(fixture["sent"][-20:]))
    events = []
    samples = []
    stop = threading.Event()
    lock = threading.Lock()
    warmup, burst, idle = durations
    start = wall = cutoff = 0.0

    def synchronize():
        nonlocal start, wall, cutoff
        start = time.monotonic()
        wall = time.time()
        cutoff = start + warmup + burst

    gate = threading.Barrier(clients + 1, action=synchronize, timeout=30)

    def worker(client):
        session = smoke.Session(arm.url)
        gate.wait()
        while not stop.is_set():
            began = time.monotonic()
            if began >= cutoff:
                return
            outcome = "ok"
            try:
                error, rows = session.call("fetch_inbox", args, timeout=10)
                if error:
                    outcome = mcp_failure(rows)
                elif not isinstance(rows, list) or [r.get("id") for r in rows] != expected:
                    outcome = "wrong_inbox"
            except HTTPError as exc:
                outcome = f"http_{exc.code}"
                exc.close()
            except Exception as exc:
                outcome = type(exc).__name__
            ended = time.monotonic()
            with lock:
                events.append((began - start, ended - start, client, outcome))
            if outcome != "ok":
                stop.wait(0.05)

    def observe():
        data = sample(pid)
        with lock:
            data["completed"] = len(events)
        data["at"] = time.monotonic() - start
        data["wall"] = time.time()
        samples.append(data)

    def monitor(until):
        while True:
            observe()
            left = until - time.monotonic()
            if left <= 0:
                return
            time.sleep(min(left, 1))

    with ThreadPoolExecutor(max_workers=clients) as executor:
        jobs = [executor.submit(worker, i) for i in range(clients)]
        try:
            gate.wait()
            monitor(start + warmup)
            monitor(cutoff)
        finally:
            stop.set()
        for job in jobs:
            job.result()
    # Draining outstanding calls is measured independently of the idle window.
    drained = time.monotonic() - start
    monitor(start + drained + idle)
    return wall, drained, samples, events


def rss_slope(samples):
    """Least-squares change in resident MiB per thousand completed requests."""
    xs = [s["completed"] for s in samples]
    mean = statistics.fmean(xs)
    spread = sum((x - mean) ** 2 for x in xs)
    require(spread > 0, "no progress in burst interval")
    return 1000 / 1024 * sum((s["completed"] - mean) * s["VmRSS"] for s in samples) / spread


def summarize(root, wall, drained, samples, events, clients, durations):
    warmup, burst, idle = durations
    cutoff = warmup + burst
    finish = samples[-1]["at"]
    with (root / "attempts.jsonl").open("x", encoding="utf-8") as output:
        for began, end, client, outcome in events:
            print(json.dumps(dict(start=began, end=end, client=client, outcome=outcome)), file=output)
    require(finish >= drained + idle and drained >= cutoff, "truncated phase")
    require(all(abs(s["wall"] - wall - s["at"]) < 0.25 for s in samples), "wall clock moved")
    with (root / "clone.log").open(encoding="utf-8") as trace:
        births = sorted(t - wall for t in thread_births(trace, samples[-1]["wall"]))
    require(births and births[0] < 0, "no startup thread trace")

    def count_births(lo, hi):
        return bisect_left(births, hi) - bisect_left(births, lo)

    with (root / "intervals.jsonl").open("x", encoding="utf-8") as output:
        previous = 0
        completed = 0
        for row in samples:
            end = row["at"]
            row["births"] = count_births(previous, end)
            window = events[completed:row["completed"]]
            row["errors"] = sum(e[3] != "ok" for e in window)
            row["calls"] = len(window)
            completed = row["completed"]
            row["phase"] = ("warmup" if end < warmup else "burst" if end < cutoff
                            else "drain" if end < drained else "idle")
            row["interval_s"] = end - previous
            previous = end
            print(json.dumps(row), file=output)
    phases = {}
    for name, lo, hi in (("warmup", 0, warmup), ("burst", warmup, cutoff),
                         ("drain", cutoff, drained), ("idle", drained, finish)):
        count = count_births(lo, hi)
        phases[name] = {"seconds": hi - lo, "thread_births": count,
                        "births_per_second": count / (hi - lo) if hi > lo else None}
    burst_calls = [e for e in events if warmup <= e[0] < cutoff]
    latencies = [(e[1] - e[0]) * 1000 for e in burst_calls]
    active = [s for s in samples if warmup <= s["at"] <= cutoff]
    errors = Counter(e[3] for e in events if e[3] != "ok")
    gaps = [s["interval_s"] for s in samples if not 0 < s["interval_s"] <= 2.5]
    require({e[2] for e in burst_calls} == set(range(clients)), "missing burst client")
    require(len(active) >= 2 and not gaps,
            f"insufficient samples ({len(active)} burst samples, {len(gaps)} invalid intervals, "
            f"longest gap {max(gaps, default=0):.3f}s, {len(events)} calls, errors {dict(errors)})")
    require(samples[-1]["completed"] == len(events), "incomplete call ledger")
    return {
        "phases": phases, "calls": len(events), "burst_calls": len(burst_calls),
        "calls_per_second": len(burst_calls) / burst,
        "errors": dict(errors),
        "latency_ms": {f"p{q}": smoke.percentile(latencies, q / 100) for q in (50, 95, 99)},
        "cpu_s": samples[-1]["cpu_s"] - samples[0]["cpu_s"],
        "peak_threads": max(s["Threads"] for s in samples),
        "peak_fds": max(s["fds"] for s in samples),
        "peak_mib": max(s["VmHWM"] for s in samples) / 1024,
        "settled_mib": samples[-1]["VmRSS"] / 1024,
        "rss_mib_per_1k": rss_slope(active),
        "sample_count": len(samples),
    }


def run_arm(name, binary, digest, directory, fixture, clients, durations):
    root = directory / name
    root.mkdir()
    storage = root / "storage"
    shutil.copytree(directory / "seed" / "storage", storage, symlinks=True)
    arm = smoke.Arm(name, binary, root)
    require(storage_digest(storage) == fixture["storage_sha256"], "mailbox fixture changed")
    require(smoke.sha256(arm.db_path) == fixture["sha256"], "seed image changed")
    command = [
        "strace", "--kill-on-exit", "--seccomp-bpf", "-f", "-qq", "-ttt", "-z",
        "-e", "trace=clone,clone3", "-o", str(root / "clone.log"),
        "--", str(binary), "serve-http", "--host", "127.0.0.1", "--port", str(arm.port),
        "--no-auth", "--no-tui",
    ]
    with arm.server_log.open("xb") as log:
        tracer = subprocess.Popen(command, cwd=root, env=arm.env(), stdout=log, stderr=log)
    arm.proc = tracer
    handle = None
    try:
        pid = traced_pid(tracer, binary)
        handle = os.pidfd_open(pid)
        proc = Path(f"/proc/{pid}")
        actual = smoke.sha256(proc / "exe")
        require(actual == digest, "server executable mismatch")
        arm.wait_for_http(wait_for_readiness=True)
        load_start = os.getloadavg()
        evidence = workload(arm, pid, fixture, clients, durations)
        require(tracer.poll() is None and smoke.sha256(proc / "exe") == digest,
                "server disappeared or changed")
    finally:
        try:
            if handle is not None:
                try:
                    signal.pidfd_send_signal(handle, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                os.close(handle)
                tracer.wait(timeout=60)
        finally:
            # --kill-on-exit confines forced cleanup to this tracer's own children.
            if tracer.poll() is None:
                tracer.kill()
                tracer.wait(timeout=10)
    result = summarize(root, *evidence, clients, durations)
    result.update(arm=name, executable_sha256=actual, db_sha256=fixture["sha256"],
                  storage_sha256=fixture["storage_sha256"],
                  load_start=load_start, load_end=os.getloadavg(),
                  clean_shutdown=tracer.returncode == 0 and not proc.exists(),
                  exit_code=tracer.returncode)
    write_json(root / "result.json", result)
    return result


def validate_candidate(binary, control, pin, diagnostic):
    digest = smoke.sha256(binary)
    require(target(binary) == control["target"], "candidate and control ELF targets differ")
    require(digest != control["sha256"], "candidate is the signed control")
    require(diagnostic or pin, "release candidate SHA-256 pin required")
    if pin:
        require(digest == pin, "candidate SHA-256 does not match release pin")
    return digest


def judge(arms, diagnostic):
    """Require repeatable excitation above the same-run A/A spread, in both orders."""
    require(tuple(a["arm"] for a in arms) == ORDER, "incomplete or reordered comparison")
    require(len({(a["db_sha256"], a["storage_sha256"]) for a in arms}) == 1,
            "mailbox mismatch")
    null = arms[:2]
    baseline = [arms[2], arms[5]]
    candidate = arms[3:5]
    control_ids = {a["executable_sha256"] for a in null + baseline}
    test_ids = {a["executable_sha256"] for a in candidate}
    require(len(control_ids) == len(test_ids) == 1 and control_ids.isdisjoint(test_ids),
            "unbalanced executable identities")
    failures = []
    for a in arms:
        label = a["arm"]
        if a["errors"]:
            failures.append(f"{label} request errors")
        if not a["clean_shutdown"]:
            failures.append(f"{label} unclean shutdown")
        if not diagnostic and any(a["phases"][phase]["seconds"] < minimum for phase, minimum in
                                  (("warmup", WARMUP), ("burst", BURST), ("idle", IDLE))):
            failures.append(f"{label} short measurement")
    for b in candidate:
        label = b["arm"]
        if b["phases"]["burst"]["births_per_second"] > MAX_BIRTHS_PER_SEC:
            failures.append(f"{label} thread churn")
        if b["settled_mib"] >= MAX_RSS_MIB:
            failures.append(f"{label} retained RSS")
        if b["rss_mib_per_1k"] > MAX_GROWTH_MIB_PER_1K:
            failures.append(f"{label} RSS growth")

    comparison = {}
    for key, metric, limit in (
        ("births_per_second", lambda a: a["phases"]["burst"]["births_per_second"],
         MAX_BIRTHS_PER_SEC),
        ("settled_mib", lambda a: a["settled_mib"], MAX_RSS_MIB),
    ):
        spread = abs(metric(null[0]) - metric(null[1]))
        deltas = [metric(a) - metric(b) for a, b in zip(baseline, candidate, strict=True)]
        comparison[key] = {
            "aa_absolute_difference": spread, "paired_control_minus_candidate": deltas,
            "reproduced_above_noise": min(map(metric, baseline)) > limit and min(deltas) > spread,
        }
    if not any(v["reproduced_above_noise"] for v in comparison.values()):
        failures.append("no repeatable incumbent regression above A/A noise")
    verdict = "FAIL" if failures else "PASS"
    return {"comparison": comparison, "failures": failures,
            "verdict": "NO_VERDICT" if diagnostic else verdict}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--control-bin", required=True, type=Path)
    parser.add_argument("--bin", required=True, type=Path)
    parser.add_argument("--candidate-sha256", help="expected digest from the release build")
    parser.add_argument("--out", required=True, type=Path, help="fresh private artifact directory")
    parser.add_argument("--diagnostic", action="store_true",
                        help="short rehearsal without a release verdict")
    args = parser.parse_args()

    def interrupted(signum, _frame):
        # Unwind through the arm's shutdown path on a suite timeout.
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupted)
    directory = args.out.absolute()
    directory.mkdir(mode=0o700, parents=True)
    clients = 16
    durations = (3, 8, 3) if args.diagnostic else (WARMUP, BURST, IDLE)
    receipt = {
        "verdict": "FAIL", "diagnostic": args.diagnostic, "arms": [], "order": ORDER,
        "clients": clients, "warmup_burst_idle_s": durations,
        "limits": {"max_births_per_second": MAX_BIRTHS_PER_SEC,
                   "max_rss_mib_exclusive": MAX_RSS_MIB,
                   "max_growth_mib_per_1k": MAX_GROWTH_MIB_PER_1K},
        "host": socket.gethostname(), "kernel": platform.release(),
        "cpu_governors": smoke.cpu_governors(), "cpus": sorted(os.sched_getaffinity(0)),
        "driver_sha256": smoke.sha256(Path(__file__)),
        "helper_sha256": smoke.sha256(Path(smoke.__file__)),
        "expected_candidate_sha256": args.candidate_sha256,
    }
    try:
        control = args.control_bin.absolute()
        candidate = args.bin.absolute()
        signed = receipt["control"] = signed_control(control)
        digest = receipt["candidate_sha256"] = validate_candidate(
            candidate, signed, args.candidate_sha256, args.diagnostic)
        fixture = receipt["seed"] = seed(directory / "seed", control, signed["sha256"])
        for name in ORDER:
            print(f"Starting {name}", flush=True)
            receipt["incomplete_arm"] = name
            binary, expected = ((candidate, digest) if name.startswith("B")
                                else (control, signed["sha256"]))
            arm = run_arm(name, binary, expected, directory, fixture, clients, durations)
            receipt["arms"].append(arm)
            receipt.pop("incomplete_arm")
        receipt.update(judge(receipt["arms"], args.diagnostic))
    except Exception as exc:
        receipt["error"] = f"{type(exc).__name__} {exc}"
        print(receipt["error"], file=sys.stderr)
    finally:
        write_json(directory / "receipt.json", receipt)
    print(receipt["verdict"], directory / "receipt.json")
    return {"FAIL": 1, "NO_VERDICT": 2, "PASS": 0}[receipt["verdict"]]


if __name__ == "__main__":
    sys.exit(main())
