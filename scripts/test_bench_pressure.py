#!/usr/bin/env python3
"""Executable tests for scripts/bench-pressure.py (synthetic traces only)."""

import importlib.util
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name("bench-pressure.py")
SPEC = importlib.util.spec_from_file_location("bench_pressure", SCRIPT)
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)

NOW = 10_000_000


def pane(name="agent", slot=3, **overrides):
    base = {
        "name": name,
        "slot": slot,
        "memory_kb": 500,
        "anon_kb": 400,
        "last_user_ms": 0,
        "last_used_ms": 0,
        "foreground": False,
        "viewed": False,
        "protected": False,
        "manually_frozen": False,
        "is_agent": True,
        "shell_fallback": False,
        "pending": False,
        "reading_complete": True,
        "snapshot_ok": True,
        "recording_valid": True,
        "agent_idle_verified": True,
        "child_work_outstanding": False,
    }
    base.update(overrides)
    return base


def sample(panes, current_kb=9_000, at_ms=NOW):
    return {"at_ms": at_ms, "current_kb": current_kb, "panes": panes}


class ExclusionTests(unittest.TestCase):
    def test_silent_job_with_recent_output_is_excluded(self):
        # User idle for hours, job output a minute ago: never recommended.
        noisy = pane(last_used_ms=NOW - 60_000)
        self.assertEqual(bench.exclusion_reason(noisy, NOW), "recent_activity")
        counts = bench.block_counts(sample([noisy]))
        self.assertEqual(counts["recent_activity"], 1)

    def test_unverified_idle_is_excluded(self):
        self.assertEqual(
            bench.exclusion_reason(pane(agent_idle_verified=False), NOW),
            "unverified_idle",
        )

    def test_foreground_protected_manual_and_viewed_are_blocked(self):
        cases = [
            (pane(foreground=True), "foreground"),
            (pane(protected=True), "protected"),
            (pane(manually_frozen=True), "manually_frozen"),
            (pane(viewed=True), "viewed"),
            (pane(shell_fallback=True), "shell_fallback"),
            (pane(pending=True), "pending"),
            (pane(snapshot_ok=False), "snapshot_failed"),
            (pane(recording_valid=False), "recording_invalid"),
            (pane(child_work_outstanding=True), "child_work"),
            (pane(reading_complete=False), "incomplete_reading"),
        ]
        for candidate, reason in cases:
            with self.subTest(reason=reason):
                self.assertEqual(bench.exclusion_reason(candidate, NOW), reason)

    def test_eligible_pane_passes(self):
        self.assertIsNone(bench.exclusion_reason(pane(), NOW))


class RecommendTests(unittest.TestCase):
    def test_smallest_set_and_measured_cap(self):
        # Needed at 80% of 1000 with 900 current is 100. The measured pane
        # (history 999 capped at anon 300) outranks the unmeasured pane and
        # alone satisfies the headroom, so the other must not also appear.
        measured = pane(name="measured", slot=2, memory_kb=500, anon_kb=300)
        larger = pane(name="unmeasured", slot=3, memory_kb=200, anon_kb=None)
        history = {"2": 999}
        recommendations, needed = bench.recommend_sample(
            sample([larger, measured], current_kb=900), 1_000, history
        )
        self.assertEqual(needed, 100)
        self.assertEqual(len(recommendations), 1)
        self.assertEqual(recommendations[0]["name"], "measured")
        self.assertEqual(recommendations[0]["estimated_reclaimable_kb"], 300)
        self.assertEqual(recommendations[0]["confidence"], "measured")

    def test_zero_budget_and_below_threshold_recommend_nothing(self):
        self.assertEqual(bench.recommend_sample(sample([pane()]), 0, {}), ([], 0))
        recommendations, needed = bench.recommend_sample(
            sample([pane()], current_kb=800), 1_000, {}
        )
        self.assertEqual((recommendations, needed), ([], 0))

    def test_budget_thresholds_differ(self):
        # 16 GiB budget: critical line 12.8 GiB. 12 GiB budget: 9.6 GiB.
        at_10_gib = 10 * bench.GIB
        big = pane(memory_kb=2 * bench.GIB, anon_kb=2 * bench.GIB)
        trace_sample = sample([big], current_kb=at_10_gib)
        rec16, needed16 = bench.recommend_sample(trace_sample, 16 * bench.GIB, {})
        rec12, needed12 = bench.recommend_sample(trace_sample, 12 * bench.GIB, {})
        self.assertEqual(needed16, 0)
        self.assertEqual(rec16, [])
        self.assertEqual(needed12, 10 * bench.GIB - (12 * bench.GIB * 80) // 100)
        self.assertEqual(len(rec12), 1)

    def test_ranking_prefers_recovery_then_longest_idle(self):
        small_long_idle = pane(name="small", slot=2, memory_kb=200, anon_kb=200)
        big_short_idle = pane(
            name="big",
            slot=3,
            memory_kb=800,
            anon_kb=800,
            last_user_ms=NOW - 2 * bench.SHADOW_MIN_IDLE_MS,
            last_used_ms=NOW - 2 * bench.SHADOW_MIN_IDLE_MS,
        )
        recommendations, _ = bench.recommend_sample(
            sample([small_long_idle, big_short_idle], current_kb=9_000), 1_000, {}
        )
        self.assertEqual(recommendations[0]["name"], "big")


class ReplayTests(unittest.TestCase):
    def test_replay_reports_blocks_interactions_and_confidence(self):
        first = sample(
            [pane(slot=3), pane(name="guarded", slot=4, protected=True)],
            current_kb=9_000,
        )
        later_pane = pane(slot=3, last_used_ms=NOW + 60_000)
        later = sample([later_pane], current_kb=9_000, at_ms=NOW + 60_000)
        trace = {"current_budget_kb": 1_000, "samples": [first, later]}
        report = bench.replay(trace, [("current", 1_000)])
        self.assertEqual(report["aggregate"]["protection_blocks"]["protected"], 1)
        self.assertEqual(report["aggregate"]["interactions_within_5min"], 1)
        self.assertEqual(report["aggregate"]["low_confidence_recommendations"], 1)

    def test_malformed_trace_is_rejected(self):
        with self.assertRaises(ValueError):
            bench.replay({"samples": [{"at_ms": 1}]}, [("current", 1_000)])
        with self.assertRaises(ValueError):
            bench.replay({"nope": []}, [("current", 1_000)])

    def test_reserve_budget_uses_total_minus_reserve(self):
        budgets = bench.resolve_budgets(
            {"total_ram_kb": 32 * bench.GIB}, ["reserve"], 6 * bench.GIB, 0
        )
        self.assertEqual(budgets, [("reserve", 26 * bench.GIB)])

    def test_cli_smoke(self):
        trace = {
            "current_budget_kb": 1_000,
            "samples": [sample([pane()], current_kb=900)],
        }
        with tempfile.TemporaryDirectory() as tmp:
            trace_path = pathlib.Path(tmp) / "trace.json"
            trace_path.write_text(json.dumps(trace), encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(trace_path)],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)
        recommendations = report["samples"][0]["budgets"]["current"]["recommendations"]
        self.assertEqual(recommendations[0]["name"], "agent")

    def test_cli_rejects_missing_file(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "/nonexistent/trace.json"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("bench-pressure:", result.stderr)


if __name__ == "__main__":
    unittest.main()
