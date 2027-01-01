# normalise.py STRACE SVC: the program's writes below SVC, in order.
import re
import sys

trace, svc = sys.argv[1], sys.argv[2]
pending = {}
for raw in open(trace, errors="replace"):
    pid, line = raw.rstrip("\n").split(None, 1)
    if line.endswith("<unfinished ...>"):
        pending[pid] = line[: -len("<unfinished ...>")]
        continue
    if line.startswith("<..."):
        line = pending.pop(pid, "") + line.split("resumed>", 1)[1]
    if "/STEP/" in line:
        print("STEP " + re.search(r"/STEP/([^\"]*)", line).group(1))
        continue
    if svc not in line:
        continue
    line = line.replace(svc, "SVC")
    name = line.split("(", 1)[0]
    failed = re.search(r"= -1 (\w+)", line)
    result = " " + failed.group(1) if failed else ""
    path = re.search(r'"(SVC[^"]*)"', line)
    if name in ("mkdir", "mkdirat"):
        print(f"mkdir {path.group(1)}{result}")
    elif name == "rmdir" or (name == "unlinkat" and "AT_REMOVEDIR" in line):
        print(f"rmdir {path.group(1)}{result}")
    elif name == "openat" and ("O_WRONLY" in line or "O_RDWR" in line):
        flags = sorted(set(re.findall(r"O_[A-Z]+", line)) - {"O_CLOEXEC", "O_LARGEFILE"})
        print(f"open {path.group(1)} {'|'.join(flags)}{result}")
    elif name == "write":
        target = re.search(r"write\(\d+<(SVC[^>]*)>, (\"[^\"]*\")", line)
        if target:
            value = target.group(2)
            if target.group(1).endswith("cgroup.procs"):
                value = re.sub(r"\d{2,}", "PID", value)
            print(f"write {target.group(1)} {value}{result}")
    elif name == "setxattr":
        args = re.search(r'"(SVC[^"]*)", "([^"]*)", "([^"]*)"', line)
        print(f"setxattr {args.group(1)} {args.group(2)}={args.group(3)}{result}")
