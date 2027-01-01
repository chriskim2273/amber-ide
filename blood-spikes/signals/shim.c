// The C entry point and the trap boundary. A trap inside a Blood thread is
// re-raised by whoever joins it; joining inside an @export called from C turns
// it into "return 0 plus blood_last_trap_code()" and frees the thread's stack.
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

int32_t signals_run(const uint8_t *args, size_t len);
int32_t signals_reap(uint64_t handle);
uint32_t blood_last_trap_code(void);

// 0 = the thread ended normally, otherwise its trap code.
uint32_t shim_reap(uint64_t handle) {
    if (signals_reap(handle) != 0) return 0;
    uint32_t code = blood_last_trap_code();
    return code ? code : 255;
}

int main(int argc, char **argv) {
    size_t len = 0;
    for (int i = 1; i < argc; i++) len += strlen(argv[i]) + 1;
    uint8_t *buf = malloc(len + 1), *p = buf;
    for (int i = 1; i < argc; i++) {
        size_t n = strlen(argv[i]);
        memcpy(p, argv[i], n);
        p += n;
        *p++ = '\n';
    }
    int32_t rc = signals_run(buf, len);
    // 0 is what a trapped export returns; 100 + code is a normal return.
    return rc >= 100 ? rc - 100 : 101;
}
