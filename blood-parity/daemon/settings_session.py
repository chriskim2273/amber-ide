#!/usr/bin/env python3
"""settings_session.py <amber A> <amber B>

What Amber does to the settings files of its user: ~/.claude/settings.json gets
a hook, ~/.claude.json and ~/.codex/config.toml a trusted folder. Each case
starts both daemons, each in its own sandbox, on the same odd files, opens a
Claude and a Codex pane, and compares the files (kind, mode, bytes) and the
messages. A file that could not be read must be as it was. Exit 0: no
difference and nothing lost."""
import json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import session
from session import ROOT, Side, has, output

HOME = ROOT / 'home'
FILES = {'.claude/settings.json': b'{\n  "model": "opus",\n  "z": 1, "a": [1.50, "\\u00e9"]\n}\n',
         '.claude.json': b'{"userID":"u","projects":{"/x":{"k":1}}}',
         '.codex/config.toml': b'model = "gpt"\n# mine\n[projects."/x"]\ntrust_level = "untrusted"\n'}
BROKEN = {'.claude/settings.json': b'{\n  // my note\n  "model": "opus"\n}\n', '.claude.json': b'{"a":1,}',
          '.codex/config.toml': b'model = "gpt"\n# caf\xe9\n'}


def put(name, content, mode=0o644):
    path = HOME / name
    path.write_bytes(content)
    path.chmod(mode)


def every(make):
    return lambda: [make(name, FILES[name]) for name in FILES]


def linked(target, real=True):
    def make(name, content):
        at = HOME / name
        flat = name.replace('/', '-')
        if real:
            (HOME / 'dotfiles').mkdir(exist_ok=True)
            put('dotfiles/' + flat, content, 0o600)
        at.symlink_to(target % {'up': '../' * name.count('/'), 'flat': flat, 'name': at.name})
    return make


def folder(change):
    def make():
        every(put)()
        for d in ('.claude', '.codex'):
            change(HOME / d)
    return make


def moved(d):
    d.rename(HOME / ('real' + d.name))
    d.symlink_to('real' + d.name)


def a_file(d):
    shutil.rmtree(d)
    d.write_text('not a folder')


# name: (how the files are made, whether they must stay as they were)
CASES = {
    'no files': (lambda: None, False),
    'no folders': (lambda: [(HOME / d).rmdir() for d in ('.claude', '.codex')], False),
    'empty': (every(lambda n, c: put(n, b'')), False),
    'blank': (every(lambda n, c: put(n, b' \n\t\r\n')), False),
    'broken': (lambda: [put(n, c) for n, c in BROKEN.items()], True),
    'broken, private': (lambda: [put(n, c, 0o600) for n, c in BROKEN.items()], True),
    'cut off': (every(lambda n, c: put(n, c[:17])), False),
    'byte order mark': (every(lambda n, c: put(n, b'\xef\xbb\xbf' + c)), False),
    'not text': (every(lambda n, c: put(n, c + b'\xff')), True),
    'an array': (every(lambda n, c: put(n, b'[1, 2]')), False),
    'a number': (every(lambda n, c: put(n, b'7')), False),
    'wrong inside': (lambda: [put('.claude/settings.json', b'{"hooks":{"SessionStart":{}}}'),
                              put('.claude.json', b'{"projects":[]}'), put('.codex/config.toml', b'\xff')], True),
    'duplicate keys': (every(lambda n, c: put(n, b'{"a":1,"a":2,"b":{"c":1,"c":3}}')), False),
    'symbolic link': (every(linked('%(up)sdotfiles/%(flat)s')), False),
    'link to an absolute path': (every(linked(str(HOME) + '/dotfiles/%(flat)s')), False),
    'link to nothing': (every(linked('gone-%(flat)s', real=False)), False),
    'link to itself': (every(linked('%(name)s', real=False)), False),
    'a folder in its place': (every(lambda n, c: (HOME / n).mkdir()), False),
    'not readable': (every(lambda n, c: put(n, c, 0)), True),
    'folder is a link': (folder(moved), False),
    'folder is a file': (folder(a_file), False),
    'folder is read-only': (folder(lambda d: d.chmod(0o555)), False),
}
for m in (0o400, 0o600, 0o640, 0o644, 0o664, 0o666, 0o755):
    CASES['mode %o' % m] = (every(lambda n, c, m=m: put(n, c, m)), False)


def tree():
    found = {}
    for path in sorted(HOME.rglob('*')):
        rel = str(path.relative_to(HOME))
        if not rel.startswith(('.claude', '.codex', 'dotfiles', 'real', 'gone')) or '/sessions' in rel:
            continue
        st = path.lstat()
        kind = 'link to ' + os.readlink(path) if path.is_symlink() else 'folder' if path.is_dir() else None
        if kind is None:
            if not st.st_mode & 0o400:
                path.chmod(0o400)
            kind = path.read_bytes().decode('latin-1')
        found[rel] = ['%o' % (st.st_mode & 0o7777), kind]
    return found


def one(side, label, make, untouched):
    for d in ('home', 'state', 'run'):
        for path in [ROOT / d] + list((ROOT / d).rglob('*')):
            if path.is_dir() and not path.is_symlink():
                path.chmod(0o755)
        shutil.rmtree(ROOT / d, ignore_errors=True)
    (ROOT / 'daemon.log').unlink(missing_ok=True)
    shutil.rmtree(ROOT / 'cwd', ignore_errors=True)
    side.conns = {}
    side.prepare()
    (HOME / '.claude').mkdir()
    shutil.rmtree(HOME / '.codex/sessions')
    make()
    before = {n: (HOME / n).lstat().st_mode for n in FILES if untouched}
    bytes_before = {}
    for n in before:
        if not before[n] & 0o400:
            (HOME / n).chmod(0o400)
        bytes_before[n] = (HOME / n).read_bytes()
        (HOME / n).chmod(before[n] & 0o777)
    side.start()
    notes, panes = [], {}
    for kind in ('claude', 'codex'):
        name = 'amber-1-1-0-' + kind
        conn = side.conn('c')
        conn.send({'Create': {'name': name, 'cwd': str(ROOT / 'cwd/plain'), 'kind': kind}})
        if not conn.wait(has('Created', name=name)):
            notes.append('no pane ' + kind)
        conn.send({'Attach': {'name': name}})
        # The agent is up once it has printed its first line: the files are written before that.
        if not conn.wait(lambda f: b'READY' in output(f, name) or b'\n' in output(f, name), 8):
            notes.append('no output from ' + kind)
        time.sleep(0.25)
        text = output(conn.take(), name).decode('utf-8', 'replace')
        panes[kind] = [line for line in text.replace('\r', '').split('\n') if line.startswith('amber')]
    side.stop(signal.SIGTERM)
    after = tree()
    for n in before:
        if after.get(n) != ['%o' % (before[n] & 0o7777), bytes_before[n].decode('latin-1')]:
            notes.append('LOST: %s is not as it was: %r' % (n, after.get(n)))
    log = [x for x in (ROOT / 'daemon.log').read_text().splitlines()
           if 'settings' in x or 'claude' in x or 'codex' in x]
    return {'case': label, 'files': after, 'daemon': log, 'panes': panes, 'notes': notes}


def main():
    if sys.argv[1:2] == ['--side']:
        side, runs = Side(1), []
        for label, (make, untouched) in CASES.items():
            runs.append(one(side, label, make, untouched))
            Path(sys.argv[2]).write_text(json.dumps(runs))
        return 0
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    began, work = time.monotonic(), Path(tempfile.mkdtemp(prefix='amber-settings.'))
    try:
        procs = []
        for label, binary in zip('AB', sys.argv[1:3]):
            d = work / label
            for sub in ('bin', 'fake', 'h'):
                (d / sub).mkdir(parents=True)
            shutil.copy(os.path.realpath(binary), d / 'bin/amber')
            for name in ['fakesh'] + session.AGENTS:
                shutil.copy(HERE / 'fake.py', d / 'fake' / name)
                (d / 'fake' / name).chmod(0o755)
            for f in ('session.py', 'settings_session.py'):
                shutil.copy(HERE / f, d / 'h' / f)
            procs.append(subprocess.Popen(
                [str(HERE / 'sandbox.sh'), str(d), 'timeout', '-s', 'KILL', '280', sys.executable, '-I',
                 '/tmp/amb/h/settings_session.py', '--side', '/tmp/amb/out.json'], stdin=subprocess.DEVNULL))
        codes = [p.wait() for p in procs]
        runs = [json.loads((work / x / 'out.json').read_text()) if (work / x / 'out.json').exists() else []
                for x in 'AB']
        bad = 0
        for a, b in zip(*runs):
            for key in ('files', 'daemon', 'panes', 'notes'):
                if a[key] != b[key]:
                    bad += 1
                    print('%s, %s:\n  A %s\n  B %s' % (a['case'], key, json.dumps(a[key]), json.dumps(b[key])))
            if a['notes'] and a['notes'] == b['notes']:
                bad += 1
                print('%s, both: %s' % (a['case'], a['notes']))
        complete = len(runs[0]) == len(runs[1]) == len(CASES) and not any(codes)
        print('%d of %d cases, %d differences, %.0f s: %s' % (
            min(map(len, runs)), len(CASES), bad, time.monotonic() - began,
            'same' if complete and not bad else 'DIFFERENT'))
        if os.environ.get('KEEP'):
            Path(os.environ['KEEP']).write_text(json.dumps(runs, indent=1))
        return 0 if complete and not bad else 1
    finally:
        for path in work.rglob('*'):
            if path.is_dir() and not path.is_symlink():
                path.chmod(0o755)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
