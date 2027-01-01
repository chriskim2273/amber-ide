import os, socket, struct, subprocess, time, sys, json, signal, hashlib, threading
R=os.environ['SPIKE_WORK']  # scratch directory holding the built spike binaries
MIB=1<<20
def ctl(b): return struct.pack(">I",len(b)+1)+b"\x00"+b
def data(n,p,tag=1):
    body=bytes([tag])+struct.pack(">H",len(n))+n+p
    return struct.pack(">I",len(body))+body
class S:
    def __init__(s,tag,stall=2000):
        s.d=f"{R}/s-{tag}"; s.path=s.d+"/s.sock"
        s.log=open(f"{R}/logs/sock-{tag}.log","w+b")
        s.p=subprocess.Popen([f"{R}/sock.bin",s.path],env={"SPIKE_STALL_MS":str(stall)},stderr=s.log,stdout=s.log)
        for _ in range(500):
            try:
                c=s.conn(); ping(c); c.close(); return
            except (FileNotFoundError,ConnectionRefusedError): time.sleep(0.01)
        raise SystemExit("not ready")
    def conn(s,t=10):
        c=socket.socket(socket.AF_UNIX); c.settimeout(t); c.connect(s.path); return c
    def st(s,k):
        for l in open(f"/proc/{s.p.pid}/status"):
            if l.startswith(k+":"): return int(l.split()[1])
    def cpu(s):
        f=open(f"/proc/{s.p.pid}/stat").read().rsplit(")",1)[1].split(); return (int(f[11])+int(f[12]))/os.sysconf("SC_CLK_TCK")
    def fds(s): return len(os.listdir(f"/proc/{s.p.pid}/fd"))
    def alive(s): return s.p.poll() is None
    def stop(s):
        if s.alive(): s.p.terminate()
        try: return s.p.wait(5)
        except subprocess.TimeoutExpired: s.p.kill(); return "hung"
def frame(c,buf=None):
    buf=bytearray()
    while True:
        want=4 if len(buf)<4 else 4+struct.unpack(">I",buf[:4])[0]
        if len(buf)==want and len(buf)>=4 and want>4: return bytes(buf)
        x=c.recv(min(1<<18,want-len(buf)))
        if not x: return None
        buf+=x
def ping(c,n=1):
    f=ctl(b'{"Hello":{"n":%d}}'%n); c.sendall(f); g=frame(c); assert g==f,g

def attack(name,fn):
    try: print(name,"->",fn(),flush=True)
    except Exception as e: print(name,"-> EXC",type(e).__name__,e,flush=True)

def deep_json():
    out=[]
    for depth in (200,2000,100000,3000000):
        s=S(f"deep{depth}"); other=s.conn(); ping(other)
        c=s.conn(); 
        try:
            c.sendall(ctl(b"["*depth+b"]"*depth)); time.sleep(1.5)
        except Exception: pass
        alive=s.alive()
        try: ping(other,2); ok=True
        except Exception: ok=False
        out.append(f"depth={depth}: alive={alive} other_ok={ok} rc={s.p.poll()} log={open(s.log.name,'rb').read()[-200:]!r}")
        s.stop()
    return "\n   "+"\n   ".join(out)

def big_json():
    s=S("bigjson"); other=s.conn(); ping(other)
    c=s.conn(60); body=b'{"Hello":{"a":['+b'1,'*(4*MIB)+b'1]}}'
    base=s.st("VmHWM"); t=time.time(); c.sendall(ctl(body))
    t1=time.time(); ping(other,2); lat=time.time()-t1
    return f"{len(body)>>20} MiB control json: other client's ping waited {lat*1000:.0f} ms; VmHWM {base}->{s.st('VmHWM')} kB; alive={s.alive()} stop={s.stop()}"

def midframe_queue():
    s=S("mid"); other=s.conn(); ping(other)
    c=s.conn(); c.sendall(data(b"x",b"q"*(2*MIB))+data(b"x",b"z"*100)[:50])  # 2 MiB queued, then half a frame
    t=time.time(); cpu0=s.cpu(); time.sleep(3.5); cpu=s.cpu()-cpu0
    # read what remains and see if we were dropped
    got=0; c.settimeout(1)
    try:
        while True:
            x=c.recv(1<<18)
            if not x: break
            got+=len(x)
        end="eof"
    except Exception as e: end=type(e).__name__
    ping(other,3)
    return f"client stuck mid-frame with 2 MiB queued: end={end} got={got} cpu_during_stall={cpu:.2f}s stop={s.stop()}"

def halfframe_forever():
    s=S("half"); cs=[]
    base=s.st("VmRSS")
    for i in range(8):
        c=s.conn(); c.sendall(struct.pack(">I",64*MIB)+b"\x01"+b"a"*(32*MIB)); cs.append(c)
    time.sleep(4)
    rss=s.st("VmRSS")
    r=f"8 clients each 32 MiB of an unfinished frame, idle 4 s (deadline 2 s): RSS {base}->{rss} kB, fds={s.fds()}"
    for c in cs: c.close()
    time.sleep(1)
    r+=f"; after close RSS {s.st('VmRSS')} kB VmSize {s.st('VmSize')} fds={s.fds()}"
    s.stop(); return r

def halfclose():
    s=S("hc"); out=[]
    for size in (100, 2*MIB):
        c=s.conn(); f=data(b"x",b"q"*size)
        c.sendall(f); c.shutdown(socket.SHUT_WR)
        got=0
        try:
            while True:
                x=c.recv(1<<18)
                if not x: break
                got+=len(x)
        except Exception as e: out.append(type(e).__name__)
        out.append(f"sent {len(f)} then SHUT_WR, got back {got}")
        c.close()
    # half close while the queue is full: must not spin
    c=s.conn(); c.sendall(data(b"x",b"q"*(5*MIB))); c.shutdown(socket.SHUT_WR); cpu0=s.cpu(); time.sleep(1); out.append(f"cpu in 1s after half-close with full queue {s.cpu()-cpu0:.2f}s")
    s.stop(); return "; ".join(out)

def many_clients():
    s=S("many"); cs=[]
    for i in range(900):
        c=s.conn(); cs.append(c)
    p=s.conn()
    lat=[]
    for i in range(300):
        t=time.perf_counter(); ping(p,i); lat.append(time.perf_counter()-t)
    lat.sort(); cpu0=s.cpu(); t=time.time()
    for i in range(3000): ping(p,i)
    el=time.time()-t
    r=f"900 idle clients: ping p50 {lat[150]*1e6:.0f} us p99 {lat[297]*1e6:.0f} us; 3000 pings {el:.2f}s cpu {s.cpu()-cpu0:.2f}s"
    for c in cs: c.close()
    time.sleep(0.5); ping(p); r+=f"; fds after close {s.fds()}"; s.stop(); return r

def leak():
    s=S("leak",8000); f=data(b"k",b"z"*(2*MIB)); rows=[]
    for rnd in range(5):
        for i in range(200):
            c=s.conn(); c.sendall(f); assert frame(c)==f; c.close()
        for i in range(100):
            c=s.conn(); c.sendall(f[:len(f)//2]); c.close()
        time.sleep(0.3)
        c=s.conn(); ping(c); c.close(); time.sleep(0.2)
        rows.append((s.st("VmRSS"),s.st("VmSize"),s.fds()))
    s.stop(); return f"5 rounds of 200 2MiB echoes + 100 aborts (RSS kB, VmSize kB, fds): {rows}"

def stream_churn():
    s=S("churn"); rows=[]
    h=s.conn(); h.sendall(ctl(b'{"Attach":{"name":"stream"}}')); frame(h)
    for rnd in range(6):
        for i in range(20):
            h.sendall(ctl(b'{"SpikeStream":{"chunks":4,"size":65536}}'))
            for k in range(4): assert frame(h)
            time.sleep(0.01)
        rows.append((s.st("VmRSS"),s.st("VmSize"),s.st("Threads")))
    s.stop(); return f"120 producer threads (RSS,VmSize,threads): {rows}"

def two_stream_requests():
    s=S("two"); h=s.conn(); h.sendall(ctl(b'{"Attach":{"name":"stream"}}')); frame(h)
    h.sendall(ctl(b'{"SpikeStream":{"chunks":2000,"size":65536}}'))
    h.sendall(ctl(b'{"SpikeStream":{"chunks":5,"size":65536}}')); h.sendall(ctl(b'{"SpikeStream":{"chunks":7,"size":65536}}'))
    n=0; h.settimeout(2)
    try:
        while True: 
            frame(h); n+=1
    except socket.timeout: pass
    s.stop(); return f"asked 2000+5+7 chunks in three requests, received {n}"

def start_race():
    res=[]
    for k in range(30):
        d=f"{R}/s-race"; os.makedirs(d,exist_ok=True); path=d+"/s.sock"
        ps=[subprocess.Popen([f"{R}/sock.bin",path],env={},stderr=subprocess.DEVNULL) for _ in range(5)]
        time.sleep(0.15)
        n=sum(p.poll() is None for p in ps); res.append(n)
        for p in ps:
            if p.poll() is None: p.terminate()
        for p in ps: p.wait()
    return f"live servers per round of 5 simultaneous starts: {sorted(set(res))}"

def sigterm_midstuck():
    s=S("term",60000); c=s.conn(); c.sendall(data(b"x",b"q"*(3*MIB))); time.sleep(0.2)
    t=time.time(); rc=s.stop(); return f"SIGTERM with a stuck client: rc={rc} in {time.time()-t:.2f}s, socket left={os.path.exists(s.path)}"

for n,f in [("deep_json",deep_json),("big_json",big_json),("midframe_queue",midframe_queue),("halfframe_forever",halfframe_forever),("halfclose",halfclose),("many_clients",many_clients),("leak",leak),("stream_churn",stream_churn),("three_streams",two_stream_requests),("start_race",start_race),("sigterm_stuck",sigterm_midstuck)]:
    attack(n,f)
