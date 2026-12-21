#!/usr/bin/env python3
"""Shared private fixtures for Amber M0/M0a memory benchmarks.

Owns stdio MCP fixture servers (Python and Node spellings of the same
protocol), offline provisioning of both through their package launchers
and directly, process-tree Pss_Anon measurement, and spawn identity.
Nothing here reads a live daemon, user config, or network. Fixture
servers only ever run from a caller-provided private directory.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import queue
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from dataclasses import dataclass, field
from pathlib import Path

SERVER_NAME = "amber-fixed-demo"
DEFAULT_VERSION = "1.0.0"
PAGE_SIZE = 2
PROTOCOL_VERSION = "2025-03-26"

TOOLS = [
    {
        "name": "echo",
        "description": "Echo the supplied value",
        "inputSchema": {
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
            "additionalProperties": False,
        },
    },
    {
        "name": "add",
        "description": "Add two numbers",
        "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
            "required": ["a", "b"],
            "additionalProperties": False,
        },
    },
    {
        "name": "fail",
        "description": "Fail deterministically",
        "inputSchema": {
            "type": "object",
            "properties": {"reason": {"type": "string"}},
            "additionalProperties": False,
        },
    },
    {
        "name": "slow",
        "description": "Sleep briefly; cancellable",
        "inputSchema": {
            "type": "object",
            "properties": {"milliseconds": {"type": "number"}},
            "required": ["milliseconds"],
            "additionalProperties": False,
        },
    },
]


class IsolationError(RuntimeError):
    """A benchmark target was not provably private and owned."""


class DriftError(RuntimeError):
    """Provisioned fixture files no longer match their manifest."""


# Tool classes for lean profiles. Reports carry class counts only,
# never tool or server identities.
TOOL_CLASSES = {"echo": "mandatory", "add": "optional",
                "fail": "optional", "slow": "optional"}
ALL_TOOL_NAMES = [t["name"] for t in TOOLS]
MANDATORY_TOOL_NAMES = [n for n in ALL_TOOL_NAMES
                        if TOOL_CLASSES[n] == "mandatory"]


def tools_by_class(names):
    counts = {}
    for name in names:
        cls = TOOL_CLASSES.get(name, "unknown")
        counts[cls] = counts.get(cls, 0) + 1
    return counts


def omitted_by_class(present_names):
    present = set(present_names)
    return tools_by_class([n for n in ALL_TOOL_NAMES if n not in present])


def _fsync_dir(path: Path):
    try:
        fd = os.open(str(path), os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    except OSError:
        pass


def atomic_write_bytes(path, data: bytes):
    """Exclusive temp write + atomic replace. Refuses symlink targets."""
    path = Path(path)
    if path.is_symlink():
        raise IsolationError("refusing symlink write target")
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=str(path.parent),
                               prefix=path.name + ".", suffix=".tmp")
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        if path.is_symlink():
            raise IsolationError("refusing symlink write target")
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    _fsync_dir(path.parent)


def atomic_write_text(path, text: str):
    atomic_write_bytes(path, text.encode("utf-8"))


# --------------------------------------------------------------------------
# Deterministic private-page touch (fixture servers)
# --------------------------------------------------------------------------

def _touch_python(mib: float, seed: int):
    if mib <= 0:
        return None
    buf = bytearray(int(mib * 1024 * 1024))
    step = 4096
    val = seed % 251
    for off in range(0, len(buf), step):
        buf[off] = val
    return buf


PY_SERVER_SOURCE = '''#!/usr/bin/env python3
import json, os, sys, threading, time

VERSION = "__SERVER_VERSION__"
NAME = "amber-fixed-demo"
PAGE_SIZE = 2
TOOLS = __TOOLS_JSON__
_hold = None

def _write(obj, lock):
    line = json.dumps(obj, separators=(",", ":")) + "\\n"
    with lock:
        sys.stdout.write(line); sys.stdout.flush()

def _fmt_num(v):
    if isinstance(v, float) and v.is_integer():
        return str(int(v))
    return str(v)

def main(argv):
    global _hold
    touch_mib = 0.0; seed = 42; record = None; lean = False
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--touch-mib" and i + 1 < len(argv):
            touch_mib = float(argv[i+1]); i += 2; continue
        if a == "--seed" and i + 1 < len(argv):
            seed = int(argv[i+1]); i += 2; continue
        if a == "--record" and i + 1 < len(argv):
            record = argv[i+1]; i += 2; continue
        if a == "--lean":
            lean = True; i += 1; continue
        i += 1
    if lean:
        TOOLS[:] = [t for t in TOOLS if t["name"] in __MANDATORY_JSON__]
    if touch_mib > 0:
        buf = bytearray(int(touch_mib * 1024 * 1024))
        for off in range(0, len(buf), 4096):
            buf[off] = seed % 251
        _hold = buf
    if record:
        rec = {"argv": [sys.executable] + argv, "cwd": os.getcwd(),
               "env_keys": sorted(os.environ.keys()), "pid": os.getpid(),
               "ppid": os.getppid(), "version": VERSION}
        _tmp = "%s.tmp%d" % (record, os.getpid())
        _fd = os.open(_tmp, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        with os.fdopen(_fd, "w", encoding="utf-8") as fh:
            json.dump(rec, fh)
        os.replace(_tmp, record)
    sys.stderr.write("amber-fixed-demo ready version=%s\\n" % VERSION)
    sys.stderr.flush()
    lock = threading.Lock()
    cancelled = set()
    lock_cancel = threading.Lock()
    def is_cancelled(rid):
        with lock_cancel:
            return rid in cancelled
    def handle_slow(req):
        params = req.get("params") or {}
        args = params.get("arguments") or {}
        ms = args.get("milliseconds", 0)
        try:
            ms = int(ms)
        except Exception:
            ms = 0
        ms = max(0, min(ms, 10000))
        deadline = time.monotonic() + ms / 1000.0
        while time.monotonic() < deadline:
            if is_cancelled(req.get("id")):
                _write({"jsonrpc":"2.0","id":req.get("id"),
                        "error":{"code":-32001,"message":"cancelled"}}, lock)
                return
            time.sleep(0.01)
        _write({"jsonrpc":"2.0","id":req.get("id"),"result":{
            "content":[{"type":"text","text":"slow:%d" % ms}],"isError":False}}, lock)
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception:
            _write({"jsonrpc":"2.0","id":None,
                    "error":{"code":-32700,"message":"parse error"}}, lock)
            continue
        method = req.get("method", "")
        rid = req.get("id")
        params = req.get("params") or {}
        if method == "notifications/cancelled":
            with lock_cancel:
                cancelled.add(params.get("requestId"))
            continue
        if rid is None:
            continue
        if method == "initialize":
            _write({"jsonrpc":"2.0","id":rid,"result":{
                "protocolVersion":"2025-03-26",
                "capabilities":{"tools":{"listChanged":False}},
                "serverInfo":{"name":NAME,"version":VERSION}}}, lock)
        elif method == "ping":
            _write({"jsonrpc":"2.0","id":rid,"result":{}}, lock)
        elif method == "tools/list":
            cursor = params.get("cursor")
            try:
                off = int(cursor) if cursor is not None else 0
            except Exception:
                off = -1
            if off < 0 or off > len(TOOLS):
                _write({"jsonrpc":"2.0","id":rid,"error":{
                    "code":-32602,"message":"invalid cursor"}}, lock)
                continue
            page = TOOLS[off:off+PAGE_SIZE]
            result = {"tools": page}
            if off + PAGE_SIZE < len(TOOLS):
                result["nextCursor"] = str(off + PAGE_SIZE)
            _write({"jsonrpc":"2.0","id":rid,"result":result}, lock)
        elif method == "tools/call":
            name = params.get("name", "")
            args = params.get("arguments") or {}
            if name not in {t["name"] for t in TOOLS}:
                _write({"jsonrpc":"2.0","id":rid,"error":{
                    "code":-32602,"message":"unknown tool"}}, lock)
            elif name == "slow":
                t = threading.Thread(target=handle_slow, args=(req,), daemon=True)
                t.start()
            elif name == "echo":
                _write({"jsonrpc":"2.0","id":rid,"result":{
                    "content":[{"type":"text","text":str(args.get("value",""))}],
                    "isError":False}}, lock)
            elif name == "add":
                try:
                    total = args.get("a", 0) + args.get("b", 0)
                    text = _fmt_num(total)
                except Exception:
                    _write({"jsonrpc":"2.0","id":rid,"error":{
                        "code":-32602,"message":"invalid arguments"}}, lock)
                    continue
                _write({"jsonrpc":"2.0","id":rid,"result":{
                    "content":[{"type":"text","text":text}],"isError":False}}, lock)
            elif name == "fail":
                _write({"jsonrpc":"2.0","id":rid,"error":{
                    "code":-32042,"message":"intentional failure"}}, lock)
            else:
                _write({"jsonrpc":"2.0","id":rid,"error":{
                    "code":-32602,"message":"unknown tool"}}, lock)
        else:
            _write({"jsonrpc":"2.0","id":rid,"error":{
                "code":-32601,"message":"method not found"}}, lock)
    return 0

if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
'''

NODE_SERVER_JS = r"""#!/usr/bin/env node
const VERSION = "__SERVER_VERSION__";
let TOOLS = __TOOLS_JSON__;
const MANDATORY = __MANDATORY_JSON__;
const PAGE_SIZE = 2;
let hold = null;
function fmtNum(v) {
  if (typeof v === "number" && Number.isInteger(v)) return String(v);
  return String(v);
}
function write(obj) { process.stdout.write(JSON.stringify(obj) + "\n"); }
function main() {
  let touchMib = 0; let seed = 42; let record = null; let lean = false;
  const argv = process.argv.slice(2);
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--touch-mib") { touchMib = parseFloat(argv[++i]); }
    else if (argv[i] === "--seed") { seed = parseInt(argv[++i], 10); }
    else if (argv[i] === "--record") { record = argv[++i]; }
    else if (argv[i] === "--lean") { lean = true; }
  }
  if (lean) { TOOLS = TOOLS.filter((t) => MANDATORY.includes(t.name)); }
  if (touchMib > 0) {
    hold = Buffer.alloc(Math.floor(touchMib * 1024 * 1024));
    for (let off = 0; off < hold.length; off += 4096) hold[off] = seed % 251;
  }
  if (record) {
    const fs = require("fs");
    const rec = { argv: process.argv, cwd: process.cwd(),
      env_keys: Object.keys(process.env).sort(), pid: process.pid,
      ppid: process.ppid, version: VERSION };
    const tmp = record + ".tmp" + process.pid;
    fs.writeFileSync(tmp, JSON.stringify(rec), { flag: "wx", mode: 0o600 });
    fs.renameSync(tmp, record);
  }
  process.stderr.write("amber-fixed-demo ready version=" + VERSION + "\n");
  const cancelled = new Set();
  let buf = "";
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, idx).trim(); buf = buf.slice(idx + 1);
      if (!line) continue;
      let req;
      try { req = JSON.parse(line); } catch (e) {
        write({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
        continue;
      }
      const method = req.method || "";
      const id = req.id;
      const params = req.params || {};
      if (method === "notifications/cancelled") { cancelled.add(params.requestId); continue; }
      if (id === undefined || id === null) {
        if (id === null && method === "") { /* keepalive */ }
        if (req.id === undefined) continue;
      }
      if (method === "initialize") {
        write({ jsonrpc: "2.0", id, result: {
          protocolVersion: "2025-03-26",
          capabilities: { tools: { listChanged: false } },
          serverInfo: { name: "amber-fixed-demo", version: VERSION } } });
      } else if (method === "ping") {
        write({ jsonrpc: "2.0", id, result: {} });
      } else if (method === "tools/list") {
        let off = 0;
        if (params.cursor !== undefined && params.cursor !== null) {
          off = parseInt(params.cursor, 10);
          if (Number.isNaN(off)) off = -1;
        }
        if (off < 0 || off > TOOLS.length) {
          write({ jsonrpc: "2.0", id, error: { code: -32602, message: "invalid cursor" } });
          continue;
        }
        const result = { tools: TOOLS.slice(off, off + PAGE_SIZE) };
        if (off + PAGE_SIZE < TOOLS.length) result.nextCursor = String(off + PAGE_SIZE);
        write({ jsonrpc: "2.0", id, result });
      } else if (method === "tools/call") {
        const name = params.name || "";
        const args = params.arguments || {};
        if (!TOOLS.some((t) => t.name === name)) {
          write({ jsonrpc: "2.0", id, error: { code: -32602, message: "unknown tool" } });
        } else if (name === "slow") {
          let ms = parseInt(args.milliseconds || 0, 10);
          if (Number.isNaN(ms)) ms = 0;
          ms = Math.max(0, Math.min(ms, 10000));
          const deadline = Date.now() + ms;
          const timer = setInterval(() => {
            if (cancelled.has(id)) {
              clearInterval(timer);
              write({ jsonrpc: "2.0", id, error: { code: -32001, message: "cancelled" } });
            } else if (Date.now() >= deadline) {
              clearInterval(timer);
              write({ jsonrpc: "2.0", id, result: {
                content: [{ type: "text", text: "slow:" + ms }], isError: false } });
            }
          }, 10);
        } else if (name === "echo") {
          write({ jsonrpc: "2.0", id, result: {
            content: [{ type: "text", text: String(args.value !== undefined ? args.value : "") }],
            isError: false } });
        } else if (name === "add") {
          const total = (args.a || 0) + (args.b || 0);
          write({ jsonrpc: "2.0", id, result: {
            content: [{ type: "text", text: fmtNum(total) }], isError: false } });
        } else if (name === "fail") {
          write({ jsonrpc: "2.0", id, error: { code: -32042, message: "intentional failure" } });
        } else {
          write({ jsonrpc: "2.0", id, error: { code: -32602, message: "unknown tool" } });
        }
      } else {
        write({ jsonrpc: "2.0", id, error: { code: -32601, message: "method not found" } });
      }
    }
  });
  process.stdin.on("end", () => process.exit(0));
}
main();
"""

FAKE_WRAPPER_SOURCE = '''#!/usr/bin/env python3
import os, signal, subprocess, sys, threading

def main():
    sep = sys.argv.index("--")
    server_argv = sys.argv[sep + 1:]
    child = subprocess.Popen(server_argv, stdin=subprocess.PIPE,
                             stdout=sys.stdout.buffer, stderr=sys.stderr.buffer)
    stop = threading.Event()
    def on_signal(signum, frame):
        stop.set()
        try:
            child.terminate()
        except Exception:
            pass
    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    def pump():
        try:
            while True:
                chunk = os.read(0, 65536)
                if not chunk:
                    break
                try:
                    child.stdin.write(chunk); child.stdin.flush()
                except Exception:
                    break
        finally:
            try:
                child.stdin.close()
            except Exception:
                pass
    t = threading.Thread(target=pump, daemon=True)
    t.start()
    try:
        rc = child.wait()
    except Exception:
        rc = 1
    if stop.is_set():
        return 128 + (signal.SIGTERM if stop.is_set() else 0)
    return rc

if __name__ == "__main__":
    sys.exit(main())
'''


def _render(template: str, version: str, tools_literal: str,
            mandatory_literal: str) -> str:
    return (template.replace("__SERVER_VERSION__", version)
            .replace("__TOOLS_JSON__", tools_literal)
            .replace("__MANDATORY_JSON__", mandatory_literal))


def python_server_source(version: str = DEFAULT_VERSION) -> str:
    return _render(PY_SERVER_SOURCE, version, repr(TOOLS),
                   repr(MANDATORY_TOOL_NAMES))


def node_server_source(version: str = DEFAULT_VERSION) -> str:
    return _render(NODE_SERVER_JS, version, json.dumps(TOOLS),
                   json.dumps(MANDATORY_TOOL_NAMES))





# --------------------------------------------------------------------------
# Pss_Anon process-tree measurement (Linux /proc; unavailable elsewhere)
# --------------------------------------------------------------------------

def parse_smaps_rollup_pss_anon(text: str):
    """Return Pss_Anon KiB from smaps_rollup text, or None if absent."""
    for line in text.splitlines():
        if line.startswith("Pss_Anon:"):
            rest = line.split(":", 1)[1].split()
            if rest:
                try:
                    return int(rest[0])
                except ValueError:
                    return None
            return None
    return None


def read_pss_anon_kib(pid: int):
    """Pss_Anon KiB for pid; None when unreadable/vanished/unsupported."""
    try:
        text = Path(f"/proc/{pid}/smaps_rollup").read_text(encoding="utf-8")
    except (OSError, ValueError):
        return None
    return parse_smaps_rollup_pss_anon(text)


def _read_stat(pid: int):
    """(ppid, starttime) from /proc/<pid>/stat, or None."""
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return None
    close = text.rfind(")")
    if close < 0:
        return None
    fields = text[close + 1:].split()
    # fields[0]=state, fields[1]=ppid, ..., starttime is field 22 overall
    # -> index 19 in this sliced list (22 - 1 - 2).
    if len(fields) < 20:
        return None
    try:
        return int(fields[1]), int(fields[19])
    except ValueError:
        return None


def process_start_time(pid: int):
    st = _read_stat(pid)
    return st[1] if st else None


def read_ppid(pid: int):
    st = _read_stat(pid)
    return st[0] if st else None


def _scan_proc():
    """pid -> (ppid, starttime) for every readable process."""
    out = {}
    try:
        entries = list(Path("/proc").iterdir())
    except OSError:
        return out
    for entry in entries:
        if not entry.name.isdigit():
            continue
        st = _read_stat(int(entry.name))
        if st is not None:
            out[int(entry.name)] = st
    return out


@dataclass
class TreeMeasurement:
    process_count: int
    pss_anon_kib: object = None  # int, or None when any part is unknown
    missed: int = 0
    partial: bool = True
    pids: tuple = ()  # internal identity only; never serialized to reports
    identities: tuple = ()  # (pid, starttime) pairs; internal only
    owned: bool = False


def identity_alive(pid, starttime) -> bool:
    """True only when pid still has exactly this starttime (no reuse)."""
    if pid is None or starttime is None:
        return False
    return process_start_time(pid) == starttime


def measure_tree(root_pid: int, expected_root_starttime=None,
                 _scan=None, _read_pss=None) -> TreeMeasurement:
    """Sum Pss_Anon once over root+descendants. Missing stays unknown.

    Identity is (pid, starttime): a root whose starttime differs from
    the spawn record is unowned (PID reuse) and contributes nothing.
    This never reads cmdline/argv, so arguments cannot leak downstream.
    """
    scan = _scan or _scan_proc
    read_pss = _read_pss or read_pss_anon_kib
    table = scan()
    root = table.get(root_pid)
    if root is None:
        return TreeMeasurement(0, None, missed=1, partial=True, owned=False)
    if expected_root_starttime is not None and root[1] != expected_root_starttime:
        return TreeMeasurement(0, None, missed=1, partial=True, owned=False)
    children = {}
    for pid, (ppid, _st) in table.items():
        children.setdefault(ppid, []).append(pid)
    seen = []
    queue = [root_pid]
    visited = set()
    while queue:
        pid = queue.pop()
        if pid in visited:
            continue
        visited.add(pid)
        seen.append(pid)
        queue.extend(children.get(pid, []))
    identities = tuple((pid, table[pid][1]) for pid in seen)
    total = 0
    missed = 0
    for pid in seen:
        val = read_pss(pid)
        if val is None:
            missed += 1
        else:
            total += val
    if missed:
        return TreeMeasurement(len(seen), None, missed=missed, partial=True,
                               pids=tuple(seen), identities=identities,
                               owned=True)
    return TreeMeasurement(len(seen), total, missed=0, partial=False,
                           pids=tuple(seen), identities=identities,
                           owned=True)


def compute_totals(service_kib, attributed_groups):
    """Disjoint accounting: service counted once, never parent+child.

    attributed_groups are disjoint leaf sums (each already counts its
    own descendants once). unattributed = service - attributed when
    every input is known and consistent, else None (unknown).
    """
    known = [g for g in attributed_groups if g is not None]
    partial = service_kib is None or len(known) != len(attributed_groups)
    attributed = sum(known) if attributed_groups else 0
    if partial:
        return {"service_kib": service_kib,
                "attributed_kib": attributed if attributed_groups else None,
                "unattributed_kib": None, "partial": True}
    unattributed = service_kib - attributed
    if unattributed < 0:
        return {"service_kib": service_kib, "attributed_kib": attributed,
                "unattributed_kib": None, "partial": True}
    return {"service_kib": service_kib, "attributed_kib": attributed,
            "unattributed_kib": unattributed, "partial": False}


# --------------------------------------------------------------------------
# Isolation guards
# --------------------------------------------------------------------------

def default_state_root() -> Path:
    xdg = os.environ.get("XDG_STATE_HOME")
    base = Path(xdg) if xdg else Path.home() / ".local" / "state"
    return base / "amber-ide"


def _is_under(path: Path, parent: Path) -> bool:
    try:
        path.resolve().relative_to(parent.resolve())
        return True
    except (ValueError, OSError):
        return False


def check_isolation(private_root=None, output=None, socket_path=None,
                    state_root=None, config_path=None):
    """Refuse live/default targets. Messages carry no path values."""
    protected = [default_state_root(),
                 Path.home() / ".config" / "amber-ide",
                 Path.home() / ".local" / "state" / "amber-ide"]
    for label, cand in (("output", output), ("socket", socket_path),
                        ("state", state_root), ("config", config_path),
                        ("private", private_root)):
        if cand is None:
            continue
        p = Path(cand)
        for prot in protected:
            if _is_under(p, prot) or p.resolve() == prot.resolve():
                raise IsolationError(f"refusing non-private {label} target")
    if private_root is not None:
        root = Path(private_root).resolve()
        allowed = [Path(tempfile.gettempdir()).resolve(),
                   Path(__file__).resolve().parent.parent]
        if not any(_is_under(root, base) for base in allowed):
            raise IsolationError("refusing private root outside allowed area")
        if not root.is_dir():
            raise IsolationError("private root does not exist")
        if (root / ".git").exists() or root == Path.home().resolve():
            raise IsolationError("refusing non-private private root")
    if socket_path is not None:
        if private_root is None or not _is_under(Path(socket_path),
                                                 Path(private_root)):
            raise IsolationError("refusing non-private socket")
    for label, cand in (("state", state_root), ("config", config_path)):
        if cand is not None and (private_root is None
                                 or not _is_under(Path(cand),
                                                  Path(private_root))):
            raise IsolationError(f"refusing non-private {label} target")


def make_private_root(prefix="amber-bench-") -> Path:
    root = Path(tempfile.mkdtemp(prefix=prefix))
    check_isolation(private_root=root)
    return root


def _is_proxy_key(key: str) -> bool:
    upper = key.upper()
    return ("PROXY" in upper or upper in (
        "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
        "FTP_PROXY", "RSYNC_PROXY"))


def clean_env(env):
    """Drop proxy keys so children never inherit routing/config secrets."""
    if env is None:
        return {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "LANG": os.environ.get("LANG", "C.UTF-8")}
    return {k: v for k, v in env.items() if not _is_proxy_key(k)}


def private_env(private_dir: Path, extra=None):
    """Minimal child env: private HOME/XDG/caches, no inherited proxies."""
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(private_dir),
        "LANG": os.environ.get("LANG", "C.UTF-8"),
        "LC_ALL": os.environ.get("LC_ALL", "C.UTF-8"),
        "PYTHONNOUSERSITE": "1",
        "XDG_CONFIG_HOME": str(private_dir / "config"),
        "XDG_STATE_HOME": str(private_dir / "state"),
        "XDG_CACHE_HOME": str(private_dir / "cache"),
        "XDG_DATA_HOME": str(private_dir / "data"),
        "CLAUDE_CONFIG_DIR": str(private_dir / "claude-config"),
        "npm_config_cache": str(private_dir / "npm-cache"),
        "npm_config_userconfig": str(private_dir / "npmrc"),
        "UV_CACHE_DIR": str(private_dir / "uv-cache"),
        "UV_TOOL_DIR": str(private_dir / "uv-tools"),
        "UV_TOOL_BIN_DIR": str(private_dir / "uv-tools" / "bin"),
    }
    if extra:
        env.update(clean_env(dict(extra)))
        # Private roots always win over caller extras.
        env["HOME"] = str(private_dir)
        env["XDG_CONFIG_HOME"] = str(private_dir / "config")
        env["XDG_STATE_HOME"] = str(private_dir / "state")
        env["XDG_CACHE_HOME"] = str(private_dir / "cache")
        env["XDG_DATA_HOME"] = str(private_dir / "data")
        env["CLAUDE_CONFIG_DIR"] = str(private_dir / "claude-config")
    return env


# --------------------------------------------------------------------------
# Stdio MCP client (own session per spawn; signals only that group)
# --------------------------------------------------------------------------

@dataclass
class StdioClient:
    argv: list
    cwd: object = None
    env: dict = None
    proc: object = None
    root_pid: object = None
    root_starttime: object = None
    transcript: list = field(default_factory=list)  # raw stdout lines (internal)
    stderr_lines: list = field(default_factory=list)
    _lines: object = field(default=None, repr=False)
    _next_id: int = 1

    def spawn(self):
        self.proc = subprocess.Popen(
            self.argv, cwd=str(self.cwd) if self.cwd else None,
            env=clean_env(self.env), stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True)
        self.root_pid = self.proc.pid
        try:
            self.root_starttime = process_start_time(self.root_pid)
            self._lines = queue.Queue()
            threading.Thread(target=self._pump_out, daemon=True).start()
            threading.Thread(target=self._pump_err, daemon=True).start()
        except BaseException:
            self.terminate_group(signal.SIGKILL)
            try:
                self.proc.kill()
                self.proc.wait(timeout=5)
            except Exception:
                pass
            raise
        return self

    def _pump_out(self):
        try:
            for raw in self.proc.stdout:
                self.transcript.append(raw)
                self._lines.put(raw)
        except Exception:
            pass
        self._lines.put(None)

    def _pump_err(self):
        try:
            for raw in self.proc.stderr:
                if len(self.stderr_lines) < 200:
                    self.stderr_lines.append(raw)
        except Exception:
            pass

    def send_raw(self, data: bytes):
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def send(self, obj):
        self.send_raw((json.dumps(obj, separators=(",", ":")) + "\n").encode())

    def notify(self, method, params=None):
        self.send({"jsonrpc": "2.0", "method": method, "params": params or {}})

    def recv(self, timeout=15.0):
        try:
            raw = self._lines.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError("timed out waiting for fixture response")
        if raw is None:
            raise ConnectionError("fixture closed stdout")
        return json.loads(raw.decode("utf-8"))

    def request(self, method, params=None, timeout=15.0):
        rid = self._next_id
        self._next_id += 1
        self.send({"jsonrpc": "2.0", "id": rid, "method": method,
                   "params": params or {}})
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("timed out waiting for fixture response")
            msg = self.recv(timeout=remaining)
            if msg.get("id") == rid:
                return msg
            # Stray message (e.g. late cancelled slow reply handled by
            # caller ordering); keep waiting for our id.

    def initialize(self):
        msg = self.request("initialize", {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})
        self.notify("notifications/initialized", {})
        return msg

    def list_tools(self):
        tools = []
        cursor = None
        pages = 0
        while True:
            pages += 1
            if pages > 20:
                raise RuntimeError("pagination did not terminate")
            params = {} if cursor is None else {"cursor": cursor}
            msg = self.request("tools/list", params)
            result = msg.get("result") or {}
            tools.extend(result.get("tools") or [])
            cursor = result.get("nextCursor")
            if not cursor:
                return tools

    def call(self, name, arguments=None):
        return self.request("tools/call",
                            {"name": name, "arguments": arguments or {}})

    def measure(self):
        return measure_tree(self.root_pid, self.root_starttime)

    def alive(self):
        m = self.measure()
        return m.process_count > 0 and m.owned

    def close_stdin(self):
        try:
            if self.proc and self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.close()
        except Exception:
            pass

    def wait(self, timeout=10.0):
        rc = self.proc.wait(timeout=timeout)
        for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                if stream is not None and not stream.closed:
                    stream.close()
            except Exception:
                pass
        return rc

    def terminate_group(self, sig=signal.SIGTERM):
        """Signal only the process group this client created itself."""
        if self.root_pid is None:
            return
        try:
            os.killpg(self.root_pid, sig)
        except (ProcessLookupError, PermissionError, OSError):
            pass

    def kill(self):
        self.close_stdin()
        try:
            rc = self.wait(timeout=5)
        except Exception:
            self.terminate_group(signal.SIGTERM)
            try:
                rc = self.wait(timeout=3)
            except Exception:
                self.terminate_group(signal.SIGKILL)
                try:
                    rc = self.wait(timeout=3)
                except Exception:
                    rc = None
        # Root exit does not prove descendants died; sweep a live group.
        if self.root_pid is not None:
            try:
                os.killpg(self.root_pid, 0)
            except (ProcessLookupError, PermissionError, OSError):
                pass
            else:
                self.terminate_group(signal.SIGKILL)
        return rc

    def signal_root(self, sig):
        os.kill(self.root_pid, sig)


def with_record(argv, record_path):
    return list(argv) + ["--record", str(record_path)]


def run_probe(client: StdioClient, echo_value="probe"):
    """Deterministic transcript used for wrapper/direct parity."""
    init = client.initialize()
    tools = client.list_tools()
    echo = client.call("echo", {"value": echo_value})
    add = client.call("add", {"a": 2, "b": 3})
    fail = client.call("fail", {"reason": "probe"})
    ping = client.request("ping", {})
    return {"initialize": init, "tools": tools, "echo": echo,
            "add": add, "fail": fail, "ping": ping}


# --------------------------------------------------------------------------
# Manifest (dependency-drift detection over provisioned files)
# --------------------------------------------------------------------------

def _sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_manifest(base: Path, files, version: str):
    manifest = {"version": version,
                "files": {str(Path(f).relative_to(base)): _sha256_file(Path(f))
                          for f in files}}
    path = base / "manifest.json"
    atomic_write_text(path, json.dumps(manifest, indent=2) + "\n")
    return path


def verify_manifest(base: Path):
    mpath = Path(base) / "manifest.json"
    if not mpath.exists():
        raise DriftError("manifest missing")
    manifest = json.loads(mpath.read_text(encoding="utf-8"))
    for rel, digest in (manifest.get("files") or {}).items():
        target = Path(base) / rel
        if not target.exists() or _sha256_file(target) != digest:
            raise DriftError("fixture drift detected")
    return manifest


# --------------------------------------------------------------------------
# Offline provisioning: Node (npm) and Python (uv / direct venv)
# --------------------------------------------------------------------------

@dataclass
class NodeFixture:
    base: Path
    project_dir: Path
    entry_path: Path
    version: str
    node: str
    npm: str

    def direct_argv(self, *args):
        return [self.node, str(self.entry_path), *args]

    def lean_direct_argv(self, *args):
        return [self.node, str(self.entry_path), "--lean", *args]

    def wrapper_argv(self, *args):
        # npm exec passes trailing args through to the bin entry.
        return [self.npm, "exec", "--offline", "--no", "--",
                SERVER_NAME, *args]


@dataclass
class PythonFixture:
    base: Path
    wheel_path: Path
    console_path: Path
    version: str
    uv: str

    def direct_argv(self, *args):
        return [str(self.console_path), *args]

    def lean_direct_argv(self, *args):
        return [str(self.console_path), "--lean", *args]

    def wrapper_argv(self, *args):
        return [self.uv, "tool", "run", "--offline", "--no-index",
                "--from", str(self.wheel_path), "amber-fixed-demo-py", *args]


def _run_checked(argv, cwd=None, env=None, timeout=180, input_data=None):
    return subprocess.run(argv, cwd=str(cwd) if cwd else None,
                          env=clean_env(env), input=input_data,
                          capture_output=True, text=True, timeout=timeout)


def setup_node_fixture(base: Path, version: str = DEFAULT_VERSION) -> NodeFixture:
    base = Path(base)
    pkg = base / "pkg"
    proj = base / "proj"
    pkg.mkdir(parents=True, exist_ok=True)
    proj.mkdir(parents=True, exist_ok=True)
    entry = pkg / "server.js"
    atomic_write_text(entry, node_server_source(version))
    os.chmod(entry, 0o755)
    atomic_write_text(pkg / "package.json", json.dumps({
        "name": SERVER_NAME, "version": version, "type": "commonjs",
        "bin": {SERVER_NAME: "./server.js"}}))
    atomic_write_text(proj / "package.json", json.dumps({
        "name": "amber-bench-proj", "version": "1.0.0", "private": True}))
    node = shutil.which("node") or "node"
    npm = shutil.which("npm") or "npm"
    env = private_env(base)
    res = _run_checked([npm, "install", "--offline", "--ignore-scripts",
                        "--no-audit", "--no-fund", str(pkg)],
                       cwd=proj, env=env, timeout=120)
    if res.returncode != 0:
        raise RuntimeError("offline npm install of local fixture failed")
    installed = proj / "node_modules" / SERVER_NAME / "server.js"
    write_manifest(pkg, [entry, pkg / "package.json"], version)
    return NodeFixture(base=base, project_dir=proj,
                       entry_path=installed if installed.exists() else entry,
                       version=version, node=node, npm=npm)


def _wheel_record_hash(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    return base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


def build_python_wheel(base: Path, version: str = DEFAULT_VERSION) -> Path:
    base = Path(base)
    base.mkdir(parents=True, exist_ok=True)
    mod = "amber_fixed_demo"
    files = {
        f"{mod}/__init__.py": b"",
        f"{mod}/server.py": python_server_source(version).encode(),
        # Console entry forwards real argv; server.main() reads stdin.
        f"{mod}/cli.py": (
            "import sys\nfrom .server import main\n"
            "def _entry():\n    sys.exit(main(sys.argv[1:]))\n").encode(),
    }
    distinfo = f"{mod}-{version}.dist-info"
    files[f"{distinfo}/METADATA"] = (
        f"Metadata-Version: 2.1\nName: amber-fixed-demo\nVersion: {version}\n"
        ).encode()
    files[f"{distinfo}/WHEEL"] = (b"Wheel-Version: 1.0\nGenerator: amber-bench\n"
                                  b"Root-Is-Purelib: true\nTag: py3-none-any\n")
    files[f"{distinfo}/entry_points.txt"] = (
        b"[console_scripts]\namber-fixed-demo-py = amber_fixed_demo.cli:_entry\n")
    wheel_path = base / f"amber_fixed_demo-{version}-py3-none-any.whl"
    if wheel_path.is_symlink():
        raise IsolationError("refusing symlink write target")
    records = []
    _fd, _tmp = tempfile.mkstemp(dir=str(base), prefix="wheel-", suffix=".tmp")
    os.close(_fd)
    try:
        _zip = zipfile.ZipFile(_tmp, "w", zipfile.ZIP_DEFLATED)
    except BaseException:
        try:
            os.unlink(_tmp)
        except OSError:
            pass
        raise
    with _zip as zf:
        for arc in sorted(files):
            data = files[arc]
            info = zipfile.ZipInfo(arc, date_time=(1980, 1, 1, 0, 0, 0))
            info.external_attr = 0o644 << 16
            zf.writestr(info, data)
            records.append(f"{arc},sha256={_wheel_record_hash(data)},{len(data)}")
        records.append(f"{distinfo}/RECORD,,")
        info = zipfile.ZipInfo(f"{distinfo}/RECORD",
                               date_time=(1980, 1, 1, 0, 0, 0))
        info.external_attr = 0o644 << 16
        zf.writestr(info, ("\n".join(records) + "\n").encode())
    try:
        os.replace(_tmp, wheel_path)
    except BaseException:
        try:
            os.unlink(_tmp)
        except OSError:
            pass
        raise
    _fsync_dir(base)
    return wheel_path


def setup_python_fixture(base: Path, version: str = DEFAULT_VERSION) -> PythonFixture:
    base = Path(base)
    base.mkdir(parents=True, exist_ok=True)
    wheel = build_python_wheel(base, version)
    uv = shutil.which("uv") or "uv"
    env = private_env(base)
    venv = base / "venv"
    python = sys.executable
    res = _run_checked([uv, "venv", "--offline", "--python", python, str(venv)],
                       env=env, timeout=120)
    if res.returncode != 0:
        raise RuntimeError("offline uv venv creation failed")
    res = _run_checked([uv, "pip", "install", "--offline", "--no-index",
                        "--python", str(venv / "bin" / "python"), str(wheel)],
                       env=env, timeout=120)
    if res.returncode != 0:
        raise RuntimeError("offline uv pip install of local wheel failed")
    console = venv / "bin" / "amber-fixed-demo-py"
    if not console.exists():
        raise RuntimeError("direct console entry was not installed")
    src = base / "src" / "amber_fixed_demo"
    src.mkdir(parents=True, exist_ok=True)
    atomic_write_bytes(src / "server.py",
                       python_server_source(version).encode())
    write_manifest(src, [src / "server.py"], version)
    return PythonFixture(base=base, wheel_path=wheel, console_path=console,
                         version=version, uv=uv)


def write_fake_wrapper(base: Path) -> Path:
    base = Path(base)
    base.mkdir(parents=True, exist_ok=True)
    path = base / "fake_wrapper.py"
    atomic_write_text(path, FAKE_WRAPPER_SOURCE)
    os.chmod(path, 0o755)
    return path


def runtime_versions(env=None):
    out = {}
    env = clean_env(env) if env is not None else private_env(
        Path(tempfile.gettempdir()))
    for name, argv in (("node", ["node", "--version"]),
                       ("npm", ["npm", "--version"]),
                       ("uv", ["uv", "--version"])):
        try:
            res = subprocess.run(argv, capture_output=True, text=True,
                                 timeout=15, env=env)
            text = (res.stdout or res.stderr).strip().splitlines()
            out[name] = text[0].strip() if text and res.returncode == 0 else None
        except Exception:
            out[name] = None
    out["python"] = sys.version.split()[0]
    return out


def serve_main(argv=None) -> int:
    """Run this module as the Python fixture server (used by tests)."""
    argv = list(sys.argv[1:] if argv is None else argv)
    ns = argparse.Namespace(version=DEFAULT_VERSION)
    return _serve_python(ns, argv)


def _serve_python(ns, argv) -> int:
    src = python_server_source(ns.version)
    local = {"__name__": "__main__"}
    # Reuse generated source so module-serve and wheel-serve never diverge.
    code = compile(src, "amber_fixed_demo_server.py", "exec")
    old_argv = sys.argv
    sys.argv = ["amber-fixed-demo"] + argv
    try:
        exec(code, local)
    except SystemExit as exc:
        return int(exc.code or 0)
    finally:
        sys.argv = old_argv
    return 0


if __name__ == "__main__":
    # Direct module serve: python3 amber_memory_fixture.py --touch-mib N ...
    _src = python_server_source(DEFAULT_VERSION)
    _local = {"__name__": "__main__"}
    try:
        exec(compile(_src, "amber_fixed_demo_server.py", "exec"), _local)
    except SystemExit as _exc:
        sys.exit(int(_exc.code or 0))
