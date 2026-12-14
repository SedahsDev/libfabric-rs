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
| Hints builder (#11): `Hints` (caps, mr_mode, ep_type, provider, threading, data/control progress, tx `op_flags` e.g. `FI_DELIVERY_COMPLETE`, tx+rx `msg_order`) + `FabricInfo::get_with_hints`; granted-attribute accessors `Info::threading`/`data_progress`/`control_progress`/`tx_op_flags`/`tx_msg_order`/`rx_msg_order`/`tx_comp_order`/`inject_size` (typed `Threading`, `Progress`, `OpFlags`, `MsgOrder`); `Domain::threading`/`data_progress` | done |
| mr_mode negotiation: `FabricInfo::get_negotiated` (fi_mr(3) ACK path) + typed `MrMode` bits (`FI_MR_LOCAL/RAW/VIRT_ADDR/ALLOCATED/PROV_KEY/MMU_NOTIFY/RMA_EVENT/ENDPOINT/HMEM/COLLECTIVE`, `BASIC`/`SCALABLE` compat) + `Info::mr_mode`/`mr_key_size` + `Domain::mr_mode` | done |
| MRs: `fi_mr_reg`/`fi_mr_regattr` (`Mr`, access/key/desc accessors, borrow-checked close order) | done |
| `FI_MR_ENDPOINT` data path: `Mr::bind_ep` (`fi_mr_bind` flags 0 + `fi_mr_enable`) → `MrEp` (endpoint-bound MR, MR-before-EP close order borrow-checked, endpoint-scoped key docs) | done — target-verified on CXI hardware (see below); on non-ENDPOINT providers it fails loudly (probed 1.22.0 tcp/tcp;ofi_rxm: `-FI_ENOSYS`) |
| RMA: `fi_write`/`fi_read`/`fi_inject_write` (remote_addr + mr_key model, per-op CONTRACTs) | done |
| Atomics: `fi_atomic`/`fi_fetch_atomic`/`fi_compare_atomic` + `fi_*_atomicvalid` (typed i32/i64/u32/u64 surface; ops Write/Add/Min/Max/Bor/Band/Bxor, plus Read in the fetch family; swaps in the compare family; probed-valid but unwrapped: Prod, Lor/Land/Lxor, Cswap_ne/Mswap and the ordered swaps Cswap_le/Cswap_lt/Cswap_ge/Cswap_gt) | done |
| Counters: `fi_cntr_open` + add/set/read/readerr/wait (`Cntr`, threshold semantics, multi-ep binding) | done |
| Counter bind flags: `Domain::endpoint_cntr_with` + `CntrBind` (`SEND`/`RECV`/`WRITE`/`READ`; `REMOTE_*` need `FI_RMA_EVENT`). `endpoint_cntr` keeps `FI_SEND`/`FI_RECV`, so its TX counter never counts RMA/AMO completions | done |
| Background progress: `Domain::progress_handle` → `ProgressHandle` (`Send`, `fi_cntr_read` only; `Some` only on a GRANTED `FI_THREAD_SAFE` domain) — a passive `FI_PROGRESS_MANUAL` target's progress thread (`tests/progress_handle.rs`, `probes/progress_probes.md`) | done |
| Shared Rx contexts: `fi_srx_context` + `Srx::trecv` (one queue bound to many endpoints, probed provider matrix) | done |
| Scalable endpoints: `fi_scalable_ep` + `fi_tx_context`/`fi_rx_context` + `fi_rx_addr` addressing (probed matrix; live on `sockets`) | done |
| Event queues: `fi_eq_open`/`fi_eq_read`/`fi_eq_readerr` (`Eq`, polling reads — the join contract's EQ) | done |
| Collectives: `fi_query_collective` (typed op/datatype inputs, fi_collective(3)) + AV sets (`fi_av_set` + membership ops) + `fi_join_collective` → `Mc` (on `CollEp`, the `endpoint_coll` type that binds the EQ) + `barrier`/`barrier2`/`broadcast`/`allreduce`/`allgather`/`scatter`/`alltoall`/`reduce`/`reduce_scatter`/`gather` (typed i64/u64) | done — **works on `tcp;ofi_rxm` stacks built from `FI_COLLECTIVE`-caps info** (1.22.0 rxm util-coll: barrier/broadcast/allreduce/allgather/scatter implemented, the rest `-FI_ENOSYS`); every other installed provider answers `-FI_ENOSYS` across the query/av_set/group-op surface — the 1.22.0 C-level joins on a cap-less rxm ep and on an EQ-less caps ep are segfaults, not errnos, which the wrapper refuses by construction (`probes/epic5_probe.c`, `probes/epic5_fix_probe.c`) |
| Provider-specific `fi_ext_*` surfaces | out of v1 scope |

Threading: all object handles are pinned `!Send + !Sync` (compile_fail doctests + a static-assert matrix). libfabric's FI_THREAD_* models are application contracts, not properties a raw wrapper can vouch for — the ucx-rs #235/#48 lesson. Wrappers that cross threads carry their own audited SAFETY docs, and both exist only on an `FI_THREAD_SAFE` grant. `SafeDomain` (`src/safe.rs`) takes a `Domain` by value, refuses any other granted threading, and opens `Send + Sync` AV, CQ, counter and endpoint handles (`SafeAv`, `SafeCq`, `SafeCntr`, `SafeEp`) whose raw insides are private and whose endpoint binds run the same-domain check below, so nothing of another domain can be bound to them. Every AV/CQ/counter carries a close gate (`src/gate.rs`): the safe handles and `ProgressHandle` hold it shared for each call, and an endpoint's bring-up and close hold the gates of everything it binds exclusive, because 1.22.0 rxm (and shm) tear an endpoint down before taking it off its CQ/counter/AV lists, and link it before it is enabled. For a raw stack, `ProgressHandle` is `Send` and not `Sync`: it can only call `fi_cntr_read`, and it exists only when the domain's granted threading is `FI_THREAD_SAFE` (checked at runtime), and every bind in the crate refuses an object from another domain (an AV/CQ/counter/srx at endpoint bring-up, an endpoint at `Mr::bind_ep`; `-FI_EINVAL`; libfabric 1.22 itself accepts such endpoint binds on `tcp`/`shm`), so whatever its `fi_cntr_read` progresses (the bound endpoints on shm/rxm counters, the counter's own domain on plain tcp) belongs to that SAFE domain. Both facts are what its SAFETY text rests on.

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

## LTO-ready shims (opt-in)

Most of libfabric's object API is `static inline` ops-table dispatch
that bindgen cannot translate, so `fi-sys` calls it through a compiled C
shim (`shim.c`: one extern wrapper per op, `extern fi_shim_*`). That
reintroduces a call boundary the `static inline` keyword was there to
remove. Cross-language LTO restores the **wrapper-boundary half** of the
inline intent: with `FI_SHIM_LTO=1`, `fi-sys/build.rs` compiles
`shim.c` with **clang `-flto=full -O3`** — LLVM bitcode — so a consumer that
links with linker-plugin LTO can inline the shim body into the Rust
caller. What LTO does **not** touch:

- The **ops-table indirect dispatch** (`ep->tx->ops->send(...)`) is
  libfabric's design — the provider is selected at runtime, and the
  function-pointer hop stays no matter what the linker does.
- The boundaries LTO removes here are the extern call to `fi_shim_*`
  and its PLT/GOT entry (~1-3 ns per op).

`FI_SHIM_LTO=1` requires a clang: `CC` is probed first, then `clang` on
`PATH`. If only gcc is found the build **fails loudly** — `cross-language
LTO needs clang (LLVM bitcode); gcc cannot merge with rustc` — and never
falls back silently (a gcc-built shim is ELF machine code; the final
link could not inline it and the "LTO build" would be a lie). The
default path (no env) compiles the shim with byte-identical flags to
before, honoring Cargo's `OPT_LEVEL` through `cc` as always — CI (Tier 0
/ MSRV / Tier 1, no clang in those images) never sets `FI_SHIM_LTO`, so
the default path is the only one CI exercises.

The crate only makes the shims LTO-*ready*; the final link is a
**consumer** setting (per the charter, no flags leak into the
consumer's build). The verbatim recipe:

```bash
RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld' \
CARGO_PROFILE_RELEASE_LTO=fat \
FI_SHIM_LTO=1 cargo build --release
```

Every piece is load-bearing, and none substitutes for another:

- `-Clinker-plugin-lto=yes` — rustc emits LLVM bitcode and defers
  codegen to the link, so it is the link (not rustc) that merges the
  shim's bitcode into Rust callers.
- `-Clink-arg=-fuse-ld=lld` — the linker must be **lld**, the LLVM
  linker that reads bitcode; the rustc book's own link examples pass
  exactly this, and passing `-flto` to the linker driver is NOT a
  substitute (without an LLVM linker the bitcode cannot be read). No
  `-Clinker=clang` is needed on a stock Rustup toolchain — collect2
  resolves the toolchain's bundled `rust-lld`, which matches rustc's
  LLVM by construction, and `-Clinker=clang` would throw that away.
- `CARGO_PROFILE_RELEASE_LTO=fat` — fat LTO on the Rust side; the
  plugin's default is thin. (`[profile.release] lto = "fat"` in the
  consumer's Cargo.toml is the persistent equivalent — no Cargo.toml
  in THIS repo sets `lto`; the env var keeps the recipe copy-pasteable.)
- The shim side is `-flto=full` — clang documents bare `-flto` as full;
  spelling the mode makes the match with the fat path obvious.

**Version match (required):** the clang that compiles the shim — and
its lld, wherever the link resolves lld from — must match `rustc -vV`'s
LLVM version. On Beast today that is rustc 1.96.0 / LLVM 22.1.2;
Debian's apt clang is 19 (the rustc book's own table pairs clang 19
with Rust 1.82-1.86) and will NOT link this rustc's bitcode. "Install
clang" must mean a **matching** clang — e.g. the llvm.org apt packages
for LLVM 22, or point `CC` at one — not `apt install clang`.

### Expected magnitude (stated honestly)

- The win is the removal of one extern-call + PLT/GOT boundary per op:
  **~1-3 ns**.
- On `tcp;ofi_rxm` at **~4.3 µs/op** (`osu_latency` 8 B median
  half-RTT, `BENCHES.md`; `osu_atomic` runs ~5 µs/op at 0.209 ops/µs)
  that is unmeasurable noise — the gap there is provider emulation,
  not the wrapper boundary.
- On hardware providers (CXI) with **~1 µs ops** it is a few tenths of
  a percent.
- The **fat-LTO-across-Rust-crates** win (+19% measured on `gups` in
  the earlier campaign) is already available to any consumer via
  `lto = "fat"` alone — with or without this PR.

### A/B runbook + the measured Beast result

`probes/lto_ab.sh` is the committed runbook. It builds three arms in
separate `--target-dir`s so the shim effect is isolated from Rust-side
fat LTO:

- **A0**: default gcc shims, no LTO (what consumers get today)
- **A1** (control): gcc shims + **B's exact link** (`-Clinker-plugin-lto=yes`, lld, fat). Only the shim compiler differs, and gcc ELF shims can't be inlined into bitcode.
- **B**: `FI_SHIM_LTO=1` + the consumer LTO link above

```bash
CC=clang-22 ./probes/lto_ab.sh osu_atomic 41
```

Before any timing it md5s all three binaries (must differ), checks that the
A0/A1 shims are really gcc-built (`.comment`; a `CC=clang-22` on the
command line is stripped for those builds), and checks that **inlining
happened**: B must have zero `fi_shim_*` symbols while A1 still has
them. Then it runs interleaved reps (A0, A1, B, …) and compares medians
of the bench's full-precision `aggregate` rate (wall time is mostly
PE spawn and fabric setup and would bury the effect). Finally it runs a
paired sign test; a delta that isn't significant is printed as *no
detectable effect*.

**Measured on Beast** (Debian clang 22.1.8 vs rustc 1.96.0 / LLVM
22.1.2, `tcp;ofi_rxm`, `osu_atomic`, 41 interleaved reps per execution):

- **Inlining witnessed:** `fi_shim_*` text symbols A1 = 17 → B = 0; the
  shim archive in B is LLVM IR bitcode, and B's hot loop calls the
  provider op through the ops table directly
  (`mov 0x40(%rdi),%rax; call *0x8(%rax)`), with no thunk.
- **Current control (A1 = B's exact link), one execution, machine
  under load** (load ~9; local LLM inference running): B vs A1 +0.17%,
  B faster in 24/41 paired reps, p = 0.35. **No detectable effect.**
- **Earlier control (A1 = fat LTO with the default linker), three
  executions on a quiet machine:** B vs A1 +0.69% (25/41, p = 0.21),
  −0.17%, +0.43% (20/41, p = 1.00). The sign flips. That control
  differed from B in both shim inlining and linker, so these runs bound
  the two effects together, and the combined effect was null too.
- **Context (A1 vs A0):** +0.15% (p = 0.76), −0.10% (p = 0.76), −0.64%
  under load (p = 0.21). Nothing either.

As predicted: the inlining is real, but a few ns per op can't be seen
under `tcp;ofi_rxm`'s ~4.9 µs software-emulated atomics. The verdict
measurement belongs on CXI hardware, which Beast doesn't have. Run the
same command there.

## CXI / Slingshot portability (FI_MR_ENDPOINT)

The CXI provider (Cray Slingshot: Rosetta switch + Cassini NIC) negotiates
differently from the software providers this crate is developed against —
fi_cxi(7), v1.22.0: "The provider implements scalable memory registration.
The provider requires FI_MR_ENDPOINT. FI_MR_ALLOCATED is required if ODP
in not enabled or not desired. Client specified 32-bit MR keys are the
default unless FI_MR_PROV_KEY is specified." The wrapper surfaces that
contract without claiming any hardware behavior it could not measure:

- **What is negotiated.** `FabricInfo::get_negotiated(caps, supported_mr_modes)`
  sets the hints' `domain_attr.mr_mode` to the bits the app ACKs — fi_mr(3):
  "By setting an mr_mode bit, the application has agreed to adjust its
  behavior as indicated. ... A provider will clear an mr_mode bit if it is
  not needed." Returned records carry only requirement bits inside the
  ACKed set (asserted by tests on every record); `Info::mr_mode` /
  `Info::mr_key_size` / `Domain::mr_mode` expose what survived. An app that
  needs its `requested_key` honored acks everything **except**
  `FI_MR_PROV_KEY`; a Slingshot-ready app acks at least
  `FI_MR_ENDPOINT | FI_MR_ALLOCATED`.
- **What the data path does.** Per fi_mr(3) FI_MR_ENDPOINT, MRs on such
  domains "are created in a disabled state and must be bound to an endpoint
  prior to being enabled": `Mr::bind_ep(&ep)` performs
  `fi_mr_bind(mr, ep, 0)` + `fi_mr_enable(mr)` and returns an `MrEp`
  borrowing the endpoint — the MR-before-endpoint close order is
  borrow-checked, and CXI 1.22's `cxip_mr_close` releases the binding
  itself (source-verified, prov/cxi/src/cxip_mr.c). The key is
  endpoint-scoped: it is only usable through the bound endpoint.
- **What the probe measures.** `probes/cxi_mode_probe.c` (default provider
  `cxi`; on Beast pass `tcp;ofi_rxm`) prints the runtime fi_version, the
  record's threading/progress/caps, the decoded mr_mode bits, mr_key_size,
  the fi_atomicvalid/fi_fetch_atomicvalid/fi_compare_atomicvalid matrix
  for i64/u64/i32/u32, and executes the live register→bind→enable→
  key-readback→close sequence with client key `0x5EED0001` (openshmem-rs's
  heap key, inside CXI's 32-bit client keys).
- **What is Beast-verified.** The negotiation contract end-to-end (every
  installed provider returns requirement sets inside the ACKed bits;
  `FI_MR_BASIC` round-trips uncleaned; rxm clears acked bits it does not
  need), the decoded-`mr_mode` surface, and the loud failure of `bind_ep`
  on non-ENDPOINT providers (`-FI_ENOSYS`, MR closes cleanly).
- **What remains target-verified (no Cassini on Beast).** CXI's actual
  returned mr_mode bits (fi_cxi(7) says ENDPOINT required, ALLOCATED
  unless ODP — measure, don't trust prose), the bind→enable→key equality
  on hardware, the AMO matrix on Cassini, and `fi_close` of a bound MR
  on any FI_MR_ENDPOINT provider other than CXI (fi_mr(3) allows
  `-FI_EBUSY` for associated MRs; no such provider is known).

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
