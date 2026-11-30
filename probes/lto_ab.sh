#!/usr/bin/env bash
# (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# A/B runbook for FI_SHIM_LTO (README: "LTO-ready shims").
#
# Three arms, so the shim effect is isolated from Rust-side fat LTO:
# A0 = default build: gcc shims (ELF), no LTO — what consumers get today.
# A1 = CONTROL: gcc shims + B's EXACT link (the RUSTFLAGS + fat below).
#      Only the shim compiler differs from B, and gcc ELF shims cannot be
#      inlined into bitcode, so B vs A1 isolates the shim inlining from
#      both the Rust-side fat LTO and the lld/linker-plugin change.
# B  = LTO-ready shims (clang -flto=full -O3, LLVM bitcode) + the consumer-side
#     link that makes cross-language inlining actually happen:
#     RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld'
#     CARGO_PROFILE_RELEASE_LTO=fat — both passed in the env on the B build
#     below (NO Cargo.toml in this repo sets lto). The linker must be lld
#     (the LLVM linker that reads bitcode; passing -flto to the linker
#     driver is NOT a substitute) and fat LTO must actually be on (the
#     plugin default is thin).
# The SHIM number is B vs A1. A1 vs A0 is reported for context only.
#
# Discipline (charter: honest claims):
#   * The three binaries are md5-summed BEFORE timing. Numbers count ONLY
#     when all md5s differ — identical md5 means the same binary, not an
#     A/B.
#   * Inlining is WITNESSED, not assumed: B must contain zero fi_shim_*
#     symbols while A1 still has them (nm), else abort before timing.
#   * Reps are INTERLEAVED (A0,A1,B,A0,A1,B,...) to cancel machine drift.
#   * MEDIANS are compared, not means, not best-of. The comparator is the
#     bench's own per-rep rate (ops/us, its timed kernel
#     only; the full-precision 'aggregate' line — the 3-decimal window
#     median quantizes at ~0.5%, ten times the expected effect, and is a
#     secondary readout): per-rep wall time is dominated by PE self-spawn + fabric
#     setup (~0.17 s wall vs ~0.05 s kernel for osu_atomic on Beast) and
#     would bury a ns-scale effect. Captured output is NUL-scrubbed
#     (tr -d '\0') before parsing; wall-time medians are kept as a
#     secondary, setup-inclusive readout.
#   * Expected honest result on Beast's tcp;ofi_rxm (~4.3-5 µs/op:
#     osu_latency 8B median 4.28 µs, osu_atomic ~5 µs/op at 0.209
#     ops/µs — BENCHES.md): ~no delta —
#     the ~1-3 ns per-op boundary removal is noise under the provider
#     emulation gap. This is DISCLOSED here, not hidden: the verdict
#     measurement belongs on CXI hardware (~1 µs ops, a few tenths of a
#     percent), which Beast does not have.
#
# PREREQUISITE: a clang via CC (e.g. CC=clang-22 — Debian's versioned
# package installs only clang-22, no bare clang) or clang on PATH — and the clang AND its lld
# must match rustc -vV's LLVM version (Beast today: rustc 1.96.0 / LLVM
# 22.1.2; Debian's apt clang is 19 — the rustc book's own table pairs
# clang 19 with Rust 1.82-1.86 — and will NOT link this rustc's bitcode:
# install a MATCHING clang, not `apt install clang`). Until it is installed
# this script refuses to run — the FI_SHIM_LTO=1 build then fails loudly
# with "cross-language LTO needs clang (LLVM bitcode); gcc cannot merge
# with rustc" (that loud failure is the Beast-side test of the PR itself).
#
# Usage:  [CC=clang-22] ./probes/lto_ab.sh <bench-binary-name> [reps]
#         e.g. CC=clang-22 ./probes/lto_ab.sh osu_atomic 41
# The bench must print '# aggregate <x> ops/us' and '# ops/us: median <x>'
# lines (osu_atomic does).

set -euo pipefail

BIN="${1:?usage: lto_ab.sh <bench-binary-name> [reps]}"
REPS="${2:-20}"
case "$REPS" in ''|*[!0-9]*|0) echo "reps must be a positive integer (got '$REPS')" >&2; exit 2;; esac

# Honor CC (first word — CC may carry flags), else clang on PATH; the
# --version must say clang. Mirrors fi-sys/build.rs's probe.
CLANG="${CC:-clang}"
CLANG="${CLANG%% *}"
if ! command -v "$CLANG" >/dev/null 2>&1 || ! "$CLANG" --version 2>/dev/null | grep -qi clang; then
    echo "no usable clang ('$CLANG': CC or PATH) — the Beast A/B is PENDING the clang install." >&2
    echo "Expected result once it runs (tcp;ofi_rxm): ~no delta (disclosed);" >&2
    echo "the verdict measurement belongs on CXI hardware." >&2
    exit 1
fi
echo "clang: $("$CLANG" --version | head -1)   rustc: $(rustc -vV | grep '^LLVM')"

export FI_PREFIX="${FI_PREFIX:-$HOME/opt/libfabric}"
export LD_LIBRARY_PATH="$FI_PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
# The bench harness pins the provider on both PEs by construction
# (default tcp;ofi_rxm); FI_PROVIDER overrides it.
export FI_PROVIDER="${FI_PROVIDER:-tcp;ofi_rxm}"

# A0/A1 must build their shims with the DEFAULT compiler: a CC=clang-22
# given on this script's command line is inherited by every cargo build,
# which would silently make the "gcc shims" control arms clang-compiled
# (non-LTO) shims. Strip CC for those builds.
echo "== A0: default shims (default cc = gcc), no LTO =="
env -u CC cargo build --release -p bench --bin "$BIN" --target-dir target-lto-a0

# A1 gets the IDENTICAL link pipeline as B (linker-plugin LTO, lld, fat)
# — only the shim compiler differs. gcc ELF shims cannot be inlined into
# bitcode, so B vs A1 isolates the shim inlining from the linker change.
echo "== A1: CONTROL — default shims (default cc = gcc) + B's exact LTO link =="
env -u CC \
    RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld' \
    CARGO_PROFILE_RELEASE_LTO=fat \
    cargo build --release -p bench --bin "$BIN" --target-dir target-lto-a1

echo "== B: LTO-ready shims (clang bitcode) + consumer LTO link =="
CC="$CLANG" \
    RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld' \
    CARGO_PROFILE_RELEASE_LTO=fat \
    FI_SHIM_LTO=1 \
    cargo build --release -p bench --bin "$BIN" --target-dir target-lto-b

ARMS=(a0 a1 b)
declare -A BINP
for arm in "${ARMS[@]}"; do BINP[$arm]="target-lto-$arm/release/$BIN"; done

echo "== md5 discipline: numbers count only when all md5s differ =="
declare -A MD5
for arm in "${ARMS[@]}"; do
    MD5[$arm]="$(md5sum "${BINP[$arm]}" | cut -d' ' -f1)"
    echo "$arm ${MD5[$arm]}"
done
if [ "${MD5[a0]}" = "${MD5[a1]}" ] || [ "${MD5[a1]}" = "${MD5[b]}" ] || [ "${MD5[a0]}" = "${MD5[b]}" ]; then
    echo "md5s not all distinct — same binary, no A/B. Aborting before timing." >&2
    exit 1
fi

echo "== shim compiler witness: A0/A1 shim objects must NOT be clang/bitcode =="
for arm in a0 a1; do
    a=$(find "target-lto-$arm/release/build" -name libfishim.a | head -1)
    c=$(readelf -p .comment "$a" 2>/dev/null | grep -oiE 'GCC: \([^)]*\) [0-9.]+|clang version [0-9.]+' | sort -u | tr '\n' ' ' || true)
    # (|| true: under pipefail a no-match grep would kill the script
    # SILENTLY here; the case below must be the one that aborts, loudly.)
    echo "$arm shim: ${c:-? (no GCC/clang .comment found)}"
    case "$c" in *GCC*) ;; *) echo "$arm shim not gcc-built — control arm invalid. Aborting." >&2; exit 1;; esac
done

echo "== inlining witness: B has zero fi_shim_* symbols, A1 still has them =="
SHIMS_A1=$(nm "${BINP[a1]}" | grep -c ' [Tt] fi_shim_' || true)
SHIMS_B=$(nm "${BINP[b]}" | grep -c ' [Tt] fi_shim_' || true)
echo "fi_shim_* text symbols: A1=$SHIMS_A1  B=$SHIMS_B"
if [ "$SHIMS_A1" -eq 0 ] || [ "$SHIMS_B" -ne 0 ]; then
    echo "inlining NOT witnessed (want A1>0, B=0) — the B link did not inline the shims. Aborting before timing." >&2
    exit 1
fi

OUT=/tmp/lto-ab
mkdir -p "$OUT"
declare -A RATES WALLS WMED
for rep in $(seq 1 "$REPS"); do
    for arm in "${ARMS[@]}"; do
        f="$OUT/$arm-$rep.txt"
        t0=$(date +%s.%N); "${BINP[$arm]}" > "$f" 2>&1; t1=$(date +%s.%N)
        WALLS[$arm]+="$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.6f", b-a}') "
        # Primary: the full-precision 'aggregate <x> ops/us' (timed kernel
        # only). The 3-decimal window median quantizes at ~0.5% — 10x the
        # expected effect — so it is a secondary readout only.
        r=$(tr -d '\0' < "$f" | sed -n 's/^# aggregate \([0-9.]*\) ops\/us.*/\1/p' | head -1)
        w=$(tr -d '\0' < "$f" | sed -n 's/^# ops\/us: median \([0-9.]*\).*/\1/p' | head -1)
        if [ -z "$r" ] || [ -z "$w" ]; then
            echo "$arm rep $rep: missing 'aggregate'/'ops/us: median' line in $f — refusing to record." >&2
            exit 1
        fi
        RATES[$arm]+="$r "
        WMED[$arm]+="$w "
    done
    echo "rep $rep/$REPS done (A0,A1,B interleaved)"
done

median() {
    printf '%s\n' "$@" | sort -g | awk '{v[NR]=$1} END{if(NR%2) print v[(NR+1)/2]; else printf "%.6f", (v[NR/2]+v[NR/2+1])/2}'
}

declare -A MR MW MM
for arm in "${ARMS[@]}"; do
    # shellcheck disable=SC2086
    MR[$arm]=$(median ${RATES[$arm]})
    # shellcheck disable=SC2086
    MW[$arm]=$(median ${WALLS[$arm]})
    # shellcheck disable=SC2086
    MM[$arm]=$(median ${WMED[$arm]})
done
echo "== medians over $REPS interleaved reps (raw outputs: $OUT/<arm>-<rep>.txt) =="
for arm in "${ARMS[@]}"; do
    echo "$arm: aggregate-rate median ${MR[$arm]} ops/us   (window-median ${MM[$arm]}, 3-dec quantized)   wall median ${MW[$arm]}s   md5 ${MD5[$arm]}"
done
delta() {  # $1=new $2=base $3=label ; rate: higher is better
    awk -v n="$1" -v b="$2" -v l="$3" 'BEGIN{
        if (n == 0 || b == 0) { print "median is zero — the runs did not execute; do not record numbers"; exit 1 }
        printf "%s: %+.2f%% rate (%.1f -> %.1f ns/op)\n", l, (n-b)/b*100, 1000/b, 1000/n }'
}
# Paired per-rep comparison (reps are interleaved, so rep i of each arm
# shares machine state): wins + exact two-sided sign-test p. A median
# delta whose sign test is not significant is NOISE — record it as "no
# detectable effect", never as a win.
paired() {  # $1=new-arm $2=base-arm
    awk -v n="${RATES[$1]}" -v b="${RATES[$2]}" 'BEGIN{
        # Ties (x == y) count as NOT faster and n is not reduced: stricter
        # than the classical sign test (which drops ties), so it can never
        # manufacture a significant win. Full-precision rates rarely tie.
        k = split(n, x, " "); split(b, y, " "); w = 0;
        for (i = 1; i <= k; i++) if (x[i] + 0 > y[i] + 0) w++;
        # exact two-sided binomial(k, 1/2) tail, iterative comb in doubles
        c = 1; tot = 0; dev = (w - k / 2 < 0) ? k / 2 - w : w - k / 2;
        for (i = 0; i <= k; i++) {
            if (i > 0) c = c * (k - i + 1) / i;
            if ((i - k / 2 < 0 ? k / 2 - i : i - k / 2) >= dev) tot += c;
        }
        pv = tot / 2 ^ k; if (pv > 1) pv = 1;
        printf "  paired: faster in %d/%d reps, sign-test p=%.3f -> %s\n", w, k, pv,
            (pv < 0.05 ? "significant" : "NOT significant: no detectable effect (noise)") }'
}
delta "${MR[b]}" "${MR[a1]}" "SHIM LTO (B vs A1 — the number this runbook exists for)"
paired b a1
delta "${MR[a1]}" "${MR[a0]}" "Rust fat LTO + lld plugin link (A1 vs A0 — context, not the shims)"
paired a1 a0
echo "Record these WITH the md5s + inlining witness above. Expected on tcp;ofi_rxm:"
echo "~no shim delta (disclosed); the verdict measurement belongs on CXI hardware."
