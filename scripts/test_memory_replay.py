#!/usr/bin/env python3
"""Tests for the scoring and the guards of scripts/memory-replay.py."""

import contextlib
import copy
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT = pathlib.Path(__file__).with_name("memory-replay.py")
SPEC = importlib.util.spec_from_file_location("memory_replay", SCRIPT)
replay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(replay)

LIMIT_KILL = {"kind": "job-killed", "name": replay.PANE, "job": {"label": replay.WORKER}}
PAUSE = {"kind": "paused", "name": replay.PANE, "job": {"label": replay.WORKER}}


def good(shape):
    return {
        "shape": shape,
        "desktop_ticks": [10.0, 10.05, 10.1, 10.6],
        "watched_until": 11.0,
        "outside_lost": [],
        "agent_answers": True,
        "conversations": ["one"],
        "marker_in_scrollback": True,
        "low_at": 20.0 if shape == 2 else None,
        "frozen_at": 20.9 if shape == 2 else None,
        "events": [dict(LIMIT_KILL if shape == 1 else PAUSE)],
    }


class Evaluate(unittest.TestCase):
    def check(self, name, change, shape=1):
        self.assertIs(replay.evaluate(good(shape))[name], True)
        samples = copy.deepcopy(good(shape))
        change(samples)
        result = replay.evaluate(samples)
        self.assertIs(result.pop(name), False)
        self.assertTrue(all(result.values()), result)

    def test_all_checks_per_shape(self):
        common = {"desktop_gap_ms", "outside_kills", "agent_survived", "scrollback_kept",
                  "report_correct"}
        self.assertEqual(set(replay.evaluate(good(1))), common)
        self.assertEqual(set(replay.evaluate(good(2))), common | {"pause_latency_ms"})

    def test_desktop_gap_between_ticks(self):
        self.check("desktop_gap_ms", lambda s: s.update(desktop_ticks=[10.0, 10.501, 10.9]))

    def test_desktop_that_never_ticks_again(self):
        self.check("desktop_gap_ms", lambda s: s.update(watched_until=11.2))

    def test_desktop_that_never_ticked(self):
        self.check("desktop_gap_ms", lambda s: s.update(desktop_ticks=[]))

    def test_outside_kills(self):
        self.check("outside_kills", lambda s: s.update(outside_lost=["desktop"]))

    def test_agent_gone(self):
        self.check("agent_survived", lambda s: s.update(agent_answers=False))

    def test_agent_relaunched_with_the_same_conversation_is_fine(self):
        samples = good(1) | {"conversations": ["one", "one"]}
        self.assertIs(replay.evaluate(samples)["agent_survived"], True)

    def test_agent_relaunched_with_another_conversation(self):
        self.check("agent_survived", lambda s: s.update(conversations=["one", "two"]))

    def test_scrollback(self):
        self.check("scrollback_kept", lambda s: s.update(marker_in_scrollback=False))

    def test_pause_too_late(self):
        self.check("pause_latency_ms", lambda s: s.update(frozen_at=21.0), shape=2)

    def test_never_paused(self):
        self.check("pause_latency_ms", lambda s: s.update(frozen_at=None), shape=2)

    def test_line_never_crossed(self):
        self.check("pause_latency_ms", lambda s: s.update(low_at=None), shape=2)

    def test_no_report(self):
        self.check("report_correct", lambda s: s.update(events=[]))

    def test_report_about_the_wrong_pane(self):
        self.check("report_correct",
                   lambda s: s["events"].append(dict(PAUSE, name=replay.OTHER_PANE)))

    def test_report_about_the_wrong_job(self):
        self.check("report_correct", lambda s: s["events"][0].update(job={"label": "sh"}))

    def test_report_of_the_wrong_kind(self):
        self.check("report_correct", lambda s: s.update(events=[dict(LIMIT_KILL)]), shape=2)


def group(name, scanned=0, memory=1, mark=None):
    return replay.Group(name, mark, scanned, memory)


class Oomd(unittest.TestCase):
    """The rules of systemd-oomd 255 for memory pressure."""

    def test_takes_the_group_that_is_reclaimed_most(self):
        groups = [group("big", 5, 900), group("busy", 9, 100)]
        self.assertEqual(replay.oomd_choice(groups).path, "busy")

    def test_takes_the_biggest_when_none_is_reclaimed(self):
        groups = [group("small", 0, 100), group("big", 0, 900)]
        self.assertEqual(replay.oomd_choice(groups).path, "big")

    def test_a_group_to_avoid_comes_last_however_busy(self):
        groups = [group("pane", 1_000_000, 900, "avoid"), group("desktop", 0, 200)]
        self.assertEqual(replay.oomd_choice(groups).path, "desktop")
        self.assertEqual(replay.oomd_choice(groups[:1]).path, "pane")

    def test_never_takes_an_omitted_or_empty_group(self):
        self.assertIsNone(replay.oomd_choice([group("daemon", 9, 9, "omit"), group("none", 0, 0)]))

    def test_acts_only_on_a_stall_that_lasts(self):
        judge = replay.PressureJudge(limit=50.0, seconds=4.0, pause=3.0)
        at = {0: 60, 3: 60, 3.5: 40, 4: 60, 7.9: 60}
        self.assertFalse(any(judge.acts(now, full) for now, full in at.items()))
        self.assertTrue(judge.acts(8.0, 60))
        # Then it waits a while, and acts again if that didn't help.
        self.assertFalse(judge.acts(10.9, 90))
        self.assertTrue(judge.acts(11.0, 90))
        self.assertFalse(judge.acts(20.0, 10))


class Guards(unittest.TestCase):
    def test_a_broken_replay_is_not_a_failed_check(self):
        with tempfile.TemporaryDirectory() as directory:
            output = pathlib.Path(directory) / "report.json"
            argv = ["memory-replay.py", "--amber", sys.executable, "--shape", "1",
                    "--output", str(output)]
            with mock.patch.object(sys, "argv", argv), \
                    mock.patch.object(replay, "host_available_mib", return_value=1 << 20), \
                    mock.patch.object(replay, "systemctl"), \
                    mock.patch.object(replay.Replay, "run", side_effect=KeyError("oops")), \
                    contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(replay.main(), 2)
            self.assertFalse(output.exists())

    def test_refuses_on_a_busy_machine(self):
        self.assertIsNone(replay.refusal(10_000, 10_000))
        self.assertIn("free", replay.refusal(9_999, 10_000))

    def test_refuses_the_live_daemon(self):
        live = replay.fixture.default_state_root()
        with self.assertRaises(replay.fixture.IsolationError):
            replay.check_private(live, live / "daemon.sock")
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(replay.fixture.IsolationError):
                replay.check_private(pathlib.Path(root), live / "daemon.sock")
            replay.check_private(pathlib.Path(root), pathlib.Path(root) / "d.sock")

    def test_free_memory_comes_from_the_group(self):
        stat = "anon 1048576\nfile 999999999\nkernel 1048576\nshmem 2097152\nslab 5\n"
        self.assertEqual(replay.used_kib(stat), 4096)
        self.assertEqual(replay.meminfo(6 << 20, 4096),
                         "MemTotal:        6291456 kB\nMemAvailable:    6287360 kB\n")
        self.assertIn("MemAvailable:          0 kB", replay.meminfo(1000, 2000))

    def test_frames_split_and_joined(self):
        stream = replay.control_frame({"A": 1}) + replay.control_frame("B")
        reader = replay.FrameReader()
        self.assertEqual(reader.feed(stream[:7]), [])
        self.assertEqual(reader.feed(stream[7:]), [{"A": 1}, "B"])


if __name__ == "__main__":
    unittest.main()
