import os, random, re, select, signal, subprocess, sys, threading, time, traceback

BIN, WORK = sys.argv[1], sys.argv[2]
LIVE = []


class Fail(Exception):
    pass


def need(cond, msg):
    if not cond:
        raise Fail(msg)


class Proc:
    def __init__(self, args, preexec=None):
        self.p = subprocess.Popen([BIN] + args, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL,
                                  preexec_fn=preexec, start_new_session=True)
        LIVE.append(self.p)
        self.lines, self.cv = [], threading.Condition()
        self.t = threading.Thread(target=self._pump, daemon=True)
        self.t.start()

    def _pump(self):
        for raw in self.p.stderr:
            with self.cv:
                self.lines.append(raw.decode("utf-8", "replace").rstrip("\n"))
                self.cv.notify_all()

    def wait_for(self, pat, timeout=10.0, start=0):
        end = time.monotonic() + timeout
        rx = re.compile(pat)
        with self.cv:
            i = start
            while True:
                while i < len(self.lines):
                    m = rx.search(self.lines[i])
                    if m:
                        return m
                    i += 1
                left = end - time.monotonic()
                if left <= 0:
                    raise Fail("timeout waiting for %r; last lines %r" % (pat, self.lines[-6:]))
                self.cv.wait(left)

    def count(self, pat):
        with self.cv:
            return sum(1 for l in self.lines if re.search(pat, l))

    def mark(self):
        with self.cv:
            return len(self.lines)

    def sig(self, s):
        os.kill(self.p.pid, s)

    def wait(self, timeout=10.0):
        rc = self.p.wait(timeout)
        self.t.join(5)
        return rc

    def stop(self):
        if self.p.poll() is None:
            try:
                os.killpg(self.p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.p.wait()


class Daemon(Proc):
    def __init__(self, name, interval=20, size=4096, slow=0, preexec=None):
        self.dir = os.path.join(WORK, name)
        os.makedirs(self.dir, exist_ok=True)
        fifo = os.path.join(self.dir, "cmd")
        if not os.path.exists(fifo):
            os.mkfifo(fifo)
        super().__init__(["daemon", self.dir, str(interval), str(size), str(slow)], preexec)
        self.wait_for(r"^ready ")
        self.cmdfd = os.open(fifo, os.O_WRONLY)

    def cmd(self, line):
        data = (line + "\n").encode()
        while data:
            data = data[os.write(self.cmdfd, data):]

    def stop(self):
        super().stop()
        try:
            os.close(self.cmdfd)
        except OSError:
            pass


def read_snap(path):
    data = open(path, "rb").read()
    m = re.match(rb"gen=(\d+) len=(\d+)\n", data)
    need(m, "torn header in %s (%d bytes)" % (path, len(data)))
    gen, n = int(m.group(1)), int(m.group(2))
    tail = b"\nEND %d\n" % gen
    need(len(data) == m.end() + n + len(tail) and data.endswith(tail), "torn file %s: %d bytes" % (path, len(data)))
    body = data[m.end():m.end() + n]
    need(body == body[:1] * n, "mixed content in %s" % path)
    return gen


def complete_set(d):
    gens = [read_snap(os.path.join(d.dir, "session-%d.snap" % i)) for i in range(4)]
    need(len(set(gens)) == 1, "files from different snapshots: %r" % gens)
    return gens[0]


def status(pid):
    out = {}
    for line in open("/proc/%d/status" % pid):
        k, _, v = line.partition(":")
        out[k] = v.strip()
    return out


def mask(st, key):
    return int(st[key], 16)


def bit(n):
    return 1 << (n - 1)


def children(pid):
    found = []
    for name in os.listdir("/proc"):
        if name.isdigit():
            try:
                stat = open("/proc/%s/stat" % name, "rb").read().decode("latin-1")
            except OSError:
                continue
            rest = stat[stat.rfind(")") + 2:].split()
            if int(rest[1]) == pid:
                found.append((int(name), rest[0]))
    return found


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def until(fn, msg, timeout=5.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        v = fn()
        if v:
            return v
        time.sleep(0.002)
    raise Fail("timeout: " + msg)


# 1
def r1():
    times = []
    for i in range(10):
        d = Daemon("r1-%d" % i, interval=20, size=256 * 1024)
        d.cmd("ping a")
        d.wait_for(r"^pong a ")
        d.wait_for(r"^snapshot-end periodic")
        tasks = os.listdir("/proc/%d/task" % d.p.pid)
        waits = [open("/proc/%d/task/%s/wchan" % (d.p.pid, t)).read() for t in tasks]
        need(len(tasks) >= 4 and any("pipe" in w for w in waits), "no thread blocked in a read: %r" % waits)
        time.sleep(0.05)
        t0 = time.monotonic()
        d.sig(signal.SIGTERM)
        rc = d.wait()
        times.append(time.monotonic() - t0)
        need(rc == 0, "exit %r" % rc)
        need(times[-1] < 1.0, "took %.3fs" % times[-1])
        final = int(d.wait_for(r"^snapshot-end final gen=(\d+) failed=0").group(1))
        need(complete_set(d) == final, "files are not the final snapshot")
        d.stop()
    return "10 runs, exit 0, max %.0f ms, 4 files of 256 KiB each" % (max(times) * 1000)


# 2
def r2():
    rng = random.Random()
    name = "r2"
    mid = checked = 0
    for i in range(150):
        d = Daemon(name, interval=0, size=256 * 1024)
        d.wait_for(r"^snapshot-begin ")
        time.sleep(rng.random() * 0.03)
        d.sig(signal.SIGKILL)
        d.wait()
        d.stop()
        if d.count("^snapshot-begin") > d.count("^snapshot-end"):
            mid += 1
        need(d.count(r"failed=[1-9]") == 0, "a write failed")
        for k in range(4):
            path = os.path.join(d.dir, "session-%d.snap" % k)
            if os.path.exists(path):
                read_snap(path)
                checked += 1
    need(mid >= 50, "only %d kills landed inside a snapshot" % mid)
    left = [f for f in os.listdir(os.path.join(WORK, name)) if f.endswith(".tmp")]
    need(all(re.fullmatch(r"session-\d\.snap\.\d+\.\d+\.tmp", f) for f in left), "odd temp names %r" % left[:3])
    # The order of the durable write, seen from the kernel.
    order = "strace not available"
    if subprocess.run(["sh", "-c", "command -v strace"], capture_output=True).returncode == 0:
        sdir = os.path.join(WORK, "r2s")
        os.makedirs(sdir)
        os.mkfifo(os.path.join(sdir, "cmd"))
        out = os.path.join(WORK, "strace.txt")
        p = subprocess.Popen(["strace", "-f", "-y", "-e", "trace=open,openat,fsync,rename,renameat,renameat2", "-o", out,
                              BIN, "daemon", sdir, "50", "64", "0"], stderr=subprocess.PIPE, start_new_session=True)
        LIVE.append(p)
        for raw in p.stderr:
            if raw.startswith(b"snapshot-end"):
                break
        os.killpg(p.pid, signal.SIGKILL)
        p.wait()
        text = open(out).read()
        if "ready" not in text and "session-0" not in text:
            order = "strace could not trace here"
        else:
            want = [r"open(?:at)?\([^\n]*session-0\.snap\.\d+\.\d+\.tmp\"[^\n]*O_CREAT\|O_EXCL",
                    r"fsync\(\d+<[^\n]*\.tmp>", r"rename\w*\([^\n]*\.tmp\"[^\n]*session-0\.snap\"",
                    r"fsync\(\d+<[^\n>]*r2s>"]
            pos = 0
            for w in want:
                m = re.compile(w).search(text, pos)
                need(m, "missing or out of order in strace: %s" % w)
                pos = m.end()
            order = "strace: O_EXCL tmp, fsync, rename, dir fsync"
    return "150 SIGKILLs (%d mid-snapshot), %d targets all whole, %d tmp leftovers; %s" % (mid, checked, len(left), order)


# 3
def r3():
    for i in range(5):
        d = Daemon("r3-%d" % i, interval=10, size=64 * 1024, slow=100)
        d.wait_for(r"^snapshot-begin periodic")
        time.sleep(0.15)
        d.sig(signal.SIGTERM)
        time.sleep(0.05)
        d.sig(signal.SIGTERM)  # while the periodic one still runs
        d.wait_for(r"^snapshot-begin final")
        time.sleep(0.05)
        d.sig(signal.SIGTERM)  # and inside the final one
        d.sig(signal.SIGINT)
        need(d.wait() == 0, "exit %r" % d.p.returncode)
        need(d.count("^snapshot-begin final") == 1 and d.count("^snapshot-end final .*failed=0") == 1, "not one final snapshot")
        tail = d.lines[next(j for j, l in enumerate(d.lines) if l.startswith("snapshot-end final")):]
        need(not any(l.startswith("snapshot-begin") for l in tail), "a snapshot started after the final one")
        final = int(d.wait_for(r"^snapshot-end final gen=(\d+)").group(1))
        need(complete_set(d) == final, "files are not the final snapshot")
        d.stop()
    return "5 runs: SIGTERM mid-snapshot, again, and during the final one: one final set, exit 0"


# 4
def r4():
    d = Daemon("r4")
    gate = os.path.join(d.dir, "gate")
    want = {}
    for i in range(200):
        stamp = "date +%%s%%N > %s/at-c%d" % (d.dir, i)
        if i % 3 == 0:
            sig = [9, 15, 2, 1][(i // 3) % 4]
            want["c%d" % i] = "signal=%d" % sig
            d.cmd("spawn c%d %s; kill -%d $$" % (i, stamp, sig))
        else:
            want["c%d" % i] = "code=%d" % (i % 251)
            d.cmd("spawn c%d %s; exit %d" % (i, stamp, i % 251))
    for i in range(200):
        d.wait_for(r"^reaped c%d " % i, timeout=20)
    for n in range(20):
        os.mkfifo(gate + str(n))
        a, b = "p%da" % n, "p%db" % n
        want[a], want[b] = "code=7", "signal=9"
        d.cmd("spawn %s read x < %s%d; exit 7" % (a, gate, n))
        d.cmd("spawn %s read x < %s%d; kill -9 $$" % (b, gate, n))
        d.wait_for(r"^spawned %s " % b)
        pids = [int(d.wait_for(r"^spawned %s pid=(\d+)" % x).group(1)) for x in (a, b)]
        # both blocked in open() for reading
        until(lambda: all("partner" in open("/proc/%d/wchan" % p).read() for p in pids), "both at the gate")
        fd = os.open(gate + str(n), os.O_WRONLY)
        os.close(fd)  # both readers see EOF at once
        d.wait_for(r"^reaped %s " % a)
        d.wait_for(r"^reaped %s " % b)
    pidmap = {m.group(1): int(m.group(2)) for m in (re.match(r"spawned (\S+) pid=(\d+)", l) for l in d.lines) if m}
    got, lat = {}, []
    for l in d.lines:
        m = re.match(r"reaped (\S+) pid=(\d+) (\S+) t=(\d+)", l)
        if m:
            name = m.group(1)
            need(name not in got, "reaped twice: " + name)
            need(pidmap[name] == int(m.group(2)), "wrong pid for " + name)
            got[name] = m.group(3)
            if name.startswith("c"):
                lat.append((int(m.group(4)) - int(open("%s/at-%s" % (d.dir, name)).read())) / 1e6)
    bad = {k: (v, got.get(k)) for k, v in want.items() if got.get(k) != v}
    need(not bad, "mismatches: %r" % list(bad.items())[:5])
    left = children(d.p.pid)
    need(not left, "children left (zombies or running): %r" % left[:5])
    need(max(lat) < 250, "slowest reap %.1f ms" % max(lat))
    d.sig(signal.SIGTERM)
    need(d.wait() == 0, "exit")
    d.stop()
    lat.sort()
    return "240 children matched (20 simultaneous pairs), 0 zombies; last-command-to-reaped median %.1f ms, max %.1f ms" % (
        lat[len(lat) // 2], lat[-1])


class Sup(Proc):
    def __init__(self, name, fallback="exec sleep 30", preexec=None):
        self.dir = os.path.join(WORK, name)
        os.makedirs(self.dir, exist_ok=True)
        super().__init__(["supervise", "cat /proc/$$/status > %s/child-status; exec sleep 1000" % self.dir, fallback], preexec)
        self.wait_for(r"^child pid=")

    def kids(self):
        return [p for p, s in children(self.p.pid) if s != "Z"]

    def current(self):
        with self.cv:
            for l in reversed(self.lines):
                m = re.match(r"child pid=(\d+)", l)
                if m:
                    return int(m.group(1))

    def all_pids(self):
        return [int(l.split("=")[1]) for l in list(self.lines) if l.startswith("child pid=")]


# 5
def r5():
    s = Sup("r5")
    first = s.current()
    s.sig(signal.SIGUSR1)
    s.wait_for(r"^parked")
    until(lambda: not children(s.p.pid), "no child while parked")
    need(not alive(first), "child survived suspend")
    m = s.mark()
    s.sig(signal.SIGUSR2)
    s.wait_for(r"^child pid=", start=m)
    # announced end: SIGURG immediately followed by the kill
    for i in range(50):
        pid = s.current()
        until(lambda: alive(pid), "child")
        m = s.mark()
        s.sig(signal.SIGURG)
        os.kill(pid, signal.SIGTERM)
        got = s.wait_for(r"^child-ended (\S+) class=(\S+)", start=m)
        need(got.group(2) == "ended", "round %d classified %s" % (i, got.group(2)))
        s.wait_for(r"^child pid=", start=m)
    # the same death without the announcement is a crash
    m = s.mark()
    os.kill(s.current(), signal.SIGTERM)
    need(s.wait_for(r"class=(\S+)", start=m).group(1) == "crash", "unannounced death")
    s.wait_for(r"^child pid=", start=m)
    # suspend and resume back to back
    for i in range(50):
        old, m = s.current(), s.mark()
        s.sig(signal.SIGUSR1)
        s.sig(signal.SIGUSR2)
        s.wait_for(r"^resumed", start=m)
        s.wait_for(r"^child pid=", start=m)
        need(not alive(old), "old child alive")
        until(lambda: s.kids() == [s.current()], "exactly one child after pair %d" % i)
    # floods, then a definite command each way
    rng = random.Random()
    for round_ in range(10):
        for i in range(200):
            s.sig(rng.choice([signal.SIGUSR1, signal.SIGUSR2, signal.SIGURG]))
        time.sleep(0.25)
        s.sig(signal.SIGUSR1)
        time.sleep(0.15)
        need(s.p.poll() is None, "supervisor died")
        need(not children(s.p.pid), "round %d: not parked after SIGUSR1" % round_)
        s.sig(signal.SIGUSR2)
        until(lambda: s.kids() == [s.current()], "one running child after SIGUSR2")
        time.sleep(0.05)
        need(s.kids() == [s.current()], "child did not stay")
    pids = s.all_pids()
    need(not any(alive(p) for p in pids[:-1]), "a replaced child is still alive")
    need(s.count("shell-fallback|exhausted|class=user-quit") == 0, "left supervision")
    cur = s.current()
    s.stop()
    return "park/resume, 50 URG+kill all 'ended', 50 back-to-back USR1+USR2, 10x200-signal floods; %d children, never two" % len(pids)


def hostile():
    # What a parent might leak into us: ignored and blocked signals.
    signal.signal(signal.SIGHUP, signal.SIG_DFL)
    for s in (signal.SIGQUIT, signal.SIGUSR1, signal.SIGWINCH):
        signal.signal(s, signal.SIG_IGN)
    signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR2, signal.SIGALRM])


def clean_child(st, who):
    for k in ("SigBlk", "SigIgn", "SigCgt"):
        need(mask(st, k) == 0, "%s %s=%s" % (who, k, st[k]))


# 6
def r6():
    d = Daemon("r6", preexec=hostile)
    own = status(d.p.pid)
    need(mask(own, "SigBlk") & bit(15) and mask(own, "SigIgn") & bit(13) and mask(own, "SigIgn") & bit(10),
         "test is vacuous: %s %s" % (own["SigBlk"], own["SigIgn"]))
    out = os.path.join(d.dir, "st")
    d.cmd("spawn st exec cat /proc/self/status > %s" % out)
    d.wait_for(r"^reaped st .* code=0")
    clean_child(dict((l.split(":")[0], l.split(":")[1].strip()) for l in open(out)), "daemon child")
    d.stop()
    s = Sup("r6s", preexec=hostile)
    until(lambda: s.kids() and open("/proc/%d/comm" % s.current()).read() == "sleep\n", "child")
    clean_child(status(s.current()), "supervisor child")
    parent = status(s.p.pid)
    s.stop()
    return "child SigBlk/SigIgn/SigCgt all 0 (daemon had SigBlk=%s SigIgn=%s; supervisor SigBlk=%s SigIgn=%s)" % (
        own["SigBlk"].lstrip("0"), own["SigIgn"].lstrip("0"), parent["SigBlk"].lstrip("0"), parent["SigIgn"].lstrip("0"))


def default_sigs():
    for s in (signal.SIGHUP, signal.SIGINT, signal.SIGQUIT):
        signal.signal(s, signal.SIG_DFL)


# 7
def r7():
    d = Daemon("r7int", preexec=default_sigs)
    d.sig(signal.SIGINT)
    need(d.wait() == 0, "SIGINT exit %r" % d.p.returncode)
    need(complete_set(d) == int(d.wait_for(r"^snapshot-end final gen=(\d+)").group(1)), "SIGINT snapshot")
    d.stop()
    d = Daemon("r7hup", preexec=default_sigs, interval=100000)
    d.sig(signal.SIGHUP)
    need(d.wait() == -signal.SIGHUP, "SIGHUP exit %r" % d.p.returncode)
    need(d.count("snapshot-begin") == 0, "SIGHUP made a snapshot")
    d.stop()
    d = Daemon("r7pipe", preexec=default_sigs)
    need(mask(status(d.p.pid), "SigIgn") & bit(13), "SIGPIPE not ignored")
    d.cmd("pipe")
    d.wait_for(r"^pipe errno=32")
    d.sig(signal.SIGPIPE)
    d.cmd("ping p")
    d.wait_for(r"^pong p ")
    d.stop()
    # supervisor
    fbs = os.path.join(WORK, "fb-status")
    s = Sup("r7sup", "exec cat /proc/self/status > %s" % fbs, preexec=default_sigs)
    st = status(s.p.pid)
    for n in (2, 3, 13):
        need(mask(st, "SigIgn") & bit(n), "supervisor does not ignore %d" % n)
    child = s.current()
    s.sig(signal.SIGINT)
    s.sig(signal.SIGQUIT)
    s.sig(signal.SIGPIPE)
    time.sleep(0.2)
    need(s.p.poll() is None and alive(child) and s.current() == child, "INT/QUIT/PIPE disturbed the supervisor")
    os.kill(child, signal.SIGINT)
    need(s.wait_for(r"class=(\S+)").group(1) == "user-quit", "child SIGINT")
    s.wait_for(r"^shell-fallback")
    need(s.wait() == 0, "fallback exit %r" % s.p.returncode)
    after = dict((l.split(":")[0], l.split(":")[1].strip()) for l in open(fbs))
    need(mask(after, "SigBlk") == 0, "fallback SigBlk " + after["SigBlk"])
    need(mask(after, "SigIgn") == bit(10) | bit(12), "fallback SigIgn " + after["SigIgn"])
    s.stop()
    s = Sup("r7hups", preexec=default_sigs)
    child = s.current()
    s.sig(signal.SIGHUP)
    need(s.wait() == -signal.SIGHUP, "supervisor SIGHUP")
    os.killpg(s.p.pid, signal.SIGKILL) if alive(child) else None
    return "daemon INT=final snapshot, HUP=default death, PIPE ignored (EPIPE); supervisor ignores INT/QUIT/PIPE, dies on HUP, fallback shell ignores only USR1/USR2"


def threads_fds(pid):
    st = status(pid)
    return int(st["Threads"]), len(os.listdir("/proc/%d/fd" % pid)), int(st["VmRSS"].split()[0]), int(st["VmSize"].split()[0])


def conn(d, name, what):
    path = os.path.join(d.dir, name)
    os.mkfifo(path)
    r = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    d.cmd("conn %s %s %s" % (name, what, path))
    return r, path


# 8
def r8():
    d = Daemon("r8", interval=50)
    d.cmd("ping 0")
    d.wait_for(r"^pong 0 ")
    base = threads_fds(d.p.pid)
    r, path = conn(d, "k0", "boom")
    code = d.wait_for(r"^conn-reaped k0 trap=(\d+)").group(1)
    need(code != "0", "did not trap")
    need(os.read(r, 1) == b"", "client did not get EOF")
    os.close(r)
    r, _ = conn(d, "k1", "ok")
    d.wait_for(r"^conn-reaped k1 trap=0")
    os.close(r)
    for i in range(200):
        r, path = conn(d, "n%d" % i, "boom")
        d.wait_for(r"^conn-reaped n%d trap=%s" % (i, code))
        need(os.read(r, 1) == b"", "no EOF")
        os.close(r)
        os.unlink(path)
    d.cmd("ping 1")
    d.wait_for(r"^pong 1 ")
    m = d.mark()
    d.wait_for(r"^snapshot-end periodic", start=m)
    after = threads_fds(d.p.pid)
    need(after[0] == base[0], "threads %d -> %d" % (base[0], after[0]))
    need(after[1] == base[1], "fds %d -> %d" % (base[1], after[1]))
    d.sig(signal.SIGTERM)
    need(d.wait() == 0, "exit after traps")
    complete_set(d)
    d.stop()
    return ("202 conns, 201 trapped (code %s), daemon kept serving, fds and threads back to baseline, clean exit; "
            "abandoned heap: RSS %d -> %d KiB, VmSize %d -> %d KiB" % (code, base[2], after[2], base[3], after[3]))


def info_poison():
    d = Daemon("poison", interval=50)
    r, _ = conn(d, "l", "locked")
    d.wait_for(r"^conn-reaped l trap=")
    os.close(r)
    d.cmd("ping z")
    time.sleep(0.3)
    answered = d.count(r"^pong z") > 0
    d.sig(signal.SIGTERM)
    rc = d.wait()
    d.stop()
    print("INFO trap while holding the state lock: process survives, lock poisoned; ping answered=%s, SIGTERM exit=%d" % (answered, rc))


failed = 0
for n, fn in enumerate([r1, r2, r3, r4, r5, r6, r7, r8], 1):
    try:
        print("PASS %d %s" % (n, fn()), flush=True)
    except Exception as e:
        failed += 1
        where = "" if isinstance(e, Fail) else " " + traceback.format_exc().splitlines()[-3].strip()
        print("FAIL %d %s%s" % (n, e, where), flush=True)
    finally:
        for p in LIVE:
            if p.poll() is None:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                p.wait()
        LIVE.clear()
try:
    info_poison()
except Exception as e:
    print("INFO poison probe failed: %s" % e)
finally:
    for p in LIVE:
        if p.poll() is None:
            p.kill()
            p.wait()
sys.exit(1 if failed else 0)
