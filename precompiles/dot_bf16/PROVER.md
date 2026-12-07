# dot_bf16 prover: short calls (status, 2026-11-30)

## Lengths the stories260K BF16 guest emits

`examples/llama2/guest/src/main.rs:79` calls `dot_bf16` once per matrix row with `n = w.len()`,
`flags = block = out = 0`, when both pointers are 8-byte aligned and `n % 4 == 0`.
`examples/llama2/common/src/model.rs:179-186` sets the row lengths: `wq wk wv wo w1 w3` (and
`wcls`) have `cols = dim`, `w2` has `cols = hidden`. With stories260K's `dim = 64` and
`hidden_dim = 172` (`examples/llama2/README.md:34,259`; the checkpoint is not in this worktree, so
the dimensions are from the README, not read from the file), the calls are **n = 64 and n = 172**.

## Implemented

One `DotBf16` air for all lengths; no separate short class.

- A call is `max(n/4, 32)` rows (`dot_bf16_rows`): n = 64 → 32 rows, n = 172 → 43, n = 2560 → 640
  (unchanged). 32 is one row per bucket; all 32 buckets, the full carry chain and the FP32 RNE
  rounding are unchanged.
- PIL (`pil/dot_bf16.pil`): `ce`, `rem_inv` replaced by `mac`, `nr`. `mac` is a non-empty prefix
  of the call; `nr` counts mac rows down to the end, so the loaded `n` is `4 × mac rows`;
  `nr ∈ [1, 1024]` (n ≤ 4096, keeps bucket sums < 2^43 and carries < 2^44). Operand loads, the
  exponent/position lookups, mantissa range checks and bucket contributions are selected by `mac`,
  so rows past the vectors read and add nothing. `end` is no longer pinned to a fixed length: the
  bucket bus, zero final carry and zones make any accepted length give the same `c`.
- Witness (`src/dot_bf16.rs`): accepts n a multiple of 4 in [4, 4096]; carry chain over 36 limbs;
  rows past the vectors keep zero operand columns.
- Planner/counter (`src/dot_bf16_family.rs`): the counter records rows per call; `plan_dot_bf16`
  packs whole calls in chunk order into `NUM_ROWS`-row instances (a call never straddles), emitting
  the same per-chunk `(count, CollectSkipper)` windows the collector already uses. The witness
  advances by each call's own rows.
- Column count unchanged (97), widths in the same positions, so `PACKED_INFO` is unchanged;
  `traces.rs` row renamed `ce→mac`, `rem_inv→nr` by hand.

## Tests written (not run, see blocker)

- `src/dot_bf16_tests.rs`: rows per call; random calls vs the reference at 4, 64, 172, 2560, 4096
  values; edge results (cancellation, sign, subnormals, carry-out, largest finite, last word only)
  at n = 64, 172, 2560; rejection of forged lengths (n not matching the vectors, n = 0, 6, 4100),
  block/out, NaN, overflow, a wrong bus result at all three lengths; planner packing of mixed
  lengths across chunks; a mixed witness file (2560, 64, 172, 64, subnormal 2560).
- `tests/dot_bf16_constraints.cjs`: honest mixed trace passes all stage-1 constraints, lookups,
  ranges, the bucket bus and restated memory loads; inactive rows given a constraint-satisfying
  product contribute nothing; forgeries rejected: n ±4 on short and 172 calls, nr shifted, a mac row
  past the vectors, changed operand, changed operand + product, out-of-order words, ±1 ulp, sign,
  window, bucket sum, early end, and the existing long-call forgeries plus n = 2564.

## Blocker

In this session `cargo` (test/check) and `node …/pil2-compiler/src/pil.js` were denied by the tool
permission policy, so **nothing above has been compiled or run**, and `PILOUT_HASH` in
`pil/src/pil_helpers/traces.rs` is still the pre-change hash. To finish:

```sh
cargo test --offline -p zisk-precomp-dot-bf16          # writes target/pilc/dot_bf16_witness.json
node precompiles/dot_bf16/tests/dot_bf16_constraints.cjs <dir with node_modules/pil2-compiler> <std pil dir>
cargo test --offline -p zisk-core dot_bf16 && cargo check --offline -p zisk-executor
target/pilc/compile.sh full   # then regenerate pil_helpers (PILOUT_HASH) from the new pilout
```

No ZisK proof (CPU or GPU) has been generated for any length; no proving key exists for this air
here. Instance memory and RTX 5090 fit are unmeasured.
