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
    ./web_session.py <amber A> <amber B> [seed]        # about 70 s
    ./tty_session.py <amber A> <amber B> [seed]        # about 40 s
    ./web_faults.py [fault...]                         # about 10 min
    ./settings_session.py <amber A> <amber B>          # about 25 s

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
`oracle/oracle.rs`), `web` (the same, and `amber::web` too: the tests start
`<binary> web`, and wait until it answers), `limits` or `no`, with the reason. A new test must be listed
first. `AMBER_CLI=<Rust amber>` lends a daemon the commands it has not ported.

`limits.sh` runs the `limits` tests: memory limits, pause, parking and the task
manager in real control groups, each daemon in a transient user unit of its own.

`stress.sh` has eight clients send random commands at once and ends the daemon at
random moments; no session may be lost and the lists must agree (`stress.py`).
`bench.py` measures; it judges nothing.

`faults.py` builds eight Rust daemons with one fault each and shows that
`session.py` fails them all. A fault whose text is gone stops it.

`settings_session.py` starts both daemons on 29 kinds of odd settings files
(Claude's and Codex's: broken, private, linked, unreadable, ...) and compares the
files and the messages. It also fails when a file that could not be read has
changed, even if both programs did the same.

## `amber web`: web_session.py

Each side has two sandboxes that run at the same time, each with its own daemon,
its own `amber web` on port 17717, a fake router on 7719, a fake browser host,
and stubs for systemctl, journalctl, tailscale and the like that log their
arguments. Compared after every step: status line, headers and body of every
answer as sent; every WebSocket frame; what the router, the browser host, the
stubs and a Pi bridge got; the sessions the daemon lists; files and their
modes; the server's log. `PARTS="grids layouts"` plays only some parts (the
first ones of a group always run), `TIMES=1` prints durations, `KEEP=<dir>`
keeps the four sandboxes.

Order is compared where Rust fixes it. Not across sockets; and within one
socket, in separate streams: replies, the pane (backlog notice, replay, output,
exit; output joined, since chunking is timing), the link notices, and only the
last `sessions` push of a step (after waiting until it says what
`/api/sessions` says). Rules:

- Live sessions and connected clients come in hash order: those arrays are
  sorted by name and id, each element left as written.
- Telemetry (`activity`, `memory`, `memoryPressure`, `resourcePressure`,
  `memoryGuard`) is not compared frame by frame. It must not arrive on a socket
  with a pane open, except `memoryGuard`.
- `{"t":"upstream"}` and `daemon unreachable` come once per attempt to
  reconnect: each text counts once per socket and outage, and is judged at the
  end of the first step in which the daemon runs again. With a running daemon it
  is judged in its step. The server's log lines count once per step.
- A browser that is cut off in the step about borrowed grids may or may not get
  one more session list: not compared. Nor is a `snapshot-health.json.*.tmp`
  that the end of the daemon left (both daemons do).
- While the daemon restarts, replays are judged as one stream and `endOffset`
  is hidden.
- The body after a `101` is left to the WebSocket checks.
- A log line of the form `amber web: connection error: ...` keeps its text only
  for the server's own four messages.
- Of six task lists asked at once, four to six are answered: only that.

## Attach and top: tty_session.py

`amber attach`, bare `amber` and `amber top` run in real ptys whose settings
are first changed at random, so that a restore to defaults shows. Compared: the
bytes that reach the terminal, exit codes, the settings while running and
afterwards (also after each signal and a vanished terminal), pane sizes, and
the same off a terminal. `top` redraws with the clock, so its drawn lines are
read back and the screen is compared after each key; without a screen its panes
are sorted by CPU, so those rows are compared as a set.

## Placeholders

Values that differ by nature. Numbered ones are equal exactly when the values
were.

| Placeholder | Stands for |
|---|---|
| `<time>` | a unix time |
| `<pid-n>` | a process id |
| `<uuid-n>`, `<id-n>` | a conversation id, a closed-pane id |
| `<epoch-n>` | a scrollback epoch (`0` stays) |
| `<measured>` | CPU, memory, uptime, queue sizes and ages, process start times |
| `<token-n>`, `<cookie-n>`, `<router-token-n>` | the login token, a cookie, a new router token |
| `amber-clip-<random>` | the name of an uploaded image |
| `Content-Length: <as sent>` | a length that a replaced value changed; it was right |
| `(os error)`, `<os error>`, `<library error>` | numbers and texts of the system or of a Rust library |
| `<cpu> <memory>`, `<machine: N cores>` | the figures of `amber top` |
| `sha256 ..., N bytes` | a long body or output, compared by hash |

`web_faults.py` builds eight Rust programs with one fault each (missing header,
wrong close code, a size that should be refused, a lost borrowed grid, a
duplicated replay, a wrong cache header, terminal settings not restored, a wrong
exit code) and shows that these two fail them all.

Not judged: a busy or short-of-memory machine, Windows and macOS. In `amber
web`: the limits that take a minute or more to reach (the end of the login
throttle, the 30 s read timeout), memory pause events (no control groups), and
the limit on waiting replays. In `top`: a daemon too old to have the task list.
