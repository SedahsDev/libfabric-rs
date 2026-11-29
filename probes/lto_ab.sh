#!/usr/bin/env bash
# (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# A/B runbook for FI_SHIM_LTO (README: "LTO-ready shims").
#
# A = default shims (gcc, ELF objects).
# B = LTO-ready shims (clang -flto -O3, LLVM bitcode) + the consumer-side
#     link that makes cross-language inlining actually happen
#     (RUSTFLAGS=-Clinker-plugin-lto=yes -Clinker=clang -Clink-arg=-flto
#     and the bench crate's [profile.release] lto = "fat").
#
# Discipline (charter: honest claims):
#   * The two binaries are md5-summed BEFORE timing. Numbers count ONLY
#     when the md5s differ — identical md5 means the same binary, not an
#     A/B.
#   * Reps are INTERLEAVED (A,B,A,B,...) to cancel machine drift.
#   * MEDIANS are compared, not means, not best-of.
#   * Expected honest result on Beast's tcp;ofi_rxm (~9 µs/op): ~no delta —
#     the ~1-3 ns per-op boundary removal is noise under the provider
#     emulation gap. This is DISCLOSED here, not hidden: the verdict
#     measurement belongs on CXI hardware (~1 µs ops, a few tenths of a
#     percent), which Beast does not have.
#
# PREREQUISITE: clang on PATH (or CC=<clang>). Until it is installed this
# script refuses to run — the FI_SHIM_LTO=1 build then fails loudly with
# "cross-language LTO needs clang (LLVM bitcode); gcc cannot merge with
# rustc" (that loud failure is the Beast-side test of the PR itself).
#
# Usage:  ./probes/lto_ab.sh <bench-binary-name> [reps]
#         e.g. ./probes/lto_ab.sh osu_atomic 20

set -euo pipefail

BIN="${1:?usage: lto_ab.sh <bench-binary-name> [reps]}"
REPS="${2:-20}"

if ! command -v clang >/dev/null 2>&1; then
    echo "no clang on PATH — the Beast A/B is PENDING the clang install." >&2
    echo "Expected result once it runs (tcp;ofi_rxm): ~no delta (disclosed);" >&2
    echo "the verdict measurement belongs on CXI hardware." >&2
    exit 1
fi

export FI_PREFIX="${FI_PREFIX:-$HOME/opt/libfabric}"
export LD_LIBRARY_PATH="$FI_PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
# The bench harness pins the provider on both PEs by construction
# (default tcp;ofi_rxm); FI_PROVIDER overrides it.
export FI_PROVIDER="${FI_PROVIDER:-tcp;ofi_rxm}"

A_DIR=target-lto-a
B_DIR=target-lto-b

echo "== A: default shims (gcc) =="
cargo build --release -p bench --bin "$BIN" --target-dir "$A_DIR"

echo "== B: LTO-ready shims (clang bitcode) + consumer LTO link =="
RUSTFLAGS='-Clinker-plugin-lto=yes -Clinker=clang -Clink-arg=-flto' \
    FI_SHIM_LTO=1 \
    cargo build --release -p bench --bin "$BIN" --target-dir "$B_DIR"

A_BIN="$A_DIR/release/$BIN"
B_BIN="$B_DIR/release/$BIN"

echo "== md5 discipline: numbers count only when the md5s differ =="
MD5_A="$(md5sum "$A_BIN" | cut -d' ' -f1)"
MD5_B="$(md5sum "$B_BIN" | cut -d' ' -f1)"
echo "A $MD5_A"
echo "B $MD5_B"
if [ "$MD5_A" = "$MD5_B" ]; then
    echo "md5s identical — same binary, no A/B. Aborting before timing." >&2
    exit 1
fi
echo "md5s differ — proceeding to interleaved timing."

mkdir -p /tmp/lto-ab
for rep in $(seq 1 "$REPS"); do
    "$A_BIN" > "/tmp/lto-ab/a-$rep.txt"
    "$B_BIN" > "/tmp/lto-ab/b-$rep.txt"
    echo "rep $rep/$REPS done (A then B, interleaved by construction)"
done

echo "== medians (the honest comparator) =="
echo "A runs in /tmp/lto-ab/a-*.txt, B runs in /tmp/lto-ab/b-*.txt."
echo "Take the median of each set, compare the two medians, and record the"
echo "delta WITH the md5s above. Expected on tcp;ofi_rxm: ~no delta."
