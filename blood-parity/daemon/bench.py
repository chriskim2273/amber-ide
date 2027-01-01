#!/usr/bin/env python3
"""bench.py <amber binary> [panes]: speed, CPU and memory of a daemon, as one
JSON line. Run it on a quiet machine, once for each binary (about 70 s). The
daemon gets a folder and socket of its own and plain shells.

Memory is [RSS kB, private dirty kB, threads, descriptors]. idle_cpu_pct is
mostly the walk through /proc for the memory labels, which a daemon with a
control group from systemd does not do. Compare release builds."""
import os,sys,socket,struct,json,subprocess,time,tempfile,shutil,signal
binp,panes=sys.argv[1],int(sys.argv[2]) if len(sys.argv)>2 else 50
root=tempfile.mkdtemp(prefix='amber-bench'); sock=root+'/s'
for d in ('home','state','cwd'): os.makedirs(root+'/'+d)
env={'HOME':root+'/home','PATH':'/usr/bin:/bin','SHELL':'/bin/dash','LANG':'C.UTF-8','XDG_RUNTIME_DIR':root,'TERM':'xterm','PS1':'$ '}
def ctl(m): b=json.dumps(m).encode(); return struct.pack('>I',len(b)+1)+b'\0'+b
def dat(n,p): n=n.encode(); return struct.pack('>I',3+len(n)+len(p))+b'\1'+struct.pack('>H',len(n))+n+p
class C:
    def __init__(s):
        s.s=socket.socket(socket.AF_UNIX); s.s.connect(sock); s.s.settimeout(60); s.b=bytearray()
    def send(s,x): s.s.sendall(x)
    def frame(s):
        while True:
            if len(s.b)>=4:
                n=struct.unpack_from('>I',s.b)[0]
                if len(s.b)>=4+n:
                    f=bytes(s.b[4:4+n]); del s.b[:4+n]; return f
            c=s.s.recv(1<<20)
            if not c: raise EOFError
            s.b+=c
    def until(s,key):
        while True:
            f=s.frame()
            if f[0]==0:
                m=json.loads(f[1:]); k=m if isinstance(m,str) else next(iter(m))
                if k=='Error': print('ERR',m)
                if k==key: return m
def stat(pid):
    f=open(f'/proc/{pid}/stat').read().rsplit(')',1)[1].split(); t=(int(f[11])+int(f[12]))/os.sysconf('SC_CLK_TCK')
    r={l.split(':')[0]:int(l.split()[1]) for l in open(f'/proc/{pid}/smaps_rollup') if l.count(':')==1 and 'kB' in l}
    return t,r['Rss'],r['Private_Dirty'],len(os.listdir(f'/proc/{pid}/task')),len(os.listdir(f'/proc/{pid}/fd'))
t0=time.monotonic()
p=subprocess.Popen([binp,'daemon','--root',root+'/state','--socket',sock],env=env,cwd=root,stdin=subprocess.DEVNULL,stdout=open(root+'/log','w'),stderr=subprocess.STDOUT)
def wait():
    while True:
        try: c=C(); c.send(ctl('ListSessions')); c.until('SessionList'); return c
        except OSError: time.sleep(.005)
out={}
try:
    c=wait(); out['start_ms']=round((time.monotonic()-t0)*1000)
    out['empty']=stat(p.pid)[1:]
    t=time.monotonic()
    for i in range(panes):
        c.send(ctl({'Create':{'name':f'amber-1-1-{i}-b','cwd':root+'/cwd','kind':'shell'}})); c.until('Created')
    out['create_ms_each']=round((time.monotonic()-t)*1000/panes,1)
    time.sleep(6); a=stat(p.pid); time.sleep(20); b=stat(p.pid)
    out['idle_cpu_pct']=round((b[0]-a[0])/20*100,2); out['with_panes']=b[1:]
    lat=[]; k=C(); n='amber-1-1-0-b'; k.send(ctl({'Attach':{'name':n}})); time.sleep(.3)
    for i in range(200):
        t=time.monotonic(); k.send(dat(n,b'#'))
        while True:
            f=k.frame()
            if f[0]==1 and b'#' in f[3+len(n):]: break
        lat.append((time.monotonic()-t)*1000); time.sleep(.02)
    lat.sort(); out['echo_ms_p50_p95']=[round(lat[100],2),round(lat[190],2)]
    k.send(dat(n,b'\x15head -c 400000000 /dev/zero | tr "\\0" x; echo; echo DO\\NE\n'))
    a=stat(p.pid)[0]; t=time.monotonic(); got=0; tail=b''
    while b'DONE' not in tail:
        f=k.frame()
        if f[0]==1: got+=len(f); tail=(tail+f[-16:])[-64:]
    dt=time.monotonic()-t; out['flood_MBps']=round(got/dt/1e6); out['flood_cpu_s']=round(stat(p.pid)[0]-a,2)
    k.s.close(); out['after_flood']=stat(p.pid)[1:]
    def churn(r):
        for i in range(r):
            x=C(); x.send(ctl('WatchSessions')); x.send(ctl({'Attach':{'name':f'amber-1-1-{i%panes}-b'}})); x.send(ctl('ListSessionsDetailed')); x.until('Sessions'); x.s.close()
            if i%10==0:
                n=f'amber-2-1-{i}-c'; c.send(ctl({'Create':{'name':n,'cwd':root+'/cwd','kind':'shell'}})); c.until('Created'); c.send(ctl({'Kill':{'name':n}}))
                c.send(ctl('ListSessions')); c.until('SessionList')
    ms=[]
    for r in range(4):
        churn(1000); time.sleep(2); ms.append(stat(p.pid)[1:])
    out['churn_rss_dirty_thr_fd']=ms
    t=time.monotonic(); p.send_signal(signal.SIGTERM); out['stop_code']=p.wait(30); out['stop_ms']=round((time.monotonic()-t)*1000)
    t0=time.monotonic(); p=subprocess.Popen([binp,'daemon','--root',root+'/state','--socket',sock],env=env,cwd=root,stdin=subprocess.DEVNULL,stdout=open(root+'/log2','w'),stderr=subprocess.STDOUT)
    c=wait(); out['restore_ms']=round((time.monotonic()-t0)*1000); c.send(ctl('ListSessions')); l=c.until('SessionList'); out['restored']=len(str(l).split('amber-'))-1
finally:
    print(json.dumps(out)); sys.stdout.flush()
    p.send_signal(signal.SIGTERM); p.wait(30); shutil.rmtree(root)
