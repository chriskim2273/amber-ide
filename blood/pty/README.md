# Vendored pty

The POSIX half of the official `pty` package of Blood 0.0.29 (`blood pkg`), copied
so that two faults could be fixed:

- the child inherited every descriptor of the daemon that lacked close-on-exec;
- nothing could kill the group of a leader that had already ended.

`pty.c` is the package's file with those fixes, the working-directory fallback of
`portable-pty`, its `SHELL` for children of a caller without one, and a few calls
amber needs (`blood_pty_*` at the end). The
line-discipline query and the package's test probe are gone. `pty.blood` is a
short rewrite of the POSIX parts amber uses. Windows is deferred.
