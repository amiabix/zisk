//! `dot_f32`: exact dot product of two f32 vectors, rounded once to `f32` (experimental). The
//! semantics are `zisk_definitions::dot_f32_reference`, and the DotF32 air
//! (`precompiles/dot_bf16/pil/dot_f32.pil`) proves them.
//!
//! `b` is the address of a parameter block of six `u64` (`SyscallDotF32Params` in ziskos), the
//! layout of `dot_bf16`'s, with only what the air proves:
//!
//! ```text
//! [0] x address   [1] y address   [2] n, the number of values, even
//! [3] flags = 0   [4] block = 0   [5] out = 0
//! ```
//!
//! x and y are whole, aligned 64-bit words, two f32 per word, low half first, so the air reads
//! one word of each per row (2 multiply-adds). The minimal trace of a call is the 6-word
//! parameter block and the result, then x and y as words (`data_ext_len`), as for `dot_bf16`.
use zisk_definitions::{dot_f32_reference, DOT_F32_MAX_N};

use crate::{
    zisk_ops::OpStats, EmulationMode, InstContext, DOT_F32_MACS_PER_ROW, DOT_F32_ROW_COST,
};

/// f32 values per 64-bit word.
const PER_WORD: u64 = 2;

/// The checked parameter block of a `dot_f32` call.
struct DotF32Params {
    x: u64,
    y: u64,
    n: u64,
}

impl DotF32Params {
    fn words(&self) -> u64 {
        self.n / PER_WORD
    }
}

/// Checks the 6 words of a parameter block.
fn check_params(w: [u64; 6], ctx: &InstContext) -> DotF32Params {
    let [x, y, n, flags, block, out] = w;
    assert!(
        (flags, block, out) == (0, 0, 0)
            && n <= DOT_F32_MAX_N
            && n % PER_WORD == 0
            && (n == 0 || (x | y) & 0x7 == 0)
            && x.checked_add(4 * n).is_some()
            && y.checked_add(4 * n).is_some(),
        "dot_f32: needs flags=block=out=0, n even and at most 2^20, x and y 8-byte aligned in the \
         address space; got x=0x{x:08X}, y=0x{y:08X}, n={n}, flags={flags}, block={block}, \
         out=0x{out:08X} (PC:0x{:08X} STEP:{})",
        ctx.pc,
        ctx.step
    );
    DotF32Params { x, y, n }
}

fn dot_f32_params(ctx: &InstContext, addr: u64) -> DotF32Params {
    assert!(addr & 0x7 == 0, "dot_f32: parameter block 0x{addr:08X} is not 8-byte aligned");
    check_params(std::array::from_fn(|i| ctx.mem.read(addr + 8 * i as u64, 8)), ctx)
}

/// Reads `words` aligned words at `addr` as f32 bits, low half first.
fn read_f32(ctx: &InstContext, addr: u64, words: u64) -> Vec<u32> {
    (0..words)
        .flat_map(|w| {
            let v = ctx.mem.read(addr + 8 * w, 8);
            [v as u32, (v >> 32) as u32]
        })
        .collect()
}

pub fn opc_dot_f32(ctx: &mut InstContext) {
    match ctx.emulation_mode {
        EmulationMode::Mem => {
            let p = dot_f32_params(ctx, ctx.b);
            let x = read_f32(ctx, p.x, p.words());
            let y = read_f32(ctx, p.y, p.words());
            ctx.c = dot_f32_reference(&x, &y) as u64;
            ctx.flag = false;
        }
        EmulationMode::GenerateMemReads => {
            let p = dot_f32_params(ctx, ctx.b);
            let x = read_f32(ctx, p.x, p.words());
            let y = read_f32(ctx, p.y, p.words());
            let total = dot_f32_reference(&x, &y);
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
            // c is taken from the trace unchecked: the state machine proves it from the data
            let h = &ctx.precompiled.input_data;
            assert!(
                h.len() == 7,
                "dot_f32: minimal trace header has {} words, expected 7 (PC:0x{:08X} STEP:{})",
                h.len(),
                ctx.pc,
                ctx.step
            );
            let c = h[6];
            let p = check_params([h[0], h[1], h[2], h[3], h[4], h[5]], ctx);
            assert!(c >> 32 == 0, "dot_f32: minimal trace result 0x{c:X} is not f32 bits");
            ctx.data_ext_len = 2 * p.words() as usize;
            ctx.c = c;
            ctx.flag = false;
        }
    }
}

/// Unimplemented. DotF32 can only be called from the system call context via InstContext.
#[inline(always)]
pub fn op_dot_f32(_a: u64, _b: u64) -> (u64, bool) {
    unimplemented!("op_dot_f32() is not implemented");
}

/// Cost model: the parameter block and both vectors are read as aligned words, one air row per
/// word of each vector.
pub fn ops_dot_f32(ctx: &InstContext, stats: &mut dyn OpStats) {
    let p = dot_f32_params(ctx, ctx.b);
    stats.mem_align_read(ctx.b, 6);
    if p.n > 0 {
        stats.mem_align_read(p.x, p.words() as usize);
        stats.mem_align_read(p.y, p.words() as usize);
    }
    stats.set_variable_cost(p.n.div_ceil(DOT_F32_MACS_PER_ROW) * DOT_F32_ROW_COST);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RAM_ADDR;

    const P: u64 = RAM_ADDR;
    const X: u64 = RAM_ADDR + 0x100;
    const Y: u64 = RAM_ADDR + 0x200;

    fn ctx(mode: EmulationMode, params: [u64; 6], x: &[f32], y: &[f32]) -> InstContext {
        let mut ctx = InstContext::new();
        ctx.mem.add_write_section(RAM_ADDR, 0x1000);
        for (i, w) in params.iter().enumerate() {
            ctx.mem.write(P + 8 * i as u64, *w, 8);
        }
        for (i, (a, b)) in x.iter().zip(y).enumerate() {
            ctx.mem.write(X + 4 * i as u64, a.to_bits() as u64, 4);
            ctx.mem.write(Y + 4 * i as u64, b.to_bits() as u64, 4);
        }
        ctx.b = P;
        ctx.emulation_mode = mode;
        ctx
    }

    #[test]
    fn generate_then_consume_round_trips_and_matches_mem() {
        let x = [1.0f32, -2.5, 3.0e-30, 7.0, 1.0e20, -1.0e20];
        let y = [0.5f32, 4.0, 2.0e-10, -0.125, 3.0, 3.0];
        let params = [X, Y, 6, 0, 0, 0];
        let mut g = ctx(EmulationMode::GenerateMemReads, params, &x, &y);
        opc_dot_f32(&mut g);
        let mut m = ctx(EmulationMode::Mem, params, &x, &y);
        opc_dot_f32(&mut m);
        assert_eq!(g.c, m.c);
        let bits = |v: &[f32]| v.iter().map(|f| f.to_bits()).collect::<Vec<_>>();
        assert_eq!(m.c, dot_f32_reference(&bits(&x), &bits(&y)) as u64);
        let trace = g.precompiled.input_data.clone();
        let mut c = InstContext::new();
        c.emulation_mode = EmulationMode::ConsumeMemReads;
        c.precompiled.input_data = trace[..7].to_vec();
        opc_dot_f32(&mut c);
        assert_eq!((c.c, 7 + c.data_ext_len), (g.c, trace.len()));
    }

    #[test]
    #[should_panic(expected = "needs flags=block=out=0")]
    fn rejects_an_odd_n() {
        let mut c = InstContext::new();
        c.emulation_mode = EmulationMode::ConsumeMemReads;
        c.precompiled.input_data = vec![X, Y, 3, 0, 0, 0, 0];
        opc_dot_f32(&mut c);
    }
}
