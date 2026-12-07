# dot_bf16 and dot_f32 provers (status, 2026-12-07)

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

## Tests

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

## dot_f32

The same bucket accumulator over two f32 vectors (`pil/dot_f32.pil`, `src/dot_f32.rs`,
`src/dot_f32_family.rs`; opcode `0xc4`, syscall `SYSCALL_DOT_F32_ID` = `0x824`). It proves
`RNE_f32(Σ x[i]·y[i])` with the products and the sum exact, for n even in [2, 4096], flags = block =
out = 0, finite inputs and a finite result.

- A row reads one word of each vector: 2 multiply-adds. A call is `max(n/2, 34)` rows.
- A product's significand (below 2^48) is split into three 16-bit limbs, each sent to its own
  bucket (`pos / 16 + l`), so every bus value stays below 2^31 and every bucket sum below 2^43:
  the field (Goldilocks) never sees a whole product times its shift. 34 buckets, the accumulator's
  f32 subnormal lsb at bit 149, carries range-checked to 2^47.
- It shares `DotBf16Table` (exponent, position and shift lookups) with dot_bf16.
- 168 columns (87 stage 1, 75 stage 2, 6 quotient), `DotF32(N: 2**21)` in `pil/zisk.pil`.
- Emulators: `core/src/operations/dot_f32.rs` (Rust, all three modes) and
  `emulator-asm/src/dot_f32/` (assembly; the C core is the reference's exact accumulator).

## Status

Run and passing (2026-12-07):

```sh
cargo test -p zisk-definitions -p zisk-precomp-dot-bf16      # references, witnesses, planner
cargo test -p zisk-core dot_                                 # emulator modes, minimal trace
node precompiles/dot_bf16/tests/dot_bf16_constraints.cjs <pil2-compiler dir> <std pil dir>
node precompiles/dot_bf16/tests/dot_f32_constraints.cjs  <pil2-compiler dir> <std pil dir>
# dot_f32 against the Rust state machine's rows:
cargo test -p zisk-precomp-dot-bf16 write_rows_for_the_constraint_check -- --ignored
DOT_F32_RUST_ROWS=1 node precompiles/dot_bf16/tests/dot_f32_constraints.cjs <…> <…>
```

- dot_bf16: 96 constraints on 2,048 rows, 28 forgeries rejected.
- dot_f32: 99 constraints on 8,192 rows, 19 forgeries rejected; the Rust state machine's 4,284
  rows equal the checked witness; results equal `dot_f32_reference`.
- `test-artifacts/programs/syscalls/dot_f32` runs on the Rust and assembly emulators (5,169,739
  steps, one `DotF32` instance planned by `cargo-zisk execute`).
- `pil/src/pil_helpers/traces.rs` is regenerated from the current PIL (`PILOUT_HASH` matches).

No proof (CPU or GPU) has been generated for either air yet; the proving key that includes them
is being built. Instance memory and RTX 5090 fit are unmeasured.
