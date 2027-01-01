/* What the guard threads need from the system and Blood has no call for. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

int32_t amber_guard_pidfd_open(uint32_t pid);
int32_t amber_guard_pidfd_signal(int32_t fd, int32_t signal);
int64_t amber_guard_lock_memory(void);

#ifdef __linux__
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

/* How much of its stack the guard keeps in memory. It uses far less. */
#define STACK_BYTES (256 * 1024)

/* A descriptor, or -errno. A pid that is not positive is refused by the kernel. */
int32_t amber_guard_pidfd_open(uint32_t pid) {
    long fd = syscall(SYS_pidfd_open, (pid_t)pid, 0);
    return fd < 0 ? -errno : (int32_t)fd;
}

/* 0, or -errno. Reaches the one process the descriptor was opened for. */
int32_t amber_guard_pidfd_signal(int32_t fd, int32_t signal) {
    long sent = syscall(SYS_pidfd_send_signal, fd, signal, NULL, 0);
    return sent == 0 ? 0 : -errno;
}

struct range {
    uintptr_t start, end;
    char file[512];
};

static int next_part(FILE *maps, struct range *part) {
    char line[1024];
    while (fgets(line, sizeof line, maps)) {
        unsigned long start, end;
        part->file[0] = 0;
        if (sscanf(line, "%lx-%lx %*s %*s %*s %*s %511s", &start, &end, part->file) >= 2) {
            part->start = start;
            part->end = end;
            return 1;
        }
    }
    return 0;
}

static int part_with(FILE *maps, uintptr_t address, struct range *part) {
    rewind(maps);
    while (next_part(maps, part))
        if (address >= part->start && address < part->end)
            return 1;
    return 0;
}

static int64_t lock_range(uintptr_t start, uintptr_t end) {
    if (mlock((const void *)start, end - start) != 0)
        return -(int64_t)errno;
    return (int64_t)(end - start);
}

/* Keep the program and the calling thread's stack from being dropped or swapped
 * out: reading them back could take minutes when it matters. Answers how many
 * bytes that is, or -errno. Not the whole daemon, whose many threads would go
 * over what a user may lock. */
int64_t amber_guard_lock_memory(void) {
    FILE *maps = fopen("/proc/self/maps", "re");
    if (!maps)
        return -(int64_t)errno;
    volatile char on_stack = 0;
    uintptr_t here = (uintptr_t)&on_stack;
    struct range part;
    int64_t locked = -(int64_t)ENOENT, one;
    char program[512];
    if (!part_with(maps, here, &part))
        goto done;
    /* The stack grows down from here, past a little that is in use already. */
    uintptr_t step = 64 * 1024;
    uintptr_t end = (here + step - 1) / step * step;
    if (end > part.end)
        end = part.end;
    uintptr_t start = end > STACK_BYTES ? end - STACK_BYTES : 0;
    if (start < part.start)
        start = part.start;
    if ((one = lock_range(start, end)) < 0) {
        locked = one;
        goto done;
    }
    int64_t total = one;
    if (!part_with(maps, (uintptr_t)&amber_guard_lock_memory, &part) || !part.file[0])
        goto done;
    memcpy(program, part.file, sizeof program);
    rewind(maps);
    while (next_part(maps, &part)) {
        if (strcmp(part.file, program) != 0)
            continue;
        if ((one = lock_range(part.start, part.end)) < 0) {
            locked = one;
            goto done;
        }
        total += one;
    }
    locked = total;
done:
    fclose(maps);
    return locked;
}
#else
int32_t amber_guard_pidfd_open(uint32_t pid) { (void)pid; return -ENOSYS; }
int32_t amber_guard_pidfd_signal(int32_t fd, int32_t signal) { (void)fd; (void)signal; return -ENOSYS; }
int64_t amber_guard_lock_memory(void) { return 0; }
#endif
