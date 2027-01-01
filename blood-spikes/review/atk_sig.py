import os,sys,time,signal,random
R=os.environ['SPIKE_WORK']  # scratch directory holding the built spike binaries
src=open(os.path.join(os.path.dirname(os.path.abspath(__file__)),'../signals/check.py')).read().split('failed = 0\n')[0]
sys.argv=['x',R+'/sig.bin',R+'/sigwork']
import shutil; shutil.rmtree(R+'/sigwork',ignore_errors=True); os.makedirs(R+'/sigwork')
exec(src)
def stats(pid):
    st={l.split(':')[0]:l.split(':')[1].strip() for l in open(f'/proc/{pid}/status')}
    return f"thr={st['Threads']} fds={len(os.listdir(f'/proc/{pid}/fd'))} rss={st['VmRSS']} vm={st['VmSize']}"
def attack(n,f):
    try: print(n,'->',f(),flush=True)
    except Exception as e: print(n,'-> EXC',e,flush=True)
    finally:
        for p in LIVE:
            if p.poll() is None:
                try: os.killpg(p.pid,signal.SIGKILL)
                except ProcessLookupError: pass
                p.wait()
        LIVE.clear()
def kind(what):
    def f():
        d=Daemon('k-'+what,interval=50)
        r,_=conn(d,'z',what)
        try:
            d.wait_for(r'^conn-reaped z trap=',timeout=15); res=[l for l in d.lines if 'z' in l and 'reaped' in l or 'result' in l]
        except Fail as e:
            time.sleep(0.5); res=[f"not reaped; rc={d.p.poll()}", d.lines[-4:]]
        alive=d.p.poll() is None
        if alive:
            d.cmd('ping q'); 
            try: d.wait_for('^pong q ',timeout=3); res.append('ping ok')
            except Fail: res.append('DEAF')
            res.append(stats(d.p.pid))
            d.sig(signal.SIGTERM)
            try: res.append(f"term rc={d.wait()}")
            except Exception as e: res.append('term hung')
        else: res.append(f"DAEMON DIED rc={d.p.returncode}")
        os.close(r); d.stop(); return res
    return f
def deadworker():
    d=Daemon('dw',interval=50); d.cmd('deadworker'); time.sleep(0.5)
    r=[stats(d.p.pid), d.lines[-3:] and [l for l in d.lines if 'snapshot' not in l][-4:]]
    d.sig(signal.SIGTERM); r.append(d.wait()); d.stop(); return r
def term_during_spawn():
    out={'rc':{},'orph':0,'n':0,'notfinal':0}
    for i in range(60):
        d=Daemon('ts',interval=20,size=64*1024)
        for k in range(100): d.cmd('spawn s%d sleep 20'%k)
        d.wait_for('^spawned s%d '%random.randrange(0,30))
        time.sleep(random.random()*0.01)
        d.sig(signal.SIGTERM)
        try: rc=d.wait(10)
        except Exception: rc='hung'
        out['rc'][rc]=out['rc'].get(rc,0)+1
        if not d.count('^snapshot-end final .*failed=0'): out['notfinal']+=1
        # children left running in the daemon's group
        left=[int(n) for n in os.listdir('/proc') if n.isdigit() and _pg(n)==d.p.pid]
        out['orph']=max(out['orph'],len(left))
        try: os.killpg(d.p.pid,signal.SIGKILL)
        except ProcessLookupError: pass
        d.stop()
    return out
def _pg(n):
    try: return int(open(f'/proc/{n}/stat','rb').read().rsplit(b')',1)[1].split()[2])
    except OSError: return -1
def term_early():
    res={}
    for i in range(200):
        import subprocess
        dd=f"{R}/sigwork/early"; os.makedirs(dd,exist_ok=True)
        if not os.path.exists(dd+'/cmd'): os.mkfifo(dd+'/cmd')
        p=subprocess.Popen([BIN,'daemon',dd,'20','64','0'],stderr=subprocess.DEVNULL,start_new_session=True)
        time.sleep(i/200*0.02); p.terminate()
        try: rc=p.wait(5)
        except Exception: rc='hung'; p.kill(); p.wait()
        res[rc]=res.get(rc,0)+1
    return res
def soak():
    d=Daemon('soak',interval=20)
    rows=[]
    for rnd in range(5):
        for i in range(1000):
            d.cmd('spawn a%d-%d true'%(rnd,i))
            if i%50==49: d.wait_for('^reaped a%d-%d '%(rnd,i),timeout=20)
        for i in range(200):
            r,p=conn(d,'c%d-%d'%(rnd,i),'ok'); d.wait_for('^conn-reaped c%d-%d '%(rnd,i)); os.close(r); os.unlink(p)
        time.sleep(0.3); rows.append(stats(d.p.pid))
    d.sig(signal.SIGTERM); d.wait(); d.stop(); return rows
def sup_storm():
    # death announced with SIGURG while suspend/resume signals race it
    s=Sup('storm'); bad=0; n=400
    for i in range(n):
        pid=s.current(); until(lambda: alive(pid),'child'); m=s.mark()
        s.sig(signal.SIGURG); os.kill(pid,signal.SIGTERM)
        g=s.wait_for(r'^child-ended (\S+) class=(\S+)',start=m); bad+=g.group(2)!='ended'
        s.wait_for(r'^child pid=',start=m)
    r=f"{bad}/{n} announced deaths not classified 'ended'; {stats(s.p.pid)}"
    # orphaned child if the supervisor itself is killed or hung up
    c=s.current(); s.sig(signal.SIGHUP); s.p.wait(5); time.sleep(0.2)
    r+=f"; after SIGHUP child alive={alive(c)}"
    if alive(c): os.kill(c,9)
    s.stop(); return r
for n,f in [(k,kind(k)) for k in ('forktrap','stack','oom','div','assert')]+[('soak',soak),('sup_storm',sup_storm)]:
    attack(n,f)
