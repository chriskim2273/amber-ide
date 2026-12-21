#!/usr/bin/env python3
"""M0a direct-launch parity, privacy, drift, and shutdown tests.

Uses real offline launches: ``npm exec`` vs direct Node entry, and
``uv tool run`` vs the direct venv console entry, from private local
fixtures only. No daemon, network, or live configuration is touched.
"""
import json
import shutil
import signal
import sys
import tempfile
import time
import unittest
from pathlib import Path

import amber_memory_fixture as fx

HAVE_NODE = shutil.which("node") and shutil.which("npm")
HAVE_UV = shutil.which("uv")


def _wait_record(path, timeout=10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if Path(path).exists():
            return json.loads(Path(path).read_text(encoding="utf-8"))
        time.sleep(0.02)
    raise TimeoutError("fixture did not write its private record")


class ToolLaunchTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix="amber-tool-launch-"))
        cls.clients = []
        cls.node_fix = None
        cls.py_fix = None
        if HAVE_NODE:
            cls.node_fix = fx.setup_node_fixture(cls.root / "node")
        if HAVE_UV:
            cls.py_fix = fx.setup_python_fixture(cls.root / "python")
        cls.fake_wrapper = fx.write_fake_wrapper(cls.root / "wrap")

    @classmethod
    def tearDownClass(cls):
        for c in cls.clients:
            try:
                if c.proc and c.proc.poll() is None:
                    c.kill()
            except Exception:
                pass
        import shutil as _sh
        _sh.rmtree(cls.root, ignore_errors=True)

    def spawn(self, argv, cwd, env=None, record_name=None):
        record = None
        if record_name:
            record = self.root / record_name
            argv = fx.with_record(argv, record)
        client = fx.StdioClient(
            argv, cwd=cwd,
            env=env or fx.private_env(self.root)).spawn()
        self.clients.append(client)
        return client, record

    def direct_py_argv(self, *args):
        scripts = Path(__file__).resolve().parent
        return [sys.executable, str(scripts / "amber_memory_fixture.py"),
                *args]

    # -- required M0a tests -------------------------------------------------

    def test_wrapper_residency(self):
        # Fake package runner stays resident (tree >= 2) while serving.
        client, record = self.spawn(
            [sys.executable, str(self.fake_wrapper), "--",
             *self.direct_py_argv("--touch-mib", "2")],
            cwd=self.root, record_name="wrap-record.json")
        try:
            client.initialize()
            rec = _wait_record(record)
            self.assertEqual(client.call("echo", {"value": "x"})["result"]
                             ["content"][0]["text"], "x")
            m = client.measure()
            self.assertGreaterEqual(m.process_count, 2)
            self.assertNotEqual(rec["pid"], client.root_pid)
            self.assertTrue(client.alive())
        finally:
            client.close_stdin()
            client.wait(timeout=10)

    @unittest.skipUnless(HAVE_NODE, "node/npm unavailable")
    def test_real_npm_wrapper_residency(self):
        direct, _ = self.spawn(self.node_fix.direct_argv("--touch-mib", "2"),
                               cwd=self.root)
        wrapper, _ = self.spawn(self.node_fix.wrapper_argv("--touch-mib", "2"),
                                cwd=self.node_fix.project_dir)
        try:
            for c in (direct, wrapper):
                c.initialize()
                c.list_tools()
            time.sleep(0.5)
            dm, wm = direct.measure(), wrapper.measure()
            self.assertEqual(dm.process_count, 1)
            self.assertGreater(wm.process_count, dm.process_count)
            if dm.pss_anon_kib is not None and wm.pss_anon_kib is not None:
                self.assertGreater(wm.pss_anon_kib, dm.pss_anon_kib)
        finally:
            for c in (direct, wrapper):
                c.close_stdin()
                try:
                    c.wait(timeout=15)
                except Exception:
                    c.kill()

    @unittest.skipUnless(HAVE_NODE, "node/npm unavailable")
    def test_direct_stdio_parity(self):
        transcripts = {}
        counts = {}
        for label, argv, cwd in (
                ("direct", self.node_fix.direct_argv("--touch-mib", "1"),
                 self.root),
                ("wrapper", self.node_fix.wrapper_argv("--touch-mib", "1"),
                 self.node_fix.project_dir)):
            client, _ = self.spawn(argv, cwd=cwd)
            try:
                probe = fx.run_probe(client, echo_value="parity-probe")
                self.assertEqual(probe["initialize"]["result"]
                                 ["serverInfo"]["name"], "amber-fixed-demo")
                self.assertEqual([t["name"] for t in probe["tools"]],
                                 ["echo", "add", "fail", "slow"])
                self.assertEqual(probe["echo"]["result"]["content"][0]
                                 ["text"], "parity-probe")
                self.assertEqual(probe["add"]["result"]["content"][0]
                                 ["text"], "5")
                self.assertEqual(probe["fail"]["error"]["code"], -32042)
                # stderr separation: ready line never pollutes stdout.
                self.assertTrue(any(b"ready" in ln
                                    for ln in client.stderr_lines))
                for raw in client.transcript:
                    json.loads(raw.decode("utf-8"))
                    self.assertNotIn(b"ready", raw)
                transcripts[label] = list(client.transcript)
                counts[label] = client.measure().process_count
            finally:
                client.close_stdin()
                try:
                    client.wait(timeout=15)
                except Exception:
                    client.kill()
        # Byte-for-byte stdout parity between wrapper and direct paths.
        self.assertEqual(transcripts["direct"], transcripts["wrapper"])
        self.assertGreater(counts["wrapper"], counts["direct"])

    @unittest.skipUnless(HAVE_UV, "uv unavailable")
    def test_uv_stdio_parity(self):
        transcripts = {}
        for label, argv in (("direct", self.py_fix.direct_argv(
                                 "--touch-mib", "1")),
                            ("wrapper", self.py_fix.wrapper_argv(
                                 "--touch-mib", "1"))):
            if label == "wrapper":
                warm, _ = self.spawn(self.py_fix.wrapper_argv(), cwd=self.root)
                try:
                    warm.initialize()
                finally:
                    warm.close_stdin()
                    try:
                        warm.wait(timeout=15)
                    except Exception:
                        warm.kill()
            client, _ = self.spawn(argv, cwd=self.root)
            try:
                probe = fx.run_probe(client, echo_value="uv-probe")
                self.assertEqual(probe["echo"]["result"]["content"][0]
                                 ["text"], "uv-probe")
                transcripts[label] = list(client.transcript)
            finally:
                client.close_stdin()
                try:
                    client.wait(timeout=15)
                except Exception:
                    client.kill()
        self.assertEqual(transcripts["direct"], transcripts["wrapper"])

    def test_lean_omits_optional_keeps_mandatory(self):
        results = {}
        for label, lean in (("full", False), ("lean", True)):
            argv = self.direct_py_argv("--touch-mib", "1")
            if lean:
                argv.append("--lean")
            client, record = self.spawn(argv, cwd=self.root,
                                        record_name=f"lean-{label}.json")
            try:
                client.initialize()
                names = [t["name"] for t in client.list_tools()]
                echo = client.call("echo", {"value": "matched-task"})
                refused = client.call("add", {"a": 1, "b": 2})
                rec = _wait_record(record)
                results[label] = (names, echo, refused, rec, client)
            finally:
                client.close_stdin()
                self.assertEqual(client.wait(timeout=10), 0)
        self.assertEqual(results["full"][0], fx.ALL_TOOL_NAMES)
        self.assertEqual(results["lean"][0], fx.MANDATORY_TOOL_NAMES)
        for label in ("full", "lean"):
            self.assertEqual(
                results[label][1]["result"]["content"][0]["text"],
                "matched-task")
        self.assertNotIn("error", results["full"][2])
        self.assertEqual(results["lean"][2]["error"]["code"], -32602)
        for label in ("full", "lean"):
            self.assertIsNone(
                fx.process_start_time(results[label][3]["pid"]))

    @unittest.skipUnless(HAVE_NODE, "node/npm unavailable")
    def test_lean_node_parity(self):
        seen = {}
        for label, argv in (
                ("direct", self.node_fix.direct_argv("--touch-mib", "1")),
                ("lean", self.node_fix.lean_direct_argv("--touch-mib", "1"))):
            client, _ = self.spawn(argv, cwd=self.root)
            try:
                client.initialize()
                seen[label] = ([t["name"] for t in client.list_tools()],
                               client.call("echo",
                                           {"value": "node-matched"}))
            finally:
                client.close_stdin()
                self.assertEqual(client.wait(timeout=10), 0)
        self.assertEqual(seen["direct"][0], fx.ALL_TOOL_NAMES)
        self.assertEqual(seen["lean"][0], fx.MANDATORY_TOOL_NAMES)
        for label in ("direct", "lean"):
            self.assertEqual(
                seen[label][1]["result"]["content"][0]["text"],
                "node-matched")

    def test_descendant_identities_reaped(self):
        client, record = self.spawn(
            [sys.executable, str(self.fake_wrapper), "--",
             *self.direct_py_argv("--touch-mib", "1")],
            cwd=self.root, record_name="desc-record.json")
        try:
            client.initialize()
            rec = _wait_record(record)
            m = client.measure()
            self.assertGreater(m.process_count, 1)
            self.assertIn(rec["pid"], m.pids)
            identities = m.identities
            self.assertTrue(any(fx.identity_alive(p, s)
                                for p, s in identities))
        finally:
            client.kill()
        for pid, start in identities:
            self.assertFalse(fx.identity_alive(pid, start))
        self.assertIsNone(fx.process_start_time(rec["pid"]))

    def test_child_env_has_no_proxy_or_live_config(self):
        env = fx.private_env(self.root, {"HTTPS_PROXY": "http://x",
                                         "MARKER_OK": "1"})
        client, record = self.spawn(
            self.direct_py_argv("--touch-mib", "1"), cwd=self.root,
            env=env, record_name="env-record.json")
        try:
            client.initialize()
            rec = _wait_record(record)
            keys = rec["env_keys"]
            self.assertFalse(any("PROXY" in k.upper() for k in keys))
            self.assertIn("MARKER_OK", keys)
            self.assertIn("HOME", keys)
            self.assertIn("XDG_STATE_HOME", keys)
            self.assertIn("XDG_CONFIG_HOME", keys)
        finally:
            client.close_stdin()
            self.assertEqual(client.wait(timeout=10), 0)

    def test_context_is_private(self):
        cwd_a = self.root / "pane-a"
        cwd_b = self.root / "pane-b"
        cwd_a.mkdir(exist_ok=True)
        cwd_b.mkdir(exist_ok=True)
        env_a = fx.private_env(self.root, {"ONLY_A_KEY": "a-value"})
        env_b = fx.private_env(self.root, {"ONLY_B_KEY": "b-value"})
        ca, ra = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                            cwd=cwd_a, env=env_a, record_name="ctx-a.json")
        cb, rb = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                            cwd=cwd_b, env=env_b, record_name="ctx-b.json")
        try:
            ca.initialize()
            cb.initialize()
            rec_a = _wait_record(ra)
            rec_b = _wait_record(rb)
            self.assertEqual(Path(rec_a["cwd"]).resolve(), cwd_a.resolve())
            self.assertEqual(Path(rec_b["cwd"]).resolve(), cwd_b.resolve())
            self.assertIn("ONLY_A_KEY", rec_a["env_keys"])
            self.assertNotIn("ONLY_B_KEY", rec_a["env_keys"])
            self.assertIn("ONLY_B_KEY", rec_b["env_keys"])
            self.assertNotIn("ONLY_A_KEY", rec_b["env_keys"])
            self.assertNotEqual(rec_a["pid"], rec_b["pid"])
        finally:
            for c in (ca, cb):
                c.close_stdin()
                try:
                    c.wait(timeout=10)
                except Exception:
                    c.kill()

    @unittest.skipUnless(HAVE_NODE, "node/npm unavailable")
    def test_dependency_drift_rejects_direct(self):
        pkg = self.root / "node" / "pkg"
        fx.verify_manifest(pkg)
        entry = pkg / "server.js"
        original = entry.read_bytes()
        try:
            entry.write_bytes(original + b"\n// tampered\n")
            with self.assertRaises(fx.DriftError):
                fx.verify_manifest(pkg)
        finally:
            entry.write_bytes(original)
        fx.verify_manifest(pkg)
        # Version upgrade while the old instance remains open.
        v2 = fx.setup_node_fixture(self.root / "node-v2", version="2.0.0")
        old, _ = self.spawn(self.node_fix.direct_argv("--touch-mib", "1"),
                            cwd=self.root)
        new, _ = self.spawn(v2.direct_argv("--touch-mib", "1"), cwd=self.root)
        try:
            old_init = old.initialize()
            new_init = new.initialize()
            self.assertEqual(old_init["result"]["serverInfo"]["version"],
                             "1.0.0")
            self.assertEqual(new_init["result"]["serverInfo"]["version"],
                             "2.0.0")
            # Old instance is unaffected by the new provision.
            self.assertEqual(old.call("echo", {"value": "still-old"})
                             ["result"]["content"][0]["text"], "still-old")
        finally:
            for c in (old, new):
                c.close_stdin()
                try:
                    c.wait(timeout=10)
                except Exception:
                    c.kill()

    def test_no_orphan_on_exit(self):
        # Closed stdin: clean exit, no surviving tree.
        client, _ = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                               cwd=self.root)
        client.initialize()
        client.close_stdin()
        self.assertEqual(client.wait(timeout=10), 0)
        time.sleep(0.2)
        self.assertEqual(client.measure().process_count, 0)
        # Fake wrapper: closing stdin reaps wrapper and server together.
        wrapped, record = self.spawn(
            [sys.executable, str(self.fake_wrapper), "--",
             *self.direct_py_argv("--touch-mib", "1")],
            cwd=self.root, record_name="orphan-record.json")
        wrapped.initialize()
        rec = _wait_record(record)
        wrapped.close_stdin()
        self.assertEqual(wrapped.wait(timeout=10), 0)
        time.sleep(0.2)
        self.assertEqual(wrapped.measure().process_count, 0)
        self.assertIsNone(fx.process_start_time(rec["pid"]))

    # -- supporting protocol coverage ---------------------------------------

    def test_pagination_errors_and_framing(self):
        client, _ = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                               cwd=self.root)
        try:
            client.initialize()
            page1 = client.request("tools/list", {})
            self.assertEqual(len(page1["result"]["tools"]),
                             fx.PAGE_SIZE)
            self.assertIn("nextCursor", page1["result"])
            names = client.list_tools()
            self.assertEqual([t["name"] for t in names],
                             ["echo", "add", "fail", "slow"])
            bad_cursor = client.request(
                "tools/list", {"cursor": "not-a-number"})
            self.assertEqual(bad_cursor["error"]["code"], -32602)
            unknown = client.request("no/such/method", {})
            self.assertEqual(unknown["error"]["code"], -32601)
            client.send_raw(b"this is not json\n")
            parse_err = client.recv(timeout=10)
            self.assertEqual(parse_err["error"]["code"], -32700)
            self.assertIsNone(parse_err["id"])
            # Framing survives a malformed line.
            self.assertEqual(client.request("ping", {})["result"], {})
        finally:
            client.close_stdin()
            try:
                client.wait(timeout=10)
            except Exception:
                client.kill()

    def test_cancellation_and_signal(self):
        client, _ = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                               cwd=self.root)
        try:
            client.initialize()
            rid = client._next_id
            client._next_id += 1
            client.send({"jsonrpc": "2.0", "id": rid,
                         "method": "tools/call",
                         "params": {"name": "slow",
                                    "arguments": {"milliseconds": 5000}}})
            client.notify("notifications/cancelled",
                          {"requestId": rid})
            reply = client.recv(timeout=10)
            self.assertEqual(reply["id"], rid)
            self.assertEqual(reply["error"]["code"], -32001)
            self.assertEqual(client.call("echo", {"value": "after"})
                             ["result"]["content"][0]["text"], "after")
        finally:
            client.close_stdin()
            try:
                client.wait(timeout=10)
            except Exception:
                client.kill()
        # SIGTERM to the owned root reaps the whole tree.
        victim, _ = self.spawn(self.direct_py_argv("--touch-mib", "1"),
                               cwd=self.root)
        victim.initialize()
        victim.signal_root(signal.SIGTERM)
        victim.wait(timeout=10)
        time.sleep(0.2)
        self.assertEqual(victim.measure().process_count, 0)


if __name__ == "__main__":
    unittest.main()
