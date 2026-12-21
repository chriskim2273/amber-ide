#!/usr/bin/env python3
"""Amber B0 private reproducible benchmark harness.

Drives a real `amber` daemon binary against synthetic shell panes in a
fully isolated home/state/runtime root: fresh short unix socket, fake
login shell, fake agent PATH, scrubbed environment (no credentials, no
user bus, no proxies), daemon in its own process group. Measures real
stages (echo, paste, search, attach, hooks, snapshot, restore) and
writes a redacted aggregate JSON report. Refuses the login daemon
socket and any real-home configuration before spawning anything.

Unsupported platforms (non-unix) and missing binaries are rejected
explicitly with exit code 2; nothing falls back to default socket
resolution.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import random
import select
import shlex
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

SCHEMA = 1
CASES = ("echo", "paste", "search", "attach", "restore", "hooks", "snapshot")
FULL_HISTORY_BYTES = 2 * 1024 * 1024
PASTE_BYTES = 64 * 1024
UNIX_SOCKET_MAX = 100  # keep clear of the ~108-byte sun_path limit
# Per-pane wire tail retained by a ProtoClient. Histories can be 2 MiB per
# pane and a run touches every pane; retaining all of them would hold the
# whole scrollback corpus in the harness. Marks are absolute offsets, so
# predicates search only bytes received since their mark.
RETAIN_PER_PANE = 256 * 1024
# AgentHook ack deadline used for the late-ack count (the hook CLI waits
# 2 s for its SnapshotOk/Error reply; later acks are deadline misses).
HOOK_DEADLINE_MS = 2000.0
# Fast VmRSS sampling cadence for the short search-query window. The
# run-wide sampler ticks every 50 ms, which can step over a ~25 ms
# early-hit query entirely; the search sampler ticks at 2 ms instead.
SEARCH_RSS_INTERVAL_MS = 2.0
SEARCH_RSS_INTERVAL_S = SEARCH_RSS_INTERVAL_MS / 1000.0


class SafetyError(RuntimeError):
    """Raised before spawn when isolation cannot be proven."""


class BenchError(RuntimeError):
    """Raised for benchmark execution failures (timeouts, dead daemon)."""


# --------------------------------------------------------------------------
# Isolation: path rules mirroring crates/amber/src/platform.rs
# --------------------------------------------------------------------------

def real_home() -> Path:
    return Path.home().resolve()


def default_login_socket(home: Path | None = None,
                         xdg_runtime: str | None = None,
                         xdg_state: str | None = None) -> Path:
    """The socket the user's login daemon would use (platform.rs rules)."""
    home = home or real_home()
    if xdg_runtime:
        return Path(xdg_runtime) / "amber-ide" / "amberd.sock"
    if xdg_state:
        root = Path(xdg_state) / "amber-ide"
    else:
        root = home / ".local" / "state" / "amber-ide"
    return root / "amberd.sock"


def default_state_root(home: Path | None = None,
                       xdg_state: str | None = None) -> Path:
    home = home or real_home()
    if xdg_state:
        return Path(xdg_state) / "amber-ide"
    return home / ".local" / "state" / "amber-ide"


def _is_within(path: Path, root: Path) -> bool:
    try:
        path.resolve().relative_to(root.resolve())
        return True
    except ValueError:
        return False


def validate_isolation(env: dict, bench_root: Path, sock: Path,
                       home: Path | None = None,
                       xdg_runtime: str | None = None,
                       xdg_state: str | None = None) -> None:
    """Refuse anything that could reach the login daemon or real config."""
    home = home or real_home()
    bench_root = bench_root.resolve()
    login_sock = default_login_socket(home, xdg_runtime, xdg_state).resolve()
    real_state = default_state_root(home, xdg_state).resolve()

    if sock.resolve() == login_sock:
        raise SafetyError(f"refusing login daemon socket: {sock}")
    if _is_within(sock, real_state) or _is_within(sock, home / ".local" / "state"):
        raise SafetyError(f"socket inside real state dir: {sock}")
    if not _is_within(sock, bench_root):
        raise SafetyError(f"socket outside private bench root: {sock}")
    if len(str(sock)) > UNIX_SOCKET_MAX:
        raise SafetyError(f"socket path too long for unix domain: {sock}")

    env_home = Path(env.get("HOME", "")).resolve()
    if env_home == home:
        raise SafetyError("refusing real HOME for benchmark daemon")
    if not _is_within(env_home, bench_root):
        raise SafetyError(f"HOME outside private bench root: {env_home}")
    for key in ("XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                "XDG_RUNTIME_DIR", "CODEX_HOME"):
        val = env.get(key, "")
        if not val or not _is_within(Path(val), bench_root):
            raise SafetyError(f"{key} must be inside private bench root: {val}")
        if _is_within(Path(val), real_state):
            raise SafetyError(f"{key} inside real state dir: {val}")
    shell = Path(env.get("SHELL", ""))
    if not shell.is_absolute() or not _is_within(shell, bench_root):
        raise SafetyError(f"SHELL must be the private fake shell: {shell}")


def assert_private_socket(sock: Path, bench_root: Path,
                          daemon_pid: int | None = None,
                          started_at: float | None = None) -> dict:
    """Prove the socket at `sock` is ours before any command is sent."""
    bench_root = bench_root.resolve()
    if not _is_within(sock, bench_root):
        raise SafetyError(f"socket outside private bench root: {sock}")
    st = sock.stat()  # FileNotFoundError propagates as a readiness failure
    if not stat.S_ISSOCK(st.st_mode):
        raise SafetyError(f"socket path is not a socket: {sock}")
    if st.st_uid != os.getuid():
        raise SafetyError(f"socket owned by uid {st.st_uid}, expected {os.getuid()}")
    if started_at is not None and st.st_mtime < started_at - 1.0:
        raise SafetyError("socket predates the spawned daemon")
    info = {"path": str(sock), "inode": st.st_ino, "uid": st.st_uid,
            "mtime": st.st_mtime}
    if daemon_pid is not None:
        info["daemon_pid"] = daemon_pid
    return info


def allocate_bench_root(parent_arg: str | None,
                        home: Path | None = None) -> tuple[Path, tuple[int, int]]:
    """Create the bench root as a fresh mode-700 mkdtemp child.

    `--workdir` names a *parent* directory only. The bench root is always
    a brand-new child created here, so pre-existing trees under the parent
    are never used as the root and never removed. Returns the child path
    plus its (st_dev, st_ino) identity for verified cleanup.
    """
    home = (home or real_home()).resolve()
    if parent_arg is None:
        parent = Path(tempfile.gettempdir()).resolve()
    else:
        raw = Path(parent_arg)
        if not raw.is_absolute():
            raise SafetyError(f"--workdir parent must be absolute: {raw}")
        if raw.is_symlink():
            raise SafetyError(f"--workdir parent must not be a symlink: {raw}")
        parent = raw.resolve()
        real_state = default_state_root(home).resolve()
        if parent == home:
            raise SafetyError("--workdir parent must not be the real HOME")
        if _is_within(parent, real_state) or _is_within(
                parent, home / ".local" / "state"):
            raise SafetyError(
                f"--workdir parent inside real state dir: {parent}")
    if not parent.is_dir():
        raise SafetyError(f"--workdir parent is not an existing directory: {parent}")
    child = Path(tempfile.mkdtemp(prefix="amber-bench-", dir=str(parent)))
    os.chmod(child, 0o700)
    st = child.lstat()
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise SafetyError(f"fresh bench root is not a plain directory: {child}")
    return child.resolve(), (st.st_dev, st.st_ino)


def remove_owned_root(root: Path, identity: tuple[int, int]) -> bool:
    """Remove only the exact directory allocate_bench_root created.

    A root that was replaced (symlink swap, recreation) or whose identity
    no longer matches is refused, never recursively deleted.
    """
    try:
        st = root.lstat()
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode) \
            or (st.st_dev, st.st_ino) != identity:
        raise SafetyError(f"refusing to remove unverified bench root: {root}")
    shutil.rmtree(root)
    return True


def write_report_atomic(out: Path, report: dict) -> None:
    """Write the JSON report via an exclusively created temp sibling.

    A pre-planted temp path (including a symlink) is refused via O_EXCL
    instead of being followed or overwritten.
    """
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL \
        | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp, flags, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(json.dumps(report, indent=2, sort_keys=True) + "\n")
        os.replace(tmp, out)
    except BaseException:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def scrub_env(bench_root: Path, sock: Path, fake_shell: Path,
              fakebin: Path) -> dict:
    """Build the daemon/client environment from an allowlist only.

    Nothing is inherited: no credentials, tokens, proxies, user bus or
    agent config pointers can leak into the private daemon.
    """
    root = bench_root.resolve()
    home = root / "home"
    env = {
        "HOME": str(home),
        "XDG_STATE_HOME": str(root / "state-home"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_RUNTIME_DIR": str(root / "r"),
        "XDG_DATA_HOME": str(root / "data"),
        "CODEX_HOME": str(home / ".codex"),
        "CLAUDE_CONFIG_DIR": str(home / ".claude"),
        "SHELL": str(fake_shell),
        "PATH": os.pathsep.join([str(fakebin), "/usr/bin", "/bin"]),
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "TMPDIR": str(root / "tmp"),
        "AMBER_SOCK": str(sock),
        "AMBER_SOCKET": str(sock),
        "AMBER_STATE_DIR": str(root / "state"),
        "NO_COLOR": "1",
    }
    return env


def make_layout(bench_root: Path, amber_bin: Path) -> dict:
    """Create the private directory layout and fake shell/agents."""
    root = bench_root.resolve()
    dirs = {
        "home": root / "home",
        "state": root / "state",            # daemon --root
        "state_home": root / "state-home",  # XDG_STATE_HOME (unused w/ --root)
        "cache": root / "cache",
        "data": root / "data",
        "runtime": root / "r",
        "tmp": root / "tmp",
        "fixture": root / "fixture",
        "fakebin": root / "fakebin",
    }
    for d in dirs.values():
        d.mkdir(parents=True, exist_ok=True, mode=0o700)
    (dirs["home"] / ".config").mkdir(exist_ok=True, mode=0o700)
    (dirs["home"] / ".codex").mkdir(exist_ok=True, mode=0o700)
    (dirs["home"] / ".claude").mkdir(exist_ok=True, mode=0o700)

    fake_shell = dirs["fakebin"] / "fake-shell"
    fake_shell.write_text(
        "#!/bin/sh\n# Private benchmark login shell: plain sh, private HOME.\n"
        "exec /bin/sh\n", encoding="utf-8")
    fake_shell.chmod(0o755)

    # Fake agent executables: record nothing, never touch the network.
    # Shell panes never invoke them; they exist so PATH resolution inside
    # the private daemon stays hermetic if a supervisor probes them.
    stub = ("#!/bin/sh\n"
            "# synthetic benchmark agent stub\n"
            "case \"$1\" in --version|version) echo 'bench-stub 0.0';; esac\n"
            "exit 0\n")
    for name in ("claude", "codex", "grok", "opencode", "hermes", "pi", "muse"):
        p = dirs["fakebin"] / name
        p.write_text(stub, encoding="utf-8")
        p.chmod(0o755)

    sock = dirs["runtime"] / "s.sock"
    env = scrub_env(root, sock, fake_shell, dirs["fakebin"])
    validate_isolation(env, root, sock)
    return {"root": root, "dirs": dirs, "socket": sock, "env": env,
            "fake_shell": fake_shell, "state_root": dirs["state"],
            "amber_bin": amber_bin.resolve()}


# --------------------------------------------------------------------------
# Owned-process bookkeeping: cleanup only ever touches our own children
# --------------------------------------------------------------------------

def _proc_start_ticks(pid: int) -> int | None:
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        # comm may contain spaces/parens; fields after the last ')' are stable.
        rest = text[text.rindex(")") + 2:].split()
        return int(rest[19])  # starttime is field 22 overall
    except (OSError, IndexError, ValueError):
        return None


def _proc_cmdline0(pid: int) -> str | None:
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return None
    first = raw.split(b"\0")[0]
    # A blank snapshot just after spawn is unknown identity, never an
    # argv0 to match against the stable one the child execs into.
    return first.decode("utf-8", "replace") if first else None


def _safe_pgid(pid: int) -> int:
    try:
        return os.getpgid(pid)
    except OSError:
        return pid


def _open_pidfd(pid: int) -> int | None:
    fn = getattr(os, "pidfd_open", None)
    if fn is None:
        return None
    try:
        return fn(pid)
    except OSError:
        return None


def _pidfd_exited(fd: int, timeout_ms: int = 0) -> bool | None:
    """True/False for exited/alive via pidfd poll; None when unknown."""
    poller = select.poll()
    try:
        poller.register(fd, select.POLLIN)
        return bool(poller.poll(timeout_ms))
    except (OSError, ValueError):
        return None


def _group_has_live_members(pgid: int) -> bool | None:
    """Any non-zombie process in `pgid`, from procfs; None if unavailable."""
    try:
        entries = list(Path("/proc").iterdir())
    except OSError:
        return None
    for e in entries:
        if not e.name.isdigit():
            continue
        try:
            text = (e / "stat").read_text(encoding="utf-8")
            rest = text[text.rindex(")") + 2:].split()
            if int(rest[2]) == pgid and rest[0] != "Z":  # pgrp, state
                return True
        except (OSError, IndexError, ValueError):
            continue
    return False


class OwnedProcess:
    """Identity record for a spawned child (pid + start tick + argv0).

    A record bound to its live `Popen` authenticates through that object:
    an unreaped direct child cannot have its pid recycled, on macOS too
    (where there is no procfs at all). A Linux pidfd, when available,
    pins the same process for bare records. `expected_cmdline0` is the
    private argv0 the child was launched with. Any known snapshot that
    contradicts the recorded or expected identity fails closed.
    """

    def __init__(self, pid: int, pgid: int, start_ticks: int | None,
                 cmdline0: str | None, proc=None,
                 expected_cmdline0: str | None = None,
                 pidfd: int | None = None):
        self.pid = pid
        self.pgid = pgid
        self.start_ticks = start_ticks
        self.cmdline0 = cmdline0 or None
        self.proc = proc
        self.expected_cmdline0 = expected_cmdline0 or None
        if pidfd is not None:
            self.pidfd = pidfd
        elif proc is not None:
            self.pidfd = _open_pidfd(pid)
        else:
            self.pidfd = None

    @classmethod
    def record(cls, pid: int, proc=None,
               expected_cmdline0: str | None = None) -> "OwnedProcess":
        pgid = _safe_pgid(pid)
        ticks = _proc_start_ticks(pid)
        cmd0 = _proc_cmdline0(pid)
        # A snapshot taken the instant after spawn can be blank; retry
        # briefly while the child is live, then rely on refresh().
        for _ in range(10):
            if ticks is not None and cmd0 is not None:
                break
            if not Path("/proc").is_dir():
                break
            if proc is not None and proc.poll() is not None:
                break
            time.sleep(0.01)
            pgid = _safe_pgid(pid)
            ticks = _proc_start_ticks(pid)
            cmd0 = _proc_cmdline0(pid)
        rec = cls(pid, pgid, ticks, cmd0, proc=proc,
                  expected_cmdline0=expected_cmdline0)
        if rec.pidfd is None and proc is None:
            rec.pidfd = _open_pidfd(pid)
        return rec

    def _identity_contradiction(self) -> bool:
        ticks = _proc_start_ticks(self.pid)
        if (ticks is not None and self.start_ticks is not None
                and ticks != self.start_ticks):
            return True
        cmd0 = _proc_cmdline0(self.pid)
        if cmd0:
            if self.cmdline0 is not None and cmd0 != self.cmdline0:
                return True
            if (self.expected_cmdline0 is not None
                    and cmd0 != self.expected_cmdline0):
                return True
        return False

    def _strict_bare_ours(self) -> bool:
        """Procfs-only proof for a record with no live Popen/pidfd."""
        if self.start_ticks is None:
            return False
        if _proc_start_ticks(self.pid) != self.start_ticks:
            return False
        cmd0 = _proc_cmdline0(self.pid)
        if self.cmdline0 is not None and cmd0 != self.cmdline0:
            return False
        if (self.expected_cmdline0 is not None
                and cmd0 != self.expected_cmdline0):
            return False
        try:
            return os.getpgid(self.pid) == self.pgid
        except OSError:
            return False

    def still_ours(self) -> bool:
        """True only if the pid still denotes the process we spawned."""
        if self.proc is not None:
            if self.proc.pid != self.pid or self.proc.poll() is not None:
                return False
            if self._identity_contradiction():
                return False
        elif self.pidfd is not None:
            # A live pidfd pins the original process; an unknown poll
            # result needs the strict bare-record proof instead.
            exited = _pidfd_exited(self.pidfd, 0)
            if exited is True:
                return False
            if exited is False:
                if self._identity_contradiction():
                    return False
            elif not self._strict_bare_ours():
                return False
        elif not self._strict_bare_ours():
            return False
        try:
            return os.getpgid(self.pid) == self.pgid
        except OSError:
            return False

    def refresh(self, proc=None,
                expected_cmdline0: str | None = None) -> bool:
        """Adopt a stable snapshot, but only while still authenticated.

        A live bound Popen (or a live pidfd, or a matching recorded
        start tick for a bare record) is required before any field is
        updated, so a recycled pid's identity can never be adopted.
        Returns whether the record is authenticated and live afterwards.
        """
        if proc is not None:
            if proc.pid != self.pid:
                return False
            self.proc = proc
        if expected_cmdline0:
            self.expected_cmdline0 = expected_cmdline0
        ticks = _proc_start_ticks(self.pid)
        cmd0 = _proc_cmdline0(self.pid)
        if self.proc is not None:
            if self.proc.poll() is not None:
                return False
            if (self.start_ticks is not None and ticks is not None
                    and ticks != self.start_ticks):
                return False
            if self.cmdline0 is not None and cmd0 and cmd0 != self.cmdline0:
                return False
            if (self.expected_cmdline0 is not None and cmd0
                    and cmd0 != self.expected_cmdline0):
                return False
        elif self.pidfd is not None:
            exited = _pidfd_exited(self.pidfd, 0)
            if exited is True:
                return False
            if exited is None and (
                    self.start_ticks is None or ticks != self.start_ticks):
                return False
            if (self.start_ticks is not None and ticks is not None
                    and ticks != self.start_ticks):
                return False
            if self.cmdline0 is not None and cmd0 and cmd0 != self.cmdline0:
                return False
            if (self.expected_cmdline0 is not None and cmd0
                    and cmd0 != self.expected_cmdline0):
                return False
        else:
            if self.start_ticks is None or ticks != self.start_ticks:
                return False
            if self.cmdline0 is not None and cmd0 != self.cmdline0:
                return False
            if (self.expected_cmdline0 is not None
                    and cmd0 != self.expected_cmdline0):
                return False
        if ticks is not None:
            self.start_ticks = ticks
        if cmd0:
            self.cmdline0 = cmd0
        try:
            self.pgid = os.getpgid(self.pid)
        except OSError:
            pass
        if self.pidfd is None and self.proc is not None:
            self.pidfd = _open_pidfd(self.pid)
        return self.still_ours()

    def _exited(self) -> bool:
        if self.proc is not None and self.proc.pid == self.pid:
            return self.proc.poll() is not None
        if self.pidfd is not None:
            exited = _pidfd_exited(self.pidfd, 0)
            if exited is not None:
                return exited
        try:
            os.kill(self.pid, 0)
        except ProcessLookupError:
            return True
        except OSError:
            return False
        return False

    def _group_gone(self) -> bool:
        if not self._exited():
            return False
        if self.pgid != self.pid:
            return True
        live = _group_has_live_members(self.pgid)
        if live is not None:
            return not live
        try:
            os.killpg(self.pgid, 0)
        except ProcessLookupError:
            return True
        except OSError:
            return False
        return False

    def signal_group(self, sig) -> bool:
        """Signal only our own session group (pgid == pid, never ours)."""
        if self.pgid != self.pid or self.pgid <= 1 \
                or self.pgid == os.getpgrp():
            return False
        os.killpg(self.pgid, sig)
        return True

    def close(self) -> None:
        if self.pidfd is not None:
            try:
                os.close(self.pidfd)
            except OSError:
                pass
            self.pidfd = None


def _wait_group_gone(rec: OwnedProcess, timeout_s: float) -> bool:
    deadline = time.monotonic() + max(0.0, timeout_s)
    while True:
        if rec._group_gone():
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(0.02, remaining))


def cleanup_owned(records, grace_s: float = 3.0) -> dict:
    """Terminate only recorded owned process groups. Returns a summary.

    A record whose pid has been recycled (start tick or argv0 mismatch)
    is skipped and reported, never signalled. `exit_confirmed` is true
    only when every record's process (and its session group) is
    confirmed gone; anything else lands in `failures`.
    """
    records = list(records)
    killed, skipped, failures, confirmed = [], [], [], []
    signalled = []
    for rec in records:
        if rec._exited():
            # Reaped/pinned exit: nothing to kill, and no signal may be
            # sent to a possibly-recycled pid. Confirm the session
            # group is gone too before calling the exit confirmed.
            skipped.append({"pid": rec.pid, "reason": "already_exited"})
            if _wait_group_gone(rec, grace_s):
                confirmed.append(rec.pid)
            else:
                failures.append(
                    {"pid": rec.pid, "reason": "exit_unconfirmed"})
            continue
        if not rec.still_ours():
            skipped.append({"pid": rec.pid, "reason": "not_ours_or_exited"})
            failures.append({"pid": rec.pid, "reason": "not_ours_or_exited"})
            continue
        if rec.pgid != rec.pid or rec.pgid <= 1 \
                or rec.pgid == os.getpgrp():
            skipped.append({"pid": rec.pid, "reason": "unrelated_group"})
            failures.append({"pid": rec.pid, "reason": "unrelated_group"})
            continue
        try:
            os.killpg(rec.pgid, signal.SIGTERM)
        except ProcessLookupError:
            if rec._exited():
                skipped.append({"pid": rec.pid, "reason": "already_exited"})
                if _wait_group_gone(rec, grace_s):
                    confirmed.append(rec.pid)
                else:
                    failures.append(
                        {"pid": rec.pid, "reason": "exit_unconfirmed"})
            else:
                skipped.append({"pid": rec.pid, "reason": "signal_failed"})
                failures.append({"pid": rec.pid, "reason": "signal_failed"})
            continue
        except PermissionError:
            skipped.append({"pid": rec.pid, "reason": "signal_failed"})
            failures.append({"pid": rec.pid, "reason": "signal_failed"})
            continue
        killed.append(rec.pgid)
        signalled.append(rec)
    for rec in signalled:
        if _wait_group_gone(rec, grace_s):
            confirmed.append(rec.pid)
            continue
        # Re-authenticate immediately before escalating: the leader
        # must still be ours and alive for a group SIGKILL to be safe.
        escalated = False
        if not rec._exited() and rec.still_ours():
            try:
                os.killpg(rec.pgid, signal.SIGKILL)
                escalated = True
            except ProcessLookupError:
                escalated = rec._exited()
            except PermissionError:
                escalated = False
        if escalated and _wait_group_gone(rec, grace_s):
            confirmed.append(rec.pid)
            continue
        failures.append({"pid": rec.pid, "reason": "exit_unconfirmed"})
    return {"signalled_pgids": sorted(killed), "skipped": skipped,
            "exited_pids": sorted(confirmed),
            "exit_confirmed": len(confirmed) == len(records),
            "failures": failures}


def _cleanup_allows_removal(cleanup: dict) -> bool:
    """Bench-root removal is allowed only on confirmed daemon exit."""
    return bool(cleanup.get("exit_confirmed"))


# --------------------------------------------------------------------------
# Statistics and host/process metrics (missing counters stay null)
# --------------------------------------------------------------------------

def summarize(samples_ms) -> dict:
    vals = sorted(float(v) for v in samples_ms)
    if not vals:
        return {"n": 0, "min_ms": None, "p50_ms": None, "p95_ms": None,
                "max_ms": None, "mean_ms": None}
    def pct(p: float) -> float:
        # Nearest-rank percentile on the sorted sample.
        k = max(0, min(len(vals) - 1, int(round(p / 100.0 * (len(vals) - 1)))))
        return vals[k]
    return {"n": len(vals), "min_ms": round(vals[0], 3),
            "p50_ms": round(pct(50), 3), "p95_ms": round(pct(95), 3),
            "max_ms": round(vals[-1], 3),
            "mean_ms": round(sum(vals) / len(vals), 3)}


def read_rss_kb(pid: int) -> int | None:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
            if line.startswith("VmHWM:"):
                continue
    except (OSError, ValueError, IndexError):
        return None
    return None


def read_hwm_kb(pid: int) -> int | None:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmHWM:"):
                return int(line.split()[1])
    except (OSError, ValueError, IndexError):
        return None
    return None


class FastRssSampler:
    """Sample VmRSS of one pid at a fast cadence for a short window.

    Linux-only in practice: without /proc/<pid>/status every read is
    None and the sampler simply collects nothing (peak stays None).
    VmRSS only — never VmHWM, whose lifetime high-water mark is
    dominated by history population and says nothing about transient
    growth during the sampled window.
    """

    def __init__(self, pid: int | None,
                 interval_s: float = SEARCH_RSS_INTERVAL_S):
        self.pid = pid
        self.interval_s = interval_s
        self._samples: list[int] = []
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        if self.pid is None:
            return
        self._thread = threading.Thread(
            target=self._loop, daemon=True, name="bench-rss-sampler")
        self._thread.start()

    def _loop(self) -> None:
        while not self._stop.is_set():
            val = read_rss_kb(self.pid)
            if val is not None:
                self._samples.append(val)
            self._stop.wait(self.interval_s)

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None

    def peak_kb(self) -> int | None:
        return max(self._samples) if self._samples else None

    def sample_count(self) -> int:
        return len(self._samples)


def search_rss_fields(baseline_kb: int | None, peak_kb: int | None,
                      samples: int) -> dict:
    """Report fields for transient search RSS, baseline-relative.

    `baseline_kb` is VmRSS taken after history population; `peak_kb`
    is the peak VmRSS sampled during the queries. Either being None
    (non-Linux host, unreadable /proc, unknown daemon pid) makes the
    fields unavailable: nulls, never zeros and never VmHWM substitutes.
    """
    available = baseline_kb is not None and peak_kb is not None
    return {
        "rss_available": available,
        "rss_baseline_kb": baseline_kb,
        "rss_peak_kb": peak_kb,
        "rss_incremental_peak_kb": (
            peak_kb - baseline_kb if available else None),
        "rss_samples": samples,
        "rss_sample_interval_ms": SEARCH_RSS_INTERVAL_MS,
    }


def count_fds(pid: int) -> int | None:
    try:
        return len(list(Path(f"/proc/{pid}/fd").iterdir()))
    except OSError:
        return None


def count_threads(pid: int) -> int | None:
    try:
        return len(list(Path(f"/proc/{pid}/task").iterdir()))
    except OSError:
        return None


def child_pids(pid: int) -> list[int]:
    kids = []
    try:
        entries = list(Path("/proc").iterdir())
    except OSError:
        return kids
    for e in entries:
        if not e.name.isdigit():
            continue
        try:
            text = (e / "stat").read_text(encoding="utf-8")
            rest = text[text.rindex(")") + 2:].split()
            if int(rest[1]) == pid:  # ppid is field 4 overall
                kids.append(int(e.name))
        except (OSError, ValueError, IndexError):
            continue
    return kids


def resolve_binary(explicit: str | None) -> Path:
    """Locate the amber binary.

    Precedence: --amber, $AMBER_BIN, target/release, target/debug. An
    explicitly named source (--amber or $AMBER_BIN) is authoritative:
    if it is missing or not executable the run refuses instead of
    silently benchmarking a different binary.
    """
    repo = Path(__file__).resolve().parent.parent
    named = explicit or os.environ.get("AMBER_BIN")
    if named:
        c = Path(named)
        if c.is_absolute() and c.is_file() and os.access(c, os.X_OK):
            return c.resolve()
        raise BenchError(f"named amber binary missing/not executable: {c}; "
                         "refusing to fall back to another build")
    for c in (repo / "target" / "release" / "amber",
              repo / "target" / "debug" / "amber"):
        if c.is_absolute() and c.is_file() and os.access(c, os.X_OK):
            return c.resolve()
    rel, dbg = repo / "target" / "release" / "amber", repo / "target" / "debug" / "amber"
    raise BenchError(f"amber binary not found (tried: {rel}, {dbg}); "
                     "build first or pass --amber PATH")


def binary_info(path: Path) -> dict:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return {"name": path.name, "sha256_prefix": h.hexdigest()[:16],
            "size_bytes": path.stat().st_size}


def host_info() -> dict:
    load = None
    try:
        load = [round(v, 2) for v in os.getloadavg()]
    except OSError:
        pass
    return {"platform": platform.platform(), "machine": platform.machine(),
            "cpu_count": os.cpu_count(), "loadavg_1_5_15": load,
            "python": platform.python_version()}


# --------------------------------------------------------------------------
# Minimal wire client: [u32 BE len][u8 tag][body]; tag 0 = JSON control,
# tag 1 = data ([u16 BE name_len][name][raw bytes])
# --------------------------------------------------------------------------

class ProtoClient:
    def __init__(self, sock_path: Path, timeout: float = 10.0):
        self.sock_path = str(sock_path)
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.settimeout(timeout)
        self.s.connect(self.sock_path)
        self.buf = bytearray()
        # Bounded per-pane tail plus absolute counters. `mark()` snapshots
        # the absolute offset; `since(mark)` returns retained bytes since
        # then (the tail always holds the newest bytes, so end-of-stream
        # sentinels survive trimming).
        self._tail: dict[str, bytearray] = {}
        self._dropped: dict[str, int] = {}
        self._abs: dict[str, int] = {}
        self.data_frames: dict[str, int] = {}
        self.controls: list = []

    def close(self) -> None:
        try:
            self.s.close()
        except OSError:
            pass

    def _fill(self, timeout: float) -> bool:
        """Recv once; False means the timeout elapsed with no data."""
        self.s.settimeout(timeout)
        try:
            chunk = self.s.recv(65536)
        except TimeoutError:
            return False
        if not chunk:
            raise BenchError("daemon closed the connection")
        self.buf += chunk
        return True

    def _next_frame(self, timeout: float):
        # Wire format (amber-core proto::encode): [u32 BE len][tag][body],
        # where len counts the tag byte plus the body.
        deadline = time.monotonic() + timeout
        while True:
            if len(self.buf) >= 4:
                (blen,) = struct.unpack(">I", bytes(self.buf[:4]))
                if blen < 1:
                    raise BenchError(f"invalid frame length {blen}")
                if len(self.buf) >= 4 + blen:
                    tag = self.buf[4]
                    body = bytes(self.buf[5:4 + blen])
                    del self.buf[:4 + blen]
                    return tag, body
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            if not self._fill(remaining):
                return None

    def send_control(self, msg) -> None:
        body = json.dumps(msg).encode("utf-8")
        self.s.sendall(struct.pack(">I", len(body) + 1) + b"\x00" + body)

    def send_input(self, name: str, data: bytes) -> None:
        nb = name.encode("utf-8")
        body = struct.pack(">H", len(nb)) + nb + data
        self.s.sendall(struct.pack(">I", len(body) + 1) + b"\x01" + body)

    def pump_until(self, predicate, timeout: float) -> bool:
        """Read frames until predicate(self) is true or timeout elapses."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate(self):
                return True
            frame = self._next_frame(max(0.01, deadline - time.monotonic()))
            if frame is None:
                break
            tag, body = frame
            if tag in (1, 2) and len(body) >= 2:
                (nl,) = struct.unpack(">H", body[:2])
                name = body[2:2 + nl].decode("utf-8", "replace")
                self._append(name, body[2 + nl:])
            elif tag == 0:
                try:
                    self.controls.append(json.loads(body))
                except ValueError:
                    pass
        return predicate(self)

    def _append(self, name: str, payload: bytes) -> None:
        tail = self._tail.setdefault(name, bytearray())
        tail.extend(payload)
        self._abs[name] = self._abs.get(name, 0) + len(payload)
        self.data_frames[name] = self.data_frames.get(name, 0) + 1
        excess = len(tail) - RETAIN_PER_PANE
        if excess > 0:
            del tail[:excess]
            self._dropped[name] = self._dropped.get(name, 0) + excess

    def data(self, name: str) -> bytes:
        return bytes(self._tail.get(name, b""))

    def abs_len(self, name: str) -> int:
        return self._abs.get(name, 0)

    def mark(self, name: str) -> int:
        return self.abs_len(name)

    def since(self, name: str, mark: int) -> bytes:
        dropped = self._dropped.get(name, 0)
        tail = bytes(self._tail.get(name, b""))
        if mark <= dropped:
            return tail
        return tail[mark - dropped:]

    def contains_since(self, name: str, needle: bytes, mark: int) -> bool:
        return needle in self.since(name, mark)

    def count_since(self, name: str, needle: bytes, mark: int) -> int:
        return self.since(name, mark).count(needle)

    def forget(self, name: str) -> None:
        """Drop all retained state for a pane (e.g. after Detach)."""
        self._tail.pop(name, None)
        self._dropped.pop(name, None)
        self._abs.pop(name, None)
        self.data_frames.pop(name, None)

    def wait_quiet(self, name: str, quiet_s: float = 0.12,
                   timeout: float = 10.0) -> bool:
        """Pump until no new bytes for `name` arrive for `quiet_s`."""
        deadline = time.monotonic() + timeout
        last = self.abs_len(name)
        while time.monotonic() < deadline:
            if self.pump_until(lambda c, n=name, l=last:
                               c.abs_len(n) > l, quiet_s):
                last = self.abs_len(name)
                continue
            return True
        return self.abs_len(name) == last

    def take_control(self, key: str):
        """Pop the first queued control message whose variant is `key`."""
        for i, m in enumerate(self.controls):
            if isinstance(m, dict) and key in m:
                return self.controls.pop(i)[key]
            if m == key:
                return self.controls.pop(i)
        return None

    def take_attach_backlog(self, name: str):
        """Pop the queued AttachBacklog announce for `name`, if any."""
        for i, m in enumerate(self.controls):
            if isinstance(m, dict):
                inner = m.get("AttachBacklog")
                if isinstance(inner, dict) and inner.get("name") == name:
                    return self.controls.pop(i)["AttachBacklog"]
        return None


def start_attach(client: ProtoClient, name: str) -> int:
    """Send a resume Attach; returns the pane's Data-frame baseline.

    The resume opt-in makes the daemon announce the replay
    (AttachBacklog) and then send exactly one Data frame holding the
    whole replay — even when it is empty.
    """
    frames_before = client.data_frames.get(name, 0)
    client.send_control({"Attach": {"name": name,
                                    "resume": {"epoch": "0", "offset": 0}}})
    return frames_before


def confirm_attach(client: ProtoClient, name: str, frames_before: int,
                     timeout: float = 10.0) -> dict:
    """Wait for the replay frame confirmed by its AttachBacklog announce.

    The announce strictly precedes the replay frame on the connection,
    so the first Data frame for `name` after the baseline is the whole
    replay. Returns the announce payload. This is the confirmed drain
    boundary: no always-true predicate, no fixed sleep.
    """
    ok = client.pump_until(
        lambda c, n=name: any(
            isinstance(m, dict)
            and isinstance(m.get("AttachBacklog"), dict)
            and m["AttachBacklog"].get("name") == n
            for m in c.controls), timeout)
    if not ok:
        raise BenchError(f"no AttachBacklog announce for {name}")
    announce = client.take_attach_backlog(name) or {}
    ok = client.pump_until(
        lambda c, n=name, f=frames_before: c.data_frames.get(n, 0) > f,
        timeout)
    if not ok:
        raise BenchError(f"replay frame never arrived for {name}")
    return announce


def attach_confirmed(client: ProtoClient, name: str,
                       timeout: float = 10.0) -> dict:
    return confirm_attach(client, name, start_attach(client, name), timeout)


# --------------------------------------------------------------------------
# Private daemon driver
# --------------------------------------------------------------------------

class BenchDaemon:
    def __init__(self, layout: dict):
        self.layout = layout
        self.amber: Path = layout["amber_bin"]
        self.sock: Path = layout["socket"]
        self.env: dict = layout["env"]
        self.state: Path = layout["state_root"]
        self.proc: subprocess.Popen | None = None
        self.owned: OwnedProcess | None = None
        self._exit_rc: int | None = None
        self.started_at: float | None = None
        self.log_path = layout["root"] / "daemon.log"
        self._peaks = {"rss_kb": None, "fd": None, "threads": None}
        self._stop_sampler = threading.Event()
        self._sampler_thread: threading.Thread | None = None

    # -- lifecycle ------------------------------------------------------
    def start(self, timeout: float = 30.0) -> float:
        """Spawn the daemon in its own session; wait for real readiness."""
        if self.proc is not None and self.proc.poll() is None:
            raise BenchError(
                "previous bench daemon still running; refusing to spawn "
                "a second daemon on the private socket")
        if self.sock.exists():
            self.sock.unlink()
        log = open(self.log_path, "ab")
        self.started_at = time.time()
        t0 = time.monotonic()
        self.proc = subprocess.Popen(
            [str(self.amber), "daemon", "--root", str(self.state),
             "--socket", str(self.sock)],
            env=self.env, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
            start_new_session=True, cwd=str(self.layout["root"]))
        log.close()  # child holds its own dup; drop the parent copy
        # Bind the record to the live Popen and the expected private
        # argv0 now; refresh() after readiness adopts the stable
        # snapshot (a just-spawned /proc snapshot can be blank).
        self._exit_rc = None
        if self.owned is not None:
            self.owned.close()
        self.owned = OwnedProcess.record(
            self.proc.pid, proc=self.proc,
            expected_cmdline0=str(self.amber))
        deadline = t0 + timeout
        last_err = ""
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                tail = self._log_tail()
                raise BenchError(
                    f"daemon exited early rc={self.proc.returncode}: {tail}")
            try:
                assert_private_socket(self.sock, self.layout["root"],
                                      daemon_pid=self.proc.pid,
                                      started_at=self.started_at)
                if self.cli("ctl", "status", timeout=5).returncode == 0:
                    # Readiness proves this is our daemon; adopt its
                    # stable identity snapshot before any later stop.
                    self.owned.refresh()
                    if self.proc.poll() is not None:
                        tail = self._log_tail()
                        raise BenchError(
                            "daemon exited early "
                            f"rc={self.proc.returncode}: {tail}")
                    self._start_sampler()
                    return time.monotonic() - t0
            except (OSError, SafetyError, subprocess.TimeoutExpired) as e:
                last_err = str(e)
            time.sleep(0.05)
        raise BenchError(f"daemon not ready in {timeout}s: {last_err}; "
                         f"{self._log_tail()}")

    def _log_tail(self, n: int = 400) -> str:
        try:
            return self.log_path.read_bytes()[-n:].decode("utf-8", "replace")
        except OSError:
            return "<no daemon log>"

    def stop(self, clean: bool = True, timeout: float = 15.0) -> int | None:
        """Stop via process-group signal; the daemon snapshots on SIGTERM.

        Returns the exit code only once the child is reaped. If exit
        is unconfirmed the Popen handle is kept (never silently dropped
        over a possibly-live daemon) and None is returned.
        """
        self._stop_sampler.set()
        if self._sampler_thread is not None:
            self._sampler_thread.join(timeout=2)
            self._sampler_thread = None
        proc = self.proc
        if proc is None:
            return self._exit_rc
        rc = proc.poll()
        if rc is None:
            owned = self.owned
            if owned is None:
                owned = OwnedProcess.record(
                    proc.pid, proc=proc,
                    expected_cmdline0=str(self.amber))
                self.owned = owned
            signalled = False
            if owned.still_ours():
                sig = signal.SIGTERM if clean else signal.SIGKILL
                try:
                    signalled = owned.signal_group(sig)
                except (ProcessLookupError, PermissionError):
                    signalled = False
            try:
                rc = proc.wait(
                    timeout=timeout if signalled else min(timeout, 2.0))
            except subprocess.TimeoutExpired:
                rc = None
                if signalled:
                    cleanup_owned([owned], grace_s=2.0)
                    try:
                        rc = proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        rc = None
        if rc is not None:
            self._exit_rc = rc
            self.proc = None
            if self.owned is not None:
                self.owned.close()
        return rc

    def cleanup(self) -> dict:
        rc = self.stop(clean=True)
        exit_confirmed = rc is not None
        summary = {"daemon_exit": rc, "exit_confirmed": exit_confirmed}
        if self.owned is not None:
            result = cleanup_owned([self.owned], grace_s=2.0)
            summary["cleanup"] = result
            # The single-record result is authoritative: it also
            # requires the session group gone, not just the leader.
            exit_confirmed = bool(result.get("exit_confirmed"))
            if exit_confirmed:
                proc = self.owned.proc
                if proc is not None:
                    rc2 = proc.poll()
                    if rc2 is not None:
                        rc = rc2
                        self._exit_rc = rc2
                        self.proc = None
                        summary["daemon_exit"] = rc2
                self.owned.close()
        elif self.proc is None:
            exit_confirmed = True
        summary["exit_confirmed"] = exit_confirmed
        summary["failure"] = (
            None if exit_confirmed else "daemon exit unconfirmed")
        return summary

    # -- CLI ------------------------------------------------------------
    def cli(self, *args: str, timeout: float = 30.0) -> subprocess.CompletedProcess:
        env = dict(self.env)
        return subprocess.run(
            [str(self.amber), *args, "--socket", str(self.sock)],
            env=env, stdin=subprocess.DEVNULL, capture_output=True,
            text=True, timeout=timeout,
            cwd=str(self.layout["dirs"]["fixture"]))

    def cli_checked(self, *args: str, timeout: float = 30.0) -> str:
        try:
            r = self.cli(*args, timeout=timeout)
        except subprocess.TimeoutExpired as e:
            raise BenchError(
                f"amber {' '.join(args)} timed out after {timeout}s") from e
        if r.returncode != 0:
            raise BenchError(
                f"amber {' '.join(args)} failed rc={r.returncode}: "
                f"{(r.stderr or r.stdout).strip()[:300]}")
        return r.stdout

    def list_names(self) -> list[str]:
        out = self.cli_checked("ls", timeout=10)
        names = []
        for line in out.splitlines():
            parts = line.split()
            # ls prints "<slot> <name> ..." (or bare names); keep tokens
            # that look like our session names.
            for tok in parts:
                if tok.startswith("amber-"):
                    names.append(tok)
                    break
        return names

    # -- metrics sampler --------------------------------------------------
    def _start_sampler(self) -> None:
        self._stop_sampler.clear()
        self._sampler_thread = threading.Thread(
            target=self._sample_loop, daemon=True, name="bench-sampler")
        self._sampler_thread.start()

    def _sample_loop(self) -> None:
        while not self._stop_sampler.is_set():
            if self.proc is not None and self.proc.poll() is None:
                pid = self.proc.pid
                for key, val in (("rss_kb", read_rss_kb(pid)),
                                 ("fd", count_fds(pid)),
                                 ("threads", count_threads(pid))):
                    if val is not None:
                        cur = self._peaks[key]
                        self._peaks[key] = val if cur is None else max(cur, val)
            self._stop_sampler.wait(0.05)

    def peaks(self) -> dict:
        return dict(self._peaks)

    def children_rss_kb(self) -> int | None:
        """RSS of pane shells (direct daemon children), reported apart."""
        if self.proc is None:
            return None
        total, seen = 0, False
        for pid in child_pids(self.proc.pid):
            v = read_rss_kb(pid)
            if v is not None:
                total += v
                seen = True
        return total if seen else None

    # -- panes ------------------------------------------------------------
    def pane_name(self, i: int) -> str:
        return f"amber-1-1-{i}-b{i}"

    def create_panes(self, n: int) -> list[str]:
        names = []
        fixture = str(self.layout["dirs"]["fixture"])
        for i in range(n):
            name = self.pane_name(i)
            self.cli_checked("create", name, "--kind", "shell",
                             "--cwd", fixture, timeout=15)
            names.append(name)
        return names

    def connect(self, timeout: float = 10.0) -> ProtoClient:
        # Prove socket ownership again immediately before connecting.
        pid = self.proc.pid if self.proc is not None else None
        assert_private_socket(self.sock, self.layout["root"], daemon_pid=pid,
                              started_at=self.started_at)
        return ProtoClient(self.sock, timeout=timeout)


# --------------------------------------------------------------------------
# Workload cases. Each returns raw samples; timing uses monotonic clocks
# around real socket/CLI operations against the private daemon.
# --------------------------------------------------------------------------

def fill_pane(daemon: BenchDaemon, client: ProtoClient, name: str,
              nbytes: int, seed_marker: str, timeout: float = 60.0) -> int:
    """Generate at least nbytes of scrollback; return bytes observed.

    Completion waits for the *executed* sentinel output, not its tty
    echo: the command sends `echo FILLED-...-$((6*7))` (echoed literally)
    and only real execution prints the `-42` form. The sentinel is the
    last command, so its output proves every filler line before it ran.
    """
    attach_confirmed(client, name, timeout=10.0)
    expected = f"FILLED-{seed_marker}-42".encode()
    # One literal drives both the shell command and the byte count, so
    # they cannot drift. Minimum bytes per line assume no ONLCR
    # expansion (`\n` stays one byte; with ONLCR it becomes `\r\n` and
    # only adds more), so a ceiling covers either tty mode.
    filler = f"{seed_marker}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
    line_bytes = len((filler + "\n").encode())
    reps = max(1, -(-nbytes // line_bytes))
    cmd = (f"i=0; while [ $i -lt {reps} ]; do printf '%s\\n' "
           f"'{filler}'; "
           f"i=$((i+1)); done; echo FILLED-{seed_marker}-$((6*7))\n")
    before = client.mark(name)
    client.send_input(name, cmd.encode())
    ok = client.pump_until(
        lambda c: c.contains_since(name, expected, before), timeout)
    if not ok:
        raise BenchError(f"fill timed out for {name}")
    observed = client.abs_len(name) - before
    if observed < nbytes:
        raise BenchError(
            f"fill underfilled {name}: observed {observed} bytes, "
            f"requested {nbytes}")
    return observed


def case_echo(daemon: BenchDaemon, names: list[str], repeat: int,
              rng: random.Random, timeout: float = 10.0) -> dict:
    samples, errors = [], 0
    clients = {}
    try:
        for r in range(repeat):
            name = names[r % len(names)]
            tag = seed_tag(rng)
            c = clients.get(name)
            if c is None:
                c = daemon.connect()
                # Confirmed drain boundary: AttachBacklog announce plus
                # the whole replay frame, never an always-true predicate.
                attach_confirmed(c, name, timeout=10.0)
                clients[name] = c
            # Executed-output marker only: the tty echoes the literal
            # `$((6*7))` form; `-42` appears solely from execution.
            expected = f"BMECHO{tag}-{r}-42".encode()
            before = c.mark(name)
            t0 = time.monotonic()
            c.send_input(name, f"echo BMECHO{tag}-{r}-$((6*7))\n".encode())
            ok = c.pump_until(
                lambda cc, m=expected, n=name, b=before:
                cc.contains_since(n, m, b), timeout)
            dt = (time.monotonic() - t0) * 1000.0
            if ok:
                samples.append(dt)
            else:
                errors += 1
    finally:
        for c in clients.values():
            c.close()
    return {"samples_ms": [round(s, 3) for s in samples],
            "summary": summarize(samples), "errors": errors}


PASTE_READER = '''#!/usr/bin/env python3
"""Raw delayed paste reader: setraw, announce ready, sleep, then read
exactly N bytes and report count + SHA-256 prefix. The report line is
computed from the bytes actually consumed, so tty echo of the payload
can never satisfy the harness wait."""
import hashlib, os, sys, termios, time, tty
count = int(sys.argv[1]); delay = float(sys.argv[2]); tag = sys.argv[3]
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
try:
    os.write(1, ("BMREADY" + tag + "\\n").encode())
    time.sleep(delay)
    buf = bytearray()
    while len(buf) < count:
        chunk = os.read(fd, min(65536, count - len(buf)))
        if not chunk:
            break
        buf += chunk
    digest = hashlib.sha256(bytes(buf)).hexdigest()[:16]
    status = "OK" if len(buf) == count else "SHORT"
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
    os.write(1, ("\\nBMPASTEOK" + tag + f" {len(buf)} {digest} {status}\\n").encode())
except BaseException:
    try:
        termios.tcsetattr(fd, termios.TCSADRAIN, old)
    except Exception:
        pass
    raise
'''


def case_paste(daemon: BenchDaemon, names: list[str], repeat: int,
               rng: random.Random, timeout: float = 20.0) -> dict:
    """64 KiB paste into a raw delayed reader + list latency mid-paste.

    The payload goes to a reader that has switched the tty raw (echo
    off), announced readiness, and deliberately sleeps before reading,
    so input backs up on the pty while the paste is in flight. Success
    requires the reader's computed `BMPASTEOK <count> <sha256-prefix>`
    line for the exact payload bytes — canonical tty echo of the input
    (which measured success in the old harness) cannot produce it.
    """
    name = names[0]
    reader_path = daemon.layout["dirs"]["fixture"] / "paste_reader.py"
    reader_path.write_text(PASTE_READER, encoding="utf-8")
    reader_path.chmod(0o755)
    c = daemon.connect()
    samples, list_samples, errors = [], [], 0
    try:
        attach_confirmed(c, name, timeout=10.0)
        pattern = b"BMPASTE-PATTERN-0123456789abcdef\n"
        payload = (pattern * (PASTE_BYTES // len(pattern) + 1))[:PASTE_BYTES]
        digest = hashlib.sha256(payload).hexdigest()[:16]
        for r in range(repeat):
            tag = f"{seed_tag(rng)}-{r}"
            ready = f"BMREADY{tag}".encode()
            expected = f"BMPASTEOK{tag} {len(payload)} {digest} OK".encode()
            m0 = c.mark(name)
            c.send_input(name, (
                f"python3 {shlex.quote(str(reader_path))} "
                f"{len(payload)} 0.5 {tag}\n").encode())
            if not c.pump_until(
                    lambda cc, m=ready, n=name, b=m0:
                    cc.contains_since(n, m, b), 10.0):
                errors += 1
                break
            before = c.mark(name)
            t0 = time.monotonic()
            c.send_input(name, payload)
            # Unrelated control on the same connection while pasted
            # bytes sit behind the delayed reader.
            tl = time.monotonic()
            c.send_control("ListSessions")
            got_list = c.pump_until(
                lambda cc: any(isinstance(m, dict) and "SessionList" in m
                               for m in cc.controls), 5.0)
            list_ms = (time.monotonic() - tl) * 1000.0
            if got_list:
                list_samples.append(list_ms)
                c.take_control("SessionList")
            else:
                errors += 1
            ok = c.pump_until(
                lambda cc, m=expected, n=name, b=before:
                cc.contains_since(n, m, b), timeout)
            dt = (time.monotonic() - t0) * 1000.0
            if ok:
                samples.append(dt)
            else:
                errors += 1
                break
            # Reader restored canonical mode and exited; wait for the
            # shell prompt to settle before the next round.
            if not c.wait_quiet(name, quiet_s=0.15, timeout=5.0):
                errors += 1
                break
    finally:
        c.close()
    return {"samples_ms": [round(s, 3) for s in samples],
            "summary": summarize(samples),
            "list_latency_ms": [round(s, 3) for s in list_samples],
            "list_summary": summarize(list_samples),
            "paste_bytes": PASTE_BYTES, "errors": errors}


def case_search(daemon: BenchDaemon, names: list[str], repeat: int,
                rng: random.Random, timeout: float = 30.0) -> dict:
    # The daemon scans rings in name order and stops at the limit, so an
    # early-hit fixture must put >=100 hit lines in the FIRST ring alone
    # (alphabetically first pane) and nowhere else. Anything less either
    # spills into later rings or never reaches the limit — the old harness
    # seeded one hit per pane, recorded counts, and asserted nothing.
    first = sorted(names)[0]
    early = f"BM{seed_tag(rng)}EARLY"
    c = daemon.connect()
    results = {"early_hit": [], "no_hit": []}
    errors = 0
    hit_counts = {}
    # Transient-RSS window: baseline is read below, after history
    # population (run_bench fills panes before cases run) and seeding,
    # so fill-era growth sits in the baseline instead of the delta.
    rss_baseline_kb: int | None = None
    rss_sampler: FastRssSampler | None = None
    try:
        attach_confirmed(c, first, timeout=10.0)
        before = c.mark(first)
        seeded_tag = seed_tag(rng)
        seeded_done = f"BMSEEDED{seeded_tag}-42".encode()
        c.send_input(first, (
            f"i=0; while [ $i -lt 120 ]; do echo {early}; "
            f"i=$((i+1)); done; echo BMSEEDED{seeded_tag}-$((6*7))\n"
        ).encode())
        if not c.pump_until(
                lambda cc, m=seeded_done, n=first, b=before:
                cc.contains_since(n, m, b), 15.0):
            raise BenchError("search early-hit seeding did not execute")
        c.send_control({"Detach": {"name": first}})
        c.pump_until(lambda cc: False, 0.05)
        c.forget(first)
        # Baseline VmRSS of the spawned daemon only, with histories
        # already populated; then fast-sample VmRSS across the query
        # loops (2 ms cadence catches ~25 ms early-hit transients the
        # 50 ms run-wide sampler steps over). VmHWM is never used here:
        # it is a lifetime peak dominated by the fill phase.
        daemon_pid = (daemon.proc.pid if getattr(daemon, "proc", None)
                      is not None else None)
        rss_baseline_kb = (read_rss_kb(daemon_pid) if daemon_pid else None)
        rss_sampler = FastRssSampler(daemon_pid)
        rss_sampler.start()
        rid = 1000
        for kind, query in (("early_hit", early),
                            ("no_hit", f"BMABSENT{seed_tag(rng)}ZZ")):
            for _ in range(repeat):
                rid += 1
                t0 = time.monotonic()
                c.send_control({"SearchScrollback": {
                    "request_id": rid, "query": query, "names": [],
                    "limit": 100}})
                ok = c.pump_until(
                    lambda cc, i=rid: any(
                        isinstance(m, dict)
                        and (m.get("SearchResults", {}).get("request_id") == i
                             or "Error" in m)
                        for m in cc.controls), timeout)
                dt = (time.monotonic() - t0) * 1000.0
                if not ok:
                    errors += 1
                    continue
                if any(isinstance(m, dict) and "Error" in m
                       for m in c.controls):
                    c.take_control("Error")
                    errors += 1
                    continue
                # take_control pops the first SearchResults; request_ids
                # are strictly increasing and responses consumed per
                # request, so it is this request's reply.
                payload = c.take_control("SearchResults") or {}
                hits = payload.get("results", [])
                hit_counts.setdefault(kind, []).append(len(hits))
                if kind == "early_hit":
                    if len(hits) != 100 or any(
                            h.get("name") != first for h in hits):
                        raise BenchError(
                            f"early-hit invalid: {len(hits)} hits, "
                            f"expected exactly 100 from first ring {first}")
                elif hits:
                    raise BenchError(
                        f"no-hit query returned {len(hits)} hits")
                results[kind].append(dt)
    finally:
        if rss_sampler is not None:
            rss_sampler.stop()
        c.close()
    return {"early_hit_ms": [round(s, 3) for s in results["early_hit"]],
            "early_hit_summary": summarize(results["early_hit"]),
            "no_hit_ms": [round(s, 3) for s in results["no_hit"]],
            "no_hit_summary": summarize(results["no_hit"]),
            "hit_counts": {k: (v[-1] if v else None)
                           for k, v in hit_counts.items()},
            "errors": errors,
            **search_rss_fields(
                rss_baseline_kb,
                rss_sampler.peak_kb() if rss_sampler is not None else None,
                rss_sampler.sample_count() if rss_sampler is not None else 0)}


def case_attach(daemon: BenchDaemon, names: list[str], repeat: int,
                readers: int, timeout: float = 30.0) -> dict:
    """Fresh-connection attach: time to replay frame, quiet, and bytes.

    Every reader is drained through its confirmed replay boundary
    (AttachBacklog + whole replay frame) plus a quiet window — with
    several readers the old harness pumped only the first socket and
    left the rest wedged with unread backlogs.
    """
    first_byte, to_quiet, byte_counts, errors = [], [], [], 0
    for r in range(repeat):
        name = names[r % len(names)]
        clients = []
        try:
            t0 = time.monotonic()
            baselines = []
            for _ in range(readers):
                c = daemon.connect()
                clients.append(c)
                baselines.append(start_attach(c, name))
            c0 = clients[0]
            confirm_attach(c0, name, baselines[0], timeout=timeout)
            first_byte.append((time.monotonic() - t0) * 1000.0)
            # Drain every remaining reader to its replay boundary, then
            # confirm each socket goes quiet.
            for c, base in zip(clients[1:], baselines[1:]):
                confirm_attach(c, name, base, timeout=timeout)
            for c in clients[1:]:
                if not c.wait_quiet(name, quiet_s=0.12, timeout=timeout):
                    errors += 1
            # Quiet on the first reader: no new data for 120 ms.
            total = c0.abs_len(name)
            quiet_at = time.monotonic()
            deadline = quiet_at + timeout
            while time.monotonic() < deadline:
                grew = c0.pump_until(
                    lambda cc, n=name, t=total: cc.abs_len(n) > t, 0.12)
                new_total = c0.abs_len(name)
                if not grew and new_total == total:
                    break
                total = new_total
                quiet_at = time.monotonic()
            to_quiet.append((quiet_at - t0) * 1000.0)
            byte_counts.append(total)
        except BenchError:
            errors += 1
        finally:
            for c in clients:
                c.close()
    return {"first_byte_ms": [round(s, 3) for s in first_byte],
            "first_byte_summary": summarize(first_byte),
            "to_quiet_ms": [round(s, 3) for s in to_quiet],
            "to_quiet_summary": summarize(to_quiet),
            "backlog_bytes": byte_counts, "readers": readers,
            "errors": errors}


def seed_tag(rng: random.Random) -> str:
    return f"{rng.getrandbits(32):08X}"


def case_hooks(daemon: BenchDaemon, names: list[str], repeat: int,
               timeout: float = 15.0) -> dict:
    """AgentHook burst: concurrent fresh sockets released at a barrier.

    Each burst opens one fresh connection per pane, connects every
    worker, then releases them together so all AgentHook messages hit
    the daemon at once — the real SessionStart storm. The old harness
    walked panes sequentially, measuring one-at-a-time ack latency and
    calling it a burst. Mirrors `amber hook`: ack (SnapshotOk/Error)
    arrives on the hook's own connection.
    """
    samples, missing, failed, late, thread_errors = [], 0, 0, 0, 0
    first_error = ""
    n = len(names)
    for _ in range(repeat):
        clients: list[ProtoClient | None] = [None] * n
        results: list[tuple[float | None, str, str]] = \
            [(None, "missing", "worker never ran")] * n
        barrier = threading.Barrier(n + 1)

        def worker(i: int, name: str) -> None:
            try:
                c = daemon.connect()
                clients[i] = c
                barrier.wait(timeout=timeout)
                t0 = time.monotonic()
                c.send_control({"AgentHook": {"name": name}})
                ok = c.pump_until(
                    lambda cc: any(
                        (isinstance(m, dict)
                         and ("SnapshotOk" in m or "Error" in m))
                        or m == "SnapshotOk"
                        for m in cc.controls), timeout)
                dt = (time.monotonic() - t0) * 1000.0
                if not ok:
                    results[i] = (dt, "missing", "no ack before timeout")
                    return
                err = c.take_control("Error")
                if err is not None:
                    msg = err.get("msg", "") if isinstance(err, dict) else ""
                    results[i] = (dt, "failed", str(msg)[:120])
                    return
                c.take_control("SnapshotOk")
                results[i] = (dt, "ok", "")
            except Exception as e:  # worker-local: recorded, not raised
                results[i] = (None, "error", str(e)[:120])

        threads = [threading.Thread(target=worker, args=(i, name),
                                    name=f"bench-hook-{i}", daemon=True)
                   for i, name in enumerate(names)]
        for t in threads:
            t.start()
        try:
            barrier.wait(timeout=timeout)
        except threading.BrokenBarrierError:
            pass
        for t in threads:
            t.join(timeout=timeout + 5)
        for c in clients:
            if c is not None:
                c.close()
        for dt, status, msg in results:
            if status == "ok":
                samples.append(dt)
                if dt is not None and dt > HOOK_DEADLINE_MS:
                    late += 1
            elif status == "missing":
                missing += 1
            elif status == "failed":
                failed += 1
            else:
                thread_errors += 1
            if status != "ok" and msg and not first_error:
                first_error = msg
    errors = missing + failed + thread_errors
    return {"samples_ms": [round(s, 3) for s in samples],
            "summary": summarize(samples), "missing": missing,
            "failed": failed, "thread_errors": thread_errors,
            "errors": errors, "first_error": first_error,
            "late_over_2s": late,
            # A deadline miss is an ack that never arrived (missing) or
            # arrived after the 2 s hook deadline (late): the caller
            # waiting on it has already given up either way.
            "deadline_misses": missing + late,
            "hook_deadline_ms": HOOK_DEADLINE_MS,
            "bursts": repeat, "panes_per_burst": len(names)}


def case_snapshot(daemon: BenchDaemon, repeat: int) -> dict:
    samples, errors = [], 0
    for _ in range(repeat):
        t0 = time.monotonic()
        try:
            r = daemon.cli("ctl", "snapshot-now", timeout=120)
        except subprocess.TimeoutExpired:
            errors += 1
            continue
        dt = (time.monotonic() - t0) * 1000.0
        if r.returncode == 0:
            samples.append(dt)
        else:
            errors += 1
    return {"samples_ms": [round(s, 3) for s in samples],
            "summary": summarize(samples), "errors": errors}


def list_correctness(want: set[str], got_list: list[str]) -> dict:
    """Missing/extra/duplicate accounting for one returned name list.

    Duplicates are counted on the raw list (extra occurrences of a
    name) because collapsing to a set first — as the old restore loop
    did — makes a duplicated identity invisible.
    """
    counts: dict[str, int] = {}
    for n in got_list:
        counts[n] = counts.get(n, 0) + 1
    got = set(counts)
    return {"missing": len(want - got), "extra": len(got - want),
            "duplicated": sum(c - 1 for c in counts.values() if c > 1)}


def first_present_expected(names: list[str], got: set[str]) -> str | None:
    """First expected pane (sorted order) present in `got`, if any."""
    for n in sorted(names):
        if n in got:
            return n
    return None


def _try_attach_usable(daemon: BenchDaemon, name: str,
                       timeout_s: float) -> bool:
    """True only when a real attach to `name` completes its confirmed
    replay boundary (AttachBacklog announce + replay frame). A pane
    merely appearing in a list is not evidence it is usable yet."""
    try:
        c = daemon.connect()
    except (BenchError, SafetyError, OSError, TimeoutError):
        return False
    try:
        attach_confirmed(c, name, timeout=max(0.1, timeout_s))
        return True
    except (BenchError, SafetyError, OSError, TimeoutError):
        return False
    finally:
        c.close()


def case_restore(daemon: BenchDaemon, names: list[str], repeat: int,
                 timeout: float = 60.0) -> dict:
    """Clean SIGTERM restart cycles: start, first list, first usable
    pane, all restored.

    Correctness per cycle is judged on the raw returned lists:
    missing, extra and duplicated identities are counted separately
    and any of them (in the final list, or a duplicate in any polled
    list) fails the cycle. First-usable is recorded only after a
    confirmed attach boundary, never from list appearance alone.
    """
    starts, first_lists, first_usables, settles = [], [], [], []
    lost_total = extra_total = duplicated_total = duplicate_cycles = 0
    errors = 0
    for r in range(repeat):
        try:
            t0 = time.monotonic()
            daemon.cli_checked("ctl", "snapshot-now", timeout=120)
            daemon.stop(clean=True, timeout=20)
            start_s = daemon.start(timeout=timeout)
            starts.append(start_s * 1000.0)
            want = set(names)
            deadline = time.monotonic() + timeout
            got_list: list[str] = []
            got: set[str] = set()
            first_list_ms = None
            first_usable_ms = None
            saw_duplicate = False
            usable_attempts = 0
            while time.monotonic() < deadline:
                got_list = daemon.list_names()
                if list_correctness(want, got_list)["duplicated"]:
                    saw_duplicate = True
                got = set(got_list)
                if first_list_ms is None and got:
                    first_list_ms = (time.monotonic() - t0) * 1000.0
                # Probe usability with at most a few attaches per
                # cycle: enough to ride out a not-yet-ready pane,
                # bounded so a wedged pane cannot turn the probe
                # into extra workload. No confirmed boundary within
                # the attempts means no first-usable sample.
                if first_usable_ms is None and usable_attempts < 3:
                    target = first_present_expected(names, got)
                    if target is not None:
                        remaining = deadline - time.monotonic()
                        if remaining > 0:
                            usable_attempts += 1
                            if _try_attach_usable(
                                    daemon, target, min(3.0, remaining)):
                                first_usable_ms = (
                                    (time.monotonic() - t0) * 1000.0)
                if want <= got:
                    break
                time.sleep(0.05)
            settle_ms = (time.monotonic() - t0) * 1000.0
            if first_list_ms is not None:
                first_lists.append(first_list_ms)
            if first_usable_ms is not None:
                first_usables.append(first_usable_ms)
            settles.append(settle_ms)
            corr = list_correctness(want, got_list)
            lost_total += corr["missing"]
            extra_total += corr["extra"]
            duplicated_total += corr["duplicated"]
            if saw_duplicate:
                duplicate_cycles += 1
            if corr["missing"] or corr["extra"] or corr["duplicated"] \
                    or saw_duplicate:
                errors += 1
        except BenchError:
            errors += 1
            # Best effort: leave a running daemon for later cases.
            try:
                if daemon.proc is None:
                    daemon.start(timeout=timeout)
            except BenchError:
                pass
    return {"service_start_ms": [round(s, 3) for s in starts],
            "service_start_summary": summarize(starts),
            "first_list_ms": [round(s, 3) for s in first_lists],
            "first_list_summary": summarize(first_lists),
            "first_usable_ms": [round(s, 3) for s in first_usables],
            "first_usable_summary": summarize(first_usables),
            "settle_ms": [round(s, 3) for s in settles],
            "settle_summary": summarize(settles),
            "sessions_expected": len(names), "sessions_lost": lost_total,
            "sessions_extra": extra_total,
            "sessions_duplicated": duplicated_total,
            "duplicate_cycles": duplicate_cycles,
            "errors": errors}


# --------------------------------------------------------------------------
# Runner
# --------------------------------------------------------------------------

def run_bench(args) -> dict:
    if os.name != "posix":
        raise BenchError("unsupported platform: bench-amber requires unix "
                         "domain sockets (posix only)")
    amber_bin = resolve_binary(args.amber)
    if _is_within(amber_bin, real_home() / ".local" / "state"):
        raise SafetyError("refusing amber binary inside real state dir")

    bench_root, root_identity = allocate_bench_root(args.workdir)
    layout = make_layout(bench_root, amber_bin)
    daemon = BenchDaemon(layout)
    rng = random.Random(args.seed)
    selected = list(CASES) if args.case == "all" else [args.case]

    report: dict = {
        "schema": SCHEMA, "case": args.case, "panes": args.panes,
        "repeat": args.repeat, "seed": args.seed,
        "history_bytes": args.history_bytes, "readers": args.readers,
        "binary": binary_info(amber_bin), "host": host_info(),
        "started_at_unix": round(time.time(), 3),
        "safety": {"bench_root_private": True,
                   "socket": {"relative": "r/s.sock"},
                   "env_allowlist_only": True,
                   "inherited_credentials": False},
        "cases": {}, "correctness": {}, "errors": [],
    }
    daemon_pid = None
    try:
        start_ms = daemon.start(timeout=60) * 1000.0
        daemon_pid = daemon.proc.pid if daemon.proc else None
        report["safety"]["socket"] = {
            "relative": "r/s.sock",
            "verified": assert_private_socket(
                daemon.sock, layout["root"], daemon_pid=daemon_pid,
                started_at=daemon.started_at),
        }
        report["startup_ms"] = round(start_ms, 3)
        names = daemon.create_panes(args.panes)
        report["correctness"]["panes_created"] = len(names)
        report["correctness"]["panes_listed"] = len(daemon.list_names())

        if args.history_bytes > 0:
            fill_client = daemon.connect()
            filled = {}
            try:
                for i, name in enumerate(names):
                    filled[name] = fill_pane(
                        daemon, fill_client, name, args.history_bytes,
                        f"BMFILL{seed_tag(rng)}-{i}")
                    fill_client.send_control({"Detach": {"name": name}})
                    fill_client.pump_until(lambda cc: False, 0.05)
                    fill_client.forget(name)
            finally:
                fill_client.close()
            report["correctness"]["history_bytes_per_pane"] = filled

        runners = {
            "echo": lambda: case_echo(daemon, names, args.repeat, rng),
            "paste": lambda: case_paste(daemon, names, args.repeat, rng),
            "search": lambda: case_search(daemon, names, args.repeat, rng),
            "attach": lambda: case_attach(daemon, names, args.repeat,
                                          args.readers),
            "hooks": lambda: case_hooks(daemon, names, args.repeat),
            "snapshot": lambda: case_snapshot(daemon, args.repeat),
            "restore": lambda: case_restore(daemon, names, args.repeat),
        }
        for case in selected:
            t0 = time.monotonic()
            try:
                # Keep the plan order for `all` (done by CASES order).
                result = runners[case]()
            except (BenchError, subprocess.TimeoutExpired, TimeoutError,
                    OSError) as e:
                result = {"unsupported_or_failed": str(e)[:300], "errors": 1}
                report["errors"].append({"case": case, "error": str(e)[:300]})
            result["wall_ms"] = round((time.monotonic() - t0) * 1000.0, 3)
            report["cases"][case] = result

        peaks = daemon.peaks()
        report["memory"] = {
            "daemon_rss_peak_kb": peaks.get("rss_kb"),
            "daemon_fd_peak": peaks.get("fd"),
            "daemon_thread_peak": peaks.get("threads"),
            "daemon_hwm_kb": (read_hwm_kb(daemon_pid)
                              if daemon_pid else None),
            "children_rss_kb": daemon.children_rss_kb(),
            "client_rss_kb": read_rss_kb(os.getpid()),
            "note": "daemon/client/children charges reported separately; "
                    "host memory not attributed",
        }
        report["correctness"]["panes_after_cases"] = len(daemon.list_names())
    finally:
        try:
            cleanup = daemon.cleanup()
        except Exception as e:  # keep the root and report, never drop both
            cleanup = {"daemon_exit": None, "exit_confirmed": False,
                       "failure": str(e)[:300]}
        report["cleanup"] = cleanup
        # No inspection of the real state dir: a live login daemon may
        # legitimately write there during a run. Isolation is proven by
        # construction (allowlist env + private socket), not by watching
        # the real tree.
        report["safety"]["socket_private"] = True
        report["safety"]["home_isolated"] = True
        if not args.keep_workdir:
            if _cleanup_allows_removal(cleanup):
                try:
                    removed = remove_owned_root(bench_root, root_identity)
                except (SafetyError, OSError) as e:
                    removed = False
                    report["errors"].append(
                        {"cleanup": str(e)[:300]})
            else:
                # Exit unconfirmed: a possibly-live daemon may still
                # own this tree, so it is kept and the failure reported.
                removed = False
                report["errors"].append(
                    {"cleanup": "daemon exit unconfirmed; keeping "
                                "private bench root"})
                report["safety"]["workdir_kept_unconfirmed_exit"] = (
                    str(bench_root))
            report["safety"]["workdir_removed"] = removed
        else:
            report["safety"]["workdir_removed"] = False
            report["safety"]["workdir"] = str(bench_root)
    report["finished_at_unix"] = round(time.time(), 3)
    return report


def _summary_bit(label: str, summary) -> str | None:
    if summary and summary.get("n"):
        prefix = f"{label} " if label else ""
        return (f"{prefix}n={summary['n']} p50={summary.get('p50_ms')}ms "
                f"p95={summary.get('p95_ms')}ms max={summary.get('max_ms')}ms")
    return None


def format_case_line(case: str, result: dict) -> str:
    """One-line console summary for a case result.

    Search has no single `summary`: it reports the early-hit and
    no-hit series separately (the old printer looked only for
    `summary`/`first_byte_summary`/`service_start_summary`, found
    none, and printed "no samples" over real search data). Hooks
    additionally report deadline misses; restore reports its
    first-usable series and any extra/duplicate counts.
    """
    bits: list[str] = []
    if case == "search":
        for label, key in (("early", "early_hit_summary"),
                           ("no_hit", "no_hit_summary")):
            bit = _summary_bit(label, result.get(key))
            if bit:
                bits.append(bit)
        if result.get("rss_available") \
                and result.get("rss_incremental_peak_kb") is not None:
            bits.append(
                f"rss baseline={result.get('rss_baseline_kb')}KB "
                f"peak={result.get('rss_peak_kb')}KB "
                f"delta={result['rss_incremental_peak_kb']:+d}KB")
        elif "rss_available" in result:
            bits.append("rss unavailable")
    else:
        summary = (result.get("summary") or result.get("first_byte_summary")
                   or result.get("service_start_summary") or {})
        bit = _summary_bit("", summary)
        if bit:
            bits.append(bit)
        if case == "restore":
            bit = _summary_bit("first_usable",
                               result.get("first_usable_summary"))
            if bit:
                bits.append(bit)
            if result.get("sessions_extra") \
                    or result.get("sessions_duplicated"):
                bits.append(
                    f"extra={result.get('sessions_extra', 0)} "
                    f"duplicated={result.get('sessions_duplicated', 0)}")
        if case == "hooks" or "deadline_misses" in result:
            bits.append(f"deadline_misses={result.get('deadline_misses', 0)}")
            bits.append(f"late_over_2s={result.get('late_over_2s', 0)}")
            bits.append(f"missing={result.get('missing', 0)}")
    if result.get("errors"):
        bits.append(f"errors={result['errors']}")
    if result.get("unsupported_or_failed"):
        bits.append(str(result["unsupported_or_failed"])[:120])
    return f"{case}: {' '.join(bits) or 'no samples'}"


def report_failed(report: dict) -> bool:
    """Run-level failure: any case error, missing/failed hook ack,
    thread error, lost/extra/duplicated restore identity, an
    unsupported/failed case, or unconfirmed daemon exit at cleanup.
    (Late hook acks surface as
    `deadline_misses` in the report and console; a missing ack —
    the other half of that count — already fails here.)"""
    if report.get("errors"):
        return True
    cleanup = report.get("cleanup")
    if isinstance(cleanup, dict) and (
            cleanup.get("exit_confirmed") is False or cleanup.get("failure")):
        return True
    for r in report.get("cases", {}).values():
        if (r.get("errors") or r.get("missing") or r.get("failed")
                or r.get("thread_errors") or r.get("sessions_lost")
                or r.get("sessions_extra") or r.get("sessions_duplicated")
                or r.get("duplicate_cycles")
                or r.get("unsupported_or_failed")):
            return True
    return False


def main(argv=None) -> int:
    p = argparse.ArgumentParser(
        description="Amber B0 private benchmark (synthetic panes only)")
    p.add_argument("--case", default="echo",
                   choices=[*CASES, "all"],
                   help="benchmark case (default: echo)")
    p.add_argument("--panes", type=int, default=1,
                   help="number of shell panes (default: 1)")
    p.add_argument("--repeat", type=int, default=5,
                   help="repetitions per case (default: 5)")
    p.add_argument("--seed", type=int, default=42,
                   help="deterministic seed for markers (default: 42)")
    p.add_argument("--output", required=True,
                   help="JSON report path (written atomically)")
    p.add_argument("--amber", default=None,
                   help="absolute path to amber binary "
                        "(default: $AMBER_BIN, target/release, target/debug)")
    p.add_argument("--history-bytes", type=int, default=0,
                   help="scrollback bytes to generate per pane before "
                        "cases (0 = empty; use 2097152 for full 2 MiB)")
    p.add_argument("--full-history", action="store_true",
                   help="shorthand for --history-bytes 2097152")
    p.add_argument("--readers", type=int, default=1,
                   help="concurrent attach readers for --case attach "
                        "(default: 1)")
    p.add_argument("--workdir", default=None,
                   help="parent directory for the fresh private bench "
                        "root (default: system temp dir). Must be an "
                        "existing absolute directory, not a symlink; "
                        "a new mode-700 child is created inside it and "
                        "only that child is ever removed")
    p.add_argument("--keep-workdir", action="store_true",
                   help="keep the bench root after the run")
    args = p.parse_args(argv)

    if args.full_history:
        args.history_bytes = FULL_HISTORY_BYTES
    if args.panes < 1 or args.repeat < 1 or args.readers < 1:
        p.error("--panes, --repeat and --readers must be >= 1")
    if args.history_bytes < 0:
        p.error("--history-bytes must be >= 0")
    if args.amber is not None and not Path(args.amber).is_absolute():
        p.error("--amber must be an absolute path")

    try:
        report = run_bench(args)
    except (SafetyError, BenchError) as e:
        print(f"bench-amber: refused/failed: {e}", file=sys.stderr)
        return 2

    out = Path(args.output)
    try:
        write_report_atomic(out, report)
    except OSError as e:
        print(f"bench-amber: cannot write report: {e}", file=sys.stderr)
        return 2
    for case, result in report["cases"].items():
        print(format_case_line(case, result))
    print(f"wrote {out}")
    # Any case error, timeout, missing ack or lost/extra/duplicated
    # session fails the run even though the report was written for
    # evidence.
    return 1 if report_failed(report) else 0


if __name__ == "__main__":
    raise SystemExit(main())
