//! Witness of the `DotF32` air (`precompiles/dot_bf16/pil/dot_f32.pil`): one call of n f32
//! multiply-adds over max(n/2, 34) rows. Calls the air cannot prove (other parameters, ±∞/NaN
//! inputs, a ±∞ result) are rejected here with an explicit error, as they have no witness.

use std::marker::PhantomData;
use std::sync::Arc;

use proofman_common::{AirInstance, FromTrace, GenericTrace, ProofmanResult, SetupCtx};
use proofman_fields::PrimeField64;
use zisk_common::{OPERATION_BUS_DOT_F32_DATA_SIZE, OPERATION_PRECOMPILED_BUS_DATA_SIZE, STEP};
use zisk_pil::{DotF32TraceRowOps, ZISK_AIRGROUP_ID};
use zisk_precomp_common::{MemBusHelpers, MemProcessor, PrecompileMemInputs};

/// Largest n the air proves (`DOT_F32_MAX_WORDS` in the PIL): n even in [2, 4096],
/// flags = block = out = 0.
pub const DOT_F32_MAX_N: usize = 4096;
/// Accumulator bit of 2^-149, the least significant bit of an `f32` subnormal.
const MIN_U: i64 = 149;
/// Buckets of 16 accumulator bits: product positions are 0..=506, and a product's three 16-bit
/// significand limbs go to its bucket and the next two.
const BUCKETS: usize = 34;
/// Limbs of the carry chain: M' < 2^(31 + 12 + 16·33 + 16) < 2^608 for n <= 4096.
const LIMBS: usize = BUCKETS + 4;

/// Rows of a call of `words` words of each vector: one word (2 multiply-adds) per row, and at
/// least one row per bucket.
pub fn dot_f32_rows(words: usize) -> usize {
    words.max(BUCKETS)
}

/// One call from the operation bus: the header `[x, y, n, flags, block, out, c]`, then x and y as
/// n/2 words each.
#[derive(Clone, Debug)]
pub struct DotF32Input {
    pub step: u64,
    /// Address of the parameter block.
    pub params: u64,
    pub x_addr: u64,
    pub y_addr: u64,
    pub c: u32,
    pub x: Vec<u64>,
    pub y: Vec<u64>,
}

impl DotF32Input {
    /// Parses a call, rejecting what the air cannot prove.
    pub fn new(data: &[u64], data_ext: &[u64]) -> Result<Self, String> {
        if data.len() != OPERATION_BUS_DOT_F32_DATA_SIZE {
            return Err(format!("dot_f32: bus header of {} words", data.len()));
        }
        let h = &data[OPERATION_PRECOMPILED_BUS_DATA_SIZE..];
        let (n, flags, block, out) = (h[2], h[3], h[4], h[5]);
        if n == 0 || n % 2 != 0 || n > DOT_F32_MAX_N as u64 || (flags, block, out) != (0, 0, 0) {
            return Err(format!(
                "dot_f32 at step {}: the state machine proves only n even in [2, 4096], flags=0, \
                 block=0, out=0, not n={n}, flags={flags}, block={block}, out={out}",
                data[STEP]
            ));
        }
        let words = n as usize / 2;
        if data_ext.len() != 2 * words {
            return Err(format!(
                "dot_f32: {} vector words, expected {}",
                data_ext.len(),
                2 * words
            ));
        }
        if h[6] >> 32 != 0 {
            return Err(format!("dot_f32: result 0x{:X} is not f32 bits", h[6]));
        }
        Ok(Self {
            step: data[STEP],
            params: data[3],
            x_addr: h[0],
            y_addr: h[1],
            c: h[6] as u32,
            x: data_ext[..words].to_vec(),
            y: data_ext[words..].to_vec(),
        })
    }
}

/// The 2 f32 values of a word, low half first.
fn values(w: u64) -> [u32; 2] {
    [w as u32, (w >> 32) as u32]
}

/// `v` (below 2^64 in magnitude) as a canonical field element.
fn fe<F: PrimeField64>(v: i128) -> u64 {
    let f = F::from_u64(v.unsigned_abs() as u64);
    if v < 0 { -f } else { f }.as_canonical_u64()
}

/// The field inverse of `v` as a canonical element, or 0 for 0.
fn inv<F: PrimeField64>(v: i128) -> u64 {
    let f = F::from_u64(fe::<F>(v));
    if f.is_zero() {
        0
    } else {
        f.inverse().as_canonical_u64()
    }
}

/// The values the air derives from a call: the bucket sums, the digits of M' and the rounding.
#[derive(Debug, PartialEq)]
pub(crate) struct F32Rounding {
    pub sums: [i128; BUCKETS],
    pub neg: bool,
    /// Least significant accumulator bit of the window, 16·ua + r.
    pub u: i64,
    pub digits: Vec<u64>,
    pub carries: Vec<i128>,
    /// The f32 bits the air proves.
    pub c: u32,
}

/// Decodes a finite f32 value as `(sign, e, m)`, `None` for ±∞ and NaN.
fn decode(b: u32) -> Option<(bool, u64, u64)> {
    let e = ((b >> 23) & 0xff) as u64;
    (e != 0xff).then_some((b >> 31 == 1, e, (b & 0x7f_ffff) as u64))
}

/// Significand and max(e, 1) of a decoded value.
fn sig_ee((_, e, m): (bool, u64, u64)) -> (i128, i64) {
    (if e == 0 { m } else { (1 << 23) + m } as i128, e.max(1) as i64)
}

/// A product's bucket, 2^(pos % 16) and significand limbs.
fn product(a: (bool, u64, u64), b: (bool, u64, u64)) -> (usize, i128, [i128; 3]) {
    let ((sa, ea), (sb, eb)) = (sig_ee(a), sig_ee(b));
    let pos = ea + eb - 2;
    let sig = sa * sb;
    ((pos / 16) as usize, 1 << (pos % 16), [sig & 0xffff, (sig >> 16) & 0xffff, sig >> 32])
}

/// Computes the air's rounding of one call, or why the air cannot prove it.
pub(crate) fn round_f32(x: &[u64], y: &[u64]) -> Result<F32Rounding, String> {
    let mut sums = [0i128; BUCKETS];
    for (&xw, &yw) in x.iter().zip(y) {
        for (a, b) in values(xw).into_iter().zip(values(yw)) {
            let (Some(a), Some(b)) = (decode(a), decode(b)) else {
                return Err("dot_f32: a ±∞ or NaN input has no proof".into());
            };
            let (bk, p2, limbs) = product(a, b);
            for (l, limb) in limbs.iter().enumerate() {
                sums[bk + l] += if a.0 != b.0 { -limb * p2 } else { limb * p2 };
            }
        }
    }
    // V = Σ S_k·2^(16k) is negative when carrying it into 16-bit digits leaves a negative carry
    let neg = sums.iter().fold(0i128, |carry, s| (carry + s).div_euclid(1 << 16)) < 0;
    let sgn = if neg { -1 } else { 1 };
    let chain = |shift: i128| -> (Vec<u64>, Vec<i128>) {
        let (mut digits, mut carries, mut carry) = (vec![], vec![], 0i128);
        for k in 0..LIMBS {
            let t = sums.get(k).map_or(0, |s| s * shift * sgn);
            let d = (t + carry).rem_euclid(1 << 16);
            carry = (t + carry - d) >> 16;
            digits.push(d as u64);
            carries.push(carry);
        }
        (digits, carries)
    };
    let (m, _) = chain(1);
    let top =
        m.iter().rposition(|&d| d != 0).map(|k| 16 * k as i64 + 63 - m[k].leading_zeros() as i64);
    let u = top.map_or(MIN_U, |t| (t - 23).max(MIN_U));
    let (digits, carries) = chain(1 << (16 - u % 16));
    let a = (u / 16) as usize;
    let (g, gr) = (digits[a] >> 15, digits[a] & 0x7fff);
    let sticky = gr != 0 || digits[..a].iter().any(|&d| d != 0);
    let (h0, h1) = (digits[a + 1], digits[a + 2]);
    let ru = g == 1 && (sticky || h0 & 1 == 1);
    let c31 = (u - MIN_U) as u64 * (1 << 23) + h0 + (h1 << 16) + ru as u64;
    if c31 >= 0x7F80_0000 {
        return Err("dot_f32: an f32 overflow (±∞ result) has no proof".into());
    }
    // A finite result is below 2^426 at the accumulator's scale, so ua <= 25 and the digits from
    // 28 up are 0: the window and the zero zone fit in the 34 rows of the shortest call
    assert!(a + 3 < BUCKETS && digits[a + 3..].iter().all(|&d| d == 0));
    assert_eq!(*carries.last().unwrap(), 0);
    let c = ((neg as u64) << 31 | c31) as u32;
    Ok(F32Rounding { sums, neg, u, digits, carries, c })
}

pub struct DotF32SM<F: PrimeField64> {
    _phantom: PhantomData<F>,
}

impl<F: PrimeField64> DotF32SM<F> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { _phantom: PhantomData })
    }

    /// The `dot_f32_rows(n / 2)` rows of one call.
    pub fn fill_call<R: DotF32TraceRowOps<F>>(
        input: &DotF32Input,
        rows: &mut [R],
    ) -> Result<(), String> {
        let words = input.x.len();
        let len = dot_f32_rows(words);
        assert_eq!(rows.len(), len);
        let r = round_f32(&input.x, &input.y)?;
        if r.c != input.c {
            return Err(format!(
                "dot_f32 at step {}: the result 0x{:08X} on the bus is not the proven 0x{:08X}",
                input.step, input.c, r.c
            ));
        }
        let a = (r.u / 16) as usize;
        let (g, gr) = (r.digits[a] >> 15, r.digits[a] & 0x7fff);
        let (h0, h1) = (r.digits[a + 1], r.digits[a + 2]);
        let sub = r.u == MIN_U;
        let low: u64 = r.digits[..a].iter().sum();
        let st = low + gr != 0;
        let ho = h0 & 1;
        let ru = g == 1 && (st || ho == 1);
        let c31 = r.c & 0x7fff_ffff;
        let z = (h0 + h1 + g + st as u64) as i128;
        let sh = 1u64 << (16 - r.u % 16);
        let sgn: i128 = if r.neg { -1 } else { 1 };

        let (mut ls, mut prev_carry) = (0u64, 0i128);
        for (k, row) in rows.iter_mut().enumerate() {
            let mac = k < words;
            row.set_in_use(true);
            row.set_start(k == 0);
            row.set_end(k == len - 1);
            row.set_mac(mac);
            row.set_call(k == 0);
            row.set_step(input.step);
            row.set_pw(input.params / 8);
            row.set_xw(input.x_addr / 8);
            row.set_yw(input.y_addr / 8);
            row.set_idx(k as u64);
            row.set_nr((words - k.min(words)) as u64);

            // Rows past the vectors read nothing: their operand columns stay 0
            if mac {
                let vals: Vec<(bool, u64, u64)> = values(input.x[k])
                    .into_iter()
                    .chain(values(input.y[k]))
                    .map(|b| decode(b).expect("checked by round"))
                    .collect();
                for (i, &(s, e, m)) in vals.iter().enumerate() {
                    row.set_sg(i, s);
                    row.set_e(i, e as _);
                    row.set_ml(i, (m & 0xffff) as _);
                    row.set_mh(i, (m >> 16) as _);
                    row.set_ee(i, e.max(1) as _);
                    row.set_hid(i, e != 0);
                }
                for j in 0..2 {
                    let (bk, p2, limbs) = product(vals[j], vals[2 + j]);
                    let neg = vals[j].0 != vals[2 + j].0;
                    row.set_bk(j, bk as _);
                    row.set_p2(j, p2 as _);
                    for (l, &limb) in limbs.iter().enumerate() {
                        let v = limb * p2;
                        row.set_pl(j, l, limb as _);
                        row.set_v(j, l, v as _);
                        row.set_sv(j, l, fe::<F>(if neg { -v } else { v }));
                    }
                }
            }

            let sk = if k < BUCKETS { r.sums[k] } else { 0 };
            let d = r.digits.get(k).copied().unwrap_or(0);
            let cy = r.carries.get(k).copied().unwrap_or(0);
            debug_assert_eq!(sk * sh as i128 * sgn + prev_carry, d as i128 + (cy << 16));
            let cc = (cy + (1 << 47)) as u64;
            row.set_sk(fe::<F>(sk));
            row.set_t(fe::<F>(sk * sh as i128));
            row.set_d(d as _);
            row.set_cy(fe::<F>(cy));
            row.set_all_cc(&[(cc & 0xffff) as _, ((cc >> 16) & 0xffff) as _, (cc >> 32) as _]);
            let (zl, zg, z0, z1) = (k < a, k == a, k == a + 1, k == a + 2);
            if zl {
                ls += d;
            }
            row.set_ls(ls);
            row.set_zl(zl);
            row.set_zg(zg);
            row.set_z0(z0);
            row.set_z1(z1);
            row.set_zz(k > a + 2);
            if zg {
                row.set_gr(gr as _);
                row.set_st_inv(inv::<F>((ls + gr) as i128));
            }
            prev_carry = cy;

            row.set_S(r.neg);
            row.set_G(g == 1);
            row.set_ST(st);
            row.set_HO(ho == 1);
            row.set_sub(sub);
            row.set_RU(ru);
            row.set_ua(a as u64);
            row.set_rsh((r.u % 16) as u64);
            row.set_sh(sh);
            row.set_hx(h0 >> 1);
            row.set_h1r(if sub { h1 } else { h1 - 128 });
            row.set_u_inv(inv::<F>((r.u - MIN_U) as i128));
            row.set_z_inv(inv::<F>(z));
            row.set_all_cl(&[(c31 & 0xffff) as _, (c31 >> 16) as _]);
        }
        Ok(())
    }

    /// A padding row: a call of one row, not in use.
    pub(crate) fn padding<R: DotF32TraceRowOps<F>>() -> R {
        let mut row = R::default();
        row.set_start(true);
        row.set_end(true);
        row
    }

    pub fn compute_witness<R: DotF32TraceRowOps<F>, const NUM_ROWS: usize, const AIR_ID: usize>(
        &self,
        _sctx: &SetupCtx<F>,
        inputs: &[Vec<DotF32Input>],
        trace_buffer: Vec<F>,
    ) -> ProofmanResult<AirInstance<F>> {
        let mut trace = GenericTrace::<R, NUM_ROWS, ZISK_AIRGROUP_ID, AIR_ID>::new_from_vec_zeroes(
            trace_buffer,
        )?;
        let rows = &mut trace.buffer;
        let mut offset = 0;
        for input in inputs.iter().flatten() {
            let len = dot_f32_rows(input.x.len());
            assert!(offset + len <= rows.len(), "dot_f32: inputs exceed the trace");
            Self::fill_call(input, &mut rows[offset..offset + len])
                .unwrap_or_else(|e| panic!("{e}"));
            offset += len;
        }
        rows[offset..].fill(Self::padding::<R>());
        Ok(AirInstance::new_from_trace(FromTrace::new(&mut trace)))
    }
}

impl<F: PrimeField64> PrecompileMemInputs for DotF32SM<F> {
    /// The reads the air makes: the parameter block's 6 words, then x and y, at the call's step.
    fn generate<P: MemProcessor>(
        addr_main: u32,
        step_main: u64,
        data: &[u64],
        _only_counters: bool,
        mem: &mut P,
    ) {
        let (header, words) = data.split_at(OPERATION_BUS_DOT_F32_DATA_SIZE);
        let h = &header[OPERATION_PRECOMPILED_BUS_DATA_SIZE..];
        for (i, v) in h[..6].iter().enumerate() {
            MemBusHelpers::mem_aligned_read(addr_main + 8 * i as u32, step_main, *v, mem);
        }
        let (x, y) = words.split_at(words.len() / 2);
        for (base, ws) in [(h[0], x), (h[1], y)] {
            for (k, v) in ws.iter().enumerate() {
                MemBusHelpers::mem_aligned_read(base as u32 + 8 * k as u32, step_main, *v, mem);
            }
        }
    }

    fn should_skip<P: MemProcessor>(addr_main: u32, data: &[u64], mem: &mut P) -> bool {
        let h = &data[OPERATION_PRECOMPILED_BUS_DATA_SIZE..];
        let last = 8 * (h[2] as u32 / 2).saturating_sub(1);
        mem.skip_addr_range(addr_main, addr_main + 40)
            && mem.skip_addr_range(h[0] as u32, h[0] as u32 + last)
            && mem.skip_addr_range(h[1] as u32, h[1] as u32 + last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zisk_definitions::dot_f32_reference;

    fn words(v: &[f32]) -> Vec<u64> {
        v.chunks(2).map(|p| p[0].to_bits() as u64 | (p[1].to_bits() as u64) << 32).collect()
    }

    /// The air's rounding equals the reference on random calls of every length class, on
    /// cancellations, subnormal results and the largest bucket sums.
    #[test]
    fn round_matches_the_reference() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let check = |x: &[f32], y: &[f32]| {
            let bits = |v: &[f32]| v.iter().map(|f| f.to_bits()).collect::<Vec<_>>();
            assert_eq!(
                round_f32(&words(x), &words(y)).unwrap().c,
                dot_f32_reference(&bits(x), &bits(y))
            );
        };
        for n in [2usize, 64, 768, 3072, 4096] {
            for _ in 0..20 {
                let v: Vec<f32> = (0..2 * n)
                    .map(|_| {
                        let r = next();
                        let m = (r >> 40) as i32 - (1 << 23);
                        m as f32 * f32::from_bits((((r >> 8) % 60) as u32 + 70) << 23) / 8_388_608.0
                    })
                    .collect();
                check(&v[..n], &v[n..]);
            }
        }
        let mut x: Vec<f32> =
            (1..=85).map(|i| i as f32).chain((1..=85).map(|i| -(i as f32))).collect();
        x.extend([f32::from_bits(3), 0.0]);
        check(&x, &vec![1.0; 172]);
        check(&vec![f32::from_bits(0x00ff_ffff); 4096], &vec![f32::from_bits(0x087f_ffff); 4096]);
        check(&[1e30, -1e30], &[1e8, 1e8]);
    }

    /// Fills the rows of the calls `tests/dot_f32_constraints.cjs` writes to
    /// `target/pilc/dot_f32_calls.txt` (one call per line: step, then x then y as f32 bits) and
    /// writes them, one row per line, to `target/pilc/dot_f32_rust_rows.txt`, for the script to
    /// compare with its own witness and the compiled air.
    #[test]
    #[ignore = "needs the calls written by tests/dot_f32_constraints.cjs"]
    fn write_rows_for_the_constraint_check() {
        use proofman_fields::Goldilocks as F;
        use zisk_pil::DotF32TraceRow;
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/pilc");
        let mut out = String::new();
        for line in std::fs::read_to_string(format!("{dir}/dot_f32_calls.txt")).unwrap().lines() {
            let v: Vec<u64> = line.split(' ').map(|t| t.parse().unwrap()).collect();
            let (step, vals) = (v[0], &v[1..]);
            let n = vals.len() / 2;
            let pack = |h: &[u64]| h.chunks(2).map(|p| p[0] | p[1] << 32).collect::<Vec<_>>();
            let (x, y) = (pack(&vals[..n]), pack(&vals[n..]));
            let c = round_f32(&x, &y).unwrap().c;
            let input = DotF32Input {
                step,
                params: 8 * (1000 + step),
                x_addr: 8 * (2000 + 4096 * step),
                y_addr: 8 * (9000 + 4096 * step),
                c,
                x,
                y,
            };
            let mut rows = vec![DotF32TraceRow::<F>::default(); dot_f32_rows(n / 2)];
            DotF32SM::<F>::fill_call(&input, &mut rows).unwrap();
            let width = std::mem::size_of::<DotF32TraceRow<F>>() / 8;
            // SAFETY: the unpacked row is `repr(C)` of `width` field elements
            let flat: &[F] = unsafe {
                std::slice::from_raw_parts(rows.as_ptr() as *const F, rows.len() * width)
            };
            for row in flat.chunks(width) {
                let cells: Vec<String> =
                    row.iter().map(|f| f.as_canonical_u64().to_string()).collect();
                out += &cells.join(",");
                out.push('\n');
            }
        }
        std::fs::write(format!("{dir}/dot_f32_rust_rows.txt"), out).unwrap();
    }

    #[test]
    fn rejects_what_the_air_cannot_prove() {
        assert!(round_f32(&words(&[f32::NAN, 1.0]), &words(&[1.0, 1.0])).is_err());
        assert!(round_f32(&words(&[3e38, 3e38]), &words(&[1.0, 1.0])).is_err());
    }
}
