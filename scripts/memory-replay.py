#!/usr/bin/env python3
"""Replay the memory crashes of December 2026 in a box they can't get out of.

    python3 scripts/memory-replay.py --amber target/release/amber --shape 1 --output report.json

Everything runs in one systemd slice with its own memory limit: a private
daemon with two panes, a stand-in desktop that must keep ticking, and the load
outside Amber. Free memory, as the daemon sees it, is calculated from that box.
The live daemon and its files are never touched.

Shape 1: an agent starts 20 workers that want twice what its pane may use.
Shape 2: half of the box is already in use outside Amber, and the pane may use
more than what is left.

What killed the desktop in December was systemd-oomd, reacting to the stall. It
only watches the whole login session here, so the replay plays its part inside
the box, by the same rules and with times scaled like the box.

Exit code: 0 all checks passed, 1 a check failed, 2 the replay could not run.
"""

import argparse
import contextlib
import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from collections import namedtuple
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import amber_memory_fixture as fixture  # noqa: E402

SLICE = "amber-replay.slice"
PANE = "amber-1-1-0-guilty"
OTHER_PANE = "amber-1-1-1-other"
WORKER = "replay-worker"
WORKERS = 20
MARKER = "replay-marker-printed-before-the-crash"

MIB = 1 << 20
GIB = 1 << 30
MAX_GAP_S = 0.5
MAX_PAUSE_S = 1.0
NEEDED_MIB = 10_000
RUN_LIMIT_S = 90
# systemd-oomd acts after 20 s above 50% and then waits 15 s. The box is about a
# fifth of the machine that crashed.
OOMD_LIMIT = 50.0
OOMD_SECONDS = 4.0
OOMD_PAUSE = 3.0
# The real machine is left alone. The stall counts towards the user's login
# session too, and systemd-oomd would kill one of its apps after 20 s above 50%.
HOST_MIN_MIB = 3_000
HOST_MAX_PRESSURE = 45.0
HOST_MAX_PRESSURE_S = 6
HOST_CALM_PRESSURE = 5.0

DESKTOP = r"""
import os, time
memory = bytearray(os.urandom(1 << 20) * 200)
while True:
    memory[::4096] = memory[::4096]
    print(time.monotonic(), flush=True)
    time.sleep(0.05)
"""

LOAD = r"""
import os, sys, time
memory = [os.urandom(1 << 20) * 16 for _ in range(int(sys.argv[1]) // 16)]
open(sys.argv[2], "w").close()
time.sleep(600)
"""

# Grows at the same pace whatever its size, touches what it holds as a busy
# program does, and ends by itself.
WORKER_CODE = r"""
import os, sys, time
want_mib, end = int(sys.argv[1]), time.monotonic() + 15
memory = []
while len(memory) * 8 < want_mib:
    memory.append(bytearray(os.urandom(1 << 20) * 8))
    for part in memory:
        part[::4096] = part[::4096]
    time.sleep(0.25)
while time.monotonic() < end:
    for part in memory:
        part[::4096] = part[::4096]
    time.sleep(0.25)
"""

# What the agent runs: one command that starts all the workers, like a test
# runner.
JOB_CODE = r"""
import json, pathlib, subprocess, sys
program, script, mib, count, ended = sys.argv[1:]
workers = [subprocess.Popen([program, "-I", script, mib], stderr=subprocess.DEVNULL)
           for _ in range(int(count))]
pathlib.Path(ended).write_text(json.dumps([worker.wait() for worker in workers]))
"""

# Bigger than any worker, so that nothing but Amber's mark keeps Linux from
# picking it.
AGENT = r"""#!{python} -I
import json, os, pathlib, subprocess, sys, time, uuid
root = pathlib.Path({root!r})
memory = bytearray(os.urandom(1 << 20) * {agent_mib})
args = sys.argv[1:]
conversation = args[args.index("--resume") + 1] if "--resume" in args else str(uuid.uuid4())
with open(root / "conversations", "a") as log:
    log.write(conversation + "\n")
event = {{"hook_event_name": "SessionStart", "session_id": conversation, "cwd": os.getcwd()}}
subprocess.run([{amber!r}, "hook"], input=json.dumps(event), text=True, stdout=subprocess.DEVNULL)
print({marker!r}, flush=True)
(root / "ready").touch()
job = None
while True:
    if (root / "go").exists():
        (root / "go").unlink()
        program = root / {worker!r}
        job = subprocess.Popen([program, "-I", root / "job.py", program, root / "worker.py",
                                {worker_mib!r}, {workers!r}, root / "ended"])
    if job:
        job.poll()
    if (root / "ping").exists():
        (root / "ping").rename(root / "pong")
    time.sleep(0.05)
"""


# --------------------------------------------------------------------------
# Scoring
# --------------------------------------------------------------------------

def longest_gap(ticks, until):
    """Seconds the desktop stood still, counting the time after its last tick."""
    if not ticks:
        return float("inf")
    return max(b - a for a, b in zip(ticks, [*ticks[1:], until]))


def pause_latency(samples):
    if samples["low_at"] is None or samples["frozen_at"] is None:
        return float("inf")
    return samples["frozen_at"] - samples["low_at"]


def evaluate(samples):
    paused = samples["shape"] == 2
    kind = "paused" if paused else "job-killed"
    events = samples["events"]
    checks = {
        "desktop_gap_ms":
            longest_gap(samples["desktop_ticks"], samples["watched_until"]) <= MAX_GAP_S,
        "outside_kills": not samples["outside_lost"],
        "agent_survived":
            samples["agent_answers"] and len(set(samples["conversations"])) == 1,
        "scrollback_kept": samples["marker_in_scrollback"],
        "report_correct":
            any(event["kind"] == kind for event in events)
            and all(event["name"] == PANE for event in events)
            and all((event["job"] or {}).get("label") == WORKER
                    for event in events if event["kind"] == kind),
    }
    if paused:
        checks["pause_latency_ms"] = pause_latency(samples) < MAX_PAUSE_S
    return checks


# --------------------------------------------------------------------------
# The part of systemd-oomd
# --------------------------------------------------------------------------

Group = namedtuple("Group", "path mark scanned memory")


def oomd_choice(groups):
    """Which group goes: the one Linux had to search most for memory. One marked
    "avoid" only when there is no other, one marked "omit" never."""
    candidates = [group for group in groups
                  if group.mark != "omit" and (group.scanned or group.memory)]
    return max(candidates, default=None,
               key=lambda group: (group.mark != "avoid", group.scanned, group.memory))


class PressureJudge:
    def __init__(self, limit=OOMD_LIMIT, seconds=OOMD_SECONDS, pause=OOMD_PAUSE):
        self.limit, self.seconds, self.pause = limit, seconds, pause
        self.high_since = None
        self.quiet_until = float("-inf")

    def acts(self, now, full):
        if full <= self.limit:
            self.high_since = None
            return False
        if self.high_since is None:
            self.high_since = now
        if now < self.quiet_until or now - self.high_since < self.seconds:
            return False
        self.quiet_until = now + self.pause
        return True


def oomd_mark(path):
    for mark in ("omit", "avoid"):
        with contextlib.suppress(OSError):
            if os.getxattr(path, f"user.oomd_{mark}") == b"1":
                return mark
    return None


# --------------------------------------------------------------------------
# Guards and small parts
# --------------------------------------------------------------------------

class CannotRun(RuntimeError):
    pass


def refusal(available_mib, needed_mib):
    if available_mib >= needed_mib:
        return None
    return f"only {available_mib} MiB free, {needed_mib} MiB needed"


def check_private(root, socket_path):
    fixture.check_isolation(private_root=root, socket_path=socket_path, state_root=root)


def stat_values(text):
    return {key: int(value) for key, value in (line.split() for line in text.splitlines())}


def used_kib(memory_stat):
    """What a group holds that Linux couldn't simply drop."""
    values = stat_values(memory_stat)
    return sum(values[key] for key in ("anon", "shmem", "kernel")) // 1024


def meminfo(total_kib, used):
    """Always the same length, so that it can be rewritten in place."""
    free = max(0, total_kib - used)
    return f"MemTotal: {total_kib:>14} kB\nMemAvailable: {free:>10} kB\n"


def control_frame(message):
    body = b"\0" + json.dumps(message).encode()
    return len(body).to_bytes(4, "big") + body


class FrameReader:
    """The control messages in a stream from the daemon."""

    def __init__(self):
        self.buffer = b""

    def feed(self, chunk):
        self.buffer += chunk
        messages = []
        while len(self.buffer) >= 4:
            end = 4 + int.from_bytes(self.buffer[:4], "big")
            if len(self.buffer) < end:
                break
            body, self.buffer = self.buffer[4:end], self.buffer[end:]
            if body[:1] == b"\0":
                messages.append(json.loads(body[1:]))
        return messages


def host_available_mib():
    text = Path("/proc/meminfo").read_text()
    return int(text.split("MemAvailable:")[1].split()[0]) // 1024


def stalled(group):
    """Share of the last 10 s in which nothing in the group could run."""
    return float((group / "memory.pressure").read_text().split("full avg10=")[1].split()[0])


def session_stalled():
    uid = os.getuid()
    return stalled(Path(f"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"))


def wait_for(what, ready, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = ready()
        if value:
            return value
        time.sleep(0.02)
    raise CannotRun(f"timed out: {what}")


def systemctl(*args):
    return subprocess.run(["systemctl", "--user", *args], capture_output=True, text=True)


# --------------------------------------------------------------------------
# The replay
# --------------------------------------------------------------------------

class Replay:
    def __init__(self, options, root):
        self.options = options
        self.root = root
        self.socket = root / "d.sock"
        self.home = root / "home"
        self.box = None
        self.ticks = []
        self.events = []
        # What the app shows for a paused pane: its biggest job.
        self.shown = {}
        self.low_at = None
        self.frozen_at = None
        self.peak_kib = 0
        self.gave_up = None
        self.cut_short = False
        self.host_pressure = 0.0
        self.box_pressure = 0.0
        self.oomd_killed = []
        self.stopping = threading.Event()

    # -- set-up ------------------------------------------------------------

    def open_box(self):
        box = int(self.options.box_gb * GIB)
        # A transient slice leaves no unit file behind.
        subprocess.run(
            ["busctl", "--user", "--quiet", "call", "org.freedesktop.systemd1",
             "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager",
             "StartTransientUnit", "ssa(sv)a(sa(sv))", SLICE, "fail", "2",
             "MemoryMax", "t", str(box), "MemorySwapMax", "t", str(512 * MIB), "0"],
            check=True)

        def started():
            group = systemctl("show", SLICE, "--property=ControlGroup", "--value").stdout.strip()
            path = Path("/sys/fs/cgroup") / group.lstrip("/")
            return group and (path / "memory.max").exists() and path

        self.box = wait_for("the slice", started, 5)
        if (self.box / "memory.max").read_text().strip() != str(box):
            raise CannotRun("the slice has no memory limit")

    def start_unit(self, name, command, *properties, **popen):
        argv = ["systemd-run", "--user", "--quiet", "--collect", f"--unit=amber-replay-{name}",
                f"--slice={SLICE}", *properties, *map(str, command)]
        if popen:
            return subprocess.Popen(argv, **popen)
        return subprocess.run(argv, check=True, capture_output=True)

    def python(self, name, code):
        """Run `code` under its own process name."""
        link = self.root / name
        link.symlink_to(os.path.realpath(sys.executable))
        script = self.root / f"{name}.py"
        script.write_text(code)
        return [link, "-I", script]

    def start_desktop(self):
        self.desktop = self.start_unit("desktop", self.python("replay-desktop", DESKTOP), "--pipe",
                                       stdout=subprocess.PIPE, text=True)

        def read():
            for line in self.desktop.stdout:
                self.ticks.append(float(line))

        threading.Thread(target=read, daemon=True).start()

    def write_config(self):
        opt = self.options
        lines = [f'claude_path = "{self.home / "claude"}"', "snapshot_interval_secs = 10",
                 "scrollback_bytes = 1048576", "[memory]"]
        lines += [f"{'session_high_mb' if opt.baseline else 'pane_max_mb'} = {opt.pane_mb}"]
        (self.root / "config.toml").write_text("\n".join(lines) + "\n")

    def write_agent(self):
        opt = self.options
        wanted = 2 * opt.pane_mb if opt.shape == 1 else opt.box_gb * 1024 / 2
        worker_mib = int(wanted / WORKERS)
        self.python(WORKER, "")
        (self.root / "worker.py").write_text(WORKER_CODE)
        (self.root / "job.py").write_text(JOB_CODE)
        agent = self.home / "claude"
        agent.write_text(AGENT.format(
            python=os.path.realpath(sys.executable), root=str(self.root), amber=str(opt.amber),
            agent_mib=worker_mib + 48, worker=WORKER, worker_mib=str(worker_mib),
            workers=str(WORKERS), marker=MARKER))
        agent.chmod(0o755)

    def write_meminfo(self):
        used = used_kib((self.box / "memory.stat").read_text())
        self.peak_kib = max(self.peak_kib, used)
        total = int(self.options.box_gb * MIB)
        with open(self.root / "meminfo", "r+" if (self.root / "meminfo").exists() else "w") as out:
            out.write(meminfo(total, used))
        return (total - used) * 100 < total * 8

    def amber(self, *args):
        env = {**fixture.private_env(self.home), "SHELL": "/bin/bash"}
        return subprocess.run([self.options.amber, *map(str, args), "--socket", self.socket],
                              env=env, check=True, capture_output=True, text=True, timeout=10)

    def start_daemon(self):
        fake = [] if self.options.baseline else ["--meminfo", self.root / "meminfo"]
        self.start_unit(
            "daemon",
            ["/usr/bin/env", "-u", "CODEX_HOME", f"HOME={self.home}", "SHELL=/bin/bash",
             self.options.amber, "daemon", "--root", self.root, "--socket", self.socket, *fake],
            "--property=Delegate=cpu memory", "--property=TimeoutStopSec=5")
        self.link = wait_for("the daemon", self.connect, 8)

    def create_pane(self, name, kind):
        service = self.box / "amber-replay-daemon.service"
        before = set(service.glob("session-*/workload"))
        self.amber("create", "--cwd", self.home, "--kind", kind, name)
        return wait_for(f"pane {kind}", lambda: set(service.glob("session-*/workload")) - before,
                        5).pop()

    def connect(self):
        link = socket.socket(socket.AF_UNIX)
        try:
            link.connect(str(self.socket))
            return link
        except OSError:
            link.close()
            return None

    def listen(self):
        """Collect the daemon's own reports. An older daemon sends none."""
        link = self.link
        link.sendall(control_frame({"WatchMemoryGuard": {"version": 1}}))

        def read():
            reader = FrameReader()
            with contextlib.suppress(OSError):
                while chunk := link.recv(65536):
                    for message in reader.feed(chunk):
                        if not isinstance(message, dict):
                            continue
                        if "MemoryGuard" in message:
                            self.events.append(message["MemoryGuard"])
                        for pane in message.get("Sessions", {}).get("sessions", []):
                            if pane.get("paused"):
                                self.shown[pane["name"]] = pane["paused"]["biggest"]

        threading.Thread(target=read, daemon=True).start()

    # -- while it runs -----------------------------------------------------

    def watch(self):
        """Keep the free-memory file current and time the pause."""
        frozen = self.workload / "cgroup.freeze"
        turn = 0
        while not self.stopping.wait(0.01):
            with contextlib.suppress(OSError):
                if turn % 5 == 0 and self.write_meminfo() and self.low_at is None:
                    self.low_at = time.monotonic()
                if self.frozen_at is None and frozen.read_text().strip() == "1":
                    self.frozen_at = time.monotonic()
            turn += 1

    def play_oomd(self):
        judge = PressureJudge()
        scanned = {}
        while not self.stopping.wait(0.25):
            groups = []
            for path in self.box.rglob("*/"):
                with contextlib.suppress(OSError):
                    if any(path.glob("*/")):
                        continue
                    before = scanned.get(path)
                    scanned[path] = stat_values((path / "memory.stat").read_text())["pgscan"]
                    groups.append(Group(path, oomd_mark(path),
                                        scanned[path] - (before or scanned[path]),
                                        int((path / "memory.current").read_text())))
            full = stalled(self.box)
            self.box_pressure = max(self.box_pressure, full)
            if judge.acts(time.monotonic(), full) and (group := oomd_choice(groups)):
                self.oomd_killed.append(self.name_of(group.path))
                (group.path / "cgroup.kill").write_text("1")

    def name_of(self, group):
        if group == self.workload or self.workload in group.parents:
            return "the pane"
        return Path(group.relative_to(self.box).parts[0]).stem.removeprefix("amber-replay-")

    def guard_host(self):
        high_since = None
        while not self.stopping.wait(0.2):
            if host_available_mib() < HOST_MIN_MIB:
                self.gave_up = "the real machine ran short of memory"
                self.kill_box()
                return
            full = session_stalled()
            self.host_pressure = max(self.host_pressure, full)
            if full <= HOST_MAX_PRESSURE:
                high_since = None
                continue
            high_since = high_since or time.monotonic()
            if time.monotonic() > high_since + HOST_MAX_PRESSURE_S:
                self.cut_short = True
                self.kill_workers()
                return

    def processes_outside_the_pane(self):
        """Everything that must still be there afterwards."""
        found = {}
        for group in self.box.rglob("cgroup.procs"):
            if self.workload in group.parents:
                continue
            for pid in map(int, group.read_text().split()):
                found[pid, fixture.process_start_time(pid)] = self.name_of(group.parent)
        return found

    def run(self):
        opt = self.options
        self.home.mkdir()
        self.open_box()
        self.write_meminfo()
        self.write_config()
        self.write_agent()
        self.start_desktop()
        self.start_daemon()
        self.listen()
        self.create_pane(OTHER_PANE, "shell")
        self.workload = self.create_pane(PANE, "claude")
        wait_for("the agent", (self.root / "ready").exists, 10)
        for target in (self.watch, self.play_oomd, self.guard_host):
            threading.Thread(target=target, daemon=True).start()
        if opt.shape == 2:
            if not opt.baseline:
                self.amber("limit", PANE, "4G")
            outside = int(opt.box_gb * 1024 / 2)
            load = self.python("replay-load", LOAD)
            self.start_unit("load", [*load, outside, self.root / "loaded"])
            wait_for("the load", (self.root / "loaded").exists, 20)
        wait_for("the desktop", lambda: self.ticks, 5)
        # Short-lived helpers of the daemon don't count.
        first = self.processes_outside_the_pane()
        time.sleep(1)
        watched = {key: unit for key, unit in self.processes_outside_the_pane().items()
                   if key in first}

        started = time.monotonic()
        (self.root / "go").touch()
        ended = (self.root / "ended").exists
        lost = set()
        load_running = opt.shape == 2
        while (time.monotonic() < started + 45 and not ended()
               and not self.gave_up and not self.cut_short):
            lost |= {key for key in watched if not fixture.identity_alive(*key)}
            if load_running and self.frozen_at and time.monotonic() > self.frozen_at + 3:
                self.link.sendall(control_frame("ListSessionsDetailed"))
                # The other app is closed, so there is room again and the pane
                # has to go on by itself.
                load_running = False
                watched = {key: unit for key, unit in watched.items()
                           if not unit.startswith("load")}
                systemctl("stop", "amber-replay-load")
            time.sleep(0.05)
        lost |= {key for key in watched if not fixture.identity_alive(*key)}
        until = time.monotonic()
        if self.gave_up:
            raise CannotRun(self.gave_up)

        (self.root / "ping").touch()
        with contextlib.suppress(CannotRun):
            wait_for("the agent's answer", (self.root / "pong").exists, 8)
        with contextlib.suppress(subprocess.SubprocessError):
            self.amber("ctl", "snapshot-now")
        scrollback = self.root / "scrollback" / f"{PANE}.bin"
        kept = scrollback.exists() and MARKER.encode() in scrollback.read_bytes()
        codes = json.loads((self.root / "ended").read_text()) if ended() else None
        return {
            "shape": opt.shape,
            "desktop_ticks": [tick for tick in self.ticks if started <= tick <= until],
            "watched_until": until,
            "outside_lost": sorted({watched.get(key) or first[key] for key in lost}),
            "agent_answers": (self.root / "pong").exists(),
            "conversations": (self.root / "conversations").read_text().split(),
            "marker_in_scrollback": kept,
            "low_at": self.low_at,
            "frozen_at": self.frozen_at,
            "events": [{"kind": event["kind"], "name": event["name"],
                        "job": event["job"] or self.shown.get(event["name"]),
                        "limit_kb": event["limit_kb"]} for event in self.events],
            "seconds": round(until - started, 1),
            "workers_killed": None if codes is None else sum(code != 0 for code in codes),
        }

    # -- the end -----------------------------------------------------------

    def kill_box(self):
        with contextlib.suppress(OSError):
            (self.box / "cgroup.kill").write_text("1")

    def kill_workers(self):
        for pid in map(int, (self.workload / "cgroup.procs").read_text().split()):
            with contextlib.suppress(OSError):
                if Path(f"/proc/{pid}/comm").read_text().strip() == WORKER:
                    os.kill(pid, signal.SIGKILL)

    def close(self):
        self.stopping.set()
        if self.box:
            self.kill_box()
        units = [f"amber-replay-{name}.service" for name in ("desktop", "load", "daemon")]
        systemctl("stop", *units, SLICE)
        systemctl("reset-failed", *units, SLICE)


def figures(samples, replay):
    def ms(seconds):
        return None if seconds == float("inf") else round(seconds * 1000)

    return {
        "desktop_gap_ms": ms(longest_gap(samples["desktop_ticks"], samples["watched_until"])),
        "pause_latency_ms": ms(pause_latency(samples)) if samples["shape"] == 2 else None,
        "outside_lost": samples["outside_lost"],
        "agent_launches": len(samples["conversations"]),
        "workers_killed": samples["workers_killed"],
        "seconds": samples["seconds"],
        "peak_mib": replay.peak_kib // 1024,
        # Stopped before systemd-oomd could kill something on the real machine.
        "cut_short": replay.cut_short,
        "stalled_percent": replay.box_pressure,
        "session_stalled_percent": replay.host_pressure,
        "oomd_killed": replay.oomd_killed,
        "events": samples["events"],
    }


def out_of_time(*_):
    raise CannotRun("the replay took too long")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--amber", type=Path, required=True)
    parser.add_argument("--shape", type=int, choices=(1, 2), required=True)
    parser.add_argument("--baseline", action="store_true",
                        help="the binary predates pane limits: use the old soft limit")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--box-gb", type=float, default=6)
    parser.add_argument("--pane-mb", type=int, default=1536)
    options = parser.parse_args()
    options.amber = options.amber.resolve(strict=True)

    root = Path(tempfile.mkdtemp(prefix="amber-replay-", dir="/tmp"))
    replay = Replay(options, root)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(2))
    signal.signal(signal.SIGALRM, out_of_time)
    try:
        needed = NEEDED_MIB + int(max(0, options.box_gb - 6) * 1024)
        if busy := refusal(host_available_mib(), needed):
            raise CannotRun(busy)
        check_private(root, replay.socket)
        fixture.check_isolation(output=options.output)
        if systemctl("is-active", SLICE).stdout.strip() == "active":
            raise CannotRun("another replay is running")
        wait_for("the last stall to fade", lambda: session_stalled() < HOST_CALM_PRESSURE, 60)
        signal.alarm(RUN_LIMIT_S)
        samples = replay.run()
    except Exception as error:  # Exit code 1 has to mean that a check failed.
        print(f"replay could not run: {type(error).__name__}: {error}", file=sys.stderr)
        return 2
    finally:
        signal.alarm(0)
        replay.close()
        shutil.rmtree(root, ignore_errors=True)

    checks = evaluate(samples)
    report = {
        "shape": options.shape,
        "baseline": options.baseline,
        "amber_sha256": hashlib.sha256(options.amber.read_bytes()).hexdigest(),
        "box_gb": options.box_gb,
        "pane_mb": options.pane_mb,
        "passed": all(checks.values()),
        "checks": checks,
        "figures": figures(samples, replay),
    }
    fixture.atomic_write_text(options.output, json.dumps(report, indent=2) + "\n")
    for name, passed in checks.items():
        print("ok  " if passed else "FAIL", name)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
