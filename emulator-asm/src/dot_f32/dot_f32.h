#ifndef DOT_F32_H
#define DOT_F32_H

#include <stdint.h>

// Returned in rax (result, f32 bits) and rdx (words appended to the minimal trace)
typedef struct
{
    uint64_t result;
    uint64_t words;
} dot_f32_mtrace_ret;

// Computes the dot product described by the parameter block p (see dot_f32.c) and returns the
// f32 bits of the result.
uint32_t dot_f32_compute(const uint64_t *p);

// dot_f32_compute, also writing the minimal trace of the call at trace.
dot_f32_mtrace_ret dot_f32_mtrace_c(const uint64_t *p, uint64_t *trace);

#endif
