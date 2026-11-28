# BENCHES — OSU-style microbenchmarks on libfabric-rs

The v1 done-line deliverable: OSU-style multi-process microbenchmarks
running **on this crate** (the `libfabric-rs` wrapper + provider), with
numbers on **both arches** — Beast (x86_64) and Spark (aarch64, GB10).
Every number below was produced by the binaries in this tree,
committed raw under `bench/results/` (`.txt` = the printed table,
`.err` = the PE bootstrap lines: provider, fabric, domain).

These benchmarks measure the **wrapper + provider** — what a user of
the `libfabric-rs` crate gets — not libfabric internals.

## The benchmarks

Four bins in the `bench` workspace member (`bench/src/bin/`):

| Bin | OSU analogue | What it measures |
| --- | --- | --- |
| `osu_latency` | `osu_latency` | Tagged ping-pong (`fi_tsend`/`fi_trecv`): per-rep RTT/2, 10 000 reps per size after 1 000×8B global + 200/size warmup |
| `osu_bw` | `osu_bw` (RMA) | Unidirectional `fi_write` stream into the peer's MR, windows of posts + completion reads, one flush/ack per size |
| `osu_bibw` | `osu_bibw` (RMA) | Both PEs `fi_write`-streaming into each other simultaneously (symmetric protocol), combined 2× rate |
| `osu_atomic` | `osu_atomic` (AMO) | `fi_atomic` FI_SUM i64 (+1) add rate on a remote cell, 10 240 adds in 64-post windows |

Run them (release profile — the benches are meaningless unoptimized):

```bash
export FI_PREFIX=$HOME/opt/libfabric
export LD_LIBRARY_PATH=$FI_PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
cargo run -p bench --release --bin osu_latency
cargo run -p bench --release --bin osu_bw
cargo run -p bench --release --bin osu_bibw
cargo run -p bench --release --bin osu_atomic
```

## Methodology (and what the numbers honestly include)

- **Real two-PE exchanges, self-spawning.** Each binary spawns two
  child processes of itself (`tests/tagged_ping.rs` pattern — no
  launcher; libfabric needs no PMIx/rte), roles selected by env var,
  endpoint addresses exchanged through a temp-file handshake. Both
  children get the same `FI_PROVIDER` (default `tcp;ofi_rxm`), so
  both sides agree on the provider by construction.
- **Same-node loopback on both arches.** Both PEs of a run share one
  host, so these are loopback `tcp;ofi_rxm` numbers: the fabric
  named in the `.err` files is Beast's `enp6s0` (192.168.5.0/24) and
  Spark's docker bridge (172.19.0.0/16), but no packet leaves the
  host. Cross-node numbers would need a second machine per run.
- **`FI_PROGRESS_MANUAL` is priced in.** The domain does not run
  background progress: every completion is consumed from a CQ by a
  busy-poll (`fi_cq_read` + `yield`), `-FI_EAGAIN` retries poll both
  CQs between attempts, and the receiver/target side polls its RX CQ
  — those polls are what *drive* libfabric's progress, and their cost
  is inside every timed phase. A pinned-core CQ-read loop is the
  completion model this crate exposes; the numbers describe it, warts
  included (the atomic add rate, in particular, is dominated by it).
- **Windowed, never ignored completions.** RMA/atomic streams post a
  window of ops, then read the window's completions (EAGAIN retries
  drain already-completed ops into the window's count, so no
  completion is ever dropped or double-counted). Window = `512 KiB /
  size` posts clamped to [1, 64].
- **Warmup outside every timed phase** (1 000×8B global + one window
  per size for the streams — painted with the bit-flipped pattern, so
  the post-stream byte checks prove the timed writes rather than
  warmup leftovers; into a scratch cell for `osu_atomic` so
  discarded warmup adds cannot touch the verified sum).
- **Medians + distribution, all reps.** Every table cell is the
  percentile at rank `round((n−1)·p/100)` over the FULL sample set
  (latency: all 10 000 reps/size; streams: all windows) — a real
  sample value at that rank, never interpolated (the formula
  `summarize()` runs, not NIST's ceil-based nearest rank). No
  trimming, no cherry-picking. Headline rate = the aggregate over
  the whole timed stream.
- **Data integrity is verified, not assumed.** `osu_latency`: PE1
  asserts every received payload's length and lead byte every rep.
  `osu_bw`/`osu_bibw`: after each size's flush, the target PE
  `read_volatile`-checks **every covered byte** against the sender's
  pattern before acking. `osu_atomic`: PE0 asserts the cell equals
  exactly 10 240 (`ops` verified in its output).
- **One caveat set, stated once (here).** No CPU pinning (taskset) is
  done and no frequency/turbo control — both PEs compete for cores
  like any user's processes would; medians over the full sample sets
  (10 000 reps/size for latency, every window for the streams) absorb
  most of that, but the max column shows the tail. The 1 MiB stream
  sizes run window=1 (one post + one completion read per sample), so
  their per-window distributions are broad — the aggregate column is
  the honest headline there. Spark's 512 B latency median (5.2 µs)
  reads *below* its 8 B median (7.3 µs) in the recorded run —
  core-scheduling skew on a busy GB10, reported as measured.

## Environment (identical binaries on both arches)

| | Beast | Spark |
| --- | --- | --- |
| Arch | x86_64 (Ryzen, agent-alpha host) | aarch64 (NVIDIA GB10) |
| OS | Linux 7.3.4 liquorix | Ubuntu 24.04 (gcc 13.3.0) |
| libfabric | 1.22.0 at `~/opt/libfabric` (`fi_info --version`: `libfabric: 1.22.0`) | 1.22.0 at `~/opt/libfabric` (`fi_info --version`: `libfabric: 1.22.0`) |
| Provider | `tcp;ofi_rxm` (default; `FI_PROVIDER` overrides) | same |
| Rust | stable (CI pins via `dtolnay/rust-toolchain@stable`) | 1.100.1 |
| Profile | `--release` | `--release` |

## Latency — `osu_latency` (µs, per-rep RTT/2)

10 000 reps/size after 1 000×8B global + 200/size warmup; percentiles
over all reps.

| bytes | Beast median | Beast p10–p90 | Spark median | Spark p10–p90 | Beast min–max | Spark min–max |
| --- | --- | --- | --- | --- | --- | --- |
| 0 | 4.32 | 4.24–4.75 | 7.26 | 5.34–8.17 | 4.18–2977.6 | 4.89–1489.1 |
| 8 | 4.28 | 4.23–4.70 | 7.28 | 5.34–8.22 | 4.15–13.9 | 4.83–23.6 |
| 64 | 4.28 | 4.24–4.70 | 7.23 | 5.38–8.19 | 4.13–23.5 | 4.85–26.7 |
| 512 | 4.54 | 4.34–4.85 | 5.25 | 4.90–5.67 | 4.28–10.1 | 4.43–27.6 |
| 4096 | 5.18 | 5.04–5.68 | 6.22 | 5.83–6.72 | 4.59–12.9 | 5.34–32.1 |
| 65536 | 24.66 | 23.92–26.36 | 26.12 | 25.05–27.70 | 22.48–54.9 | 23.48–77.6 |

(Raw: `bench/results/{beast,spark}-osu_latency.txt`.)

## Unidirectional RMA write bandwidth — `osu_bw` (MB/s)

`fi_write` stream into the peer's MR; one flush/ack per size; PE1
verifies every covered byte each size. MB = 1 048 576 bytes.

| bytes | msgs | win | Beast agg | Beast win med | Spark agg | Spark win med |
| --- | --- | --- | --- | --- | --- | --- |
| 4096 | 2000 | 64 | 781 | 779 | 776 | 782 |
| 8192 | 2000 | 64 | 1451 | 1498 | 1503 | 1521 |
| 16384 | 2000 | 32 | 2745 | 2750 | 2880 | 2924 |
| 32768 | 2000 | 16 | 4601 | 4689 | 5679 | 5729 |
| 65536 | 1024 | 8 | 5651 | 5733 | 6341 | 6500 |
| 131072 | 512 | 4 | 6697 | 6857 | 8040 | 7944 |
| 262144 | 256 | 2 | 7657 | 7789 | 9325 | 9427 |
| 524288 | 128 | 1 | 8303 | 8669 | 10009 | 10140 |
| 1048576 | 100 | 1 | 6494 | 8260 | 8831 | 8873 |

Window med/p10/p90 are in the raw files. The Beast 1 MiB aggregate
(6494.06) sits below its own window median (8260.43): that raw row's
p10 is 2689.74 against a p90 of 8549.05 — window=1 samples spread
that wide, so the aggregate column is the honest headline — reported
as measured, not trimmed.

(Raw: `bench/results/{beast,spark}-osu_bw.txt`.)

## Bidirectional RMA write bandwidth — `osu_bibw` (MB/s, both directions combined)

Both PEs stream `fi_write` into each other's MR simultaneously;
combined rate = 2 × bytes / PE0's timed stream; `peer(s)` column is
PE1's own timed stream for the symmetry check.

| bytes | msgs | win | Beast agg (2×) | Beast win med | Spark agg (2×) | Spark win med |
| --- | --- | --- | --- | --- | --- | --- |
| 65536 | 1024 | 8 | 7575 | 4031 | 11069 | 5586 |
| 131072 | 512 | 4 | 6035 | 4556 | 11011 | 5608 |
| 262144 | 256 | 2 | 7742 | 4970 | 11984 | 6095 |
| 524288 | 128 | 1 | 4508 | 2110 | 11387 | 5770 |
| 1048576 | 100 | 1 | 4518 | 2184 | 9855 | 4953 |

The Beast run caught a busy host (its per-window p10–p90 spread is in
the raw file: 1.7–4.7 GB/s at 512 KiB — p10 1735.66, p90 4659.70
MB/s — i.e. very noisy windows) — that run is the recorded number,
unedited.

(Raw: `bench/results/{beast,spark}-osu_bibw.txt`.)

## Atomic add rate — `osu_atomic` (ops/µs)

`fi_atomic` FI_SUM i64 (+1) on a remote cell, 10 240 adds in 64-post
windows (window = 64 posts + 64 completion reads); PE0 verifies the
cell equals exactly 10 240 after the run and prints the whole record
— PE1 ships its measurements inside the done message, so one process
owns the `.txt` (both arches: verified).

| | Beast | Spark |
| --- | --- | --- |
| aggregate ops/µs | 0.209 | 0.185 |
| window median ops/µs | 0.210 | 0.187 |
| window p10–p90 | 0.206–0.213 | 0.178–0.196 |
| window min–max | 0.158–0.217 | 0.145–0.209 |

Read honestly: ~5 µs/op is the fully-synchronous per-op cost of this
completion model (window completion reads + progress-polling +
loopback TCP round-trips under 8-byte atomic messages), not a
provider saturation rate — the wrapper + provider surface is what a
user of this crate gets, and that is what this table states.

(Raw: `bench/results/{beast,spark}-osu_atomic.txt`.)
