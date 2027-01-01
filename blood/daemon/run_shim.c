// The C side of `amber run` (supervisor_sys.blood): starting the agent, taking
// the signals host/main.c keeps blocked, and becoming the fallback shell.
// Each call is what Rust's std or nix does at the same place.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static const int run_signals[] = {SIGINT, SIGQUIT, SIGUSR1, SIGUSR2, SIGURG};

// `blob` is NUL-terminated entries back to back. The array points into it.
static char **split(char *blob, size_t len) {
    size_t n = 0, i = 0, at = 0;
    for (i = 0; i < len; i++)
        if (blob[i] == 0) n++;
    char **list = calloc(n + 1, sizeof *list);
    if (!list) return NULL;
    for (i = 0; i < n; i++) {
        list[i] = blob + at;
        at += strlen(blob + at) + 1;
    }
    return list;
}

static char *copy(const uint8_t *bytes, size_t len) {
    char *s = malloc(len + 1);
    if (!s) return NULL;
    if (len) memcpy(s, bytes, len);
    s[len] = 0;
    return s;
}

// This process's environment with `extra` replacing entries of the same name.
// The inherited bytes are passed on as they are, UTF-8 or not.
static char **merged(char **extra) {
    size_t have = 0, more = 0, n = 0, i, j;
    while (environ[have]) have++;
    while (extra[more]) more++;
    char **env = calloc(have + more + 1, sizeof *env);
    if (!env) return NULL;
    for (i = 0; i < have; i++) {
        int replaced = 0;
        for (j = 0; j < more && !replaced; j++) {
            const char *eq = strchr(extra[j], '=');
            if (eq && strncmp(environ[i], extra[j], (size_t)(eq - extra[j]) + 1) == 0)
                replaced = 1;
        }
        if (!replaced) env[n++] = environ[i];
    }
    for (j = 0; j < more; j++) env[n++] = extra[j];
    return env;
}

static void unblock_run_signals(void) {
    sigset_t set;
    sigemptyset(&set);
    for (size_t i = 0; i < sizeof run_signals / sizeof *run_signals; i++)
        sigaddset(&set, run_signals[i]);
    sigprocmask(SIG_UNBLOCK, &set, NULL);
}

// Drops a pending signal and leaves its disposition as it was.
static void discard_pending(int sig) {
    struct sigaction ignore, old;
    memset(&ignore, 0, sizeof ignore);
    ignore.sa_handler = SIG_IGN;
    if (sigaction(sig, &ignore, &old) == 0) sigaction(sig, &old, NULL);
}

// Starts the agent in this process's process group, so it stays in the
// terminal's foreground. It moves itself into `cgroup_fd` (-1: none) before it
// execs. Answers 0 and the pid, or the errno of whatever stopped the exec.
int32_t amber_run_spawn(const uint8_t *file, size_t file_len, const uint8_t *argv, size_t argv_len,
                        const uint8_t *vars, size_t vars_len, const uint8_t *cwd, size_t cwd_len,
                        int32_t cgroup_fd, int32_t *pid) {
    char *path = copy(file, file_len), *dir = copy(cwd, cwd_len);
    char *args = copy(argv, argv_len), *extra = copy(vars, vars_len);
    char **argp = args ? split(args, argv_len) : NULL;
    char **extrap = extra ? split(extra, vars_len) : NULL;
    char **envp = extrap ? merged(extrap) : NULL;
    int pipes[2] = {-1, -1};
    int32_t error = 0;
    if (!path || !dir || !argp || !envp) {
        error = ENOMEM;
    } else if (pipe(pipes) != 0) {
        error = errno;
    } else {
        fcntl(pipes[0], F_SETFD, FD_CLOEXEC);
        fcntl(pipes[1], F_SETFD, FD_CLOEXEC);
        pid_t child = fork();
        if (child == 0) {
            signal(SIGINT, SIG_DFL);
            signal(SIGQUIT, SIG_DFL);
            signal(SIGPIPE, SIG_DFL);
            // Rust ignores a failed placement write as well.
            if (cgroup_fd >= 0 && write(cgroup_fd, "0", 1) < 0) {
            }
            unblock_run_signals();
            if (!dir[0] || chdir(dir) == 0) {
                environ = envp;
                execvp(path, argp);
            }
            int32_t why = errno;
            if (write(pipes[1], &why, sizeof why) < 0) {
            }
            _exit(127);
        }
        if (child < 0) {
            error = errno;
        } else {
            close(pipes[1]);
            pipes[1] = -1;
            int32_t why = 0;
            ssize_t n;
            do n = read(pipes[0], &why, sizeof why);
            while (n < 0 && errno == EINTR);
            if (n == (ssize_t)sizeof why) {
                error = why;
                while (waitpid(child, NULL, 0) < 0 && errno == EINTR) {
                }
            } else {
                *pid = (int32_t)child;
            }
        }
    }
    if (pipes[0] >= 0) close(pipes[0]);
    if (pipes[1] >= 0) close(pipes[1]);
    free(envp);
    free(extrap);
    free(argp);
    free(extra);
    free(args);
    free(dir);
    free(path);
    return error;
}

// Looks at one child of ours. 0: still running. 1: it exited with *value.
// 2: signal *value ended it. Negative: -errno. Reaps it in the cases 1 and 2.
int32_t amber_run_wait(int32_t pid, int32_t block, int32_t *value) {
    if (pid <= 0) return -ESRCH;
    int status = 0;
    pid_t got;
    do got = waitpid(pid, &status, block ? 0 : WNOHANG);
    while (got < 0 && errno == EINTR);
    if (got < 0) return -errno;
    if (got == 0) return 0;
    if (WIFSIGNALED(status)) {
        *value = WTERMSIG(status);
        return 2;
    }
    *value = WEXITSTATUS(status);
    return 1;
}

// Only ever one process: never a group, never everything.
int32_t amber_run_kill(int32_t pid) {
    if (pid <= 1) return ESRCH;
    return kill(pid, SIGKILL) == 0 ? 0 : errno;
}

// Blocks SIGUSR1 (0), SIGUSR2 (1) or SIGURG (2), so that it stays pending until
// amber_run_take_signals reads it. host/main.c has done this before any thread.
int32_t amber_run_block_signal(int32_t which) {
    static const int signals[] = {SIGUSR1, SIGUSR2, SIGURG};
    if (which < 0 || which > 2) return EINVAL;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, signals[which]);
    if (sigprocmask(SIG_BLOCK, &set, NULL) != 0) return errno;
    return signal(signals[which], SIG_DFL) == SIG_ERR ? errno : 0;
}

// Takes what has arrived: bit 0 SIGUSR1, bit 1 SIGUSR2, bit 2 SIGURG.
uint32_t amber_run_take_signals(void) {
    static const int signals[] = {SIGUSR1, SIGUSR2, SIGURG};
    uint32_t taken = 0;
    sigset_t pending;
    if (sigpending(&pending) != 0) return 0;
    for (int i = 0; i < 3; i++) {
        if (!sigismember(&pending, signals[i])) continue;
        sigset_t one;
        sigemptyset(&one);
        sigaddset(&one, signals[i]);
        int got;
        if (sigwait(&one, &got) == 0) taken |= 1u << i;
    }
    return taken;
}

// SIGINT and SIGQUIT ignored, so that a child started by std inherits that.
// The agent and the fallback shell get the default back.
void amber_run_ignore_interrupts(void) {
    signal(SIGINT, SIG_IGN);
    signal(SIGQUIT, SIG_IGN);
}

// Becomes the fallback shell. Answers the errno if it could not.
int32_t amber_run_exec_shell(const uint8_t *file, size_t file_len, const uint8_t *argv,
                             size_t argv_len, const uint8_t *vars, size_t vars_len,
                             const uint8_t *cwd, size_t cwd_len) {
    char *path = copy(file, file_len), *dir = copy(cwd, cwd_len);
    char *args = copy(argv, argv_len), *extra = copy(vars, vars_len);
    char **argp = args ? split(args, argv_len) : NULL;
    char **extrap = extra ? split(extra, vars_len) : NULL;
    char **envp = extrap ? merged(extrap) : NULL;
    if (!path || !dir || !argp || !envp) return ENOMEM;
    if (dir[0] && chdir(dir) != 0) return errno;
    // A ^C typed while the agent ran must not reach the shell.
    discard_pending(SIGINT);
    discard_pending(SIGQUIT);
    signal(SIGINT, SIG_DFL);
    signal(SIGQUIT, SIG_DFL);
    // A late freeze signal must not end the shell; ignoring survives the exec.
    signal(SIGUSR1, SIG_IGN);
    signal(SIGUSR2, SIG_IGN);
    discard_pending(SIGURG);
    signal(SIGPIPE, SIG_DFL);
    unblock_run_signals();
    environ = envp;
    execvp(path, argp);
    return errno;
}

// Rust's io::Error text for an OS error. Answers the length written.
uint64_t amber_run_error_text(int32_t code, uint8_t *out, size_t cap) {
    int n = snprintf((char *)out, cap, "%s (os error %d)", strerror(code), code);
    if (n < 0) return 0;
    return (size_t)n < cap ? (uint64_t)n : (uint64_t)(cap ? cap - 1 : 0);
}

int32_t amber_run_join_group(int32_t fd) { return write(fd, "0", 1) == 1 ? 0 : errno; }

int32_t amber_run_parent_pid(void) { return (int32_t)getppid(); }
