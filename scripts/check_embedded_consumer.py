#!/usr/bin/env python3
"""Resolve the embedded mailbox from fresh Cargo roots. No compilation or mailbox access."""

import argparse
import hashlib
import hmac
import json
import os
import subprocess
import tempfile
import time
import tomllib
from collections import Counter, deque
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The native distribution matrix in .github/workflows/dist.yml.
TARGETS = (
    "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl", "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin", "aarch64-apple-darwin", "x86_64-pc-windows-msvc",
)
PINS = ("asupersync", "fsqlite-core", "sqlmodel-core", "sqlmodel-pool", "sqlmodel-frankensqlite")
DIRECT = {"storage": ("storage",), "server": ("server",), "union": ("storage", "server")}
FEATURES = {
    "default": "",
    "portable": ', default-features = false, features = ["portable"]',
    "combined": ', features = ["portable"]',
}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def make_host(directory, libraries, profile, patches, control):
    """Seed the consumer lock, then let Cargo resolve from the consumer's own workspace."""
    (directory / "src").mkdir(parents=True)
    dependencies = []
    imports = ["pub use asupersync::Cx;"]
    for library in libraries:
        name = f"mcp-agent-mail-{library}"
        path = json.dumps(str(ROOT / "crates" / name))
        dependencies.append(f"{name} = {{ path = {path}{FEATURES[profile]} }}")
        imports.append(f"pub use mcp_agent_mail_{library} as {library};")
    # A host already using the suite's runtime must share its Cx with mail.
    runtime = patches["asupersync"]
    lines = [
        '[package]', 'name = "mail-host"', 'version = "0.1.0"', 'edition = "2024"',
        'publish = false', '', '[workspace]', '', '[dependencies]',
        f'asupersync = {{ git = "{runtime["git"]}", rev = "{runtime["rev"]}" }}',
        *dependencies,
    ]
    if not control:
        lines += ["", "[patch.crates-io]"]
        for name in PINS:
            pin = patches[name]
            lines.append(f'{name} = {{ git = "{pin["git"]}", rev = "{pin["rev"]}" }}')
    (directory / "Cargo.toml").write_text("\n".join(lines) + "\n")
    (directory / "src/lib.rs").write_text("\n".join(imports) + "\n")
    (directory / "Cargo.lock").write_bytes((ROOT / "Cargo.lock").read_bytes())


def inspect_graph(metadata, expected):
    """Keep a shortest reverse path for each distinct package and dependency role."""
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    if metadata["workspace_members"] != [root] or packages[root]["name"] != "mail-host":
        raise ValueError("expected the host to be the sole workspace member")
    queue = deque([(root, "normal", [])])
    seen, identities, paths, forbidden = set(), {}, [], set()
    callers = {}
    while queue:
        key, role, parents = queue.popleft()
        if (key, role) in seen:
            continue
        seen.add((key, role))
        package, node = packages[key], nodes[key]
        name = package["name"]
        if name in expected:
            paths.append({
                "name": name, "package": key, "source": package["source"], "role": role,
                "features": node["features"], "via": parents[::-1],
            })
            if role == "normal":
                identities.setdefault(name, set()).add((package["version"], package["source"]))
        if name == "tokio" or (name == "asupersync" and "test-internals" in node["features"]):
            forbidden.add(key)
        for dep in node["deps"]:
            child = packages[dep["pkg"]]
            for edge in dep["dep_kinds"]:
                kind = edge["kind"] or "normal"
                if role == kind == "normal" and child["name"] == "asupersync":
                    callers[key] = {
                        "name": name, "id": child["id"], "source": child["source"],
                        "version": child["version"],
                        "workspace_pin": (child["version"], child["source"]) == expected["asupersync"],
                    }
                if kind == "normal" and any("proc-macro" in t["kind"] for t in child["targets"]):
                    kind = "proc-macro"
                queue.append((child["id"], kind if role == "normal" else role, parents + [key]))
    mismatches = sorted(name for name, ids in identities.items() if ids != {expected[name]})
    counts = Counter(role for _, role in seen)
    required = {"mail-host", "mcp-agent-mail-storage", "mcp-agent-mail-db"}
    if "mcp-agent-mail-server" in {packages[key]["name"] for key, _ in seen}:
        required.add("mcp-agent-mail-server")
    return {
        "paths": paths, "runtime_callers": callers, "mismatches": mismatches,
        "missing_callers": sorted(required - {packages[key]["name"] for key in callers}),
        "missing": sorted(set(PINS) - identities.keys()), "forbidden": sorted(forbidden),
        "packages_by_role": {r: counts[r] for r in ("normal", "build", "proc-macro", "dev")},
    }


def accepted(graph, control):
    if graph["missing"] or graph["missing_callers"] or graph["forbidden"]:
        return False
    callers = graph["runtime_callers"].values()
    runtimes = {runtime["id"] for runtime in callers}
    if control:
        # A split in an unrelated dependency cannot stand in for the host
        # and the mailbox receiving incompatible Cx types.
        host = next(c for c in callers if c["name"] == "mail-host")
        return (
            "asupersync" in graph["mismatches"] and set(graph["mismatches"]) <= set(PINS)
            and len(runtimes) == 2 and host["workspace_pin"]
            and all(c["version"] == host["version"] and (c["source"] or "").startswith("registry+")
                    for c in callers if c["name"] in ("mcp-agent-mail-storage", "mcp-agent-mail-db"))
        )
    return not graph["mismatches"] and len(runtimes) == 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", action="append", choices=TARGETS,
                        help="restrict to selected release targets, repeatable")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--shallow", action="store_true", help="use Cargo's shallow Git cache")
    args = parser.parse_args()
    toolchain = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]
    env = dict(os.environ, RUSTUP_TOOLCHAIN=toolchain["channel"])
    compiler = subprocess.check_output(["rustc", "-vV"], text=True, env=env, timeout=30)
    host = next(line.split()[1] for line in compiler.splitlines() if line.startswith("host:"))
    targets = [triple for triple in TARGETS if not args.target or triple in args.target]
    patches = tomllib.loads((ROOT / "Cargo.toml").read_text())["patch"]["crates-io"]
    expected = {}
    for pkg in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]:
        name = pkg["name"]
        if name == "asupersync" or name.startswith(("fsqlite", "sqlmodel")):
            if name in expected:
                raise ValueError(f"ambiguous workspace pin for {name}")
            expected[name] = (pkg["version"], pkg["source"])
    if Path(tempfile.gettempdir()).resolve().is_relative_to(ROOT):
        parser.error("set TMPDIR outside the Agent Mail checkout")
    output = Path(tempfile.mkdtemp(prefix="mail-consumer-")).resolve()
    print(f"Evidence: {output}", flush=True)
    options = ["-Zgit=shallow-deps"] if args.shallow else []
    if args.offline:
        options.append("--offline")
    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, timeout=30,
    ).strip()
    lock_hash = digest(ROOT / "Cargo.lock")
    results = []
    cases = [("storage", "portable", True)]
    cases += [(name, mode, False) for name in DIRECT for mode in ("default", "portable")]
    cases.append(("union", "combined", False))
    for name, profile, control in cases:
        directory = output / ("unpatched" if control else f"{name}-{profile}")
        make_host(directory, DIRECT[name], profile, patches, control)
        for index, target in enumerate(targets):
            started = time.monotonic()
            row = {"case": directory.name, "target": target, "control": control,
                   "manifest_sha256": digest(directory / "Cargo.toml")}
            results.append(row)
            # Cargo tree preserves the actual target/host split and build edges.
            # Cargo metadata gives unabridged source identities, including Git SHAs.
            tree = [*options, "tree", "--target", target, "--edges", "normal,build,dev",
                    "--format", "{p} features={f}"]
            if index:
                tree.append("--locked")
            metadata = [*options, "metadata", "--locked", "--format-version", "1",
                        "--filter-platform", target]
            row["commands"] = [["cargo", *tree], ["cargo", *metadata]]
            with (directory / f"{index}.log").open("w", encoding="utf-8") as log:
                try:
                    with (directory / f"{index}.tree").open("w", encoding="utf-8") as out:
                        subprocess.run(
                            ["cargo", *tree], cwd=directory, env=env, stdout=out, stderr=log,
                            check=True, timeout=300,
                        )
                    data = json.loads(subprocess.check_output(
                        ["cargo", *metadata], cwd=directory, env=env, stderr=log, timeout=300,
                    ))
                    row.update(inspect_graph(data, expected))
                    row["lock_sha256"] = digest(directory / "Cargo.lock")
                    row["status"] = "pass" if accepted(row, control) else "fail"
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
                    row.update(status="unrun", error=str(error))
            row["elapsed_ms"] = round((time.monotonic() - started) * 1000)
            print(directory.name, target, row["status"], row.get("mismatches", []), flush=True)
    counts = Counter(row["status"] for row in results)
    if not hmac.compare_digest(lock_hash, digest(ROOT / "Cargo.lock")):
        raise ValueError("workspace lockfile changed during resolution")
    report = {
        "revision": revision, "script_sha256": digest(Path(__file__)), "host": host,
        "compiler": compiler, "input_lock_sha256": lock_hash,
        "totals": {k: counts[k] for k in ("pass", "fail", "unrun")}, "results": results,
    }
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(report["totals"])
    return int(counts["pass"] != len(results))


if __name__ == "__main__":
    raise SystemExit(main())
