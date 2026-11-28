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


## v0.1.0-dev — Epic 2 PR: message endpoint (AV, CQ, EP, tagged messaging)

### Added

- **`fi-sys` shim growth (Epic 2 set, nothing speculative).** New
  extern wrappers for the static-inline dispatchers this PR wraps:
  `fi_shim_av_open`/`av_insert`/`av_lookup`/`av_straddr`,
  `fi_shim_cq_open`/`cq_read`/`cq_readerr`,
  `fi_shim_endpoint`/`ep_bind`/`enable`, `fi_shim_getname`, and
  `fi_shim_tsend`/`trecv`/`tinject`. The committed bindings were
  regenerated via `FI_GENERATE_BINDINGS=1` and copied back: the diff
  is exactly the 13 new extern declarations, zero churn elsewhere.

- **`av`: address vectors.** `Av<'d>` (`fi_av_open`, closed in `Drop`,
  borrowing its `Domain` so the close order is borrow-checked),
  `AvAttr` (FI_AV_MAP/FI_AV_TABLE, rx_ctx_bits, count — shared-AV
  fields deliberately absent), `insert` (fi_av_insert, count 1,
  honest `-FI_EIO` for the "inserted 0 of 1" case), `lookup`
  (length-query pattern; the CONTRACT docs state that a fabricated
  `fi_addr_t` is provider-level UB — observed SIGSEGV in tcp's table
  lookup — which no wrapper can defend against), and `straddr`
  (fi_av_straddr) with honest docs that the string is display-only:
  libfabric has no str→addr inverse on the AV (insertsvc takes
  node/service, a different format). `FiAddr`, `FI_ADDR_UNSPEC` and
  `FI_ADDR_NOTAVAIL` restated as `u64::MAX` (the header macros are
  casts bindgen does not translate).

- **`cq`: completion queues + the typed reader.** `Cq<'d>`
  (`fi_cq_open` in `Drop`, borrowing the domain), `CqAttr` (size +
  format; wait objects are a later epic — every CQ here is polled),
  `CqFormat` (all five `FI_CQ_FORMAT_*` values), and
  `Cq::read_tagged` — the explicit FI_CQ_FORMAT_TAGGED reader
  (asserts the CQ was opened Tagged: interpreting another format's
  entries would be a type confusion) returning
  `Ok(Some(entry))/Ok(None)`/`Err(-FI_EAVAIL)` (error completions
  are NOT swallowed: readerr is the documented drain path).
  `Cq::readerr` returns a typed `CqErrEntry`. Reads take `&self`, not
  `&mut self`: polling a CQ *while the endpoint that borrows it is
  alive* is the canonical pattern, `fi_cq_read` needs no
  exclusivity, and the `!Sync` pin is what stops cross-thread
  sharing. Honest field validity on `TaggedEntry`: tag/len/buf/data
  are receive-side fields — rxm 1.22.0 zeroes them on send
  completions (`rxm_cq_write_tx_comp`), so sends correlate by
  `op_context` only.

- **`ep`: endpoints with the full mandatory lifecycle.**
  `Domain::endpoint(info, av, tx, rx)` performs the complete
  fi_endpoint(3) sequence — `fi_endpoint` from the `fi_info` hint →
  `fi_ep_bind` AV → `fi_ep_bind` TX CQ with FI_TRANSMIT → `fi_ep_bind`
  RX CQ with FI_RECV → `fi_enable` — and on any step's failure closes
  the partial endpoint and returns the error (no leak). There is no
  way to obtain an unbound or unenabled `Ep` through safe code.
  `Ep<'d, 'av, 'tx, 'rx>` borrows the domain, AV and both CQs, so the
  close order (endpoint before every bound resource) is
  borrow-checked, not hoped for. `getname` (fi_getname) uses the
  size-query contract of fi_getname, probed live against 1.22
  tcp/tcp;ofi_rxm (NULL buffer → rc=-257, the needed size through
  `len`). `av_lookup`'s size query is the OTHER form — success-with-
  size (rc=0 with the size through `len`, util_av.c's
  ofi_ip_av_lookup) — and the two SAFETY comments + this entry now
  say so separately. The first draft claimed both were -FI_ETOOSMALL;
  the gate reviewer's live probe corrected av_lookup's half.

- **Tagged messaging with honest completion semantics.** `tsend` /
  `trecv` are `unsafe` with per-operation CONTRACT docs (buffer valid
  and untouched until the completion is read; context opaque to
  libfabric, returned as `op_context` for correlation; desc NULL
  until the MR epic). `tinject` is safe — the provider copies the
  buffer synchronously, which is exactly why it generates **no send
  completion** (stated in the docs, not hidden). `-FI_EAGAIN` is
  documented as transient, not failure: verified against 1.22.0
  tcp;ofi_rxm, the *first* send to a new peer returns it while rxm's
  eager connection handshake runs, and the domain is
  FI_PROGRESS_MANUAL, so retries drive progress with CQ reads. The
  wrappers deliberately do NOT hide the retry — that would paper
  over the request-based semantics the charter forbids hiding.

- **Threading pins grow.** `Av`, `Cq`, `Ep` pinned `!Send + !Sync`
  (matrix in `src/threading_assert.rs` + compile_fail doctests in the
  crate docs); `TaggedEntry`/`CqErrEntry` left as the type system
  holds them (`!Send + !Sync`: they carry raw pointers) — no
  contract-justified impls.

- **Tests.** Unit: AV insert→lookup→straddr roundtrip on BOTH
  FI_AV_MAP and FI_AV_TABLE (self-insert, the standard
  single-process pattern; FI_AV_TABLE asserts index 0), fresh-CQ
  empty reads (`-FI_EAGAIN` for both read and readerr — the
  completion-producing reads cannot be faked on one ep and are NOT:
  the real thing is the multi-process test), read_tagged refusing a
  Msg-format CQ (should_panic), getname stability. Multi-process
  (`tests/tagged_ping.rs`): the test binary spawns two child
  processes of itself (no launcher — the charter is explicit that
  this crate is standalone), PEs exchange endpoint addresses via a
  temp-file handshake on tcp;ofi_rxm, and run a tagged ping: PE0
  tsend `PING?` → PE1 recv completion (payload+tag+context), PE1
  tsend `PONG!` → PE0 recv completion (payload+tag+context), both
  sides assert their send completions by context correlation, and a
  third `tinject` `EAGER` leg exercises the eager path (PE1 asserts
  its recv completion). The parent asserts exit 0 and the "PEn OK"
  marker from both children; PEs write diagnostics to the real stderr
  (a hard `process::exit` bypasses libtest's capture — the harness
  never dumps captured output for a test that ends that way).

### Fixed (within the PR)

- **EAGAIN retry semantics (found by the real multi-PE run).** The
  first 2-PE run deadlocked 120s: PE0's `fi_tsend` returned
  `-FI_EAGAIN` (rxm eager connect, FI_PROGRESS_MANUAL) and the naive
  `?` treated it as fatal. Probe binaries in C reproduced it against
  the installed 1.22.0; the rxm source (rxm_get_conn) confirmed the
  semantics. The test now retries with progress polls; the docs
  state the transient honestly instead of hiding it.
- **Send-completion tag over-assertion.** The first passing-traffic
  run failed on `entry.tag == 0` for a send completion: rxm zeroes
  tag/len/buf/data for TX completions by design. Assertions now
  correlate sends by `op_context` (the documented key) and assert
  tags on the receive side.
