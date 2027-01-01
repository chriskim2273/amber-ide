import os,sys,socket,time,struct
exec(open(os.path.join(os.path.dirname(os.path.abspath(__file__)),'atk_sock.py')).read().split('for n,f in [("deep_json"')[0])
def lost_wakeup():
    out=[]
    for trial in range(5):
        s=S(f"lw{trial}"); h=s.conn(); h.sendall(ctl(b'{"Attach":{"name":"stream"}}')); frame(h)
        h.sendall(ctl(b'{"SpikeStream":{"chunks":2000,"size":65536}}')); time.sleep(0.05)
        h.sendall(ctl(b'{"SpikeStream":{"chunks":7,"size":65536}}'))
        n=0; h.settimeout(3)
        try:
            while True: frame(h); n+=1
        except socket.timeout: pass
        a=n
        o=s.conn(); ping(o)    # any unrelated event
        try:
            while True: frame(h); n+=1
        except socket.timeout: pass
        out.append((a,n)); s.stop()
    return f"asked 2000 then 7: (received before any other traffic, after an unrelated ping) {out}"
def serial_streams():
    s=S("serial"); h=s.conn(); h.sendall(ctl(b'{"Attach":{"name":"stream"}}')); frame(h); h.settimeout(3)
    for i in range(500):
        h.sendall(ctl(b'{"SpikeStream":{"chunks":4,"size":65536}}'))
        try:
            for k in range(4): frame(h)
        except socket.timeout: return f"stalled at request {i}"
    return "500 serial streams ok"
def deep_value():
    out=[]
    for depth in (100,1000,100000,2000000):
        s=S(f"dv{depth}"); other=s.conn(); ping(other)
        c=s.conn(); c.sendall(ctl(b'{"Hello":'+b'['*depth+b']'*depth+b'}')); 
        c.settimeout(3)
        try: g=frame(c); r="echo" if g else "dropped"
        except Exception as e: r=type(e).__name__
        out.append((depth,r,"alive" if s.alive() else f"DIED rc={s.p.poll()}")); s.stop()
    return out
def huge_control():
    s=S("huge"); other=s.conn(60); ping(other)
    c=s.conn(60); n=16*MIB
    body=b'{"Nope":['+b'1,'*n+b'1]}'
    base=s.st("VmHWM"); c.sendall(ctl(body))
    t=time.time(); ping(other,2); 
    return f"one unknown control message of {len(body)>>20} MiB (cap 64 MiB): other ping waited {(time.time()-t)*1000:.0f} ms; VmHWM {base}->{s.st('VmHWM')} kB; VmRSS after {s.st('VmRSS')}; stop={s.stop()}"
for n,f in [("lost_wakeup",lost_wakeup),("serial_streams",serial_streams),("deep_value",deep_value),("huge_control",huge_control)]:
    attack(n,f)
