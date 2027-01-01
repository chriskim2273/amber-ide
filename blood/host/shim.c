// The C side of host.blood: the trap boundary and the few calls that need C.
// Blood compiles this file into the static library and into test binaries
// (package.blood, ffi c_sources). The C `main` is main.c.
//
// A trap unwinds only as far as the nearest @export (or, uncontained, the
// thread), and it is reported to C as "the export returned 0". Both exports
// below therefore return 1 + their value.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int32_t amber_work(uint64_t job);
uint64_t amber_join_thread(uint64_t thread);

// Weak: only library builds of the Blood runtime have these. In a `blood test`
// executable a trap is not contained at all, so they are never needed there.
__attribute__((weak)) int32_t blood_last_trap_code(void);
__attribute__((weak)) const char *blood_last_trap_msg(void);

static void say(const char *line, size_t len) {
    while (len > 0) {
        ssize_t n = write(2, line, len);
        if (n <= 0) return;
        line += n;
        len -= (size_t)n;
    }
}

// Call right after the export returned 0, on the same thread: the record is
// thread-local. Returns the trap code, never 0.
static uint32_t report(const uint8_t *name, size_t len) {
    uint32_t code = blood_last_trap_code ? (uint32_t)blood_last_trap_code() : 0;
    const char *msg = blood_last_trap_msg ? blood_last_trap_msg() : NULL;
    if (len > 100) len = 100;
    char line[1024];
    int n = snprintf(line, sizeof line, "amber: worker '%.*s' trapped: code %u: %s\n",
                     (int)len, (const char *)name, code, msg ? msg : "");
    if (n > 0) say(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
    return code ? code : 255;
}

// Runs the job on this thread. This is where a trap is normally caught: on the
// thread that trapped, so the message still names the function, file and line.
uint32_t amber_contain(uint64_t job, const uint8_t *name, size_t len, uint32_t *status) {
    int32_t r = amber_work(job);
    if (r == 0) return report(name, len);
    *status = (uint32_t)(r - 1);
    return 0;
}

// The backstop: a trap outside amber_work is re-raised by the join, without its
// source location. The join also frees the thread's stack, trapped or not.
uint32_t amber_join(uint64_t thread, const uint8_t *name, size_t len, uint64_t *result) {
    uint64_t r = amber_join_thread(thread);
    if (r == 0) return report(name, len);
    *result = r - 1;
    return 0;
}

// No retry on EINTR: on Linux the descriptor is gone either way.
void amber_close(int32_t fd) { close(fd); }

// _exit, not abort(): no core dump with scrollback and tokens in it, and no
// exit handlers that could need the poisoned lock. 101 is the code a trap in a
// Blood executable exits with; systemd's Restart=on-failure restarts on it.
void amber_die(const uint8_t *reason, size_t len) {
    say("amber: fatal: ", 14);
    say((const char *)reason, len);
    say("\n", 1);
    _exit(101);
}

// As Rust's process::exit: nothing is joined or released, and no exit handler
// runs beside threads that are still working.
void amber_exit(int32_t code) { _exit(code); }
