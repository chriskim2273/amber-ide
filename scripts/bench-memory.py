#!/usr/bin/env python3
"""Amber M0 private benchmark: repeatable synthetic working set.

Modes: ``standard`` (package launchers), ``direct`` (direct entries),
``lean`` (direct entries omitting optional tools, mandatory mock kept,
same usable task verified), ``lazy`` (explicitly unsupported until the
M4-M5 gate: exits nonzero, never simulated). Reports are redacted
aggregates written atomically; missing counters stay null, never 0.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import signal
import statistics
import subprocess
import sys
import time
from pathlib import Path

from amber_memory_fixture import (
    ALL_TOOL_NAMES,
    DEFAULT_VERSION,
    MANDATORY_TOOL_NAMES,
    IsolationError,
    StdioClient,
    atomic_write_text,
    check_isolation,
    identity_alive,
    make_private_root,
    measure_tree,
    omitted_by_class,
    private_env,
    process_start_time,
    runtime_versions,
    setup_node_fixture,
    setup_python_fixture,
    tools_by_class,
)

STAGES = ("startup", "ready", "after_call", "idle", "reactivated")

FIXTURE_SPECS = {
    "six": {"panes": 6, "node_tools_per_pane": 1, "python_tools": 0,
            "parked_supervisors": 0, "control": 0, "cycles": 1},
    "mixed": {"panes": 6, "node_tools_per_pane": 1, "python_tools": 3,
              "parked_supervisors": 34, "control": 1, "cycles": 1},
    "churn": {"panes": 2, "node_tools_per_pane": 1, "python_tools": 0,
              "parked_supervisors": 0, "control": 0, "cycles": 3},
}


def workload_fingerprint(spec, seed, touch_mib, mode=None):
    # Mode is deliberately excluded: standard and direct runs of the
    # same synthetic workload must share one fingerprint.
    canonical = json.dumps(
        {"spec": spec, "seed": seed, "touch_mib": touch_mib,
         "version": DEFAULT_VERSION}, sort_keys=True).encode()
    return hashlib.sha256(canonical).hexdigest()


def read_meminfo():
    info = {"mem_available_kib": None, "swap_used_kib": None}
    try:
        text = Path("/proc/meminfo").read_text(encoding="utf-8")
    except OSError:
        return info
    vals = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].endswith(":"):
            try:
                vals[parts[0][:-1]] = int(parts[1])
            except ValueError:
                pass
    info["mem_available_kib"] = vals.get("MemAvailable")
    if "SwapTotal" in vals and "SwapFree" in vals:
        info["swap_used_kib"] = vals["SwapTotal"] - vals["SwapFree"]
    return info


def read_psi_memory():
    try:
        text = Path("/proc/pressure/memory").read_text(encoding="utf-8")
    except OSError:
        return None
    for line in text.splitlines():
        if line.startswith("some"):
            for field in line.split():
                if field.startswith("avg10="):
                    try:
                        return float(field.split("=", 1)[1])
                    except ValueError:
                        return None
    return None


def read_cgroup_current():
    """memory.current for this process's v2 cgroup, or None."""
    try:
        cg = Path("/proc/self/cgroup").read_text(encoding="utf-8").strip()
    except OSError:
        return None
    for line in cg.splitlines():
        parts = line.split(":")
        if len(parts) == 3 and parts[1] == "":
            rel = parts[2].lstrip("/")
            path = Path("/sys/fs/cgroup") / rel / "memory.current"
            try:
                return int(path.read_text(encoding="utf-8").strip())
            except (OSError, ValueError):
                return None
    return None


def host_sample():
    psi = read_psi_memory()
    cgroup = read_cgroup_current()
    mem = read_meminfo()
    return {
        "mem_available_kib": mem["mem_available_kib"],
        "swap_used_kib": mem["swap_used_kib"],
        "psi_some_avg10": psi,
        "cgroup_memory_current_bytes": cgroup,
        "availability": {
            "mem_available_kib": mem["mem_available_kib"] is not None,
            "swap_used_kib": mem["swap_used_kib"] is not None,
            "psi_some_avg10": psi is not None,
            "cgroup_memory_current_bytes": cgroup is not None,
            "pss_anon_kib": Path("/proc/self/smaps_rollup").exists(),
        },
    }


def _aggregate(clients):
    total_pss = 0
    counts = 0
    missed = 0
    partial = False
    identities = set()
    for client in clients:
        m = client.measure()
        counts += m.process_count
        missed += m.missed
        identities.update(m.identities)
        if m.pss_anon_kib is None:
            partial = True
        else:
            total_pss += m.pss_anon_kib
    return {"pss_anon_kib": None if partial else total_pss,
            "process_count": counts, "missed": missed, "partial": partial,
            "_identities": sorted(identities)}


def _alive_identities(identities):
    return sum(1 for pid, start in identities if identity_alive(pid, start))


def _tools_by_class_for_mode(mode):
    if mode == "lean":
        present = tools_by_class(MANDATORY_TOOL_NAMES)
    elif mode in ("standard", "direct"):
        present = tools_by_class(ALL_TOOL_NAMES)
    else:
        present = {}
    return {"present": present, "omitted": omitted_by_class(
        MANDATORY_TOOL_NAMES if mode == "lean" else ALL_TOOL_NAMES)
        if mode in ("standard", "direct", "lean") else {}}


class _Parked:
    """A parked supervisor placeholder: a private sleeping process."""
    def __init__(self, proc):
        self.proc = proc
        self.root_pid = proc.pid
        self.root_starttime = process_start_time(proc.pid)

    def measure(self):
        return measure_tree(self.root_pid, self.root_starttime)

    def stop(self):
        def _group(sig):
            try:
                os.killpg(self.proc.pid, sig)
            except (ProcessLookupError, PermissionError, OSError):
                pass
        try:
            self.proc.terminate()
            self.proc.wait(timeout=5)
        except Exception:
            _group(signal.SIGTERM)
            try:
                self.proc.wait(timeout=3)
            except Exception:
                _group(signal.SIGKILL)
                try:
                    self.proc.kill()
                    self.proc.wait(timeout=3)
                except Exception:
                    pass
        try:
            os.killpg(self.proc.pid, 0)
        except (ProcessLookupError, PermissionError, OSError):
            pass
        else:
            _group(signal.SIGKILL)


def _server_args(touch_mib, seed):
    return ["--touch-mib", str(touch_mib), "--seed", str(seed)]


def _spawn_tools(private_root, node_fix, py_fix, spec, mode, seed, touch_mib,
                 warm_python=False):
    """Spawn one pane set. Returns (clients, parked, wrappers_count).

    clients are StdioClient roots (wrapper or direct per mode); parked
    are sleeping placeholders counted in their own groups. Caller owns
    teardown. Raises on handshake failure after cleaning up.
    """
    clients = []
    parked = []
    args = _server_args(touch_mib, seed)
    try:
        total_node = spec["panes"] * spec["node_tools_per_pane"]
        for i in range(total_node):
            pane_dir = private_root / f"pane-{i}"
            pane_dir.mkdir(parents=True, exist_ok=True)
            if mode == "standard":
                argv = node_fix.wrapper_argv(*args)
                cwd = node_fix.project_dir
            elif mode == "lean":
                argv = node_fix.lean_direct_argv(*args)
                cwd = pane_dir
            else:
                argv = node_fix.direct_argv(*args)
                cwd = pane_dir
            client = StdioClient(argv, cwd=cwd,
                                 env=private_env(private_root)).spawn()
            clients.append(client)
        for j in range(spec["python_tools"]):
            pane_dir = private_root / f"pypane-{j}"
            pane_dir.mkdir(parents=True, exist_ok=True)
            if py_fix is None:
                raise RuntimeError("python fixture unavailable")
            if mode == "standard":
                argv = py_fix.wrapper_argv(*args)
            elif mode == "lean":
                argv = py_fix.lean_direct_argv(*args)
            else:
                argv = py_fix.direct_argv(*args)
            client = StdioClient(argv, cwd=pane_dir,
                                 env=private_env(private_root)).spawn()
            clients.append(client)
        for _ in range(spec["parked_supervisors"] + spec["control"]):
            proc = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(120)"],
                cwd=str(private_root), env=private_env(private_root),
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            parked.append(_Parked(proc))
    except Exception:
        for c in clients:
            c.kill()
        for p in parked:
            p.stop()
        raise
    return clients, parked


def _handshake_all(clients):
    for client in clients:
        client.initialize()
        client.list_tools()


def _measure_all(clients, parked):
    everyone = list(clients) + list(parked)
    return _aggregate(everyone)


def _echo_text(reply):
    try:
        return reply["result"]["content"][0]["text"]
    except (KeyError, IndexError, TypeError):
        return None


def run_one_sample(private_root, node_fix, py_fix, spec, mode, seed,
                   touch_mib, idle_seconds):
    clients, parked = _spawn_tools(private_root, node_fix, py_fix, spec,
                                   mode, seed, touch_mib)
    stages = {}
    clean_exits = 0
    orphans = 0
    matched_usable = False
    try:
        stages["startup"] = _measure_all(clients, parked)
        _handshake_all(clients)
        stages["ready"] = _measure_all(clients, parked)
        for idx, client in enumerate(clients):
            if _echo_text(client.call(
                    "echo", {"value": f"pane-{idx}"})) != f"pane-{idx}":
                raise RuntimeError("matched task failed")
        stages["after_call"] = _measure_all(clients, parked)
        if idle_seconds > 0:
            time.sleep(idle_seconds)
        stages["idle"] = _measure_all(clients, parked)
        for idx, client in enumerate(clients):
            if _echo_text(client.call(
                    "echo", {"value": f"again-{idx}"})) != f"again-{idx}":
                raise RuntimeError("matched task failed")
        matched_usable = True
        stages["reactivated"] = _measure_all(clients, parked)
        # Close: stdin EOF must produce clean exits with no survivors.
        for client in clients:
            try:
                client.close_stdin()
            except Exception:
                pass
        for client in clients:
            try:
                rc = client.wait(timeout=15)
                if rc == 0:
                    clean_exits += 1
            except Exception:
                client.kill()
        time.sleep(0.2)
        seen = set()
        for stage in stages.values():
            seen.update(tuple(x) for x in stage.get("_identities", []))
        # Actual descendant identities observed live; reparented
        # orphans are still caught by (pid, starttime).
        orphans = _alive_identities(sorted(seen))
    finally:
        for client in clients:
            try:
                client.kill()
            except Exception:
                pass
        for p in parked:
            p.stop()
    return {"stages": stages, "clean_exits": clean_exits,
            "survivors": orphans, "tool_roots": len(clients),
            "matched_task_usable": matched_usable}


def _stage_summary(samples):
    out = []
    for stage in STAGES:
        values = [s["stages"][stage]["pss_anon_kib"] for s in samples
                  if s["stages"].get(stage, {}).get("pss_anon_kib") is not None]
        counts = [s["stages"][stage]["process_count"] for s in samples
                  if stage in s["stages"]]
        missed = sum(s["stages"][stage]["missed"] for s in samples
                     if stage in s["stages"])
        out.append({
            "stage": stage,
            "samples_complete": len(values),
            "median_pss_anon_kib": statistics.median(values) if values else None,
            "min_pss_anon_kib": min(values) if values else None,
            "max_pss_anon_kib": max(values) if values else None,
            "median_process_count": (statistics.median(counts)
                                     if counts else None),
            "missed": missed,
            "partial": len(values) != len(samples) or missed > 0,
        })
    return out


def build_report(fixture_name, mode, samples_requested, seed, idle_seconds,
                 touch_mib, samples, host):
    spec = FIXTURE_SPECS[fixture_name]
    complete = all(all(stage in s["stages"] for stage in STAGES)
                   for s in samples) and bool(samples)
    survivors = sum(s["survivors"] for s in samples)
    return {
        "schema_version": 1,
        "fixture": fixture_name,
        "mode": mode,
        "mode_status": "measured",
        "seed": seed,
        "idle_seconds": idle_seconds,
        "samples_requested": samples_requested,
        "samples_completed": len(samples),
        "workload": {
            "panes": spec["panes"],
            "node_tools_per_pane": spec["node_tools_per_pane"],
            "python_tools": spec["python_tools"],
            "parked_supervisors": spec["parked_supervisors"],
            "control": spec["control"],
            "cycles": spec["cycles"],
            "touch_mib_per_tool": touch_mib,
            "fingerprint": workload_fingerprint(spec, seed, touch_mib, mode),
        },
        "runtimes": runtime_versions(),
        "host": host,
        "stages": _stage_summary(samples),
        "complete_stage_counts": complete,
        "live_targets_after": survivors,
        "clean_exits": sum(s["clean_exits"] for s in samples),
        "tool_roots_per_sample": samples[0]["tool_roots"] if samples else 0,
        "matched_task_usable": bool(samples) and all(
            s.get("matched_task_usable") for s in samples),
        "tools_by_class": _tools_by_class_for_mode(mode),
    }


def unavailable_report(fixture_name, mode, samples_requested, seed,
                       idle_seconds, touch_mib, reason,
                       status="unavailable"):
    spec = FIXTURE_SPECS[fixture_name]
    return {
        "schema_version": 1,
        "fixture": fixture_name,
        "mode": mode,
        "mode_status": status,
        "unavailable_reason": reason,
        "seed": seed,
        "idle_seconds": idle_seconds,
        "samples_requested": samples_requested,
        "samples_completed": 0,
        "workload": {
            "panes": spec["panes"],
            "node_tools_per_pane": spec["node_tools_per_pane"],
            "python_tools": spec["python_tools"],
            "parked_supervisors": spec["parked_supervisors"],
            "control": spec["control"],
            "cycles": spec["cycles"],
            "touch_mib_per_tool": touch_mib,
            "fingerprint": workload_fingerprint(spec, seed, touch_mib, mode),
        },
        "runtimes": runtime_versions(),
        "host": host_sample(),
        "stages": [],
        "complete_stage_counts": False,
        "live_targets_after": 0,
        "clean_exits": 0,
        "tool_roots_per_sample": 0,
        "matched_task_usable": False,
        "tools_by_class": _tools_by_class_for_mode(mode),
    }


def compare_reports(baseline, candidate):
    """Paired stage medians; valid only on identical workload/task."""
    base_fp = (baseline.get("workload") or {}).get("fingerprint")
    cand_fp = (candidate.get("workload") or {}).get("fingerprint")
    valid = (base_fp is not None and base_fp == cand_fp
             and baseline.get("matched_task_usable") is True
             and candidate.get("matched_task_usable") is True)
    base = {r["stage"]: r.get("median_pss_anon_kib")
            for r in baseline.get("stages") or []}
    cand = {r["stage"]: r.get("median_pss_anon_kib")
            for r in candidate.get("stages") or []}
    stages = {}
    for stage in STAGES:
        b, c = base.get(stage), cand.get(stage)
        stages[stage] = {
            "baseline_median_pss_anon_kib": b,
            "candidate_median_pss_anon_kib": c,
            "delta_kib": (c - b) if (b is not None and c is not None) else None,
        }
    return {"valid": valid, "same_workload": base_fp == cand_fp,
            "stages": stages}


def _load_baseline(path):
    check_isolation(output=path)
    try:
        data = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        raise IsolationError("invalid baseline report")
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise IsolationError("invalid baseline report")
    return data


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Amber M0 private benchmark")
    parser.add_argument("--fixture", choices=sorted(FIXTURE_SPECS),
                        default="six")
    parser.add_argument("--mode", choices=("standard", "direct", "lean", "lazy"),
                        default="standard")
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--output", required=True)
    parser.add_argument("--idle-seconds", type=float, default=1.0)
    parser.add_argument("--touch-mib", type=float, default=4.0)
    parser.add_argument("--socket", default=None,
                        help="optional private socket path (must be under "
                             "the private root; refused otherwise)")
    parser.add_argument("--keep-private", action="store_true",
                        help="keep the private fixture root after the run")
    parser.add_argument("--baseline", default=None,
                        help="prior private report for a paired comparison")
    args = parser.parse_args(argv)
    if args.samples < 1:
        parser.error("--samples must be >= 1")
    output = Path(args.output)
    private_root = None
    try:
        check_isolation(output=output)
        private_root = make_private_root()
        if args.socket:
            check_isolation(private_root=private_root,
                            socket_path=args.socket)
        spec = FIXTURE_SPECS[args.fixture]
        if args.mode == "lazy":
            # Unsupported until the M4-M5 gate: no measurement, no
            # simulation, and never a success exit.
            report = unavailable_report(
                args.fixture, args.mode, args.samples, args.seed,
                args.idle_seconds, args.touch_mib,
                "lazy mode is unsupported until the M4-M5 gate; "
                "no measurement taken",
                status="unsupported")
            _write_report(output, report)
            print("bench-memory: lazy mode unsupported until M4-M5 gate",
                  file=sys.stderr)
            return 2
        headroom = read_meminfo().get("mem_available_kib")
        needed_kib = int(args.touch_mib * 1024) * (
            spec["panes"] * spec["node_tools_per_pane"] + spec["python_tools"])
        if headroom is not None and needed_kib > headroom // 4:
            report = unavailable_report(
                args.fixture, args.mode, args.samples, args.seed,
                args.idle_seconds, args.touch_mib,
                "insufficient test-runner headroom for fixture")
            _write_report(output, report)
            return 0
        try:
            node_fix = setup_node_fixture(private_root / "node")
            py_fix = None
            if spec["python_tools"]:
                py_fix = setup_python_fixture(private_root / "python")
                if args.mode == "standard":
                    _warm_python(py_fix, private_root)
            samples = []
            for _ in range(args.samples):
                for _cycle in range(spec["cycles"] if args.fixture == "churn"
                                    else 1):
                    samples.append(run_one_sample(
                        private_root, node_fix, py_fix, spec, args.mode,
                        args.seed, args.touch_mib, args.idle_seconds))
        except Exception:
            report = unavailable_report(
                args.fixture, args.mode, args.samples, args.seed,
                args.idle_seconds, args.touch_mib,
                "fixture execution failed", status="error")
            _write_report(output, report)
            print("bench-memory: fixture execution failed", file=sys.stderr)
            return 1
        report = build_report(args.fixture, args.mode, args.samples,
                              args.seed, args.idle_seconds, args.touch_mib,
                              samples, host_sample())
        if args.baseline:
            report["comparison"] = compare_reports(
                _load_baseline(args.baseline), report)
        _write_report(output, report)
        expected_exits = sum(s["tool_roots"] for s in samples)
        ok = (report["live_targets_after"] == 0
              and report["clean_exits"] == expected_exits
              and report["matched_task_usable"])
        return 0 if ok else 1
    except IsolationError as exc:
        print(f"bench-memory: {exc}", file=sys.stderr)
        return 2
    finally:
        if private_root is not None and not args.keep_private:
            _remove_private(private_root)


def _warm_python(py_fix, private_root):
    """First uv tool run installs into the private tool dir; do it serially."""
    client = StdioClient(py_fix.wrapper_argv(), cwd=private_root,
                         env=private_env(private_root)).spawn()
    try:
        client.initialize()
        client.list_tools()
    finally:
        client.close_stdin()
        try:
            client.wait(timeout=15)
        except Exception:
            client.kill()


def _write_report(output: Path, report):
    check_isolation(output=output)
    atomic_write_text(output, json.dumps(report, indent=2) + "\n")


def _remove_private(private_root: Path):
    import shutil
    shutil.rmtree(private_root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
