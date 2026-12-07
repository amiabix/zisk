use proofman_fields::{Goldilocks, PrimeField64};
use zisk_common::{
    ChunkId, OPERATION_BUS_DOT_BF16_DATA_SIZE, OPERATION_PRECOMPILED_BUS_DATA_SIZE, STEP,
};
use zisk_definitions::bf16_from_f32;
use zisk_pil::DotBf16TraceRow;

use crate::*;

type F = Goldilocks;

/// Words of each vector in the calls the stories260K BF16 guest makes (n = 64 and n = 172, see
/// `examples/llama2/common/src/model.rs`), and in a Qwen3-4B hidden-size row (n = 2560).
const SHORT: usize = 16;
const W2: usize = 43;
const LONG: usize = 640;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 16
    }
    /// A finite BF16 with biased exponent in `lo..=hi`.
    fn bf16(&mut self, lo: u64, hi: u64) -> u64 {
        let e = lo + self.next() % (hi - lo + 1);
        (self.next() & 1) << 15 | e << 7 | self.next() & 0x7f
    }
    fn words(&mut self, n: usize, lo: u64, hi: u64) -> Vec<u64> {
        (0..n).map(|_| (0..4).fold(0, |w, j| w | self.bf16(lo, hi) << (16 * j))).collect()
    }
}

fn negate(w: &[u64]) -> Vec<u64> {
    w.iter().map(|v| v ^ 0x8000_8000_8000_8000).collect()
}

/// The bus payload of a call; `c` from the reference unless given.
fn bus(x: &[u64], y: &[u64], n: u64, c: Option<u32>) -> (Vec<u64>, Vec<u64>) {
    let mut data = vec![0u64; OPERATION_BUS_DOT_BF16_DATA_SIZE];
    data[3] = 0x1000;
    data[STEP] = 77;
    let c = c.unwrap_or_else(|| dot_bf16_expected(x, y)) as u64;
    data[OPERATION_PRECOMPILED_BUS_DATA_SIZE..].copy_from_slice(&[0x2000, 0x8000, n, 0, 0, 0, c]);
    (data, [x, y].concat())
}

fn input(x: &[u64], y: &[u64]) -> DotBf16Input {
    let (data, ext) = bus(x, y, 4 * x.len() as u64, None);
    DotBf16Input::new(&data, &ext).unwrap()
}

/// The air's rounding of x·y must be the reference's, and the call must fill.
fn check(x: &[u64], y: &[u64]) -> u32 {
    let expected = dot_bf16_expected(x, y);
    assert_eq!(round(x, y).unwrap().c, expected);
    let mut rows = vec![DotBf16TraceRow::<F>::default(); dot_bf16_rows(x.len())];
    DotBf16SM::<F>::fill_call(&input(x, y), &mut rows).unwrap();
    expected
}

#[test]
fn rows_per_call() {
    assert_eq!([1, SHORT, 32, W2, LONG, 1024].map(dot_bf16_rows), [32, 32, 32, 43, 640, 1024]);
}

#[test]
fn random_rows_match_the_reference() {
    let mut rng = Rng(1);
    // Model-like spans, wide spans, and the whole finite range including subnormals
    for words in [1, SHORT, W2, LONG, 1024] {
        for (lo, hi) in [(110, 130), (120, 127), (90, 140), (0, 254), (0, 20), (200, 254)] {
            for _ in 0..4 {
                let (x, y) = (rng.words(words, lo, hi), rng.words(words, lo, hi));
                if round(&x, &y).is_ok() {
                    check(&x, &y);
                } else {
                    // Only an overflowing sum is refused, and the reference gives ±∞ for it
                    assert_eq!(dot_bf16_expected(&x, &y) & 0x7fff_ffff, 0x7f80_0000);
                }
            }
        }
    }
}

#[test]
fn edge_results() {
    for words in [SHORT, W2, LONG] {
        let mut rng = Rng(2);
        let x = rng.words(words, 100, 140);
        let y = rng.words(words, 100, 140);
        // Exact cancellation: +0.0
        let h = words / 2;
        let both = |a: &[u64], b: &[u64]| [&a[..h], &b[..h]].concat();
        assert_eq!(check(&both(&x, &x), &both(&y, &negate(&y))), 0);
        assert_eq!(check(&vec![0; words], &y), 0);
        // Negating x negates the result
        let c = check(&x, &y);
        assert_ne!(c, 0);
        assert_eq!(check(&negate(&x), &y), c ^ 0x8000_0000);
        // Subnormal operands and results, and underflow to ±0
        let tiny = vec![0x0001_0001_0001_0001u64; words];
        assert_eq!(check(&tiny, &tiny), 0);
        assert_eq!(check(&negate(&tiny), &tiny), 0x8000_0000);
        check(&rng.words(words, 1, 30), &rng.words(words, 1, 70));
        // One product at the f32 subnormal boundary: 2^-75 · 2^-74 = 2^-149
        let mut a = vec![0u64; words];
        let mut b = vec![0u64; words];
        a[0] = 0x1a00; // 2^-75 = 2^(52 - 127)
        b[0] = 0x1a80; // 2^-74
        assert_eq!(check(&a, &b), 1);
        // A carry out of the window: 2^24 - 1/2 products of ulp-sized values round to 2^24
        b[0] = 0x3f80; // 1.0
        a[0] = 0x4b80; // 2^24
        a[1] = 0xbf80; // -1.0
        b[1] = 0x3f00; // 0.5
        assert_eq!(check(&a, &b), 0x4b80_0000);
        // The largest finite results, near the top bucket: 2^127·(2 - 2^-7) and its ulp below
        let mut a = vec![0u64; words];
        let mut b = vec![0u64; words];
        (a[0], b[0]) = (0x7f7f, 0x3f80);
        assert_eq!(check(&a, &b), 0x7f7f_0000);
        // The last word only: a short call reads its whole vectors
        let mut a = vec![0u64; words];
        let mut b = vec![0u64; words];
        (a[words - 1], b[words - 1]) = (0x3f80 << 48, 0x4000 << 48);
        assert_eq!(check(&a, &b), 0x4000_0000);
    }
}

#[test]
fn unprovable_calls_are_rejected() {
    let mut rng = Rng(3);
    let (x, y) = (rng.words(LONG, 120, 130), rng.words(LONG, 120, 130));
    // A length the bus vectors don't have, a length that isn't a whole word, none, too many
    for n in [2048, 2556, 0, 6] {
        let (data, ext) = bus(&x, &y, n, None);
        assert!(DotBf16Input::new(&data, &ext).is_err(), "n={n}");
    }
    let big = rng.words(1025, 120, 130);
    let (data, ext) = bus(&big, &big, 4100, None);
    assert!(DotBf16Input::new(&data, &ext).unwrap_err().contains("n=4100"));
    let (mut data, ext) = bus(&x, &y, 2560, None);
    data[OPERATION_PRECOMPILED_BUS_DATA_SIZE + 4] = 256;
    assert!(DotBf16Input::new(&data, &ext).unwrap_err().contains("block=256"));
    let (mut data, ext) = bus(&x[..SHORT], &y[..SHORT], 64, None);
    data[OPERATION_PRECOMPILED_BUS_DATA_SIZE + 5] = 0x3000;
    assert!(DotBf16Input::new(&data, &ext).unwrap_err().contains("out=12288"));
    // NaN and ±∞ inputs
    let mut nan = x.clone();
    nan[7] |= 0x7fc0;
    assert!(round(&nan, &y).unwrap_err().contains("NaN"));
    // A sum past the largest f32
    let big = vec![0x7f00_7f00_7f00_7f00u64; LONG];
    assert!(round(&big, &big).unwrap_err().contains("overflow"));
    // A wrong result on the bus, long and short
    for words in [LONG, SHORT, W2] {
        let (x, y) = (&x[..words], &y[..words]);
        let (data, ext) = bus(x, y, 4 * words as u64, Some(dot_bf16_expected(x, y) ^ 1));
        let mut rows = vec![DotBf16TraceRow::<F>::default(); dot_bf16_rows(words)];
        let err = DotBf16SM::<F>::fill_call(&DotBf16Input::new(&data, &ext).unwrap(), &mut rows);
        assert!(err.unwrap_err().contains("not the proven"));
    }
}

/// Mixed lengths pack whole calls, in order, and every chunk's windows tile its calls.
#[test]
fn the_planner_packs_whole_calls() {
    let a: Vec<u32> = [32, 32, 43, 640, 32].repeat(3);
    let b: Vec<u32> = vec![43; 7];
    let c: Vec<u32> = vec![];
    let chunks =
        [(ChunkId(0), a.as_slice()), (ChunkId(1), c.as_slice()), (ChunkId(2), b.as_slice())];
    let plans = plan_dot_bf16(&chunks, 1000);
    // Instance rows, recomputed from the windows; no instance overflows
    let mut next = [0u64; 3];
    let mut used = vec![];
    for p in &plans {
        let mut rows = 0;
        for (i, (chunk, calls)) in chunks.iter().enumerate() {
            if let Some((count, skip)) = p.get(chunk) {
                assert_eq!(skip.skip, next[i], "chunk {i}: gap or overlap");
                rows += calls[next[i] as usize..(next[i] + count) as usize].iter().sum::<u32>();
                next[i] += count;
            }
        }
        assert!(rows <= 1000);
        used.push(rows);
    }
    assert_eq!(next, [15, 0, 7]);
    assert_eq!(used, [886, 779, 640 + 32 + 7 * 43]);
    // A call never straddles: the next call didn't fit in each closed instance
    assert_eq!(plan_dot_bf16(&[(ChunkId(0), &[640u32, 640, 640][..])], 1280).len(), 2);
    assert!(plan_dot_bf16(&[(ChunkId(0), &[][..])], 1280).is_empty());
}

/// Writes the trace of mixed calls (n = 2560, 2560, 64, 172, 64 and a subnormal 2560) and
/// padding, in pilout column order, for `tests/dot_bf16_constraints.cjs` to check against the
/// compiled air.
#[test]
fn write_witness_for_the_constraint_check() {
    const N: usize = 2048;
    let mut rng = Rng(4);
    let x = rng.words(LONG, 110, 130);
    let y = rng.words(LONG, 110, 130);
    let calls = [
        input(&x, &y),
        input(&rng.words(SHORT, 110, 130), &rng.words(SHORT, 110, 130)),
        input(&rng.words(W2, 110, 130), &rng.words(W2, 110, 130)),
        input(&negate(&x[..SHORT]), &y[..SHORT]),
        input(&rng.words(LONG, 20, 60), &rng.words(LONG, 1, 60)),
    ];
    assert!(calls[4].c != 0 && calls[4].c & 0x7f80_0000 == 0, "the last call is a subnormal");
    let mut rows = vec![DotBf16TraceRow::<F>::default(); N];
    let mut offset = 0;
    let mut starts = vec![];
    for (i, call) in calls.iter().enumerate() {
        let mut call = call.clone();
        call.step += i as u64;
        let len = dot_bf16_rows(call.x.len());
        DotBf16SM::<F>::fill_call(&call, &mut rows[offset..offset + len]).unwrap();
        starts.push(offset);
        offset += len;
    }
    rows[offset..].fill(DotBf16SM::<F>::padding());

    let width = std::mem::size_of::<DotBf16TraceRow<F>>() / 8;
    assert_eq!(width, 97);
    // SAFETY: the unpacked row is `repr(C)` of `width` field elements
    let flat: &[F] = unsafe { std::slice::from_raw_parts(rows.as_ptr() as *const F, N * width) };
    // As strings: JSON numbers lose precision past 2^53
    let json: Vec<String> = flat.iter().map(|f| format!("\"{}\"", f.as_canonical_u64())).collect();
    let starts: Vec<String> = starts.iter().map(|s| s.to_string()).collect();
    let out = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/pilc/dot_bf16_witness.json");
    std::fs::write(
        out,
        format!("{{\"width\":{width},\"starts\":[{}],\"rows\":[{}]}}", starts.join(","), json.join(",")),
    )
    .unwrap();
}

/// The frozen Qwen3-4B row: weights row 0 against activation position 0 of the layer-0 key
/// projection tile, the guest's operands. Needs the regenerated `mode6.stdin` (see
/// `examples/qwen3-4b/tile`): `DOT_BF16_QWEN_STDIN=<path> cargo test -- --ignored`.
#[test]
#[ignore]
fn frozen_qwen_row() {
    const N: usize = 4 * LONG;
    let path = std::env::var("DOT_BF16_QWEN_STDIN").expect("DOT_BF16_QWEN_STDIN");
    let f = std::fs::read(path).unwrap();
    let word = |i: usize| u32::from_le_bytes(f[i..i + 4].try_into().unwrap()) as usize;
    assert_eq!(&f[8..16], b"PCISMPL1");
    assert_eq!((word(16), word(20), word(24), word(28)), (6, 39, 64, N));
    let act: Vec<u16> =
        (0..N).map(|i| bf16_from_f32(f32::from_bits(word(32 + 4 * i) as u32))).collect();
    let wbase = 32 + 4 * 39 * N;
    let w: Vec<u16> =
        (0..N).map(|i| u16::from_le_bytes([f[wbase + 2 * i], f[wbase + 2 * i + 1]])).collect();
    let pack = |v: &[u16]| -> Vec<u64> {
        v.chunks(4).map(|c| c.iter().rev().fold(0, |a, &b| a << 16 | b as u64)).collect()
    };
    assert_eq!(check(&pack(&w), &pack(&act)), 0xbeb8_5e71);
}
