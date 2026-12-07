//! `dot_bf16`: exact dot product of two BF16 vectors, rounded once to `f32` (experimental,
//! emulator only). The semantics are in `zisk_definitions::dot_bf16` and in
//! `precompiles/dot_bf16/README.md`.
//!
//! `b` is the address of a parameter block of six `u64` (`SyscallDotBf16Params` in ziskos):
//!
//! ```text
//! [0] x address   [1] y address   [2] n, the number of values
//! [3] flags: 0 = x is BF16; 1 = x is MXFP4 (E2M1 values, an E8M0 scale per 32);
//!     2 = x is NVFP4 (E2M1 values, an E4M3 scale per 16). y is always BF16
//! [4] block: values per block, 0 for one block of n values
//! [5] out: address of n/block f32 block results (u32 bits), or 0 for none
//! [6] with flags 1 and 2 only: address of x's scales, one byte per FP4 block
//! ```
//!
//! The result `c` is the `f32` bits of `Σ x[i]·y[i]`, computed exactly and rounded once to
//! nearest even; the result of each block is written to `out` when it is not 0. With FP4 weights
//! `x[i]` is `e2m1(x[i]) · scale[i / 32 or 16]`; an NVFP4 per-tensor scale is left to the caller.
//!
//! The vectors, the scales, each block and `out` are made of whole, aligned 64-bit words, so the
//! planned state machine can read one word of BF16 values per row (4 multiply-adds): the
//! addresses 8-byte aligned (unless `n` is 0), `n` and `block` multiples of 4, or of the FP4
//! block (32 or 16), and `n` at most 2^20. A last, partial word of scales is read in full and its
//! extra bytes are ignored. The modes of this emulator that generate or consume proof inputs
//! support only BF16 weights (flags 0) with no block results (out 0), and panic otherwise.
//!
//! The minimal trace of one call, as for `dot_f8`, is a header of `input_size` = 7 words (the
//! first 6 words of the parameter block and the result), followed by the data as words
//! (`data_ext_len`):
//!
//! ```text
//! flags 0:     x, y, n, flags, block, out, c, x as words, y as words
//! flags 1, 2:  x, y, n, flags, block, out, c, scales address, x as words (n/16),
//!              scales as words (n/32 or n/16 bytes, rounded up to words), y as words
//! ```

use zisk_definitions::{
    dot_bf16_fp4_block, dot_bf16_fp4_reference, dot_bf16_reference, DOT_BF16_FLAGS_BF16,
    DOT_BF16_FLAGS_MXFP4, DOT_BF16_FLAGS_NVFP4, DOT_BF16_MAX_N,
};

use crate::{
    zisk_ops::OpStats, EmulationMode, InstContext, DOT_BF16_MACS_PER_ROW, DOT_BF16_ROW_COST,
};

/// BF16 values per 64-bit word.
const PER_WORD: u64 = 4;

/// The checked parameter block of a `dot_bf16` call.
struct DotBf16Params {
    x: u64,
    y: u64,
    n: u64,
    flags: u64,
    block: u64,
    out: u64,
    /// The FP4 weights' scales (flags 1 and 2), else 0.
    scales: u64,
}

impl DotBf16Params {
    fn is_fp4(&self) -> bool {
        self.flags != DOT_BF16_FLAGS_BF16
    }

    /// Words of the BF16 vector `y` (and of `x` with flags 0).
    fn words(&self) -> u64 {
        self.n / PER_WORD
    }

    /// Words of the FP4 vector `x`: 16 values per word.
    fn fp4_words(&self) -> u64 {
        self.n / 16
    }

    /// Bytes of scales, one per FP4 block.
    fn scale_bytes(&self) -> u64 {
        self.n / dot_bf16_fp4_block(self.flags) as u64
    }

    /// Words holding the scales; a last, partial word is read in full.
    fn scale_words(&self) -> u64 {
        self.scale_bytes().div_ceil(8)
    }

    fn blocks(&self) -> u64 {
        if self.n == 0 {
            0
        } else {
            self.n / self.block
        }
    }
}

/// Reads and checks the parameter block at `addr`: 6 words, or 7 for FP4 weights.
fn dot_bf16_params(ctx: &InstContext, addr: u64) -> DotBf16Params {
    assert!(addr & 0x7 == 0, "dot_bf16: parameter block 0x{addr:08X} is not 8-byte aligned");
    let w: [u64; 6] = std::array::from_fn(|i| ctx.mem.read(addr + 8 * i as u64, 8));
    let scales = if w[3] == DOT_BF16_FLAGS_BF16 { 0 } else { ctx.mem.read(addr + 48, 8) };
    check_params(w, scales, ctx)
}

/// Checks the first 6 words of a parameter block and the scales address (0 for BF16 weights).
fn check_params(w: [u64; 6], scales: u64, ctx: &InstContext) -> DotBf16Params {
    let where_ = || format!("(PC:0x{:08X} STEP:{})", ctx.pc, ctx.step);
    let [x, y, n, flags, block, out] = w;
    assert!(
        flags == DOT_BF16_FLAGS_BF16
            || flags == DOT_BF16_FLAGS_MXFP4
            || flags == DOT_BF16_FLAGS_NVFP4,
        "dot_bf16: flags={flags} must be 0 (BF16), 1 (MXFP4) or 2 (NVFP4) {}",
        where_()
    );
    let block = if block == 0 { n } else { block };
    // Values per unit: a word of BF16 (4), or a whole FP4 block (32 or 16)
    let unit =
        if flags == DOT_BF16_FLAGS_BF16 { PER_WORD } else { dot_bf16_fp4_block(flags) as u64 };
    // With n = 0 nothing is read or written, so any addresses are accepted (Rust's empty slices
    // have dangling, unaligned pointers)
    assert!(
        n == 0 || ((x | y | out | scales) & 0x7 == 0),
        "dot_bf16: x=0x{x:08X}, y=0x{y:08X}, out=0x{out:08X} and scales=0x{scales:08X} must be \
         8-byte aligned {}",
        where_()
    );
    assert!(
        n <= DOT_BF16_MAX_N && n % unit == 0 && (n == 0 || (block % unit == 0 && n % block == 0)),
        "dot_bf16: n={n} must be at most 2^20 and a multiple of {unit}, and block={block} a \
         multiple of {unit} dividing n {}",
        where_()
    );
    DotBf16Params { x, y, n, flags, block, out, scales }
}

/// The calls the minimal trace supports: BF16 weights (flags 0), no block results (out 0), and
/// both vectors inside the address space.
fn assert_traceable(p: &DotBf16Params, ctx: &InstContext) {
    assert!(
        p.flags == DOT_BF16_FLAGS_BF16
            && p.out == 0
            && p.x.checked_add(2 * p.n).is_some()
            && p.y.checked_add(2 * p.n).is_some(),
        "dot_bf16: the minimal trace supports only flags=0 and out=0, with x and y in the address \
         space; got flags={}, out=0x{:08X}, x=0x{:08X}, y=0x{:08X}, n={} (PC:0x{:08X} STEP:{})",
        p.flags,
        p.out,
        p.x,
        p.y,
        p.n,
        ctx.pc,
        ctx.step
    );
}

/// Reads `words` aligned words at `addr` as bytes.
fn read_bytes(ctx: &InstContext, addr: u64, words: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 * words as usize);
    for w in 0..words {
        v.extend_from_slice(&ctx.mem.read(addr + 8 * w, 8).to_le_bytes());
    }
    v
}

/// Reads `words` aligned words at `addr` as BF16 values.
fn read_bf16(ctx: &InstContext, addr: u64, words: u64) -> Vec<u16> {
    read_bytes(ctx, addr, words).chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect()
}

pub fn opc_dot_bf16(ctx: &mut InstContext) {
    match ctx.emulation_mode {
        EmulationMode::Mem => {
            let p = dot_bf16_params(ctx, ctx.b);
            let y = read_bf16(ctx, p.y, p.words());
            let mut results = vec![0u32; p.blocks() as usize];
            let (n, block) = (p.n as usize, p.block as usize);
            let total = if p.is_fp4() {
                let x = read_bytes(ctx, p.x, p.fp4_words());
                let scales = read_bytes(ctx, p.scales, p.scale_words());
                dot_bf16_fp4_reference(p.flags, &x, &scales, &y, n, block, Some(&mut results))
            } else {
                let x = read_bf16(ctx, p.x, p.words());
                dot_bf16_reference(&x, &y, n, block, Some(&mut results))
            };
            if p.out != 0 {
                // Two f32 results per word, the first one in the low half
                for (w, pair) in results.chunks(2).enumerate() {
                    let lo = pair[0] as u64;
                    let hi = pair.get(1).map_or(0, |&r| r as u64);
                    if pair.len() == 2 {
                        ctx.mem.write(p.out + 8 * w as u64, lo | hi << 32, 8);
                    } else {
                        ctx.mem.write(p.out + 8 * w as u64, lo, 4);
                    }
                }
            }
            ctx.c = total as u64;
            ctx.flag = false;
        }
        EmulationMode::GenerateMemReads => {
            // The minimal trace of the assembly emulator (dot_bf16_mtrace_c): the parameter
            // block's first 6 words as read, c, then x and y as words
            let p = dot_bf16_params(ctx, ctx.b);
            assert_traceable(&p, ctx);
            let x = read_bf16(ctx, p.x, p.words());
            let y = read_bf16(ctx, p.y, p.words());
            let total = dot_bf16_reference(&x, &y, p.n as usize, p.block as usize, None);
            let data = &mut ctx.precompiled.input_data;
            data.clear();
            data.extend((0..6).map(|i| ctx.mem.read(ctx.b + 8 * i, 8)));
            data.push(total as u64);
            ctx.mem.push_from_mem(data, p.x, 8 * p.words());
            ctx.mem.push_from_mem(data, p.y, 8 * p.words());
            ctx.precompiled.output_data.clear();
            ctx.precompiled.step = ctx.step;
            ctx.c = total as u64;
            ctx.flag = false;
        }
        EmulationMode::ConsumeMemReads => {
            // input_data is the 7-word header; x and y follow it in the trace, n/4 words each,
            // and go to the operation bus as data_ext. c is taken from the trace unchecked: the
            // state machine proves it from the data
            let h = &ctx.precompiled.input_data;
            assert!(
                h.len() == 7,
                "dot_bf16: minimal trace header has {} words, expected 7 (PC:0x{:08X} STEP:{})",
                h.len(),
                ctx.pc,
                ctx.step
            );
            let c = h[6];
            let p = check_params([h[0], h[1], h[2], h[3], h[4], h[5]], 0, ctx);
            assert_traceable(&p, ctx);
            assert!(
                c >> 32 == 0,
                "dot_bf16: minimal trace result 0x{c:X} is not f32 bits (PC:0x{:08X} STEP:{})",
                ctx.pc,
                ctx.step
            );
            ctx.data_ext_len = 2 * p.words() as usize;
            ctx.c = c;
            ctx.flag = false;
        }
    }
}

/// Unimplemented. DotBf16 can only be called from the system call context via InstContext.
#[inline(always)]
pub fn op_dot_bf16(_a: u64, _b: u64) -> (u64, bool) {
    unimplemented!("op_dot_bf16() is not implemented");
}

/// Cost model: the parameter block and the vectors (and FP4 scales) are read as aligned 64-bit
/// words, the block results are written as words, and the planned state machine uses one row per
/// 4 multiply-adds, that is per word of BF16 values, whatever the weights' format.
pub fn ops_dot_bf16(ctx: &InstContext, stats: &mut dyn OpStats) {
    let p = dot_bf16_params(ctx, ctx.b);
    stats.mem_align_read(ctx.b, if p.is_fp4() { 7 } else { 6 });
    if p.n > 0 {
        if p.is_fp4() {
            stats.mem_align_read(p.x, p.fp4_words() as usize);
            stats.mem_align_read(p.scales, p.scale_words() as usize);
        } else {
            stats.mem_align_read(p.x, p.words() as usize);
        }
        stats.mem_align_read(p.y, p.words() as usize);
        if p.out != 0 {
            stats.mem_align_write(p.out, p.blocks().div_ceil(2) as usize);
        }
    }
    stats.set_variable_cost(p.n.div_ceil(DOT_BF16_MACS_PER_ROW) * DOT_BF16_ROW_COST);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RAM_ADDR;

    const P: u64 = RAM_ADDR;
    const X: u64 = RAM_ADDR + 0x100;
    const Y: u64 = RAM_ADDR + 0x200;

    /// A context in `mode` with the parameter block at `P`, x at `X` and y at `Y`.
    fn ctx(mode: EmulationMode, params: [u64; 6], x: &[u16], y: &[u16]) -> InstContext {
        let mut ctx = InstContext::new();
        ctx.mem.add_write_section(RAM_ADDR, 0x1000);
        for (i, w) in params.iter().enumerate() {
            ctx.mem.write(P + 8 * i as u64, *w, 8);
        }
        for (i, (a, b)) in x.iter().zip(y).enumerate() {
            ctx.mem.write(X + 2 * i as u64, *a as u64, 2);
            ctx.mem.write(Y + 2 * i as u64, *b as u64, 2);
        }
        ctx.b = P;
        ctx.emulation_mode = mode;
        ctx
    }

    fn bf16(v: &[f32]) -> Vec<u16> {
        v.iter().map(|&f| zisk_definitions::bf16_from_f32(f)).collect()
    }

    fn words(v: &[u16]) -> Vec<u64> {
        v.chunks(4).map(|c| c.iter().rev().fold(0, |w, &b| w << 16 | b as u64)).collect()
    }

    /// Runs Generate, then Consume on the header it produced; returns the generated trace.
    fn round_trip(params: [u64; 6], x: &[u16], y: &[u16]) -> Vec<u64> {
        let mut g = ctx(EmulationMode::GenerateMemReads, params, x, y);
        opc_dot_bf16(&mut g);
        let mut m = ctx(EmulationMode::Mem, params, x, y);
        opc_dot_bf16(&mut m);
        assert_eq!(g.c, m.c);
        let trace = g.precompiled.input_data.clone();
        let mut c = InstContext::new();
        c.emulation_mode = EmulationMode::ConsumeMemReads;
        c.precompiled.input_data = trace[..7].to_vec();
        opc_dot_bf16(&mut c);
        assert_eq!(c.c, g.c);
        assert_eq!(7 + c.data_ext_len, trace.len());
        trace
    }

    #[test]
    fn the_trace_is_the_header_then_x_and_y_as_words() {
        let x = bf16(&[1.0, -2.0, 0.5, 3.0, 1e-3, 7.0, -0.25, 2.0]);
        let y = bf16(&[4.0, 1.5, -8.0, 0.125, 2.0, -1.0, 16.0, 3.0]);
        for block in [0, 4, 8] {
            let params = [X, Y, 8, 0, block, 0];
            let trace = round_trip(params, &x, &y);
            let c = dot_bf16_reference(&x, &y, 8, 0, None) as u64;
            let mut want = params.to_vec();
            want.push(c);
            want.extend(words(&x));
            want.extend(words(&y));
            assert_eq!(trace, want);
        }
    }

    #[test]
    fn an_empty_call_has_only_the_header() {
        assert_eq!(round_trip([X, Y, 0, 0, 0, 0], &[], &[]), vec![X, Y, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_nan_input_gives_the_canonical_nan_in_the_trace() {
        let x = bf16(&[1.0, f32::INFINITY, 0.5, 3.0]);
        let y = bf16(&[1.0; 4]);
        assert_eq!(round_trip([X, Y, 4, 0, 0, 0], &x, &y)[6], 0x7FC0_0000);
    }

    #[test]
    fn consume_takes_c_from_the_trace_unchecked() {
        // A wrong c passes through to the bus: the state machine, not the replay, rejects it
        let mut c = InstContext::new();
        c.emulation_mode = EmulationMode::ConsumeMemReads;
        c.precompiled.input_data = vec![X, Y, 4, 0, 0, 0, 0x1234_5678];
        opc_dot_bf16(&mut c);
        assert_eq!((c.c, c.data_ext_len), (0x1234_5678, 2));
    }

    fn consume(header: Vec<u64>) {
        let mut c = InstContext::new();
        c.emulation_mode = EmulationMode::ConsumeMemReads;
        c.precompiled.input_data = header;
        opc_dot_bf16(&mut c);
    }

    #[test]
    #[should_panic(expected = "header has 6 words")]
    fn consume_rejects_a_truncated_header() {
        consume(vec![X, Y, 4, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "is not f32 bits")]
    fn consume_rejects_a_c_wider_than_f32() {
        consume(vec![X, Y, 4, 0, 0, 0, 1 << 32]);
    }

    #[test]
    #[should_panic(expected = "must be at most 2^20")]
    fn consume_rejects_n_not_a_multiple_of_4() {
        consume(vec![X, Y, 6, 0, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "must be at most 2^20")]
    fn consume_rejects_n_over_the_maximum() {
        consume(vec![X, Y, DOT_BF16_MAX_N + 4, 0, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "must be 8-byte aligned")]
    fn consume_rejects_unaligned_vectors() {
        consume(vec![X + 2, Y, 4, 0, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "address space")]
    fn consume_rejects_a_vector_past_the_address_space() {
        consume(vec![X, u64::MAX - 7, 4, 0, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "supports only flags=0 and out=0")]
    fn consume_rejects_fp4_weights() {
        consume(vec![X, Y, 32, 1, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "supports only flags=0 and out=0")]
    fn consume_rejects_block_results() {
        consume(vec![X, Y, 4, 0, 0, RAM_ADDR + 0x300, 0]);
    }

    #[test]
    #[should_panic(expected = "supports only flags=0 and out=0")]
    fn generate_rejects_block_results() {
        let v = bf16(&[1.0; 4]);
        opc_dot_bf16(&mut ctx(EmulationMode::GenerateMemReads, [X, Y, 4, 0, 0, P + 0x300], &v, &v));
    }

    #[test]
    #[should_panic(expected = "supports only flags=0 and out=0")]
    fn generate_rejects_fp4_weights() {
        let v = bf16(&[1.0; 32]);
        let mut c = ctx(EmulationMode::GenerateMemReads, [X, Y, 32, 1, 0, 0], &v[..16], &v);
        c.mem.write(P + 48, RAM_ADDR + 0x400, 8);
        opc_dot_bf16(&mut c);
    }
}
