// The C side of `amber attach` and `amber top` (tty.blood): the terminal
// settings, its size, signals, and reads and writes that a signal can end.
//
// What must be put back is kept here, so that it is put back even when the
// Blood code traps (host/main.c calls amber_tty_restore). Only one thread uses
// these.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <termios.h>
#include <unistd.h>

static struct termios cooked_mode;
static volatile sig_atomic_t raw_on;
static uint8_t undo[256];
static volatile sig_atomic_t undo_len;
static volatile sig_atomic_t winch_seen, quit_seen;
static int wake[2] = {-1, -1};

int32_t amber_tty_isatty(int32_t fd) { return isatty(fd) == 1; }

// As `RawModeGuard` of the Rust build: cfmakeraw on standard input.
int32_t amber_tty_raw(void) {
    struct termios raw;
    if (tcgetattr(0, &cooked_mode) != 0) return -errno;
    raw = cooked_mode;
    cfmakeraw(&raw);
    // Before the change: a signal in between must already undo it.
    raw_on = 1;
    if (tcsetattr(0, TCSANOW, &raw) != 0) {
        raw_on = 0;
        return -errno;
    }
    return 0;
}

void amber_tty_cooked(void) {
    if (!raw_on) return;
    raw_on = 0;
    tcsetattr(0, TCSANOW, &cooked_mode);
}

// What to write to standard output if the program ends without doing so itself.
void amber_tty_arm(const uint8_t *bytes, size_t len) {
    undo_len = 0;
    if (len > sizeof undo) return;
    if (len) memcpy(undo, bytes, len);
    undo_len = (sig_atomic_t)len;
}

// Writes with a limit on every wait, so that a stuck terminal can't keep the
// program from ending.
static void write_limited(const uint8_t *p, size_t len) {
    int tries = 0;
    while (len > 0 && tries < 20) {
        struct pollfd out = {1, POLLOUT, 0};
        if (poll(&out, 1, 100) <= 0 || !(out.revents & POLLOUT)) {
            if (out.revents & (POLLERR | POLLHUP | POLLNVAL)) return;
            tries++;
            continue;
        }
        // Little enough that a terminal with room takes it without blocking.
        ssize_t n = write(1, p, len > 64 ? 64 : len);
        if (n <= 0) {
            if (n < 0 && (errno == EINTR || errno == EAGAIN)) {
                tries++;
                continue;
            }
            return;
        }
        p += n;
        len -= (size_t)n;
    }
}

// Puts the terminal back. Does nothing the second time.
void amber_tty_restore(void) {
    int saved = errno;
    size_t len = (size_t)undo_len;
    undo_len = 0;
    // The settings first: they never block.
    amber_tty_cooked();
    if (len) write_limited(undo, len);
    errno = saved;
}

// The size of the first of stdout, stderr and stdin that is a terminal and has
// one, as cols << 16 | rows; 0 when none does (the terminal_size crate).
uint32_t amber_tty_size(void) {
    static const int fds[] = {1, 2, 0};
    for (int i = 0; i < 3; i++) {
        struct winsize size;
        if (!isatty(fds[i]) || ioctl(fds[i], TIOCGWINSZ, &size) != 0) continue;
        if (size.ws_col > 0 && size.ws_row > 0) return (uint32_t)size.ws_col << 16 | size.ws_row;
    }
    return 0;
}

static void nudge(void) {
    int saved = errno;
    if (wake[1] >= 0 && write(wake[1], "", 1) < 0) {
        // Full: a wake-up is waiting already.
    }
    errno = saved;
}

static void on_winch(int sig) {
    (void)sig;
    winch_seen = 1;
    nudge();
}

static void on_quit(int sig) {
    (void)sig;
    quit_seen = 1;
    nudge();
}

// No SA_RESTART: a blocked write has to come back so that `quit` is seen.
static void handle(int sig, void (*handler)(int)) {
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = handler;
    sigemptyset(&action.sa_mask);
    sigaddset(&action.sa_mask, SIGTERM);
    sigaddset(&action.sa_mask, SIGHUP);
    sigaction(sig, &action, NULL);
}

// The signals the Rust build takes, and no others: every signal not named here
// ends the program with the terminal as it is. `top`: TERM and HUP only ask
// the loop to end.
int32_t amber_tty_signals(int32_t top) {
    if (wake[0] < 0) {
        if (pipe(wake) != 0) return -errno;
        for (int i = 0; i < 2; i++) {
            fcntl(wake[i], F_SETFL, O_NONBLOCK);
            fcntl(wake[i], F_SETFD, FD_CLOEXEC);
        }
    }
    winch_seen = 0;
    quit_seen = 0;
    handle(SIGWINCH, on_winch);
    if (top) {
        handle(SIGTERM, on_quit);
        handle(SIGHUP, on_quit);
    }
    return 0;
}

int32_t amber_tty_take_winch(void) {
    if (!winch_seen) return 0;
    winch_seen = 0;
    return 1;
}

int32_t amber_tty_quit(void) { return quit_seen != 0; }

// Waits for input on `a` or `b`, or a signal. Bit 0: `a` has something (or
// ended), bit 1: `b`.
int32_t amber_tty_wait(int32_t a, int32_t b, int32_t timeout_ms) {
    struct pollfd fds[3] = {{a, POLLIN, 0}, {b, POLLIN, 0}, {wake[0], POLLIN, 0}};
    if (poll(fds, 3, timeout_ms) < 0) return errno == EINTR ? 0 : -errno;
    if (fds[2].revents) {
        char drain[64];
        while (read(wake[0], drain, sizeof drain) > 0) {
        }
    }
    return (fds[0].revents ? 1 : 0) | (fds[1].revents ? 2 : 0);
}

// Bytes read, 0 at the end, or -errno.
int64_t amber_tty_read(int32_t fd, uint8_t *buf, size_t cap) {
    for (;;) {
        ssize_t n = read(fd, buf, cap);
        if (n >= 0) return n;
        if (errno == EINTR && !quit_seen) continue;
        if (errno == EAGAIN) {
            struct pollfd in = {fd, POLLIN, 0};
            poll(&in, 1, 100);
            continue;
        }
        return -errno;
    }
}

// Writes all of it. Gives up with -EINTR once `quit` was asked for.
int32_t amber_tty_write(int32_t fd, const uint8_t *p, size_t len) {
    while (len > 0) {
        if (quit_seen) return -EINTR;
        ssize_t n = write(fd, p, len > 65536 ? 65536 : len);
        if (n >= 0) {
            p += n;
            len -= (size_t)n;
        } else if (errno == EAGAIN) {
            struct pollfd fds[2] = {{fd, POLLOUT, 0}, {wake[0], POLLIN, 0}};
            poll(fds, 2, 100);
            if (fds[1].revents) {
                char drain[64];
                while (read(wake[0], drain, sizeof drain) > 0) {
                }
            }
        } else if (errno != EINTR) {
            return -errno;
        }
    }
    return 0;
}

// A connected descriptor or -errno; -ENAMETOOLONG also for an over-long path.
int32_t amber_tty_connect(const uint8_t *path, size_t len) {
    struct sockaddr_un address;
    memset(&address, 0, sizeof address);
    address.sun_family = AF_UNIX;
    if (len >= sizeof address.sun_path) return -ENAMETOOLONG;
    if (len) memcpy(address.sun_path, path, len);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -errno;
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    while (connect(fd, (struct sockaddr *)&address, sizeof address) != 0) {
        if (errno == EINTR) continue;
        int error = errno;
        close(fd);
        return -error;
    }
    return fd;
}

void amber_tty_close(int32_t fd) { close(fd); }

// The C library's text for an errno, as Rust's io::Error shows it.
size_t amber_tty_error_text(int32_t code, uint8_t *out, size_t cap) {
    const char *text = strerror(code);
    size_t len = strlen(text);
    if (len > cap) len = cap;
    if (len) memcpy(out, text, len);
    return len;
}
