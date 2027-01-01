# Phase 1 review: attacks on the four spikes

Written by the reviewer, not by the authors of the spikes. The scripts are kept
as evidence and as a start for real tests of the port; they are not run by CI.

- `pty-poll/`: the design the port should use. N ptys on one thread with
  `std.sys.Poll`, non-blocking masters and `write(2)`. `blood run -- 600`.
- `atk_sock.py`, `atk_sock2.py`: half frames, huge and deep JSON, half-closed
  peers, streams in sequence. They found the stranded-request bug in
  `../socket/server.blood`.
- `atk_sig.py`: traps of several kinds, SIGTERM floods, poisoned lock.
- `gen.py`: generates large synthetic programs for the build-time numbers.

The Python scripts need `SPIKE_WORK`, a scratch directory with the built
binaries (`sock.bin`, `sig.bin`) and a `logs` directory.
