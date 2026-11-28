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


## v0.1.0-dev — Epic 3 PR: memory regions, RMA, remote atomics

### Added

- **`fi-sys` shim growth (Epic 3 set, nothing speculative).** New
  extern wrappers for the static-inline dispatchers this PR wraps:
  `fi_shim_allocinfo` (`fi_allocinfo`, needed for capability-hinted
  getinfo), `fi_shim_mr_reg`/`mr_regattr`/`mr_desc`/`mr_key`
  (domain->mr), `fi_shim_write`/`read`/`inject_write` (ep->rma), and
  `fi_shim_atomic`/`fetch_atomic`/`compare_atomic`/
  `atomicvalid`/`fetch_atomicvalid`/`compare_atomicvalid`
  (ep->atomic). The committed bindings were regenerated via
  `FI_GENERATE_BINDINGS=1` and copied back: the diff is exactly the 14
  new extern declarations, zero churn elsewhere.

- **`mr`: memory regions.** `Mr<'d>` (`fi_mr_reg`/`fi_mr_regattr`,
  closed in `Drop` via `fi_close`, borrowing its `Domain` so the close
  order — MR before domain — is borrow-checked). `MrAccess` (the
  FI_READ/FI_WRITE/FI_RECV/FI_SEND/FI_REMOTE_READ/FI_REMOTE_WRITE
  access bits, `|`-composable), `MrAttr` (requested_key/context
  builder mirroring `fi_mr_attr` — the raw struct's `offset` is
  reserved, always 0, and deliberately has no builder), and the
  accessors: `Mr::key`
  (`fi_mr_key` — the value a remote peer addresses the region with),
  `Mr::desc` (`fi_mr_desc` — documented as provider-LOCAL: a remote
  peer never uses it, fi_rma.3), `Mr::len`. The SAFETY docs state what
  the type KEEPS (sole fid ownership, borrow-checked close order) and
  the CONTRACT it demands: the buffer must outlive the `Mr` and stay
  mapped/valid for the whole registration — the registration covers
  EXACTLY the bytes passed, and providers with `FI_MR_ALLOCATED` make
  freeing/mmapping under it UB. Honest `requested_key` docs: honored
  only by providers without `FI_MR_PROV_KEY` — verified on 1.22.0,
  `tcp;ofi_rxm` (mr_mode 0) returns the requested key as-is, `tcp`
  (mr_mode FI_MR_BASIC) assigns its own.

- **`rma`: one-sided reads and writes.** `Ep::write` / `Ep::read`
  (unsafe, per-op CONTRACT: buffer valid and untouched until the TX-CQ
  completion with the posted `context` is read; `remote_addr`+`mr_key`
  address the peer's region; a range outside it is provider-level UB,
  not an error return) and `Ep::inject_write` (safe — the provider
  copies synchronously, and **no send completion is generated**, like
  `fi_tinject`; `-FI_EMSGSIZE` documented for the inject_size limit).
  The addressing model is stated on the ops per fi_mr.3: a 0-based
  offset into the peer's region when the peer's `mr_mode` lacks
  `FI_MR_VIRT_ADDR` (verified: 1.22.0 `tcp;ofi_rxm`, mr_mode 0), the
  peer's virtual address when set — the application's address exchange
  must agree on the convention. desc is NULL with the same
  `FI_MR_LOCAL` caveat as the tagged ops.

- **`atomic`: remote atomics on a typed i64/u64 surface.**
  `AtomicElem` (sealed trait: `i64`→`FI_INT64`, `u64`→`FI_UINT64`) so
  no fabricated datatype value can reach the provider; `AtomicOp`
  (Write=`FI_ATOMIC_WRITE`, Add=`FI_SUM` — the integer add op of
  fi_atomic.3, there is no FI_ATOMIC_ADD opcode), `FetchAtomicOp`
  (Add, Read=`FI_ATOMIC_READ`), `CompareAtomicOp` (Cswap=`FI_CSWAP`).
  `Ep::atomic`/`fetch_atomic`/`compare_atomic` are unsafe with
  per-op CONTRACTs (operands/compares/results all valid until the TX
  completion is read — results are written lazily; slice counts
  asserted equal; count 0 rejected), and `Ep::atomic_valid`/
  `fetch_atomic_valid`/`compare_atomic_valid` are the safe `fi_*`
  probes returning `Ok(max_count)` or the provider's rejection errno.
  Rejections are errors, never UB: the `fi_*valid` probes are the
  authority at runtime. The observed 1.22.0 `tcp;ofi_rxm` matrix
  (live-probed, gate reviewer verified) — the provider supports MORE
  than this crate wraps: atomic/fetch: Write/Add/Min/Max AND the
  bitwise ops (PROD/LOR/LAND/BOR/BAND/LXOR/BXOR) all valid (max_count
  2036); fetch additionally ATOMIC_READ; swaps rejected on both.
  compare: CSWAP/CSWAP_NE/MSWAP AND the ordered variants (CSWAP_LE/
  LT/GE/GT) valid (max_count 1018). This crate wraps only a typed
  subset (Write/Add; fetch Add/Read; compare Cswap). The probed-valid
  ops this crate does NOT wrap — Min/Max and the bitwise ops on both
  atomic and fetch, fetch Write, and compare's CSWAP_NE/MSWAP plus
  the ordered variants — are simply not surfaced; adding them is
  future work. The unwrapped remainder (the swaps on atomic/fetch,
  and ATOMIC_READ on the atomic family) IS provider-rejected. The
  `fi_*valid` probes are the runtime authority. The first draft of
  this entry claimed
  "everything else rejected"; the gate reviewer's live probe
  corrected it.

- **Hinted getinfo.** `FabricInfo::get_with_caps(caps)` (getinfo with
  `fi_allocinfo` hints, caps set, freed after the query) because the
  one-sided surface needs providers that advertise the ops: verified
  on 1.22.0 `tcp;ofi_rxm`, HINTLESS records report caps without
  `FI_ATOMICS` (0x…13f0e) while the caps-hinted query returns
  `FI_RMA|FI_ATOMICS` records (0x…13f1e) — and the multi-process test
  asserts the record advertises them before building its endpoint.
  `Info::caps()` exposes `fi_info.caps` for such selection.

- **Threading pins grow.** `Mr` pinned `!Send + !Sync` (matrix in
  `src/threading_assert.rs` + a compile_fail doctest in the crate
  docs).

- **Tests.** Unit: MR registration through both constructors with
  accessor reads; the positive atomic-validity matrix on the first
  caps-advertising provider (caps-hinted walk). Multi-process
  (`tests/rma_amo_ping.rs`, the tagged_ping self-spawning pattern,
  forced `tcp;ofi_rxm`): PE0 registers a 64-byte target (full access
  set, requested_key 0x1234), asserts `mr.key() == 0x1234` (the mr_mode
  0 contract), and sends the addressing pair to PE1 by tagged message;
  PE1 then drives nine legs with a STRICT ping-pong (op → TX
  completion → tagged ack → PE0 checks its own memory → tagged go →
  next leg — the first C probe run showed a one-way ack lets PE1 run
  ahead of PE0's checks, so the go message is load-bearing):
  `fi_write` "RMA WRITE" (PE0 asserts the bytes), `fi_inject_write`
  "INJECT" at +32 plus a 1-byte barrier write at +63 whose completion
  orders the inject (the fabtests pattern; reliable ordered transport),
  `fi_read` the bytes back (PE1 asserts the round trip),
  `fi_atomic` i64←100, `fi_fetch_atomic` i64+=5 (PE1 asserts the
  fetched 100, PE0 the 105), `fi_compare_atomic` i64 105→999 (both
  sides assert), cswap u64 0→0xC0FFEE, a MISMATCHED i64 cswap (no
  swap; PE1 asserts the returned old value 999, PE0 the untouched
  cell), and `fi_fetch_atomic` ATOMIC_READ u64 (fetches 0xC0FFEE,
  cell untouched). Every completion is correlated by `op_context`;
  every op is posted through the EAGAIN retry + progress-poll path.

### Fixed (within the PR)

- **Caps-hinted bootstrap (found by the real 2-PE run).** The first
  Rust run failed PE-side with `provider tcp;ofi_rxm lacks
  FI_RMA|FI_ATOMICS caps: 0x18000000013f0e`: the HINTLESS getinfo
  record for rxm does not advertise FI_ATOMICS, so the endpoint was
  built from a record whose caps exclude the ops the legs post. The
  C probe had used hints from the start, which is why it never hit
  this. `FabricInfo::get_with_caps` (plus the `fi_shim_allocinfo`
  shim) is the fix — the test builds its endpoint from the
  caps-advertised record and asserts it.
