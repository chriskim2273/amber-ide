/* POSIX PTY helper: `pkg/pty` of Blood 0.0.29, vendored (see README.md).
 * Changed for amber: children inherit no descriptor above 2, a bad `cwd` falls
 * back to HOME as portable-pty does, children always have a SHELL as its do, and
 * blood_pty_kill_tree kills what Rust's `kill_process_tree` kills. The
 * line-discipline and test probes are gone.
 * Keeps post-fork child setup strictly async-signal-safe (zero heap allocation,
 * direct `execve` PATH walk, CLOEXEC error pipe) and reads platform `TIOCSWINSZ`
 * / `TIOCSCTTY` / `struct winsize` definitions straight from system headers. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#if defined(__APPLE__) && !defined(_DARWIN_C_SOURCE)
#define _DARWIN_C_SOURCE
#endif

#include <errno.h>
#include <fcntl.h>
#include <pwd.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <crt_externs.h>
#include <libproc.h>
#include <limits.h>
#include <sys/proc.h>
#include <sys/proc_info.h>
#else
#include <dirent.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
extern char **environ;
#endif

static int parse_nul_list(const uint8_t *buf, uint64_t len, char ***out_vec, size_t *out_n) {
    *out_vec = NULL;
    *out_n = 0;
    if (len == 0) return 0;
    if (buf == NULL || buf[len - 1] != 0) return EINVAL;
    size_t n = 0;
    for (uint64_t i = 0; i < len; ++i) {
        if (buf[i] == 0) {
            if (n == SIZE_MAX - 1) return ENOMEM;
            ++n;
        }
    }
    char **vec = (char **)calloc(n + 1, sizeof(char *));
    if (vec == NULL) return ENOMEM;
    size_t idx = 0;
    uint64_t start = 0;
    for (uint64_t i = 0; i < len; ++i) {
        if (buf[i] == 0) {
            vec[idx++] = (char *)(uintptr_t)(buf + start);
            start = i + 1;
        }
    }
    *out_vec = vec;
    *out_n = n;
    return 0;
}

static size_t env_key_len(const char *entry) {
    const char *eq = strchr(entry, '=');
    return eq != NULL ? (size_t)(eq - entry) : 0;
}

static int env_has_key(char *const *list, size_t from, size_t count, const char *key, size_t klen) {
    for (size_t i = from; i < count; ++i) {
        if (env_key_len(list[i]) == klen && memcmp(list[i], key, klen) == 0) return 1;
    }
    return 0;
}

static int env_key_in_names(char *const *names, size_t count, const char *key, size_t klen) {
    for (size_t i = 0; i < count; ++i) {
        if (strlen(names[i]) == klen && memcmp(names[i], key, klen) == 0) return 1;
    }
    return 0;
}

static int build_env(
    char *const *base,
    char *const *over, size_t over_n,
    char *const *unset, size_t unset_n,
    char ***out_env
) {
    for (size_t i = 0; i < over_n; ++i) {
        if (env_key_len(over[i]) == 0) return EINVAL;
    }
    for (size_t i = 0; i < unset_n; ++i) {
        if (unset[i][0] == '\0' || strchr(unset[i], '=') != NULL) return EINVAL;
    }
    size_t base_n = 0;
    if (base != NULL) {
        while (base[base_n] != NULL) ++base_n;
    }
    if (base_n > SIZE_MAX - over_n - 1) return ENOMEM;
    char **merged = (char **)calloc(base_n + over_n + 1, sizeof(char *));
    if (merged == NULL) return ENOMEM;
    size_t w = 0;
    for (size_t i = 0; i < base_n; ++i) {
        size_t klen = env_key_len(base[i]);
        if (klen == 0 || (!env_has_key(over, 0, over_n, base[i], klen)
                          && !env_key_in_names(unset, unset_n, base[i], klen))) {
            merged[w++] = base[i];
        }
    }
    for (size_t i = 0; i < over_n; ++i) {
        size_t klen = env_key_len(over[i]);
        if (!env_has_key(over, i + 1, over_n, over[i], klen)) {
            merged[w++] = over[i];
        }
    }
    *out_env = merged;
    return 0;
}

/* portable-pty gives every child a SHELL: the caller's own, else the login
 * shell of the password database, else /bin/sh. Answers `envp` itself if it has
 * one, else a copy with that entry, and stores both new blocks in `out_*`. */
static char *const *with_shell(char *const *envp, char ***out_env, char **out_entry) {
    size_t n = 0;
    for (; envp[n] != NULL; ++n) {
        if (strncmp(envp[n], "SHELL=", 6) == 0) return envp;
    }
    struct passwd pw, *found = NULL;
    char fields[4096];
    const char *shell = "/bin/sh";
    if (getpwuid_r(getuid(), &pw, fields, sizeof(fields), &found) == 0 && found != NULL
        && found->pw_shell != NULL && access(found->pw_shell, X_OK) == 0) {
        shell = found->pw_shell;
    }
    size_t len = strlen(shell) + 1;
    char *entry = (char *)malloc(len + 6);
    char **with = (char **)calloc(n + 2, sizeof(char *));
    if (entry == NULL || with == NULL) {
        free(entry);
        free(with);
        return envp;
    }
    memcpy(entry, "SHELL=", 6);
    memcpy(entry + 6, shell, len);
    memcpy(with, envp, n * sizeof(char *));
    with[n] = entry;
    *out_env = with;
    *out_entry = entry;
    return with;
}

static struct winsize unpack_winsize(uint32_t cells, uint32_t pixels) {
    struct winsize ws;
    ws.ws_row = (unsigned short)(cells >> 16);
    ws.ws_col = (unsigned short)(cells & 0xFFFFu);
    ws.ws_xpixel = (unsigned short)(pixels >> 16);
    ws.ws_ypixel = (unsigned short)(pixels & 0xFFFFu);
    return ws;
}

static int set_cloexec(int fd) {
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) return errno ? errno : EIO;
    return 0;
}

static int open_ptmx(void) {
    int fd = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (fd >= 0) return fd;
    if (errno != EINVAL) return -1;
    fd = posix_openpt(O_RDWR | O_NOCTTY);
    if (fd < 0) return -1;
    int err = set_cloexec(fd);
    if (err != 0) {
        close(fd);
        errno = err;
        return -1;
    }
    return fd;
}

static int move_above_stdio(int *fd, int cloexec) {
    if (*fd > 2) return 0;
    int nfd = fcntl(*fd, cloexec ? F_DUPFD_CLOEXEC : F_DUPFD, 3);
    if (nfd < 0) return errno ? errno : EIO;
    close(*fd);
    *fd = nfd;
    return 0;
}

static void write_err_and_exit(int err_fd, int err) {
    int32_t code = err > 0 ? (int32_t)err : EIO;
    const uint8_t *p = (const uint8_t *)&code;
    size_t left = sizeof(code);
    while (left > 0) {
        ssize_t n = write(err_fd, p, left);
        if (n > 0) {
            p += (size_t)n;
            left -= (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
    _exit(127);
}

static void reset_child_signals(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = SIG_DFL;
    sigemptyset(&sa.sa_mask);
#ifdef NSIG
    int max_sig = NSIG;
#elif defined(_NSIG)
    int max_sig = _NSIG;
#else
    int max_sig = 64;
#endif
    for (int sig = 1; sig < max_sig; ++sig) {
        if (sig == SIGKILL || sig == SIGSTOP) continue;
        (void)sigaction(sig, &sa, NULL);
    }
    sigset_t empty;
    sigemptyset(&empty);
    (void)sigprocmask(SIG_SETMASK, &empty, NULL);
}

/* Every descriptor the daemon holds (client sockets, other panes' masters,
 * files opened without CLOEXEC) must stay out of the child. Only async-signal-safe
 * calls: this runs between fork and exec. The error pipe is CLOEXEC already. */
static void close_on_exec_from(int first, long limit) {
#ifdef __linux__
#ifndef SYS_close_range
#define SYS_close_range 436
#endif
    if (syscall(SYS_close_range, (unsigned int)first, ~0u, 4u /* CLOSE_RANGE_CLOEXEC */) == 0) return;
#endif
    for (long fd = first; fd < limit; ++fd) {
        (void)fcntl((int)fd, F_SETFD, FD_CLOEXEC);
    }
}

/* portable-pty starts in `cwd` if that is a directory and in HOME otherwise. */
static void enter_directory(const char *cwd, char *const *envp) {
    if (cwd != NULL && chdir(cwd) == 0) return;
    for (size_t i = 0; envp[i] != NULL; ++i) {
        if (strncmp(envp[i], "HOME=", 5) == 0) {
            if (chdir(envp[i] + 5) != 0) return;
            return;
        }
    }
}

static int exec_with_path(char *const *argv, char *const *envp) {
    const char *prog = argv[0];
    if (prog[0] == '\0') return ENOENT;
    if (strchr(prog, '/') != NULL) {
        execve(prog, argv, envp);
        return errno ? errno : ENOENT;
    }
    const char *path = "/usr/bin:/bin";
    for (size_t i = 0; envp[i] != NULL; ++i) {
        if (strncmp(envp[i], "PATH=", 5) == 0) {
            path = envp[i] + 5;
            break;
        }
    }
    if (path[0] == '\0') return ENOENT;
    size_t prog_len = strlen(prog);
    int saved_err = ENOENT;
    const char *seg = path;
    for (;;) {
        const char *colon = strchr(seg, ':');
        size_t seg_len = colon != NULL ? (size_t)(colon - seg) : strlen(seg);
        const char *dir = seg_len == 0 ? "." : seg;
        size_t dlen = seg_len == 0 ? 1 : seg_len;
        size_t slash = dir[dlen - 1] == '/' ? 0 : 1;
        char cand[4096];
        if (dlen + slash + prog_len + 1 <= sizeof(cand)) {
            memcpy(cand, dir, dlen);
            if (slash) cand[dlen] = '/';
            memcpy(cand + dlen + slash, prog, prog_len);
            cand[dlen + slash + prog_len] = '\0';
            execve(cand, argv, envp);
            int e = errno;
            if (e == EACCES || e == EISDIR || e == EPERM) {
                saved_err = EACCES;
            } else if (e != ENOENT && e != ENOTDIR) {
                return e ? e : EIO;
            }
        } else if (saved_err == ENOENT) {
            saved_err = ENAMETOOLONG;
        }
        if (colon == NULL) break;
        seg = colon + 1;
    }
    return saved_err;
}

static int is_terminal_status(int st) {
    return WIFEXITED(st) || WIFSIGNALED(st);
}

static int wait_blocking(pid_t pid, int *out_st) {
    for (;;) {
        pid_t r = waitpid(pid, out_st, 0);
        if (r > 0) {
            if (is_terminal_status(*out_st)) return 0;
            continue;
        }
        if (r == 0) continue;
        if (errno != EINTR) return -1;
    }
}

/* out_kind: 1 = Exited (WEXITSTATUS), 2 = Signaled (WTERMSIG), 3 = Unknown. */
static void write_status(int st, int32_t *out_kind, uint32_t *out_val) {
    if (WIFEXITED(st)) {
        *out_kind = 1;
        *out_val = (uint32_t)WEXITSTATUS(st);
    } else if (WIFSIGNALED(st)) {
        *out_kind = 2;
        *out_val = (uint32_t)WTERMSIG(st);
    } else {
        *out_kind = 3;
        *out_val = 0u;
    }
}

/* Maps portable Signal tags (0=HUP, 1=INT, 2=QUIT, 3=TERM, 4=KILL) to <signal.h> values. */
static int map_signal_tag(int32_t tag) {
    switch (tag) {
        case 0: return SIGHUP;
        case 1: return SIGINT;
        case 2: return SIGQUIT;
        case 3: return SIGTERM;
        case 4: return SIGKILL;
        default: return -1;
    }
}

static uint64_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)(ts.tv_nsec / 1000000l);
}

static int wait_poll_until(pid_t pid, int32_t budget_ms, int *out_st) {
    uint64_t start = now_ms();
    uint64_t limit = budget_ms > 0 ? (uint64_t)budget_ms : 0u;
    for (;;) {
        pid_t r = waitpid(pid, out_st, WNOHANG);
        if (r > 0) {
            if (is_terminal_status(*out_st)) return 1;
            continue;
        }
        if (r < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (now_ms() - start >= limit) return 0;
        struct timespec nap;
        nap.tv_sec = 0;
        nap.tv_nsec = 2000000l;
        (void)nanosleep(&nap, NULL);
    }
}

typedef struct {
    pid_t *items;
    size_t len;
    size_t cap;
    int heap;
} pgrp_set;

static void pgrp_set_free(pgrp_set *s) {
    if (s->heap) free(s->items);
    s->items = NULL;
    s->len = 0u;
    s->cap = 0u;
    s->heap = 0;
}

static int pgrp_set_contains(const pgrp_set *s, pid_t pg) {
    for (size_t i = 0u; i < s->len; ++i) {
        if (s->items[i] == pg) return 1;
    }
    return 0;
}

static void pgrp_set_insert_bounded(pgrp_set *s, pid_t pg, size_t max_cap) {
    if (s->len == s->cap) {
        if (s->cap == 0u || s->cap >= max_cap || s->cap > SIZE_MAX / (2u * sizeof(pid_t))) return;
        size_t next_cap = s->cap * 2u;
        if (next_cap > max_cap) next_cap = max_cap;
        pid_t *next = NULL;
        if (s->heap) {
            next = (pid_t *)realloc(s->items, next_cap * sizeof(pid_t));
        } else {
            next = (pid_t *)malloc(next_cap * sizeof(pid_t));
            if (next != NULL) {
                memcpy(next, s->items, s->len * sizeof(pid_t));
            }
        }
        if (next == NULL) return;
        s->items = next;
        s->cap = next_cap;
        s->heap = 1;
    }
    s->items[s->len++] = pg;
}

static void pgrp_set_insert(pgrp_set *s, pid_t pg) {
    pgrp_set_insert_bounded(s, pg, 16384u);
}

static size_t signal_session_pgrp(
    pid_t sid, pid_t self_pgid, pid_t pg, int sig, pgrp_set *seen
) {
    if (pg <= 1 || pg == sid || pg == self_pgid) return 0u;
    if (pgrp_set_contains(seen, pg)) return 0u;
    /* Signal only the process group (never fall back to kill(p, sig)): if a member
     * detached into a new session via setsid(), it left `pg` and must not be signaled. */
    int ok = (kill(-pg, sig) == 0);
    pgrp_set_insert(seen, pg);
    /* Still report success if the seen set hits max_cap or OOM; caller bounds passes. */
    return ok ? 1u : 0u;
}

#ifdef __APPLE__
static int darwin_session_member_pgrp(pid_t sid, pid_t p, pid_t *out_pg) {
    /* Darwin exposes no single struct carrying both pgid and sid; sandwich getsid(p)
     * between two PROC_PIDTBSDINFO snapshots so exit/reuse, zombie transitions, or
     * process-group changes reject the candidate. */
    struct proc_bsdinfo b1;
    struct proc_bsdinfo b2;
    if (proc_pidinfo(p, PROC_PIDTBSDINFO, 0, &b1, (int)sizeof(b1)) != (int)sizeof(b1)) return 0;
    if (b1.pbi_status == SZOMB) return 0;
    if (b1.pbi_pgid <= 1u || b1.pbi_pgid > (uint32_t)INT_MAX) return 0;
    pid_t pg = (pid_t)b1.pbi_pgid;
    if (pg == sid) return 0;
    if (getsid(p) != sid) return 0;
    if (proc_pidinfo(p, PROC_PIDTBSDINFO, 0, &b2, (int)sizeof(b2)) != (int)sizeof(b2)) return 0;
    if (b2.pbi_status == SZOMB
        || b2.pbi_pgid != b1.pbi_pgid
        || b2.pbi_start_tvsec != b1.pbi_start_tvsec
        || b2.pbi_start_tvusec != b1.pbi_start_tvusec
        || b2.pbi_ppid != b1.pbi_ppid
        || b2.pbi_uid != b1.pbi_uid) {
        return 0;
    }
    *out_pg = pg;
    return 1;
}

static size_t signal_session_others_once(
    pid_t sid, pid_t self_pid, pid_t self_pgid, pid_t self_sid, int sig,
    pgrp_set *seen
) {
    (void)self_sid;
    int bytes = proc_listpids(PROC_ALL_PIDS, 0, NULL, 0);
    if (bytes <= 0) return 0u;
    size_t cap = (size_t)bytes / sizeof(pid_t) + 64u;
    size_t max_cap = (size_t)INT_MAX / sizeof(pid_t);
    if (cap > max_cap) cap = max_cap;
    pid_t *pids = (pid_t *)calloc(cap, sizeof(pid_t));
    if (pids == NULL) return 0u;
    int got = proc_listpids(PROC_ALL_PIDS, 0, pids, (int)(cap * sizeof(pid_t)));
    size_t added = 0u;
    if (got > 0) {
        size_t n = (size_t)got / sizeof(pid_t);
        if (n > cap) n = cap;
        for (size_t i = 0; i < n; ++i) {
            pid_t p = pids[i];
            if (p <= 1 || p == sid || p == self_pid) continue;
            pid_t pg = 0;
            if (darwin_session_member_pgrp(sid, p, &pg)) {
                added += signal_session_pgrp(sid, self_pgid, pg, sig, seen);
            }
        }
    }
    free(pids);
    return added;
}
#else
static int parse_stat_long(const char **cur, long *out) {
    const char *s = *cur;
    char *end = NULL;
    errno = 0;
    long v = strtol(s, &end, 10);
    if (errno != 0 || end == s || *end != ' ') return 0;
    *out = v;
    *cur = end + 1;
    return 1;
}

static int linux_session_member_pgrp(int proc_fd, const char *pid_name, pid_t sid, pid_t *out_pg) {
    size_t nlen = strlen(pid_name);
    if (nlen == 0 || nlen > 20) return 0;
    char rel[32];
    memcpy(rel, pid_name, nlen);
    memcpy(rel + nlen, "/stat", 6);
    int fd = openat(proc_fd, rel, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    char buf[512];
    ssize_t got = 0;
    do {
        got = read(fd, buf, sizeof(buf) - 1);
    } while (got < 0 && errno == EINTR);
    close(fd);
    if (got <= 0) return 0;
    buf[got] = '\0';
    /* Parse state, ppid, pgrp, session from one /proc/<pid>/stat snapshot after the last ')'. */
    const char *rp = strrchr(buf, ')');
    if (rp == NULL || rp[1] != ' ' || rp[2] == '\0' || rp[3] != ' ') return 0;
    char state = rp[2];
    if (state == 'Z' || state == 'X' || state == 'x') return 0;
    const char *cur = rp + 4;
    long ppid_v = 0;
    long pg_v = 0;
    long sid_v = 0;
    if (!parse_stat_long(&cur, &ppid_v)
        || !parse_stat_long(&cur, &pg_v)
        || !parse_stat_long(&cur, &sid_v)) {
        return 0;
    }
    if (sid_v != (long)sid || pg_v <= 1) return 0;
    pid_t pg = (pid_t)pg_v;
    if ((long)pg != pg_v) return 0;
    *out_pg = pg;
    return 1;
}

static int linux_nspid_line_matches(const char *line, size_t line_len, pid_t self_pid) {
    if (line_len < 6 || memcmp(line, "NSpid:", 6) != 0) return -1;
    const char *p = line + 6;
    const char *end_p = line + line_len;
    while (p < end_p && (*p == ' ' || *p == '\t')) ++p;
    if (p >= end_p || *p < '1' || *p > '9') return 0;
    errno = 0;
    char *nend = NULL;
    long ns_pid = strtol(p, &nend, 10);
    if (errno != 0 || nend == p || ns_pid != (long)self_pid) return 0;
    while (nend < end_p && (*nend == ' ' || *nend == '\t')) ++nend;
    return (nend == end_p) ? 1 : 0;
}

/* Verify that `proc_fd` refers to a procfs mount matching our own PID namespace so an
 * inherited ancestor `/proc` cannot feed mismatched PIDs/PGIDs/SIDs into local `kill()`.
 * Requires positive `NSpid:` verification (exactly one PID equal to `self_pid`); if
 * `NSpid:` is absent, truncated, or unparseable, fails closed to signaling only `-pid`. */
static int linux_proc_matches_self(int proc_fd, pid_t self_pid, pid_t self_pgid, pid_t self_sid) {
    if (self_pid <= 0 || self_pgid < 0 || self_sid < 0) return 0;
    struct statfs sfs;
    if (fstatfs(proc_fd, &sfs) != 0 || (unsigned long)sfs.f_type != 0x9fa0UL) return 0;
    char link_buf[32];
    ssize_t llen = readlinkat(proc_fd, "self", link_buf, sizeof(link_buf) - 1);
    if (llen <= 0 || (size_t)llen >= sizeof(link_buf) - 1) return 0;
    link_buf[llen] = '\0';
    if (link_buf[0] < '1' || link_buf[0] > '9') return 0;
    char *end = NULL;
    errno = 0;
    long link_pid = strtol(link_buf, &end, 10);
    if (errno != 0 || end == link_buf || *end != '\0' || link_pid != (long)self_pid) return 0;
    int fd = openat(proc_fd, "self/stat", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    char buf[512];
    ssize_t got = 0;
    do {
        got = read(fd, buf, sizeof(buf) - 1);
    } while (got < 0 && errno == EINTR);
    close(fd);
    if (got <= 0) return 0;
    buf[got] = '\0';
    const char *cur = buf;
    long stat_pid = 0;
    if (!parse_stat_long(&cur, &stat_pid) || stat_pid != (long)self_pid) return 0;
    const char *rp = strrchr(cur, ')');
    if (rp == NULL || rp[1] != ' ' || rp[2] == '\0' || rp[3] != ' ') return 0;
    cur = rp + 4;
    long ppid_v = 0;
    long pg_v = 0;
    long sid_v = 0;
    if (!parse_stat_long(&cur, &ppid_v)
        || !parse_stat_long(&cur, &pg_v)
        || !parse_stat_long(&cur, &sid_v)) {
        return 0;
    }
    if (pg_v != (long)self_pgid || sid_v != (long)self_sid) return 0;
    /* Stream line prefixes from `self/status` so a long `Groups:` line cannot truncate `NSpid:`. */
    int sfd = openat(proc_fd, "self/status", O_RDONLY | O_CLOEXEC);
    if (sfd < 0) return 0;
    char chunk[512];
    char line[64];
    size_t line_len = 0;
    int line_over = 0;
    for (;;) {
        ssize_t n = read(sfd, chunk, sizeof(chunk));
        if (n < 0) {
            if (errno == EINTR) continue;
            close(sfd);
            return 0;
        }
        if (n == 0) break;
        for (ssize_t i = 0; i < n; ++i) {
            char ch = chunk[i];
            if (ch == '\n') {
                if (line_len >= 6 && memcmp(line, "NSpid:", 6) == 0) {
                    close(sfd);
                    if (line_over) return 0;
                    line[line_len] = '\0';
                    return linux_nspid_line_matches(line, line_len, self_pid) == 1 ? 1 : 0;
                }
                line_len = 0;
                line_over = 0;
            } else if (!line_over) {
                if (line_len + 1 < sizeof(line)) {
                    line[line_len++] = ch;
                } else {
                    line_over = 1;
                }
            }
        }
    }
    close(sfd);
    if (!line_over && line_len >= 6 && memcmp(line, "NSpid:", 6) == 0) {
        line[line_len] = '\0';
        return linux_nspid_line_matches(line, line_len, self_pid) == 1 ? 1 : 0;
    }
    return 0;
}

static size_t signal_session_others_once(
    pid_t sid, pid_t self_pid, pid_t self_pgid, pid_t self_sid, int sig,
    pgrp_set *seen
) {
    DIR *dir = opendir("/proc");
    if (dir == NULL) return 0u;
    int proc_fd = dirfd(dir);
    if (proc_fd < 0 || !linux_proc_matches_self(proc_fd, self_pid, self_pgid, self_sid)) {
        closedir(dir);
        return 0u;
    }
    size_t added = 0u;
    struct dirent *de;
    while ((de = readdir(dir)) != NULL) {
        const char *s = de->d_name;
        if (s[0] < '1' || s[0] > '9') continue;
        char *end = NULL;
        errno = 0;
        long v = strtol(s, &end, 10);
        if (errno != 0 || end == s || *end != '\0' || v <= 1) continue;
        pid_t p = (pid_t)v;
        if ((long)p != v || p == sid || p == self_pid) continue;
        pid_t pg = 0;
        if (linux_session_member_pgrp(proc_fd, s, sid, &pg)) {
            added += signal_session_pgrp(sid, self_pgid, pg, sig, seen);
        }
    }
    closedir(dir);
    return added;
}
#endif

/* Signal the leader's process group (pinned until waitpid reaps `pid`) and any remaining
 * process groups still in session `pid`. Neither Linux nor macOS offers an atomic
 * signal-by-session syscall; each candidate's (pgid, sid) is checked without splitting
 * snapshots and only `-pg` is signaled for other groups (no individual-PID fallback).
 * For SIGKILL, also send `kill(pid, SIGKILL)` directly to the leader and record its own
 * error in `out_leader_err` so group success on another member never masks a failed leader kill. */
static int signal_session_ex(pid_t pid, int sig, int *out_leader_err) {
    if (out_leader_err != NULL) *out_leader_err = 0;
    if (pid <= 1) {
        if (out_leader_err != NULL) *out_leader_err = EINVAL;
        return EINVAL;
    }
    int pgrp_err = (kill(-pid, sig) == 0) ? 0 : (errno ? errno : EIO);
    int leader_err = pgrp_err;
    if (sig == SIGKILL || pgrp_err != 0) {
        leader_err = (kill(pid, sig) == 0) ? 0 : (errno ? errno : EIO);
    }
    int first_err = (pgrp_err == 0 || leader_err == 0) ? 0 : leader_err;
    if (out_leader_err != NULL) *out_leader_err = leader_err;
    pid_t self_pid = getpid();
    pid_t self_pgid = getpgrp();
    pid_t self_sid = getsid(0);
    if (pid == self_pid || pid == self_sid) return first_err;
    pid_t inline_seen[64];
    pgrp_set seen = { inline_seen, 0u, 64u, 0 };
    int signaled_other = 0;
    int max_passes = (sig == SIGKILL) ? 4 : 1;
    for (int pass = 0; pass < max_passes; ++pass) {
        size_t added = signal_session_others_once(pid, self_pid, self_pgid, self_sid, sig, &seen);
        if (added == 0u) break;
        signaled_other = 1;
    }
    pgrp_set_free(&seen);
    return (first_err != 0 && !signaled_other) ? first_err : 0;
}

static int signal_session(pid_t pid, int sig) {
    return signal_session_ex(pid, sig, NULL);
}

int32_t blood_pty_spawn(
    const uint8_t *argv_ptr, uint64_t argv_len,
    const uint8_t *cwd_ptr, uint64_t cwd_len,
    const uint8_t *env_ptr, uint64_t env_len,
    const uint8_t *unset_ptr, uint64_t unset_len,
    int32_t clear_env,
    uint32_t size_cells, uint32_t size_pixels,
    int32_t *out_fd, int32_t *out_pid
) {
    static char *const empty_env[] = { NULL };
    if (out_fd == NULL || out_pid == NULL) return EINVAL;
    *out_fd = -1;
    *out_pid = -1;
    if (cwd_len > 0 && (cwd_ptr == NULL || cwd_ptr[cwd_len - 1] != 0)) return EINVAL;
    /* Refuse auto-reaping SIGCHLD configurations: the kernel would reclaim the child
     * immediately on exit, breaking exclusive PID ownership for waitpid/signal. */
    struct sigaction chld_sa;
    if (sigaction(SIGCHLD, NULL, &chld_sa) < 0) {
        return errno ? (int32_t)errno : EIO;
    }
    if (chld_sa.sa_handler == SIG_IGN || (chld_sa.sa_flags & SA_NOCLDWAIT) != 0) {
        return EINVAL;
    }

    char **argv = NULL;
    char **over = NULL;
    char **unset = NULL;
    char **merged_env = NULL;
    char **shell_env = NULL;
    char *shell_entry = NULL;
    size_t argc = 0;
    size_t over_n = 0;
    size_t unset_n = 0;
    int master_fd = -1;
    int err_pipe[2] = { -1, -1 };
    int err = 0;

    err = parse_nul_list(argv_ptr, argv_len, &argv, &argc);
    if (err != 0 || argc == 0) {
        if (err == 0) err = EINVAL;
        goto fail;
    }
    err = parse_nul_list(env_ptr, env_len, &over, &over_n);
    if (err != 0) goto fail;
    err = parse_nul_list(unset_ptr, unset_len, &unset, &unset_n);
    if (err != 0) goto fail;

    char *const *envp = empty_env;
    if (clear_env != 0) {
        /* Never read `environ` / `_NSGetEnviron()` on the Clear path so worker spawns cannot
         * race a concurrent foreign `setenv`. */
        if (over_n > 0) {
            err = build_env(NULL, over, over_n, NULL, 0, &merged_env);
            if (err != 0) goto fail;
            envp = merged_env;
        }
    } else {
#ifdef __APPLE__
        char **cur_env = *_NSGetEnviron();
#else
        char **cur_env = environ;
#endif
        if (over_n > 0 || unset_n > 0) {
            err = build_env(cur_env, over, over_n, unset, unset_n, &merged_env);
            if (err != 0) goto fail;
            envp = merged_env;
        } else if (cur_env != NULL) {
            envp = cur_env;
        }
    }

    envp = with_shell(envp, &shell_env, &shell_entry);

    master_fd = open_ptmx();
    if (master_fd < 0) {
        err = errno ? errno : EIO;
        goto fail;
    }
    if (grantpt(master_fd) < 0 || unlockpt(master_fd) < 0) {
        err = errno ? errno : EIO;
        goto fail;
    }
    char slave_name[256];
    int pr = ptsname_r(master_fd, slave_name, sizeof(slave_name));
    if (pr != 0) {
        err = pr > 0 ? pr : (errno ? errno : EIO);
        goto fail;
    }
    struct winsize ws = unpack_winsize(size_cells, size_pixels);
#if defined(__linux__)
    if (pipe2(err_pipe, O_CLOEXEC) < 0) {
        err = errno ? errno : EIO;
        goto fail;
    }
#else
    /* Darwin lacks `pipe2`; `sys_spawn` in `pty.blood` holds `std.sys.WatchedSpawn.hold()`
     * across the entire `blood_pty_spawn` call so no concurrent `std.sys` or `pty` spawn can
     * inherit `master_fd` or `err_pipe` before `FD_CLOEXEC` is applied. */
    if (pipe(err_pipe) < 0) {
        err = errno ? errno : EIO;
        goto fail;
    }
    if ((err = set_cloexec(err_pipe[0])) != 0 || (err = set_cloexec(err_pipe[1])) != 0) {
        goto fail;
    }
#endif

    /* Asked before fork: sysconf is not async-signal-safe. */
    long fd_limit = sysconf(_SC_OPEN_MAX);
    if (fd_limit < 0 || fd_limit > 1 << 20) fd_limit = 1 << 20;

    pid_t pid = fork();
    if (pid < 0) {
        err = errno ? errno : EIO;
        goto fail;
    }
    if (pid == 0) {
        close(err_pipe[0]);
        close(master_fd);
        int efd = err_pipe[1];
        int ce = move_above_stdio(&efd, 1);
        if (ce != 0) write_err_and_exit(efd, ce);
        reset_child_signals();
        if (setsid() < 0) write_err_and_exit(efd, errno);
        int sfd = open(slave_name, O_RDWR);
        if (sfd < 0) write_err_and_exit(efd, errno);
        if (ioctl(sfd, TIOCSCTTY, 0) < 0) write_err_and_exit(efd, errno);
        while (ioctl(sfd, TIOCSWINSZ, &ws) < 0) {
            if (errno != EINTR) write_err_and_exit(efd, errno);
        }
        ce = move_above_stdio(&sfd, 0);
        if (ce != 0) write_err_and_exit(efd, ce);
        enter_directory(cwd_len > 0 ? (const char *)cwd_ptr : NULL, envp);
        for (int t = 0; t < 3; ++t) {
            while (dup2(sfd, t) < 0) {
                if (errno != EINTR) write_err_and_exit(efd, errno);
            }
        }
        close(sfd);
        close_on_exec_from(3, fd_limit);
        ce = exec_with_path(argv, envp);
        write_err_and_exit(efd, ce);
    }

    close(err_pipe[1]);
    err_pipe[1] = -1;
    int32_t child_code = 0;
    uint8_t *dst = (uint8_t *)&child_code;
    size_t got = 0;
    while (got < sizeof(child_code)) {
        ssize_t n = read(err_pipe[0], dst + got, sizeof(child_code) - got);
        if (n > 0) {
            got += (size_t)n;
        } else if (n == 0) {
            break;
        } else if (errno != EINTR) {
            got = 1;
            child_code = EIO;
            break;
        }
    }
    close(err_pipe[0]);
    free(shell_env);
    free(shell_entry);
    free(merged_env);
    free(over);
    free(unset);
    free(argv);

    if (got > 0) {
        close(master_fd);
        int st = 0;
        (void)wait_blocking(pid, &st);
        return (got == sizeof(child_code) && child_code > 0) ? child_code : EIO;
    }
    *out_fd = (int32_t)master_fd;
    *out_pid = (int32_t)pid;
    return 0;

fail:
    if (err_pipe[0] >= 0) close(err_pipe[0]);
    if (err_pipe[1] >= 0) close(err_pipe[1]);
    if (master_fd >= 0) close(master_fd);
    free(shell_env);
    free(shell_entry);
    free(merged_env);
    free(over);
    free(unset);
    free(argv);
    return err > 0 ? (int32_t)err : EIO;
}

int32_t blood_pty_resize(int32_t fd, uint32_t size_cells, uint32_t size_pixels) {
    if (fd < 0) return EBADF;
    struct winsize ws = unpack_winsize(size_cells, size_pixels);
    while (ioctl((int)fd, TIOCSWINSZ, &ws) < 0) {
        if (errno != EINTR) return errno ? (int32_t)errno : EIO;
    }
    return 0;
}

/* TIOCGWINSZ, packed as `size_cells` above. 0 or errno. */
int32_t blood_pty_get_size(int32_t fd, uint32_t *out_cells) {
    if (fd < 0 || out_cells == NULL) return EBADF;
    struct winsize ws;
    memset(&ws, 0, sizeof(ws));
    while (ioctl((int)fd, TIOCGWINSZ, &ws) < 0) {
        if (errno != EINTR) return errno ? (int32_t)errno : EIO;
    }
    *out_cells = ((uint32_t)ws.ws_row << 16) | (uint32_t)ws.ws_col;
    return 0;
}

int32_t blood_pty_signal(
    int32_t pid_in, int32_t sig_tag,
    int32_t *out_exited, int32_t *out_kind, uint32_t *out_val
) {
    if (out_exited != NULL) *out_exited = 0;
    if (out_kind != NULL) *out_kind = 0;
    if (out_val != NULL) *out_val = 0u;
    if (pid_in <= 1) return EINVAL;
    int sig = map_signal_tag(sig_tag);
    if (sig < 0) return EINVAL;
    pid_t pid = (pid_t)pid_in;
    int st = 0;
    for (;;) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) {
            if (is_terminal_status(st)) {
                int32_t kind = 3;
                uint32_t val = 0u;
                write_status(st, &kind, &val);
                if (out_exited != NULL) *out_exited = 1;
                if (out_kind != NULL) *out_kind = kind;
                if (out_val != NULL) *out_val = val;
                return ESRCH;
            }
            continue;
        }
        if (r > 0) continue;
        if (r == 0) break;
        if (errno == EINTR) continue;
        if (errno == ECHILD) {
            if (out_exited != NULL) *out_exited = 1;
            if (out_kind != NULL) *out_kind = 3;
            if (out_val != NULL) *out_val = 0u;
            return ESRCH;
        }
        return errno ? (int32_t)errno : EIO;
    }
    return (int32_t)signal_session(pid, sig);
}

int32_t blood_pty_try_wait(int32_t pid_in, int32_t *out_kind, uint32_t *out_val) {
    if (out_kind != NULL) *out_kind = 0;
    if (out_val != NULL) *out_val = 0u;
    if (pid_in <= 1 || out_kind == NULL || out_val == NULL) return 0;
    pid_t pid = (pid_t)pid_in;
    int st = 0;
    for (;;) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r > 0) {
            if (is_terminal_status(st)) {
                write_status(st, out_kind, out_val);
                return 1;
            }
            return 0;
        }
        if (r == 0) return 0;
        if (errno != EINTR) {
            if (errno == ECHILD) {
                *out_kind = 3;
                *out_val = 0u;
                return 1;
            }
            return 0;
        }
    }
}

int32_t blood_pty_reap(int32_t pid_in, int32_t force, int32_t grace_ms, int32_t *out_kind, uint32_t *out_val) {
    if (out_kind == NULL || out_val == NULL) return EINVAL;
    *out_kind = 3;
    *out_val = 0u;
    if (pid_in <= 1) return EINVAL;
    pid_t pid = (pid_t)pid_in;
    int st = 0;
    for (;;) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r > 0) {
            if (is_terminal_status(st)) {
                write_status(st, out_kind, out_val);
                return 0;
            }
            continue;
        }
        if (r < 0) {
            if (errno == EINTR) continue;
            return errno ? (int32_t)errno : EIO;
        }
        break;
    }
    if (force == 0) {
        int w = wait_poll_until(pid, 50, &st);
        if (w > 0) {
            write_status(st, out_kind, out_val);
            return 0;
        }
        if (w < 0) return errno ? (int32_t)errno : EIO;
        (void)signal_session(pid, SIGHUP);
        if (grace_ms > 0) {
            w = wait_poll_until(pid, grace_ms, &st);
            if (w > 0) {
                write_status(st, out_kind, out_val);
                return 0;
            }
            if (w < 0) return errno ? (int32_t)errno : EIO;
        }
    }
    int leader_err = 0;
    int kill_err = signal_session_ex(pid, SIGKILL, &leader_err);
    int sig_err = leader_err != 0 ? leader_err : kill_err;
    int32_t wait_ms = grace_ms > 500 ? grace_ms : 500;
    int w = wait_poll_until(pid, wait_ms, &st);
    if (w > 0) {
        write_status(st, out_kind, out_val);
        return 0;
    }
    if (w < 0) return errno ? (int32_t)errno : EIO;
    return sig_err != 0 ? (int32_t)sig_err : ETIMEDOUT;
}

/* ---- added for amber ------------------------------------------------------ */

/* One process of the machine, as one read of /proc/<pid>/stat shows it. */
typedef struct {
    pid_t pid, ppid, pgrp, sid;
    uint8_t below; /* descends from the pane's child */
} amber_proc;

/* A pid this program must never signal: 0, 1, negative, itself, or the leader of
 * its own session or process group. */
static int amber_forbidden(pid_t pid) {
    return pid <= 1 || pid == getpid() || pid == getpgrp() || pid == getsid(0);
}

#ifdef __linux__
static int amber_read_proc(int proc_fd, const char *name, amber_proc *out) {
    char rel[64], buf[512];
    size_t n = strlen(name);
    if (n == 0 || n > 20) return 0;
    memcpy(rel, name, n);
    memcpy(rel + n, "/stat", 6);
    int fd = openat(proc_fd, rel, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    ssize_t got;
    do {
        got = read(fd, buf, sizeof(buf) - 1);
    } while (got < 0 && errno == EINTR);
    close(fd);
    if (got <= 0) return 0;
    buf[got] = '\0';
    const char *rp = strrchr(buf, ')');
    if (rp == NULL || rp[1] != ' ' || rp[2] == '\0' || rp[3] != ' ') return 0;
    const char *cur = rp + 4;
    long ppid = 0, pgrp = 0, sid = 0;
    if (!parse_stat_long(&cur, &ppid) || !parse_stat_long(&cur, &pgrp) || !parse_stat_long(&cur, &sid)) return 0;
    out->pid = (pid_t)strtol(name, NULL, 10);
    out->ppid = (pid_t)ppid;
    out->pgrp = (pid_t)pgrp;
    out->sid = (pid_t)sid;
    out->below = 0;
    return 1;
}

/* The whole table in one pass. NULL if /proc is not ours or memory is short. */
static amber_proc *amber_table(size_t *count) {
    *count = 0;
    DIR *dir = opendir("/proc");
    if (dir == NULL) return NULL;
    int proc_fd = dirfd(dir);
    if (proc_fd < 0 || !linux_proc_matches_self(proc_fd, getpid(), getpgrp(), getsid(0))) {
        closedir(dir);
        return NULL;
    }
    size_t cap = 1024, len = 0;
    amber_proc *table = (amber_proc *)malloc(cap * sizeof(*table));
    struct dirent *de;
    while (table != NULL && (de = readdir(dir)) != NULL) {
        if (de->d_name[0] < '1' || de->d_name[0] > '9') continue;
        if (len == cap) {
            if (cap >= (1u << 22)) break;
            cap *= 2;
            amber_proc *next = (amber_proc *)realloc(table, cap * sizeof(*table));
            if (next == NULL) break;
            table = next;
        }
        if (amber_read_proc(proc_fd, de->d_name, &table[len])) ++len;
    }
    closedir(dir);
    *count = len;
    return table;
}
#endif

/* SIGKILL for a pane's child and everything it started (Rust's
 * `kill_process_tree`): its process group and every descendant. The snapshot is
 * read before the first signal: killing the child first reparents its tree and
 * erases the links. On Linux the rest of its session is left alone, so that a
 * process the user detached into a group of its own lives on, as under Rust.
 * Never waits: whoever owns the child reaps it. `reaped` says that happened
 * already, so `pid` may by now belong to somebody else: then nothing is
 * signalled if a process has that pid. */
int32_t blood_pty_kill_tree(int32_t pid_in, int32_t reaped) {
    pid_t pid = (pid_t)pid_in;
    if (amber_forbidden(pid)) return EINVAL;
    int32_t result = 0;
#ifdef __linux__
    size_t n = 0;
    amber_proc *table = amber_table(&n);
    if (reaped) {
        for (size_t i = 0; i < n; ++i) {
            if (table[i].pid == pid) {
                free(table);
                return 0;
            }
        }
        /* The pid can't be handed out again while the group has a member. */
        if (kill(-pid, SIGKILL) != 0 && errno != ESRCH) result = errno;
        free(table);
        return result;
    }
    /* Descendants, until a pass finds none. Bounded by the table. */
    for (int again = 1; again != 0;) {
        again = 0;
        for (size_t i = 0; i < n; ++i) {
            if (table[i].below || table[i].pid == pid) continue;
            int below = table[i].ppid == pid;
            for (size_t j = 0; !below && j < n; ++j) {
                below = table[j].below && table[j].pid == table[i].ppid;
            }
            if (below) {
                table[i].below = 1;
                again = 1;
            }
        }
    }
    if (kill(-pid, SIGKILL) != 0 && errno != ESRCH) result = errno;
    (void)kill(pid, SIGKILL);
    for (size_t i = 0; i < n; ++i) {
        if (table[i].below && !amber_forbidden(table[i].pid)) {
            (void)kill(table[i].pid, SIGKILL);
        }
    }
    free(table);
#else
    if (!reaped) {
        if (kill(-pid, SIGKILL) != 0 && errno != ESRCH) result = errno;
        (void)signal_session_ex(pid, SIGKILL, NULL);
    }
#endif
    return result;
}

/* kill(2), refused for the pids above. Answers 0 or errno. */
int32_t blood_pty_kill(int32_t pid, int32_t sig) {
    if (amber_forbidden((pid_t)pid)) return EINVAL;
    return kill((pid_t)pid, sig) == 0 ? 0 : errno;
}

/* A descriptor that reads as ready once the child has ended, or -1. */
int32_t blood_pty_pidfd(int32_t pid) {
#ifdef __linux__
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
    if (pid <= 1) return -1;
    return (int32_t)syscall(SYS_pidfd_open, (pid_t)pid, 0u);
#else
    (void)pid;
    return -1;
#endif
}

/* A second descriptor for the same open file, closed on exec. -1 on failure. */
int32_t blood_pty_dup(int32_t fd) {
    return (int32_t)fcntl((int)fd, F_DUPFD_CLOEXEC, 3);
}

/* CLOCK_MONOTONIC in milliseconds, the clock of std.sys.Clock. */
uint64_t blood_pty_now_ms(void) {
    return now_ms();
}
