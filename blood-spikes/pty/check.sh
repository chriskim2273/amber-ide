#!/usr/bin/env bash
# Drive the pty spike from outside. Usage: ./check.sh [binary]
# Without a binary, builds one with 'blood build'. Prints PASS/FAIL per requirement.
set -u
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/ptyspike.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT
bin=${1:-}
if [ -z "$bin" ]; then
    bin=$work/ptyspike
    (cd "$here" && blood build -o "$bin") >"$work/build.log" 2>&1 || { cat "$work/build.log"; exit 1; }
fi
bin=$(readlink -f "$bin")
python3 -I - "$bin" "$work" <<'PY'
import hashlib, os, re, select, signal, subprocess, sys, time, uuid

BIN, WORK = sys.argv[1], sys.argv[2]
MARK = "PTYSPIKE_MARK=" + uuid.uuid4().hex
results = {}


def procs():
    return [int(p) for p in os.listdir("/proc") if p.isdigit()]


def stat(pid):
    try:
        s = open(f"/proc/{pid}/stat").read()
    except OSError:
        return None
    f = s[s.rindex(")") + 2:].split()
    return dict(state=f[0], ppid=int(f[1]), pgrp=int(f[2]), sid=int(f[3]), tpgid=int(f[5]))


def marked():
    out = []
    for p in procs():
        try:
            if MARK.encode() in open(f"/proc/{p}/environ", "rb").read().split(b"\0"):
                out.append(p)
        except OSError:
            pass
    return out


def fds(pid):
    d = {}
    for n in os.listdir(f"/proc/{pid}/fd"):
        try:
            d[int(n)] = os.readlink(f"/proc/{pid}/fd/{n}")
        except OSError:
            pass
    return d


class Driver:
    def __init__(self, *args, env=None, pass_fds=()):
        e = dict(os.environ)
        e.update(env or {})
        k, v = MARK.split("=")
        e[k] = v
        self.p = subprocess.Popen([BIN, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, env=e, pass_fds=pass_fds)
        self.pid = self.p.pid
        self.buf = b""

    def until(self, pattern, timeout=60):
        end = time.time() + timeout
        while True:
            m = re.search(pattern, self.buf, re.M)
            if m:
                self.buf = self.buf[m.end():]
                return m
            left = end - time.time()
            if left <= 0 or not select.select([self.p.stdout], [], [], left)[0]:
                raise AssertionError(f"timeout waiting for {pattern!r}; have {self.buf[-400:]!r}")
            chunk = os.read(self.p.stdout.fileno(), 65536)
            if not chunk:
                err = self.p.stderr.read()[-600:]
                raise AssertionError(f"driver ended (rc={self.p.wait()}) before {pattern!r}; "
                                     f"have {self.buf[-400:]!r} stderr={err!r}")
            self.buf += chunk

    def go(self):
        self.p.stdin.write(b"go\n")
        self.p.stdin.flush()

    def end(self, timeout=30):
        self.p.stdin.close()
        rc = self.p.wait(timeout)
        assert rc == 0, f"driver rc={rc} {self.p.stderr.read()[-600:]!r}"


def cleanup():
    for _ in range(3):
        left = marked()
        if not left:
            return
        for p in left:
            try:
                os.kill(p, signal.SIGKILL)
            except OSError:
                pass
        time.sleep(0.1)


def requirement(n, title):
    def wrap(fn):
        try:
            note = fn() or ""
            results[n] = True
            print(f"PASS {n} {title} {note}".rstrip(), flush=True)
        except Exception as ex:
            results[n] = False
            print(f"FAIL {n} {title}: {ex}", flush=True)
        finally:
            cleanup()
        return fn
    return wrap


@requirement(1, "spawn: size at first instruction, cwd, env set/removed, session leader, controlling tty")
def _():
    cwd = os.path.join(os.path.realpath(WORK), "a dir with spaces")
    os.makedirs(cwd, exist_ok=True)
    d = Driver("spawn", cwd, env={"SPIKE_REMOVED": "leak", "SPIKE_KEPT": "kept"})
    m = d.until(rb"\A((?:.|\n)*?)^PID (\d+)\n")
    lines = m.group(1).decode().replace("\r", "").split("\n")
    pid = int(m.group(2))
    assert lines[0] == "37 113", lines
    assert re.fullmatch(r"/dev/pts/\d+", lines[1]), lines
    assert lines[2] == cwd, lines
    for want in ("added=added value = ok", "removed=unset", "kept=kept"):
        assert want in lines, (want, lines)
    ps = subprocess.run(["ps", "-o", "pid=,ppid=,sid=,pgid=,tpgid=,tty=", "-p", str(pid)],
                        capture_output=True, text=True).stdout.split()
    assert ps == [str(pid), str(d.pid), str(pid), str(pid), str(pid), lines[1][5:]], ps
    d.go()
    d.until(rb"^STATUS exited 0\n")
    d.end()
    return f"(ps pid/ppid/sid/pgid/tpgid/tty = {' '.join(ps)})"


@requirement(2, "echo: raw bytes both ways, every value 0x00-0xFF and invalid UTF-8")
def _():
    sizes = []
    for rounds in (1, 4000):
        d = Driver("echo", str(rounds))
        m = d.until(rb"^ECHO sent=(\d+) got=(\d+) same=(\w+) status=(.*)\n")
        d.end()
        assert m.group(1) == m.group(2) == str(260 * rounds).encode(), m.group(0)
        assert m.group(3) == b"true" and m.group(4) == b"exited 0", m.group(0)
        sizes.append(260 * rounds)
    return f"(round trips of {sizes} bytes)"


@requirement(3, "resize: running child gets SIGWINCH and the new size")
def _():
    d = Driver("resize")
    m = d.until(rb"\A((?:.|\n)*?)^RESIZE ok=true\n")
    text = m.group(1).replace(b"\r", b"")
    assert b"24 80\nREADY\n" in text and b"WINCH\n40 132\n" in text, text
    d.end()


@requirement(4, "exit: end of output, exact exit code or signal, no zombie")
def _():
    want = ["exited 0", "exited 1", "exited 7", "exited 137", "exited 255",
            "signaled 1", "signaled 2", "signaled 9", "signaled 15", "signaled 11", "signaled 10"]
    d = Driver("exit")
    got, pids = [], []
    for i in range(len(want)):
        m = d.until(rb"^EXIT %d pid=(\d+) output=(\w+) status=(.*)\n" % i)
        assert m.group(2) == b"true", m.group(0)
        pids.append(int(m.group(1)))
        got.append(m.group(3).decode())
    d.until(rb"^DONE\n")
    assert got == want, got
    left = [p for p in pids if stat(p)]
    zombies = [p for p in procs() if (s := stat(p)) and s["ppid"] == d.pid and s["state"] == "Z"]
    assert not left and not zombies, (left, zombies)
    d.go()
    d.end()
    return f"({len(want)} cases)"


@requirement(5, "concurrency: blocked reader thread + 4 writer threads + resizes on one pty")
def _():
    notes = []
    for env in ({}, {"BLOOD_THREADS": "1"}):
        d = Driver("concurrent", env=env)
        m = d.until(rb"^CONCURRENT (.*)\n", timeout=120)
        d.end()
        line = m.group(1).decode()
        f = dict(re.findall(r"(\w+)=(\S+)", line))
        assert [f[f"c{i}"] for i in range(4)] == ["5000000"] * 4, line
        assert int(f["resizes"]) >= 20 and f["resize_errors"] == "0", line
        assert f["sentinel"] == "true" and f["size33x111"] == "true", line
        assert f["reader_tid"] != f["main_tid"] and "status=exited 0" in line, line
        notes.append(f"{env.get('BLOOD_THREADS', 'default')} threads: {f['resizes']} resizes")
    return "(20 MB each way; " + "; ".join(notes) + ")"


@requirement(6, "bulk: 50 MB of output complete and unchanged")
def _():
    size = 50 * 1000 * 1000
    src, dst = os.path.join(WORK, "src"), os.path.join(WORK, "dst")
    data = os.urandom(size)
    open(src, "wb").write(data)
    d = Driver("bulk", src, dst)
    m = d.until(rb"^BULK bytes=(\d+) ms=(\d+) write_ok=(\w+) status=(.*)\n", timeout=300)
    d.until(rb"^DONE\n")
    hwm = int(re.search(r"VmHWM:\s+(\d+)", open(f"/proc/{d.pid}/status").read()).group(1))
    d.go()
    d.end()
    got = open(dst, "rb").read()
    assert m.group(1) == str(size).encode() and len(got) == size, (m.group(0), len(got))
    assert hashlib.sha256(got).digest() == hashlib.sha256(data).digest(), "sha256 differs"
    assert m.group(3) == b"true" and m.group(4) == b"exited 0", m.group(0)
    ms = int(m.group(2))
    return f"(sha256 equal; {size / 1e3 / max(ms, 1):.0f} MB/s incl. file write, peak RSS {hwm} kB)"


GROUP = ('trap "" HUP; sleep 300 & sleep 301 & sh -c \'sleep 302 & sleep 303 & wait\' & '
         'set -m; sleep 304 & set +m; echo READY; wait')


@requirement(7, "kill a HUP-ignoring child with grandchildren (two process groups)")
def _():
    notes = []
    for mode in ("signal", "close"):
        d = Driver("group", GROUP, mode)
        pid = int(d.until(rb"^PID (\d+)\n").group(1))
        want = 7  # leader, 2 sleeps, sh + its 2 sleeps, 1 job-control sleep
        end = time.time() + 5
        while True:
            members = {p: s for p in procs() if (s := stat(p)) and s["sid"] == pid}
            if len(members) >= want or time.time() > end:
                break
            time.sleep(0.02)
        groups = {s["pgrp"] for s in members.values()}
        assert len(members) == want and len(groups) >= 2, (members, groups)
        for g in groups:
            os.killpg(g, signal.SIGHUP)
        time.sleep(0.2)
        assert all((s := stat(p)) and s["state"] != "Z" for p in members), "HUP was not ignored"
        d.go()
        d.until(rb"^STATUS signaled 9\n")
        end = time.time() + 3
        while (left := [p for p in members if stat(p)]) and time.time() < end:
            time.sleep(0.02)
        assert not left, f"{mode}: still there: {[(p, stat(p)) for p in left]}"
        d.go()
        d.end()
        notes.append(f"{mode}: {len(members)} processes in {len(groups)} groups")
    return "(" + "; ".join(notes) + ")"


def many(extra_args=(), env=None, count=50):
    null = os.open("/dev/null", os.O_RDONLY)
    os.dup2(null, 9)  # an fd the driver inherits without close-on-exec
    try:
        d = Driver("many", str(count), os.path.join(WORK, "own-file"), *extra_args, env=env, pass_fds=(9,))
    finally:
        os.close(9)
        os.close(null)
    d.until(rb"^BEFORE\n")
    before = fds(d.pid)
    d.go()
    pids = [int(p) for p in d.until(rb"^PIDS (.*)\n").group(1).split()]
    assert len(set(pids)) == count, len(pids)
    during = fds(d.pid)
    threads = len(os.listdir(f"/proc/{d.pid}/task"))
    end = time.time() + 5
    while True:
        child = {p: fds(p) for p in pids}
        if all(set(v) == {0, 1, 2} for v in child.values()) or time.time() > end:
            break
        time.sleep(0.05)
    d.go()
    m = d.until(rb"^MANY live=(\d+) readers=(\d+) bytes=(\d+) clean=(\d+)\n", timeout=30)
    after = fds(d.pid)
    d.go()
    d.end()
    return before, during, after, child, m, threads


@requirement(8, "50 ptys at once: readers live, no leaked fd, children see only 0,1,2")
def _():
    notes = []
    for env in ({}, {"BLOOD_THREADS": "1"}):
        before, during, after, child, m, threads = many(env=env)
        assert m.group(1) == b"50", f"only {m.group(1).decode()}/50 readers had run while the children were idle"
        assert m.group(2) == b"50" and m.group(4) == b"50", m.group(0)
        bad = {p: v for p, v in child.items() if set(v) != {0, 1, 2}}
        assert not bad, f"extra fds in children: {list(bad.values())[:2]}"
        assert all(len({v[0], v[1], v[2]}) == 1 and v[0].startswith("/dev/pts/") for v in child.values())
        assert len({v[0] for v in child.values()}) == 50, "children share a tty"
        masters = sum(1 for t in during.values() if t.endswith("ptmx"))
        assert masters == 50, f"{masters} masters open"
        new = {k: v for k, v in after.items() if before.get(k) != v}
        # the driver's own file is closed by the time it reports
        gone = {k: v for k, v in before.items() if k not in after and not v.endswith("/own-file")}
        assert any(v.endswith("/own-file") for v in before.values())
        assert not any("pt" in v for v in new.values()), f"pty fds left: {new}"
        assert not new and not gone, f"fd table changed: new={new} gone={gone}"
        notes.append(f"{env.get('BLOOD_THREADS', 'default')}: {threads} OS threads, fds {len(before)}->{len(during)}->{len(after)}")
    return "(" + "; ".join(notes) + ")"


# Information only: what the close-on-exec sweep is for.
try:
    *_, child, m, _ = many(extra_args=("--no-cloexec",))
    leaked = sum(1 for v in child.values() if 9 in v)
    print(f"INFO without the close-on-exec sweep, {leaked}/50 children inherited the driver's fd 9")
except Exception as ex:
    print(f"INFO --no-cloexec control failed: {ex}")
finally:
    cleanup()

cleanup()
assert not marked(), "processes left behind"
bad = sorted(n for n, ok in results.items() if not ok)
print(f"SUMMARY {len(results) - len(bad)}/8 passed" + (f", failed {bad}" if bad else ""))
sys.exit(1 if bad or len(results) != 8 else 0)
PY
