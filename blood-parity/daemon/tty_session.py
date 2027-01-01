#!/usr/bin/env python3
"""tty_session.py <amber A> <amber B> [seed]

Runs `amber attach`, bare `amber` and `amber top` of both programs in real
ptys, each side against its own daemon in its own sandbox under the same
paths, and compares the bytes that reach the terminal, the exit codes, the
terminal settings while it runs and afterwards, and what the panes saw.
Exit 0: no difference."""
import fcntl, json, os, random, re, select, signal, struct, subprocess, sys, termios, threading, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import session
import web_session as common
from session import ROOT, controls, has
from web_session import until

# The clients find the daemon by themselves: where they look by default.
session.SOCK = str(ROOT / 'run/amber-ide/amberd.sock')


def attrs(fd):
    i, o, c, l, _, _, cc = termios.tcgetattr(fd)
    # A number once canonical mode is off, one byte before that.
    counts = [v if isinstance(v, int) else v[0] for v in (cc[termios.VMIN], cc[termios.VTIME])]
    return ['%x' % i, '%x' % o, '%x' % c, '%x' % l] + counts


class Tty:
    """One `amber` with a terminal of its own, which we keep open."""

    def __init__(self, side, label, args, cols=80, rows=24, env=(), cwd='cwd/plain', stdin=None, stdout=None,
                 odd=True):
        self.side, self.label = side, label
        self.data, self.taken, self.cond = bytearray(), 0, threading.Condition()
        self.last, self.open = time.monotonic(), True
        self.master, self.slave = os.openpty()
        if odd:
            # Settings a default would not restore.
            mode = termios.tcgetattr(self.slave)
            mode[0] ^= side.rng.choice([termios.IXON, termios.IXANY, termios.BRKINT])
            mode[3] ^= side.rng.choice([termios.ECHOCTL, termios.ECHOK, termios.IEXTEN])
            mode[6][termios.VMIN] = bytes([side.rng.randint(1, 5)])
            mode[6][termios.VTIME] = bytes([side.rng.randint(0, 5)])
            termios.tcsetattr(self.slave, termios.TCSANOW, mode)
        self.size(cols, rows)
        self.before = attrs(self.slave)

        def controlling():
            os.setsid()
            fcntl.ioctl(2, termios.TIOCSCTTY, 0)  # stderr is always the terminal

        self.process = subprocess.Popen(
            [str(ROOT / 'bin/amber'), *args], env=dict(side.env, TERM='xterm-256color', **dict(env)),
            cwd=ROOT / cwd, preexec_fn=controlling,
            stdin=self.slave if stdin is None else stdin, stdout=self.slave if stdout is None else stdout,
            stderr=self.slave)
        self.thread = threading.Thread(target=self.read, daemon=True)
        self.thread.start()
        side.ttys[label] = self

    def read(self):
        fd = self.master
        while self.open:
            try:
                if not select.select([fd], [], [], 0.05)[0]:
                    continue
                chunk = os.read(fd, 1 << 16)
            except (OSError, ValueError):
                return
            if not chunk:
                return
            with self.cond:
                self.data += chunk
                self.last = time.monotonic()
                self.cond.notify_all()

    def size(self, cols, rows):
        with self.cond:
            self.last = time.monotonic()
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))

    def type(self, data):
        with self.cond:
            self.last = time.monotonic()
        view = memoryview(data if isinstance(data, bytes) else data.encode())
        while view:
            view = view[os.write(self.master, view):]

    def expect(self, check, what, timeout=6):
        """Wait until check(bytes since the last take) holds."""
        if isinstance(check, bytes):
            needle = check
            check = lambda new: needle in new
        deadline = time.monotonic() + timeout
        with self.cond:
            while not check(bytes(self.data[self.taken:])):
                left = deadline - time.monotonic()
                if left <= 0:
                    self.side.current['notes'].append('timed out on %s waiting for %s' % (self.label, what))
                    return False
                self.cond.wait(min(left, 0.1))
        return True

    def take(self):
        with self.cond:
            new = bytes(self.data[self.taken:])
            self.taken = len(self.data)
        return new

    def finish(self, timeout=6):
        """The exit code and the terminal as it was left."""
        try:
            code = self.process.wait(timeout)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            code = 'still running after %d s' % timeout
        quiet = lambda: time.monotonic() - self.last > 0.08
        until(quiet, 2)
        after = attrs(self.slave) if self.slave is not None else None
        self.side.record(self.label + ' ended', {
            'code': code, 'terminal restored': after == self.before,
            'terminal': None if after in (None, self.before) else after})
        return code

    def destroy(self):
        self.open = False
        self.thread.join(1)
        for fd in (self.master, self.slave):
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
        self.master = self.slave = None


# ---------------------------------------------------------------- one side
class Side(session.Side):
    def __init__(self, seed):
        super().__init__(seed)
        self.rules = common.Rules()
        self.ttys = {}
        self.screens = {}

    def record(self, key, value):
        self.current['got'].setdefault(key, []).append(value)

    def step(self, title, quiet=0.15, raw=True):
        side = self

        class Step:
            def __enter__(self):
                side.current = {'step': title, 'notes': [], 'got': {}}

            def __exit__(self, kind, error, trace):
                if kind:
                    side.current['notes'].append('harness: %s: %s' % (kind.__name__, error))
                side.settle(quiet)
                for label, tty_ in sorted(side.ttys.items()):
                    new = tty_.take()
                    if new and raw:
                        side.record(label + ' terminal', side.rules.blob(new))
                for label in [k for k, v in side.ttys.items() if v.process.poll() is not None]:
                    side.ttys.pop(label).destroy()
                for c in side.conns.values():
                    c.take()
                side.steps.append(side.current)
                return kind is not None and issubclass(kind, Exception)

        return Step()

    def settle(self, quiet=0.15):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            idle = time.monotonic() - max([t.last for t in self.ttys.values()] or [0])
            if idle >= quiet:
                return
            time.sleep(min(0.04, quiet - idle + 0.005))

    def rows(self):
        got = self.ask('ListSessionsDetailed', 'Sessions', conn='c')
        return sorted(got[-1]['sessions'], key=lambda x: x['name']) if got else []

    def panes(self, label='panes'):
        """What the daemon knows of its panes."""
        self.record(label, [[r['name'], r['kind'], self.rules.text(r['cwd']), r['cols'], r['rows'], r['alive'], r['slot']]
                            for r in self.rows()])

    def wait_panes(self, check, what):
        if not until(lambda: check({r['name']: r for r in self.rows()}), 6, 0.05):
            self.current['notes'].append('timed out waiting for ' + what)

    def run(self, label, args, timeout=8, env=(), stdin=b''):
        """A command without a terminal."""
        try:
            r = subprocess.run([str(ROOT / 'bin/amber'), *args], env=dict(self.env, **dict(env)), cwd=ROOT,
                               input=stdin, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            self.current['notes'].append('timed out: amber ' + ' '.join(args))
            return b''
        err = re.sub(r' \(os error \d+\)', ' (os error)', r.stderr.decode('utf-8', 'replace'))
        self.record(label, {'code': r.returncode, 'stderr': self.rules.text(err)})
        return r.stdout

    def attach(self, label, args, wait=b'', **how):
        t = Tty(self, label, args, **how)
        if wait:
            t.expect(wait, repr(wait))
        return t

    def detach(self, t, prefix=b'\x02'):
        t.type(prefix + b'd')
        t.finish()


def word(s):
    pool = 'a b Z 0 - é ß 漢 😀 % $ { "'.split(' ')
    return ''.join(s.rng.choice(pool) for _ in range(s.rng.randint(2, 12)))


ATTACHED = b'Ctrl-b d to detach'


def attaching(s):
    with s.step('no daemon'):
        s.run('attach', ['attach', 'x'])
        s.run('attach newest', ['attach'])
        s.run('attach elsewhere', ['attach', '--socket', str(ROOT / 'run/nothing.sock'), 'x'])
        s.run('bare', [])
        s.run('top', ['top', '--once'])
        for label, args in [('tty attach', ['attach', 'x']), ('tty bare', []), ('tty top', ['top'])]:
            s.attach(label, args).finish()
    s.start()
    with s.step('nothing to attach to'):
        for label, args in [('newest', ['attach']), ('slot', ['attach', '1']), ('name', ['attach', 'nobody']),
                            ('empty name', ['attach', '']), ('two names', ['attach', 'a', 'b'])]:
            s.attach(label, args).finish()
        s.panes()
    text = word(s)
    with s.step('bare amber makes s1'):
        a = s.attach('a', [], b'READY')
        a.expect(ATTACHED, 'the banner')
        a.expect(b'READY fakesh', 'the shell')
        s.settle()
        s.record('while attached', [x != y for x, y in zip(a.before, attrs(a.slave))])
        s.record('raw', attrs(a.slave)[:4])
        s.panes()
    with s.step('typing'):
        a.type('E %s\r' % text)
        a.expect(b'<fakesh 1>', 'the echo')
        a.type('Z\r')
        a.expect(b'<fakesh 2>', 'the size')
        a.type('V AMBER_SESSION TERM\r')
        a.expect(b'<fakesh 3>', 'the variables')
    with s.step('detach'):
        s.detach(a)
        s.panes()
    with s.step('more bare sessions, lowest free name'):
        b = s.attach('b', [], ATTACHED, cwd='cwd/repo', cols=61, rows=19)
        b.expect(b'READY fakesh', 'the shell')
        s.detach(b)
        s.conn('c').send({'Kill': {'name': 's1'}})
        s.wait_panes(lambda p: 's1' not in p, 's1 gone')
        c = s.attach('c', [], ATTACHED)
        c.expect(b'READY fakesh', 'the shell')
        s.detach(c)
        s.panes()
    with s.step('a bare session in a directory that is gone'):
        (ROOT / 'cwd/leaving').mkdir()
        d = Tty(s, 'd', [], cwd='cwd/leaving')
        d.expect(ATTACHED, 'the banner')
        d.expect(b'READY fakesh', 'the shell')
        s.detach(d)
    with s.step('attach by name, slot and newest'):
        for label, args in [('name', ['attach', 's2']), ('slot', ['attach', '1']), ('newest', ['attach']),
                            ('no such slot', ['attach', '9']), ('no such name', ['attach', 's9']),
                            ('flags first', ['attach', '--no-status', 's2']),
                            ('socket flag', ['attach', '--socket', session.SOCK, 's2'])]:
            t = s.attach(label, args)
            if label.startswith('no such'):
                t.finish()
            else:
                t.expect(ATTACHED, 'the banner')
                t.expect(b'READY', 'the history')
                s.settle()
                s.detach(t)


def prefixes(s):
    def keys(label, args, sent, expected, **how):
        """Type `sent` in pieces; the pane dumps the `expected` bytes it gets."""
        t = s.attach(label, args + ['s2'], b'[amber] attached', **how)
        s.settle()
        t.type('H %d\r' % expected)
        time.sleep(0.05)
        for piece in sent:
            t.type(piece)
            time.sleep(0.03)
        t.expect(lambda new: re.search(rb'<fakesh \d+>', new), 'the bytes')
        return t

    with s.step('prefix twice, prefix and another key, across reads'):
        t = keys('a', ['attach'], [b'a\x02', b'\x02b', b'\x02', b'x', b'c\x02\x02d', b'\x02zef\x02qg'], 9)
        s.detach(t)
    with s.step('detach split over reads, with text before and after'):
        t = keys('a', ['attach'], [b'12'], 2)
        t.type(b'E tail\rmore\x02')
        time.sleep(0.05)
        t.type(b'dnot sent\r')
        t.finish()
    with s.step('AMBER_PREFIX=C-a'):
        t = keys('a', ['attach'], [b'\x02d', b'\x01\x01', b'\x01k', b'e'], 4, env={'AMBER_PREFIX': 'C-a'})
        s.detach(t, b'\x01')
    with s.step('other prefixes'):
        for i, (value, byte) in enumerate([('c-x', b'\x18'), ('C-X', b'\x18'), ('C-]', b'\x02'), ('C-', b'\x02'),
                                           ('x', b'\x02'), ('', b'\x02'), ('C-ab', b'\x02'), ('^a', b'\x02'),
                                           ('none', b'\x02'), ('C-1', b'\x02'), ('C-é', b'\x02'), (' C-a', b'\x02'),
                                           ('C-@', b'\x02'), ('C-_', b'\x02')]):
            label = 'p%02d %r' % (i, value)
            t = s.attach(label, ['attach', 's2'], b'[amber] attached', env={'AMBER_PREFIX': value})
            t.expect(b'<fakesh', 'the history')
            t.type(byte + b'd')
            if not until(lambda: t.process.poll() is not None, 0.6):
                for other in [b'\x18', b'\x01', b'\x00', b'\x1d', b'\x1f', b'\x02']:
                    t.type(b'\r' + other + b'd')
                    if until(lambda: t.process.poll() is not None, 0.25):
                        s.record(label + ' detached by', other.hex())
                        break
            if t.process.poll() is None:
                s.record(label + ' stayed', True)
                t.process.send_signal(signal.SIGKILL)
            t.finish()
    with s.step('--no-prefix passes everything'):
        t = keys('a', ['attach', '--no-prefix'], [b'\x02d\x02\x02'], 4, env={'AMBER_PREFIX': 'bogus'})
        t.process.send_signal(signal.SIGTERM)
        t.finish()


def screens(s):
    def run(t, command, n=None):
        t.type(command + '\r' if isinstance(command, str) else command + b'\r')
        t.expect(lambda new: re.search(rb'<fakesh \d+>\r\n', new), 'command %r' % command[:20])
        s.settle()

    with s.step('resizes'):
        t = s.attach('a', ['attach', 's2'], ATTACHED, cols=80, rows=24)
        t.expect(b'<fakesh', 'the history')
        s.settle()
    for cols, rows in [(100, 40), (7, 5), (s.rng.randint(20, 250), s.rng.randint(5, 90)), (33, 2), (44, 1), (60, 3),
                       (80, 24)]:
        with s.step('resize to %dx%d' % (cols, rows)):
            t.size(cols, rows)
            want = rows - 1 if rows >= 2 else rows
            s.wait_panes(lambda p: p['s2']['cols'] == cols and p['s2']['rows'] in (want, rows), 'the new size')
            run(t, 'Z')
            s.panes()
    with s.step('the same size again'):
        t.process.send_signal(signal.SIGWINCH)
        time.sleep(0.4)
    for i, code in enumerate(['1049', '47', '1047']):
        with s.step('a full screen program, mode ' + code):
            run(t, 'E \x1b[?%sh in' % code)
            run(t, 'E inside ' + word(s))
            t.size(70 + i, 20)
            s.wait_panes(lambda p: p['s2']['cols'] == 70 + i, 'the new size')
            s.settle(0.25)
            run(t, 'E \x1b[?%sl out' % code)
    with s.step('a program that leaves modes on'):
        run(t, 'E \x1b[?1000h\x1b[?2004h\x1b[?25l\x1b[?1049h\x1b[>1u\x1b[?1004h')
        s.detach(t)
    with s.step('no status bar'):
        t = s.attach('a', ['attach', '--no-status', 's2'], ATTACHED, cols=50, rows=12)
        t.expect(b'<fakesh', 'the history')
        s.settle()
        run(t, 'Z')
        s.panes()
        t.size(90, 30)
        s.wait_panes(lambda p: p['s2']['cols'] == 90, 'the new size')
        run(t, 'Z')
        s.detach(t)
    for cols, rows in [(10, 1), (10, 2), (1, 5), (500, 200)]:
        with s.step('attach on %dx%d' % (cols, rows)):
            t = s.attach('a', ['attach', 's2'], b'detach', cols=cols, rows=rows)
            time.sleep(0.3)
            s.settle(0.3)
            s.detach(t)
            s.panes()
    with s.step('two viewers of one pane'):
        a = s.attach('a', ['attach', 's2'], ATTACHED, cols=80, rows=24)
        a.expect(b'<fakesh', 'the history')
        s.settle()
        b = s.attach('b', ['attach', 's2'], ATTACHED, cols=66, rows=18)
        b.expect(b'<fakesh', 'the history')
        s.settle()
        a.type('E from a\r')
        a.expect(b'echo:from a', 'the echo')
        b.expect(b'echo:from a', 'the echo on the other')
        s.settle()
        s.panes()
        s.detach(a)
        s.detach(b)
    with s.step('a lot of output'):
        t = s.attach('a', ['attach', 's2'], ATTACHED)
        t.expect(b'<fakesh', 'the history')
        s.settle()
        t.type('B %d\r' % (200000 + s.rng.randrange(100000)))
        t.expect(lambda new: re.search(rb'<fakesh \d+>\r\n$', new), 'the flood', 15)
        s.detach(t)
    with s.step('a history longer than the scrollback'):
        t = s.attach('a', ['attach', 's2'], ATTACHED)
        t.expect(lambda new: re.search(rb'<fakesh \d+>\r\n', new), 'the history', 10)
        s.settle(0.3)
        s.detach(t)


def endings(s):
    def fresh(label='a', args=('attach', 's2'), **how):
        t = s.attach(label, list(args), ATTACHED, **how)
        t.expect(b'<fakesh', 'the history', 10)
        s.settle()
        return t

    with s.step('the program in the pane ends'):
        for n, code in [(1, 0), (2, 3)]:
            s.conn('c').send({'Create': {'name': 'end%d' % n, 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'shell'}})
            s.wait_panes(lambda p: 'end%d' % n in p, 'the pane')
            t = s.attach('a%d' % n, ['attach', 'end%d' % n], ATTACHED)
            t.expect(b'READY fakesh', 'the shell')
            s.settle()
            t.type('X %d\r' % code)
            t.finish()
    with s.step('the pane is killed'):
        s.conn('c').send({'Create': {'name': 'victim', 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'shell'}})
        s.wait_panes(lambda p: 'victim' in p, 'the pane')
        t = s.attach('a', ['attach', 'victim'], ATTACHED)
        t.expect(b'READY fakesh', 'the shell')
        s.settle()
        s.conn('c').send({'Kill': {'name': 'victim'}})
        t.finish()
    with s.step('the pane is renamed'):
        s.conn('c').send({'Create': {'name': 'mover', 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'shell'}})
        s.wait_panes(lambda p: 'mover' in p, 'the pane')
        t = s.attach('a', ['attach', 'mover'], ATTACHED)
        t.expect(b'READY fakesh', 'the shell')
        s.settle()
        s.conn('c').send({'Rename': {'from': 'mover', 'to': 'moved'}})
        s.wait_panes(lambda p: 'moved' in p, 'the new name')
        t.type('E old name\r')
        time.sleep(0.5)
        t.type(b'\x02d')
        t.finish()
        s.conn('c').send({'Kill': {'name': 'moved'}})
    for name in ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGQUIT', 'SIGUSR1', 'SIGKILL', 'SIGPIPE']:
        with s.step('attach gets ' + name):
            t = fresh()
            t.process.send_signal(getattr(signal, name))
            if not until(lambda: t.process.poll() is not None, 0.5):
                s.record('ignored ' + name, True)
                t.type(b'\x02d')
            t.finish()
    with s.step('attach is stopped and continued'):
        t = fresh()
        t.process.send_signal(signal.SIGSTOP)
        t.size(91, 27)
        time.sleep(0.1)
        t.process.send_signal(signal.SIGCONT)
        s.wait_panes(lambda p: p['s2']['cols'] == 91, 'the new size')
        s.settle(0.3)
        s.detach(t)
    with s.step('the terminal goes away'):
        t = fresh()
        t.open = False
        t.thread.join(1)
        os.close(t.master)
        os.close(t.slave)
        t.master = t.slave = None
        try:
            s.record('code', t.process.wait(5))
        except subprocess.TimeoutExpired:
            s.record('code', 'still running')
            t.process.kill()
        s.panes()


def nesting(s):
    for label, args, env in [('attach inside a pane', ['attach', 's2'], {'AMBER_SESSION': 'outer'}),
                             ('bare inside a pane', [], {'AMBER_SESSION': 'outer é'}),
                             ('empty AMBER_SESSION', ['attach', 's2'], {'AMBER_SESSION': ''}),
                             ('forced', ['attach', '--force', 's2'], {'AMBER_SESSION': 'outer'}),
                             ('allowed', ['attach', 's2'], {'AMBER_SESSION': 'outer', 'AMBER_ALLOW_NEST': '1'}),
                             ('allowed, empty', [], {'AMBER_SESSION': 'outer', 'AMBER_ALLOW_NEST': ''}),
                             ('inside with no prefix', ['attach', '--force', '--no-prefix', 's2'],
                              {'AMBER_SESSION': 'outer'})]:
        with s.step('nesting: ' + label):
            t = s.attach('a', args, env=env)
            if not until(lambda: t.process.poll() is not None or b'detach' in t.data, 5):
                s.current['notes'].append('timed out in ' + label)
            if t.process.poll() is None:
                t.expect(b'fakesh', 'the shell')
                s.settle()
                if '--no-prefix' in args:
                    t.process.send_signal(signal.SIGTERM)
                else:
                    t.type(b'\x02d')
            t.finish()
    with s.step('panes after that'):
        s.panes()


def pipes(s):
    for label, in_pipe, out_pipe in [('both pipes', True, True), ('stdin a pipe', True, False),
                                     ('stdout a pipe', False, True)]:
        with s.step('off a terminal: ' + label):
            t = Tty(s, 'a', ['attach', 's2'], stdin=subprocess.PIPE if in_pipe else None,
                    stdout=subprocess.PIPE if out_pipe else None)
            got = bytearray()

            def read():
                if not out_pipe:
                    return
                while True:
                    chunk = os.read(t.process.stdout.fileno(), 65536)
                    if not chunk:
                        return
                    got.extend(chunk)

            reader = threading.Thread(target=read, daemon=True)
            reader.start()
            seen = (lambda needle: until(lambda: needle in got, 6)) if out_pipe else \
                (lambda needle: t.expect(needle, repr(needle)))
            seen(b'<fakesh')
            time.sleep(0.2)
            send = (lambda data: (t.process.stdin.write(data), t.process.stdin.flush())) if in_pipe else t.type
            send(('E off a terminal %s\r' % label).encode())
            if not seen(('echo:off a terminal %s' % label).encode()):
                s.current['notes'].append('timed out: no echo off a terminal')
            s.settle(0.3)
            if in_pipe:
                send(b'\x02\x02\r\x02')
                if not until(lambda: b'?\x02' in (got if out_pipe else t.data), 4):
                    s.current['notes'].append('timed out: the literal prefix never arrived')
                t.process.stdin.close()
            else:
                send(b'\x02d')
            t.finish()
            reader.join(2)
            # Where it starts depends on how long the history is: its end is fixed.
            s.record('stdout', s.rules.blob(bytes(got)))


def agents(s):
    with s.step('an agent pane'):
        s.conn('c').send({'Create': {'name': 'agent', 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'claude'}})
        s.wait_panes(lambda p: p.get('agent', {}).get('run_state') == 'claude', 'the agent')
        s.ready('agent')  # an agent's history is not replayed: it must be out
        t = s.attach('a', ['attach', 'agent'], ATTACHED)
        s.settle(0.4)
        t.type('E hello agent\r')
        t.expect(b'<claude 1>', 'the echo')
        s.settle()
    with s.step('resize an agent pane'):
        t.size(72, 22)
        s.wait_panes(lambda p: p['agent']['cols'] == 72, 'the new size')
        t.type('Z\r')
        t.expect(b'<claude 2>', 'the size')
        s.detach(t)
        s.panes()
    with s.step('the newest is the agent'):
        t = s.attach('a', ['attach'], ATTACHED)
        s.settle(0.3)
        s.detach(t)
    with s.step('the daemon stops under a client'):
        a = s.attach('a', ['attach', 's2'], ATTACHED)
        a.expect(b'<fakesh', 'the history')
        b = s.attach('b', ['attach', 'agent'], ATTACHED)
        s.settle(0.4)
        s.record('daemon exit', s.stop(signal.SIGTERM))
        a.finish()
        b.finish()
        for name in list(s.conns):
            s.drop(name)
        s.late = []


# ---------------------------------------------------------------- top
def screen(data):
    """The lines `amber top` has drawn: it positions and clears each one."""
    lines, last = {}, None
    for part in re.split(r'(\x1b\[\d+;1H\x1b\[2K|\x1b\[\?[0-9]+[hl])', data.decode('utf-8', 'replace')):
        m = re.match(r'\x1b\[(\d+);1H', part)
        if m:
            last = int(m.group(1))
        elif part.startswith('\x1b[?'):
            last = None
        elif last is not None:
            if last == 1:
                lines = {}
            lines[last] = part
    return [lines[k] for k in sorted(lines)]


def measured(s, lines, header=True):
    """CPU, memory, pids and the machine's figures are measured."""
    out = []
    for line in lines:
        if 'cores' in line and 'memory' in line:
            line = '<machine: %s cores>' % re.search(r'of (\d+) cor', line).group(1) if header and 'cores   ' in line \
                else '<machine>'
        m = re.match(r'^([> ] )? *(\d+%|-) +([\d.]+ ?[KMGTiB]*B|-) +(\d*)  (.*)$', line)
        if m:
            mark, _, _, count, text = m.groups()
            if not text.startswith(('+ ', '- ', '  and ')):
                count = s.names('pid', count)
            line = '%s<cpu> <memory> %s  %s' % (mark or '', count, text)
        out.append(s.rules.text(line))
    return out


def top(s):
    sh, sh2 = 'amber-1-1-0-aa', 'amber-1-1-1-bb'

    def view(t, what, check=None, header=True):
        """Wait until the screen shows it, then record the screen."""
        def shows():
            lines = screen(bytes(t.data))
            return lines and (what in '\n'.join(lines) if check is None else check(lines))
        if not until(shows, 7):
            s.current['notes'].append('timed out on top waiting for %r' % (what,))
        time.sleep(0.05)
        s.record('screen', measured(s, screen(bytes(t.data)), header))

    def press(t, key):
        before = len(t.data)
        t.type(key)
        until(lambda: len(t.data) > before, 3)
        time.sleep(0.04)

    with s.step('panes for top'):
        s.start()
        for name, title in [(sh, 'worker é ' + word(s)[:6]), (sh2, None)]:
            msg = {'name': name, 'cwd': str(ROOT / 'cwd/plain'), 'kind': 'shell'}
            if title:
                msg['title'] = title
            s.conn('c').send({'Create': msg})
        s.wait_panes(lambda p: sh in p and sh2 in p, 'the panes')
        s.attach('a', ['attach', sh], ATTACHED).expect(b'fakesh', 'the shell')
        s.ttys['a'].type('S\r')
        s.ttys['a'].expect(b'spawned', 'the job')
        s.detach(s.ttys['a'])
        for name in list(s.ttys):
            s.ttys.pop(name).destroy()
        for row in s.rows():
            if row['name'] not in (sh, sh2):
                s.conn('c').send({'Kill': {'name': row['name']}})
        s.wait_panes(lambda p: set(p) == {sh, sh2}, 'only two panes')
        time.sleep(0.3)

    def table(label, data):
        text = data.decode('utf-8', 'replace').split('\n')
        head, rows = text[:2], [x for x in text[2:] if x]
        # Without a screen the panes are sorted by CPU, which is measured.
        s.record(label, [measured(s, head), sorted(measured(s, ['  ' + r for r in rows]))])

    def shape(v, key=''):
        if isinstance(v, dict):
            return {k: shape(v[k], k) for k in sorted(v)}
        if isinstance(v, list):
            if key in ('panes', 'processes'):
                return sorted((shape(x) for x in v), key=lambda x: str(x.get('name')))
            return type(v).__name__ if key == 'history' else [shape(x, key) for x in v]
        return v if key in ('name', 'kind', 'slot', 'source', 'cores', 'is_agent', 'paused', 'left_behind') \
            else type(v).__name__

    def plain(label, args, as_json=False):
        data = s.run(label, args)
        if as_json:
            try:
                report = json.loads(data)
                s.record(label + ' stdout', [shape(report), [line.split(':')[0] for line in data.decode().split('\n')
                                                             if line.startswith('  "')]])
            except ValueError:
                s.record(label + ' stdout', s.rules.blob(data))
        else:
            table(label + ' stdout', data)

    with s.step('top without a terminal'):
        plain('once', ['top', '--once'])
        plain('no flag', ['top'])
        plain('json', ['top', '--json'], True)
        s.run('both', ['top', '--once', '--json'])
        s.run('unknown flag', ['top', '--fast'])
    with s.step('top --once on a terminal', raw=False):
        t = s.attach('t', ['top', '--once'])
        t.finish()
        table('stdout', bytes(t.data).replace(b'\r\n', b'\n'))
    with s.step('top --json on a terminal', raw=False):
        t = s.attach('t', ['top', '--json'])
        t.finish()
        s.record('starts', bytes(t.data[:1]).decode('latin-1'))
    with s.step('top opens', raw=False):
        t = s.attach('t', ['top'], cols=110, rows=30)
        t.expect(b'COUNT/ID', 'the table')
        s.record('first bytes', s.rules.blob(bytes(t.data[:14])))
        s.record('raw', attrs(t.slave)[:4])
        t.expect(b'arrows move', 'the footer')
        press(t, b's')
        press(t, b's')
        view(t, '(by name)')
    with s.step('top moves and opens', raw=False):
        for key in [b'\x1b[B', b'\x1b[B', b'\x1b[A', b'k', b'k', b'j', b'\x1bOA']:
            press(t, key)
        press(t, b'\r')
        view(t, 'sleep')
        press(t, b'\x1b[<0;3;3M')
        press(t, b'\x1b[15~')
        press(t, b'\x1bOP')
        view(t, '(by name)')
    with s.step('top asks before it ends', raw=False):
        press(t, b'e')
        view(t, 'Open a pane with Enter')
        for key in [b'j', b'j']:  # the shell, then its job
            press(t, key)
        press(t, b'e')
        view(t, 'y: yes')
        press(t, b'n')
        view(t, '(by name)')
        press(t, b'E')
        view(t, 'Force end sleep')
        press(t, b'\x1b')
        view(t, '(by name)')
        press(t, b'k')
        press(t, b'e')
        view(t, 'y: yes')
        press(t, b'x')
        press(t, b'E')
        view(t, 'a: yes, with')
        press(t, b'q')
        view(t, '(by name)')
    with s.step('top in a small window', raw=False):
        for cols, rows in [(40, 30), (110, 5), (110, 3), (110, 1), (30, 8), (110, 30)]:
            before = len(t.data)
            t.size(cols, rows)
            until(lambda: len(t.data) > before, 3)
            time.sleep(0.1)
            lines = screen(bytes(t.data))
            s.record('%dx%d' % (cols, rows), measured(s, lines if cols >= 100 else lines[2:], cols >= 100))
        press(t, b'j')
        press(t, b'e')
        t.size(34, 12)
        view(t, 'a question', lambda lines: len(lines) == 12, header=False)
        t.size(110, 30)
        press(t, b'n')
        view(t, '(by name)')
    with s.step('top ends a job', raw=False):
        view(t, 'sleep')
        press(t, b'E')
        view(t, 'Force end sleep')
        press(t, b'y')
        view(t, 'Done.')
        view(t, 'job gone', lambda lines: not any('sleep' in x for x in lines))
    with s.step('top sorted the other ways', raw=False):
        for _ in range(3):
            press(t, b's')
            s.record('footer', screen(bytes(t.data))[-1])
        press(t, b's')
        view(t, '(by name)')
    with s.step('top quits', raw=False):
        before = len(t.data)
        t.type(b'q')
        t.finish()
        s.record('last bytes', s.rules.blob(bytes(t.data[-14:])))
    for label, how in [('Ctrl-C typed', b'\x03'), ('q among other keys', b'jjqee'), ('SIGTERM', signal.SIGTERM),
                       ('SIGHUP', signal.SIGHUP), ('SIGINT', signal.SIGINT), ('SIGQUIT', signal.SIGQUIT),
                       ('SIGKILL', signal.SIGKILL), ('end of input', None)]:
        with s.step('top and ' + label, raw=False):
            t = s.attach('t', ['top'])
            t.expect(b'arrows move', 'the footer')
            if isinstance(how, bytes):
                t.type(how)
            elif how is None:
                t.type(b'\x04')
                if not until(lambda: t.process.poll() is not None, 0.4):
                    s.record('stays after ^D', True)
                    t.type(b'q')
            else:
                t.process.send_signal(how)
            t.finish()
            s.record('last bytes', s.rules.blob(bytes(t.data[-14:])))
    with s.step('the daemon stops under top', raw=False):
        t = s.attach('t', ['top'])
        t.expect(b'arrows move', 'the footer')
        s.record('daemon exit', s.stop(signal.SIGTERM))
        t.finish()
        tail = bytes(t.data).split(b'\x1b[?1049l')[-1]
        s.record('after the screen', s.rules.blob(tail))
        for name in list(s.conns):
            s.drop(name)
        s.late = []


PARTS = [attaching, prefixes, screens, endings, nesting, pipes, agents, top]


def side(seed, out):
    s = Side(seed)
    s.prepare()

    def give_up():
        print('side timed out in', s.current and s.current['step'], file=sys.stderr)
        Path(out).write_text(json.dumps(s.steps))
        os._exit(3)

    threading.Timer(110, give_up).start()
    code = 1
    try:
        only = os.environ.get('PARTS')
        for part in PARTS:
            if only and part.__name__ not in only.split() + ['attaching']:
                continue
            began = time.monotonic()
            part(s)
            if os.environ.get('TIMES'):
                print('%-14s %.1f s' % (part.__name__, time.monotonic() - began), file=sys.stderr)
        code = 0
    finally:
        Path(out).write_text(json.dumps(s.steps))
        for t in s.ttys.values():
            t.process.kill()
        if s.daemon and s.daemon.poll() is None:
            s.daemon.kill()
        if code:
            import traceback
            traceback.print_exc()
        os._exit(code)


def main():
    if sys.argv[1:2] == ['--side']:
        return side(int(sys.argv[2]), sys.argv[4])
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    seed = int(sys.argv[3]) if len(sys.argv) == 4 else random.randrange(1 << 31)
    began = time.monotonic()
    runs, codes = common.run('amber-tty-session.', 'tty_session.py', sys.argv[1:3], seed,
                             ['tty_session.py', 'web_session.py', 'session.py'])
    return common.report(seed, runs, codes, began)


if __name__ == '__main__':
    sys.exit(main())
