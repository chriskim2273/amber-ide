#!/usr/bin/env python3
"""SIGKILL a churning writer at random moments; let the other program recover.

store_kill.py <writer> <recoverer> <work directory> <kills> <seed>
"""
import collections, os, random, shutil, signal, subprocess, sys, time
writer, recoverer, work, n = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
env = {"PATH": "/usr/bin:/bin"}
random.seed(int(sys.argv[5]))
seen = collections.Counter()
for k in range(n):
    root = os.path.join(work, "state")
    shutil.rmtree(root, ignore_errors=True)
    subprocess.run([writer, "init", root], check=True, env=env)
    p = subprocess.Popen([writer, "churn", root], stdout=subprocess.PIPE, env=env)
    assert p.stdout.readline() == b"ready\n"
    time.sleep(random.uniform(0, 0.25))
    assert p.poll() is None, "writer died by itself: %s" % p.returncode
    os.kill(p.pid, signal.SIGKILL)
    p.wait()
    journal = os.path.exists(os.path.join(root, "rename.json"))
    tmps = sum(f.endswith(".tmp") for _, _, fs in os.walk(root) for f in fs)
    r = subprocess.run([recoverer, "recover", root], capture_output=True, env=env)
    if r.returncode:
        sys.exit("kill %d failed in %s:\n%s" % (k, root, r.stderr.decode()))
    seen["journal pending" if journal else "no journal"] += 1
    if tmps: seen["temp file left"] += 1
print("%d kills of %s, all recovered by %s: %s" % (n, os.path.basename(writer), os.path.basename(recoverer), dict(seen)))
