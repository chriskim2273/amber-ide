# What judges the Blood daemon

The Rust build is the oracle. The tools take any `amber` program and need
cargo, python3 and bwrap. Everything under test but `limits.sh` and `bench.py` runs inside `sandbox.sh`: its
own /tmp, the file system read-only, no network, no control groups, none of the
user's amber, agent or systemd state, and every process dies with the run.

    cargo build -p amber                               # the oracle
    ./session.py <amber A> <amber B> [seed]            # about 40 s
    ./rust-tests.sh <amber binary> [test name part]    # about 1 min after the first build
    ./limits.sh <amber binary> [amber for commands]    # about 1 min, needs systemd
    ./stress.sh <amber binary> [seed]                  # about 1 min
    ./bench.py <amber binary> [panes]                  # about 70 s
    ./faults.py [fault...]                             # about 6 min

`session.py` starts both daemons under the same paths, plays one script to each
over raw sockets (fake shell and fake agents: `fake.py`), and compares, after
every step, the frames of each connection and the state directory. A difference
prints the step, the stream or file, and a diff; exit status 1. A wait that never
came true is a "note" and fails the run too. `KEEP=<dir>` keeps both sides,
daemon logs included. The rules that may hide something are at its top: times,
pids, random ids and measured figures; order between streams; periodic events;
reports of one pane in a row; one timing-dependent supervisor line.

`rust-tests.sh` runs the tests of `crates/amber/tests` that can judge another
binary, on a changed copy of the tree (`prepare.py`). `tests.tsv` lists every
test: `as-is`, `daemon` (the copy reaches the program's daemon through
`oracle/oracle.rs`), `limits` or `no`, with the reason. A new test must be listed
first. `AMBER_CLI=<Rust amber>` lends a daemon the commands it has not ported.

`limits.sh` runs the `limits` tests: memory limits, pause, parking and the task
manager in real control groups, each daemon in a transient user unit of its own.

`stress.sh` has eight clients send random commands at once and ends the daemon at
random moments; no session may be lost and the lists must agree (`stress.py`).
`bench.py` measures; it judges nothing.

`faults.py` builds eight Rust daemons with one fault each and shows that
`session.py` fails them all. A fault whose text is gone stops it.

Not judged: a busy or short-of-memory machine, `amber web`, attach and top on a
terminal beyond what the Rust tests do, Windows and macOS.
