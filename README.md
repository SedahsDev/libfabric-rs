# libfabric-rs

Rust bindings for [libfabric](https://ofiwg.github.io/libfabric/) (Open Fabrics Interfaces): the libfabric equivalent of what [ucx-rs](https://github.com/SedahsDev/ucx-rs) is for UCX in this ecosystem.

**This project is born LLM-generated** (see `CHARTER.md`): every commit, review and merge is agent work under the SedahsDev pipeline; nothing human-written ships. The owner holds veto power and sees campaign summaries.

Two layers, per the charter:

| Component | Role |
| --- | --- |
| `fi-sys` | bindgen bindings for libfabric 1.22 — **committed** `src/bindings.rs`, version-guarded, plus a compiled C shim for libfabric's `static inline` dispatchers |
| `libfabric-rs` | safe-as-possible surface: honest `unsafe`, `!Send`/`!Sync` pins on object handles, borrow-checked destruction order |

## Status (scaffold/init, v0.1.0-dev)

| Surface | Status |
| --- | --- |
| `fi_getinfo` provider enumeration (`FabricInfo`/`Info`) | done |
| `fi_fabric` (`Fabric`) | done |
| `fi_domain` (`Domain`) | done |
| AVs: `fi_av_open`/`insert`/`lookup`/`straddr` (`Av`, FI_AV_MAP/FI_AV_TABLE) | done |
| CQs: `fi_cq_open`/`fi_cq_read`/`fi_cq_readerr` (`Cq`, typed FI_CQ_FORMAT_TAGGED reader) | done |
| Endpoints: `fi_endpoint`/`fi_ep_bind`/`fi_enable` (`Ep`, borrow-checked close order) | done |
| Tagged messaging: `fi_tsend`/`fi_trecv`/`fi_tinject` with context correlation | done |
| Hinted getinfo: `FabricInfo::get_with_caps` (`fi_allocinfo` + caps hints) + `Info::caps` | done |
| MRs: `fi_mr_reg`/`fi_mr_regattr` (`Mr`, access/key/desc accessors, borrow-checked close order) | done |
| RMA: `fi_write`/`fi_read`/`fi_inject_write` (remote_addr + mr_key model, per-op CONTRACTs) | done |
| Atomics: `fi_atomic`/`fi_fetch_atomic`/`fi_compare_atomic` + `fi_*_atomicvalid` (typed i32/i64/u32/u64 surface; ops Write/Add/Min/Max/Bor/Band/Bxor, plus Read in the fetch family; swaps in the compare family; probed-valid but unwrapped: Prod, Lor/Land/Lxor, Cswap_ne/Mswap and the ordered swaps Cswap_le/Cswap_lt/Cswap_ge/Cswap_gt) | done |
| Counters: `fi_cntr_open` + add/set/read/readerr/wait (`Cntr`, threshold semantics, multi-ep binding) | done |
| Shared Rx contexts: `fi_srx_context` + `Srx::trecv` (one queue bound to many endpoints, probed provider matrix) | done |
| Scalable endpoints: `fi_scalable_ep` + `fi_tx_context`/`fi_rx_context` + `fi_rx_addr` addressing (probed matrix; live on `sockets`) | done |
| Event queues: `fi_eq_open`/`fi_eq_read`/`fi_eq_readerr` (`Eq`, polling reads — the join contract's EQ) | done |
| Collectives: `fi_query_collective` (typed op/datatype inputs, fi_collective(3)) + AV sets (`fi_av_set` + membership ops) + `fi_join_collective` → `Mc` (on `CollEp`, the `endpoint_coll` type that binds the EQ) + `barrier`/`barrier2`/`broadcast`/`allreduce`/`allgather`/`scatter`/`alltoall`/`reduce`/`reduce_scatter`/`gather` (typed i64/u64) | done — **works on `tcp;ofi_rxm` stacks built from `FI_COLLECTIVE`-caps info** (1.22.0 rxm util-coll: barrier/broadcast/allreduce/allgather/scatter implemented, the rest `-FI_ENOSYS`); every other installed provider answers `-FI_ENOSYS` across the query/av_set/group-op surface — the 1.22.0 C-level joins on a cap-less rxm ep and on an EQ-less caps ep are segfaults, not errnos, which the wrapper refuses by construction (`probes/epic5_probe.c`, `probes/epic5_fix_probe.c`) |
| Provider-specific `fi_ext_*` surfaces | out of v1 scope |

Threading: all object handles are pinned `!Send + !Sync` (compile_fail doctests + a static-assert matrix). libfabric's FI_THREAD_* models are application contracts, not properties a raw wrapper can vouch for — the ucx-rs #235/#48 lesson. Per-model wrappers arrive with their own audited SAFETY docs.

## Build

Requires libfabric **API 1.22** headers + library (enforced at build time; the guard runs in every mode):

```bash
export FI_PREFIX=$HOME/opt/libfabric
export LD_LIBRARY_PATH=$FI_PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}  # for cargo test / binaries
cargo build --workspace
cargo test --workspace                # real fi_getinfo/fi_fabric/fi_domain, no skip path
```

Note: `fi-sys` adds an rpath to `$FI_PREFIX/lib` for its own artifacts, but cargo does not propagate a dependency's link-args to dependent crates' binaries — set `LD_LIBRARY_PATH` (as above, the ucx-sys pattern) when running `libfabric-rs` tests or binaries.

`FI_GENERATE_BINDINGS=1` regenerates bindings into `OUT_DIR` via bindgen (needs `libclang`); the default build uses the committed `src/bindings.rs` and never needs bindgen.

Note: ubuntu-24.04's `libfabric-dev` is 1.17.0 — below baseline; CI builds 1.22.0 from a sha256-pinned source tarball instead.

## Version support

libfabric API **1.22 only** (charter baseline; the version Beast and Spark run). MSRV: Rust 1.78.

## CI

Tiered like ucx-rs (`.github/workflows/ci.yml`): Tier 0 fmt/clippy/test/doc, an MSRV job, and a Tier 1 bindgen+version-guard job (with a negative guard test). Hosted runners are x86_64; aarch64 is covered on Spark (GB10) in later epics per the charter.

## Benchmarks (Epic 6)

OSU-style multi-process microbenchmarks ship in-repo as the `bench`
workspace member (`cargo run -p bench --release --bin <name>`):
`osu_latency` (tagged ping-pong), `osu_bw` (RMA write stream),
`osu_bibw` (bidirectional RMA), `osu_atomic` (remote atomic add rate).
They measure the wrapper + provider (default `tcp;ofi_rxm`,
`FI_PROVIDER` overrides), self-spawning two PEs per run.

Recorded numbers on **both charter arches** — Beast (x86_64) and Spark
(aarch64 GB10), libfabric 1.22.0, same-node loopback runs. Only
`osu_latency` reports per-rep medians (10 000 reps/size);
`osu_bw`/`osu_bibw`/`osu_atomic` report windowed aggregates (rates
over the whole timed stream, per-window distributions beside them —
`osu_atomic` is 160 windows × 64 adds). Raw outputs are committed
under `bench/results/`:

| Bench | Beast (x86_64) | Spark (aarch64) |
| --- | --- | --- |
| `osu_latency` 8 B → 64 KiB | 4.3 → 24.7 µs median half-RTT | 7.3 → 26.1 µs median half-RTT |
| `osu_bw` 512 KiB aggregate | 8 303 MB/s | 10 009 MB/s |
| `osu_bibw` 512 KiB aggregate (both directions) | 4 508 MB/s | 11 387 MB/s |
| `osu_atomic` aggregate | 0.209 ops/µs | 0.185 ops/µs |

Methodology, distributions, verification and caveats: **`BENCHES.md`**.

## License

Dual MIT OR Apache-2.0 (see `LICENSE-MIT`, `LICENSE-APACHE`).
