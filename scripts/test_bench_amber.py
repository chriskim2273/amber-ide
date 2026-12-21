#!/usr/bin/env python3
"""Safety and unit tests for scripts/bench-amber.py.

Run: python3 -m unittest discover -s scripts -p 'test_bench_amber.py'

The three contract tests from the B0 plan are test_refuses_login_socket,
test_refuses_real_home and test_cleanup_only_owned_children. The rest
pin env scrubbing, statistics and report redaction. Nothing here
contacts a real daemon or reads live configuration.
"""
from __future__ import annotations

import importlib.util
import json
import os
import random
import statistics
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location(
    "bench_amber", HERE / "bench-amber.py")
bench = importlib.util.module_from_spec(spec)
sys.modules["bench_amber"] = bench
spec.loader.exec_module(bench)


class IsolationRefusalTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="bench-test-")
        self.root = Path(self.tmp.name).resolve()
        self.home = Path.home().resolve()
        self.sock = self.root / "r" / "s.sock"
        self.env = bench.scrub_env(
            self.root, self.sock,
            self.root / "fakebin" / "fake-shell", self.root / "fakebin")

    def tearDown(self):
        self.tmp.cleanup()

    def test_refuses_login_socket(self):
        # XDG_RUNTIME_DIR style login socket must be refused.
        login = self.home / "xdg-runtime" / "amber-ide" / "amberd.sock"
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(
                self.env, self.root, login,
                home=self.home, xdg_runtime=str(self.home / "xdg-runtime"))
        # Socket derived from the real HOME state dir must be refused.
        login2 = bench.default_login_socket(home=self.home)
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(self.env, self.root, login2, home=self.home)
        # A socket anywhere under the real state dir is refused too.
        buried = self.home / ".local" / "state" / "amber-ide" / "x" / "s.sock"
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(self.env, self.root, buried, home=self.home)
        # The genuine private socket passes.
        bench.validate_isolation(self.env, self.root, self.sock, home=self.home)

    def test_refuses_real_home(self):
        bad = dict(self.env, HOME=str(self.home))
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(bad, self.root, self.sock, home=self.home)
        bad2 = dict(self.env,
                    XDG_STATE_HOME=str(self.home / ".local" / "state"))
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(bad2, self.root, self.sock, home=self.home)
        bad3 = dict(self.env, SHELL="/bin/bash")
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(bad3, self.root, self.sock, home=self.home)
        bad4 = dict(self.env, XDG_RUNTIME_DIR="/tmp")
        with self.assertRaises(bench.SafetyError):
            bench.validate_isolation(bad4, self.root, self.sock, home=self.home)

    def test_private_socket_proof(self):
        import socket as socket_mod
        sock_dir = self.root / "r"
        sock_dir.mkdir(parents=True, exist_ok=True)
        path = sock_dir / "s.sock"
        try:
            srv = socket_mod.socket(socket_mod.AF_UNIX, socket_mod.SOCK_STREAM)
            srv.bind(str(path))
        except PermissionError:
            self.skipTest("sandbox forbids unix socket creation here")
        try:
            info = bench.assert_private_socket(path, self.root)
            self.assertEqual(info["uid"], os.getuid())
            # Outside the bench root: refused even though it is a socket.
            outside = Path(self.tmp.name).parent / "outside-bench.sock"
            try:
                srv2 = socket_mod.socket(socket_mod.AF_UNIX,
                                         socket_mod.SOCK_STREAM)
                srv2.bind(str(outside))
            except PermissionError:
                self.skipTest("sandbox forbids unix socket creation here")
            try:
                with self.assertRaises(bench.SafetyError):
                    bench.assert_private_socket(outside, self.root)
            finally:
                srv2.close()
                outside.unlink(missing_ok=True)
        finally:
            srv.close()


class CleanupTests(unittest.TestCase):
    def test_cleanup_only_owned_children(self):
        # Spawn a real (synthetic, harmless) owned child in its own group.
        proc = subprocess.Popen(
            ["sleep", "30"], start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL)
        try:
            owned = bench.OwnedProcess.record(proc.pid)
            self.assertTrue(owned.still_ours())
            # A forged record for OUR pid with wrong identity must be
            # skipped, never signalled.
            forged = bench.OwnedProcess(
                pid=os.getpid(), pgid=os.getpgrp(),
                start_ticks=1, cmdline0="/nonexistent/fake")
            self.assertFalse(forged.still_ours())
            result = bench.cleanup_owned([owned, forged], grace_s=5.0)
            self.assertIn(owned.pgid, result["signalled_pgids"])
            self.assertNotIn(os.getpgrp(), result["signalled_pgids"])
            skipped_pids = {s["pid"] for s in result["skipped"]}
            self.assertIn(os.getpid(), skipped_pids)
            # The owned child actually died; we survived.
            deadline = time.time() + 5
            while proc.poll() is None and time.time() < deadline:
                time.sleep(0.05)
            self.assertIsNotNone(proc.poll())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)

    @staticmethod
    def _spawn_sleep():
        return subprocess.Popen(
            ["sleep", "30"], start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL)

    @staticmethod
    def _daemon_for_proc(root, proc, expected_cmdline0):
        layout = {"amber_bin": root / "amber", "socket": root / "s.sock",
                  "env": {}, "state_root": root / "state", "root": root,
                  "dirs": {"fixture": root}}
        daemon = bench.BenchDaemon(layout)
        daemon.proc = proc
        daemon.owned = bench.OwnedProcess.record(
            proc.pid, proc=proc, expected_cmdline0=expected_cmdline0)
        return daemon

    def test_cleanup_blank_snapshot_refresh_recovers_identity(self):
        # Regression: a blank cmdline snapshot at spawn was recorded as
        # argv0 "" and then never matched the stable argv0, so stop()
        # refused to signal our own daemon and orphaned it.
        proc = self._spawn_sleep()
        owned = None
        try:
            real_cmd0 = bench._proc_cmdline0(proc.pid)
            orig = bench._proc_cmdline0
            bench._proc_cmdline0 = lambda pid: ""
            try:
                owned = bench.OwnedProcess.record(
                    proc.pid, proc=proc, expected_cmdline0=real_cmd0)
            finally:
                bench._proc_cmdline0 = orig
            self.assertIsNone(owned.cmdline0)  # blank is unknown, not identity
            if real_cmd0 is not None:
                self.assertTrue(owned.refresh())
                self.assertEqual(owned.cmdline0, real_cmd0)
            self.assertTrue(owned.still_ours())
            result = bench.cleanup_owned([owned], grace_s=5.0)
            self.assertIn(owned.pgid, result["signalled_pgids"])
            self.assertTrue(result["exit_confirmed"], result)
            self.assertEqual(result["failures"], [])
            self.assertIsNotNone(proc.poll())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            if owned is not None:
                owned.close()

    def test_cleanup_without_procfs_authenticates_live_popen_only(self):
        # macOS has no procfs: ticks/cmdline/pidfd unavailable. A live
        # bound Popen still proves identity; a bare record fails closed
        # and is never signalled.
        proc = self._spawn_sleep()
        owned = None
        try:
            real_cmd0 = bench._proc_cmdline0(proc.pid)
            saved = (bench._proc_start_ticks, bench._proc_cmdline0,
                     bench._open_pidfd)
            bench._proc_start_ticks = lambda pid: None
            bench._proc_cmdline0 = lambda pid: None
            bench._open_pidfd = lambda pid: None
            try:
                owned = bench.OwnedProcess.record(
                    proc.pid, proc=proc, expected_cmdline0=real_cmd0)
                self.assertIsNone(owned.start_ticks)
                self.assertIsNone(owned.cmdline0)
                self.assertIsNone(owned.pidfd)
                self.assertTrue(owned.still_ours())
                bare = bench.OwnedProcess(
                    os.getpid(), os.getpgrp(), None, None)
                self.assertFalse(bare.still_ours())
                bare_result = bench.cleanup_owned([bare], grace_s=0.2)
                self.assertEqual(bare_result["signalled_pgids"], [])
                self.assertFalse(bare_result["exit_confirmed"])
                result = bench.cleanup_owned([owned], grace_s=5.0)
            finally:
                (bench._proc_start_ticks, bench._proc_cmdline0,
                 bench._open_pidfd) = saved
            self.assertIn(owned.pgid, result["signalled_pgids"])
            self.assertTrue(result["exit_confirmed"], result)
            self.assertIsNotNone(proc.poll())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            if owned is not None:
                owned.close()

    def test_cleanup_never_signals_mismatched_or_reaped_identity(self):
        proc = self._spawn_sleep()
        owned = None
        try:
            if bench._proc_cmdline0(proc.pid) is None:
                self.skipTest("no procfs argv0 to contradict identity")
            owned = bench.OwnedProcess.record(
                proc.pid, proc=proc,
                expected_cmdline0="/nonexistent/fake-amber")
            self.assertFalse(owned.still_ours())
            result = bench.cleanup_owned([owned], grace_s=0.2)
            self.assertEqual(result["signalled_pgids"], [])
            self.assertFalse(result["exit_confirmed"])
            self.assertIsNone(proc.poll())  # untouched, still alive
            proc.kill()
            proc.wait(timeout=5)
            # Reaped child: a stale record must never signal again.
            self.assertFalse(owned.still_ours())
            result = bench.cleanup_owned([owned], grace_s=0.2)
            self.assertEqual(result["signalled_pgids"], [])
            self.assertTrue(result["exit_confirmed"], result)
            self.assertIn("already_exited",
                          {s["reason"] for s in result["skipped"]})
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            if owned is not None:
                owned.close()

    def test_cleanup_reports_group_remnant_after_leader_exit(self):
        # Leader dies on SIGTERM but a grandchild in its session group
        # ignores SIGTERM: exit must stay unconfirmed (root kept) until
        # the group really is gone; no unverified group SIGKILL follows.
        import signal as signal_mod
        script = ("import signal, subprocess, time\n"
                  "def ign():\n"
                  "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                  "child = subprocess.Popen(['sleep', '30'], preexec_fn=ign)\n"
                  "print(child.pid, flush=True)\n"
                  "time.sleep(30)\n")
        proc = subprocess.Popen(
            [sys.executable, "-c", script], stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
            start_new_session=True)
        grandchild = None
        owned = None
        try:
            line = proc.stdout.readline()
            self.assertTrue(line.strip().isdigit(), repr(line))
            grandchild = int(line)
            owned = bench.OwnedProcess.record(
                proc.pid, proc=proc, expected_cmdline0=sys.executable)
            result = bench.cleanup_owned([owned], grace_s=0.75)
            self.assertIn(owned.pgid, result["signalled_pgids"])
            self.assertFalse(result["exit_confirmed"], result)
            self.assertIsNotNone(proc.poll())  # leader reaped
            os.kill(grandchild, 0)  # remnant still alive: unconfirmed
            os.kill(grandchild, signal_mod.SIGKILL)
            result = bench.cleanup_owned([owned], grace_s=2.0)
            self.assertTrue(result["exit_confirmed"], result)
        finally:
            if grandchild is not None:
                try:
                    os.kill(grandchild, signal_mod.SIGKILL)
                except OSError:
                    pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            try:
                proc.stdout.close()
            except Exception:
                pass
            if owned is not None:
                owned.close()

    def test_daemon_stop_signals_authenticated_popen_child(self):
        with tempfile.TemporaryDirectory(prefix="bench-stop-") as td:
            root = Path(td)
            proc = self._spawn_sleep()
            daemon = self._daemon_for_proc(
                root, proc, bench._proc_cmdline0(proc.pid))
            try:
                rc = daemon.stop(clean=True, timeout=5)
                self.assertIsNotNone(rc)
                self.assertEqual(rc, proc.returncode)
                self.assertIsNone(daemon.proc)
                summary = daemon.cleanup()
                self.assertTrue(summary["exit_confirmed"], summary)
                self.assertIsNone(summary["failure"])
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                if daemon.owned is not None:
                    daemon.owned.close()

    def test_daemon_stop_unconfirmed_keeps_handle_then_cleanup_confirms(self):
        if bench._proc_cmdline0(os.getpid()) is None:
            self.skipTest("no procfs argv0 to contradict identity")
        with tempfile.TemporaryDirectory(prefix="bench-stop-") as td:
            root = Path(td)
            proc = self._spawn_sleep()
            daemon = self._daemon_for_proc(
                root, proc, "/nonexistent/fake-amber")
            try:
                # Unverified identity: no signal, handle kept.
                self.assertIsNone(daemon.stop(clean=True, timeout=0.5))
                self.assertIs(daemon.proc, proc)
                self.assertIsNone(proc.poll())
                summary = daemon.cleanup()
                self.assertFalse(summary["exit_confirmed"], summary)
                self.assertEqual(summary["failure"],
                                 "daemon exit unconfirmed")
                self.assertIsNone(proc.poll())
                # Once the child really exits, cleanup confirms it.
                proc.kill()
                proc.wait(timeout=5)
                summary = daemon.cleanup()
                self.assertTrue(summary["exit_confirmed"], summary)
                self.assertIsNone(summary["failure"])
                self.assertEqual(summary["daemon_exit"], proc.returncode)
                self.assertIsNone(daemon.proc)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                if daemon.owned is not None:
                    daemon.owned.close()

    def test_cleanup_removal_gate_and_report_failure(self):
        self.assertFalse(bench._cleanup_allows_removal(
            {"exit_confirmed": False}))
        self.assertFalse(bench._cleanup_allows_removal({}))
        self.assertTrue(bench._cleanup_allows_removal(
            {"exit_confirmed": True}))
        self.assertTrue(bench.report_failed(
            {"cases": {}, "cleanup": {"exit_confirmed": False}}))
        self.assertTrue(bench.report_failed(
            {"cases": {}, "cleanup": {"failure": "boom"}}))
        self.assertFalse(bench.report_failed(
            {"cases": {}, "cleanup": {"exit_confirmed": True}}))


class EnvAndStatsTests(unittest.TestCase):
    def test_env_scrub_drops_credentials(self):
        root = Path(tempfile.mkdtemp(prefix="bench-env-")).resolve()
        try:
            os.environ["BENCH_FAKE_TOKEN"] = "should-not-leak"
            os.environ["AWS_SECRET_ACCESS_KEY"] = "should-not-leak"
            env = bench.scrub_env(
                root, root / "r" / "s.sock",
                root / "fakebin" / "fake-shell", root / "fakebin")
            dumped = json.dumps(env)
            self.assertNotIn("should-not-leak", dumped)
            self.assertNotIn("BENCH_FAKE_TOKEN", env)
            self.assertNotIn("AWS_SECRET_ACCESS_KEY", env)
            self.assertNotIn("DBUS_SESSION_BUS_ADDRESS", env)
            self.assertNotIn("SSH_AUTH_SOCK", env)
            self.assertEqual(env["AMBER_SOCK"], str(root / "r" / "s.sock"))
            self.assertEqual(env["HOME"], str(root / "home"))
            self.assertTrue(env["SHELL"].endswith("fake-shell"))
            self.assertTrue(env["PATH"].startswith(str(root / "fakebin")))
        finally:
            os.environ.pop("BENCH_FAKE_TOKEN", None)
            os.environ.pop("AWS_SECRET_ACCESS_KEY", None)
            import shutil
            shutil.rmtree(root, ignore_errors=True)

    def test_stats_percentiles(self):
        s = bench.summarize([10.0 * i for i in range(1, 101)])
        self.assertEqual(s["n"], 100)
        self.assertEqual(s["min_ms"], 10.0)
        self.assertEqual(s["max_ms"], 1000.0)
        self.assertAlmostEqual(s["p50_ms"], 500.0, delta=15.0)
        self.assertAlmostEqual(s["p95_ms"], 950.0, delta=15.0)
        empty = bench.summarize([])
        self.assertEqual(empty["n"], 0)
        self.assertIsNone(empty["p50_ms"])
        single = bench.summarize([3.5])
        self.assertEqual(single["p95_ms"], 3.5)
        # Median cross-check against the stdlib oracle.
        vals = [3.0, 9.0, 1.0, 7.0, 5.0]
        self.assertEqual(bench.summarize(vals)["p50_ms"], statistics.median(vals))

    def test_layout_is_private_and_complete(self):
        root = Path(tempfile.mkdtemp(prefix="bench-layout-")).resolve()
        try:
            amber = Path(__file__).resolve().parent.parent / \
                "target" / "debug" / "amber"
            if not amber.is_file():
                self.skipTest("debug binary not built")
            layout = bench.make_layout(root, amber)
            bench.validate_isolation(layout["env"], root, layout["socket"])
            self.assertTrue(layout["fake_shell"].is_file())
            self.assertTrue(
                os.access(layout["fake_shell"], os.X_OK))
            for name in ("claude", "codex", "pi"):
                self.assertTrue((layout["dirs"]["fakebin"] / name).is_file())
            self.assertFalse(layout["socket"].exists())
        finally:
            import shutil
            shutil.rmtree(root, ignore_errors=True)

    def test_named_binary_is_authoritative(self):
        # A bad explicit --amber must refuse, never fall back to debug.
        with self.assertRaises(bench.BenchError):
            bench.resolve_binary("/nonexistent/amber-bench-test")
        # A relative named path is refused too (no PATH lookup games).
        with self.assertRaises(bench.BenchError):
            bench.resolve_binary("relative/amber")

    def test_report_shape_has_no_env_or_paths_leak(self):
        # The serialized report must never embed inherited env values.
        secret = "AKIA-FAKE-SECRET-DO-NOT-EMIT"
        os.environ["BENCH_REPORT_SECRET"] = secret
        try:
            summary = bench.summarize([1.0, 2.0])
            blob = json.dumps({"cases": {"echo": {"summary": summary}}})
            self.assertNotIn(secret, blob)
        finally:
            os.environ.pop("BENCH_REPORT_SECRET", None)


class WorkdirSafetyTests(unittest.TestCase):
    """--workdir is a parent only: fresh owned child, sentinel-proof."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="bench-workdir-")
        self.parent = Path(self.tmp.name).resolve()
        self.home = Path.home().resolve()

    def tearDown(self):
        self.tmp.cleanup()

    def test_workdir_parent_sentinel_preserved(self):
        import stat as stat_mod
        sentinel = self.parent / "sentinel.txt"
        sentinel.write_text("keep-me", encoding="utf-8")
        tree = self.parent / "existing-tree"
        (tree / "sub").mkdir(parents=True)
        (tree / "sub" / "data.txt").write_text("keep-tree", encoding="utf-8")

        child, ident = bench.allocate_bench_root(
            str(self.parent), home=self.home)
        self.assertEqual(child.parent, self.parent)
        self.assertNotEqual(child, self.parent)
        self.assertEqual(
            stat_mod.S_IMODE(child.stat().st_mode), 0o700)
        (child / "marker").write_text("x", encoding="utf-8")

        self.assertTrue(bench.remove_owned_root(child, ident))
        self.assertFalse(child.exists())
        self.assertEqual(sentinel.read_text(encoding="utf-8"), "keep-me")
        self.assertEqual(
            (tree / "sub" / "data.txt").read_text(encoding="utf-8"),
            "keep-tree")

    def test_workdir_children_do_not_collide(self):
        a, ia = bench.allocate_bench_root(str(self.parent), home=self.home)
        b, ib = bench.allocate_bench_root(str(self.parent), home=self.home)
        try:
            self.assertNotEqual(a, b)
            self.assertTrue(a.is_dir())
            self.assertTrue(b.is_dir())
        finally:
            bench.remove_owned_root(a, ia)
            bench.remove_owned_root(b, ib)
        self.assertFalse(a.exists())
        self.assertFalse(b.exists())

    def test_workdir_refuses_bad_parents(self):
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root("relative/path", home=self.home)
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root(
                str(self.parent / "missing"), home=self.home)
        a_file = self.parent / "a-file"
        a_file.write_text("x", encoding="utf-8")
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root(str(a_file), home=self.home)
        real_dir = self.parent / "real"
        real_dir.mkdir()
        link = self.parent / "link"
        link.symlink_to(real_dir)
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root(str(link), home=self.home)
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root(str(self.home), home=self.home)
        with self.assertRaises(bench.SafetyError):
            bench.allocate_bench_root(
                str(self.home / ".local" / "state" / "amber-ide"),
                home=self.home)

    def test_remove_owned_root_refuses_replaced_tree(self):
        import shutil
        child, ident = bench.allocate_bench_root(
            str(self.parent), home=self.home)
        victim = self.parent / "victim"
        victim.mkdir()
        (victim / "sentinel").write_text("safe", encoding="utf-8")
        shutil.rmtree(child)
        child.symlink_to(victim)
        try:
            with self.assertRaises(bench.SafetyError):
                bench.remove_owned_root(child, ident)
            self.assertEqual(
                (victim / "sentinel").read_text(encoding="utf-8"), "safe")
        finally:
            child.unlink()

    def test_inherited_home_and_amber_socket_ignored(self):
        login = bench.default_login_socket(home=self.home)
        old = {k: os.environ.get(k) for k in ("AMBER_SOCK", "AMBER_SOCKET")}
        os.environ["AMBER_SOCK"] = str(login)
        os.environ["AMBER_SOCKET"] = str(login)
        try:
            root, ident = bench.allocate_bench_root(None, home=self.home)
            try:
                env = bench.scrub_env(
                    root, root / "r" / "s.sock",
                    root / "fakebin" / "fake-shell", root / "fakebin")
                self.assertNotEqual(env["AMBER_SOCK"], str(login))
                self.assertEqual(env["AMBER_SOCKET"], str(root / "r" / "s.sock"))
                self.assertEqual(env["HOME"], str(root / "home"))
                self.assertNotEqual(env["HOME"], str(self.home))
                self.assertNotIn(str(login), json.dumps(env))
            finally:
                bench.remove_owned_root(root, ident)
        finally:
            for k, v in old.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v


class ExclusiveOutputTests(unittest.TestCase):
    def test_write_report_exclusive_temp(self):
        import stat as stat_mod
        tmp = tempfile.TemporaryDirectory(prefix="bench-out-")
        self.addCleanup(tmp.cleanup)
        out = Path(tmp.name) / "report.json"
        bench.write_report_atomic(out, {"a": 1})
        self.assertEqual(json.loads(out.read_text(encoding="utf-8")),
                         {"a": 1})
        self.assertEqual(stat_mod.S_IMODE(out.stat().st_mode) & 0o777, 0o600)
        # Pre-planted temp (regular file, then symlink) is refused, and
        # neither the planted file nor the good report is touched.
        tmp_path = out.with_name("report.json.tmp")
        tmp_path.write_text("sentinel", encoding="utf-8")
        with self.assertRaises(FileExistsError):
            bench.write_report_atomic(out, {"a": 2})
        self.assertEqual(tmp_path.read_text(encoding="utf-8"), "sentinel")
        tmp_path.unlink()
        victim = Path(tmp.name) / "victim.txt"
        victim.write_text("victim", encoding="utf-8")
        tmp_path.symlink_to(victim)
        with self.assertRaises(FileExistsError):
            bench.write_report_atomic(out, {"a": 3})
        self.assertEqual(victim.read_text(encoding="utf-8"), "victim")
        self.assertEqual(json.loads(out.read_text(encoding="utf-8")),
                         {"a": 1})


class RetentionTests(unittest.TestCase):
    def test_tail_bounded_and_marks(self):
        import socket as socket_mod
        import struct
        import threading
        tmp = tempfile.TemporaryDirectory(prefix="bench-retain-")
        self.addCleanup(tmp.cleanup)
        sock_path = Path(tmp.name) / "s.sock"
        payload1 = b"A" * 200_000 + b"END1"
        payload2 = b"B" * 200_000 + b"END2"

        def frame(payload: bytes) -> bytes:
            body = b"\x01" + struct.pack(">H", 1) + b"x" + payload
            return struct.pack(">I", len(body)) + body

        try:
            srv = socket_mod.socket(socket_mod.AF_UNIX, socket_mod.SOCK_STREAM)
            srv.bind(str(sock_path))
        except PermissionError:
            self.skipTest("sandbox forbids unix socket creation here")
        srv.listen(1)

        def serve() -> None:
            conn, _ = srv.accept()
            try:
                conn.sendall(frame(payload1) + frame(payload2))
                conn.recv(4096)
            except OSError:
                pass
            finally:
                conn.close()

        t = threading.Thread(target=serve, daemon=True)
        t.start()
        try:
            client = bench.ProtoClient(sock_path, timeout=5.0)
        except OSError:
            srv.close()
            self.skipTest("sandbox forbids unix socket connection here")
        try:
            ok = client.pump_until(
                lambda c: c.data_frames.get("x", 0) >= 2, 5.0)
            self.assertTrue(ok)
            self.assertEqual(client.abs_len("x"),
                             len(payload1) + len(payload2))
            self.assertLessEqual(len(client.data("x")),
                                 bench.RETAIN_PER_PANE)
            self.assertTrue(client.contains_since("x", b"END2", 0))
            self.assertEqual(client.count_since("x", b"END1", 0), 1)
            mark = len(payload1)
            self.assertTrue(client.contains_since("x", b"END2", mark))
            self.assertEqual(client.count_since("x", b"END1", mark), 0)
        finally:
            client.close()
            t.join(timeout=2)
            srv.close()


class _FakeAttachClient:
    """Minimal ProtoClient stand-in satisfying attach_confirmed:
    send_control(Attach) queues the announce and one replay frame."""

    def __init__(self):
        self.controls = []
        self.data_frames = {}

    def send_control(self, msg):
        if isinstance(msg, dict) and "Attach" in msg:
            name = msg["Attach"]["name"]
            self.controls.append({"AttachBacklog": {"name": name}})
            self.data_frames[name] = self.data_frames.get(name, 0) + 1

    def pump_until(self, predicate, timeout):
        return predicate(self)

    def take_attach_backlog(self, name):
        for i, m in enumerate(self.controls):
            if isinstance(m, dict):
                inner = m.get("AttachBacklog")
                if isinstance(inner, dict) and inner.get("name") == name:
                    return self.controls.pop(i)["AttachBacklog"]
        return None

    def close(self):
        pass


class ConsoleFormatTests(unittest.TestCase):
    def test_search_line_reports_early_and_no_hit(self):
        # Regression: the old printer found no `summary` on a search
        # result and printed "no samples" over real samples.
        result = {"early_hit_summary": bench.summarize([10.0, 20.0]),
                  "no_hit_summary": bench.summarize([100.0]),
                  "errors": 0, "rss_available": True,
                  "rss_baseline_kb": 90000, "rss_peak_kb": 95000,
                  "rss_incremental_peak_kb": 5000}
        line = bench.format_case_line("search", result)
        self.assertNotIn("no samples", line)
        self.assertIn("early n=2", line)
        self.assertIn("no_hit n=1", line)
        self.assertIn("delta=+5000KB", line)

    def test_search_line_rss_unavailable_and_empty(self):
        result = {"early_hit_summary": bench.summarize([]),
                  "no_hit_summary": bench.summarize([]),
                  "errors": 2, "rss_available": False}
        line = bench.format_case_line("search", result)
        self.assertIn("rss unavailable", line)
        self.assertIn("errors=2", line)
        self.assertEqual(bench.format_case_line("echo", {"errors": 0}),
                         "echo: no samples")

    def test_hooks_line_reports_deadline_misses(self):
        result = {"summary": bench.summarize([5.0, 2100.0]),
                  "errors": 1, "missing": 1, "late_over_2s": 1,
                  "deadline_misses": 2}
        line = bench.format_case_line("hooks", result)
        self.assertIn("deadline_misses=2", line)
        self.assertIn("late_over_2s=1", line)
        self.assertIn("missing=1", line)
        self.assertIn("n=2", line)

    def test_restore_line_reports_first_usable_and_counts(self):
        result = {"service_start_summary": bench.summarize([50.0]),
                  "first_usable_summary": bench.summarize([80.0]),
                  "sessions_extra": 1, "sessions_duplicated": 2,
                  "errors": 1}
        line = bench.format_case_line("restore", result)
        self.assertIn("first_usable n=1", line)
        self.assertIn("extra=1", line)
        self.assertIn("duplicated=2", line)

    def test_echo_line_unchanged_shape(self):
        line = bench.format_case_line(
            "echo", {"summary": bench.summarize([4.0]), "errors": 0})
        self.assertTrue(line.startswith("echo: n=1 "))
        self.assertNotIn("deadline_misses", line)

    def test_report_failed_flags_restore_duplicates(self):
        clean = {"cases": {"restore": {
            "errors": 0, "sessions_lost": 0, "sessions_extra": 0,
            "sessions_duplicated": 0}}}
        self.assertFalse(bench.report_failed(clean))
        for key in ("sessions_extra", "sessions_duplicated",
                    "sessions_lost", "duplicate_cycles"):
            bad = {"cases": {"restore": {key: 1}}}
            self.assertTrue(bench.report_failed(bad), key)
        self.assertTrue(bench.report_failed(
            {"errors": [{"case": "search", "error": "x"}]}))


class SearchRssTests(unittest.TestCase):
    def test_fields_baseline_relative_and_nulls_when_unavailable(self):
        f = bench.search_rss_fields(100000, 130000, 42)
        self.assertTrue(f["rss_available"])
        self.assertEqual(f["rss_incremental_peak_kb"], 30000)
        self.assertEqual(f["rss_samples"], 42)
        self.assertEqual(f["rss_sample_interval_ms"], 2.0)
        for baseline, peak in ((100000, None), (None, 130000), (None, None)):
            f = bench.search_rss_fields(baseline, peak, 0)
            self.assertFalse(f["rss_available"])
            self.assertIsNone(f["rss_incremental_peak_kb"])
            self.assertEqual(f["rss_baseline_kb"], baseline)
            self.assertEqual(f["rss_peak_kb"], peak)

    def test_sampler_unavailable_without_pid(self):
        s = bench.FastRssSampler(None)
        s.start()
        s.stop()
        self.assertIsNone(s.peak_kb())
        self.assertEqual(s.sample_count(), 0)
        bogus = bench.FastRssSampler(99999999)
        bogus.start()
        try:
            time.sleep(0.03)
        finally:
            bogus.stop()
        self.assertIsNone(bogus.peak_kb())

    def test_sampler_captures_child_rss_growth(self):
        if bench.read_rss_kb(os.getpid()) is None:
            self.skipTest("no /proc VmRSS on this host")
        script = ("import sys, time\n"
                  "print('ready', flush=True)\n"
                  "sys.stdin.readline()\n"
                  "buf = bytearray(32 * 1024 * 1024)\n"
                  "print('grown', flush=True)\n"
                  "time.sleep(30)\n")
        proc = subprocess.Popen(
            [sys.executable, "-c", script], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True)
        try:
            self.assertEqual(proc.stdout.readline().strip(), "ready")
            baseline = bench.read_rss_kb(proc.pid)
            self.assertIsNotNone(baseline)
            sampler = bench.FastRssSampler(proc.pid, interval_s=0.002)
            sampler.start()
            try:
                proc.stdin.write("go\n")
                proc.stdin.flush()
                self.assertEqual(proc.stdout.readline().strip(), "grown")
                time.sleep(0.05)
            finally:
                sampler.stop()
            peak = sampler.peak_kb()
            self.assertIsNotNone(peak)
            self.assertGreater(sampler.sample_count(), 0)
            self.assertGreater(peak - baseline, 8 * 1024)
            fields = bench.search_rss_fields(
                baseline, peak, sampler.sample_count())
            self.assertTrue(fields["rss_available"])
            self.assertEqual(fields["rss_incremental_peak_kb"],
                             peak - baseline)
        finally:
            proc.kill()
            proc.wait(timeout=5)
            for stream in (proc.stdin, proc.stdout):
                try:
                    stream.close()
                except Exception:
                    pass


class ListCorrectnessTests(unittest.TestCase):
    def test_missing_extra_duplicated(self):
        want = {"amber-a", "amber-b"}
        self.assertEqual(
            bench.list_correctness(want, ["amber-a", "amber-a",
                                          "amber-b", "amber-c"]),
            {"missing": 0, "extra": 1, "duplicated": 1})
        self.assertEqual(bench.list_correctness(want, []),
                         {"missing": 2, "extra": 0, "duplicated": 0})
        self.assertEqual(
            bench.list_correctness(want, ["amber-a", "amber-b"]),
            {"missing": 0, "extra": 0, "duplicated": 0})
        self.assertEqual(
            bench.list_correctness({"amber-a"},
                                   ["amber-a", "amber-a", "amber-a"]),
            {"missing": 0, "extra": 0, "duplicated": 2})

    def test_first_present_expected_sorted(self):
        names = ["amber-b", "amber-a"]
        self.assertEqual(
            bench.first_present_expected(names, {"amber-b"}), "amber-b")
        self.assertEqual(
            bench.first_present_expected(names, {"amber-a", "amber-b"}),
            "amber-a")
        self.assertIsNone(bench.first_present_expected(names, set()))


class _FakeSearchClient(_FakeAttachClient):
    """Scripted ProtoClient for case_search: seeding input renders
    `$((6*7))` as executed `42`; SearchScrollback gets 100 hits from
    the first ring for EARLY queries and none for ABSENT queries."""

    def __init__(self, first):
        super().__init__()
        self.first = first
        self._tail: dict[str, bytearray] = {}
        self._abs: dict[str, int] = {}
        self._pending_search = None

    def mark(self, name):
        return self._abs.get(name, 0)

    def since(self, name, mark):
        tail = bytes(self._tail.get(name, b""))
        return tail[mark:] if mark <= len(tail) else b""

    def contains_since(self, name, needle, mark):
        return needle in self.since(name, mark)

    def send_input(self, name, data):
        rendered = data.replace(b"$((6*7))", b"42")
        tail = self._tail.setdefault(name, bytearray())
        tail.extend(rendered)
        self._abs[name] = self._abs.get(name, 0) + len(rendered)

    def forget(self, name):
        self._tail.pop(name, None)
        self._abs.pop(name, None)
        self.data_frames.pop(name, None)

    def send_control(self, msg):
        super().send_control(msg)
        if isinstance(msg, dict) and "SearchScrollback" in msg:
            q = msg["SearchScrollback"]
            self._pending_search = (q["request_id"], q["query"])

    def pump_until(self, predicate, timeout):
        if self._pending_search is not None:
            rid, query = self._pending_search
            self._pending_search = None
            hits = [{"name": self.first}] * 100 if "EARLY" in query else []
            self.controls.append(
                {"SearchResults": {"request_id": rid, "results": hits}})
        return predicate(self)

    def take_control(self, key):
        for i, m in enumerate(self.controls):
            if isinstance(m, dict) and key in m:
                return self.controls.pop(i)[key]
            if m == key:
                return self.controls.pop(i)
        return None


class _FakeSearchDaemon:
    proc = None  # no pid -> search RSS must report unavailable

    def __init__(self, first):
        self.first = first

    def connect(self, timeout=10.0):
        return _FakeSearchClient(self.first)


class SearchCaseFakeTests(unittest.TestCase):
    def test_case_search_unavailable_rss_without_daemon_pid(self):
        first = "amber-1-1-0-b0"
        daemon = _FakeSearchDaemon(first)
        result = bench.case_search(
            daemon, ["amber-1-1-1-b1", first], 2, random.Random(42))
        self.assertEqual(result["errors"], 0)
        self.assertEqual(result["early_hit_summary"]["n"], 2)
        self.assertEqual(result["no_hit_summary"]["n"], 2)
        self.assertEqual(result["hit_counts"],
                         {"early_hit": 100, "no_hit": 0})
        self.assertFalse(result["rss_available"])
        self.assertIsNone(result["rss_baseline_kb"])
        self.assertIsNone(result["rss_peak_kb"])
        self.assertIsNone(result["rss_incremental_peak_kb"])
        self.assertEqual(result["rss_samples"], 0)
        line = bench.format_case_line("search", result)
        self.assertIn("early n=2", line)
        self.assertIn("no_hit n=2", line)
        self.assertIn("rss unavailable", line)


class _FailingAttachClient(_FakeAttachClient):
    """Attach that never confirms: no announce, no replay frame."""

    def send_control(self, msg):
        pass


class _FakeRestoreDaemon:
    proc = None

    def __init__(self, polls):
        self._polls = polls
        self._idx = 0

    def cli_checked(self, *args, **kwargs):
        return ""

    def stop(self, clean=True, timeout=None):
        return 0

    def start(self, timeout=60.0):
        return 0.05

    def list_names(self):
        poll = self._polls[min(self._idx, len(self._polls) - 1)]
        self._idx += 1
        return list(poll)

    def connect(self, timeout=10.0):
        return _FakeAttachClient()


class RestoreCaseFakeTests(unittest.TestCase):
    N0 = "amber-1-1-0-b0"
    N1 = "amber-1-1-1-b1"
    EXTRA = "amber-1-1-9-b9"

    def test_restore_detects_duplicate_extra_and_missing(self):
        polls = [
            [self.N0], [self.N0, self.N1],                 # clean cycle
            [self.N0, self.N0, self.N1, self.EXTRA],       # dup + extra
            [self.N0],                                     # missing (held)
        ]
        daemon = _FakeRestoreDaemon(polls)
        result = bench.case_restore(
            daemon, [self.N0, self.N1], 3, timeout=0.6)
        self.assertEqual(result["sessions_expected"], 2)
        self.assertEqual(result["sessions_lost"], 1)
        self.assertEqual(result["sessions_extra"], 1)
        self.assertEqual(result["sessions_duplicated"], 1)
        self.assertEqual(result["duplicate_cycles"], 1)
        self.assertEqual(result["errors"], 2)
        self.assertEqual(result["service_start_summary"]["n"], 3)
        self.assertEqual(result["first_list_summary"]["n"], 3)
        self.assertEqual(result["first_usable_summary"]["n"], 3)
        self.assertEqual(result["settle_summary"]["n"], 3)
        self.assertTrue(bench.report_failed(
            {"cases": {"restore": result}}))
        line = bench.format_case_line("restore", result)
        self.assertIn("first_usable n=3", line)
        self.assertIn("extra=1", line)
        self.assertIn("duplicated=1", line)

    def test_restore_clean_cycle_has_no_errors(self):
        daemon = _FakeRestoreDaemon([[self.N0], [self.N0, self.N1]])
        result = bench.case_restore(
            daemon, [self.N0, self.N1], 1, timeout=5.0)
        self.assertEqual(result["errors"], 0)
        self.assertEqual(result["sessions_lost"], 0)
        self.assertEqual(result["sessions_extra"], 0)
        self.assertEqual(result["sessions_duplicated"], 0)
        self.assertEqual(result["first_usable_summary"]["n"], 1)
        self.assertFalse(bench.report_failed(
            {"cases": {"restore": result}}))

    def test_restore_first_usable_absent_when_attach_never_confirms(self):
        # List appearance alone must not fabricate a first-usable
        # sample, the probe stays bounded (<=3 connects), and a
        # failed probe is not a correctness error for a clean list.
        class Daemon(_FakeRestoreDaemon):
            def __init__(self, polls):
                super().__init__(polls)
                self.connect_calls = 0

            def connect(self, timeout=10.0):
                self.connect_calls += 1
                return _FailingAttachClient()

        daemon = Daemon([[self.N0], [self.N0, self.N1]])
        result = bench.case_restore(
            daemon, [self.N0, self.N1], 1, timeout=2.0)
        self.assertEqual(result["errors"], 0)
        self.assertEqual(result["first_usable_ms"], [])
        self.assertEqual(result["first_usable_summary"]["n"], 0)
        self.assertEqual(result["settle_summary"]["n"], 1)
        self.assertLessEqual(daemon.connect_calls, 3)


class _FakeHookClient:
    def __init__(self, behaviors):
        self.behaviors = behaviors
        self.controls = []
        self._name = None

    def send_control(self, msg):
        self._name = msg["AgentHook"]["name"]

    def pump_until(self, predicate, timeout):
        behavior = self.behaviors.get(self._name, "missing")
        if behavior == "late":
            time.sleep(2.05)
        if behavior != "missing":
            self.controls.append("SnapshotOk")
        return predicate(self)

    def take_control(self, key):
        for i, m in enumerate(self.controls):
            if isinstance(m, dict) and key in m:
                return self.controls.pop(i)[key]
            if m == key:
                return self.controls.pop(i)
        return None

    def close(self):
        pass


class _FakeHookDaemon:
    def __init__(self, behaviors):
        self.behaviors = behaviors

    def connect(self, timeout=10.0):
        return _FakeHookClient(self.behaviors)


class HookDeadlineFakeTests(unittest.TestCase):
    def test_case_hooks_counts_deadline_misses(self):
        names = ["amber-1-1-0-b0", "amber-1-1-1-b1", "amber-1-1-2-b2"]
        behaviors = {names[0]: "ok", names[1]: "late",
                     names[2]: "missing"}
        result = bench.case_hooks(
            _FakeHookDaemon(behaviors), names, 1, timeout=15.0)
        self.assertEqual(result["missing"], 1)
        self.assertEqual(result["late_over_2s"], 1)
        self.assertEqual(result["deadline_misses"], 2)
        self.assertEqual(result["hook_deadline_ms"], 2000.0)
        self.assertEqual(result["errors"], 1)
        self.assertEqual(result["summary"]["n"], 2)
        line = bench.format_case_line("hooks", result)
        self.assertIn("deadline_misses=2", line)
        self.assertIn("late_over_2s=1", line)


class FillPaneTests(unittest.TestCase):
    """fill_pane must guarantee at least the requested scrollback bytes."""

    NAME = "amber-1-1-0-b0"
    MARKER = "BMFILL0123ABCD-0"

    class _FakeFillClient(_FakeAttachClient):
        """Executes the fill command deterministically: tty echo of the
        input, then `reps` filler lines (`\\n`, or `\\r\\n` under ONLCR),
        then the executed sentinel. `drop_filler` simulates a pane
        whose filler lines never arrive."""

        def __init__(self, onlcr=False, drop_filler=False):
            super().__init__()
            self.onlcr = onlcr
            self.drop_filler = drop_filler
            self._tail = {}
            self._abs = {}
            self.reps = None
            self.filler = None

        def mark(self, name):
            return self._abs.get(name, 0)

        def abs_len(self, name):
            return self._abs.get(name, 0)

        def since(self, name, mark):
            tail = bytes(self._tail.get(name, bytearray()))
            return tail[mark:] if mark <= len(tail) else b""

        def contains_since(self, name, needle, mark):
            return needle in self.since(name, mark)

        def send_input(self, name, data):
            text = data.decode()
            self.reps = int(text.split("-lt ", 1)[1].split(" ]", 1)[0])
            head = text.split("; i=$((i+1))", 1)[0]
            self.filler = head.rsplit("'", 2)[1]
            marker = text.split("echo FILLED-", 1)[1].split(
                "-$((6*7))", 1)[0]
            out = bytearray(data)
            if not self.drop_filler:
                nl = b"\r\n" if self.onlcr else b"\n"
                out += (self.filler.encode() + nl) * self.reps
            out += f"FILLED-{marker}-42\n".encode()
            tail = self._tail.setdefault(name, bytearray())
            tail.extend(out)
            self._abs[name] = self._abs.get(name, 0) + len(out)

    def _fill(self, nbytes, **fake_kw):
        client = self._FakeFillClient(**fake_kw)
        observed = bench.fill_pane(
            None, client, self.NAME, nbytes, self.MARKER, timeout=5.0)
        return client, observed

    def _line_bytes(self, client):
        return len((client.filler + "\n").encode())

    def test_ceiling_at_exact_boundaries(self):
        probe, _ = self._fill(1)
        suffix = probe.filler[len(self.MARKER) + 1:]
        self.assertTrue(probe.filler.startswith(self.MARKER + "-"))
        self.assertTrue(suffix and set(suffix) == {"x"})
        line_bytes = self._line_bytes(probe)
        cases = [(0, 1), (1, 1), (line_bytes - 1, 1), (line_bytes, 1),
                 (line_bytes + 1, 2), (2 * line_bytes, 2),
                 (2 * line_bytes + 1, 3)]
        for nbytes, want_reps in cases:
            client, observed = self._fill(nbytes)
            self.assertEqual(client.reps, want_reps, nbytes)
            self.assertGreaterEqual(observed, nbytes)
            self.assertGreaterEqual(client.reps * line_bytes, nbytes)

    def test_full_history_without_onlcr(self):
        client, observed = self._fill(bench.FULL_HISTORY_BYTES)
        line_bytes = self._line_bytes(client)
        self.assertGreaterEqual(observed, bench.FULL_HISTORY_BYTES)
        self.assertGreaterEqual(
            client.reps * line_bytes, bench.FULL_HISTORY_BYTES)
        self.assertLess(
            (client.reps - 1) * line_bytes, bench.FULL_HISTORY_BYTES)
        self.assertEqual(
            client.reps, -(-bench.FULL_HISTORY_BYTES // line_bytes))

    def test_full_history_with_onlcr(self):
        _, observed = self._fill(bench.FULL_HISTORY_BYTES, onlcr=True)
        self.assertGreaterEqual(observed, bench.FULL_HISTORY_BYTES)

    def test_underfill_is_visible(self):
        client = self._FakeFillClient(drop_filler=True)
        with self.assertRaises(bench.BenchError) as ctx:
            bench.fill_pane(
                None, client, self.NAME, 10000, self.MARKER, timeout=5.0)
        self.assertIn("underfilled", str(ctx.exception))
        self.assertIn("10000", str(ctx.exception))


if __name__ == "__main__":
    unittest.main(verbosity=2)
