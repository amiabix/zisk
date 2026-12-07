#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
ulimit -c 0
for mode in 0 1; do
    args=()
    if [[ $mode == 1 ]]; then args+=(--defsym MOPS_LIGHT=1); fi
    as --noexecstack "${args[@]}" -I../../src/dma -o "$tmp/mops.o" ../../src/dot_bf16/dot_bf16.asm
    cc -O2 -no-pie -DLIGHT="$mode" mops.c mops_call.S ../../src/dot_bf16/dot_bf16.c "$tmp/mops.o" -o "$tmp/check"
    "$tmp/check"
done
