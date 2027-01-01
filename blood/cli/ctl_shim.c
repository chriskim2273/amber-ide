/* The system calls of `amber ctl` that Blood's std has no face for. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/statvfs.h>
#include <sys/wait.h>

extern char **environ;

static void *amber_ctl_reap(void *arg) {
    pid_t pid = (pid_t)(intptr_t)arg;
    while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {}
    return NULL;
}

/* Starts argv[0] with no input and no output, as Rust's Command does: an empty
 * signal mask, and a failed exec is answered here. `packed` is the arguments,
 * each ended by a NUL. Returns 0 or the errno. */
int32_t amber_ctl_spawn_detached(const uint8_t *packed, size_t len) {
    if (len == 0 || packed[len - 1] != 0) return EINVAL;
    size_t count = 0;
    for (size_t i = 0; i < len; i++) count += packed[i] == 0;
    char *copy = malloc(len);
    char **argv = calloc(count + 1, sizeof *argv);
    if (!copy || !argv) {
        free(copy);
        free(argv);
        return ENOMEM;
    }
    memcpy(copy, packed, len);
    for (size_t i = 0, at = 0; i < count; i++) {
        argv[i] = copy + at;
        at += strlen(argv[i]) + 1;
    }
    posix_spawn_file_actions_t actions;
    posix_spawnattr_t attr;
    sigset_t none;
    sigemptyset(&none);
    pid_t pid = 0;
    int error = posix_spawn_file_actions_init(&actions);
    if (!error) {
        error = posix_spawnattr_init(&attr);
        if (!error) {
            error = posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0);
            if (!error) error = posix_spawn_file_actions_addopen(&actions, 1, "/dev/null", O_WRONLY, 0);
            if (!error) error = posix_spawn_file_actions_addopen(&actions, 2, "/dev/null", O_WRONLY, 0);
            if (!error) error = posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETSIGMASK);
            if (!error) error = posix_spawnattr_setsigmask(&attr, &none);
            if (!error) error = posix_spawn(&pid, argv[0], &actions, &attr, argv, environ);
            posix_spawnattr_destroy(&attr);
        }
        posix_spawn_file_actions_destroy(&actions);
    }
    free(argv);
    free(copy);
    if (error) return error;
    /* The app is running either way, so a thread that cannot be started is no
     * reason to fail. */
    pthread_t waiter;
    if (pthread_create(&waiter, NULL, amber_ctl_reap, (void *)(intptr_t)pid) == 0) pthread_detach(waiter);
    return 0;
}

/* An OS error as Rust prints it. Returns the length, at most `cap`. */
int32_t amber_ctl_error_text(int32_t code, uint8_t *out, size_t cap) {
    char text[256];
    int n = snprintf(text, sizeof text, "%s (os error %d)", strerror(code), (int)code);
    if (n < 0) return 0;
    if ((size_t)n >= sizeof text) n = (int)sizeof text - 1;
    if ((size_t)n > cap) n = (int)cap;
    memcpy(out, text, (size_t)n);
    return n;
}

/* out[0] = free bytes for a plain user, out[1] = free inodes, out[2] = 1 when
 * out[1] means something. Returns 0, or -1 when it cannot be told. */
int32_t amber_ctl_volume(const uint8_t *path, size_t len, uint64_t *out, size_t cap) {
    char name[4096];
    struct statvfs st;
    if (len >= sizeof name || cap < 3 || memchr(path, 0, len) != NULL) return -1;
    memcpy(name, path, len);
    name[len] = 0;
    if (statvfs(name, &st) != 0) return -1;
#ifdef __linux__
    uint64_t block = st.f_frsize;
    out[1] = st.f_favail;
    out[2] = 1;
#else
    uint64_t block = st.f_bsize;
    out[1] = 0;
    out[2] = 0;
#endif
    uint64_t blocks = st.f_bavail;
    out[0] = block != 0 && blocks > UINT64_MAX / block ? UINT64_MAX : blocks * block;
    return 0;
}

/* Where this file was compiled from: what env!("CARGO_MANIFEST_DIR") gives the
 * Rust build, so that a binary outside a checkout still finds its scripts. */
int32_t amber_ctl_source_file(uint8_t *out, size_t cap) {
    size_t n = strlen(__FILE__);
    if (n > cap) return -1;
    memcpy(out, __FILE__, n);
    return (int32_t)n;
}
