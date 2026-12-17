"""Exercise the dependency roles in Cargo's platform-filtered metadata."""

import unittest

from scripts.check_embedded_consumer import PINS, accepted, inspect_graph


class ConsumerGraphTests(unittest.TestCase):
    def setUp(self):
        self.packages = []
        self.nodes = {}
        self.expected = {name: ("0.5.0", f"git+{name}#pinned") for name in PINS}
        self.package("host", "mail-host")
        self.package("storage", "mcp-agent-mail-storage")
        self.package("db", "mcp-agent-mail-db")
        self.edge("host", "storage")
        self.edge("storage", "db")
        for name, (_, source) in self.expected.items():
            self.package(name, name, source)
            if name != "asupersync":
                self.edge("db", name)
        self.package("registry", "asupersync", "registry+crates.io")

    def package(self, key, name, source=None, kind="lib"):
        self.packages.append({
            "id": key, "name": name, "version": "0.5.0", "source": source,
            "targets": [{"kind": [kind]}],
        })
        self.nodes[key] = {"id": key, "deps": [], "features": []}

    def edge(self, parent, key, kind=None, target=None):
        self.nodes[parent]["deps"].append({
            "pkg": key, "dep_kinds": [{"kind": kind, "target": target}],
        })

    def connect_runtime(self, mail="asupersync"):
        self.edge("host", "asupersync")
        self.edge("storage", mail)
        self.edge("db", mail)

    def graph(self):
        return inspect_graph({
            "workspace_members": ["host"], "packages": self.packages,
            "resolve": {"root": "host", "nodes": list(self.nodes.values())},
        }, self.expected)

    def test_same_version_different_source_fails_positive_and_explains_control(self):
        self.connect_runtime("registry")
        graph = self.graph()
        self.assertEqual(graph["mismatches"], ["asupersync"])
        self.assertFalse(accepted(graph, control=False))
        self.assertTrue(accepted(graph, control=True))
        self.nodes["registry"]["features"].append("test-internals")
        self.assertFalse(accepted(self.graph(), control=True))

    def test_duplicate_only_on_one_target_is_not_the_unpatched_control(self):
        self.connect_runtime()
        self.package("platform", "platform-library")
        self.edge("platform", "registry")
        # Cargo omits the platform edge when filtering for Linux.
        self.assertTrue(accepted(self.graph(), control=False))
        self.edge("host", "platform", target="cfg(windows)")
        graph = self.graph()
        self.assertFalse(accepted(graph, control=False))
        self.assertFalse(accepted(graph, control=True))
        registry = next(p for p in graph["paths"] if p["package"] == "registry")
        self.assertEqual(registry["via"], ["platform", "host"])

    def test_dev_build_and_proc_macro_edges_do_not_supply_the_normal_runtime(self):
        self.connect_runtime()
        self.edge("host", "registry", kind="dev")
        self.edge("db", "registry", kind="build")
        self.package("derive", "derive", kind="proc-macro")
        self.edge("storage", "derive")
        self.edge("derive", "registry")
        graph = self.graph()
        roles = {p["role"] for p in graph["paths"] if p["package"] == "registry"}
        self.assertEqual(roles, {"dev", "build", "proc-macro"})
        self.assertTrue(accepted(graph, control=False))
        self.assertFalse(accepted(graph, control=True))

    def test_runtime_free_profile_reports_missing_callers_without_passing(self):
        graph = self.graph()
        self.assertEqual(graph["missing"], ["asupersync"])
        self.assertEqual(graph["missing_callers"],
                         ["mail-host", "mcp-agent-mail-db", "mcp-agent-mail-storage"])
        self.assertFalse(accepted(graph, control=False))
        self.assertFalse(accepted(graph, control=True))
