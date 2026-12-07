// dot_f32 - experimental exact f32 dot product, rounded once to f32 (see
// core/src/operations/dot_f32.rs and zisk_definitions::dot_f32_reference, the reference this
// code must match bit for bit).
//
// Called through the wrappers in dot_f32.asm. The parameter block p holds six qwords: x address,
// y address, n (even), flags, block and out (all 0). The Rust emulator checks the parameters;
// this code trusts them.
//
// The sum is kept exactly, with the least significant bit 2^-298 (the product of two smallest
// f32 subnormals): in carry-save digits while adding, then as a 640-bit two's complement value,
// which is rounded once to f32, to nearest, ties to even. A zero sum gives +0.0; any infinite or
// NaN input gives the canonical NaN.

#include <stdint.h>
#include <string.h>
#include "dot_f32.h"

#define WORDS 10
#define LSB_EXP (-298)
#define F32_MIN_SUBNORMAL_BIT (-149 - LSB_EXP)
#define CANONICAL_NAN 0x7FC00000u
#define LIMBS (2 * WORDS)

// 20 signed 32-bit digits, each kept in an int64_t without propagating carries. A product
// (below 2^48, shifted by up to 31 bits) adds less than 2^32 to each of three digits, so a digit
// stays below 2^52 in absolute value for the at most 2^20 products of a call.
typedef struct
{
    int64_t d[LIMBS];
} lazy_t;

// Adds (or subtracts, if neg) sig (below 2^48) at bit position pos (0..506)
static inline void lazy_add(lazy_t *a, int neg, uint64_t sig, unsigned pos)
{
    unsigned i = pos / 32, off = pos % 32;
    unsigned __int128 v = (unsigned __int128)sig << off;   // below 2^79
    int64_t m = -(int64_t)neg;
    for (unsigned k = 0; k < 3; k++)
    {
        int64_t part = (int64_t)(uint32_t)(v >> (32 * k));
        a->d[i + k] += (part ^ m) - m;
    }
}

static uint32_t lazy_to_f32(const lazy_t *a)
{
    // Carries into a 640-bit two's complement value
    uint64_t w[WORDS], m[WORDS];
    uint32_t digits[LIMBS];
    int64_t carry = 0;
    for (unsigned k = 0; k < LIMBS; k++)
    {
        int64_t v = a->d[k] + carry;
        digits[k] = (uint32_t)v;
        carry = v >> 32;
    }
    for (unsigned k = 0; k < WORDS; k++)
        w[k] = (uint64_t)digits[2 * k] | ((uint64_t)digits[2 * k + 1] << 32);
    int neg = (int)(w[WORDS - 1] >> 63);
    if (neg)
    {
        uint64_t c = 1;
        for (unsigned k = 0; k < WORDS; k++)
        {
            m[k] = ~w[k] + c;
            c = c && m[k] == 0;
        }
    }
    else
    {
        memcpy(m, w, sizeof(m));
    }
    int top = -1;
    for (int k = WORDS - 1; k >= 0; k--)
    {
        if (m[k])
        {
            top = k * 64 + 63 - __builtin_clzll(m[k]);
            break;
        }
    }
    if (top < 0) return 0;
    int lsb = top - 23 > F32_MIN_SUBNORMAL_BIT ? top - 23 : F32_MIN_SUBNORMAL_BIT;
    int count = top - lsb + 1, i = lsb / 64, off = lsb % 64;
    uint64_t q = ((m[i] >> off) | ((off && i + 1 < WORDS) ? m[i + 1] << (64 - off) : 0))
        & ((1ull << count) - 1);
    int half = (m[(lsb - 1) / 64] >> ((lsb - 1) % 64)) & 1;
    int sticky = 0;
    for (int k = 0; k < (lsb - 1) / 64; k++) sticky |= m[k] != 0;
    if ((lsb - 1) % 64) sticky |= (m[(lsb - 1) / 64] & ((1ull << ((lsb - 1) % 64)) - 1)) != 0;
    if (half && (sticky || (q & 1)))
    {
        q += 1;
        if (q == (1ull << 24))
        {
            q = 1ull << 23;
            lsb += 1;
        }
    }
    uint32_t sign = (uint32_t)neg << 31;
    if (q < (1ull << 23)) return sign | (uint32_t)q;  // subnormal: lsb is 2^-149
    int biased = (lsb + LSB_EXP) + 23 + 127;
    if (biased >= 0xff) return sign | 0x7F800000u;
    return sign | ((uint32_t)biased << 23) | ((uint32_t)q & 0x7FFFFF);
}

uint32_t dot_f32_compute(const uint64_t *p)
{
    const uint32_t *x = (const uint32_t *)p[0], *y = (const uint32_t *)p[1];
    uint64_t n = p[2];
    lazy_t a;
    memset(&a, 0, sizeof(a));
    int special = 0;
    for (uint64_t i = 0; i < n; i++)
    {
        uint32_t bx = x[i], by = y[i];
        unsigned ex = (bx >> 23) & 0xff, ey = (by >> 23) & 0xff;
        int bad = ex == 0xff || ey == 0xff;
        special |= bad;
        uint64_t sx = (bx & 0x7FFFFF) | (ex ? 0x800000 : 0), sy = (by & 0x7FFFFF) | (ey ? 0x800000 : 0);
        // value = sig * 2^(ex' + ey' - 300) with e' = max(e, 1); bit 0 is 2^-298, so
        // pos = ex' + ey' - 2 (at most 506 for finite values)
        unsigned pos = bad ? 0 : (ex ? ex : 1) + (ey ? ey : 1) - 2;
        lazy_add(&a, (int)(((bx ^ by) >> 31) & 1), bad ? 0 : sx * sy, pos);
    }
    return special ? CANONICAL_NAN : lazy_to_f32(&a);
}

dot_f32_mtrace_ret dot_f32_mtrace_c(const uint64_t *p, uint64_t *trace)
{
    // Header: the 6 words of the parameter block and the result, then x and y as words
    uint64_t words = p[2] / 2;
    for (int i = 0; i < 6; i++) trace[i] = p[i];
    uint64_t *t = trace + 7;
    const uint64_t *x = (const uint64_t *)p[0], *y = (const uint64_t *)p[1];
    for (uint64_t i = 0; i < words; i++) *t++ = x[i];
    for (uint64_t i = 0; i < words; i++) *t++ = y[i];
    uint32_t result = dot_f32_compute(p);
    trace[6] = result;
    dot_f32_mtrace_ret r = { result, (uint64_t)(t - trace) };
    return r;
}
