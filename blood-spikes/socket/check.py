"""Black-box checks for the spike server: python3 -I check.py <binary> <tmpdir>."""
import hashlib, json, os, random, resource, select, signal, socket, stat, struct
import subprocess, sys, threading, time, traceback

BIN, TMP = sys.argv[1], sys.argv[2]
STALL_MS = 2000
MIB = 1 << 20
procs = []


def ctl(msg):
    body = b"\x00" + json.dumps(msg, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def data(name, payload, tag=1):
    body = bytes([tag]) + struct.pack(">H", len(name)) + name.encode() + payload
    return struct.pack(">I", len(body)) + body


class Client:
    def __init__(self, path, timeout=20):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.settimeout(timeout)
        self.s.connect(path)
        self.buf = bytearray()

    def send(self, b):
        self.s.sendall(b)

    def frame(self):
        """Next raw frame (length prefix included), or None at EOF."""
        while True:
            if len(self.buf) >= 4:
                n = struct.unpack_from(">I", self.buf)[0]
                if len(self.buf) >= 4 + n:
                    f = bytes(self.buf[: 4 + n])
                    del self.buf[: 4 + n]
                    return f
            try:
                chunk = self.s.recv(1 << 18)
            except ConnectionResetError:
                return None
            if not chunk:
                return None
            self.buf += chunk

    def ping(self, n=0):
        want = ctl({"Hello": {"n": n}})
        self.send(want)
        got = self.frame()
        assert got == want, f"ping {n}: {got!r}"

    def hung_up(self, timeout):
        """Waits for the server to close, without reading anything."""
        p = select.poll()
        p.register(self.s, select.POLLRDHUP)
        return bool(p.poll(timeout * 1000))

    def close(self):
        self.s.close()


class Server:
    def __init__(self, name="a", dirname=None, nofile=None, path=None):
        self.dir = dirname or os.path.join(TMP, "run-" + name)
        self.path = path or os.path.join(self.dir, "s.sock")
        self.log = open(os.path.join(TMP, name + ".log"), "a+b")
        pre = (lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (nofile, nofile))) if nofile else None
        self.p = subprocess.Popen([BIN, self.path], stderr=self.log, stdout=self.log,
                                  env={"SPIKE_STALL_MS": str(STALL_MS)}, preexec_fn=pre)
        procs.append(self.p)

    def wait_ready(self):
        end = time.time() + 5
        while time.time() < end:
            assert self.p.poll() is None, "server exited: " + self.text()
            try:
                c = Client(self.path)
                c.ping()
                c.close()
                return self
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.01)
        raise AssertionError("server never became ready: " + self.text())

    def text(self):
        self.log.seek(0)
        return self.log.read().decode(errors="replace")

    def fds(self):
        return len(os.listdir(f"/proc/{self.p.pid}/fd"))

    def threads(self):
        return len(os.listdir(f"/proc/{self.p.pid}/task"))

    def mem(self, key="VmRSS"):
        for line in open(f"/proc/{self.p.pid}/status"):
            if line.startswith(key + ":"):
                return int(line.split()[1]) * 1024

    def stop(self, sig=signal.SIGTERM):
        self.p.send_signal(sig)
        return self.p.wait(timeout=10)


def settle(get, want, t=3.0):
    end = time.time() + t
    while get() != want and time.time() < end:
        time.sleep(0.02)
    return get()


def mode(p):
    return stat.S_IMODE(os.lstat(p).st_mode)


def req1():
    os.umask(0)
    srv = Server("r1").wait_ready()
    assert mode(srv.path) == 0o600 and mode(srv.dir) == 0o700, (oct(mode(srv.path)), oct(mode(srv.dir)))
    loose = os.path.join(TMP, "loose")
    os.mkdir(loose, 0o777)
    other = Server("r1b", dirname=loose).wait_ready()
    assert mode(loose) == 0o700, oct(mode(loose))
    other.stop()
    os.umask(0o077)
    ino = os.lstat(srv.path).st_ino
    second = Server("r1c", path=srv.path)
    assert second.p.wait(timeout=5) != 0, "second server did not refuse"
    assert os.lstat(srv.path).st_ino == ino, "live socket was replaced"
    c = Client(srv.path); c.ping(1); c.close()
    # A live socket owned by somebody who does not take our lock file.
    d = os.path.join(TMP, "foreign"); os.mkdir(d, 0o700)
    fpath = os.path.join(d, "s.sock")
    f = socket.socket(socket.AF_UNIX); f.bind(fpath); f.listen(8)
    ino2 = os.lstat(fpath).st_ino
    third = Server("r1d", path=fpath)
    assert third.p.wait(timeout=5) != 0 and os.lstat(fpath).st_ino == ino2
    f.close()  # now stale
    fourth = Server("r1e", path=fpath).wait_ready()
    assert fourth.stop(signal.SIGINT) == 0 and not os.path.exists(fpath), "not removed on SIGINT"
    # A regular file at the path is never deleted.
    with open(fpath, "w") as fh:
        fh.write("keep")
    fifth = Server("r1f", path=fpath)
    assert fifth.p.wait(timeout=5) != 0 and open(fpath).read() == "keep"
    srv.p.kill(); srv.p.wait()
    assert os.path.exists(srv.path), "expected a stale file after SIGKILL"
    again = Server("r1").wait_ready()
    assert mode(again.path) == 0o600
    assert again.stop() == 0 and not os.path.exists(again.path), "not removed on SIGTERM"
    return "0600/0700, stale replaced, live and non-socket refused, removed on TERM and INT"


def req2():
    srv = Server("r2").wait_ready()
    c = Client(srv.path)
    frames = [ctl({"Hello": {"n": 1}}), data("pane-a", b"\x00\xff" * 300), ctl({"Hello": {"n": 2}}),
              data("b", b"", tag=2), data("", b"x")]
    blob = b"".join(frames)
    for b in blob:  # one byte per write
        c.send(bytes([b]))
    assert [c.frame() for _ in frames] == frames, "byte-at-a-time"
    c.send(blob * 20)  # many frames in one write
    assert [c.frame() for _ in range(100)] == frames * 20, "coalesced"
    for cut in list(range(1, 40)) + [len(blob) - 1]:
        c.send(blob[:cut]); time.sleep(0.002); c.send(blob[cut:])
        assert [c.frame() for _ in frames] == frames, f"cut at {cut}"
    for msg in ({"SomethingNew": {"x": [1, 2]}}, "AlsoNew", {"Bogus": None}):
        c.send(ctl(msg))
    c.ping(3)
    base = srv.mem("VmPeak")
    for n in (64 * MIB + 1, 0x7FFFFFFF, 0xFFFFFFFF):
        bad = Client(srv.path)
        bad.send(struct.pack(">I", n) + b"\x01abc")
        assert bad.frame() is None, f"length {n} was not refused"
        bad.close()
    assert srv.mem("VmPeak") - base < 4 * MIB, "allocated for a refused length"
    edge = Client(srv.path)
    edge.send(struct.pack(">I", 64 * MIB) + b"\x01\x00\x01a" + b"z" * 1000)
    assert not edge.hung_up(0.3), "exactly 64 MiB must be accepted"
    assert srv.mem("VmPeak") - base < 4 * MIB, "preallocated from the length prefix"
    edge.close()
    for junk in (struct.pack(">I", 0), struct.pack(">I", 2) + b"\x09x",
                 struct.pack(">I", 4) + b"\x01\x00\x09a", struct.pack(">I", 3) + b"\x00{x"):
        bad = Client(srv.path); bad.send(junk)
        assert bad.frame() is None, f"malformed accepted: {junk!r}"
        bad.close()
    c.ping(4)
    c.close(); srv.stop()
    return "every split and coalescing decoded, >64 MiB refused with flat VmPeak, unknown skipped"


def req3():
    srv = Server("r3").wait_ready()
    errors = []

    def work(i):
        try:
            rnd = random.Random(i)
            c = Client(srv.path)
            for k in range(60):
                size = rnd.choice([0, 1, 100, 4096, 70000, 300000])
                want = [data(f"c{i}", bytes([i]) * size), ctl({"Hello": {"c": i, "k": k}})]
                c.send(b"".join(want))
                got = [c.frame(), c.frame()]
                assert got == want, f"client {i} round {k} mixed"
            c.close()
        except Exception as e:
            errors.append(repr(e))

    ts = [threading.Thread(target=work, args=(i,)) for i in range(32)]
    [t.start() for t in ts]
    [t.join(60) for t in ts]
    assert not errors and not any(t.is_alive() for t in ts), errors[:3]
    srv.stop()
    return "32 concurrent clients, 60 rounds each, every reply byte-exact"


def req4():
    srv = Server("r4").wait_ready()
    c = Client(srv.path)
    payload = os.urandom(2 * MIB)
    want = hashlib.sha256(payload).hexdigest()
    for tag in (1, 2):
        f = data("big", payload, tag)
        c.send(f)
        got = c.frame()
        assert got[:4] == f[:4] and got[4] == tag
        assert hashlib.sha256(got[-2 * MIB:]).hexdigest() == want and got == f
    c.close(); srv.stop()
    return f"2 MiB both ways, sha256 {want[:12]} matches"


class Pinger(threading.Thread):
    def __init__(self, path):
        super().__init__(daemon=True)
        self.c = Client(path)
        self.stop_flag = False
        self.lat = []
        self.error = None

    def run(self):
        try:
            n = 0
            while not self.stop_flag:
                t = time.monotonic()
                self.c.ping(n)
                self.lat.append(time.monotonic() - t)
                n += 1
                time.sleep(0.005)
        except Exception as e:
            self.error = e

    def done(self):
        self.stop_flag = True
        self.join(10)
        assert self.error is None, self.error
        return max(self.lat), len(self.lat)


def req5():
    srv = Server("r5").wait_ready()
    pingers = [Pinger(srv.path) for _ in range(3)]
    [p.start() for p in pingers]
    time.sleep(0.2)
    stall = STALL_MS / 1000
    # Never reads.
    stuck = Client(srv.path)
    stuck.s.setblocking(False)
    t0 = time.monotonic()
    try:
        stuck.s.send(data("x", b"q" * (2 * MIB)))
        stuck.s.setblocking(True)
        stuck.send(data("x", b"q" * (2 * MIB))[-1:])
    except BlockingIOError:
        pass
    stuck.close()
    stuck = Client(srv.path)
    t0 = time.monotonic()
    stuck.send(data("x", b"q" * (2 * MIB)))
    assert stuck.hung_up(stall + 2), "non-reading client never dropped"
    stuck_t = time.monotonic() - t0
    # Reads slowly: every write makes progress, the frame must still expire.
    slow = Client(srv.path)
    t0 = time.monotonic()
    slow.send(data("y", b"s" * (2 * MIB)))
    got = 0
    slow_t = None
    while time.monotonic() - t0 < stall * 3:
        if slow.hung_up(0.05):
            slow_t = time.monotonic() - t0
            break
        got += len(slow.s.recv(8192))
    assert slow_t is not None, f"slow reader never dropped (read {got})"
    res = [p.done() for p in pingers]
    worst = max(r[0] for r in res)
    for label, t in (("stuck", stuck_t), ("slow", slow_t)):
        assert stall - 0.1 <= t <= stall + 0.6, f"{label} dropped after {t:.2f}s, deadline {stall}s"
    assert worst < 0.1, f"another client waited {worst * 1000:.0f} ms"
    assert srv.p.poll() is None
    srv.stop()
    return (f"stuck dropped in {stuck_t:.2f}s, trickle reader ({got} B read) in {slow_t:.2f}s "
            f"(deadline {stall:.1f}s); worst other ping {worst * 1000:.1f} ms over {sum(r[1] for r in res)}")


def read_stream(c, chunks, size, out):
    head = data("stream", b"\x00" * size)[:13]
    for i in range(chunks):
        try:
            f = c.frame()
        except TimeoutError:
            raise AssertionError(f"stream stalled at chunk {i} of {chunks}")
        assert f is not None, f"eof at chunk {i}"
        assert f[:13] == head and len(f) == 13 + size, f"bad header at {i}"
        p = f[13:]
        assert struct.unpack(">Q", p[:8])[0] == i, f"lost or reordered at {i}"
        assert p.count(97 + i % 26, 8) == size - 8, f"corrupt chunk {i}"
    out.append(chunks)


def run_stream(srv, chunks, size, with_stuck):
    healthy = Client(srv.path, timeout=10)
    healthy.send(ctl({"Attach": {"name": "stream"}}))
    assert healthy.frame() == ctl("Attached")
    stuck = None
    if with_stuck:
        stuck = Client(srv.path)
        stuck.send(ctl({"Attach": {"name": "stream"}}))
        assert stuck.frame() == ctl("Attached")
    base = srv.mem()
    peak = [base]
    done = threading.Event()

    def sample():
        while not done.is_set():
            peak[0] = max(peak[0], srv.mem())
            time.sleep(0.01)

    s = threading.Thread(target=sample); s.start()
    t = time.monotonic()
    healthy.send(ctl({"SpikeStream": {"chunks": chunks, "size": size}}))
    out = []
    pinger = Pinger(srv.path); pinger.start()
    try:
        read_stream(healthy, chunks, size, out)
    finally:
        done.set(); s.join()
    took = time.monotonic() - t
    worst, _ = pinger.done()
    pinger.c.close()
    dropped = stuck.hung_up(STALL_MS / 1000 + 1) if stuck else None
    healthy.ping(9)
    healthy.close()
    if stuck:
        stuck.close()
    return peak[0] - base, took, worst, dropped


def req6():
    srv = Server("r6").wait_ready()
    threads0 = srv.threads()
    size = 65536
    grow_s, took_s, worst_s, _ = run_stream(srv, 2000, size, False)
    grow1, took1, worst1, drop1 = run_stream(srv, 2000, size, True)
    grow2, took2, worst2, drop2 = run_stream(srv, 8000, size, True)
    assert drop1 and drop2, "stuck subscriber not dropped"
    for g in (grow_s, grow1, grow2):
        assert g < 16 * MIB, f"memory grew {g / MIB:.1f} MiB"
    assert max(worst_s, worst1, worst2) < 0.1, f"ping during stream {max(worst_s, worst1, worst2) * 1000:.0f} ms"
    assert settle(srv.threads, threads0) == threads0, "producer thread leaked"
    # A client that floods requests and reads nothing: its reply queue is bounded.
    base = srv.mem()
    flood = Client(srv.path)
    flood.s.setblocking(False)
    f, sent, peak, t0 = data("f", b"f" * MIB), 0, base, time.monotonic()
    while time.monotonic() - t0 < 1.0:
        try:
            sent += flood.s.send(f[sent % len(f):])
        except BlockingIOError:
            time.sleep(0.01)
        peak = max(peak, srv.mem())
    flood.close()
    assert sent < 16 * MIB and peak - base < 16 * MIB, f"flood: took {sent}, grew {peak - base}"
    srv.stop()
    return (f"125 MiB and 500 MiB with one stuck subscriber: healthy lossless, RSS growth "
            f"{grow1 / MIB:.1f}/{grow2 / MIB:.1f} MiB (alone {grow_s / MIB:.1f}), "
            f"alone {125 / took_s:.0f} MiB/s, worst ping {max(worst_s, worst1, worst2) * 1000:.1f} ms; "
            f"request flood stopped at {sent / MIB:.1f} MiB, RSS +{(peak - base) / MIB:.1f}")


def req7():
    srv = Server("r7").wait_ready()
    keeper = Client(srv.path)
    rnd = random.Random(7)
    frame = data("k", b"z" * (2 * MIB))
    for i in range(300):
        c = Client(srv.path)
        kind = i % 5
        try:
            if kind == 0:
                f = ctl({"Hello": {"n": i}})
                c.send(f[: rnd.randrange(len(f))])
            elif kind == 1:
                c.send(frame[: rnd.randrange(1, len(frame))])
            elif kind == 2:
                c.send(frame)  # gone before reading the echo: EPIPE on the server
            elif kind == 3:
                c.send(frame)
                c.s.recv(rnd.randrange(1, 100000))
            else:
                c.s.shutdown(socket.SHUT_RD)
                c.send(ctl({"Hello": {}}) * 50)
        except (BrokenPipeError, ConnectionResetError):
            pass
        c.close()
        if i % 25 == 0:
            keeper.ping(i)
    # Subscribers vanishing in the middle of a stream, then all gone.
    subs = [Client(srv.path) for _ in range(3)]
    for c in subs:
        c.send(ctl({"Attach": {"name": "stream"}})); c.frame()
    subs[0].send(ctl({"SpikeStream": {"chunks": 3000, "size": 65536}}))
    for c in subs:
        for _ in range(20):
            c.frame()
        c.close()
    keeper.ping(1000)
    assert srv.p.poll() is None, "server died: " + srv.text()[-500:]
    # SIGTERM while a producer is blocked on a full channel behind a stuck subscriber.
    s = Client(srv.path)
    s.send(ctl({"Attach": {"name": "stream"}})); s.frame()
    # Queued behind the first stream, which is draining with no subscriber.
    s.send(ctl({"SpikeStream": {"chunks": 100000, "size": 65536}}))
    time.sleep(0.3)
    assert srv.stop() == 0, "unclean exit with a blocked producer"
    assert not os.path.exists(srv.path)
    # Out of descriptors must not end the server.
    low = Server("r7b", nofile=24).wait_ready()
    held = []
    for _ in range(60):
        held.append(Client(low.path))
    time.sleep(0.5)
    assert low.p.poll() is None, "died on EMFILE"
    held[0].ping(1)
    assert "accept failed" in low.text(), "the descriptor limit was never reached"
    for c in held:
        c.close()
    c = Client(low.path); c.ping(2); c.close()
    low.stop()
    return "300 abrupt disconnects, mid-stream closes, EMFILE and SIGTERM with a blocked producer survived"


def req8():
    srv = Server("r8").wait_ready()
    warm = Client(srv.path); warm.ping(); warm.close()
    time.sleep(0.2)
    fds, th = srv.fds(), srv.threads()
    for i in range(1000):
        c = Client(srv.path)
        if i % 2:
            c.ping(i)
        c.close()
    assert settle(srv.fds, fds) == fds, f"fds {fds} -> {srv.fds()}"
    assert srv.threads() == th, f"threads {th} -> {srv.threads()}"
    c = Client(srv.path)
    lat = []
    for i in range(5000):
        t = time.perf_counter()
        c.ping(i)
        lat.append(time.perf_counter() - t)
    lat.sort()
    f = data("t", b"t" * (2 * MIB))
    t = time.perf_counter()
    for _ in range(100):
        c.send(f)
        assert c.frame() == f
    mbs = 400 / (time.perf_counter() - t)
    c.close(); srv.stop()
    return (f"1000 cycles: fds {fds}, threads {th} unchanged; rtt p50 {lat[2500] * 1e6:.0f} us "
            f"p99 {lat[4950] * 1e6:.0f} us; 2 MiB echo {mbs:.0f} MiB/s both directions summed")


failed = 0
for n, fn in enumerate((req1, req2, req3, req4, req5, req6, req7, req8), 1):
    try:
        print(f"PASS {n} {fn()}", flush=True)
    except Exception as e:
        failed += 1
        tb = traceback.extract_tb(e.__traceback__)[-1]
        print(f"FAIL {n} line {tb.lineno}: {type(e).__name__}: {e}", flush=True)
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
                p.wait()
        procs.clear()
sys.exit(1 if failed else 0)
