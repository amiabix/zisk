//! Witness of the `DotBf16` air (`precompiles/dot_bf16/pil/dot_bf16.pil`): one call of n BF16
//! multiply-adds over max(n/4, 32) rows. Calls the air cannot prove (other parameters, ±∞/NaN
//! inputs, a ±∞ result) are rejected here with an explicit error, as they have no witness.

use std::marker::PhantomData;
use std::sync::Arc;

use proofman_common::{AirInstance, FromTrace, GenericTrace, ProofmanResult, SetupCtx};
use proofman_fields::PrimeField64;
use zisk_common::{OPERATION_BUS_DOT_BF16_DATA_SIZE, OPERATION_PRECOMPILED_BUS_DATA_SIZE, STEP};
use zisk_definitions::dot_bf16_reference;
use zisk_pil::{DotBf16TraceRowOps, ZISK_AIRGROUP_ID};
use zisk_precomp_common::{MemBusHelpers, MemProcessor, PrecompileMemInputs};

/// Largest n the air proves (`DOT_BF16_MAX_WORDS` in the PIL): n is a multiple of 4 in
/// [4, 4096], flags = block = out = 0.
pub const DOT_BF16_MAX_N: usize = 4096;
/// Accumulator bit of 2^-149, the least significant bit of an `f32` subnormal.
const MIN_U: i64 = 117;
/// Buckets of 16 accumulator bits: product positions are 0..=506.
const BUCKETS: usize = 32;
/// Limbs of the carry chain: M' < 2^(31 + 12 + 16·31 + 16) < 2^576 for n <= 4096.
const LIMBS: usize = BUCKETS + 4;

/// Rows of a call of `words` words of each vector: one word (4 multiply-adds) per row, and at
/// least one row per bucket.
pub fn dot_bf16_rows(words: usize) -> usize {
    words.max(BUCKETS)
}

/// One call from the operation bus: the header `[x, y, n, flags, block, out, c]`, then x and y as
/// n/4 words each.
#[derive(Clone, Debug)]
pub struct DotBf16Input {
    pub step: u64,
    /// Address of the parameter block.
    pub params: u64,
    pub x_addr: u64,
    pub y_addr: u64,
    pub c: u32,
    pub x: Vec<u64>,
    pub y: Vec<u64>,
}

impl DotBf16Input {
    /// Parses a call, rejecting what the air cannot prove.
    pub fn new(data: &[u64], data_ext: &[u64]) -> Result<Self, String> {
        if data.len() != OPERATION_BUS_DOT_BF16_DATA_SIZE {
            return Err(format!("dot_bf16: bus header of {} words", data.len()));
        }
        let h = &data[OPERATION_PRECOMPILED_BUS_DATA_SIZE..];
        let (n, flags, block, out) = (h[2], h[3], h[4], h[5]);
        if n == 0 || n % 4 != 0 || n > DOT_BF16_MAX_N as u64 || (flags, block, out) != (0, 0, 0) {
            return Err(format!(
                "dot_bf16 at step {}: the state machine proves only n a multiple of 4 in \
                 [4, 4096], flags=0, block=0, out=0, not n={n}, flags={flags}, block={block}, \
                 out={out}",
                data[STEP]
            ));
        }
        let words = n as usize / 4;
        if data_ext.len() != 2 * words {
            return Err(format!("dot_bf16: {} vector words, expected {}", data_ext.len(), 2 * words));
        }
        if h[6] >> 32 != 0 {
            return Err(format!("dot_bf16: result 0x{:X} is not f32 bits", h[6]));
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

/// The 4 BF16 values of a word, lowest first.
fn values(w: u64) -> [u16; 4] {
    std::array::from_fn(|j| (w >> (16 * j)) as u16)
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
pub(crate) struct Rounding {
    pub sums: [i128; BUCKETS],
    pub neg: bool,
    /// Least significant accumulator bit of the window, 16·ua + r.
    pub u: i64,
    pub digits: Vec<u64>,
    pub carries: Vec<i128>,
    /// The f32 bits the air proves.
    pub c: u32,
}

/// Decodes a finite BF16 value as `(sign, e, m)`, `None` for ±∞ and NaN.
fn decode(b: u16) -> Option<(bool, u64, u64)> {
    let e = ((b >> 7) & 0xff) as u64;
    (e != 0xff).then_some((b >> 15 == 1, e, (b & 0x7f) as u64))
}

/// Significand and max(e, 1) of a decoded value.
fn sig_ee((_, e, m): (bool, u64, u64)) -> (i128, i64) {
    (if e == 0 { m } else { 128 + m } as i128, e.max(1) as i64)
}

/// Computes the air's rounding of one call, or why the air cannot prove it.
pub(crate) fn round(x: &[u64], y: &[u64]) -> Result<Rounding, String> {
    let mut sums = [0i128; BUCKETS];
    for (&xw, &yw) in x.iter().zip(y) {
        for (a, b) in values(xw).into_iter().zip(values(yw)) {
            let (Some(a), Some(b)) = (decode(a), decode(b)) else {
                return Err("dot_bf16: a ±∞ or NaN input has no proof".into());
            };
            let ((sa, ea), (sb, eb)) = (sig_ee(a), sig_ee(b));
            let pos = ea + eb - 2;
            let v = (sa * sb) << (pos % 16);
            sums[(pos / 16) as usize] += if a.0 != b.0 { -v } else { v };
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
    let top = m.iter().rposition(|&d| d != 0).map(|k| 16 * k as i64 + 63 - m[k].leading_zeros() as i64);
    let u = top.map_or(MIN_U, |t| (t - 23).max(MIN_U));
    let (digits, carries) = chain(1 << (16 - u % 16));
    let a = (u / 16) as usize;
    let (g, gr) = (digits[a] >> 15, digits[a] & 0x7fff);
    let sticky = gr != 0 || digits[..a].iter().any(|&d| d != 0);
    let (h0, h1) = (digits[a + 1], digits[a + 2]);
    let ru = g == 1 && (sticky || h0 & 1 == 1);
    let c31 = (u - MIN_U) as u64 * (1 << 23) + h0 + (h1 << 16) + ru as u64;
    if c31 >= 0x7F80_0000 {
        return Err("dot_bf16: an f32 overflow (±∞ result) has no proof".into());
    }
    // A finite result is below 2^394 at the accumulator's scale, so ua <= 23 and the digits from
    // 26 up are 0: the window and the zero zone fit in the 32 rows of the shortest call
    assert!(a + 3 < BUCKETS && digits[a + 3..].iter().all(|&d| d == 0));
    assert_eq!(*carries.last().unwrap(), 0);
    let c = ((neg as u64) << 31 | c31) as u32;
    Ok(Rounding { sums, neg, u, digits, carries, c })
}

pub struct DotBf16SM<F: PrimeField64> {
    _phantom: PhantomData<F>,
}

impl<F: PrimeField64> DotBf16SM<F> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { _phantom: PhantomData })
    }

    /// The `dot_bf16_rows(n / 4)` rows of one call.
    pub fn fill_call<R: DotBf16TraceRowOps<F>>(
        input: &DotBf16Input,
        rows: &mut [R],
    ) -> Result<(), String> {
        let words = input.x.len();
        let len = dot_bf16_rows(words);
        assert_eq!(rows.len(), len);
        let r = round(&input.x, &input.y)?;
        if r.c != input.c {
            return Err(format!(
                "dot_bf16 at step {}: the result 0x{:08X} on the bus is not the proven 0x{:08X}",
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
                    row.set_m(i, m as _);
                    row.set_ee(i, e.max(1) as _);
                    row.set_hid(i, e != 0);
                }
                for j in 0..4 {
                    let ((sa, ea), (sb, eb)) = (sig_ee(vals[j]), sig_ee(vals[4 + j]));
                    let pos = ea + eb - 2;
                    let v = (sa * sb) << (pos % 16);
                    let sv = if vals[j].0 != vals[4 + j].0 { -v } else { v };
                    row.set_bk(j, (pos / 16) as _);
                    row.set_p2(j, (1u64 << (pos % 16)) as _);
                    row.set_v(j, v as _);
                    row.set_sv(j, fe::<F>(sv));
                }
            }

            let sk = if k < BUCKETS { r.sums[k] } else { 0 };
            let d = r.digits.get(k).copied().unwrap_or(0);
            let cy = r.carries.get(k).copied().unwrap_or(0);
            debug_assert_eq!(sk * sh as i128 * sgn + prev_carry, d as i128 + (cy << 16));
            let cc = (cy + (1 << 44)) as u64;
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
    pub(crate) fn padding<R: DotBf16TraceRowOps<F>>() -> R {
        let mut row = R::default();
        row.set_start(true);
        row.set_end(true);
        row
    }

    pub fn compute_witness<R: DotBf16TraceRowOps<F>, const NUM_ROWS: usize, const AIR_ID: usize>(
        &self,
        _sctx: &SetupCtx<F>,
        inputs: &[Vec<DotBf16Input>],
        trace_buffer: Vec<F>,
    ) -> ProofmanResult<AirInstance<F>> {
        let mut trace = GenericTrace::<R, NUM_ROWS, ZISK_AIRGROUP_ID, AIR_ID>::new_from_vec_zeroes(
            trace_buffer,
        )?;
        let rows = &mut trace.buffer;
        let mut offset = 0;
        for input in inputs.iter().flatten() {
            let len = dot_bf16_rows(input.x.len());
            assert!(offset + len <= rows.len(), "dot_bf16: inputs exceed the trace");
            Self::fill_call(input, &mut rows[offset..offset + len])
                .unwrap_or_else(|e| panic!("{e}"));
            offset += len;
        }
        rows[offset..].fill(Self::padding::<R>());
        Ok(AirInstance::new_from_trace(FromTrace::new(&mut trace)))
    }
}

impl<F: PrimeField64> PrecompileMemInputs for DotBf16SM<F> {
    /// The reads the air makes: the parameter block's 6 words, then x and y, at the call's step.
    fn generate<P: MemProcessor>(
        addr_main: u32,
        step_main: u64,
        data: &[u64],
        _only_counters: bool,
        mem: &mut P,
    ) {
        let (header, words) = data.split_at(OPERATION_BUS_DOT_BF16_DATA_SIZE);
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
        let last = 8 * (h[2] as u32 / 4).saturating_sub(1);
        mem.skip_addr_range(addr_main, addr_main + 40)
            && mem.skip_addr_range(h[0] as u32, h[0] as u32 + last)
            && mem.skip_addr_range(h[1] as u32, h[1] as u32 + last)
    }
}

/// The reference result of a call, for the checks against the emulator.
pub fn dot_bf16_expected(x: &[u64], y: &[u64]) -> u32 {
    let bf16 = |w: &[u64]| w.iter().flat_map(|&v| values(v)).collect::<Vec<u16>>();
    dot_bf16_reference(&bf16(x), &bf16(y), x.len() * 4, 0, None)
}
