#!/usr/bin/env python3
"""stress.py <seed> <seconds>: eight clients send random commands about ten panes
at once (create, kill, rename, suspend, resume, reopen, snapshot, input ...).
Then the daemon is ended twelve times at a random moment, by SIGTERM or SIGKILL,
while they go on. stress.sh runs it inside sandbox.sh.

It fails if the daemon dies, hangs, drops a client, lists other sessions than it
stores, gives a slot twice, has a child without a session, or has other sessions
after a restart. Not a failure, as both daemons do it: a temporary file of a hook
that was killed while writing, and the conversation id of a pane that was being
created when the daemon was killed."""
import json, random, signal, sys, threading, time
from pathlib import Path
sys.path.insert(0, '/tmp/amb/harness')
import session as S

NAMES = ['amber-1-1-%d-%s' % (i, c) for i, c in enumerate('abcdefghij')]
KINDS = ['shell', 'shell', 'claude', 'codex', 'pi', 'grok']
problems = []


def step(r, c):
    a, b = r.choice(NAMES), r.choice(NAMES)
    op = r.randrange(18)
    if op == 14:
        c.input(a, r.choice([b'exit\n', b'E hi\n', b'B 20000\n']))
    elif op == 16:
        c.send('ListClosedSessions')
        time.sleep(.01)
        for body in S.controls(c.take(), 'ClosedSessions'):
            for row in body.get('sessions', [])[:1]:
                c.send({'ReopenClosedSession': {'id': row['id'], 'name': b}})
    else:
        c.send({'Create': {'name': a, 'cwd': str(S.ROOT / 'cwd/plain'), 'kind': r.choice(KINDS)}} if op < 4 else
               {'Kill': {'name': a}} if op < 6 else
               {'Rename': {'from': a, 'to': b}} if op < 8 else
               {'Suspend': {'name': a}} if op == 8 else
               {'Resume': {'name': a}} if op == 9 else
               'Snapshot' if op == 10 else
               {'SetTitle': {'name': a, 'title': r.choice([None, 't%d' % r.randrange(99)])}} if op == 11 else
               {'SetProtected': {'name': a, 'protected': r.random() < .5}} if op == 12 else
               {'Attach': {'name': a, 'raw_client': False}} if op == 13 else
               {'Resize': {'name': a, 'cols': r.randrange(1, 300), 'rows': r.randrange(1, 90)}} if op == 15 else
               'ListSessionsDetailed')
    time.sleep(r.choice([0, 0, .002, .01, .05]))
    c.take()


def worker(n, seed, done, down):
    """`down` is set while the daemon is away on purpose."""
    r = random.Random(seed * 100 + n)
    c = None
    while not done.is_set():
        if c is None or c.closed:
            if c is not None and not down.is_set():
                time.sleep(.3)  # the daemon may just be going down
                if not down.is_set():
                    problems.append('client %d was dropped' % n)
            c = None
            if down.is_set():
                time.sleep(.02)
                continue
            try:
                c = S.Conn('w%d' % n)
            except OSError:
                time.sleep(.02)
                continue
        step(r, c)
    if c is None or c.closed:
        c = S.Conn('w%d' % n)
    c.send({'DumpBacklog': {'name': 'last%d' % n}})
    if not c.wait(lambda f: any('last%d' % n in e['msg'] for e in S.controls(f, 'Error')), 60):
        problems.append('client %d got no answer to its last request' % n)
    c.close()


def listing():
    c = S.Conn('l')
    c.send('ListSessionsDetailed')
    c.wait(lambda f: S.controls(f, 'Sessions'), 10)
    found = S.controls(c.take(), 'Sessions')
    c.close()
    return found[0]['sessions'] if found else []


def stored():
    return sorted(json.loads(p.read_text())['name'] for p in (S.ROOT / 'state/sessions').glob('*.json'))


def children(pid):
    found = 0
    for p in Path('/proc').iterdir():
        try:
            found += p.name.isdigit() and int((p / 'stat').read_text().rsplit(')', 1)[1].split()[1]) == pid
        except (OSError, IndexError):
            pass
    return found


def check(s, when):
    live = listing()
    slots = [x['slot'] for x in live]
    if s.daemon.poll() is not None:
        problems.append('%s: the daemon ended with %s' % (when, s.daemon.returncode))
    if sorted(x['name'] for x in live) != stored():
        problems.append('%s: lists %s, stores %s' % (when, sorted(x['name'] for x in live), stored()))
    if len(set(slots)) != len(slots):
        problems.append('%s: slots %s' % (when, slots))
    if children(s.daemon.pid) != len(live):
        problems.append('%s: %d children for %d sessions' % (when, children(s.daemon.pid), len(live)))
    if (S.ROOT / 'state/rename.json').exists():
        problems.append(when + ': rename.json left')
    return sorted((x['name'], x['slot'], x['kind'], x.get('title')) for x in live)


def main(seed, seconds):
    s = S.Side(seed)
    s.prepare()
    s.start()
    rng, done, down = random.Random(seed), threading.Event(), threading.Event()
    crowd = [threading.Thread(target=worker, args=(n, seed, done, down), daemon=True) for n in range(8)]
    for t in crowd:
        t.start()
    time.sleep(seconds)
    for _ in range(12):
        time.sleep(rng.uniform(.5, 2))
        how = rng.choice([signal.SIGTERM, signal.SIGKILL])
        down.set()
        code = s.stop(how)
        if code != (0 if how == signal.SIGTERM else -signal.SIGKILL):
            problems.append('%s: %s' % (how.name, code))
        kept = set(stored())
        journal = S.ROOT / 'state/rename.json'
        if journal.exists():  # the restart finishes this rename
            kept.discard(json.loads(journal.read_text())['from'])
        s.start()
        lost = kept - set(x['name'] for x in listing())
        if lost:
            problems.append('lost after %s: %s' % (how.name, lost))
        down.clear()
    done.set()
    for t in crowd:
        t.join(70)
    time.sleep(4)  # ended panes are reaped with the snapshot timer
    before = check(s, 'after the load')
    s.stop(signal.SIGTERM)
    s.start()
    time.sleep(2)
    after = check(s, 'after a restart')
    if before != after:
        problems.append('a restart changed %s to %s' % (before, after))
    s.stop(signal.SIGTERM)
    for p in problems:
        print('  ' + p[:600])
    print('stress, seed %d: %s' % (seed, '%d problems' % len(problems) if problems else 'no problems'))
    sys.exit(bool(problems))


main(int(sys.argv[1]), int(sys.argv[2]))
