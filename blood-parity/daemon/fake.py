#!/usr/bin/python3 -IS
"""The fake shell and the fake agents of session.py, picked by the file name."""
import ctypes, json, os, subprocess, sys, termios, tty, uuid

NAME = os.path.basename(sys.argv[0])
HOME = os.environ.get('HOME', '/')


def out(data):
    view = memoryview(data)
    while view:
        view = view[os.write(1, view):]


def say(text):
    out(text.encode('utf-8', 'surrogateescape') + b'\r\n')


def read_byte():
    b = os.read(0, 1)
    if not b:
        sys.exit(0)
    return b


def hook(payload, command=None):
    argv = command or [os.path.join(os.path.dirname(HOME), 'bin', 'amber'), 'hook']
    r = subprocess.run(argv, input=json.dumps(payload).encode(), timeout=8,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if r.returncode:
        say('hook failed %d' % r.returncode)


def option(*names):
    for i, arg in enumerate(sys.argv[1:-1], 1):
        if arg in names:
            return sys.argv[i + 1]
    return None


def record():
    """Report a conversation the way this agent's hook does."""
    session = os.environ.get('AMBER_SESSION', '?')
    ident = str(uuid.uuid5(uuid.NAMESPACE_URL, NAME + ':' + session))
    base = {'cwd': os.getcwd()}
    if NAME == 'claude':
        command = None
        if option('--settings'):
            with open(option('--settings')) as f:
                command = ['/bin/sh', '-c', json.load(f)['hooks']['SessionStart'][0]['hooks'][0]['command']]
        hook(dict(base, session_id=option('--resume') or ident), command)
    elif NAME == 'codex':
        with open(os.path.join(HOME, '.codex', 'hooks.json')) as f:
            command = ['/bin/sh', '-c', json.load(f)['hooks']['SessionStart'][0]['hooks'][0]['command']]
        resumed = sys.argv[-1] if sys.argv[1:2] == ['resume'] else None
        hook(dict(base, session_id=resumed or ident), command)
    elif NAME == 'opencode':
        hook(dict(base, session_id=option('-s') or 'ses_' + ident.replace('-', '')))
    elif NAME == 'pi':
        path = option('--session')
        if not path or not os.path.exists(path):
            path = os.path.join(HOME, 'pi-%s.jsonl' % session)
            if not os.path.exists(path):
                with open(path, 'w') as f:
                    f.write(json.dumps({'type': 'session', 'id': ident, 'cwd': os.getcwd()}) + '\n')
        with open(path) as f:
            sid = json.loads(f.readline())['id']
        hook(dict(base, event='start', agent_kind='pi', session_id=sid, session_file=path, pid=os.getpid()))


def run():
    if NAME == 'hermes' and sys.argv[1:2] == ['plugins']:
        return  # the daemon enabling its plugin
    if NAME == 'pi':
        ctypes.CDLL(None).prctl(15, b'pi', 0, 0, 0)
    old = None
    if os.isatty(0):
        old = termios.tcgetattr(0)
        tty.setraw(0, termios.TCSANOW)
    if NAME != 'fakesh':
        record()
    say('READY %s %s' % (NAME, ' '.join(sys.argv[1:])))
    count = 0
    line = b''
    while True:
        b = read_byte()
        if b not in (b'\n', b'\r'):
            line += b
            continue
        cmd, _, arg = line.decode('utf-8', 'surrogateescape').partition(' ')
        line = b''
        count += 1
        if cmd == 'E':
            say('echo:' + arg)
        elif cmd == 'A':
            out(bytes(range(256)))
            say('')
        elif cmd == 'B':
            out(bytes(33 + (i * 7 + i // 251) % 90 for i in range(int(arg))))
            say('')
        elif cmd == 'H':
            got = b''
            while len(got) < int(arg):
                got += read_byte()
            say(got.hex())
        elif cmd == 'Z':
            say('size %d %d' % tuple(reversed(os.get_terminal_size(0))))
        elif cmd == 'C':
            os.chdir(arg)
            say('in ' + os.getcwd())
        elif cmd == 'S':
            subprocess.Popen(['sleep', '300'])
            say('spawned')
        elif cmd == 'V':
            say(' '.join('%s=%s' % (k, os.environ.get(k, '-')) for k in arg.split()))
        elif cmd == 'X':
            if old:
                termios.tcsetattr(0, termios.TCSANOW, old)
            sys.exit(int(arg))
        else:
            say('?' + cmd)
        say('<%s %d>' % (NAME, count))


if __name__ == '__main__':
    # Asked as a login shell for PATH or for where an agent lives.
    flags = [a for a in sys.argv[1:] if a.startswith('-') and 'c' in a[1:] and not a.startswith('--')]
    if NAME == 'fakesh' and flags:
        os.environ['PATH'] = os.path.dirname(os.path.abspath(sys.argv[0])) + ':/usr/bin:/bin'
        os.execv('/bin/sh', ['sh', '-c', sys.argv[-1]])
    run()
