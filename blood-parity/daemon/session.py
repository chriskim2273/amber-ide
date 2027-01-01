#!/usr/bin/env python3
"""session.py <amber A> <amber B> [seed]

Starts both daemons, each in its own sandbox under the same paths, plays one
script to each over raw sockets, and compares the frames of every connection and
the state directory after each step. Exit 0: no difference."""
import difflib, hashlib, json, os, random, re, shutil, signal, socket, struct
import subprocess, sys, tempfile, threading, time, tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path('/tmp/amb')  # the same for both sides, so paths need no rule
SOCK = str(ROOT / 'd.sock')
AGENTS = ['claude', 'codex', 'grok', 'opencode', 'pi', 'muse', 'hermes']
QUIET = 0.15

# ---------------------------------------------------------------- rules
# Everything a run may change between two daemons, and nothing else.
TIME_KEYS = {'updated', 'closed_at', 'at', 'since', 'last_success_unix', 'last_attempt_unix', 'fetched_at'}
PID_KEYS = {'pid', 'parent', 'pid_start_time'}
MEASURED = re.compile(r'(^|_)(rss|cpu|pss|uss|swap|age)($|_)|^(memory|current|held|used|available|total|free|peak|shared|private|anon|file)_kb$|^(start_time|started|age_secs|collected_unix_ms|generated_at|elapsed_ms|duration_ms|captured_at)$')
UUID = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
CLOSED_ID = re.compile(r'(?<![0-9a-f])[0-9a-f]{32}(?![0-9a-f])')
# A supervisor that reports before a restoring daemon knows it says so in the
# pane; whether it is that early is timing.
UNACKED = re.compile(r'amber run: run_state [^\n]* not acknowledged: [^\n]*\n')
# Rate limited or periodic: left out of the ordered streams, checked where asked.
PERIODIC = {'Activity', 'MemoryStat', 'MemoryPressure'}
SKIP_STATE = re.compile(r'(^|/)(memory-history)(/|$)|\.tmp|\.lock$')


class Names:
    """<uuid-1>, <id-2>, ...: numbered in order of appearance, so that equal
    stays equal and different stays different."""

    def __init__(self):
        self.seen = {}

    def __call__(self, kind, value):
        table = self.seen.setdefault(kind, {})
        return '<%s-%d>' % (kind, table.setdefault(value, len(table) + 1))

    def text(self, s):
        s = UNACKED.sub('', s)
        s = UUID.sub(lambda m: self('uuid', m.group()), s)
        return CLOSED_ID.sub(lambda m: self('id', m.group()), s)

    def value(self, v, key=''):
        if isinstance(v, dict):
            return {self.text(k): self.value(v[k], k) for k in v}
        if isinstance(v, list):
            return [self.value(x, key) for x in v]
        if isinstance(v, str):
            if key == 'epoch' and v.isdigit():
                return self('epoch', v) if v != '0' else v
            return self.text(v)
        if isinstance(v, (int, float)) and not isinstance(v, bool) and v:
            if key in TIME_KEYS and v > 1_000_000_000:
                return '<time>'
            if key in PID_KEYS:
                return self('pid', v)
            if key == 'epoch':
                return self('epoch', str(v))
            if MEASURED.search(key):
                return '<measured>'
        return v


def kind_of(msg):
    return msg if isinstance(msg, str) else next(iter(msg))


def body_of(msg):
    return {} if isinstance(msg, str) else msg[kind_of(msg)]


def update_of(msg):
    """The session a SessionsChanged only updates, or None."""
    if kind_of(msg) != 'SessionsChanged':
        return None
    body = body_of(msg)
    if body['removed'] or len(body['added']) != 1:
        return None
    return body['added'][0]


def canonical(frames, names):
    """Control messages in the order they came; each session's stream (backlog
    notice, output, exit) in its own order, since two sessions promise none."""
    control, guard, rejected, streams = [], [], [], {}
    for frame in frames:
        if frame[0] in ('data', 'backlog'):
            items = streams.setdefault(frame[1], [])
            if items and items[-1][0] == frame[0] == 'data':
                items[-1][1] += frame[2]
            else:
                items.append([frame[0], bytearray(frame[2])])
        elif frame[0] == 'ctl':
            msg = frame[1]
            kind = kind_of(msg)
            if kind in PERIODIC:
                continue
            if kind in ('AttachBacklog', 'Exit'):
                streams.setdefault(body_of(msg)['name'], []).append(['ctl', msg])
                continue
            # A supervisor reports its phase whenever it gets there: of several
            # reports in a row about one session only the last one is compared.
            new, old = update_of(msg), update_of(control[-1]) if control else None
            if new and old and new['name'] == old['name'] and \
                    {k for k in new if new[k] != old.get(k)} <= {'run_state', 'claude_id', 'updated'} and \
                    new.get('run_state') is not None:
                control.pop()
            # A refused input is reported by another thread than the replies.
            if kind == 'Error' and body_of(msg)['msg'].startswith('input for session'):
                rejected.append(msg)
            else:
                (guard if kind == 'MemoryGuard' else control).append(msg)
        else:
            control.append(frame[0])  # closed
    result = {}
    if control:
        result['control'] = [names.value(m) for m in control]
    if rejected:
        result['rejected input'] = [names.value(m) for m in rejected]
    if guard:
        result['guardian'] = [names.value(m) for m in guard]
    for session in sorted(streams):
        items = []
        for tag, value in streams[session]:
            if tag == 'ctl':
                items.append(names.value(value))
            else:
                items.append({tag: names.text(bytes(value).decode('latin-1'))})
        result['stream ' + session] = items
    return result


# ---------------------------------------------------------------- the wire
def frame(tag, body):
    return struct.pack('>IB', len(body) + 1, tag) + body


def control(msg):
    return frame(0, json.dumps(msg).encode())


def data(session, payload):
    name = session.encode()
    return frame(1, struct.pack('>H', len(name)) + name + payload)


class Conn:
    def __init__(self, name):
        self.name, self.frames, self.taken = name, [], 0
        self.cond = threading.Condition()
        self.last = time.monotonic()
        self.closed = False
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(SOCK)
        self.thread = threading.Thread(target=self.read, daemon=True)
        self.thread.start()

    def read(self):
        buf = bytearray()
        while True:
            try:
                chunk = self.sock.recv(1 << 16)
            except OSError:
                chunk = b''
            if not chunk:
                break
            buf += chunk
            while len(buf) >= 4:
                size = struct.unpack_from('>I', buf)[0]
                if len(buf) < 4 + size:
                    break
                body = bytes(buf[4:4 + size])
                del buf[:4 + size]
                self.add(self.decode(body))
        if buf:
            self.add(('half frame', len(buf)))
        with self.cond:
            self.closed = True
            self.cond.notify_all()
        if not getattr(self, 'ours', False):
            self.add(('closed by daemon',))

    def decode(self, body):
        try:
            if body[0] == 0:
                return ('ctl', json.loads(body[1:]))
            size = struct.unpack_from('>H', body, 1)[0]
            return ({1: 'data', 2: 'backlog'}[body[0]], body[3:3 + size].decode(), body[3 + size:])
        except Exception:
            return ('undecodable', body[:200].hex())

    def add(self, item):
        with self.cond:
            self.frames.append(item)
            self.last = time.monotonic()
            self.cond.notify_all()

    def raw(self, payload):
        with self.cond:
            self.last = time.monotonic()  # quiet counts from what we sent, too
        try:
            self.sock.sendall(payload)
        except OSError:
            pass

    def send(self, msg):
        self.raw(control(msg))

    def input(self, session, payload):
        self.raw(data(session, payload))

    def wait(self, check, timeout=6):
        """True once check(frames since the last take) holds."""
        deadline = time.monotonic() + timeout
        with self.cond:
            while True:
                if check(self.frames[self.taken:]):
                    return True
                left = deadline - time.monotonic()
                if left <= 0 or self.closed:
                    return check(self.frames[self.taken:])
                self.cond.wait(left)

    def take(self):
        with self.cond:
            new = self.frames[self.taken:]
            self.taken = len(self.frames)
            return new

    def close(self):
        self.ours = True
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.thread.join(2)
        self.sock.close()


def controls(frames, kind=None):
    return [body_of(f[1]) for f in frames if f[0] == 'ctl' and (kind is None or kind_of(f[1]) == kind)]


def output(frames, session):
    return b''.join(f[2] for f in frames if f[0] == 'data' and f[1] == session)


def has(kind, **fields):
    def check(frames):
        return any(all(b.get(k) == v for k, v in fields.items()) for b in controls(frames, kind))
    return check


def changed(name, **fields):
    def check(frames):
        return any(s['name'] == name and all(s.get(k) == v for k, v in fields.items())
                   for b in controls(frames, 'SessionsChanged') for s in b['added'])
    return check


def removed(name):
    return lambda frames: any(name in b['removed'] for b in controls(frames, 'SessionsChanged'))


# ---------------------------------------------------------------- one side
class Side:
    def __init__(self, seed):
        self.rng = random.Random(seed)
        self.names = Names()
        self.steps = []
        self.conns = {}
        self.daemon = None
        self.current = None
        self.late = []
        self.marks = {}
        self.commands = {}
        self.env = {
            'HOME': str(ROOT / 'home'), 'PATH': '%s/fake:/usr/bin:/bin' % ROOT, 'SHELL': str(ROOT / 'fake/fakesh'),
            'LANG': 'C.UTF-8', 'XDG_RUNTIME_DIR': str(ROOT / 'run'),
        }

    def prepare(self):
        for d in ['home/.codex', 'run', 'state', 'cwd/plain', 'cwd/repo/.git', 'cwd/gone']:
            (ROOT / d).mkdir(parents=True, exist_ok=True)
        (ROOT / 'cwd/repo/.git/HEAD').write_text('ref: refs/heads/feat/parity\n')
        # Reaping runs with the snapshot timer. Host pressure must never park a
        # pane because the machine running the comparison is busy.
        (ROOT / 'state/config.toml').write_text(
            'snapshot_interval_secs = 1\nscrollback_bytes = 262144\n[pressure]\nsustain_seconds = 1000000\n')
        (ROOT / 'meminfo').write_text('MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\nMemFree: 12000000 kB\n')
        sessions = ROOT / 'home/.codex/sessions/2026/01/01'
        sessions.mkdir(parents=True)
        (sessions / 'rollout-2026-01-01T00-00-00-a.jsonl').write_text(json.dumps({'payload': {'rate_limits': {
            'primary': {'used_percent': 12.5, 'window_minutes': 300, 'resets_at': 4102444800},
            'secondary': {'used_percent': 40.0, 'window_minutes': 10080, 'resets_at': 4102444800}}}}) + '\n')

    def start(self):
        log = open(ROOT / 'daemon.log', 'a')
        self.daemon = subprocess.Popen(
            [str(ROOT / 'bin/amber'), 'daemon', '--root', str(ROOT / 'state'), '--socket', SOCK,
             '--meminfo', str(ROOT / 'meminfo')],
            env=self.env, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            probe = socket.socket(socket.AF_UNIX)
            try:
                probe.connect(SOCK)
                # Connects queue while the daemon restores: wait for an answer.
                probe.settimeout(8)
                probe.sendall(control('ListSessions'))
                probe.recv(1)
                return
            except OSError:
                time.sleep(0.03)
            finally:
                probe.close()
            if self.daemon.poll() is not None:
                break
        raise SystemExit('daemon did not start: ' + (ROOT / 'daemon.log').read_text()[-2000:])

    def stop(self, how):
        self.daemon.send_signal(how)
        try:
            code = self.daemon.wait(10)
        except subprocess.TimeoutExpired:
            self.daemon.kill()
            self.daemon.wait()
            code = 'still running after 10 s'
        for conn in self.conns.values():
            conn.thread.join(3)
        return code

    def conn(self, name):
        if name not in self.conns:
            self.conns[name] = Conn(name)
        return self.conns[name]

    def drop(self, name):
        conn = self.conns.pop(name, None)
        if conn:
            conn.close()
            self.late.append((name, conn.take()))

    def expect(self, conn, check, what, timeout=6):
        if not self.conn(conn).wait(check, timeout):
            self.current['notes'].append('timed out on %s waiting for %s' % (conn, what))

    def settle(self, quiet=QUIET):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            idle = time.monotonic() - max([c.last for c in self.conns.values()] or [0])
            if idle >= quiet:
                return
            time.sleep(min(0.05, quiet - idle + 0.005))

    def step(self, title, state=False, quiet=QUIET, merge=()):
        """Used as `with`: the body plays, then everything is collected."""
        side = self

        class Step:
            def __enter__(self):
                side.current = {'step': title, 'notes': []}

            def __exit__(self, kind, error, trace):
                if kind:
                    side.current['notes'].append('harness: %s: %s' % (kind.__name__, error))
                side.settle(quiet)
                if side.daemon.poll() is not None and not side.current.get('stopped'):
                    side.current['notes'].append('daemon ended: %s' % side.daemon.returncode)
                side.current.pop('stopped', None)
                taken = side.late + [(n, c.take()) for n, c in side.conns.items()]
                side.late = []
                got = {}
                for name, frames in sorted(taken, key=lambda t: t[0]):
                    if name in merge:
                        frames = merged(frames)
                    for key, value in canonical(frames, side.names).items():
                        got.setdefault('%s %s' % (name, key), []).extend(value)
                side.current['got'] = got
                if state:
                    side.current['state'] = side.state()
                side.steps.append(side.current)
                return kind is not None and issubclass(kind, Exception)

        return Step()

    # ---- the state directory
    def state(self):
        if self.daemon.poll() is None:
            conn = self.conn('snap')
            conn.send('Snapshot')
            self.expect('snap', has('SnapshotOk'), 'SnapshotOk')
            conn.take()
        found = {}
        base = ROOT / 'state'
        for path in sorted(base.rglob('*')):
            rel = str(path.relative_to(base))
            if SKIP_STATE.search(rel) or path.is_dir():
                continue
            mode = '%o' % (path.lstat().st_mode & 0o7777)
            if not path.is_file():
                found[rel] = [mode, 'not a file']
                continue
            raw = path.read_bytes()
            try:
                if rel.endswith('.json'):
                    value = json.loads(raw)
                    if rel == 'snapshot-health.json':  # unix times under pane names
                        value = times(value)
                    value = self.names.value(value)
                elif rel.endswith('.toml'):
                    value = self.names.value(tomllib.loads(raw.decode()))
                else:
                    value = self.names.text(raw.decode('latin-1'))
                    if rel == 'clean-shutdown':  # the unix time of the stop
                        value = '<time>' if value.strip().isdigit() else value
            except ValueError:
                value = self.names.text(raw.decode('latin-1'))
            found[self.names.text(rel)] = [mode, value]
        return found

    # ---- building blocks
    def ready(self, name):
        """Wait until a pane nobody watches has printed its greeting: the
        last line of its screen, at the first start and after a restore."""
        probe = self.conn('r')
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            probe.send({'DumpBacklog': {'name': name}})
            probe.wait(lambda f: any(x[0] == 'backlog' for x in f), 2)
            if any(x[0] == 'backlog' and x[2].endswith(b'\n') and
                   x[2].split(b'\n')[-2].startswith(b'READY ') for x in probe.take()):
                break
            time.sleep(0.03)
        else:
            self.current['notes'].append('timed out waiting for the first line of ' + name)
        self.drop('r')
        self.late.pop()

    def attach(self, conn, name, ready=True, **more):
        seen = len(self.conn(conn).frames)
        self.conn(conn).send({'Attach': dict({'name': name, 'raw_client': False}, **more)})
        if ready:
            self.expect(conn, lambda f: b'READY' in output(f, name), 'READY of ' + name)
        elif 'resume' in more and name != 'nobody':
            c = self.conn(conn)
            self.expect(conn, lambda f: any(x[0] == 'data' for x in c.frames[seen:]), 'replay of ' + name)

    def run(self, name, command, conn='d', payload=b''):
        """One command of the fake shell, and its closing mark."""
        self.commands[name] = count = self.commands.get(name, 0) + 1
        self.conn(conn).input(name, command.encode() + b'\n' + payload)
        mark = re.compile(rb'<\w+ %d>\r\n' % count)
        self.expect(conn, lambda f: mark.search(output(f, name)), 'command %r in %s' % (command, name))

    def create(self, name, kind='shell', cwd='cwd/plain', title=None, attach=True):
        msg = {'name': name, 'cwd': str(ROOT / cwd), 'kind': kind}
        if title is not None:
            msg['title'] = title
        self.conn('c').send({'Create': msg})
        self.expect('c', has('Created', name=name), 'Created')
        if kind != 'shell':
            self.expect('w1', changed(name, run_state='claude'), 'running agent')
        if attach:
            self.commands[name] = 0
            self.attach('d', name)

    def ask(self, msg, reply, conn='c', timeout=6):
        """Send, and wait for one more `reply` than this step had."""
        c = self.conn(conn)
        seen = len(controls(c.frames[c.taken:], reply))
        c.send(msg)
        self.expect(conn, lambda f: len(controls(f, reply)) > seen, reply, timeout)
        return controls(c.frames[c.taken:], reply)

    def word(self):
        pool = ['a', 'b', 'Z', '0', ' ', '-', "'", '"', '\\', '$', '{', 'é', 'ß', '漢', '😀', '\u00a0', '%']
        return ''.join(self.rng.choice(pool) for _ in range(self.rng.randint(1, 24))).strip() or 'w'

    def send_in_pieces(self, conn, name, payload):
        while payload:
            size = self.rng.randint(1, 64)
            self.conn(conn).input(name, payload[:size])
            payload = payload[size:]


def script(s):
    rng = s.rng
    c = lambda: s.conn('c')
    sh, sh2 = 'amber-1-1-0-aa', 'amber-1-1-1-bb'
    ag = {k: 'amber-1-2-%d-%s' % (i, k) for i, k in enumerate(AGENTS)}
    word = s.word()

    with s.step('hello and capabilities'):
        c().send('Hello')
        s.ask('GetCapabilities', 'Capabilities')
        s.ask('ListSessions', 'SessionList')
        s.ask('ListSessionsDetailed', 'Sessions')
    with s.step('watchers', state=True):
        s.conn('w1').send('WatchSessions')
        s.conn('w2').send('WatchSessions')
        s.conn('w1').send({'WatchPiEvents': {'version': 1}})
        s.conn('w2').send({'WatchMemoryPressure': {'version': 1}})
        s.conn('w2').send({'WatchMemoryGuard': {'version': 1}})
        s.expect('w1', has('Sessions'), 'snapshot')
        s.expect('w2', has('Sessions'), 'snapshot')
    with s.step('create a shell with a title', state=True):
        s.create(sh, title='  first pane\u3000')
        s.expect('w1', changed(sh), 'delta')
    with s.step('create a shell in a repository'):
        s.create(sh2, cwd='cwd/repo', attach=False)
        s.ready(sh2)
        s.commands[sh2] = 0
        s.attach('d', sh2, resume={'epoch': '0', 'offset': 0})
        s.expect('w2', changed(sh2), 'delta')
    with s.step('refused creates', state=True):
        for msg in [{'name': sh, 'cwd': '/', 'kind': 'shell'},
                    {'name': 'x1', 'cwd': '/', 'kind': 'nonsense'},
                    {'name': '../escape', 'cwd': '/', 'kind': 'shell'},
                    {'name': '', 'cwd': '/', 'kind': 'shell'},
                    {'name': 'x2', 'cwd': '/', 'kind': 'shell', 'title': 'a\x07b'},
                    {'name': 'x3', 'cwd': '/', 'kind': 'shell', 'title': 'é' * 61}]:
            c().send({'Create': msg})
        s.expect('c', lambda f: len(controls(f, 'Error')) >= 6, 'six errors')
    with s.step('a working directory that is not there'):
        s.create('lost', cwd='cwd/nowhere', attach=False)
        c().send({'Kill': {'name': 'lost'}})
        s.expect('w1', removed('lost'), 'removal')
    with s.step('input and output'):
        s.run(sh, 'E ' + word)
        s.run(sh2, 'E %s|%s' % (s.word(), s.word()))
        s.run(sh, 'A')
        s.run(sh, 'V TERM COLORTERM TERM_PROGRAM KITTY_WINDOW_ID AMBER_SESSION AMBER_STATE_DIR DISPLAY')
    with s.step('every input byte', state=True):
        every = bytearray(range(256)) + bytes(rng.randrange(256) for _ in range(rng.randint(1, 500)))
        rng.shuffle(every)
        s.commands[sh] += 1
        c_ = s.conn('d')
        c_.input(sh, b'H %d\n' % len(every))
        s.send_in_pieces('d', sh, bytes(every))
        s.expect('d', lambda f: b'<fakesh %d>' % s.commands[sh] in output(f, sh), 'hex of the input')
    with s.step('second and raw viewer'):
        s.attach('d2', sh)
        s.attach('d3', sh2, raw_client=True)
    with s.step('output across batch edges', quiet=0.3):
        for size in [1, 4095, 4096, 65536 + rng.randint(-2, 2), 262144 - 1, 262144 + rng.randint(1, 5000)]:
            s.run(sh, 'B %d' % size)
        s.expect('d2', lambda f: b'<fakesh %d>' % s.commands[sh] in output(f, sh), 'second viewer')
    with s.step('resize'):
        s.run(sh, 'Z')
        cols, rows = rng.randint(20, 300), rng.randint(5, 90)
        c().send({'Resize': {'name': sh, 'cols': cols, 'rows': rows}})
        s.ask('ListSessionsDetailed', 'Sessions')
        s.run(sh, 'Z')
        c().send({'Resize': {'name': 'nobody', 'cols': 80, 'rows': 24}})
    with s.step('detach and resume from a watermark'):
        s.drop('d2')
        s.drop('d3')
        d4 = s.conn('d4')
        s.attach('d4', sh2, resume={'epoch': '0', 'offset': 0})
        note = controls(d4.frames, 'AttachBacklog')
        d4.send({'Detach': {'name': sh2}})
        s.settle()
        s.run(sh2, 'E while detached ' + s.word())
        if note:
            epoch, offset = note[0]['epoch'], note[0]['end_offset']
            for resume in [{'epoch': epoch, 'offset': offset},
                           {'epoch': epoch, 'offset': offset - rng.randint(1, 9)},
                           {'epoch': epoch, 'offset': 10 ** 12},
                           {'epoch': '12345', 'offset': offset}]:
                s.attach('d4', sh2, ready=False, resume=resume)
                d4.send({'Detach': {'name': sh2}})
                s.settle()
        s.attach('d4', sh2, ready=False, resume={'epoch': '0', 'offset': 0})
        s.attach('d4', sh2, ready=False, preview=True)
        s.attach('d4', 'nobody', ready=False)
        d4.send({'Detach': {'name': 'nobody'}})
    with s.step('drop the extra viewer'):
        s.drop('d4')
        s.run(sh2, 'E still here')
    for kind in AGENTS:
        with s.step('start a %s pane' % kind, state=True):
            s.create(ag[kind], kind=kind, cwd='cwd/repo' if kind == 'claude' else 'cwd/plain')
            s.run(ag[kind], 'E hello ' + s.word())
            s.run(ag[kind], 'V TERM_PROGRAM AMBER_SESSION SSH_CONNECTION')
    with s.step('what the agents look like'):
        s.ask('ListSessionsDetailed', 'Sessions')
        s.ask('ListSessions', 'SessionList')
    with s.step('raw viewer of an agent gets no history'):
        s.conn('d5').send({'Attach': {'name': ag['claude'], 'raw_client': True}})
        s.settle(0.4)
        s.run(ag['claude'], 'E seen by both')
        s.expect('d5', lambda f: b'seen by both' in output(f, ag['claude']) and
                 output(f, ag['claude']).endswith(b'>\r\n'), 'the same output on the raw viewer')
        s.drop('d5')
    with s.step('dump scrollback'):
        for name in [sh2, ag['codex'], 'nobody']:
            c().send({'DumpBacklog': {'name': name}})
            s.expect('c', lambda f, n=name: any(x[0] == 'backlog' and x[1] == n for x in f) or
                     any(n in e['msg'] for e in controls(f, 'Error')), 'dump of ' + name)
    with s.step('titles', state=True):
        for name, title in [(sh, 'renamed ' + word[:20]), (sh, None), (sh2, '   '), (ag['claude'], 'agent\u00a0title'),
                            ('nobody', 'x'), (sh, 'bad\nline'), (sh, 'x' * 121), (sh, 'x' * 120)]:
            c().send({'SetTitle': {'name': name, 'title': title}})
        s.expect('c', lambda f: len(controls(f, 'TitleSet')) + len(controls(f, 'Error')) >= 8, 'eight answers')
    with s.step('protect, limits, pause answers', state=True):
        c().send({'SetProtected': {'name': ag['claude'], 'protected': True}})
        c().send({'SetProtected': {'name': sh, 'protected': True}})
        c().send({'SetProtected': {'name': sh, 'protected': False}})
        c().send({'SetProtected': {'name': 'nobody', 'protected': True}})
        for mb in [2048 + rng.randrange(1000), 1, 0, None]:
            c().send({'SetPaneMemoryLimit': {'name': sh, 'mb': mb}})
            s.settle()
        c().send({'SetPaneMemoryLimit': {'name': sh2, 'mb': 4096}})
        c().send({'SetPaneMemoryLimit': {'name': 'nobody', 'mb': 4096}})
        for action in ['continue', 'stop-biggest-job', 'freeze']:
            c().send({'ResolvePause': {'name': sh, 'action': action, 'since': 1}})
        c().send({'ResolvePause': {'name': 'nobody', 'action': 'continue', 'since': 1}})
    with s.step('budget'):
        for msg in ['GetMemoryBudget', {'SetMemoryBudget': {'mb': 2048 + rng.randrange(999)}}, 'GetMemoryBudget',
                    {'SetMemoryBudget': {'mb': 0}}]:
            s.ask(msg, 'BudgetApplied')
            s.settle()
    with s.step('rename', state=True):
        moved = 'amber-2-1-0-bb'
        s.ask({'Rename': {'from': sh2, 'to': moved}}, 'Created')
        s.expect('w1', removed(sh2), 'rename delta')
        s.commands[moved] = s.commands[sh2]
        s.attach('d', moved, ready=False)
        s.run(moved, 'E after the move')
        for source, target in [(moved, sh), ('nobody', 'n2'), (moved, '../x'), (moved, moved)]:
            c().send({'Rename': {'from': source, 'to': target}})
            s.settle()
    with s.step('rename an agent: it resumes', state=True, quiet=0.4):
        moved_ag = 'amber-2-1-1-grok'
        s.ask({'Rename': {'from': ag['grok'], 'to': moved_ag}}, 'Created')
        s.expect('w1', changed(moved_ag, run_state='claude'), 'respawned agent')
        s.commands[moved_ag] = 0
        s.attach('d', moved_ag, ready=False)
        s.expect('d', lambda f: b'READY' in output(f, moved_ag), 'READY after the move')
        ag['grok'] = moved_ag
    with s.step('freeze and unfreeze', quiet=0.4):
        name = ag['claude']
        c().send({'Suspend': {'name': name}})
        s.expect('w1', changed(name, run_state='suspended'), 'suspended')
        s.ask('ListSessionsDetailed', 'Sessions')
        s.conn('d').input(name, b'E into the void\n')
        s.settle(0.4)
        c().send({'Focus': {'name': name}})
        s.settle()
        c().send({'Resume': {'name': name}})
        s.expect('w1', changed(name, run_state='claude'), 'resumed')
        s.commands[name] = 0
        s.expect('d', lambda f: b'READY' in output(f, name), 'READY after resume')
        s.run(name, 'E back')
    with s.step('freeze what cannot be frozen'):
        for msg in [{'Suspend': {'name': sh}}, {'Resume': {'name': sh}}, {'Suspend': {'name': 'nobody'}},
                    {'Resume': {'name': 'nobody'}}, {'Focus': {'name': 'nobody'}}, {'Focus': {'name': sh}}]:
            c().send(msg)
    with s.step('an agent crashes and resumes', state=True, quiet=0.4):
        name = ag['codex']
        s.conn('d').input(name, b'X 1\n')
        s.commands[name] = 0
        s.expect('w1', changed(name, run_state='claude'), 'relaunch', 10)
        s.expect('d', lambda f: b'READY' in output(f, name), 'READY after the crash', 10)
        s.run(name, 'E again')
    with s.step('the user quits an agent', state=True, quiet=0.5):
        name = ag['opencode']
        s.conn('d').input(name, b'X 0\n')
        s.commands[name] = 0
        s.expect('w1', changed(name, run_state='shell-fallback'), 'fallback')
        s.expect('d', lambda f: b'READY fakesh' in output(f, name), 'the shell')
        s.run(name, 'E a shell now')
    with s.step('run state reports'):
        for msg in [{'ReportRunState': {'name': ag['muse'], 'state': 'claude-retrying', 'seq': 900}},
                    {'ReportRunState': {'name': ag['muse'], 'state': 'claude', 'seq': 800}},
                    {'ReportRunState': {'name': ag['muse'], 'state': 'bogus', 'seq': 901}},
                    {'ReportRunState': {'name': ag['muse'], 'state': 'claude', 'seq': 902}},
                    {'ReportRunState': {'name': sh, 'state': 'claude', 'seq': 1}},
                    {'ReportRunState': {'name': 'nobody', 'state': 'claude', 'seq': 1}},
                    {'AgentHook': {'name': sh}}, {'AgentHook': {'name': 'nobody'}}]:
            c().send(msg)
            s.settle()
    with s.step('a shell ends', state=True, quiet=0.4):
        s.create('short', attach=True)
        s.conn('d').input('short', b'X 3\n')
        s.expect('d', has('Exit'), 'Exit')
        s.expect('w1', removed('short'), 'reaped', 8)
    with s.step('search'):
        s.run(sh, 'E findme ' + word)
        s.run(moved, 'E findme again')
        for i, msg in enumerate([
                {'query': 'findme', 'names': [], 'limit': 50}, {'query': 'echo:', 'names': [sh], 'limit': 2},
                {'query': word[:6], 'names': [], 'limit': 0}, {'query': 'nothing-like-this', 'names': []},
                {'query': '', 'names': []}, {'query': 'x' * 2000, 'names': []},
                {'query': 'hello', 'names': ['nobody']}]):
            c().send({'SearchScrollback': dict(msg, request_id=i + 1)})
            s.expect('c', lambda f, n=i + 1: len(controls(f, 'SearchResults')) + len(controls(f, 'Error')) >= n, 'search')
    with s.step('kill, closed list and reopen', state=True, quiet=0.4):
        for name in [ag['hermes'], ag['claude'], 'nobody']:
            c().send({'Kill': {'name': name}})
            s.settle(0.2)
        rows = s.ask('ListClosed', 'ClosedSessions')
        closed = {r['name']: r['id'] for r in rows[-1]['sessions']} if rows else {}
        s.settle()
        if ag['claude'] in closed:
            ident = closed[ag['claude']]
            c().send({'ReopenClosed': {'id': ident, 'name': sh}})
            s.settle()
            again = 'amber-3-1-0-back'
            c().send({'ReopenClosed': {'id': ident, 'name': again}})
            s.expect('w1', changed(again, run_state='claude'), 'reopened agent')
            s.commands[again] = 0
            s.attach('d', again)
            c().send({'ReopenClosed': {'id': ident, 'name': 'x9'}})
            ag['claude'] = again
        if 'lost' in closed:
            c().send({'ForgetClosed': {'id': closed['lost']}})
            c().send({'ForgetClosed': {'id': closed['lost']}})
        c().send({'ForgetClosed': {'id': 'not-an-id'}})
        s.ask('ListClosed', 'ClosedSessions')
    with s.step('usage'):
        deadline = time.monotonic() + 5
        probe = s.conn('u')
        while time.monotonic() < deadline:
            probe.send('GetUsage')
            probe.wait(has('Usage'), 2)
            got = controls(probe.take(), 'Usage')
            if got and got[-1]['providers']:
                break
            time.sleep(0.1)
        s.drop('u')
        s.late = []
        s.ask('GetUsage', 'Usage')
    with s.step('memory details'):
        got = s.ask('GetMemoryDetails', 'MemoryDetails')
        # Which processes there are and what they weigh is measured: compare
        # the shape of the report and which panes it covers.
        c().take()
        c().add(('ctl', {'MemoryDetailsShape': shape(got[-1]) if got else None}))
    with s.step('tasks and task actions', quiet=0.4):
        s.run(sh, 'S')
        sleeper = None
        for attempt in range(20):
            probe = s.conn('t')
            probe.send({'GetTasks': {'request_id': 7, 'open': [sh], 'history': False}})
            probe.wait(has('Tasks'), 4)
            got = controls(probe.take(), 'Tasks')
            panes = got[-1]['report']['panes'] if got else []
            for pane in panes:
                for proc in pane.get('processes') or []:
                    if pane['name'] == sh and proc['name'] == 'sleep':
                        sleeper = proc
            if sleeper:
                break
            time.sleep(0.1)
        s.drop('t')
        s.late = []
        if not sleeper:
            s.current['notes'].append('no sleep in the task list')
        else:
            c().add(('ctl', {'TaskRows': sorted(
                ([p['name'], len(pane_rows), pane['name']] for pane in panes if pane['name'] == sh
                 for pane_rows in [pane.get('processes') or []] for p in pane_rows))}))
            base = {'pane': sh, 'pid': sleeper['pid'], 'start_time': sleeper['start_time'], 'whole_tree': False}
            for i, change in enumerate([{'action': 'end', 'start_time': 1}, {'action': 'end', 'pane': moved},
                                        {'action': 'end', 'pid': 1}, {'action': 'end'}]):
                s.ask({'TaskAction': dict(base, request_id=10 + i, **change)}, 'TaskActionDone')
                s.settle()
    with s.step('recovery events', state=True):
        s.ask({'ListRecoveryEvents': {'limit': 100}}, 'RecoveryEvents')
        s.ask({'ListRecoveryEvents': {'limit': 3}}, 'RecoveryEvents')
    with s.step('clear recovery events', state=True):
        s.ask('ClearRecoveryEvents', 'RecoveryEventsCleared')
        s.ask({'ListRecoveryEvents': {}}, 'RecoveryEvents')
    with s.step('pi sideband'):
        name = ag['pi']
        bridge = s.conn('p')
        bridge.send({'PiBridgeHello': {'name': name}})
        s.expect('w1', has('PiBridgeStatus', name=name, available=True), 'bridge up')
        c().send({'PiBridgeCommand': {'name': name, 'command': 'Snapshot'}})
        c().send({'PiBridgeCommand': {'name': name, 'command': {'Prompt': {'message': s.word(), 'delivery': 'steer'}}}})
        s.settle()
        bridge.send({'PiEvent': {'name': name, 'seq': 1, 'event': {'kind': 'agent_start', 'n': rng.randrange(9)}}})
        bridge.send({'PiEvent': {'name': sh, 'seq': 2, 'event': {'type': 'agent_start'}}})
        c().send({'PiEvent': {'name': name, 'seq': 3, 'event': {'type': 'agent_start'}}})
        c().send({'PiBridgeHello': {'name': sh}})
        c().send({'PiBridgeCommand': {'name': sh, 'command': 'Snapshot'}})
        c().send({'PiHook': {'name': name, 'event': 'start', 'session_id': 'x', 'cwd': '/', 'pid': 1}})
        c().send({'SupervisorHello': {'name': name}})
        c().send({'SupervisorCommand': {'name': name, 'command': 'suspend'}})
        bridge.send({'PiEvent': {'name': name, 'seq': 4, 'event': {'type': 'no kind'}}})
        s.expect('p', has('Error'), 'refused event')
    with s.step('pi sideband goes away'):
        s.drop('p')
        s.settle(0.3)
        c().send({'PiBridgeCommand': {'name': ag['pi'], 'command': 'Snapshot'}})
    with s.step('activity and memory telemetry'):
        time.sleep(0.6)
        s.conn('w2').take()
        s.run(sh, 'E poke')
        s.expect('w2', has('Activity', name=sh), 'Activity', 3)
        s.expect('w2', has('MemoryStat', name=sh), 'MemoryStat', 8)
        s.expect('w2', has('MemoryPressure', level='normal'), 'MemoryPressure', 8)
    with s.step('messages only a daemon sends, and unknown ones'):
        for msg in ['SnapshotOk', 'RecoveryEventsCleared', {'Created': {'name': 'x'}}, {'Sessions': {'sessions': []}},
                    {'Exit': {'name': sh, 'code': 1}}, {'FromTheFuture': {'x': 1}}, 'AlsoUnknown']:
            c().send(msg)
        s.ask('ListSessions', 'SessionList')
    bad = [
        ('unknown tag', frame(99, b'')),
        ('oversized', struct.pack('>IB', 64 * 1024 * 1024 + 1, 0)),
        ('huge length', b'\xff\xff\xff\xff'),
        ('empty body', struct.pack('>I', 0)),
        ('not json', frame(0, b'{nope')),
        ('known message, wrong fields', control({'Kill': {'nom': 'x'}})),
        ('unknown message', control({'Zzz': {}})),
        ('short data header', frame(1, b'\x00')),
        ('short data name', frame(1, b'\x00\x09ab')),
        ('name not utf-8', frame(1, b'\x00\x02\xff\xfeab')),
        ('input for nobody', data('nobody', b'x') * 3),
        ('backlog frame from a client', frame(2, b'\x00\x01xhello')),
    ]
    for title, payload in bad:
        with s.step('malformed: ' + title):
            conn = s.conn('bad')
            conn.raw(payload + control('ListSessions'))
            conn.wait(lambda f: controls(f, 'SessionList'), 2)
            s.settle()
            s.drop('bad')
            s.ask('ListSessions', 'SessionList')
    with s.step('clients that leave in the middle', quiet=0.4):
        gone = s.conn('gone')
        gone.raw(control('ListSessions')[:7])
        gone.close()
        del s.conns['gone']
        for _ in range(3):
            leaver = socket.socket(socket.AF_UNIX)
            leaver.connect(SOCK)
            leaver.sendall(control({'Attach': {'name': sh, 'raw_client': False}}) + control('WatchSessions'))
            leaver.recv(rng.randint(1, 5000))
            leaver.close()
        s.run(sh, 'B 100000')
        s.ask('ListSessions', 'SessionList')
    with s.step('a late watcher'):
        s.conn('w3').send('WatchSessions')
        s.expect('w3', has('Sessions'), 'snapshot')
    for how, title in [(signal.SIGTERM, 'stop'), (signal.SIGKILL, 'crash')]:
        with s.step('before the %s' % title, state=True):
            s.run(sh, 'E before the %s %s' % (title, s.word()))
        with s.step(title, quiet=0.5):
            s.current['stopped'] = True
            code = s.stop(how)
            s.current['notes'].append('daemon exit %s, socket file left: %s' % (code, os.path.exists(SOCK)))
        # Agents die with their terminals in their own time: let them.
        time.sleep(0.4)
        with s.step('state after the %s' % title, state=True):
            s.current['stopped'] = True
        for name in list(s.conns):
            s.drop(name)
        s.late = []
        with s.step('restore after the %s' % title, state=True, quiet=0.6, merge=('w1',)):
            s.start()
            s.conn('w1').send('WatchSessions')
            s.expect('w1', has('Sessions'), 'snapshot')
            # Every pane has restarted what it runs, and every agent has said so.
            for name in [sh, moved] + [n for k, n in ag.items() if k != 'hermes']:
                s.ready(name)
                if name not in (sh, moved):
                    s.expect('w1', lambda f, n=name: any(
                        x['name'] == n and x['run_state'] == 'claude'
                        for b in controls(f, 'Sessions') for x in b['sessions']) or changed(n, run_state='claude')(f),
                        'agent back: ' + name, 10)
        with s.step('sessions after the %s' % title):
            s.ask('ListSessionsDetailed', 'Sessions')
        with s.step('screens after the %s' % title, quiet=0.5):
            rows = s.ask('ListSessions', 'SessionList')
            for name in rows[-1]['names'] if rows else []:
                s.commands[name] = 0
                s.attach('d', name, ready=False)
                s.expect('d', lambda f, n=name: output(f, n).count(b'READY') >= 2 or b'READY' in output(f, n), 'screen')
                s.settle(0.25)
        with s.step('panes work after the %s' % title, state=True):
            for name in [sh, moved, ag['claude'], ag['pi']]:
                s.run(name, 'E alive')
    with s.step('final stop'):
        s.current['stopped'] = True
        code = s.stop(signal.SIGTERM)
        s.current['notes'].append('daemon exit %s' % code)
    with s.step('what is left behind', state=True):
        s.current['stopped'] = True
        left = sorted(str(p.relative_to(ROOT)) for p in ROOT.rglob('*')
                      if p.is_socket() or (p.is_file() and p.relative_to(ROOT).parts[0] in ('home', 'run', 'cwd')))
        s.current['notes'] += [s.names.text(p) for p in left]


def merged(frames):
    """A watcher's frames as the session table they add up to: where agents
    report while the watcher registers, only the end is promised."""
    table = {}
    for f in frames:
        if f[0] != 'ctl':
            continue
        kind, body = kind_of(f[1]), body_of(f[1])
        for gone in body.get('removed', []) if kind == 'SessionsChanged' else []:
            table.pop(gone, None)
        for x in body.get('sessions' if kind == 'Sessions' else 'added', []):
            table[x['name']] = x
    return [('ctl', {'MergedSessions': {'sessions': [table[k] for k in sorted(table)]}})]


def times(value):
    if isinstance(value, dict):
        return {k: times(v) for k, v in value.items()}
    return '<time>' if type(value) is int and value > 1_000_000_000 else value


def shape(value):
    """The keys of a report and the sessions it names."""
    if isinstance(value, dict):
        return {k: shape(v) for k, v in sorted(value.items())}
    if isinstance(value, list):
        named = sorted((v for v in value if isinstance(v, dict) and str(v.get('name', '')).startswith('amber-')),
                       key=lambda v: v['name'])
        return [[v['name'], shape(v)] for v in named] if named else []
    if isinstance(value, str) and value.startswith('amber-'):
        return value
    return type(value).__name__


def side(seed, out):
    s = Side(seed)
    s.prepare()
    threading.Timer(110, lambda: (print('side timed out', file=sys.stderr), os._exit(3))).start()
    try:
        s.start()
        script(s)
    finally:
        Path(out).write_text(json.dumps(s.steps))
        if s.daemon and s.daemon.poll() is None:
            s.daemon.kill()
        os._exit(0 if sys.exc_info()[0] is None else 1)


# ---------------------------------------------------------------- compare
def lines(value):
    if value is None:
        return []
    text = json.dumps(value, indent=1, sort_keys=True, ensure_ascii=False)
    return text.split('\n')


def differences(a, b):
    """Printable differences between two values, cut to size."""
    la, lb = lines(a), lines(b)
    diff = list(difflib.unified_diff(la, lb, 'A', 'B', n=2, lineterm=''))
    result = []
    for i, line in enumerate(diff[:40]):
        if len(line) > 200 and line[:1] in '+-' and i + 1 < len(diff):
            # A long line: show it around the first character that differs.
            other = next((x for x in diff[i + 1:] if x[:1] == '+'), '') if line[0] == '-' else \
                next((x for x in diff[:i] if x[:1] == '-'), '')
            at = next((k for k, (p, q) in enumerate(zip(line[1:], other[1:])) if p != q),
                      min(len(line), len(other)))
            line = '%s len %d, differs at %d: ...%s...' % (line[0], len(line) - 1, at, line[max(1, at - 60):at + 100])
        result.append('    ' + line)
    if len(diff) > 40:
        result.append('    ... %d more lines' % (len(diff) - 40))
    return result


def compare(a, b):
    bad = []
    for i in range(max(len(a), len(b))):
        x = a[i] if i < len(a) else {}
        y = b[i] if i < len(b) else {}
        title = x.get('step') or y.get('step')
        for part in ('notes', 'got', 'state'):
            p, q = x.get(part), y.get(part)
            if p == q:
                continue
            if part == 'notes':
                bad.append(['step %d (%s): notes' % (i + 1, title)] + differences(p, q))
                continue
            for key in sorted(set(p or {}) | set(q or {})):
                u, v = (p or {}).get(key), (q or {}).get(key)
                if u != v:
                    bad.append(['step %d (%s): %s %s' % (i + 1, title, part, key)] + differences(u, v))
    return bad


def main():
    if sys.argv[1:2] == ['--side']:
        return side(int(sys.argv[2]), sys.argv[3])
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    seed = int(sys.argv[3]) if len(sys.argv) == 4 else random.randrange(1 << 31)
    work = Path(tempfile.mkdtemp(prefix='amber-session.'))
    keep = os.environ.get('KEEP')
    began = time.monotonic()
    try:
        procs = []
        for label, binary in zip('AB', sys.argv[1:3]):
            d = work / label
            for sub in ('bin', 'fake', 'h'):
                (d / sub).mkdir(parents=True)
            shutil.copy(os.path.realpath(binary), d / 'bin/amber')
            for name in ['fakesh'] + AGENTS:
                shutil.copy(HERE / 'fake.py', d / 'fake' / name)
                (d / 'fake' / name).chmod(0o755)
            shutil.copy(__file__, d / 'h/session.py')
            procs.append(subprocess.Popen(
                [str(HERE / 'sandbox.sh'), str(d), 'timeout', '-s', 'KILL', '130', sys.executable, '-I',
                 '/tmp/amb/h/session.py', '--side', str(seed), '/tmp/amb/out.json'],
                stdin=subprocess.DEVNULL))
        codes = [p.wait() for p in procs]
        runs = []
        for label in 'AB':
            path = work / label / 'out.json'
            runs.append(json.loads(path.read_text()) if path.exists() else [])
        bad = compare(*runs)
        stuck = [n for r in runs for step in r for n in step['notes'] if n.startswith(('timed out', 'harness', 'no '))]
        for block in bad:
            print('\n'.join(block))
        for i, step in enumerate(runs[0]):
            for note in step['notes']:
                if note.startswith(('timed out', 'harness', 'no ')):
                    print('note, both or A: step %d (%s): %s' % (i + 1, step['step'], note))
        steps = min(len(r) for r in runs)
        verdict = 'same' if not bad and not any(codes) and steps and not stuck else 'DIFFERENT'
        print('seed %d, %d steps, %d differences, %d unmet expectations, %.0f s: %s'
              % (seed, steps, len(bad), len(stuck), time.monotonic() - began, verdict))
        if keep:
            shutil.rmtree(keep, ignore_errors=True)
            shutil.copytree(work, keep, symlinks=True, ignore=lambda d, names: [
                n for n in names if (Path(d) / n).is_socket() or (Path(d) / n).is_fifo()])
        return 0 if verdict == 'same' else 1
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
