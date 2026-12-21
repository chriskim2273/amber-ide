#!/usr/bin/env python3
"""M0 accounting, isolation, and redaction tests for bench-memory."""
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

import amber_memory_fixture as fx

_spec = importlib.util.spec_from_file_location(
    "bench_memory", Path(__file__).with_name("bench-memory.py"))
bench = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(bench)

TOKEN = "AMBER_FAKE_TOKEN_9f3c1a7e_SECRET"


class TotalsTest(unittest.TestCase):
    def test_totals_exclude_descendants_twice(self):
        # Service counted once (100); disjoint child groups 40 + 55.
        totals = fx.compute_totals(100, [40, 55])
        self.assertEqual(totals["service_kib"], 100)
        self.assertEqual(totals["attributed_kib"], 95)
        self.assertEqual(totals["unattributed_kib"], 5)
        self.assertFalse(totals["partial"])

    def test_tree_total_is_one_group_not_double_counted(self):
        # A whole-tree measurement already includes descendants once.
        scan = lambda: {10: (1, 100), 11: (10, 101), 12: (10, 102)}
        pss = {10: 100, 11: 40, 12: 55}
        m = fx.measure_tree(10, 100, _scan=scan,
                            _read_pss=lambda pid: pss.get(pid))
        self.assertEqual(m.process_count, 3)
        self.assertEqual(m.pss_anon_kib, 195)
        totals = fx.compute_totals(195, [m.pss_anon_kib])
        self.assertEqual(totals["unattributed_kib"], 0)

    def test_missing_is_unknown(self):
        scan = lambda: {10: (1, 100), 11: (10, 101)}
        m = fx.measure_tree(10, 100, _scan=scan,
                            _read_pss=lambda pid: 40 if pid == 10 else None)
        self.assertIsNone(m.pss_anon_kib)
        self.assertEqual(m.missed, 1)
        self.assertTrue(m.partial)
        # Vanished root: missed increments, nothing is zero-filled.
        gone = fx.measure_tree(999999, None, _scan=lambda: {},
                               _read_pss=lambda pid: 1)
        self.assertIsNone(gone.pss_anon_kib)
        self.assertEqual(gone.missed, 1)
        self.assertEqual(gone.process_count, 0)
        totals = fx.compute_totals(None, [40, None])
        self.assertIsNone(totals["unattributed_kib"])
        self.assertTrue(totals["partial"])

    def test_stale_identity_is_unowned(self):
        scan = lambda: {10: (1, 999)}
        m = fx.measure_tree(10, 100, _scan=scan, _read_pss=lambda pid: 5)
        self.assertFalse(m.owned)
        self.assertEqual(m.process_count, 0)
        self.assertIsNone(m.pss_anon_kib)

    def test_smaps_parse_reordered(self):
        text = ("Rss:               900 kB\n"
                "Pss_Anon:          123 kB\n"
                "Pss:               200 kB\n")
        self.assertEqual(fx.parse_smaps_rollup_pss_anon(text), 123)
        self.assertIsNone(fx.parse_smaps_rollup_pss_anon("Rss: 1 kB\n"))


class IsolationTest(unittest.TestCase):
    def test_refuses_default_state_and_live_socket(self):
        with self.assertRaises(fx.IsolationError):
            fx.check_isolation(output=fx.default_state_root() / "x.json")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with self.assertRaises(fx.IsolationError):
                fx.check_isolation(private_root=root,
                                   socket_path="/run/user/1000/amber.sock")
            fx.check_isolation(private_root=root,
                               socket_path=root / "amber.sock")
            with self.assertRaises(fx.IsolationError):
                fx.check_isolation(private_root=Path.home())

    def test_fingerprint_stable_across_modes(self):
        spec = bench.FIXTURE_SPECS["six"]
        self.assertEqual(bench.workload_fingerprint(spec, 42, 4, "standard"),
                         bench.workload_fingerprint(spec, 42, 4, "direct"))

    def test_atomic_write_refuses_symlink(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            target = root / "real.json"
            target.write_text("old", encoding="utf-8")
            link = root / "link.json"
            link.symlink_to(target)
            with self.assertRaises(fx.IsolationError):
                fx.atomic_write_text(link, "new")
            with self.assertRaises(fx.IsolationError):
                bench._write_report(link, {"schema_version": 1})
            self.assertEqual(target.read_text(encoding="utf-8"), "old")
            self.assertEqual(list(root.glob("*.tmp")), [])
            fx.atomic_write_text(target, "new")
            self.assertEqual(target.read_text(encoding="utf-8"), "new")
            self.assertEqual(list(root.glob("*.tmp")), [])

    def test_private_env_strips_proxies_and_pins_config(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with mock.patch.dict(os.environ,
                                 {"HTTPS_PROXY": "http://parent",
                                  "ALL_PROXY": "http://parent"}):
                env = fx.private_env(root, {"HTTP_PROXY": "http://x",
                                            "KEEP_ME": "1",
                                            "XDG_STATE_HOME": "/etc"})
            self.assertNotIn("HTTPS_PROXY", env)
            self.assertNotIn("HTTP_PROXY", env)
            self.assertNotIn("ALL_PROXY", env)
            self.assertEqual(env["KEEP_ME"], "1")
            self.assertEqual(env["HOME"], str(root))
            self.assertEqual(env["XDG_STATE_HOME"], str(root / "state"))
            self.assertEqual(env["XDG_CONFIG_HOME"],
                             str(root / "config"))

    def test_identity_alive_distinguishes_reuse(self):
        proc = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True)
        try:
            start = fx.process_start_time(proc.pid)
            self.assertIsNotNone(start)
            self.assertTrue(fx.identity_alive(proc.pid, start))
            self.assertFalse(fx.identity_alive(proc.pid, start + 1))
            self.assertFalse(fx.identity_alive(proc.pid, None))
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        self.assertFalse(fx.identity_alive(proc.pid, start))

    def test_partial_stage_summary_stays_null(self):
        samples = [{"stages": {s: {"pss_anon_kib": None, "process_count": 3,
                                    "missed": 1} for s in bench.STAGES},
                    "clean_exits": 0, "survivors": 0, "tool_roots": 1}]
        summary = {row["stage"]: row for row in bench._stage_summary(samples)}
        for row in summary.values():
            self.assertIsNone(row["median_pss_anon_kib"])
            self.assertTrue(row["partial"])


class LeanLazyTest(unittest.TestCase):
    def _py_client(self, root, lean):
        argv = [sys.executable, str(Path(fx.__file__).resolve())]
        if lean:
            argv.append("--lean")
        argv += ["--touch-mib", "1", "--seed", "42"]
        return fx.StdioClient(argv, cwd=root,
                              env=fx.private_env(root)).spawn()

    def test_lean_omits_optional_keeps_mandatory_matched_task(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            full = self._py_client(root, lean=False)
            lean = self._py_client(root, lean=True)
            try:
                full.initialize()
                lean.initialize()
                self.assertEqual([t["name"] for t in full.list_tools()],
                                 fx.ALL_TOOL_NAMES)
                lean_names = [t["name"] for t in lean.list_tools()]
                self.assertEqual(lean_names, fx.MANDATORY_TOOL_NAMES)
                self.assertEqual(fx.tools_by_class(lean_names),
                                 {"mandatory": 1})
                self.assertEqual(fx.omitted_by_class(lean_names),
                                 {"optional": 3})
                # Same usable task on both profiles.
                for client in (full, lean):
                    reply = client.call("echo", {"value": "matched"})
                    self.assertEqual(
                        reply["result"]["content"][0]["text"], "matched")
                # Omitted tools are refused, not merely unlisted.
                self.assertEqual(
                    lean.call("add", {"a": 1, "b": 2})["error"]["code"],
                    -32602)
                identities = lean.measure().identities
                self.assertTrue(identities)
            finally:
                for client in (full, lean):
                    client.close_stdin()
                    try:
                        self.assertEqual(client.wait(timeout=10), 0)
                    except Exception:
                        client.kill()
                        raise
            for pid, start in identities:
                self.assertFalse(fx.identity_alive(pid, start))

    def test_lazy_mode_explicitly_unsupported(self):
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "lazy.json"
            err = io.StringIO()
            with redirect_stderr(err):
                rc = bench.main(["--fixture", "six", "--mode", "lazy",
                                 "--samples", "1", "--seed", "42",
                                 "--output", str(out)])
            self.assertNotEqual(rc, 0)
            self.assertIn("unsupported", err.getvalue())
            report = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(report["mode_status"], "unsupported")
            self.assertEqual(report["samples_completed"], 0)
            self.assertEqual(report["stages"], [])
            self.assertFalse(report["matched_task_usable"])
            self.assertEqual(report["tool_roots_per_sample"], 0)

    def test_compare_requires_same_workload_and_usable_task(self):
        def sample(pss, usable=True):
            return {"stages": {s: {"pss_anon_kib": pss,
                                    "process_count": 1, "missed": 0}
                               for s in bench.STAGES},
                    "clean_exits": 1, "survivors": 0, "tool_roots": 1,
                    "matched_task_usable": usable}
        base = bench.build_report("six", "direct", 1, 42, 1.0, 4.0,
                                  [sample(100)], bench.host_sample())
        cand = bench.build_report("six", "lean", 1, 42, 1.0, 4.0,
                                  [sample(60)], bench.host_sample())
        # Same synthetic workload fingerprint across profiles.
        self.assertEqual(base["workload"]["fingerprint"],
                         cand["workload"]["fingerprint"])
        comp = bench.compare_reports(base, cand)
        self.assertTrue(comp["valid"])
        self.assertEqual(comp["stages"]["ready"]["delta_kib"], -40)
        cand["matched_task_usable"] = False
        self.assertFalse(bench.compare_reports(base, cand)["valid"])
        cand["matched_task_usable"] = True
        cand["workload"] = dict(cand["workload"], fingerprint="other")
        self.assertFalse(bench.compare_reports(base, cand)["valid"])

    def test_failed_fixture_surfaces_error(self):
        class BadFix:
            def direct_argv(self, *a):
                return [sys.executable, "-c", "import sys; sys.exit(3)"]

            def lean_direct_argv(self, *a):
                return self.direct_argv(*a)

            def wrapper_argv(self, *a):
                return self.direct_argv(*a)
        spec = {"panes": 1, "node_tools_per_pane": 1, "python_tools": 0,
                "parked_supervisors": 0, "control": 0, "cycles": 1}
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(Exception):
                bench.run_one_sample(Path(td), BadFix(), None, spec,
                                     "direct", 42, 1.0, 0)

    @unittest.skipUnless(shutil.which("node") and shutil.which("npm"),
                         "node/npm unavailable")
    def test_lean_mode_measured_with_paired_baseline(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            direct_out = root / "direct.json"
            lean_out = root / "lean.json"
            common = ["--fixture", "six", "--samples", "1", "--seed", "42",
                      "--touch-mib", "1", "--idle-seconds", "0.05"]
            rc = bench.main(common + ["--mode", "direct",
                                      "--output", str(direct_out)])
            self.assertEqual(rc, 0)
            rc = bench.main(common + ["--mode", "lean",
                                      "--baseline", str(direct_out),
                                      "--output", str(lean_out)])
            self.assertEqual(rc, 0)
            blob = lean_out.read_text(encoding="utf-8")
            report = json.loads(blob)
            self.assertEqual(report["mode_status"], "measured")
            self.assertTrue(report["matched_task_usable"])
            self.assertEqual(report["live_targets_after"], 0)
            self.assertEqual(report["clean_exits"],
                             report["tool_roots_per_sample"])
            self.assertGreater(report["tool_roots_per_sample"], 0)
            self.assertEqual(report["tools_by_class"],
                             {"present": {"mandatory": 1},
                              "omitted": {"optional": 3}})
            self.assertTrue(report["comparison"]["valid"])
            self.assertNotIn('"echo"', blob)
            self.assertNotIn(str(root), blob)


class NoIdentifiersTest(unittest.TestCase):
    def test_no_identifiers(self):
        scripts = Path(__file__).resolve().parent
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            record = root / "record.json"
            argv = [sys.executable, str(scripts / "amber_memory_fixture.py"),
                    "--touch-mib", "1", "--seed", "42",
                    "--record", str(record), "--token", TOKEN]
            env = fx.private_env(root, {"AMBER_TEST_SECRET": TOKEN})
            client = fx.StdioClient(argv, cwd=root, env=env).spawn()
            try:
                client.initialize()
                client.call("echo", {"value": "hello"})
                m = client.measure()
                self.assertTrue(m.owned)
            finally:
                client.close_stdin()
                try:
                    client.wait(timeout=10)
                except Exception:
                    client.kill()
            # The token really was present in the fixture's context.
            self.assertIn(TOKEN, record.read_text(encoding="utf-8"))
            # ...but never reaches bench reports or stderr.
            samples = [{"stages": {s: {"pss_anon_kib": 10,
                                        "process_count": 1, "missed": 0}
                                   for s in bench.STAGES},
                        "clean_exits": 1, "survivors": 0, "tool_roots": 1}]
            report = bench.build_report("six", "direct", 1, 42, 1.0, 4.0,
                                        samples, bench.host_sample())
            blob = json.dumps(report)
            self.assertNotIn(TOKEN, blob)
            self.assertNotIn(str(root), blob)
            out = root / "report.json"
            err = io.StringIO()
            with redirect_stderr(err):
                rc = bench.main(["--fixture", "six", "--mode", "lazy",
                                 "--samples", "1", "--seed", "42",
                                 "--output", str(out)])
            self.assertNotEqual(rc, 0)
            self.assertNotIn(TOKEN, err.getvalue())
            self.assertNotIn(TOKEN, out.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
