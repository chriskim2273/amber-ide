#!/usr/bin/env python3
"""check.py <amber binary>: what `blood test` can't do with the daemon, on the
built program. Run it inside blood-parity/daemon/sandbox.sh (check.sh does)."""
import json, os, pwd, shutil, signal, socket, struct, subprocess, sys, threading, time
from pathlib import Path

ROOT = Path('/tmp/amb/check')
SOCK = str(ROOT / 'd.sock')
STATE = ROOT / 'state'
failed = []


def ok(cond, what):
    print(('  ok   ' if cond else '  FAIL ') + what, flush=True)
    if not cond:
        failed.append(what)


def start(binary, unset=(), **more):
    env = dict(os.environ, HOME=str(ROOT / 'home'), SHELL='/bin/sh')
    env.update(more)
    for name in unset:
        del env[name]
    log = open(ROOT / 'daemon.log', 'ab')
    p = subprocess.Popen([binary, 'daemon', '--root', str(STATE), '--socket', SOCK], env=env,
                         stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    until = time.monotonic() + 20
    while time.monotonic() < until:
        assert p.poll() is None, 'the daemon ended at start'
        try:
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(SOCK)
            return p
        except OSError:
            time.sleep(0.05)
    raise AssertionError('no socket')


def stop(p):
    p.send_signal(signal.SIGTERM)
    return p.wait(timeout=20)


def send(s, msg):
    body = json.dumps(msg).encode()
    s.sendall(struct.pack('>IB', len(body) + 1, 0) + body)


def data_frame(name, data):
    body = struct.pack('>BH', 1, len(name)) + name.encode() + data
    return struct.pack('>I', len(body)) + body


def reply(s, *kinds):
    """The next control message of one of `kinds` (or Error)."""
    s.settimeout(20)
    buf = b''
    while True:
        while len(buf) >= 4 and len(buf) >= 4 + struct.unpack_from('>I', buf)[0]:
            size = struct.unpack_from('>I', buf)[0]
            body, buf = buf[4:4 + size], buf[4 + size:]
            if body[0] == 0:
                msg = json.loads(body[1:])
                kind = msg if isinstance(msg, str) else next(iter(msg))
                if kind in kinds or kind == 'Error':
                    return kind, msg if isinstance(msg, str) else msg[kind]
        chunk = s.recv(65536)
        assert chunk, 'closed'
        buf += chunk


def connect():
    s = socket.socket(socket.AF_UNIX)
    s.connect(SOCK)
    return s


def ask(msg, *kinds):
    with connect() as s:
        send(s, msg)
        return reply(s, *kinds)


def sessions():
    kind, body = ask('ListSessionsDetailed', 'Sessions')
    assert kind == 'Sessions', body
    return body['sessions']


def create(name):
    return ask({'Create': {'name': name, 'cwd': '/tmp/amb/check', 'kind': 'shell'}}, 'Created')


def fresh():
    shutil.rmtree(ROOT, ignore_errors=True)
    (ROOT / 'home').mkdir(parents=True)
    STATE.mkdir()


# Rust: restore_accounts_for_panicked_worker
def panicked_restore_worker(binary):
    print('restore_accounts_for_panicked_worker')
    fresh()
    names = ['panic-a', 'panic-b', 'panic-c']
    p = start(binary)
    for name in names:
        create(name)
    p.kill()  # a clean stop would leave a marker, and then no crash report
    p.wait(timeout=20)
    (STATE / '.panic-restore').write_text('')
    p = start(binary)
    live = [s['name'] for s in sessions()]
    lost = [n for n in names if n not in live]
    ok(len(live) == len(set(live)), 'no session twice: %s' % live)
    ok(len(live) + len(lost) == len(names), 'every session accounted for')
    ok(bool(lost), 'the trapped worker\'s sessions are lost: %s' % lost)
    report = STATE / 'last-crash-report.json'
    text = report.read_text() if report.exists() else ''
    ok(bool(lost) and all(n in text for n in lost), 'and reported')
    ok(p.poll() is None, 'the daemon is still running')
    stop(p)


# Rust: concurrent_creates_get_unique_slots_without_persisted_reservations
def concurrent_creates(binary, rounds=20, clients=8):
    print('concurrent_creates_get_unique_slots_without_persisted_reservations')
    fresh()
    p = start(binary)
    worst = None
    for round_ in range(rounds):
        names = ['c%d-%d' % (round_, i) for i in range(clients)]
        socks = [connect() for _ in names]
        barrier = threading.Barrier(clients)
        got = {}

        def one(name, s):
            barrier.wait(timeout=20)
            send(s, {'Create': {'name': name, 'cwd': '/tmp/amb/check', 'kind': 'shell'}})
            got[name] = reply(s, 'Created')[0]

        threads = [threading.Thread(target=one, args=(n, s)) for n, s in zip(names, socks)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
        slots = [s['slot'] for s in sessions()]
        if not (len(slots) == clients and len(set(slots)) == clients and 0 not in slots
                and list(got.values()).count('Created') == clients):
            worst = (round_, sorted(slots), got)
        for name, s in zip(names, socks):
            s.close()
            send_kill = connect()
            send(send_kill, {'Kill': {'name': name}})
            send_kill.close()
        until = time.monotonic() + 20
        while sessions() and time.monotonic() < until:
            time.sleep(0.02)
    ok(worst is None, '%d rounds of %d creates at once get distinct slots %s' % (rounds, clients, worst or ''))
    stop(p)


# Rust: portable-pty gives every child a SHELL
def shell_when_the_daemon_has_none(binary):
    print('shell_when_the_daemon_has_none')
    fresh()
    p = start(binary, unset=('SHELL',))
    create('noshell')
    with connect() as s:
        send(s, {'Attach': {'name': 'noshell', 'raw_client': False}})
        s.sendall(data_frame('noshell', b'printf "[%s]\\n" "$SHELL" > shell.txt\n'))
        out = ROOT / 'shell.txt'
        until = time.monotonic() + 20
        while not (out.exists() and out.read_text().endswith('\n')) and time.monotonic() < until:
            time.sleep(0.02)
    got = out.read_text().strip() if out.exists() else None
    login = pwd.getpwuid(os.getuid()).pw_shell
    want = login if os.access(login, os.X_OK) else '/bin/sh'
    ok(got == '[%s]' % want, 'the pane has the login shell in SHELL: %s' % got)
    stop(p)


# Rust: std::process::Command starts the login shell with no signal blocked.
def login_shell_signal_mask(binary):
    print('login_shell_children_have_no_blocked_signal')
    fresh()
    seen = ROOT / 'masks'
    stub = ROOT / 'shell'
    # bash: dash empties the mask itself.
    stub.write_text('#!/bin/bash\ncase "$1" in -*c) grep SigBlk /proc/self/status >> %s ;; esac\n'
                    'exec /bin/bash "$@"\n' % seen)
    stub.chmod(0o755)
    env = dict(os.environ, HOME=str(ROOT / 'home'), SHELL=str(stub))
    # INT, QUIT, TERM, USR1, USR2, URG: what host/main.c blocks in either mode.
    ours = sum(1 << (n - 1) for n in (signal.SIGINT, signal.SIGQUIT, signal.SIGTERM,
                                      signal.SIGUSR1, signal.SIGUSR2, signal.SIGURG))

    def blocked():
        lines = seen.read_text().split('\n') if seen.exists() else []
        seen.unlink(missing_ok=True)
        return [int(line.split()[1], 16) & ours for line in lines if line]

    p = start(binary, SHELL=str(stub))
    create('mask')
    masks = blocked()
    ok(bool(masks) and not any(masks), 'daemon: %s' % [hex(m) for m in masks])
    stop(p)
    # `amber run` asks where its agent is; with no agent it becomes the shell.
    subprocess.run([binary, 'run', 'mask-run', '--kind', 'pi'], env=dict(env, AMBER_STATE_DIR=str(STATE)),
                   stdin=subprocess.DEVNULL, capture_output=True, timeout=30, cwd=str(ROOT))
    masks = blocked()
    ok(bool(masks) and not any(masks), 'amber run: %s' % [hex(m) for m in masks])


# Rust's TerminalInterruptGuard is inherited by what `amber run` starts before
# the agent; the agent and the fallback shell get SIGINT back.
def hermes_enable_ignores_interrupts(binary):
    print('hermes_plugin_enable_runs_with_interrupts_ignored')
    fresh()
    seen = ROOT / 'ignored'
    # grep reads its own status: bash would add dispositions of its own.
    hermes = ROOT / 'hermes'
    hermes.write_text('#!/bin/bash\necho "$1" >> %s\nexec grep SigIgn /proc/self/status >> %s\n' % (seen, seen))
    hermes.chmod(0o755)
    stub = ROOT / 'shell'
    stub.write_text('#!/bin/bash\ncase "$1" in -*c) echo __amber_answer__; echo %s ;; '
                    '*) echo shell >> %s; exec grep SigIgn /proc/self/status >> %s ;; esac\n' % (hermes, seen, seen))
    stub.chmod(0o755)
    env = dict(os.environ, HOME=str(ROOT / 'home'), SHELL=str(stub), AMBER_STATE_DIR=str(STATE))
    subprocess.run([binary, 'run', 'int-run', '--kind', 'hermes'], env=env, stdin=subprocess.DEVNULL,
                   capture_output=True, timeout=30, cwd=str(ROOT))
    words = seen.read_text().split()
    got = {what: int(mask, 16) & 6 for what, _, mask in zip(words[::3], words[1::3], words[2::3])}
    ok(got.get('plugins') == 6, 'plugins enable ignores INT and QUIT: %s' % got)
    ok(got.get('--yolo', 2) & 2 == 0, 'the agent gets INT back: %s' % got)
    ok(got.get('shell', 2) & 2 == 0, 'so does the shell: %s' % got)


def main():
    binary = os.path.abspath(sys.argv[1])
    panicked_restore_worker(binary)
    concurrent_creates(binary)
    shell_when_the_daemon_has_none(binary)
    login_shell_signal_mask(binary)
    hermes_enable_ignores_interrupts(binary)
    shutil.rmtree(ROOT, ignore_errors=True)
    print('check.py: %s' % ('%d FAILED' % len(failed) if failed else 'all passed'))
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    main()
