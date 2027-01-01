#!/usr/bin/env python3
"""web_session.py <amber A> <amber B> [seed]

Starts for each side its own daemon and its own `amber web`, each in its own
sandbox under the same paths, plays one script to both and compares everything
a client can see: HTTP answers byte for byte, WebSocket messages, what reaches
the daemon, the router and the browser host, files and their modes, and the
server's log. Exit 0: no difference."""
import base64, gzip, hashlib, json, os, random, re, shutil, signal, socket, struct
import subprocess, sys, tempfile, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import session  # the daemon side: paths, connections, rules, comparison
from session import ROOT, SOCK, controls, has

PORT = 17717
ROUTER_PORT = 7719
HOSTPORT = '127.0.0.1:%d' % PORT
STATE = ROOT / 'state'
WS_KEY = 'dGhlIHNhbXBsZSBub25jZQ=='
BROWSER_TOKEN = 'B' * 43
ROUTER_TOKEN = 'made-up-router-token'
GATEWAY_KEY = 'a' * 64
STUBS = ['systemctl', 'journalctl', 'tailscale', 'curl', 'launchctl', 'xdg-open', 'systemd-run']

# ---------------------------------------------------------------- rules
# Besides those of session.py (times, pids, random ids, measured figures).
WEB_MEASURED = {'uptime_secs', 'queuedAgeMs', 'queuedBytes', 'queuedMessages', 'upstreamQueuedAgeMs',
                'upstreamQueuedBytes', 'upstreamQueuedMessages', 'startTime', 'sampled_at_ms',
                'cpu', 'memory_kb', 'swap_kb'}
TELEMETRY = {'activity', 'memory', 'memoryPressure', 'resourcePressure', 'memoryGuard'}
LIBRARY_ERRORS = ('request head exceeds', 'request exceeds', 'malformed request line', 'malformed header line')


class Rules:
    def __init__(self):
        self.names = session.Names()
        self.secrets = {}

    def secret(self, value, kind):
        if value and value not in self.secrets:
            self.secrets[value] = '<%s-%d>' % (kind, 1 + sum(v.startswith('<' + kind) for v in self.secrets.values()))
        return self.secrets.get(value, value)

    def text(self, s):
        for value, name in self.secrets.items():
            s = s.replace(value, name)
        s = re.sub(r'amber-clip-[A-Za-z0-9_-]{16}', 'amber-clip-<random>', s)
        s = re.sub(r' \(os error \d+\)', ' (os error)', s)
        return self.names.text(s)

    def json(self, s):
        """The rules on JSON text, so that order, spacing and escapes stay."""
        # Nothing queued is null, and that is a matter of the moment.
        s = re.sub(r'"(queuedAgeMs|upstreamQueuedAgeMs)":null', r'"\1":<measured>', s)
        for key, by in [('sessions', 'name'), ('clients', 'id')]:
            s = unordered(s, '"%s":[' % key, by)
        def number(m):
            key, value = m.group(1), float(m.group(2))
            if key in WEB_MEASURED or session.MEASURED.search(key):
                return '"%s":<measured>' % key
            if key in (session.TIME_KEYS | {'closedAt'}) and value > 1_000_000_000:
                return '"%s":<time>' % key
            if key in session.PID_KEYS and value:
                return '"%s":%s' % (key, self.names('pid', m.group(2)))
            return m.group()
        s = re.sub(r'"([A-Za-z_]+)":(-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)', number, s)
        s = re.sub(r'"epoch":"(\d+)"', lambda m: m.group() if m.group(1) == '0'
                   else '"epoch":"%s"' % self.names('epoch', m.group(1)), s)
        return self.text(s)

    def blob(self, data):
        if len(data) > 1500:
            return 'sha256 %s, %d bytes' % (hashlib.sha256(data).hexdigest()[:24], len(data))
        return self.text(data.decode('latin-1'))


def unordered(text, opening, by):
    """Rust lists live sessions and connected clients in hash order. Sort the
    elements of that one array, each left as written."""
    at = text.find(opening)
    if at < 0:
        return text
    start = at = at + len(opening)
    decode, items = json.JSONDecoder().raw_decode, []
    try:
        while text[at] != ']':
            value, end = decode(text, at)
            if not isinstance(value, dict) or 'slot' not in value and 'open' not in value:
                return text  # another list, with an order of its own
            items.append((str(value.get(by)), text[at:end]))
            at = end + (text[end] == ',')
    except (ValueError, IndexError):
        return text
    return text[:start] + ','.join(item for _, item in sorted(items)) + text[at:]


def until(check, timeout=6, step=0.02):
    deadline = time.monotonic() + timeout
    while True:
        value = check()
        if value:
            return value
        if time.monotonic() > deadline:
            return value
        time.sleep(step)


def masked(opcode, payload, fin=True, mask=True, rsv=0, length=None):
    head = bytearray([(0x80 if fin else 0) | (rsv << 4) | opcode])
    size = len(payload) if length is None else length
    bit = 0x80 if mask else 0
    if size < 126:
        head.append(bit | size)
    elif size < 65536:
        head.append(bit | 126)
        head += struct.pack('>H', size)
    else:
        head.append(bit | 127)
        head += struct.pack('>Q', size)
    # An all-zero key: the payload goes as it is.
    return bytes(head) + (b'\0\0\0\0' if mask else b'') + payload


class WS:
    """One browser socket: a handshake of our own, then every frame recorded."""

    def __init__(self, side, label, cookie, extra='', path='/ws', key=WS_KEY, rcvbuf=None, read=True):
        self.side, self.label = side, label
        self.items, self.taken, self.cond = [], 0, threading.Condition()
        self.last = time.monotonic()
        self.seen_sessions = None
        self.panes = False  # a terminal was opened: telemetry must stop
        self.sock = socket.socket()
        if rcvbuf:
            self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
        self.sock.connect(('127.0.0.1', PORT))
        self.sock.settimeout(10)
        head = 'GET %s HTTP/1.1\r\nHost: %s\r\n' % (path, HOSTPORT)
        if cookie:
            head += 'Cookie: %s\r\n' % cookie
        if key is not None:
            head += 'Sec-WebSocket-Key: %s\r\n' % key
        self.sock.sendall((head + extra + 'Upgrade: websocket\r\nConnection: Upgrade\r\n'
                           'Sec-WebSocket-Version: 13\r\n\r\n').encode('latin-1'))
        got = bytearray()
        try:
            while b'\r\n\r\n' not in got:
                chunk = self.sock.recv(4096)
                if not chunk:
                    break
                got += chunk
        except OSError:
            pass
        head, _, self.rest = bytes(got).partition(b'\r\n\r\n')
        self.handshake = side.rules.text(head.decode('latin-1'))
        self.open = head.startswith(b'HTTP/1.1 101')
        self.sock.settimeout(None)
        self.thread = None
        if self.open and read:
            self.start()
        side.sockets[label] = self

    def start(self):
        self.thread = threading.Thread(target=self.read, daemon=True)
        self.thread.start()

    def read(self):
        buf = bytearray(self.rest)
        while True:
            while len(buf) >= 2:
                size, at = buf[1] & 127, 2
                if size == 126:
                    if len(buf) < 4:
                        break
                    size, at = struct.unpack_from('>H', buf, 2)[0], 4
                elif size == 127:
                    if len(buf) < 10:
                        break
                    size, at = struct.unpack_from('>Q', buf, 2)[0], 10
                if len(buf) < at + size:
                    break
                self.add(buf[0], bytes(buf[at:at + size]))
                del buf[:at + size]
            try:
                chunk = self.sock.recv(1 << 18)
            except OSError:
                chunk = b''
            if not chunk:
                break
            buf += chunk
        if buf:
            self.add(None, b'half a frame')
        self.add(None, b'end of stream')

    def add(self, first, payload):
        if first is None:
            item = ('end', payload.decode())
        elif first == 0x81:
            try:
                text = payload.decode()
                item = ('text', text, json.loads(text))
            except ValueError:
                item = ('frame', first, payload)
        elif first == 0x82:
            item = ('binary', payload)
        else:
            item = ('frame', first, payload)
        with self.cond:
            self.items.append(item)
            if not (item[0] == 'text' and item[2].get('t') in TELEMETRY | {'sessions'}):
                self.last = time.monotonic()
            self.cond.notify_all()

    # ---- sending
    def raw(self, data):
        with self.cond:
            self.last = time.monotonic()
        try:
            self.sock.sendall(data)
        except OSError:
            pass

    def frame(self, opcode, payload=b'', **kind):
        self.raw(masked(opcode, payload, **kind))

    def send(self, msg):
        if isinstance(msg, dict) and msg.get('t') in ('open', 'piOpen'):
            self.panes = True
        self.frame(1, (msg if isinstance(msg, str) else json.dumps(msg)).encode())

    def type(self, data):
        self.frame(2, data)

    # ---- waiting
    def wait(self, check, timeout=6):
        """True once check(items since the last take) holds."""
        deadline = time.monotonic() + timeout
        with self.cond:
            while True:
                new = self.items[self.taken:]
                if check(new):
                    return True
                left = deadline - time.monotonic()
                if left <= 0 or any(x[0] == 'end' for x in new):
                    return False
                self.cond.wait(left)

    def expect(self, check, what, timeout=6):
        if not self.wait(check, timeout):
            self.side.current['notes'].append('timed out on %s waiting for %s' % (self.label, what))

    def message(self, t, timeout=6, **fields):
        self.expect(lambda f: any(x[0] == 'text' and x[2].get('t') == t and
                                  all(x[2].get(k) == v for k, v in fields.items()) for x in f),
                    'message %s %s' % (t, fields or ''), timeout)

    def ask(self, msg, *types, timeout=6):
        """Send, and wait for one more message of these types than there were."""
        def count():
            return sum(1 for x in self.items if x[0] == 'text' and x[2].get('t') in types)
        with self.cond:
            before = count()
        self.send(msg)
        self.expect(lambda f: count() > before, 'an answer to %.80s' % json.dumps(msg), timeout)

    def bytes_until(self, needle, timeout=6):
        self.expect(lambda f: needle in binary(f), 'output %r' % needle[-40:], timeout)

    def ended(self, timeout=6):
        self.expect(lambda f: any(x[0] == 'end' for x in f), 'the end of the socket', timeout)

    def take(self):
        with self.cond:
            new = self.items[self.taken:]
            self.taken = len(self.items)
            return new

    def close(self, how=socket.SHUT_RDWR):
        try:
            self.sock.shutdown(how)
        except OSError:
            pass
        if self.thread:
            self.thread.join(3)
        self.sock.close()

    # ---- what is compared
    def canonical(self, merge):
        """Streams that Rust orders by itself; between them nothing is fixed."""
        rules = self.side.rules
        got, out, sessions, replay, reply = {}, bytearray(), None, False, False

        def flush():
            if out:
                got.setdefault('pane', []).append({'output': rules.blob(bytes(out))})
                out.clear()

        opened = False
        for item in self.take():
            if item[0] == 'text':
                kind, text = item[2].get('t'), item[1]
                if kind == 'sessions':
                    sessions = rules.json(text)
                elif kind in TELEMETRY:
                    self.side.telemetry.setdefault(self.label, set()).add(kind)
                    if opened and kind != 'memoryGuard':
                        got.setdefault('telemetry on a pane socket', []).append(kind)
                elif kind == 'upstream' or (kind == 'error' and item[2].get('msg') == 'daemon unreachable'):
                    # One per attempt to reconnect: how many, and in which step
                    # of an outage, is timing. Step records them at its end.
                    link = self.side.link.setdefault(self.label, [])
                    if text not in link:
                        link.append(text)
                elif kind in ('backlog', 'exit'):
                    flush()
                    if kind == 'backlog':
                        opened, replay = True, True
                        if merge:
                            text = re.sub(r'"endOffset":\d+', '"endOffset":<measured>', text)
                    got.setdefault('pane', []).append(rules.json(text))
                else:
                    reply = kind == 'backlogReply'
                    got.setdefault('replies', []).append(rules.json(text))
            elif item[0] == 'binary':
                if reply:
                    reply = False
                    got.setdefault('replies', []).append({'binary': rules.blob(item[1])})
                elif replay and not merge:
                    # The history is exactly one frame.
                    replay = False
                    got.setdefault('pane', []).append({'replay': rules.blob(item[1])})
                else:
                    out.extend(item[1])
            elif item[0] == 'frame':
                got.setdefault('frames', []).append([item[1], rules.blob(item[2])])
            else:
                got.setdefault('frames', []).append([item[1]])
        flush()
        if sessions is not None and sessions != self.seen_sessions:
            self.seen_sessions = sessions
            got['sessions'] = [sessions]
        return got


def binary(items):
    return b''.join(x[1] for x in items if x[0] == 'binary')


# ---------------------------------------------------------------- fake services
class Router:
    """Stands where amber-router listens. `answer` is what it sends back."""

    def __init__(self, side):
        self.side, self.answer, self.sock = side, b'', None

    def start(self):
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(('127.0.0.1', ROUTER_PORT))
        self.sock.listen(8)
        threading.Thread(target=self.serve, args=(self.sock,), daemon=True).start()

    def reply(self, status, body):
        body = body.encode() if isinstance(body, str) else json.dumps(body).encode()
        self.answer = b'HTTP/1.1 %d X\r\nContent-Length: %d\r\nConnection: close\r\n\r\n%s' % (
            status, len(body), body)

    def serve(self, sock):
        while True:
            try:
                conn, _ = sock.accept()
            except OSError:
                return
            with conn:
                conn.settimeout(3)
                got = bytearray()
                try:
                    while True:
                        head, sep, body = bytes(got).partition(b'\r\n\r\n')
                        m = re.search(rb'Content-Length: (\d+)', head)
                        if sep and len(body) >= int(m.group(1) if m else 0):
                            break
                        chunk = conn.recv(65536)
                        if not chunk:
                            break
                        got += chunk
                    self.side.record('router got', self.side.rules.text(got.decode('latin-1')))
                    conn.sendall(self.answer)
                except OSError:
                    pass


class BrowserHost:
    """Stands where the resident desktop app listens for the browser pane."""

    def __init__(self, side, path):
        self.side, self.path, self.script, self.sock = side, path, {}, None

    def start(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        os.chmod(self.path.parent, 0o700)
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.bind(str(self.path))
        self.sock.listen(8)
        threading.Thread(target=self.serve, args=(self.sock,), daemon=True).start()

    def stop(self):
        if self.sock:
            self.sock.shutdown(socket.SHUT_RDWR)
            self.sock.close()
            self.path.unlink()
            self.sock = None

    def serve(self, sock):
        while True:
            try:
                conn, _ = sock.accept()
            except OSError:
                return
            threading.Thread(target=self.talk, args=(conn,), daemon=True).start()

    def talk(self, conn):
        def read(n):
            got = b''
            while len(got) < n:
                chunk = conn.recv(n - len(got))
                if not chunk:
                    raise OSError('gone')
                got += chunk
            return got

        def send(body):
            if not isinstance(body, bytes):
                body = json.dumps(body).encode()
            conn.sendall(struct.pack('>I', len(body)) + body)

        conn.settimeout(3)
        try:
            with conn:
                count = 0
                while True:
                    size = struct.unpack('>I', read(4))[0]
                    msg = json.loads(read(size))
                    if 'token' in msg:
                        if self.script.get('probe', True) is False:
                            return
                        send(self.script.get('hello', {'ok': True}))
                        continue
                    self.side.record('browser host got', self.side.rules.json(json.dumps(msg, sort_keys=True)))
                    if msg.get('role') == 'ui':
                        send(self.script.get('role', {'ok': True}))
                        continue
                    replies = self.script.get('replies', [])
                    if count >= len(replies):
                        return
                    for item in replies[count]:
                        if isinstance(item, tuple):  # a frame with a chosen length
                            conn.sendall(struct.pack('>I', item[0]) + item[1])
                        else:
                            if isinstance(item, dict) and item.get('requestId') == '?':
                                item = dict(item, requestId=msg.get('requestId'))
                            send(item)
                    count += 1
                    if self.script.get('close'):
                        return
        except (OSError, ValueError, struct.error):
            pass


# ---------------------------------------------------------------- one side
class Side(session.Side):
    def __init__(self, seed):
        super().__init__(seed)
        self.rules = Rules()
        self.sockets = {}
        self.web = None
        self.log_at = 0
        self.stub_at = 0
        self.telemetry = {}
        self.link = {}
        self.router = Router(self)
        self.host = BrowserHost(self, ROOT / 'run/amber-ide/browser-host.sock')
        self.web_env = dict(self.env, PATH='%s/stubs:%s/fake:/usr/bin:/bin' % (ROOT, ROOT), TMPDIR=str(ROOT / 'tmp'))
        self.token = self.cookie = ''

    def prepare(self):
        super().prepare()
        for d in ['stubs', 'stub', 'tmp', 'launch']:
            (ROOT / d).mkdir(exist_ok=True)
        os.chmod(ROOT / 'launch', 0o700)
        os.chmod(STATE, 0o700)
        for name in STUBS:
            path = ROOT / 'stubs' / name
            path.write_text('#!/bin/sh\nn=${0##*/}\nprintf \'%s %s\\n\' "$n" "$*" >>/tmp/amb/stubs.log\n'
                            '[ -f /tmp/amb/stub/$n.out ] && cat /tmp/amb/stub/$n.out\n'
                            '[ -f /tmp/amb/stub/$n.err ] && cat /tmp/amb/stub/$n.err >&2\n'
                            '[ -f /tmp/amb/stub/$n.code ] && exit "$(cat /tmp/amb/stub/$n.code)"\nexit 0\n')
            path.chmod(0o755)

    def stub(self, name, out='', err='', code=0):
        for suffix, value in [('out', out), ('err', err), ('code', str(code))]:
            (ROOT / 'stub' / ('%s.%s' % (name, suffix))).write_text(value)

    # ---- recording
    def record(self, key, value):
        with self.lock:
            self.current['got'].setdefault(key, []).append(value)

    lock = threading.Lock()

    def step(self, title, quiet=0.12, merge=False, sync=True):
        side, began = self, 0

        class Step:
            def __enter__(self):
                nonlocal began
                began = time.monotonic()
                side.current = {'step': title, 'notes': [], 'got': {}}
                side.telemetry = {}

            def __exit__(self, kind, error, trace):
                if kind:
                    side.current['notes'].append('harness: %s: %s' % (kind.__name__, error))
                if sync:
                    side.sync()
                side.settle(quiet)
                if side.web and side.web.poll() is not None:
                    side.record('web ended', side.web.returncode)
                for label, ws in sorted(side.sockets.items()):
                    for key, value in ws.canonical(merge).items():
                        side.record('%s %s' % (label, key), value)
                for name, conn in sorted(side.conns.items()):
                    for frame in conn.take():
                        if frame[0] == 'ctl' and session.kind_of(frame[1]) == 'PiBridgeCommand':
                            side.record('the Pi bridge got', side.rules.json(json.dumps(frame[1], sort_keys=True)))
                if side.daemon and side.daemon.poll() is None:
                    for label, texts in sorted(side.link.items()):
                        side.record('%s link' % label, texts)
                    side.link = {}
                side.logs()
                if os.environ.get('TIMES') and time.monotonic() - began > 1:
                    print('   %.1f s %s' % (time.monotonic() - began, title), file=sys.stderr)
                side.steps.append(side.current)
                return kind is not None and issubclass(kind, Exception)

        return Step()

    def settle(self, quiet=0.12):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            idle = time.monotonic() - max([s.last for s in self.sockets.values()] +
                                          [c.last for n, c in self.conns.items() if n == 'p'] or [0])
            if idle >= quiet:
                return
            time.sleep(min(0.04, quiet - idle + 0.005))

    def logs(self):
        path = ROOT / 'web.log'
        if not path.exists():
            return
        data = path.read_bytes()
        new, self.log_at = data[self.log_at:], len(data)
        lines = []
        for line in new.decode('utf-8', 'replace').splitlines():
            # Rust panics on a few absurd requests; the answer is what counts.
            if "panicked at" in line or line.startswith(('note: run with', 'attempt to ', 'range ')):
                continue
            if line.startswith('amber web: connection error: '):
                rest = line[29:]
                if not rest.startswith(LIBRARY_ERRORS):
                    line = line[:29] + '<library error>'
            line = re.sub(r'\(\d+ messages, \d+ bytes queued\)', '(<measured>)', line)
            line = re.sub(r'(daemon link read failed|daemon frame decode failed): .*', r'\1: <os error>', line)
            lines.append(self.rules.text(line))
        # The daemon link's lines repeat with each attempt.
        for line in sorted(set(lines)):
            self.record('log', line)
        stub = ROOT / 'stubs.log'
        if stub.exists():
            text = stub.read_text()
            new, self.stub_at = text[self.stub_at:], len(text)
            for line in new.splitlines():
                if 'show-environment' not in line:
                    self.record('commands run', self.rules.text(line))

    # ---- the two programs
    def start_web(self, env=None, args=()):
        log = open(ROOT / 'web.log', 'ab')
        self.web = subprocess.Popen(
            [str(ROOT / 'bin/amber'), 'web', '--port', str(PORT), '--root', str(STATE), '--socket', SOCK, *args],
            env=env or self.web_env, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=log, stderr=log)

        def listening():
            if self.web.poll() is not None:
                raise SystemExit('amber web ended: ' + (ROOT / 'web.log').read_text()[-2000:])
            try:
                socket.create_connection(('127.0.0.1', PORT), 1).close()
                return True
            except OSError:
                return False

        if not until(listening, 10):
            raise SystemExit('amber web does not listen')

    def stop_web(self):
        self.web.send_signal(signal.SIGTERM)
        try:
            code = self.web.wait(5)
        except subprocess.TimeoutExpired:
            self.web.kill()
            code = 'still running after 5 s'
        self.record('web stopped', code)
        self.web = None
        for ws in list(self.sockets.values()):
            ws.thread and ws.thread.join(3)

    def run_web(self, label, args, env=None, timeout=8):
        """`amber web ...` that ends by itself."""
        try:
            r = subprocess.run([str(ROOT / 'bin/amber'), 'web', *args], env=env or self.web_env, cwd=ROOT,
                               stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            self.current['notes'].append('timed out: amber web ' + ' '.join(args))
            return ''
        m = re.search(rb'#t=([A-Za-z0-9_-]+)', r.stdout)
        if m:
            self.rules.secret(m.group(1).decode(), 'token')
        err = r.stderr.decode('utf-8', 'replace')
        if r.returncode:
            # Library and OS texts need not match; Amber's own must.
            err = re.sub(r'(Address already in use|Permission denied|Is a directory|Not a directory)[^\n]*',
                         '<os error>', err)
        self.record(label, {'exit': r.returncode, 'stdout': self.rules.text(r.stdout.decode('latin-1')),
                            'stderr': self.rules.text(err)})
        return m.group(1).decode() if m else ''

    def file(self, label, path):
        path = Path(path)
        try:
            mode = '%o' % (path.lstat().st_mode & 0o7777)
        except OSError:
            self.record(label, 'no file')
            return
        if path.is_symlink():
            self.record(label, [mode, 'symlink'])
        elif path.is_dir():
            self.record(label, [mode, 'directory'])
        else:
            self.record(label, [mode, self.rules.blob(path.read_bytes())])

    # ---- HTTP
    def exchange(self, request, shut=False, pieces=0, timeout=6):
        """Send raw bytes, read to the end. A reset counts as the end."""
        got, end = bytearray(), 'closed'
        s = socket.socket()
        try:
            s.settimeout(timeout)
            s.connect(('127.0.0.1', PORT))
            try:
                if pieces:
                    at = 0
                    while at < len(request):
                        n = self.rng.randint(1, pieces)
                        s.sendall(request[at:at + n])
                        at += n
                        time.sleep(0.002)
                else:
                    s.sendall(request)
                if shut:
                    s.shutdown(socket.SHUT_WR)
            except OSError:
                pass
            while True:
                try:
                    chunk = s.recv(1 << 16)
                except socket.timeout:
                    end = 'still open after %d s' % timeout
                    break
                except OSError:
                    break
                if not chunk:
                    break
                got += chunk
                if got.startswith(b'HTTP/1.1 101') and b'\r\n\r\n' in got:
                    end = 'upgraded'
                    break
        finally:
            s.close()
        head, sep, body = bytes(got).partition(b'\r\n\r\n')
        lines = head.decode('latin-1').split('\r\n') if head else []
        return lines, sep, body, end

    def describe(self, lines, sep, body, end):
        for line in lines:
            m = re.match(r'Set-Cookie: amber_web=([^;]+)', line)
            if m:
                self.rules.secret(m.group(1), 'cookie')
        lines = [self.rules.text(x) for x in lines]
        if lines and lines[0].startswith('HTTP/1.1 101'):
            body = b''  # frames, and which have arrived is timing; WS judges them
        if any(x == 'Content-Type: application/json' for x in lines) and body:
            shown = self.rules.json(body.decode('utf-8', 'surrogateescape'))
            if shown != body.decode('utf-8', 'surrogateescape'):
                # Replaced figures change the length: check it, then hide it.
                lines = ['Content-Length: <as sent>' if x == 'Content-Length: %d' % len(body) else x for x in lines]
        else:
            shown = self.rules.blob(body)
        return {'head': lines, 'end of head': bool(sep), 'body': shown, 'then': end}

    def http(self, label, method, path, headers=(), body=b'', cookie=None, length=True, host=True, **how):
        request = '%s %s HTTP/1.1\r\n' % (method, path)
        if host:
            request += 'Host: %s\r\n' % HOSTPORT
        if cookie:
            request += 'Cookie: %s\r\n' % cookie
        for h in headers:
            request += h + '\r\n'
        if isinstance(body, str):
            body = body.encode()
        if length and (body or method in ('POST', 'PUT')):
            request += 'Content-Length: %d\r\n' % len(body)
        return self.raw_http(label, request.encode('latin-1') + b'\r\n' + body, **how)

    def raw_http(self, label, request, **how):
        lines, sep, body, end = self.exchange(request, **how)
        self.record(label, self.describe(lines, sep, body, end))
        return (lines[0].split(' ')[1] if lines else ''), lines, body

    def get(self, path, cookie=None):
        """Fetch without recording: for waiting."""
        request = 'GET %s HTTP/1.1\r\nHost: %s\r\nCookie: %s\r\n\r\n' % (path, HOSTPORT, cookie or self.cookie)
        _, _, body, _ = self.exchange(request.encode())
        try:
            return json.loads(body)
        except ValueError:
            return None

    def login(self, label='login', token=None, headers=()):
        status, lines, _ = self.http(label, 'POST', '/api/auth', headers, body=token or self.token)
        for line in lines:
            m = re.match(r'Set-Cookie: (amber_web=[^;]+)', line)
            if m:
                return m.group(1)
        return ''

    # ---- the daemon, asked directly
    def rows(self):
        got = self.ask('ListSessionsDetailed', 'Sessions', conn='c')
        return sorted(got[-1]['sessions'], key=lambda x: x['name']) if got else []

    def row(self, name):
        return next((r for r in self.rows() if r['name'] == name), {})

    def sync(self):
        """Wait until the server's list says what the daemon's says, and record it."""
        if not self.web or not self.daemon or self.daemon.poll() is not None or not self.cookie:
            return
        keys = ['name', 'kind', 'cwd', 'cols', 'rows', 'run_state', 'alive', 'title', 'protected', 'slot']
        seen = {}

        def same():
            rows = self.rows()
            page = self.get('/api/sessions')
            if page is None:
                return False
            seen['rows'] = rows
            return page['upstreamFresh'] and sorted(([r.get(k) for k in keys] for r in rows), key=str) == \
                sorted(([r.get(k) for k in keys] for r in page['sessions']), key=str)

        if not until(same, 5, 0.06):
            self.current['notes'].append('timed out: the server never caught up with the daemon')
        # The pushes lag the route by a moment: wait for each socket's last one.
        def ordered(message):
            return (message['layout'], sorted(message['sessions'], key=lambda r: r['name']))

        def told(ws):
            with ws.cond:
                sent = [x[2] for x in ws.items if x[0] == 'text' and x[2].get('t') == 'sessions']
            page = self.get('/api/sessions')
            return not sent or page is None or ordered(sent[-1]) == ordered(page)

        for label, ws in sorted(self.sockets.items()):
            open_ = ws.thread and ws.thread.is_alive() and not any(x[0] == 'end' for x in ws.items)
            if open_ and label[0] != 'v' and not until(lambda: told(ws), 3, 0.06):
                self.current['notes'].append('timed out: %s never got the current list' % label)
        self.record('daemon sessions', self.rules.json(json.dumps(
            [[r.get(k) for k in keys] + [r.get('memory_limit_kb'), r.get('memory_limit_custom')]
             for r in seen.get('rows', [])])))

    def make(self, name, kind='shell', title=None):
        msg = {'name': name, 'cwd': str(ROOT / 'cwd/plain'), 'kind': kind}
        if title:
            msg['title'] = title
        self.conn('c').send({'Create': msg})
        self.expect('c', has('Created', name=name), 'Created')
        self.greeted(name)

    def greeted(self, name):
        def ready():
            self.conn('c').send({'DumpBacklog': {'name': name}})
            mark = len(self.conn('c').frames)
            self.conn('c').wait(lambda f: any(x[0] == 'backlog' for x in self.conn('c').frames[mark:]), 2)
            got = [x for x in self.conn('c').frames[mark:] if x[0] == 'backlog' and x[1] == name]
            return got and b'READY ' in got[-1][2]
        if not until(ready, 8, 0.05):
            self.current['notes'].append('timed out waiting for the greeting of ' + name)

    def viewer(self, label, name, cookie=None, cursor=None, **more):
        ws = WS(self, label, cookie or self.cookie, **more)
        msg = {'t': 'open', 'name': name}
        if cursor is not None:
            msg['cursor'] = cursor
        ws.send(msg)
        ws.expect(lambda f: any(x[0] == 'text' and x[2].get('t') == 'backlog' for x in f)
                  and any(x[0] == 'binary' for x in f), 'the replay of ' + name)
        return ws

    def control(self, label, **more):
        ws = WS(self, label, self.cookie, **more)
        ws.message('sessions')
        return ws

    def leave(self, label, lists=True):
        """Take what the socket got, then forget it. Without `lists` if it was
        cut off: whether one more session list got through is timing."""
        ws = self.sockets.get(label)
        if not ws:
            return
        for key, value in ws.canonical(False).items():
            if lists or key != 'sessions':
                self.record('%s %s' % (label, key), value)
        del self.sockets[label]
        ws.close()

    def word(self):
        pool = 'a b Z 0 - é ß 漢 😀 % $ { "'.split(' ')
        return ''.join(self.rng.choice(pool) for _ in range(self.rng.randint(2, 12)))


# ---------------------------------------------------------------- the script
def startup(s):
    """Tokens, secret files, and everything that refuses to start."""
    token = STATE / 'web-token'
    with s.step('print-url mints a token once', sync=False):
        first = s.run_web('first', ['--print-url', '--root', str(STATE)])
        s.file('web-token', token)
        again = s.run_web('again', ['--print-url', '--root', str(STATE), '--port', str(PORT)])
        s.record('token kept', first == again and len(first) == 43)
    with s.step('new-token rotates', sync=False):
        new = s.run_web('new', ['--new-token', '--print-url', '--root', str(STATE)])
        s.record('token changed', new != first)
        s.file('web-token', token)
    with s.step('token files that are odd', sync=False):
        token.write_text('   \n')
        s.run_web('blank file', ['--print-url', '--root', str(STATE)])
        s.file('web-token', token)
        token.write_text('\n  made-up-token-by-hand \r\n\n')
        token.chmod(0o600)
        s.run_web('hand written', ['--print-url', '--root', str(STATE)])
        for mode in [0o640, 0o604, 0o400]:
            token.chmod(mode)
            s.run_web('mode %o' % mode, ['--print-url', '--root', str(STATE)])
        token.unlink()
        token.mkdir()
        s.run_web('a directory', ['--print-url', '--root', str(STATE)])
        token.rmdir()
        token.symlink_to(ROOT / 'stub/elsewhere')
        s.run_web('a link to nowhere', ['--print-url', '--root', str(STATE)])
        s.file('link target', ROOT / 'stub/elsewhere')
        token.unlink()
    with s.step('a state directory from the environment', sync=False):
        env = dict(s.web_env, XDG_STATE_HOME=str(ROOT / 'xdg'))
        s.run_web('from XDG_STATE_HOME', ['--print-url'], env=env)
        s.file('made directory', ROOT / 'xdg/amber-ide')
        s.file('made token', ROOT / 'xdg/amber-ide/web-token')
    with s.step('gateway files that are refused', sync=False):
        path = STATE / 'web-gateway.json'
        good = {'host': 'amber.example.test', 'user': 'owner', 'key': GATEWAY_KEY}
        bad = [('not json', '{'), ('unknown field', dict(good, extra=1)), ('missing field', {'host': 'x'}),
               ('empty host', dict(good, host='')), ('host with slash', dict(good, host='a/b')),
               ('user with space', dict(good, user=' owner')), ('empty user', dict(good, user='')),
               ('short key', dict(good, key='abc')), ('key not hex', dict(good, key='g' * 64))]
        for title, value in bad:
            path.write_text(value if isinstance(value, str) else json.dumps(value))
            path.chmod(0o600)
            s.run_web(title, ['--port', str(PORT), '--root', str(STATE), '--socket', SOCK], timeout=5)
        path.write_text(json.dumps(good))
        path.chmod(0o640)
        s.run_web('group readable', ['--port', str(PORT), '--root', str(STATE), '--socket', SOCK], timeout=5)
        path.unlink()
        path.symlink_to(ROOT / 'stub/gateway')
        s.run_web('a link', ['--port', str(PORT), '--root', str(STATE), '--socket', SOCK], timeout=5)
        path.unlink()


def no_daemon(s):
    with s.step('start without a daemon', sync=False):
        s.token = s.run_web('token', ['--print-url', '--root', str(STATE)])
        s.start_web()
        s.run_web('second server on the port', ['--port', str(PORT), '--root', str(STATE), '--socket', SOCK])
        time.sleep(1.4)  # one tick of the poll thread
        s.cookie = s.login()
        s.http('sessions', 'GET', '/api/sessions', cookie=s.cookie)
        s.http('usage', 'GET', '/api/usage', cookie=s.cookie)
        s.http('layout', 'GET', '/api/layout', cookie=s.cookie)
    with s.step('a browser without a daemon', sync=False, quiet=0.3):
        ws = s.control('w0')
        ws.message('error', msg='daemon unreachable')
        ws.send({'t': 'create', 'name': 'amber-9-1-0-x', 'cwd': '/', 'kind': 'shell'})
        ws.send({'t': 'kill', 'name': 'nobody'})
        ws.type(b'nothing')
        ws.send({'t': 'tasks', 'id': 1, 'open': [], 'history': False})
        ws.send({'t': 'task-action', 'id': 2, 'name': 'a', 'pid': 1, 'startTime': 1, 'wholeTree': False,
                 'action': 'end'})
        ws.message('task-action-done', id=2)
    with s.step('the daemon appears', sync=False, quiet=0.4):
        s.start()
        ws = s.sockets['w0']
        ws.expect(lambda f: any(x[0] == 'text' and x[2].get('t') == 'sessions' and x[2]['upstreamFresh']
                                for x in f), 'a fresh list', 10)
        time.sleep(0.4)
        s.leave('w0')


def usage_known(s):
    """The daemon looks for it after its start, the server asks once a minute."""
    def known():
        s.exchange(('POST /api/usage HTTP/1.1\r\nHost: %s\r\nCookie: %s\r\nContent-Length: 0\r\n\r\n'
                    % (HOSTPORT, s.cookie)).encode())
        return (s.get('/api/usage') or {}).get('providers')
    if not until(known, 10, 0.3):
        s.current['notes'].append('timed out: no usage')


def http_routes(s):
    sh, sh2, cl, pi = 'amber-1-1-0-aa', 'amber-1-1-1-bb', 'amber-1-2-0-cl', 'amber-1-2-1-pi'
    with s.step('four panes'):
        s.make(sh, title='first')
        s.make(sh2)
        s.make(cl, 'claude')
        s.make(pi, 'pi')
        usage_known(s)
    with s.step('every route without a login'):
        routes = [('GET', '/api/sessions'), ('GET', '/api/usage'), ('POST', '/api/usage'), ('GET', '/api/status'),
                  ('GET', '/api/bootstrap'), ('GET', '/api/layout'), ('POST', '/api/layout'),
                  ('GET', '/api/router/status'), ('GET', '/api/router/slots'), ('PUT', '/api/router/slots'),
                  ('GET', '/api/router/key?name=a'), ('GET', '/api/router/log'), ('POST', '/api/router/action'),
                  ('POST', '/api/browser/context'), ('POST', '/api/browser/command'),
                  ('POST', '/api/browser/recovery'), ('GET', '/api/browser/snapshot'),
                  ('POST', '/api/browser/import'), ('GET', '/api/browser/frame?id=x'), ('GET', '/ws')]
        for i, (method, path) in enumerate(routes):
            s.http('%02d' % i, method, path)
            s.http('%02d forged' % i, method, path, cookie='amber_web=forged')
    with s.step('methods that no route has'):
        paths = ['/', '/app.js', '/nope', '/api/auth', '/api/sessions', '/api/status', '/api/layout', '/ws', '/app',
                 '/assets/x.js', '/icon.png', '/manifest.webmanifest', '/api/clipboard-image', '/api/router/slots']
        for path in paths:
            for method in ['HEAD', 'DELETE', 'OPTIONS', 'PUT', 'PATCH', 'get', 'GET', 'POST']:
                s.http('%s %s' % (method, path), method, path)
    with s.step('the pages in the program'):
        for path in ['/', '/index.html', '/app.js', '/style.css', '/xterm.js', '/xterm-unicode-graphemes.js',
                     '/xterm.css', '/?x=1', '/app.js?v=2#f', '//app.js', '/App.js', '/%61pp.js', '*', 'app.js',
                     'http://127.0.0.1/', '/app', '/app/', '/assets/', '/assets/none.js', '/icon.png',
                     '/manifest.webmanifest', '/../web-token', '/web-token']:
            s.http('GET ' + path, 'GET', path)
        s.http('HEAD /app', 'HEAD', '/app')
    with s.step('cookies'):
        good = s.cookie
        for i, header in enumerate([good, 'a=b; ' + good + '; c=d', good.replace('=', ' = ') + ' ',
                                    'amber_web=wrong; ' + good, good + '; amber_web=wrong', good + 'x',
                                    good[:-1], 'amber_web=', 'amber_web', 'x=1;;' + good,
                                    good.replace('amber_web', 'AMBER_WEB'), '"' + good + '"']):
            s.http('cookie %d' % i, 'GET', '/api/bootstrap', cookie=header)
        s.http('two cookie headers', 'GET', '/api/bootstrap', ['Cookie: x=1', 'Cookie: ' + good])
        s.http('upper case header name', 'GET', '/api/bootstrap', ['COOKIE:   ' + good + '  '])
    with s.step('logging in'):
        for name, body in [('spaces round it', '  %s\r\n' % s.token), ('twice', s.token + s.token),
                           ('nothing', ''), ('not text', b'\xff\xfe')]:
            s.http(name, 'POST', '/api/auth', body=body)
        s.login('behind https', headers=['X-Forwarded-Proto: https'])
        s.login('behind http', headers=['X-Forwarded-Proto: http'])
        s.http('auth with a query', 'POST', '/api/auth?x=1', body=s.token)
        s.http('auth by GET', 'GET', '/api/auth')
        second = s.login('a second browser')
        s.http('the first cookie still works', 'GET', '/api/bootstrap', cookie=s.cookie)
        s.http('and the second', 'GET', '/api/bootstrap', cookie=second)
    with s.step('what Tailscale Serve sends'):
        hosts = ['box.tail1.ts.net', 'BOX.Tail1.TS.NET', 'box.tail1.ts.net:443', 'box.tail1.ts.net.',
                 'box.tail1.ts.net,evil.example', 'evil.example,box.tail1.ts.net', '[box.ts.net]:443', '.ts.net',
                 'ts.net', 'a.ts.net:', 'a.ts.net:x', 'a b.ts.net', 'a/b.ts.net', 'a\\b.ts.net', 'box.ts.net.evil',
                 '.a.ts.net', ' ,a.ts.net', 'é.ts.net', 'a.ts.net:1:2', '']
        for i, host in enumerate(hosts):
            common = ['Tailscale-User-Login: alice@example', 'X-Forwarded-Proto: https']
            s.http('forwarded host %d' % i, 'GET', '/api/bootstrap',
                   common + ['X-Forwarded-Host: ' + host.encode().decode('latin-1')])
            s.http('host header %d' % i, 'GET', '/api/bootstrap',
                   common + ['Host: ' + host.encode().decode('latin-1')], host=False)
            s.http('both %d' % i, 'GET', '/api/bootstrap',
                   common + [h + host.encode().decode('latin-1') for h in ('Host: ', 'X-Forwarded-Host: ')], host=False)
            s.http('other host %d' % i, 'GET', '/api/bootstrap', common + [
                'X-Forwarded-Host: box.tail1.ts.net', 'Host: ' + host.encode().decode('latin-1')], host=False)
        base = {'Host': 'box.tail1.ts.net', 'Tailscale-User-Login': 'alice@example', 'X-Forwarded-Proto': 'https',
                'X-Forwarded-Host': 'box.tail1.ts.net'}
        for i, change in enumerate([{}, {'Tailscale-User-Login': None}, {'Tailscale-User-Login': '  '},
                                    {'X-Forwarded-Proto': None}, {'X-Forwarded-Proto': 'HTTPS'},
                                    {'X-Forwarded-Proto': 'https,http'}, {'X-Forwarded-Host': None},
                                    {'Host': None}, {'Host': HOSTPORT}, {'Host': 'evil.example'}]):
            headers = ['%s: %s' % (k, v) for k, v in dict(base, **change).items() if v is not None]
            for route in ['/api/bootstrap', '/ws']:
                s.http('serve %d %s' % (i, route), 'GET', route, headers + ['Sec-WebSocket-Key: ' + WS_KEY],
                       host=False)
        full = ['%s: %s' % kv for kv in base.items()]
        s.http('no such route over Serve', 'GET', '/api/nothing', full, host=False)
        s.http('wrong token over Serve', 'POST', '/api/auth', full, body='wrong', host=False)
    with s.step('origins'):
        origins = [None, 'http://' + HOSTPORT, 'https://' + HOSTPORT, HOSTPORT, 'HTTP://' + HOSTPORT.upper(),
                   'http://box.ts.net', 'http://BOX.TS.NET', 'http://evil.example', 'null', '', 'http://' + HOSTPORT + '/',
                   'x://' + HOSTPORT + '://y', 'http://127.0.0.1']
        for i, origin in enumerate(origins):
            headers = ['X-Forwarded-Host: box.ts.net'] if s.rng.random() < 0.7 or i in (5, 6) else []
            if origin is not None:
                headers.append('Origin: ' + origin)
            s.http('usage %d' % i, 'POST', '/api/usage', headers, cookie=s.cookie)
            s.http('ws %d' % i, 'GET', '/ws', headers + ['Sec-WebSocket-Key: ' + WS_KEY], cookie=s.cookie)
            s.http('snapshot %d' % i, 'GET', '/api/browser/frame', headers, cookie=s.cookie) if i == 7 else None
        s.http('ws without a key', 'GET', '/ws', cookie=s.cookie)
        s.http('ws without an upgrade header', 'GET', '/ws', ['Sec-WebSocket-Key: whatever'], cookie=s.cookie,
              )
        s.http('HEAD ws', 'HEAD', '/ws', ['Sec-WebSocket-Key: ' + WS_KEY], cookie=s.cookie)
    with s.step('cut, crooked and oversized requests'):
        auth = 'POST /api/auth HTTP/1.1\r\nHost: x\r\n'
        cases = [
            ('nothing', b''), ('half a line', b'GET /'), ('half a head', b'GET / HTTP/1.1\r\nHost: x\r\n'),
            ('half a body', (auth + 'Content-Length: 10\r\n\r\nabc').encode()),
            ('one word', b'HELLO\r\n\r\n'), ('no version', b'GET /\r\n\r\n'), ('not http', b'GET / FTP/1\r\n\r\n'),
            ('two spaces', b'GET  / HTTP/1.1\r\n\r\n'), ('more words', b'GET / HTTP/1.1 and more\r\n\r\n'),
            ('empty head', b'\r\n\r\n'), ('no colon', b'GET / HTTP/1.1\r\nbroken\r\n\r\n'),
            ('not utf-8', b'GET / HTTP/1.1\r\nX: \xff\r\n\r\n'), ('bare newlines', b'GET / HTTP/1.1\n\n'),
            ('length not a number', (auth + 'Content-Length: ten\r\n\r\n').encode()),
            ('negative length', (auth + 'Content-Length: -1\r\n\r\n').encode()),
            ('length too large for a number', (auth + 'Content-Length: 99999999999999999999\r\n\r\n').encode()),
            ('largest length', (auth + 'Content-Length: 18446744073709551615\r\n\r\n').encode()),
            ('length with a plus', (auth + 'Content-Length: +1\r\n\r\nx').encode()),
            ('two lengths', (auth + 'Content-Length: 1\r\nContent-Length: 5\r\n\r\nx').encode()),
            ('head without an end, too long', b'GET / HTTP/1.1\r\nX: ' + b'a' * 16400),
            ('head too long', b'GET / HTTP/1.1\r\nX: ' + b'a' * 16400 + b'\r\n\r\n'),
            ('long head that fits', b'GET /nope HTTP/1.1\r\nX: ' + b'a' * 16000 + b'\r\n\r\n'),
            ('body too long', (auth + 'Content-Length: 40000\r\n\r\n').encode() + b'a' * 40000),
            ('long body that fits', (auth + 'Content-Length: 30000\r\n\r\n').encode() + b'a' * 30000),
            ('a thousand headers', b'GET /nope HTTP/1.1\r\n' + b'a: b\r\n' * 1000 + b'\r\n'),
        ]
        names = [' X', 'X ', '\tX', 'X\t', 'X\n', 'X y', '', '(X)', 'X"', 'X/y', 'X@', '[X]', 'X{}', 'X\x00', 'X\x7f',
                 '\x85X', '\xa0X', 'X\u2003', '\u3000X', '\ufeffX', '\xf6', "!#$%&'*+-.^_`|~09aZ"]
        cases += [('header name %r' % n, ('GET /nope HTTP/1.1\r\nA: b\r\n%s: c\r\n\r\n' % n).encode()) for n in names]
        for name, request in cases:
            s.raw_http(name, request, shut=True)
        request = ('GET /api/bootstrap HTTP/1.1\r\nHost: x\r\nCookie: %s\r\n\r\n' % s.cookie).encode()
        s.raw_http('in pieces', request, pieces=9)
    with s.step('clipboard images'):
        clipboard(s, sh, cl)
    with s.step('layout reads and writes', sync=False):
        layout_routes(s)
    with s.step('the bundle, as installed', sync=False):
        bundle(s)
    with s.step('usage', sync=False):
        until(lambda: (s.get('/api/usage') or {}).get('providers'), 8, 0.3)
        time.sleep(0.2)
        s.http('usage', 'GET', '/api/usage', cookie=s.cookie)
        s.http('refresh', 'POST', '/api/usage', cookie=s.cookie)
        s.http('usage with a query', 'GET', '/api/usage?x=1', cookie=s.cookie)
    with s.step('status with nobody connected'):
        s.http('status', 'GET', '/api/status', cookie=s.cookie)
        s.http('bootstrap', 'GET', '/api/bootstrap', cookie=s.cookie)
        s.http('sessions', 'GET', '/api/sessions', cookie=s.cookie)
    with s.step('status with browsers connected'):
        s.control('s1')
        s.viewer('s2', sh)
        ws = s.control('s3')
        ws.send({'t': 'piOpen', 'name': pi})
        until(lambda: any(c['pi'] for c in s.get('/api/status')['clients']))
        time.sleep(0.2)
        s.http('status', 'GET', '/api/status', cookie=s.cookie)
        for label in ['s1', 's2', 's3']:
            s.leave(label)
        until(lambda: not s.get('/api/status')['clients'])
        s.http('status afterwards', 'GET', '/api/status', cookie=s.cookie)
    router_routes(s)
    browser_routes(s)
    with s.step('wrong tokens until the door closes'):
        for i in range(10):
            s.http('wrong %d' % i, 'POST', '/api/auth', body=s.word().encode())
        s.http('the right one is refused too', 'POST', '/api/auth', body=s.token)
        s.http('cookies still work', 'GET', '/api/bootstrap', cookie=s.cookie)
        s.http('Serve still works', 'GET', '/api/bootstrap',
               ['Host: a.ts.net', 'Tailscale-User-Login: a@b', 'X-Forwarded-Proto: https',
                'X-Forwarded-Host: a.ts.net'], host=False)


PNG = b'\x89PNG\r\n\x1a\n'


def clipboard(s, shell, agent):
    base = '/api/clipboard-image'
    tmp = ROOT / 'tmp'
    old, young = tmp / 'amber-clip-oldoldoldoldold1.png', tmp / 'amber-clip-youngyoungyoun1.png'
    old.write_bytes(b'x')
    young.write_bytes(b'x')
    (tmp / 'unrelated-old').write_bytes(b'x')
    for path in [old, tmp / 'unrelated-old']:
        os.utime(path, (time.time() - 90000,) * 2)
    s.http('no login', 'POST', base + '?name=' + shell, ['Content-Length: 8'], length=False)
    s.http('forged', 'POST', base + '?name=' + shell, ['Content-Length: 8'], cookie='amber_web=no', length=False)
    s.http('other origin', 'POST', base + '?name=' + shell, ['Origin: http://evil', 'Content-Length: 8'],
           cookie=s.cookie, length=False)
    for title, query in [('no name', ''), ('empty name', '?name='), ('unknown', '?name=ghost'),
                         ('wrong key', '?nom=' + shell), ('name with more', '?name=%s%%20' % shell)]:
        s.http(title, 'POST', base + query, ['Content-Length: 8'], cookie=s.cookie, length=False)
    path = base + '?x=1&name=' + shell
    for title, length in [('no length', None), ('length zero', '0'), ('length a word', 'much'),
                          ('over 16 MiB', str(16 * 1024 * 1024 + 1)), ('huge', '18446744073709551615'),
                          ('too large for a number', '99999999999999999999')]:
        headers = ['Content-Length: ' + length] if length is not None else []
        s.http(title, 'POST', path, headers, cookie=s.cookie, length=False)
    s.http('closed early', 'POST', path, ['Content-Length: 100'], PNG, cookie=s.cookie, length=False, shut=True)
    images = {'png': PNG + b'abc', 'jpeg': b'\xff\xd8\xff\xe0rest', 'gif7': b'GIF87a...', 'gif9': b'GIF89a...',
              'webp': b'RIFF\x01\x02\x03\x04WEBPrest', 'bmp': b'BM123456789', 'short png': PNG[:7],
              'text': b'just text', 'riff only': b'RIFF1234WAVE', 'one byte': b'x',
              'larger': PNG + bytes(s.rng.randrange(256) for _ in range(s.rng.randint(40000, 90000)))}
    for title, image in images.items():
        status, _, body = s.http(title, 'POST', base + '?name=' + (agent if title == 'gif7' else shell),
                                 ['Content-Type: image/whatever'], image, cookie=s.cookie)
        if status == '200':
            file = Path(json.loads(body)['path'])
            s.file(title + ' file', file)
            s.record(title + ' same bytes', file.read_bytes() == image)
    s.record('old upload swept', [old.exists(), young.exists(), (tmp / 'unrelated-old').exists()])
    s.http('longer than its length', 'POST', path, ['Content-Length: 11'], PNG + b'abcdefgh', cookie=s.cookie,
           length=False)
    made = []
    have = len(list(tmp.glob('amber-clip-*')))
    for i in range(128 - have):
        made.append(tmp / ('amber-clip-filler%09d.png' % i))
        made[-1].write_bytes(b'x')
    s.http('too many pending', 'POST', path, body=PNG, cookie=s.cookie)
    made.pop().unlink()
    s.http('one place free', 'POST', path, body=PNG, cookie=s.cookie)
    for file in tmp.glob('amber-clip-*'):
        file.unlink()


def layout_routes(s):
    path = STATE / 'ui-layout.json'

    def save(label, body, **how):
        status, _, reply = s.http(label, 'POST', '/api/layout',
                                  body=body if isinstance(body, (str, bytes)) else json.dumps(body),
                                  cookie=s.cookie, **how)
        return status, reply

    def load(label):
        s.http(label, 'GET', '/api/layout', cookie=s.cookie)
        s.file(label + ' file', path)

    load('absent')
    save('stale on an absent file', {'text': 'a', 'version': 'b'})
    text = json.dumps({'version': 1, 'note': s.word()}, ensure_ascii=s.rng.random() < 0.5)
    save('first write', {'text': text, 'version': None})
    load('after the first write')
    save('version missing', {'text': 'again'})
    save('stale', {'text': 'second', 'version': 'wrong'})
    save('right version', {'text': 'second\n\t"x" \u2028 é', 'version': text})
    load('after the second write')
    save('no text', {'version': 'x'})
    save('text not a string', {'text': 5})
    save('version not a string', {'text': 'third', 'version': 7})
    save('not json', 'nope')
    save('json but a list', '[1]')
    save('empty body', '')
    save('extra fields', {'text': 'fourth', 'version': 'second\n\t"x" \u2028 é', 'more': [1, 2]})
    save('empty text', {'text': '', 'version': 'fourth'})
    load('empty')
    stray = sorted(p.name for p in STATE.glob('ui-layout.json*'))
    s.record('files after the writes', stray)
    lock = STATE / 'ui-layout.json.lock'
    start = Path('/proc/self/stat').read_text().rsplit(') ', 1)[1].split()[19]
    lock.write_text('amber-layout-lock-v1\npid=%d\nstart=linux:%s\ntoken=mine\n' % (os.getpid(), start))
    lock.chmod(0o600)
    save('lock held by a live process', {'text': 'locked', 'version': ''})
    s.record('lock kept', lock.exists())
    lock.write_text('amber-layout-lock-v1\npid=999999999\nstart=linux:1\ntoken=gone\n')
    save('lock of a dead process', {'text': 'after', 'version': ''})
    s.record('lock left', lock.exists())
    lock.write_text('amber-layout-lock-v1\npid=999999999\nstart=linux:1\n')
    lock.chmod(0o600)
    save('old style lock of a dead process', {'text': 'after2', 'version': 'after'})
    s.record('old lock left', lock.exists())
    lock.unlink(missing_ok=True)
    path.unlink()
    path.symlink_to(ROOT / 'stub/elsewhere')
    (ROOT / 'stub/elsewhere').write_text('through the link')
    load('a link')
    save('write to a link', {'text': 'x', 'version': None})
    save('write to a link, with its content', {'text': 'x', 'version': 'through the link'})
    s.record('link target kept', (ROOT / 'stub/elsewhere').read_text())
    path.unlink()
    path.mkdir()
    load('a directory')
    save('write to a directory', {'text': 'x', 'version': None})
    path.rmdir()
    path.write_bytes(b'\xff\xfe not text')
    load('not utf-8')
    save('write over not utf-8', {'text': 'x', 'version': None})
    path.write_bytes(b'x' * (2 * 1024 * 1024 + 1))
    s.http('too large to read', 'GET', '/api/layout', cookie=s.cookie)
    save('write over a too large file', {'text': 'x', 'version': None})
    path.unlink()


def bundle(s):
    web = STATE / 'web'
    assets = web / 'assets'
    (assets / 'deep').mkdir(parents=True)
    (web / 'index.html').write_bytes(b'<!doctype html><title>fixture</title>\n')
    (web / 'manifest.webmanifest').write_bytes(b'{"name":"fixture"}\n')
    (web / 'icon.png').write_bytes(PNG)
    (web / 'other.txt').write_bytes(b'not served')
    files = {'index-387GNbBU.js': ('.gz', '.br'), 'index-Bl9UDbUr.css': ('.gz', '.br'), 'onlygz-AbCd1234.js': ('.gz',),
             'onlybr-Ab_d-234.js': ('.br',), 'plain.js': ('.gz', '.br'), 'short-Ab12.js': ('.gz',),
             'code-AbCd1234.wasm': ('.gz',), 'pic-AbCd1234.png': (), '-AbCd1234.js': (), 'x-AbCd12345.js': (),
             'deep/chunk-AbCd1234.js': ('.gz',), 'noext-AbCd1234': (), 'uni-é234567.js': ()}
    for name, variants in files.items():
        (assets / name).write_bytes(('plain of %s\n' % name).encode())
        for v in variants:
            (assets / (name + v)).write_bytes(('%s of %s\n' % (v, name)).encode())
    (assets / 'big-AbCd1234.js').write_bytes(bytes(s.rng.randrange(256) for _ in range(300000)))
    dev = ROOT / 'app/out/web/assets'
    dev.mkdir(parents=True)
    (dev / 'dev-AbCd1234.js').write_bytes(b'from the dev build\n')
    (dev / 'index-387GNbBU.js').write_bytes(b'not this one\n')
    for path in ['/app', '/app/', '/app?x', '/manifest.webmanifest', '/icon.png', '/other.txt', '/web/index.html']:
        s.http('GET ' + path, 'GET', path)
        s.http('HEAD ' + path, 'HEAD', path)
    for name in list(files) + ['big-AbCd1234.js', 'dev-AbCd1234.js', 'missing-AbCd1234.js', 'deep', '']:
        target = '/assets/' + name.encode().decode('latin-1')
        s.http('GET ' + target, 'GET', target, ['Accept-Encoding: gzip, br'])
    for method in ['GET', 'HEAD']:
        for name in ['index-387GNbBU.js', 'onlygz-AbCd1234.js', 'plain.js', 'code-AbCd1234.wasm', 'nothing.js']:
            s.http('%s %s' % (method, name), method, '/assets/' + name)
            s.http('%s %s br' % (method, name), method, '/assets/' + name, ['Accept-Encoding: br'])
    for path in ['/assets/index-387GNbBU.js.gz', '/assets/index-387GNbBU.js.br', '/assets/x.gz', '/assets/x.br',
                 '/assets/index-387GNbBU.js?v=1', '/assets/../index.html', '/assets/..%2findex.html',
                 '/assets/%2e%2e/%2e%2e/web-token', '/assets/../../web-token', '/assets//etc/passwd', '/assets///',
                 '/assets/./index-387GNbBU.js', '/assets/index%2d387GNbBU.js', '/assets/%00', '/Assets/plain.js',
                 '/assets/plain.js/', '/assets/deep/', '/assets/deep/chunk-AbCd1234.js', '/assets/a..b',
                 '/assets/\x7f', '/assets/' + 'a' * 300 + '.js']:
        s.http('path ' + path[:60], 'GET', path)
        s.http('path HEAD ' + path[:60], 'HEAD', path)
    weights = ['', ';q=0', ';q=1', ';q=0.5', ';q=0.500', ';q=0.0001', ';q=2', ';q=-1', ';q=x', ';Q=0.3', '; q = 0.7',
               ';q=.5', ';q=1.', ';q=0.', ';level=1;q=0.2', ';q=0.2;q=0.9']
    tokens = ['br', 'gzip', 'identity', '*', 'deflate', 'BR', 'Gzip', '']
    for i in range(45):
        lines = []
        for _ in range(s.rng.choice([1, 1, 1, 2])):
            parts = [s.rng.choice(tokens) + s.rng.choice(weights) for _ in range(s.rng.randint(1, 4))]
            lines.append('Accept-Encoding: ' + ', '.join(parts))
        name = s.rng.choice(['index-387GNbBU.js', 'index-Bl9UDbUr.css', 'onlygz-AbCd1234.js', 'onlybr-Ab_d-234.js',
                             'code-AbCd1234.wasm', 'plain.js'])
        s.http('negotiation %02d %s %s' % (i, name, lines), 'GET', '/assets/' + name, lines)
    for value in ['identity;q=0', '*;q=0', 'identity;q=0, gzip', '*;q=0, identity', 'br;q=0, gzip;q=0', '']:
        for name in ['index-387GNbBU.js', 'plain.js', 'code-AbCd1234.wasm']:
            s.http('%s for %s' % (value, name), 'GET', '/assets/' + name, ['Accept-Encoding: ' + value])
            s.http('HEAD %s for %s' % (value, name), 'HEAD', '/assets/' + name, ['Accept-Encoding: ' + value])
    os.chmod(assets / 'onlygz-AbCd1234.js.gz', 0)
    s.http('a variant that cannot be read', 'GET', '/assets/onlygz-AbCd1234.js', ['Accept-Encoding: gzip'])
    os.chmod(assets / 'plain.js', 0)
    s.http('a file that cannot be read', 'GET', '/assets/plain.js')
    os.chmod(web / 'index.html', 0)
    s.http('an unreadable index', 'GET', '/app')
    os.chmod(web / 'index.html', 0o644)


def router_routes(s):
    def api(label, method, path, body=b''):
        s.http(label, method, path, cookie=s.cookie, body=body)

    unit = ROOT / 'home/.config/systemd/user/amber-router.service'
    pi = ROOT / 'home/.pi/agent/models.json'
    with s.step('router, not running and without a token', sync=False):
        s.stub('systemctl', code=3)
        api('status', 'GET', '/api/router/status')
        api('slots', 'GET', '/api/router/slots')
        api('key', 'GET', '/api/router/key?name=alpha')
        api('set', 'PUT', '/api/router/slots', '{"slots":[]}')
        api('set, not json', 'PUT', '/api/router/slots', '{')
        for i, name in enumerate(['', '../router-token', 'a/b', 'a.b', 'a' * 65, 'é']):
            api('bad name %d' % i, 'GET', '/api/router/key?name=' + name.encode().decode('latin-1'))
        api('no name', 'GET', '/api/router/key')
    (STATE / 'router-token').write_text(ROUTER_TOKEN + '\n')
    (STATE / 'router-token').chmod(0o600)
    with s.step('router with a token but nothing listening', sync=False):
        s.stub('systemctl', code=0)
        api('status', 'GET', '/api/router/status')
        api('slots', 'GET', '/api/router/slots')
        api('set', 'PUT', '/api/router/slots', '{"slots":[]}')
        api('key', 'GET', '/api/router/key?name=alpha')
        s.stub('journalctl', out='one line\ntwo lines é\n')
        api('log', 'GET', '/api/router/log')
        s.stub('journalctl', out='  \n', err='no journal here\n', code=1)
        api('log on stderr', 'GET', '/api/router/log')
    s.router.start()
    with s.step('router that answers', sync=False):
        s.router.reply(200, {'uptime_secs': 5, 'slots': [{'name': 'a'}], 'keys': {'a': 'ok'}, 'alias': 'auto',
                             'queue_available': 3, 'extra': 'dropped'})
        api('status', 'GET', '/api/router/status')
        s.router.reply(200, '{"slots": [ {"name":"alpha","model":"m1","has_key":true} ]}')
        api('slots', 'GET', '/api/router/slots')
        api('set', 'PUT', '/api/router/slots', '{"slots":[{"name":"alpha"}]}  ')
        s.router.reply(200, {'api_key': 'made-up-provider-key', 'other': 1})
        api('key', 'GET', '/api/router/key?x=1&name=alpha')
        s.router.reply(200, 'no json')
        api('key, crooked answer', 'GET', '/api/router/key?name=alpha')
        api('status, crooked answer', 'GET', '/api/router/status')
        api('slots, crooked answer', 'GET', '/api/router/slots')
    with s.step('router that refuses', sync=False):
        for code in [400, 401, 404, 409, 422, 500, 501, 502, 503, 599, 302]:
            s.router.reply(code, {'error': {'message': 'refused with %d' % code}})
            api('slots %d' % code, 'GET', '/api/router/slots')
        s.router.reply(404, 'plain words')
        api('key, plain error', 'GET', '/api/router/key?name=alpha')
        api('set, plain error', 'PUT', '/api/router/slots', '{}')
        s.router.answer = b'garbage'
        api('garbage', 'GET', '/api/router/slots')
        s.router.answer = b''
        api('silence', 'GET', '/api/router/slots')
    with s.step('router actions', sync=False):
        for body in ['', '{', '{}', '{"action":5}', '{"action":"snapshot"}', '{"action":""}', '[]']:
            api('action ' + body, 'POST', '/api/router/action', body)
        s.stub('systemctl', code=0)
        for action in ['start', 'stop', 'restart', 'disable']:
            api(action, 'POST', '/api/router/action', json.dumps({'action': action}))
        s.stub('systemctl', err='  the unit said no  \n', code=1)
        for action in ['start', 'stop', 'restart', 'disable']:
            api(action + ' refused', 'POST', '/api/router/action', json.dumps({'action': action}))
        s.stub('systemctl', code=1)
        api('start refused silently', 'POST', '/api/router/action', '{"action":"start"}')
        s.stub('systemctl', code=0)
        api('enable without the binary', 'POST', '/api/router/action', '{"action":"enable"}')
        (ROOT / 'bin/amber-router').write_text('#!/bin/sh\n')
        (ROOT / 'bin/amber-router').chmod(0o755)
        api('enable', 'POST', '/api/router/action', '{"action":"enable"}')
        s.file('unit', unit)
        s.stub('systemctl', err='enable failed', code=1)
        api('enable refused', 'POST', '/api/router/action', '{"action":"enable"}')
        unit.unlink(missing_ok=True)
        (ROOT / 'bin/amber-router').unlink()
    with s.step('rotating the router token and registering with Pi', sync=False):
        s.router.reply(200, {'slots': [{'name': 'alpha'}, {'name': 'beta'}]})
        api('status, no Pi file', 'GET', '/api/router/status')
        pi.parent.mkdir(parents=True, exist_ok=True)
        pi.write_text('{"providers":{"mine":{"baseUrl":"x"}},"z":1}')
        api('status, not registered', 'GET', '/api/router/status')
        api('register', 'POST', '/api/router/action', '{"action":"install-pi-provider"}')
        s.file('models.json', pi)
        api('status, registered', 'GET', '/api/router/status')
        api('set refreshes it', 'PUT', '/api/router/slots', '{"slots":[]}')
        s.file('models.json afterwards', pi)
        pi.write_text('not json')
        api('register into a broken file', 'POST', '/api/router/action', '{"action":"install-pi-provider"}')
        s.file('broken models.json', pi)
        pi.unlink()
        s.stub('systemctl', code=0)
        api('rotate', 'POST', '/api/router/action', '{"action":"rotate-token"}')
        token = (STATE / 'router-token').read_text().strip()
        s.rules.secret(token, 'router-token')
        s.record('router token changed', token != ROUTER_TOKEN and len(token) == 43)
        s.file('router-token', STATE / 'router-token')
        api('status with the new token', 'GET', '/api/router/status')
        s.stub('systemctl', code=1)
        api('rotate, restart fails', 'POST', '/api/router/action', '{"action":"rotate-token"}')
        s.rules.secret((STATE / 'router-token').read_text().strip(), 'router-token')
        s.stub('systemctl', code=0)
        (STATE / 'router-token').unlink()


def browser_routes(s):
    def api(label, method, path, body=b''):
        s.http(label, method, path, cookie=s.cookie, body=body)

    every = [('POST', '/api/browser/command', {'type': 'open', 'url': 'http://x/é'}),
             ('POST', '/api/browser/command', {'command': {'type': 'open'}, 'context': {'workspace': 1, 'tab': 2}}),
             ('POST', '/api/browser/command', {'command': {'type': 'open'}, 'context': None}),
             ('POST', '/api/browser/context', {'workspace': 3, 'tab': 1, 'collapsed': True}),
             ('POST', '/api/browser/recovery', {'action': 'list'}),
             ('GET', '/api/browser/snapshot', ''),
             ('POST', '/api/browser/import', {'mode': 'new', 'text': '{}'}),
             ('GET', '/api/browser/frame?id=browser-' + 'a' * 32, '')]

    def run(suffix):
        for i, (method, path, body) in enumerate(every):
            api('%d %s' % (i, suffix), method, path, json.dumps(body) if body != '' else b'')

    token = STATE / 'browser-host-token'
    with s.step('browser host absent', sync=False):
        run('no token')
        token.write_text(BROWSER_TOKEN + '\n')
        token.chmod(0o600)
        run('no host')
        (STATE / 'browser-host-inhibit').write_text('')
        api('stopped by the user', 'GET', '/api/browser/snapshot')
        (STATE / 'browser-host-inhibit').unlink()
    ok = {'version': 1, 'requestId': '?', 'ok': True}
    assoc = {'requestId': 'other', 'kind': 'association', 'n': 1}
    event = {'requestId': 'other', 'kind': 'event', 'n': 2, 'text': 'é"'}
    with s.step('browser host answering', sync=False):
        s.host.start()
        s.host.script = {'replies': [[dict(ok, result={'z': 1, 'a': [1.5, None, 'é\u2028']})]] * 2}
        run('plain')
        s.host.script = {'replies': [[assoc, event, dict(assoc, n=3), {'kind': 'other'}, dict(ok)],
                                     [event, dict(ok, result=7)]]}
        run('with events')
        for body in ['', '{', '[]', '"text"', 'null']:
            api('command ' + body, 'POST', '/api/browser/command', body)
            api('import ' + body, 'POST', '/api/browser/import', body)
    frame_path = '/api/browser/frame?x=1&id=browser-bb'
    picture = bytes(s.rng.randrange(256) for _ in range(s.rng.randint(100, 3000)))
    result = {'mediaType': 'image/jpeg', 'generation': 12, 'pageIncarnation': 'inc-1',
              'observation': {'screenshotId': 'shot-7'},
              'attachment': {'encoding': 'binary-frame', 'byteLength': len(picture)}}
    with s.step('browser frames', sync=False):
        s.host.script = {'replies': [[dict(ok, result=result), picture]]}
        api('a picture', 'GET', frame_path)
        s.host.script = {'replies': [[dict(ok, result={'attachment': result['attachment']}), picture]]}
        api('a picture without details', 'GET', frame_path)
        s.host.script = {'replies': [[dict(ok, result=result), picture[:-1]]]}
        api('a picture of the wrong size', 'GET', frame_path)
        s.host.script = {'replies': [[dict(ok, result=result), (11 * 1024 * 1024, b'')]]}
        api('a picture too large', 'GET', frame_path)
        s.host.script = {'replies': [[dict(ok, result=result)]], 'close': True}
        api('no picture follows', 'GET', frame_path)
        s.host.script = {'replies': [[dict(ok, result={'attachment': {'encoding': 'other'}})]]}
        api('another encoding', 'GET', frame_path)
    with s.step('browser host refusing', sync=False):
        for error in ['UNAUTHORIZED', 'NO_ACTIVE_TAB', 'BROWSER_HOST_UNAVAILABLE', 'é "x"']:
            s.host.script = {'replies': [[{'requestId': '?', 'ok': False, 'error': error}]]}
            api('error ' + error.encode().decode('latin-1'), 'GET', '/api/browser/snapshot')
        s.host.script = {'replies': [[{'requestId': '?', 'ok': False}]]}
        api('no error text', 'GET', '/api/browser/snapshot')
        for title, script in [('old host', {'role': {'ok': False, 'error': 'INVALID_REQUEST'}}),
                              ('role refused', {'role': {'ok': False, 'error': 'NOPE'}}),
                              ('role refused silently', {'role': {}}), ('hello refused', {'hello': {'ok': False}}),
                              ('closes after the role', {'replies': []}),
                              ('empty frame', {'replies': [[(0, b'')]]}),
                              ('huge frame', {'replies': [[(2 * 1024 * 1024, b'')]]}),
                              ('not json', {'replies': [[b'nope']]})]:
            s.host.script = script
            api(title, 'GET', '/api/browser/snapshot')
        s.host.script = {}
        big = json.dumps({'type': 'x', 'pad': 'p' * 20000})
        api('a large command', 'POST', '/api/browser/command', big)
        token.chmod(0o640)
        api('a token others can read', 'GET', '/api/browser/snapshot')
        token.chmod(0o600)
        token.write_text('short')
        api('a short token', 'GET', '/api/browser/snapshot')
        token.write_text(BROWSER_TOKEN)
    with s.step('browser host started on demand', sync=False):
        s.host.stop()
        mark = ROOT / 'launch/started'
        app = ROOT / 'launch/app'
        app.write_text('#!/bin/sh\necho "$@" > %s\n' % mark)
        app.chmod(0o700)
        record = {'version': 1, 'executable': str(app), 'args': ['--browser-host'], 'installGeneration': 'g1',
                  'platform': 'linux', 'ownerUid': os.geteuid()}
        launcher = STATE / 'browser-host-launcher.json'
        launcher.write_text(json.dumps(record))
        launcher.chmod(0o600)
        os.chmod(STATE, 0o700)
        s.host.script = {'replies': [[dict(ok, result={'ready': True})]]}

        def bring_up():
            if until(mark.exists, 8):
                s.host.start()

        helper = threading.Thread(target=bring_up)
        helper.start()
        api('started for the request', 'GET', '/api/browser/snapshot')
        helper.join()
        s.file('launcher arguments', mark)
        s.host.stop()
        launcher.unlink()
        token.unlink()


def sockets(s):
    sh, sh2, cl, pi = 'amber-1-1-0-aa', 'amber-1-1-1-bb', 'amber-1-2-0-cl', 'amber-1-2-1-pi'
    with s.step('restart the server for the sockets', sync=False):
        s.stop_web()
        shutil.rmtree(STATE / 'web')
        s.start_web()
        s.cookie = s.login()
        until(lambda: (s.get('/api/sessions') or {}).get('upstreamFresh'))
    with s.step('handshakes'):
        for label, how in [('h1', {}), ('h2', {'key': ''}), ('h3', {'key': 'x y'}), ('h4', {'path': '/ws?x=1'}),
                           ('h5', {'extra': 'Origin: http://%s\r\n' % HOSTPORT}),
                           ('h6', {'extra': 'Origin: http://evil\r\n'}), ('h7', {'key': None}),
                           ('h8', {'path': '/ws/'}), ('h9', {'extra': 'Sec-WebSocket-Protocol: chat\r\n'
                                                             'Sec-WebSocket-Extensions: permessage-deflate\r\n'})]:
            ws = WS(s, label, s.cookie, **how)
            s.record(label + ' handshake', ws.handshake)
            if ws.open:
                ws.message('sessions')
        for label in list(s.sockets):
            s.leave(label)
    with s.step('open, type, output'):
        a = s.viewer('a', sh)
        word = s.word()
        a.type(b'E ' + word.encode() + b'\n')
        a.bytes_until(('echo:' + word + '\r\n').encode())
        a.bytes_until(b'<fakesh')
    with s.step('every byte, in pieces'):
        data = bytearray(range(256)) + bytes(s.rng.randrange(256) for _ in range(s.rng.randint(1, 3000)))
        s.rng.shuffle(data)
        a.type(b'H %d\n' % len(data))
        at = 0
        while at < len(data):
            n = s.rng.randint(1, 700)
            a.type(bytes(data[at:at + n]))
            at += n
        a.bytes_until(b'<fakesh', 8)
        a.type(b'A\n')
        a.bytes_until(b'<fakesh')
    with s.step('two viewers of one pane'):
        b = s.viewer('b', sh)
        b.type(b'E from b\n')
        b.bytes_until(b'from b\r\n<fakesh')
        a.bytes_until(b'from b\r\n<fakesh')
        a.type(b'E from a\n')
        a.bytes_until(b'from a\r\n<fakesh')
        b.bytes_until(b'from a\r\n<fakesh')
    with s.step('one viewer closes'):
        b.send({'t': 'close', 'name': sh})
        time.sleep(0.2)
        b.type(b'E not delivered\n')
        a.type(b'E only a\n')
        a.bytes_until(b'only a\r\n<fakesh')
        time.sleep(0.2)
        s.leave('b')
    with s.step('switching panes'):
        a.ask({'t': 'open', 'name': sh2}, 'backlog')
        a.type(b'E second pane\n')
        a.bytes_until(b'second pane\r\n<fakesh')
        a.ask({'t': 'open', 'name': sh2}, 'backlog')
        a.expect(lambda f: binary(f).count(b'second pane\r\n<fakesh') >= 2, 'the history again')
    with s.step('what is not a message'):
        b = s.control('b')
        b.type(b'input without an open pane\n')
        for text in ['', '{', 'nope', '[]', '5', '{"t":5}', '{"t":"nope"}', '{"name":"x"}', '{"t":"open"}',
                     '{"t":"open","name":5}', '{"t":"snapshot"}', '{"t":"reportrunstate","name":"x","state":"y"}',
                     '{"t":"Open","name":"x"}', '{"t":"create","name":"amber-1-1-9-z"}',
                     '{"t":"move","from":"x"}', '{"t":"set-protected","name":"%s","protected":"yes"}' % sh,
                     '{"t":"resolve-pause","name":"%s","action":"explode","since":1}' % sh,
                     '{"t":"resolve-pause","name":"%s","action":"freeze","since":-1}' % sh,
                     '{"t":"set-memory-limit","name":"%s"}' % sh,
                     '{"t":"set-memory-limit","name":"%s","mb":"big"}' % sh,
                     '{"t":"tasks","id":1,"open":[5],"history":false}', '{"t":"tasks","id":1,"open":[]}',
                     '{"t":"task-action","id":1,"name":"%s","pid":4294967296,"startTime":1,"wholeTree":false,'
                     '"action":"end"}' % sh,
                     '{"t":"piPrompt","name":"%s","message":"m","delivery":"later"}' % pi,
                     '{"t":"piUploadBegin","name":"%s","requestId":"r","filename":"f","mimeType":"t","size":-1}' % pi,
                     '{"t":"reopenClosed","id":"x"}', '{"t":"set-title","name":"%s","title":5}' % sh]:
            b.send(text)
        b.send({'t': 'kill', 'name': 'nobody'})
        b.message('error')
    with s.step('names that are not there'):
        for msg in [{'t': 'open', 'name': 'nobody'}, {'t': 'close', 'name': 'nobody'}, {'t': 'focus', 'name': 'nobody'},
                    {'t': 'kill', 'name': ''}, {'t': 'suspend', 'name': sh}, {'t': 'resume', 'name': 'nobody'},
                    {'t': 'set-protected', 'name': 'nobody', 'protected': True},
                    {'t': 'dumpBacklog', 'name': 'nobody'}, {'t': 'set-title', 'name': 'nobody', 'title': 'x'},
                    {'t': 'resolve-pause', 'name': 'nobody', 'action': 'continue', 'since': 1},
                    {'t': 'set-memory-limit', 'name': 'nobody', 'mb': 1},
                    {'t': 'move', 'from': 'nobody', 'to': 'amber-1-1-9-n'},
                    {'t': 'piOpen', 'name': sh}, {'t': 'piOpen', 'name': 'nobody'}, {'t': 'piClose', 'name': 'nobody'},
                    {'t': 'reopenClosed', 'id': 'x', 'name': 'amber-1-1-9-n'},
                    {'t': 'forgetClosed', 'id': 'A' * 32}, {'t': 'forgetClosed', 'id': '../x'},
                    {'t': 'task-action', 'id': 3, 'name': 'nobody', 'pid': 1, 'startTime': 1, 'wholeTree': False,
                     'action': 'end'}, {'t': 'release'}]:
            b.send(msg)
        time.sleep(0.3)
    with s.step('create through the browser'):
        cwd = str(ROOT / 'cwd/plain')
        good = 'amber-2-1-0-web'
        for name, where, kind in [('s7', cwd, 'shell'), ('amber-+1-1-0-x', cwd, 'shell'),
                                  ('amber-1-1-0-a-b', cwd, 'shell'), ('browser-1-1-0-x', cwd, 'shell'),
                                  ('amber-2-1-1-x', cwd, 'bash'), ('amber-2-1-1-x', str(ROOT / 'nowhere'), 'shell'),
                                  ('amber-2-1-1-x', str(ROOT / 'meminfo'), 'shell'), (sh, cwd, 'shell')]:
            b.send({'t': 'create', 'name': name, 'cwd': where, 'kind': kind})
        b.send({'t': 'create', 'name': good, 'cwd': cwd, 'kind': 'shell'})
        until(lambda: s.row(good))
        s.greeted(good)
    with s.step('create with a title'):
        b.send({'t': 'create', 'name': 'amber-2-1-1-t', 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'shell',
                'title': '  from the web é\u3000'})
        b.message('titleSet')
        s.greeted('amber-2-1-1-t')
    with s.step('titles'):
        for title in ['  new name ', 'x' * 120, None, '   ', 'x' * 121, 'bad\nline']:
            b.ask({'t': 'set-title', 'name': good, 'title': title}, 'titleSet', 'error')
        b.ask({'t': 'set-title', 'name': good}, 'titleSet', 'error')
    with s.step('protect, limits and pause answers'):
        b.send({'t': 'set-protected', 'name': good, 'protected': True})
        until(lambda: s.row(good).get('protected'))
        for mb in [511, 1048577, 2000 + s.rng.randrange(99)]:
            b.send({'t': 'set-memory-limit', 'name': good, 'mb': mb})
        time.sleep(0.4)
        b.send({'t': 'set-memory-limit', 'name': good, 'mb': None})
        b.send({'t': 'set-memory-limit', 'name': good, 'mb': 512})
        b.send({'t': 'set-memory-limit', 'name': good, 'mb': 1048576})
        time.sleep(0.4)
        for action in ['continue', 'stop-biggest-job', 'freeze']:
            b.send({'t': 'resolve-pause', 'name': good, 'action': action, 'since': 1})
            time.sleep(0.15)
        b.send({'t': 'set-protected', 'name': good, 'protected': False})
        b.send({'t': 'focus', 'name': good})
        until(lambda: not s.row(good).get('protected'))
    with s.step('freeze and unfreeze an agent', quiet=0.4):
        b.send({'t': 'suspend', 'name': cl})
        until(lambda: s.row(cl).get('run_state') == 'suspended', 8)
    with s.step('and back', quiet=0.4):
        b.send({'t': 'resume', 'name': cl})
        until(lambda: s.row(cl).get('run_state') == 'claude', 8)
        s.greeted(cl)
    with s.step('move'):
        moved = 'amber-3-1-0-web'
        b.send({'t': 'move', 'from': good, 'to': sh})
        b.send({'t': 'move', 'from': good, 'to': 's1'})
        b.send({'t': 'move', 'from': good, 'to': good})
        b.send({'t': 'move', 'from': good, 'to': moved})
        until(lambda: s.row(moved))
    with s.step('dump the scrollback'):
        b.send({'t': 'dumpBacklog', 'name': sh})
        b.expect(lambda f: any(x[0] == 'binary' for x in f), 'the dump')
        a.send({'t': 'dumpBacklog', 'name': moved})
        a.message('backlogReply')
    with s.step('kill, closed list, reopen', quiet=0.3):
        b.send({'t': 'kill', 'name': moved})
        until(lambda: not s.row(moved))
        b.send({'t': 'listClosed'})
        b.message('closedSessions')
        got = [x[2] for x in b.items[b.taken:] if x[0] == 'text' and x[2].get('t') == 'closedSessions']
        ident = next((r['id'] for g in got for r in g['sessions'] if r['name'] == moved), None)
        if ident:
            b.send({'t': 'reopenClosed', 'id': ident, 'name': sh})
            b.send({'t': 'reopenClosed', 'id': ident, 'name': 'x9'})
            b.send({'t': 'reopenClosed', 'id': ident, 'name': 'amber-3-1-1-back'})
            until(lambda: s.row('amber-3-1-1-back'))
            s.greeted('amber-3-1-1-back')
            b.send({'t': 'forgetClosed', 'id': ident})
            b.send({'t': 'listClosed'})
        else:
            s.current['notes'].append('no closed pane in the list')
    with s.step('tasks and task actions', quiet=0.4):
        tasks(s, b, a, sh)
    with s.step('a pane ends while two watch', quiet=0.4):
        s.make('amber-4-1-0-end')
        until(lambda: 'amber-4-1-0-end' in json.dumps(s.get('/api/sessions')))
        x = s.viewer('x', 'amber-4-1-0-end')
        y = s.viewer('y', 'amber-4-1-0-end')
        x.type(b'X 3\n')
        x.message('exit')
        y.message('exit')
        until(lambda: 'amber-4-1-0-end' not in json.dumps(s.get('/api/sessions')), 8)
        x.send({'t': 'open', 'name': 'amber-4-1-0-end'})
        x.message('error')
        s.leave('x')
        s.leave('y')
    with s.step('cursors and delta replay'):
        cursors(s, sh)
    with s.step('Pi events and commands', quiet=0.4):
        pi_side(s, pi, sh)
    for label in list(s.sockets):
        with s.step('leave ' + label):
            s.leave(label)
    with s.step('telemetry goes to the control socket only', quiet=0.3):
        c = s.control('c1')
        p = s.viewer('p1', sh)
        time.sleep(0.6)
        p.type(b'E poke\n')
        p.bytes_until(b'poke\r\n<fakesh')
        for kind in ['activity', 'memory']:
            c.message(kind, 9)
        s.record('telemetry kinds', sorted(s.telemetry.get('p1', set()) - {'activity', 'memory', 'memoryPressure'}))
        s.leave('c1')
        s.leave('p1')


def shape(v, key=''):
    """The keys of a task report and what it names."""
    if isinstance(v, dict):
        return {k: shape(v[k], k) for k in sorted(v) if k != 'history'} | \
            ({'history': type(v['history']).__name__} if 'history' in v else {})
    if isinstance(v, list):
        return [shape(x, key) for x in v]
    if isinstance(v, str) or v is None or isinstance(v, bool) or key in ('slot', 'id'):
        return v
    return 'a number'


def tasks(s, b, a, sh):
    a.send({'t': 'open', 'name': sh})
    a.message('backlog', name=sh)
    a.type(b'S\n')
    a.bytes_until(b'spawned\r\n<fakesh')
    sleeper = None
    probe = s.control('t')
    for attempt in range(20):
        probe.send({'t': 'tasks', 'id': attempt, 'open': [sh, 'nobody'], 'history': attempt == 1})
        probe.message('tasks', 6, id=attempt)
        report = [x[2] for x in probe.take() if x[0] == 'text' and x[2].get('t') == 'tasks'][-1]
        panes = {p['name']: p for p in report['report']['panes']}
        procs = panes.get(sh, {}).get('processes') or []
        sleeper = next((p for p in procs if p['name'] == 'sleep'), None)
        if sleeper and attempt:
            break
        time.sleep(0.15)
    s.leave('t')
    if not sleeper:
        s.current['notes'].append('no sleep in the task list')
        return
    keys = shape(report)
    keys['id'] = 'n'
    keys['report']['panes'] = [p for p in keys['report']['panes'] if p['name'] == sh]
    keys['report'].pop('machine', None)
    for p in keys['report']['panes']:
        p['processes'] = sorted((q['name'], sorted(q)) for q in p['processes'])
        p.pop('history', None)
        p.pop('main', None)
    s.record('task report', keys)
    base = {'t': 'task-action', 'name': sh, 'pid': sleeper['pid'], 'startTime': sleeper['start_time'],
            'wholeTree': False, 'action': 'end'}
    for i, change in enumerate([{'startTime': 1}, {'pid': 1}, {'name': 'amber-1-1-1-bb'}, {}]):
        b.send(dict(base, id=100 + i, **change))
        b.message('task-action-done', 8, id=100 + i)
    for i in range(6):
        b.send({'t': 'tasks', 'id': 200 + i, 'open': [], 'history': False})
    time.sleep(1.5)
    answered = sum(1 for x in b.items[b.taken:] if x[0] == 'text' and x[2].get('t') == 'tasks')
    s.record('six lists asked at once, four or more answered', 4 <= answered <= 6)
    # How many of them came back depends on how fast the daemon is.
    with b.cond:
        b.items[b.taken:] = [x for x in b.items[b.taken:] if not (x[0] == 'text' and x[2].get('t') == 'tasks')]


def cursors(s, sh):
    def open_(label, cursor, typed=None):
        ws = s.viewer(label, sh, cursor=cursor)
        marker = next((x[2] for x in ws.items if x[0] == 'text' and x[2].get('t') == 'backlog'), {})
        if typed:
            ws.type(typed)
            ws.bytes_until(b'<fakesh')
        return ws, marker

    ws, marker = open_('k', {'epoch': '0', 'offset': 0})
    s.leave('k')
    epoch, end = marker.get('epoch', '0'), marker.get('endOffset', 0)
    cases = [{'epoch': epoch, 'offset': end}, {'epoch': epoch, 'offset': max(0, end - s.rng.randint(1, 30))},
             {'epoch': int(epoch), 'offset': end}, {'epoch': epoch, 'offset': 10 ** 15},
             {'epoch': '12345', 'offset': end}, {'epoch': epoch, 'offset': -1}, {'epoch': 'x', 'offset': 1},
             {'epoch': epoch}, {'offset': 3}, {'epoch': epoch, 'offset': '3'}, {'epoch': -1, 'offset': 0},
             {'epoch': '18446744073709551616', 'offset': 0}, None, 'text', {'epoch': epoch, 'offset': end, 'x': 1}]
    for i, cursor in enumerate(cases):
        label = 'k%02d' % i
        open_(label, cursor)
        s.leave(label)
    open_('k', {'epoch': epoch, 'offset': end}, b'E after the watermark\n')
    s.sockets['a'].bytes_until(b'after the watermark\r\n<fakesh')
    s.leave('k')
    open_('k', {'epoch': epoch, 'offset': end})
    s.leave('k')


def pi_side(s, pi, sh):
    bridge = s.conn('p')
    bridge.send({'PiBridgeHello': {'name': pi}})
    p = s.control('pi')
    p.send({'t': 'piPrompt', 'name': pi, 'message': 'too early', 'delivery': 'now'})
    p.message('error')
    p.send({'t': 'piOpen', 'name': pi})
    s.expect('p', lambda f: controls(f, 'PiBridgeCommand'), 'the snapshot command')
    for i, event in enumerate([{'kind': 'agent_start', 'n': s.rng.randrange(9), 'f': 1.5, 't': s.word()},
                               {'kind': 'message_update', 'z': [1, None, {'b': 1, 'a': 2}]}]):
        bridge.send({'PiEvent': {'name': pi, 'seq': i + 1, 'event': event}})
    p.message('piEvent', seq=2)
    msg = {'name': pi, 'requestId': 'r1'}
    good = [{'t': 'piPrompt', 'name': pi, 'message': s.word(), 'delivery': 'now'},
            {'t': 'piPrompt', 'name': pi, 'message': 'steer é', 'delivery': 'steer'},
            {'t': 'piPrompt', 'name': pi, 'message': 'after', 'delivery': 'follow_up'},
            {'t': 'piPrompt', 'name': pi, 'message': '   ', 'delivery': 'now'},
            {'t': 'piPrompt', 'name': pi, 'message': 'x' * (70 * 1024), 'delivery': 'now'},
            {'t': 'piPrompt', 'name': sh, 'message': 'other pane', 'delivery': 'now'},
            dict(msg, t='piPromptWithAttachments', message='m', delivery='now', attachments=['a1']),
            dict(msg, t='piPromptWithAttachments', message='m', delivery='now', attachments=[]),
            dict(msg, t='piPromptWithAttachments', message='m', delivery='now', attachments=[1]),
            dict(msg, t='piUploadBegin', filename='a.png', mimeType='image/png', size=10),
            dict(msg, t='piUploadBegin', filename='../a', mimeType='image/png', size=10),
            dict(msg, t='piUploadBegin', filename='a', mimeType='image/png', size=10 ** 10),
            dict(msg, t='piUploadChunk', attachmentId='a1', offset=0, data=base64.b64encode(b'hello').decode()),
            dict(msg, t='piUploadChunk', attachmentId='a1', offset=0, data='***'),
            dict(msg, t='piUploadFinish', attachmentId='a1'), dict(msg, t='piUploadCancel', attachmentId='a1'),
            dict(msg, t='piUploadCancel', attachmentId='a/../b'),
            dict(msg, t='piSubagentStatus'), dict(msg, t='piSubagentTranscript', runId='run1'),
            dict(msg, t='piSubagentTranscript', runId='run1', index=2),
            dict(msg, t='piSubagentTranscript', runId='run1', index=None),
            dict(msg, t='piSubagentTranscript', runId='run1', index=2 ** 32),
            dict(msg, t='piSubagentControl', action='stop', runId='run1'),
            dict(msg, t='piSubagentControl', action='steer', runId='run1', message='go'),
            dict(msg, t='piSubagentControl', action='resume', runId='run1', message=None, childId=None),
            dict(msg, t='piSubagentControl', action='interrupt', runId='run1', childId='c'),
            dict(msg, t='piSubagentControl', action='stop', runId='run1', index=0),
            dict(msg, t='piSubagentControl', action='stop', runId='run1', message=4),
            dict(msg, t='piSubagentControl', action='dance', runId='run1'),
            {'t': 'piAbort', 'name': pi}, {'t': 'piThinking', 'name': pi, 'level': 'xhigh'},
            {'t': 'piThinking', 'name': pi, 'level': 'huge'}]
    for item in good:
        p.send(item)
        s.settle(0.05)
    time.sleep(0.4)
    p.send({'t': 'piClose', 'name': 'other'})
    p.send({'t': 'piAbort', 'name': pi})
    p.send({'t': 'piClose', 'name': pi})
    p.send({'t': 'piAbort', 'name': pi})
    time.sleep(0.2)
    bridge.send({'PiEvent': {'name': pi, 'seq': 9, 'event': {'kind': 'agent_end'}}})
    time.sleep(0.2)
    p.send({'t': 'open', 'name': sh})
    p.message('backlog')
    # Pi mode ends the viewer, and what it had not sent yet is dropped.
    p.expect(binary, 'the replay')
    p.send({'t': 'piOpen', 'name': pi})
    time.sleep(0.2)
    p.type(b'E typed in Pi mode\n')
    time.sleep(0.2)
    s.drop('p')
    s.late = []


def frames(s):
    sh = 'amber-1-1-0-aa'

    def fresh(label):
        ws = s.control(label)
        ws.take()
        return ws

    def alive(ws):
        ws.ask({'t': 'kill', 'name': 'nobody'}, 'error')

    with s.step('fragments'):
        ws = fresh('f1')
        text = json.dumps({'t': 'kill', 'name': 'in-pieces'}).encode()
        ws.frame(1, text[:5], fin=False)
        ws.frame(9, b'between')
        ws.frame(0, text[5:9], fin=False)
        ws.frame(0, b'', fin=False)
        ws.frame(0, text[9:])
        ws.message('error')
        ws.send({'t': 'open', 'name': sh})
        ws.message('backlog')
        ws.frame(2, b'E frag', fin=False)
        ws.frame(0, b'mented input\n')
        ws.bytes_until(b'fragmented input\r\n<fakesh')
        s.leave('f1')
    with s.step('ping and pong'):
        ws = fresh('f2')
        for payload in [b'', b'x', bytes(range(125))]:
            ws.frame(9, payload)
            ws.expect(lambda f, p=payload: any(x[0] == 'frame' and x[2] == p for x in f), 'pong')
        ws.frame(10, b'unasked')
        alive(ws)
        s.leave('f2')
    with s.step('large messages'):
        ws = fresh('f3')
        ws.frame(1, b'x' * 70000)
        ws.frame(1, b'{"t":"kill","name":"' + b'n' * 1000000 + b'"}')
        ws.message('error', 8)
        alive(ws)
        s.leave('f3')
    closes = [('no code', b''), ('one byte', b'x'), ('1000', struct.pack('>H', 1000)),
              ('1001 bye', struct.pack('>H', 1001) + b'bye'), ('3000', struct.pack('>H', 3000)),
              ('999', struct.pack('>H', 999)), ('1005', struct.pack('>H', 1005)),
              ('5000', struct.pack('>H', 5000)), ('bad reason', struct.pack('>H', 1000) + b'\xff'),
              ('too long', struct.pack('>H', 1000) + b'r' * 124)]
    broken = [('unmasked text', masked(1, b'{}', mask=False)), ('reserved bit', masked(1, b'{}', rsv=4)),
              ('unknown data opcode', masked(3, b'')), ('unknown control opcode', masked(11, b'')),
              ('continuation first', masked(0, b'x')),
              ('text inside a fragment', masked(1, b'a', fin=False) + masked(1, b'b')),
              ('fragmented ping', masked(9, b'a', fin=False)), ('ping too long', masked(9, b'p' * 126)),
              ('bad utf-8', masked(1, b'\xff\xfe')), ('frame too large', masked(2, b'', length=16 * 1024 * 1024 + 1)),
              ('frame impossibly large', masked(2, b'', length=2 ** 63))]
    for i, (title, payload) in enumerate(closes):
        with s.step('close: ' + title):
            ws = fresh('c%d' % i)
            ws.frame(8, payload)
            ws.ended()
            s.leave('c%d' % i)
    for i, (title, data) in enumerate(broken):
        with s.step('broken: ' + title):
            ws = fresh('x%d' % i)
            ws.raw(data)
            ws.ended()
            s.leave('x%d' % i)
    with s.step('a message of more than 64 MiB'):
        ws = fresh('f4')
        piece = b'x' * (13 * 1024 * 1024)
        ws.frame(2, piece, fin=False)
        for _ in range(4):
            ws.frame(0, piece, fin=False)
        ws.ended(20)
        s.leave('f4')
    with s.step('gone without a word'):
        ws = fresh('f5')
        ws.raw(masked(1, b'{"t":"kill","name":"x"}')[:7])
        s.leave('f5')
        ws = fresh('f6')
        ws.close(socket.SHUT_WR)
        s.leave('f6')
        until(lambda: not s.get('/api/status')['clients'])
        s.http('status', 'GET', '/api/status', cookie=s.cookie)


def grids(s):
    sh, sh2 = 'amber-1-1-0-aa', 'amber-1-1-1-bb'

    def size(name, cols=None, rows=None):
        """The pane's size once the server knows it."""
        def now():
            row = next((r for r in s.get('/api/sessions')['sessions'] if r['name'] == name), None)
            return row and (row['cols'], row['rows'])
        if cols:
            if not until(lambda: now() == (cols, rows) and (s.row(name).get('cols'), s.row(name).get('rows')) == (cols, rows), 5, 0.05):
                s.current['notes'].append('timed out: %s never became %dx%d, is %s' % (name, cols, rows, now()))
        return now()

    def desktop(name, cols, rows):
        s.conn('c').send({'Resize': {'name': name, 'cols': cols, 'rows': rows}})
        size(name, cols, rows)

    def resize(ws, name, cols, rows):
        ws.send({'t': 'resize', 'name': name, 'cols': cols, 'rows': rows})

    def make(names):
        for name in names:
            s.make(name)
            desktop(name, 80, 24)

    with s.step('resize limits'):
        desktop(sh, 80, 24)
        desktop(sh2, 90, 30)
        b = s.control('r0')
        for cols, rows in [(9, 24), (1001, 24), (80, 3), (80, 301), (0, 0), (65535, 24), (65536, 24), (80.0, 24),
                           ('80', 24), (-80, 24), (80, 65536)]:
            resize(b, sh, cols, rows)
        resize(b, 'nobody', 80, 24)
        time.sleep(1.2)  # the poll that would show a size that got through
        s.record('unchanged', size(sh))
        for cols, rows in [(10, 4), (1000, 300), (s.rng.randint(11, 999), s.rng.randint(5, 299))]:
            resize(b, sh, cols, rows)
            size(sh, cols, rows)
            s.record('applied', size(sh))
        desktop(sh, 80, 24)
        s.leave('r0')

    # Each way of leaving has its own pane, so that all are watched at once:
    # the server polls once a second, and only then knows a pane's grid.
    ways = [('close message', lambda w, n: w.send({'t': 'close', 'name': n})),
            ('release message', lambda w, n: w.send({'t': 'release'})),
            ('opening another pane', lambda w, n: w.send({'t': 'open', 'name': sh2})),
            ('the socket drops', lambda w, n: w.close()),
            ('a close frame', lambda w, n: w.frame(8, struct.pack('>H', 1000))),
            ('a broken frame', lambda w, n: w.raw(masked(3, b''))),
            ('half a close', lambda w, n: w.close(socket.SHUT_WR))]
    panes = ['amber-6-1-%d-g' % i for i in range(len(ways))]
    with s.step('panes to borrow from'):
        for name in panes:
            s.make(name)
        s.sync()
    watchers = []
    with s.step('borrowed grids'):
        for i, name in enumerate(panes):
            ws = s.viewer('g%d' % i, name)
            grid = (44 + s.rng.randrange(9), 30 + s.rng.randrange(9))
            resize(ws, name, *grid)
            watchers.append((ws, name, grid))
        for ws, name, grid in watchers:
            size(name, *grid)
        # A second size replaces the first; the prior one stays.
        resize(watchers[0][0], panes[0], 46, 41)
        size(panes[0], 46, 41)
    with s.step('every way of leaving gives the grid back'):
        for (title, how), (ws, name, grid) in zip(ways, watchers):
            how(ws, name)
        for (title, how), (ws, name, grid) in zip(ways, watchers):
            size(name, 80, 24)
            s.record('grid after ' + title, size(name))
        for i in range(len(ways)):
            s.leave('g%d' % i, lists=False)
    with s.step('the server may still hold nothing for them'):
        # A pane given back is not given back again.
        for name in panes[:3]:
            s.conn('c').send({'Resize': {'name': name, 'cols': 71, 'rows': 21}})
        for name in panes[:3]:
            size(name, 71, 21)

    # Four cases in which a grid stays, or goes back later.
    kept, moved, looked, two = ['amber-7-1-%d-k' % i for i in range(4)]
    with s.step('panes for the other cases'):
        make([kept, moved, looked, two])
        s.sync()
    with s.step('who holds a grid'):
        a = s.viewer('pi-keeps', kept)
        resize(a, kept, 45, 35)
        b = s.viewer('moved', moved)
        resize(b, moved, 45, 35)
        s.viewer('looks', looked)
        first = s.viewer('first', two)
        resize(first, two, 45, 35)
        for name in [kept, moved, two]:
            size(name, 45, 35)
        second = s.viewer('second', two)
        resize(second, two, 60, 20)
        size(two, 60, 20)
    with s.step('what happens in between'):
        a.send({'t': 'piOpen', 'name': 'amber-1-2-1-pi'})
        desktop(moved, 100, 31)
        desktop(looked, 101, 33)
        s.leave('second')
        s.leave('looks')
        b.send({'t': 'release'})
        time.sleep(1.2)
        s.record('Pi mode keeps it', size(kept))
        s.record('resized by the desktop since', size(moved))
        s.record('looked only', size(looked))
        s.record('the second viewer left', size(two))
    with s.step('and afterwards'):
        a.send({'t': 'piClose', 'name': 'amber-1-2-1-pi'})
        a.send({'t': 'release'})
        s.leave('first')
        size(kept, 80, 24)
        time.sleep(1.2)
        s.record('after Pi mode and release', size(kept))
        s.record('after the first left too', size(two))
        s.leave('pi-keeps')
        s.leave('moved')
    with s.step('the first leaves while the second watches'):
        first = s.viewer('g', sh)
        resize(first, sh, 44, 40)
        size(sh, 44, 40)
        s.viewer('h', sh)
        s.leave('g')
        size(sh, 80, 24)
        s.record('grid', size(sh))
        s.leave('h')
    with s.step('resize without having opened'):
        b = s.control('g')
        resize(b, sh2, 70, 22)
        size(sh2, 70, 22)
        s.leave('g')
        time.sleep(1.2)
        s.record('grid', size(sh2))
        desktop(sh2, 90, 30)
    with s.step('tidy'):
        for name in panes + [kept, moved, looked, two]:
            s.conn('c').send({'Kill': {'name': name}})
        until(lambda: not any(r['name'].startswith(('amber-6', 'amber-7')) for r in s.rows()), 8)


def layouts(s):
    live = ['amber-1-1-0-aa', 'amber-1-1-1-bb', 'amber-1-2-0-cl', 'amber-1-2-1-pi']
    path = STATE / 'ui-layout.json'
    rng = s.rng

    def marked(mark):
        tabs = {'1': {'tree': {'kind': 'leaf', 'paneId': live[0]}}}
        return {'version': 1, 'workspaces': {'1': {'label': mark, 'tabs': tabs}}}

    def tree(depth=0):
        if depth > 3 or rng.random() < 0.45:
            return {'kind': 'leaf', 'paneId': rng.choice(live + live + ['editor-1-1-1-zz', 'browser-1-1-2-q', 'gone'])}
        return {'kind': 'split', 'dir': rng.choice(['h', 'v']),
                'ratio': rng.choice([0.5, 0.3, 0.66, round(rng.random(), rng.randint(1, 9)), 1, 0, 0.1]),
                'a': tree(depth + 1), 'b': tree(depth + 1)}

    def layout(mark):
        workspaces = {}
        for ws in rng.sample(['1', '2', '3', '10', 'x', '07'], rng.randint(1, 4)):
            tabs = {}
            for tab in rng.sample(['1', '2', '3', '12', 'y'], rng.randint(0, 3)):
                entry = {}
                if rng.random() < 0.8:
                    entry['tree'] = tree()
                if rng.random() < 0.5:
                    entry['label'] = s.word()
                tabs[tab] = entry
            value = {'tabs': tabs}
            if rng.random() < 0.6:
                value['activeTab'] = rng.choice([1, 2, 3, 9])
            if rng.random() < 0.5:
                value['label'] = s.word()
            if rng.random() < 0.5:
                value['tabOrder'] = [rng.choice([1, 2, 3, 12, 5]) for _ in range(rng.randint(0, 4))]
            workspaces[ws] = value
        workspaces['99'] = marked(mark)['workspaces']['1']
        frozen = {n: {'note': 'private words ' + s.word()} if rng.random() < 0.5 else {}
                  for n in rng.sample(live + ['gone', 'editor-1-1-1-zz'], rng.randint(0, 3))}
        value = {'version': rng.choice([1, 1, 2]), 'workspaces': workspaces, 'frozen': frozen,
                 'editors': {'editor-1-1-1-zz': {'path': '/secret'}}, 'recentFiles': ['/secret/path']}
        if rng.random() < 0.7:
            value['activeWorkspace'] = rng.choice([1, 2, 3, 99])
        return value

    def served():
        return json.dumps(s.get('/api/sessions').get('layout'))

    ws = s.control('l')

    def write(value, mark=None, gone=None):
        tmp = path.with_suffix('.new')
        tmp.write_bytes(value if isinstance(value, bytes) else json.dumps(value).encode())
        os.replace(tmp, path)
        if mark:
            if not until(lambda: mark in served(), 4, 0.05):
                s.current['notes'].append('timed out: the layout %s was never served' % mark)
        elif gone:
            # Served again once the poll has seen the new file, whatever is in it.
            if not until(lambda: gone not in served(), 2.5, 0.05):
                s.current['notes'].append('the layout %s stayed' % gone)
        else:
            time.sleep(1.2)
        s.http('served', 'GET', '/api/sessions', cookie=s.cookie)

    for i in range(5):
        with s.step('layout %d' % i):
            mark = 'mark%d' % i
            write(layout(mark), mark)
    with s.step('the same layout again is no news'):
        before = path.read_bytes()
        write(before)
    base = {'version': 1, 'workspaces': {'1': {'label': 'kept', 'tabs': {}}}}
    bad = [('version 3', dict(base, version=3)), ('no version', {'workspaces': base['workspaces']}),
           ('not json', b'{'), ('a list', [1]), ('not utf-8', b'\xff'), ('unknown node kind', dict(
               base, workspaces={'1': {'tabs': {'1': {'tree': {'kind': 'stack'}}}}})),
           ('activeTab a string', dict(base, workspaces={'1': {'activeTab': '1'}})),
           ('too many workspaces', {'version': 1, 'workspaces': {str(i): {} for i in range(2000)}}),
           ('a very long label', {'version': 1, 'workspaces': {'1': {'label': 'L' * 100000}}})]
    deep = {'kind': 'leaf', 'paneId': live[0]}
    for _ in range(70):
        deep = {'kind': 'split', 'dir': 'h', 'ratio': 0.5, 'a': deep, 'b': {'kind': 'leaf', 'paneId': 'gone'}}
    bad.append(('a very deep tree', dict(base, workspaces={'1': {'tabs': {'1': {'tree': deep}}}})))
    for title, part in [('ratio above one', {'ratio': 1.5}), ('ratio below zero', {'ratio': -0.1}),
                        ('unknown direction', {'dir': 'x'})]:
        leaf = {'kind': 'leaf', 'paneId': live[0]}
        node = dict({'kind': 'split', 'dir': 'h', 'ratio': 0.5, 'a': leaf, 'b': leaf}, **part)
        bad.append((title, dict(base, workspaces={'1': {'tabs': {'1': {'tree': node}}}})))
    for title, value in bad:
        with s.step('layout: ' + title):
            mark = 'good-' + title.replace(' ', '-')
            write(marked(mark), mark)
            write(value, gone=mark)
    with s.step('layout file deleted'):
        write(layout('last'), 'last')
        path.unlink()
        if not until(lambda: 'last' not in served(), 4, 0.05):
            s.current['notes'].append('timed out: the deleted layout stayed')
        s.http('served', 'GET', '/api/sessions', cookie=s.cookie)
    with s.step('layout file is a link'):
        (ROOT / 'stub/elsewhere').write_text(json.dumps(layout('linked')))
        path.symlink_to(ROOT / 'stub/elsewhere')
        time.sleep(1.4)
        s.http('served', 'GET', '/api/sessions', cookie=s.cookie)
        path.unlink()
        s.leave('l')


def many_and_slow(s):
    sh, sh2 = 'amber-1-1-0-aa', 'amber-1-1-1-bb'
    with s.step('more viewers than there is room for', quiet=0.3):
        crowd = []
        for i in range(128):
            crowd.append(s.viewer('v%03d' % i, sh2))
        last = s.control('v999')
        last.send({'t': 'open', 'name': sh2})
        last.message('error')
        crowd[0].ask({'t': 'open', 'name': sh2}, 'backlog')
        crowd[0].expect(lambda f: sum(x[0] == 'binary' for x in f) >= 2, 'the second replay')
        crowd[1].close()
        until(lambda: len(s.get('/api/status')['clients']) == 128)
        last.send({'t': 'open', 'name': sh2})
        last.message('backlog', name=sh2)
        last.expect(binary, 'the replay')
        first = {k: s.sockets[k].canonical(False) for k in ['v000', 'v999']}
        s.record('viewers', [first, sorted(set(json.dumps(
            {k: v for k, v in s.sockets['v%03d' % i].canonical(False).items() if k != 'sessions'}, sort_keys=True)
            for i in range(2, 128)))])
        for label in [k for k in s.sockets if k.startswith('v')]:
            ws = s.sockets.pop(label)
            ws.close()
        until(lambda: not s.get('/api/status')['clients'], 10)
    with s.step('a browser that stops reading', quiet=0.4):
        slow = WS(s, 'slow', s.cookie, rcvbuf=4096, read=False)
        slow.send({'t': 'open', 'name': sh2})
        good = s.viewer('good', sh2)
        marks = 0
        for _ in range(5):
            good.type(b'B 3000000\n')
            marks += 1
            good.expect(lambda f, n=marks: binary(f).count(b'\r\n<fakesh') >= n, 'flood %d' % marks, 20)
        if not until(lambda: len(s.get('/api/status')['clients']) == 1, 15, 0.1):
            s.current['notes'].append('timed out: the slow browser was never dropped')
        slow.start()
        slow.ended(15)
        s.sockets.pop('slow').close()
        s.http('status', 'GET', '/api/status', cookie=s.cookie)
        s.leave('good')


def restarts(s):
    sh, sh2 = 'amber-1-1-0-aa', 'amber-1-1-1-bb'

    def down():
        code = s.stop(signal.SIGTERM)
        s.record('daemon exit', code)
        for name in list(s.conns):
            s.drop(name)
        s.late = []

    def up():
        s.start()
        until(lambda: (s.get('/api/sessions') or {}).get('upstreamFresh'), 10, 0.05)
        for name in [sh, sh2]:
            s.greeted(name)

    def pane_back(ws, name):
        ws.expect(lambda f: any(x[0] == 'text' and x[2].get('t') == 'backlog' for x in f)
                  and b'READY' in binary(f), 'the pane to come back', 12)
        time.sleep(0.3)

    with s.step('browsers before the restart', quiet=0.3):
        time.sleep(0.5)
        s.control('ctl')
        p = s.viewer('pane', sh)
        s.viewer('cur', sh2, cursor={'epoch': '0', 'offset': 0})
        p.type(b'E before\n')
        p.bytes_until(b'before\r\n<fakesh')
    with s.step('the daemon goes', sync=False, quiet=0.4, merge=True):
        down()
        s.sockets['ctl'].message('error', msg='daemon unreachable')
        s.sockets['pane'].message('error', msg='daemon unreachable')
        time.sleep(0.6)
        s.http('sessions', 'GET', '/api/sessions', cookie=s.cookie)
        s.http('usage', 'GET', '/api/usage', cookie=s.cookie)
    with s.step('messages while it is gone', sync=False, quiet=0.4, merge=True):
        c = s.sockets['ctl']
        s.sockets['pane'].type(b'E lost\n')
        c.send({'t': 'kill', 'name': sh})
        c.send({'t': 'set-title', 'name': sh, 'title': 'lost'})
        c.send({'t': 'dumpBacklog', 'name': sh})
        c.send({'t': 'tasks', 'id': 1, 'open': [], 'history': False})
        c.send({'t': 'task-action', 'id': 2, 'name': sh, 'pid': 2, 'startTime': 1, 'wholeTree': False, 'action': 'end'})
        c.message('task-action-done', id=2)
        late = s.viewer_late = WS(s, 'late', s.cookie)
        late.message('sessions')
        late.send({'t': 'open', 'name': sh})
        late.message('error', msg='daemon unreachable')
        time.sleep(0.4)
    with s.step('the daemon is back', quiet=0.8, merge=True):
        up()
        pane_back(s.sockets['pane'], sh)
        pane_back(s.sockets['cur'], sh2)
        pane_back(s.sockets['late'], sh)
        p = s.sockets['pane']
        p.type(b'E after\n')
        p.bytes_until(b'after\r\n<fakesh')
        s.sockets['late'].bytes_until(b'after\r\n<fakesh')
    # A second restart at once: the server stops asking for the watch feed.
    with s.step('two restarts in a row', sync=False, quiet=0.8, merge=True):
        for label in ['late', 'cur']:
            s.sockets.pop(label).close()
        time.sleep(0.3)
        down()
        time.sleep(0.5)
        up()
        pane_back(s.sockets['pane'], sh)
    with s.step('after two quick restarts', quiet=0.5):
        s.leave('ctl')
        s.leave('pane')
        c = s.control('ctl')
        p = s.viewer('pane', sh)
        time.sleep(0.6)
        s.telemetry = {}
        p.type(b'E quiet now\n')
        p.bytes_until(b'quiet now\r\n<fakesh')
        time.sleep(2.5)
        c.canonical(False)
        s.record('telemetry that still arrives', sorted(s.telemetry.get('ctl', set()) & {'activity', 'memory'}))
        s.leave('ctl')
        s.leave('pane')


def gateway(s):
    with s.step('a server behind a gateway', sync=False):
        s.stop_web()
        path = STATE / 'web-gateway.json'
        path.write_text(json.dumps({'host': 'amber.example.test', 'user': 'owner', 'key': GATEWAY_KEY}))
        path.chmod(0o600)
        # A temporary directory with a space in it is no place for images.
        (ROOT / 'tm p').mkdir()
        s.start_web(env=dict(s.web_env, TMPDIR=str(ROOT / 'tm p')))
        time.sleep(1.4)
    with s.step('gateway sign-in', sync=False):
        good = {'Host': 'amber.example.test', 'X-Forwarded-Host': 'amber.example.test', 'X-Forwarded-Proto': 'https',
                'Remote-User': 'owner', 'X-Amber-Gateway-Key': GATEWAY_KEY}

        def heads(change, more=()):
            return ['%s: %s' % (k, v) for k, v in dict(good, **change).items() if v is not None] + list(more)

        cookie = s.login()
        changes = [{}, {'Remote-User': 'other'}, {'Remote-User': None}, {'X-Forwarded-Proto': 'http'},
                   {'Host': 'other.example.test'}, {'X-Forwarded-Host': None}, {'X-Amber-Gateway-Key': 'b' * 64},
                   {'X-Amber-Gateway-Key': None}, {'Host': None, 'X-Forwarded-Host': None},
                   {'X-Amber-Gateway-Key': None, 'Host': '127.0.0.1', 'X-Forwarded-Host': None}]
        for i, change in enumerate(changes):
            for route in ['/api/bootstrap', '/api/sessions', '/ws']:
                s.http('%d %s' % (i, route), 'GET', route, heads(change, ['Sec-WebSocket-Key: ' + WS_KEY]),
                       host=False)
                s.http('%d %s with a cookie' % (i, route), 'GET', route,
                       heads(change, ['Sec-WebSocket-Key: ' + WS_KEY]), cookie=cookie, host=False)
            s.http('%d auth' % i, 'POST', '/api/auth', heads(change), body=s.token, host=False)
            s.http('%d auth, old link' % i, 'POST', '/api/auth', heads(change), body='old', host=False)
        for name in good:
            s.http('twice ' + name, 'GET', '/api/bootstrap', heads({}, ['%s: %s' % (name, good[name])]), host=False)
        s.http('origin', 'GET', '/ws', heads({}, ['Origin: https://amber.example.test',
                                                  'Sec-WebSocket-Key: ' + WS_KEY]), host=False)
        status, _, body = s.http('image', 'POST', '/api/clipboard-image?name=amber-1-1-0-aa', heads({}), PNG,
                                 host=False)
        if status == '200':
            file = json.loads(body)['path']
            s.record('image directory', os.path.dirname(file))
            os.unlink(file)
        s.http('Serve beside the gateway', 'GET', '/api/bootstrap',
               ['Host: a.ts.net', 'Tailscale-User-Login: a@b', 'X-Forwarded-Proto: https',
                'X-Forwarded-Host: a.ts.net'], host=False)
    with s.step('the end', sync=False):
        s.stop_web()
        s.run_web('new token at the end', ['--new-token', '--print-url', '--root', str(STATE)])
        s.file('web-token', STATE / 'web-token')
        s.stop(signal.SIGTERM)
        left = sorted(str(p.relative_to(ROOT)) for p in ROOT.rglob('*')
                      if p.is_file() and p.relative_to(ROOT).parts[0] in ('state', 'tmp', 'tm p')
                      and not re.search(r'memory-history|scrollback|^state/claude/|sessions/', str(p.relative_to(ROOT)))
                      # The end of the daemon can cut its timer off in this write.
                      and not re.search(r'/snapshot-health\.json\.\d+\.\d+\.tmp$', str(p.relative_to(ROOT))))
        s.record('files left', [[s.rules.text(x), '%o' % (os.lstat(ROOT / x).st_mode & 0o7777)] for x in left])


def setup(s):
    """What the second group needs and the first makes on its way."""
    with s.step('four panes, again', sync=False):
        s.token = s.run_web('token', ['--print-url', '--root', str(STATE)])
        s.start()
        s.start_web()
        s.cookie = s.login()
        until(lambda: (s.get('/api/sessions') or {}).get('upstreamFresh'))
    with s.step('the panes'):
        s.make('amber-1-1-0-aa', title='first')
        s.make('amber-1-1-1-bb')
        s.make('amber-1-2-0-cl', 'claude')
        s.make('amber-1-2-1-pi', 'pi')
        usage_known(s)


# Each group has its own sandbox, daemon and server; they run at the same time.
GROUPS = [[startup, no_daemon, http_routes, sockets, frames, many_and_slow],
          [setup, grids, layouts, restarts, gateway]]


def script(s, group):
    only = os.environ.get('PARTS')
    for part in GROUPS[group]:
        # The first ones set up what the others need.
        if only and part.__name__ not in only.split() + ['startup', 'no_daemon', 'http_routes', 'setup']:
            continue
        began = time.monotonic()
        part(s)
        if os.environ.get('TIMES'):
            print('%-14s %.1f s' % (part.__name__, time.monotonic() - began), file=sys.stderr)


def side(seed, group, out):
    s = Side(seed)
    s.prepare()

    def give_up():
        print('side timed out in', s.current and s.current['step'], file=sys.stderr)
        Path(out).write_text(json.dumps(s.steps))
        os._exit(3)

    threading.Timer(110, give_up).start()
    code = 1
    try:
        script(s, group)
        code = 0
    finally:
        Path(out).write_text(json.dumps(s.steps))
        for p in (s.web, s.daemon):
            if p and p.poll() is None:
                p.kill()
        if code:
            import traceback
            traceback.print_exc()
        os._exit(code)


def run(name, script_file, binaries, seed, extra_files, groups=1):
    """Both sides at once, every group of each in a sandbox of its own; each
    side's records, group after group, and the exit codes."""
    work = Path(tempfile.mkdtemp(prefix=name))
    keep = os.environ.get('KEEP')
    try:
        procs = []
        for label, binary, group in [(l, b, g) for l, b in zip('AB', binaries) for g in range(groups)]:
            d = work / (label + str(group))
            for sub in ('bin', 'fake', 'h'):
                (d / sub).mkdir(parents=True)
            shutil.copy(os.path.realpath(binary), d / 'bin/amber')
            for fake in ['fakesh'] + session.AGENTS:
                shutil.copy(HERE / 'fake.py', d / 'fake' / fake)
                (d / 'fake' / fake).chmod(0o755)
            for file in extra_files:
                shutil.copy(HERE / file, d / 'h' / file)
            env = ['env', 'PARTS=' + os.environ.get('PARTS', ''), 'TIMES=' + (os.environ.get('TIMES', '') if label == 'A' else '')]
            procs.append(subprocess.Popen(
                [str(HERE / 'sandbox.sh'), str(d), *env, 'timeout', '-s', 'KILL', '130', sys.executable,
                 '-I', '/tmp/amb/h/' + script_file, '--side', str(seed), str(group), '/tmp/amb/out.json'],
                stdin=subprocess.DEVNULL))
        codes = [p.wait() for p in procs]
        runs = []
        for label in 'AB':
            steps = []
            for group in range(groups):
                path = work / (label + str(group)) / 'out.json'
                steps += json.loads(path.read_text()) if path.exists() else []
            runs.append(steps)
        if keep:
            shutil.rmtree(keep, ignore_errors=True)
            shutil.copytree(work, keep, symlinks=True, ignore=lambda d, names: [
                n for n in names if (Path(d) / n).is_socket() or (Path(d) / n).is_fifo()])
        return runs, codes
    finally:
        shutil.rmtree(work, ignore_errors=True)


def compare(a, b):
    bad = []
    for i in range(max(len(a), len(b))):
        x = a[i] if i < len(a) else {}
        y = b[i] if i < len(b) else {}
        title = x.get('step') or y.get('step')
        if x.get('notes') != y.get('notes'):
            bad.append(['step %d (%s): notes' % (i + 1, title)] + session.differences(x.get('notes'), y.get('notes')))
        p, q = x.get('got') or {}, y.get('got') or {}
        for key in sorted(set(p) | set(q)):
            if p.get(key) != q.get(key):
                bad.append(['step %d (%s): %s' % (i + 1, title, key)] + session.differences(p.get(key), q.get(key)))
    return bad


def report(seed, runs, codes, began):
    bad = compare(*runs)
    unmet = [(i, step['step'], n) for r in runs for i, step in enumerate(r) for n in step['notes']
             if n.startswith(('timed out', 'harness', 'no '))]
    for block in bad[:40]:
        print('\n'.join(block))
    for i, title, note in sorted(set(unmet))[:20]:
        print('note: step %d (%s): %s' % (i + 1, title, note))
    steps = min(len(r) for r in runs)
    verdict = 'same' if not bad and not any(codes) and steps and not unmet else 'DIFFERENT'
    print('seed %d, %d steps, %d differences, %d unmet expectations, %.0f s: %s'
          % (seed, steps, len(bad), len(set(unmet)), time.monotonic() - began, verdict))
    return 0 if verdict == 'same' else 1


def main():
    if sys.argv[1:2] == ['--side']:
        return side(int(sys.argv[2]), int(sys.argv[3]), sys.argv[4])
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    seed = int(sys.argv[3]) if len(sys.argv) == 4 else random.randrange(1 << 31)
    began = time.monotonic()
    runs, codes = run('amber-web-session.', 'web_session.py', sys.argv[1:3], seed, ['web_session.py', 'session.py'],
                      len(GROUPS))
    return report(seed, runs, codes, began)


if __name__ == '__main__':
    sys.exit(main())
