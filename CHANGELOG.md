# Changelog

## v0.1.0-dev — PR #1: scaffold/init

### Added

- **Workspace + charter.** Root `Cargo.toml` (workspace: `fi-sys`,
  `libfabric-rs`), dual MIT/Apache-2.0 licensing, `CHARTER.md` (the
  founding commit on `main`). MSRV pinned to Rust 1.78, edition 2021,
  matching the ucx-rs ecosystem conventions.

- **`fi-sys`: committed bindgen bindings for libfabric 1.22.**
  `build.rs` (modeled on ucx-sys) discovers libfabric via `FI_PREFIX`
  (default `$HOME/opt/libfabric`, then `/usr`, then a pkg-config
  fallback), guards the header API version — **1.22 only**, the charter
  baseline, enforced in EVERY build mode and BEFORE any C compilation —
  and links `libfabric` with an rpath to the discovered prefix. The
  committed `src/bindings.rs` is the source of truth (bindgen is opt-in
  via `FI_GENERATE_BINDINGS=1` and writes only to `OUT_DIR`), generated
  with allowlists `fi_*` functions/types, `fid_*` handle structs, `FI_*`
  constants from `rdma/fabric.h` + the API sub-headers
  (`fi_domain.h`, `fi_endpoint.h`, `fi_eq.h`, `fi_cm.h`, `fi_tagged.h`,
  `fi_rma.h`, `fi_atomic.h`, `fi_collective.h`, `fi_trigger.h`,
  `fi_errno.h`). ~4.4k lines: 100 `fi_*`/`fid_*` structs (info/domain/
  endpoint/AV/CQ/counter/MR attrs, all ops tables), 317 `FI_*`
  constants, the bootstrap functions and enums rustified.

- **`fi-sys` shim for static-inline dispatchers.** libfabric declares
  most of its object API (`fi_close`, `fi_domain`, `fi_endpoint`,
  `fi_tsend`, ...) as `static inline` ops-table dispatchers that
  bindgen does not translate (verified against bindgen 0.72's
  `generate_inline_functions`: emits none). Rather than re-implementing
  libfabric's dispatch in Rust, `shim.h`/`shim.c` declare and compile
  thin extern wrappers (`fi_shim_close`, `fi_shim_domain`) against the
  same headers the bindings describe; the set grows per PR as more
  surface is wrapped. Nothing speculative is bound.

- **`libfabric-rs` crate skeleton.** Module docs narrate the
  born-LLM-generated provenance and reference the charter. Wrappers:
  `error::Error` (negative-errno + `fi_strerror`), `info::FabricInfo`
  (owns one `fi_getinfo` list, freed with `fi_freeinfo`) with
  `info::Info<'a>` borrowed nodes (provider/fabric/domain names),
  `fabric::Fabric` (`fi_fabric`, closed in `Drop`), `domain::Domain<'f>`
  (`fi_domain`, borrowing its `Fabric` so the drop order — domain
  before fabric — is borrow-checked, not hoped for). Every `unsafe`
  block carries SAFETY text stating what the type KEEPS and what the
  CONTRACT demands.

- **Threading pins (the #235/#48 lesson applied to FI_THREAD_*).**
  `src/threading_assert.rs` pins `Fabric`, `Domain`, `FabricInfo` and
  `Info` `!Send + !Sync` via a static-assertions matrix, and the crate
  docs carry `compile_fail` doctests proving the pins: FI_THREAD_*
  models are application contracts a raw wrapper cannot vouch for, so
  no contract-justified `Send`/`Sync` ships; consumers assert at their
  own audited boundary, and per-model wrappers (the `MtWorker`
  pattern) are future work.

- **Tests (real, no skip path):** `fi_getinfo` enumerates providers
  (asserts non-empty and `tcp` present; prints the full list — on
  Beast 1.22.0: tcp, tcp;ofi_rxm, udp;ofi_rxd, shm, sockets, sm2), a
  get/free/re-query cycle, and a bootstrap smoke test that opens
  `fi_fabric` + `fi_domain` on the first provider that accepts them and
  drops both in order. Plus the compile-time threading assert matrix
  and the compile_fail doctests.

- **CI (`.github/workflows/ci.yml`, tiered like ucx-rs).** All jobs
  build **libfabric 1.22.0 from source** (sha256-pinned tarball, cached
  `/opt` prefix) — ubuntu-24.04's `libfabric-dev` is 1.17.0, far below
  baseline, so apt is not a reliable path. Tier 0: fmt/clippy/test/doc
  against the committed bindings; MSRV job (Rust 1.78 check); Tier 1:
  `FI_GENERATE_BINDINGS=1` (fresh bindgen + guard output asserted) with
  a negative test that fake 1.21 headers fail the version guard.
  Runners are x86_64; aarch64 (Spark GB10) is covered locally in later
  epics per the charter.

### Fixed (within the PR)

- **`LD_LIBRARY_PATH` for dependent crates' test binaries.** fi-sys's
  rpath link-arg only reaches fi-sys's own artifacts (cargo does not
  propagate a dependency's link-args to dependents — first CI run
  caught this: `libfabric-rs` test binaries could not load
  `libfabric.so.1`). CI now sets `LD_LIBRARY_PATH=$FI_PREFIX/lib` and
  the README documents it (the ucx-sys pattern).
- **Version guard ordering.** The guard now runs FIRST in build.rs, in
  every mode: a wrong-API `FI_PREFIX` fails with the clear version
  message instead of a C-compiler include error from the shim compile
  (caught by the local negative probe).

