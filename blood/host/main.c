// The process entry. The daemon is a Blood static library under this main
// because a trap on any thread of a plain Blood executable ends the process.
// build.sh compiles and links it.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// Both return 1 + the exit status; 0 means the call itself trapped.
int32_t amber_main(const uint8_t *args, size_t len);
#ifdef AMBER_SELFTEST
int32_t amber_selftest(const uint8_t *args, size_t len);
#endif
void amber_tty_restore(void);
int32_t blood_last_trap_code(void);
const char *blood_last_trap_msg(void);

// A closed 0, 1 or 2 would be handed to the next open(), and a trap report
// would then be written into that file.
static void open_std_fds(void) {
    for (int fd = 0; fd < 3; fd++) {
        if (fcntl(fd, F_GETFD) < 0 && errno == EBADF && open("/dev/null", O_RDWR) != fd) _exit(101);
    }
}

static void ignore_by_handler(int sig) { (void)sig; }

// Blood's std starts a process with posix_spawnp, which hands the child the
// caller's signal mask; Rust's Command gives it an empty one. build.sh links
// with --wrap so that every such child gets the empty one.
typedef int spawnp_fn(pid_t *, const char *, const posix_spawn_file_actions_t *, const posix_spawnattr_t *,
                      char *const[], char *const[]);
spawnp_fn __real_posix_spawnp, __wrap_posix_spawnp;
int __wrap_posix_spawnp(pid_t *pid, const char *file, const posix_spawn_file_actions_t *actions,
                        const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    posix_spawnattr_t own;
    short flags = 0;
    sigset_t none;
    sigemptyset(&none);
    int error = 0;
    // Both glibc and musl keep the attributes in the struct, so a copy will do.
    if (attr) own = *attr;
    else error = posix_spawnattr_init(&own);
    if (!error) error = posix_spawnattr_getflags(&own, &flags);
    if (!error) error = posix_spawnattr_setflags(&own, (short)(flags | POSIX_SPAWN_SETSIGMASK));
    if (!error) error = posix_spawnattr_setsigmask(&own, &none);
    return error ? error : __real_posix_spawnp(pid, file, actions, &own, argv, envp);
}

// Before the first thread, so that every thread inherits the mask and a signal
// can only be taken from a signalfd. A child inherits the mask too: whoever
// forks one must give it an empty mask (the wrapper above does it for std).
static void setup_signals(const char *command) {
    // A write to a closed pipe must return EPIPE. A handler does that like
    // SIG_IGN, but exec resets it, so children get the default back.
    struct sigaction pipe_action;
    memset(&pipe_action, 0, sizeof pipe_action);
    pipe_action.sa_handler = ignore_by_handler;
    pipe_action.sa_flags = SA_RESTART;
    sigaction(SIGPIPE, &pipe_action, NULL);

    sigset_t set;
    sigemptyset(&set);
    if (strcmp(command, "daemon") == 0) {
        sigaddset(&set, SIGINT);
        sigaddset(&set, SIGTERM);
    } else if (strcmp(command, "run") == 0) {
        sigaddset(&set, SIGINT);
        sigaddset(&set, SIGQUIT);
        sigaddset(&set, SIGUSR1);
        sigaddset(&set, SIGUSR2);
        sigaddset(&set, SIGURG);
    }
    sigprocmask(SIG_BLOCK, &set, NULL);
}

// argv[first..] as NUL-terminated strings, one after the other. An argument
// can't contain NUL, so any bytes, also none, arrive unchanged.
static uint8_t *pack(int argc, char **argv, int first, size_t *len) {
    size_t total = 0;
    for (int i = first; i < argc; i++) total += strlen(argv[i]) + 1;
    uint8_t *buf = malloc(total + 1), *p = buf;
    if (!buf) _exit(101);
    for (int i = first; i < argc; i++) {
        size_t n = strlen(argv[i]) + 1;
        memcpy(p, argv[i], n);
        p += n;
    }
    *len = total;
    return buf;
}

int main(int argc, char **argv) {
    int32_t (*entry)(const uint8_t *, size_t) = amber_main;
    int first = 1;
    const char *command = argc > 1 ? argv[1] : "";
#ifdef AMBER_SELFTEST
    // Only in binaries built by host/check.sh. It runs with the daemon's mask.
    if (argc > 1 && strcmp(argv[1], "__selftest") == 0) {
        entry = amber_selftest;
        first = 2;
        command = "daemon";
    }
#endif
    open_std_fds();
    setup_signals(command);
    size_t len = 0;
    uint8_t *args = pack(argc, argv, first, &len);
    int32_t rc = entry(args, len);
    free(args);
    amber_tty_restore();
    if (rc <= 0) {
        const char *msg = blood_last_trap_msg();
        // cli/print.blood has said why already.
        if (msg && strstr(msg, "amber.platform.stdout_failed ")) return 101;
        fprintf(stderr, "amber: trapped: code %d: %s\n", (int)blood_last_trap_code(), msg ? msg : "");
        return 101;
    }
    return rc - 1;
}
