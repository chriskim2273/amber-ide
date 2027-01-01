"""Drives proccg from outside and checks what it did against ps, /proc and cgroupfs."""
import os, secrets, select, signal, subprocess, sys, threading, time

BIN, TMP = sys.argv[1], sys.argv[2]
HZ = os.sysconf("SC_CLK_TCK")
results = {}


def check(req, ok, what):
    results.setdefault(req, [])
    if not ok:
        results[req].append(what)
        print(f"    failed [{req}]: {what}")


def run(*args, **kw):
    return subprocess.run([BIN, *map(str, args)], capture_output=True, timeout=120, **kw)


def fields(line):
    return dict(w.split("=", 1) for w in line.split(" ") if "=" in w)


def read(path):
    with open(path, "rb") as f:
        return f.read()


def keyed(body, key):
    for line in body.decode(errors="replace").splitlines():
        if line.startswith(key):
            return line[len(key):].split()[0]
    return "-"


def start_of(pid):
    return int(read(f"/proc/{pid}/stat").rsplit(b")", 1)[1].split()[19])


def wait_for(test, seconds=5):
    end = time.time() + seconds
    while time.time() < end:
        if test():
            return True
        time.sleep(0.02)
    return False


def end(children):
    for p in children:
        if p.poll() is None:
            p.kill()
        p.wait()


# ---- 1: twenty processes against ps and /proc --------------------------------
NAMES = [b"a b", b"x)y", b"(p)", b"nl\nname", b"e) S 1 2", b") (", b"tab\there",
         "n\u00e9\u00fc".encode(), b"\xff\xfe x", b"((((", b"))))", b"a\n) R 7 7 7",
         b"fifteen-chars-x", b"longer-than-fifteen-chars", b" lead", b"trail "]


def req1():
    kids, want = [], {}
    d = os.fsencode(TMP) + b"/names"
    os.mkdir(d)
    try:
        for name in NAMES:
            path = d + b"/" + name
            os.symlink(b"/bin/sleep", path)
            p = subprocess.Popen([path, b"60"])
            kids.append(p)
            want[p.pid] = name[:15]
        for i in range(3):
            p = subprocess.Popen(["/bin/sh", "-c",
                                  f"dd if=/dev/zero of='{TMP}/io{i}' bs=64k count={8 + i} conv=fsync 2>/dev/null; "
                                  "n=0; while [ $n -lt 300000 ]; do n=$((n+1)); done; kill -STOP $$; true",
                                  "arg with space", "(paren)", "new\nline"])
            kids.append(p)
        busy = kids[-3:]
        p = subprocess.Popen([sys.executable, "-I", "-c",
                              "import threading,time\nfor _ in range(4): threading.Thread(target=time.sleep,args=(60,)).start()\nb=bytearray(30<<20)\ntime.sleep(60)"])
        kids.append(p)
        threaded = p
        assert len(kids) == 20
        wait_for(lambda: all(read(f"/proc/{p.pid}/stat").rsplit(b")", 1)[1].split()[0] == b"T" for p in busy), 30)
        time.sleep(0.5)
        pids = [p.pid for p in kids]
        def pss(pid):
            return int(keyed(read(f"/proc/{pid}/smaps_rollup"), "Pss:"))

        pss_before = {pid: pss(pid) for pid in pids}
        r = run("proc", *pids)
        check(1, r.returncode == 0, f"proc exit {r.returncode} {r.stderr!r}")
        got = {int(fields(l)["pid"]): fields(l) for l in r.stdout.decode().splitlines()}
        ps = subprocess.run(["ps", "-o", "pid=,ppid=,pgid=,state=,rss=,uid=,nlwp=,times=", "-p", ",".join(map(str, pids))],
                            capture_output=True, text=True).stdout
        table = {int(l.split()[0]): l.split() for l in ps.splitlines()}
        matched = 0
        for pid in pids:
            g, s = got.get(pid), table.get(pid)
            if not g or not s:
                check(1, False, f"pid {pid} missing")
                continue
            before = len(results.get(1, []))
            mine = {"ppid": g["ppid"], "pgid": g["pgrp"], "state": bytes.fromhex(g["state"]).decode(),
                    "rss": g["vmrss"], "uid": g["uid"], "nlwp": g["threads"],
                    "times": str((int(g["utime"]) + int(g["stime"])) // HZ)}
            theirs = dict(zip(["ppid", "pgid", "state", "rss", "uid", "nlwp", "times"], s[1:]))
            check(1, mine == theirs, f"pid {pid}: {mine} != ps {theirs}")
            comm = bytes.fromhex(g["comm"])
            real = read(f"/proc/{pid}/comm")[:-1]
            check(1, comm == real, f"pid {pid}: comm {comm!r} != /proc {real!r}")
            if pid in want:
                check(1, comm == want[pid], f"pid {pid}: comm {comm!r} != started as {want[pid]!r}")
            pscomm = subprocess.run(["ps", "-o", "comm=", "-p", str(pid)], capture_output=True).stdout[:-1]
            if all(32 <= c < 127 for c in comm) and comm == comm.strip():
                check(1, pscomm == comm, f"pid {pid}: comm {comm!r} != ps {pscomm!r}")
            check(1, bytes.fromhex(g["cmdline"]) == read(f"/proc/{pid}/cmdline"), f"pid {pid}: cmdline")
            check(1, int(g["start"]) == start_of(pid), f"pid {pid}: start")
            roll = read(f"/proc/{pid}/smaps_rollup")
            check(1, g["rss"] == keyed(roll, "Rss:"), f"pid {pid}: smaps Rss {g['rss']} != {keyed(roll, 'Rss:')}")
            # Pss shifts when a sharer of a mapped page comes or goes, so it is
            # held between a reading from before the program's and one from after.
            low, high = sorted((pss_before[pid], int(keyed(roll, "Pss:"))))
            check(1, low - 64 <= int(g["pss"]) <= high + 64, f"pid {pid}: Pss {g['pss']} outside {low}..{high}")
            group = read(f"/proc/{pid}/cgroup").decode().split("0::", 1)[1].split("\n")[0]
            check(1, g["group"] == group, f"pid {pid}: cgroup {g['group']} != {group}")
            io = read(f"/proc/{pid}/io")
            for mine_key, key in (("rchar", "rchar:"), ("read", "read_bytes:"), ("write", "write_bytes:")):
                check(1, g[mine_key] == keyed(io, key), f"pid {pid}: io {key} {g[mine_key]} != {keyed(io, key)}")
            matched += len(results.get(1, [])) == before
        writes = [int(got[p.pid]["write"]) for p in busy if p.pid in got]
        check(1, len(writes) == 3 and min(writes) >= 8 * 65536, f"io writes {writes}")
        check(1, got.get(threaded.pid, {}).get("threads") == "5", "thread count")
        print(f"  req1: {matched}/20 processes match ps and /proc")
    finally:
        for p in kids:
            if p.poll() is None:
                p.send_signal(signal.SIGCONT)
        end(kids)


# ---- 2: walking /proc while processes come and go -----------------------------
def req2():
    stop = threading.Event()
    made = [0]

    def churn():
        live = []
        while not stop.is_set():
            live.append(subprocess.Popen(["/bin/true"]))
            made[0] += 1
            if len(live) >= 20:
                live.pop(0).wait()
        end(live)

    for kind, rounds in (("stat", 60), ("full", 8)):
        r = run("walk", kind, rounds)
        print(f"  req2 idle : {r.stdout.decode().strip()}")
        check(2, r.returncode == 0, f"walk exit {r.returncode} {r.stderr!r}")
    threads = [threading.Thread(target=churn) for _ in range(4)]
    for t in threads:
        t.start()
    total = 0
    try:
        for kind, rounds in (("stat", 100), ("full", 12)):
            r = run("walk", kind, rounds)
            line = r.stdout.decode().strip()
            print(f"  req2 churn: {line}")
            check(2, r.returncode == 0, f"walk under churn exit {r.returncode} {r.stderr!r}")
            if r.returncode == 0:
                f = fields(line)
                total += int(f["skipped"])
                check(2, f["alive_skipped"] == "0", "a live process was skipped")
                check(2, int(f["read"]) + int(f["skipped"]) == int(f["seen"]), "counts don't add up")
    finally:
        stop.set()
        for t in threads:
            t.join()
    check(2, total > 0, "no process vanished during a walk, so the skip path was not exercised")
    print(f"  req2: {made[0]} short processes during the walks, {total} vanished mid-walk and were skipped")


# ---- 3: pid plus start time ---------------------------------------------------
def hold(pid, start, between, sig=signal.SIGTERM):
    h = subprocess.Popen([BIN, "hold", str(pid), str(start)], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    first = h.stdout.readline().decode().strip()
    rest = ""
    if first == "held":
        between()
        rest = h.communicate(f"{int(sig)}\n".encode(), timeout=10)[0].decode().strip()
    else:
        h.communicate(timeout=10)
    return first, rest


REUSE = r"""
import os, subprocess, sys, time
sys.path.insert(0, sys.argv[2])
BIN = sys.argv[1]
def start(pid):
    return int(open(f"/proc/{pid}/stat","rb").read().rsplit(b")",1)[1].split()[19])
a = subprocess.Popen(["/bin/sleep","60"]); pid, old = a.pid, start(a.pid)
a.kill(); a.wait(); time.sleep(0.05)
open("/proc/sys/kernel/ns_last_pid","w").write(str(pid-1))
b = subprocess.Popen(["/bin/sleep","60"])
try:
    assert b.pid == pid, ("pid not reused", pid, b.pid)
    r = subprocess.run([BIN,"hold",str(pid),str(old)], input=b"15\n", capture_output=True, timeout=10)
    time.sleep(0.1)
    print("same_pid=%s alive=%s out=%s" % (b.pid == pid, b.poll() is None, r.stdout.decode().strip().replace(" ", ",")))
finally:
    b.kill(); b.wait()
"""


def req3():
    kids = [subprocess.Popen(["/bin/sleep", "60"]) for _ in range(3)]
    try:
        a, b, c = kids
        first, rest = hold(a.pid, start_of(a.pid), lambda: None)
        check(3, (first, rest) == ("held", "sent=ok"), f"signal: {first} {rest}")
        check(3, a.wait(timeout=5) == -15, "target did not get SIGTERM")
        first, _ = hold(b.pid, start_of(b.pid) - 1, lambda: None)
        check(3, first.startswith("refused=other-process"), f"wrong start time accepted: {first}")
        check(3, b.poll() is None, "wrong start time still signalled")
        first, rest = hold(c.pid, start_of(c.pid), lambda: (c.kill(), c.wait()))
        check(3, (first, rest) == ("held", "sent=NoProcess"), f"after exit: {first} {rest}")
    finally:
        end(kids)
    r = subprocess.run(["unshare", "-Urfp", "--mount-proc", sys.executable, "-I", "-c", REUSE, BIN, TMP],
                       capture_output=True, text=True, timeout=60)
    print(f"  req3 real pid reuse: {r.stdout.strip() or r.stderr.strip()[-300:]}")
    check(3, "same_pid=True alive=True out=refused=other-process" in r.stdout, "reused pid was not refused")


# ---- 4 to 8: inside a delegated unit ------------------------------------------
def unit_env():
    env = {"PATH": "/usr/bin:/bin"}
    uid = os.getuid()
    env["XDG_RUNTIME_DIR"] = f"/run/user/{uid}"
    env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path=/run/user/{uid}/bus"
    return env


def cg():
    unit = f"blood-spike-{secrets.token_hex(6)}"
    tick = f"{TMP}/tick"
    cmd = ["systemd-run", "--user", "--quiet", "--collect", "--wait", "--pipe", f"--unit={unit}",
           "-p", "Delegate=yes", "-p", "OOMPolicy=continue", "-p", "MemoryMax=1G", "-p", "MemorySwapMax=0",
           "-p", "RuntimeMaxSec=90", "/usr/bin/env", "-i", "PATH=/usr/bin:/bin", BIN, "cg", BIN, tick]
    p = subprocess.Popen(cmd, env=unit_env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, bufsize=0)
    v, gates, buf = {}, [], b""

    def g(name):
        return read(f"{v['ROOT']}/{name}").decode().strip()

    def size():
        return os.path.getsize(tick) if os.path.exists(tick) else 0

    def procs(group):
        return [int(x) for x in g(f"{group}/cgroup.procs").split()]

    def unified(pid):
        return "/sys/fs/cgroup" + read(f"/proc/{pid}/cgroup").decode().split("0::", 1)[1].strip()

    def at(name):
        root = v["ROOT"]
        if name == "placed":
            check(4, unit in root, "not in own unit")
            check(4, v["early_child_enable"] == "NoEntry", f"child enable before parent: {v['early_child_enable']}")
            check(4, v["early_root_enable"] == "Busy", f"enable with processes inside: {v['early_root_enable']}")
            check(4, "memory" in g("cgroup.subtree_control").split(), "root subtree_control")
            check(4, g("session-1/cgroup.subtree_control") == "memory", "session subtree_control")
            check(4, procs("") == [], "root still holds processes")
            check(4, unified(v["supervisor_pid"]) == f"{root}/session-1/supervisor", "supervisor not moved")
            for k in ("ticker_pid", "bystander_pid"):
                check(4, unified(v[k]) == f"{root}/session-1/workload", f"{k} not moved")
        elif name == "limits":
            w = "session-1/workload"
            for f, want in (("memory.max", 256), ("memory.high", 192), ("memory.swap.max", 32)):
                check(4, g(f"{w}/{f}") == str(want << 20), f"{f} = {g(f'{w}/{f}')}")
            check(4, int(v["memory.current"]) > 0, "memory.current")
            check(4, v["memory.events.oom_kill"] == "0", "memory.events")
            check(4, int(v["memory.stat.anon"]) >= 16 << 20, f"memory.stat anon {v['memory.stat.anon']}")
        elif name == "frozen":
            check(5, v.get("frozen") == "true", "cgroup.events never said frozen")
            one, cpu = size(), read(f"/proc/{v['ticker_pid']}/stat").rsplit(b")", 1)[1].split()[11:13]
            time.sleep(0.5)
            check(5, one > 0 and size() == one, f"ticker moved while frozen: {one} -> {size()}")
            check(5, read(f"/proc/{v['ticker_pid']}/stat").rsplit(b")", 1)[1].split()[11:13] == cpu, "cpu time moved")
            v["frozen_size"] = one
        elif name == "thawed":
            check(5, v.get("thawed") == "true", "did not thaw")
            check(5, wait_for(lambda: size() > v["frozen_size"] + 10, 3), "ticker did not continue")
        elif name == "oom":
            w = "session-1/workload"
            print("  req6 saw: " + " ".join(f"{x}={v.get(x)}" for x in ("hog_exit", "oom_kill", "local_oom_kill", "holder_running", "bystander_running", "after_oom")))
            print("  req6 events: " + g(f"{w}/memory.events").replace("\n", " "))
            check(6, v["hog_exit"] == "signal:9", f"hog {v['hog_exit']}")
            check(6, g(f"{w}/memory.max") == str(64 << 20), "memory.max")
            check(6, keyed(read(f"{root}/{w}/memory.events"), "oom_kill ") == "1", "memory.events oom_kill")
            check(6, (v["oom_kill"], v["local_oom_kill"]) == ("1", "1"), "program did not report the kill")
            check(6, v["holder_running"] == v["bystander_running"] == "true", "others were ended")
            check(6, int(v["holder_pid"]) in procs(w), "idle neighbour left the limited group")
            check(6, unified(v["supervisor_pid"]).endswith("/supervisor") and os.path.exists(f"/proc/{v['supervisor_pid']}/stat"), "supervisor gone")
            check(6, v["after_oom"] == "code:0", f"no new work after the kill: {v['after_oom']}")
            check(7, v.get("oom_score_adj") == "500", f"oom_score_adj {v.get('oom_score_adj')}")
        elif name == "before_kill":
            want = {"ENOENT": "NoEntry", "EACCES": "Denied", "EACCES_oom": "Denied", "EBUSY": "Busy",
                    "ESRCH": "NoProcess", "ESRCH_pidfd": "NoProcess"}
            for k, w in want.items():
                check(8, v.get(k) == w, f"{k} arrived as {v.get(k)}")
            check(7, v["late_first"] == "Busy" and int(v["late_retries"]) > 0, f"EBUSY retry: {v['late_first']} {v['late_retries']}")
            inside = procs("session-1/workload")
            check(7, len(inside) >= 3, f"tree in workload: {inside}")
            v["inside"] = [(x, start_of(x)) for x in inside + procs("session-1/supervisor")]
        elif name == "removed":
            check(7, "retries" in v, "directories not removed")
            check(7, not os.path.exists(f"{root}/session-1") and not os.path.exists(f"{root}/_daemon"), "directory left")
            for pid, start in v["inside"]:
                try:
                    gone = start_of(pid) != start
                except OSError:
                    gone = True
                check(7, gone, f"pid {pid} survived cgroup.kill")
            check(7, (v["ticker"], v["bystander"], v["holder"], v["supervisor"]) == ("signal:9",) * 4, "not ended by cgroup.kill")

    deadline = time.time() + 60
    try:
        while time.time() < deadline:
            if b"\n" not in buf:
                if not select.select([p.stdout], [], [], 1)[0]:
                    continue
                chunk = os.read(p.stdout.fileno(), 4096)
                if not chunk:
                    break
                buf += chunk
                continue
            line, buf = buf.split(b"\n", 1)
            line = line.decode()
            if line.startswith("GATE "):
                name = line[5:]
                try:
                    at(name)
                except Exception as e:
                    check({"placed": 4, "limits": 4, "frozen": 5, "thawed": 5, "oom": 6}.get(name, 7), False, f"{name}: {e!r}")
                gates.append(name)
                p.stdin.write(b"go\n")
            elif line.startswith("ROOT "):
                v["ROOT"] = line[5:]
            else:
                for word in line.split(" "):
                    if "=" in word:
                        k, val = word.split("=", 1)
                        v[k] = val
        p.stdin.close()
        err = p.stderr.read().decode()
        code = p.wait(timeout=30)
    finally:
        if p.poll() is None:
            p.kill()
        subprocess.run(["systemctl", "--user", "stop", f"{unit}.service"], env=unit_env(), capture_output=True)
        subprocess.run(["systemctl", "--user", "reset-failed", f"{unit}.service"], env=unit_env(), capture_output=True)
    want = ["placed", "limits", "frozen", "thawed", "oom", "before_kill", "removed"]
    for name in want[len(gates):]:
        req = {"placed": 4, "limits": 4, "frozen": 5, "thawed": 5, "oom": 6, "before_kill": 8, "removed": 7}[name]
        check(req, False, f"gate {name} not reached; exit {code}: {err.strip()[-400:]}")
    if code != 0:
        check(7, False, f"unit exit {code}: {err.strip()[-400:]}")
    print(f"  unit {unit}: frozen after {v.get('us')} us, EBUSY retries on the late leaf {v.get('late_retries')}, removal retries {v.get('retries')}")


TITLES = {1: "parse /proc and match ps", 2: "walk /proc under churn", 3: "pid+start identity with pidfd",
          4: "delegated leaves, controllers, limits", 5: "cgroup.freeze", 6: "OOM ends the child only",
          7: "oom_score_adj, cgroup.kill, removal", 8: "distinct kernel errors"}
for reqs, fn in (((1,), req1), ((2,), req2), ((3,), req3), ((4, 5, 6, 7, 8), cg)):
    for r in reqs:
        results.setdefault(r, [])
    try:
        fn()
    except Exception as e:
        for r in reqs:
            check(r, False, f"{type(e).__name__}: {e}")
for r in sorted(TITLES):
    print(f"{'PASS' if not results[r] else 'FAIL'} {r} {TITLES[r]}")
sys.exit(1 if any(results.values()) else 0)
