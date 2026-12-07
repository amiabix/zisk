#include <assert.h>
#include <signal.h>
#include <stdint.h>
#include <sys/wait.h>
#include <unistd.h>
#include "../../src/dot_bf16/dot_bf16.h"

uint64_t chunk_size = 64;
static uint64_t params[6], x[1024], y[1024];
extern uint64_t call_mops(uint64_t *, uint64_t *, uint64_t *);
void check_dynamic_mtrace(void) { __builtin_trap(); }

static void check(unsigned n, uint64_t *second) {
    params[0] = (uintptr_t)x;
    params[1] = (uintptr_t)second;
    params[2] = n;
    uint64_t trace[8] = {0}, end;
    uint64_t result = call_mops(params, trace, &end);
    assert(result == dot_bf16_compute(params));
    uint64_t addresses[] = {(uintptr_t)params, params[0], params[1]};
    unsigned words[] = {6, n/4, n/4};
    unsigned at = 1;
    for (unsigned i = 0; i < 3; ++i) {
        uint64_t header = (1ULL << 63) | (14ULL << 32) | ((uint64_t)words[i] << 36) | addresses[i];
        if (LIGHT) header |= 1ULL << 62;
        assert(trace[at++] == header);
        if (!LIGHT) assert(trace[at++] == ((13ULL * 4 + 2) << 38));
    }
    assert(end == at && trace[0] == 0 && trace[end] == 0);
}
int main(void) {
    for (unsigned i=0; i<1024; ++i) {
        x[i] = UINT64_C(0x3f803f803f803f80);
        y[i] = UINT64_C(0xbf80bf80bf80bf80);
    }
    check(4, x); check(172, y); check(2560, y); check(4096, x);
    for (unsigned i=2; i<6; ++i) {
        pid_t child = fork();
        assert(child >= 0);
        if (!child) {
            uint64_t trace[8], end;
            params[i] = 1;
            call_mops(params, trace, &end);
            _exit(0);
        }
        int status;
        assert(waitpid(child, &status, 0) == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGILL);
    }
}
