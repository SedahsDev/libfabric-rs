# Changelog

## v0.1.0-dev — #17: `SafeDomain`, a thread-safe domain for OpenSHMEM MULTIPLE

### Added

- **`SafeDomain`** (`src/safe.rs`): `SafeDomain::new(Domain)` wraps a
  domain whose GRANTED threading (`Domain::threading`, the provider's
  `fi_info` record, not the hint) is `FI_THREAD_SAFE`, and refuses every
  other grant with `NotThreadSafe`, which hands the domain back unchanged
  (`granted()`, `into_domain()`) so a caller can fall back to a lower
  thread level. It opens `Send + Sync` handles: `SafeAv` (`av_open`),
  `SafeCq` (`cq_open`), `SafeCntr` (`cntr_open`, with `progress()` = the
  `fi_cntr_read` progress call any number of threads may make at once)
  and `SafeEp` (`endpoint`, `endpoint_cntr_with`: getname, tagged, RMA
  and atomic ops with the raw `Ep` CONTRACTs unchanged). `mr_reg` /
  `mr_regattr` return a plain `Mr`. Positive `assert_impl_all!(..: Send,
  Sync)` pins for all five sit beside the unchanged negative pins in
  `src/threading_assert.rs`; `NotThreadSafe` is pinned `!Send + !Sync`.
- **Soundness** (SAFETY text on the unsafe impls in `src/safe.rs`): the
  checked SAFE grant (fi_domain(3)); the domain is taken by value, so no
  raw object on it is alive at the wrap (`compile_fail,E0505` pin), and
  the raw `Domain`/`Av`/`Cq`/`Cntr`/`Ep` inside the wrappers are private
  (`compile_fail,E0616` pins), so every object a CQ or counter read can
  progress is a `SafeEp` of the same SAFE domain; endpoint binds run the
  existing same-domain check, so a resource of another domain, another
  `SafeDomain` included, is `-FI_EINVAL`, and so is an `fi_info` record
  whose threading is not SAFE. The 1.22.0 util/rxm/tcp lock
  evidence is cited per path, including where it is NOT a util lock
  (plain tcp's CQ `cq_lock` is `OFI_LOCK_NONE`; tcp serializes with its
  progress `active_lock` instead).
- **`SafeCntr::wait` refuses a `CntrWait::None` counter** with
  `-FI_ENOSYS` before any libfabric call. fi_cntr(3) already makes that
  wait invalid, but 1.22.0 plain tcp installs `xnet_cntr_ops` for such a
  counter, whose comment rules out other threads waiting in parallel.
- **Tests:** `two_threads_progress_one_counter_while_a_third_posts`
  (`tcp;ofi_rxm`, MANUAL progress: two threads loop `SafeCntr::progress`
  on one counter while a third posts 64 loopback `fi_write`s on the
  shared `SafeEp`; the main thread makes no libfabric call until the
  counter reaches 64; both progress threads return; data verified),
  `new_refuses_a_domain_grant_and_hands_the_domain_back` (plain `tcp`
  DOMAIN grant refused, domain still usable; SAFE grant accepted; a
  DOMAIN `fi_info` refused on the `SafeDomain`),
  `a_resource_of_another_safe_domain_is_refused`,
  `wait_on_a_wait_none_counter_is_refused`, the grant decision on every
  `Threading` value, and four `compile_fail` doctests with error codes.

### Fixed (gate round 2: close and bring-up races)

- **Dropping or building an endpoint while another thread reads its
  CQ or counter was a use-after-free in safe code** (grok-4.7 gate on
  e62a5f4). 1.22.0 rxm closes an endpoint's internal `msg_cq`
  (`rxm_ep.c:1236-1243`) before `ofi_endpoint_close` takes it off its
  CQs' and counters' lists (`rxm_ep.c:1267`, `util_ep.c:270-301`), and
  `fi_ep_bind` links it (`util_ep.c:67`, `160`) before `fi_enable`
  opens that `msg_cq` (`rxm_ep.c:1571`); the list walk of a concurrent
  `fi_cq_read` / `fi_cntr_read` (`util_cq.c:516-529`,
  `util_cntr.c:281-294`) then runs `rxm_ep_do_progress` on a freed or
  NULL CQ. The `ep_list_lock` the old SAFETY text cited orders the list
  only. New **close gates** (`src/gate.rs`): every `Av`, `Cq` and
  `Cntr` carries a `RwLock<()>`; every `SafeAv`/`SafeCq`/`SafeCntr`
  method and `ProgressHandle::progress` hold it shared for the libfabric
  call; every endpoint holds the gates of the AV/CQs/counters it binds
  exclusive across its bring-up (`fi_ep_bind`..`fi_enable`, and the
  failure-path close) and its `fi_close`, in address order. Per object,
  not per domain: endpoint data operations take no gate. The lock is an
  `Arc`, not a field the endpoint points into: openshmem-rs moves the
  bound `Av`/`Cq`/`Cntr` after a lifetime transmute (`Box::leak`), and
  a raw pointer into the moved value deadlocked `Drop` on a garbage
  futex.
- **The same window in the pre-existing `Send` `ProgressHandle`** (gate
  minor note 4): an endpoint built or dropped on the owner thread while
  a `ProgressHandle` progresses its counter crashed the same way on
  main. Covered by the same gates; its SAFETY point 3 no longer cites
  `ep_list_lock`.
- **`SafeCntr::wait` waits in slices** of at most 10 ms, each holding
  the counter's gate, and keeps going while a slice times out before the
  caller's timeout does, so a waiter holds up an endpoint close on that
  counter for at most one slice.
- **Tests (child processes, `testing::run_child`, so a SIGSEGV fails
  the test instead of the harness):**
  `safe_ep_drop_while_its_cq_is_read`,
  `safe_ep_drop_while_its_cntr_progresses`,
  `safe_ep_bring_up_while_its_cq_is_read`,
  `progress_handle_survives_endpoint_close` (each died with SIGSEGV in
  round 0 on 20/20 runs of e62a5f4; pass with the gates), and
  `safe_ep_churn_while_its_av_inserts` (shm AV-insert smoke; did not
  fail on e62a5f4, kept as the AV gate's concurrency check), plus two
  `gate` unit tests.
- **Bench:** `bench/src/bin/close_gate.rs`, the multi-thread A/B of the
  gate's cost (and of a domain-wide lock's) on real `SafeCq` reads and
  `SafeEp` posts.
- **Docs:** the module docs say what a counter's wait object does on
  plain tcp (anything but `FI_WAIT_NONE`/`FI_WAIT_FD` starts tcp's
  progress thread, `xnet_cq.c:477-488`) and that `SafeCntr` keeps the
  REQUESTED wait object; the acceptance test no longer says the writes
  complete "only" through the progress threads (`rxm_rma.c:235-237`).

### Changed (docs)

- `Domain`, `Cntr`, `progress` module, crate threading section,
  `threading_assert.rs` and README no longer say a per-model wrapper is
  future work or that `ProgressHandle` is the crate's one `Send` type.
  `ProgressHandle` stays `Send`, not `Sync`; its `progress` now also
  holds the counter's close gate (Fixed, above).

## v0.1.0-dev — #14: same-domain check on `Mr::bind_ep`, ProgressHandle SAFETY wording for tcp

### Fixed

- **`Mr::bind_ep` refuses an endpoint of another domain.** A `Mr` and an
  `Ep` from two domains of one fabric share the `'d` lifetime, so the
  pair type-checked and went straight to `fi_mr_bind`. `bind_ep` now
  compares the MR's domain with the endpoint's and returns `-FI_EINVAL`
  before any libfabric call (the consumed `Mr` drops, closing the unbound
  region), the same rule every `fi_ep_bind` path already follows. `Mr`
  and `Ep` now record their domain like `Cntr`/`Cq`/`Av`/`Srx`; the
  comparison is `domain::ensure_same_domain`, which
  `Domain::check_same_domain` now delegates to. This bind is not on the
  `fi_cntr_read` path (in 1.22 util only `ofi_ep_bind_cntr`, reached from
  `fi_ep_bind`, inserts into a counter's `ep_list`), so the
  `ProgressHandle` argument did not depend on it; the
  check makes "every bind refuses a foreign domain" literally true.
  Test: `foreign_domain_mr_bind_is_refused_on_tcp` (SAFE + DOMAIN plain
  `tcp` domains on one fabric: both cross pairs `-FI_EINVAL`, both
  same-domain controls tcp's own `-FI_ENOSYS`). It fails on main with
  `-FI_ENOSYS` for the cross pair.

### Changed (docs)

- **`ProgressHandle` SAFETY point 2** no longer says every util counter's
  read walks `ep_list`. That holds for shm and rxm (`ofi_cntr_progress`);
  plain tcp's counter read (`xnet_cntr_read`, or `ofi_cntr_read` ->
  `xnet_cntr_progress`, by wait object) runs `xnet_progress` on the
  counter's own domain instead. Both stay inside the counter's domain.
  Same correction in `ProgressHandle::progress`, `check_same_domain`'s
  docs, README's threading paragraph and `probes/progress_probes.md`
  (cross-domain binds).

## v0.1.0-dev — #11: hints builder, granted attributes, progress handle, counter bind flags

### Added

- **`Hints`** (`src/hints.rs`): an owned `fi_allocinfo` hint, freed with
  `fi_freeinfo` on drop, pinned `!Send + !Sync`. Builder methods:
  `caps`, `mr_mode`, `ep_type`, `provider` (`fabric_attr.prov_name`,
  copied with libc `strdup` because `fi_freeinfo` frees it with
  `free()`), `threading`, `data_progress`, `control_progress`,
  `tx_op_flags` and `msg_order` (tx and rx). `Hints::new()` is the zeroed
  allocinfo struct, the same hint `get_with_caps` always built.
  `FabricInfo::get_with_hints(&Hints)`.
- **Typed attribute values:** `Threading` and `Progress` enums with an
  `Other(u32)` arm (enum fields are read and written as raw `u32`, never
  as bindgen Rust enums, so an unexpected value is not undefined
  behaviour), and the `u64` newtypes `OpFlags` (`COMPLETION`,
  `INJECT_COMPLETE`, `TRANSMIT_COMPLETE`, `DELIVERY_COMPLETE`) and
  `MsgOrder` (generic, `RMA_*`, `ATOMIC_*`, `DATA`, `STRICT`).
- **Granted-attribute accessors on `Info`:** `threading`,
  `data_progress`, `control_progress`, `tx_op_flags`, `tx_msg_order`,
  `rx_msg_order`, `tx_comp_order`, `inject_size`.
- **`Domain::threading` / `Domain::data_progress`:** the grant of the
  `fi_info` the domain was opened from, recorded at `Domain::new` like
  `mr_mode`.
- **`Domain::progress_handle(&cntr) -> Option<ProgressHandle>`**
  (`src/progress.rs`): the crate's one `Send` handle. It returns `Some`
  only when the domain's GRANTED threading is `FI_THREAD_SAFE` and the
  counter was opened on that domain. `ProgressHandle::progress` calls
  `fi_cntr_read` and nothing else. The handle borrows the counter, is
  `Send` and not `Sync`. There is no CQ variant, because a second CQ
  reader would consume the owner's completions. The docs cover the
  `'static` issue with `std::thread::spawn` (use `std::thread::scope`
  or leak the stack); compile_fail doctests pin the borrow.
- **`CntrBind` + `Domain::endpoint_cntr_with`:** counter bind flags
  (`SEND`, `RECV`, `WRITE`, `READ`; `REMOTE_WRITE`/`REMOTE_READ` need
  `FI_RMA_EVENT`). `endpoint_cntr` is unchanged (`FI_SEND`/`FI_RECV`) and
  now documents that its TX counter never counts RMA/AMO completions.
- **Tests:** `tests/progress_handle.rs` (two processes, `tcp;ofi_rxm`,
  DC hint, MANUAL): a passive target whose progress thread calls
  `ProgressHandle::progress` every 100 µs gets a DC write landed and
  completed inside its 2 s no-libfabric-call window; without the thread
  the write does not land and its completion arrives only after the
  window (checked against a marker the target writes before its first
  call); a TX counter bound `WRITE|READ` reads exactly 2N after N
  writes + N reads. Unit tests: every hint knob round-tripped on rxm, the
  default MANUAL/SAFE grant, provider selection, `-FI_ENODATA` for
  impossible hints, the `progress_handle` decision on every threading
  value, the foreign-domain refusal.
- **`probes/progress_pp.c`, `probes/progress_info_probe.c`,
  `probes/progress_probes.md`:** the C probes and the findings the docs
  cite (Q1a … S7).

### Fixed (PR #12 gate review)

- **Cross-domain binds are refused.** Every bind in the crate checks the
  resource's domain before calling `fi_ep_bind` and returns `-FI_EINVAL`
  when it is not the endpoint's domain. That covers the `Domain::endpoint*`
  constructors (AV, both CQs, counters, srx) and the SEP binds (AV at
  `scalable_ep`, CQ at `tx_context`/`rx_context`). libfabric 1.22 accepts a
  counter of another domain on `tcp` and `shm`. A SAFE domain's
  `ProgressHandle` would then progress an endpoint of an FI_THREAD_DOMAIN
  domain, whose util locks are no-ops, so the `Send` justification needed
  this check. `Cq`, `Av` and `Srx` now record their domain like `Cntr`.
  The `ProgressHandle` SAFETY text carries the full argument. Tested on
  `tcp`, where a SAFE domain and a DOMAIN domain share one fabric and raw
  libfabric accepts every foreign counter/AV/CQ bind, and on `sockets`,
  which accepts a foreign srx and a foreign SEP-context CQ. The tests also
  cover the live `None` grant on a DOMAIN domain. The matrix is in
  `probes/progress_probes.md` S3. A refused bind makes no libfabric call:
  the check runs before `fi_endpoint`.
- Known, pre-existing and not fixed here: on 1.22.0 `sockets`, creating a
  SEP with contexts on a domain after an srx endpoint went up and down
  there (srx still open) segfaults in the provider's progress thread
  (reproduced on main a768035). It is recorded in
  `probes/progress_probes.md` as a follow-up.
- `Info::ep_type` reads `fi_ep_attr.type` as a raw `u32` and decodes it.
  It never reads the field as the bindgen enum, so an unknown value is no
  longer undefined behaviour. The signature is unchanged; an unknown value
  now panics with a message. The new `Info::ep_type_raw` is the total
  read.

### Changed

- `FabricInfo::get_with_caps` and `get_negotiated` are thin wrappers over
  `get_with_hints`. Their output is unchanged: a before/after dump of
  five queries (84/50/84/49/50 records) under no `FI_PROVIDER`,
  `tcp;ofi_rxm` and `sockets` is identical.
- `Info`'s private domain-attribute reads go through a raw pointer
  instead of a `&fi_domain_attr` (the struct holds bindgen enums).

### Not done

- The per-op `*msg` forms (`writemsg`/`readmsg`/`atomicmsg`) are not
  included: each needs a new `fi_shim_*` extern and a regeneration of the
  committed bindings. The delivery-complete hint already applies to
  plain `write`.

## v0.1.0-dev — LTO A/B runbook: CC-aware, isolated control arm, measured on Beast

- **`probes/lto_ab.sh` honors `CC`.** The first word of `CC` is used,
  else `clang` on PATH, and `--version` must say clang. Debian's
  versioned package installs only `clang-22`, which the old
  `command -v clang` check rejected. One difference from
  `fi-sys/build.rs`: build.rs falls back to PATH `clang` when `CC` isn't
  clang, but the script refuses, so an A/B never runs against a
  compiler you didn't name.
- **Isolated control arm.** A1 = gcc shims + B's exact link
  (linker-plugin LTO, lld, fat), so B vs A1 differs only in the shim
  compiler. The first version of A1 used the default linker; the gate
  review caught that it still mixed in the linker change. `CC` is
  stripped for the A0/A1 builds: it was being inherited and silently
  clang-compiling the "gcc" controls (caught in the first run by md5
  mismatch against hand builds). The A0/A1 shim `.comment` is checked
  for GCC, and with `|| true` that check aborts loudly instead of dying
  silently under pipefail. `REPS` must be a positive integer.
- **Inlining witness before timing:** B must have zero `fi_shim_*`
  symbols while A1 has them, else abort.
- **Full-precision comparator.** The bench's `aggregate` ops/us replaces
  the 3-decimal window median, which quantizes at ~0.5%, ten times the
  expected effect. The window median is kept as a secondary readout.
- **Paired sign test.** The script prints per-rep wins and an exact
  two-sided p. Ties count as not-faster with n unreduced, which is
  stricter than the classical test. A non-significant delta is reported as
  *no detectable effect*.
- **Measured (Beast, clang 22.1.8 / LLVM 22.1.2, `tcp;ofi_rxm`,
  `osu_atomic`, 41 reps per execution):** inlining witnessed (17 → 0
  shim symbols; the provider op is called from the ops table in the
  Rust caller). Current control, one execution under load: B vs A1
  +0.17% (24/41, p = 0.35). Earlier control (default linker), three
  quiet executions: +0.69% (p = 0.21), −0.17%, +0.43% (p = 1.00).
  **No detectable effect.** The CXI measurement remains target-verified.

## v0.1.0-dev — LTO-ready shims PR: FI_SHIM_LTO opt-in cross-language LTO

**LTO-ready, opt-in, target-verified — the Beast A/B is pending the
clang install.** Beast has gcc only; until clang arrives, the
`FI_SHIM_LTO=1` build fails loudly at the clang probe (that failure is
the Beast-side test of the opt-in path, captured verbatim in the PR
body). Everything the crate can measure on Beast is measured; the
performance verdict belongs to the post-clang A/B runbook and,
ultimately, to CXI hardware.

### Added

- **`fi-sys/build.rs`: the `FI_SHIM_LTO=1` opt-in.** When set, the shim
  is compiled for cross-language LTO: a clang (probed explicitly — `CC`
  first, then `clang` on PATH) compiles `shim.c` with `-flto=full -O3`, so
  the artifact is LLVM bitcode and a consumer linking with
  linker-plugin LTO can inline the shim body into the Rust caller —
  restoring the wrapper-boundary half of libfabric's `static inline`
  intent. The ops-table indirect dispatch remains (libfabric design:
  provider selected at runtime). Cargo's `OPT_LEVEL` is honored through
  `cc` exactly as on the default path (cc scrapes it from the env; the
  explicit `-O3` follows it — the LTO path is always optimized).
- **The loud clang requirement.** If only gcc is found, the build panics
  with `cross-language LTO needs clang (LLVM bitcode); gcc cannot merge
  with rustc` and names what was probed — no silent gcc fallback (a
  gcc-built shim is ELF machine code; the consumer's final link could
  not inline it, and the "LTO build" would be a lie).
- **The consumer build-note.** The LTO path prints a `cargo:warning`
  stating the consumer still needs
  `RUSTFLAGS='-Clinker-plugin-lto=yes -Clink-arg=-fuse-ld=lld'` plus
  `CARGO_PROFILE_RELEASE_LTO=fat` (no Cargo.toml in this repo sets
  `lto`; the plugin default is thin) for the final link to actually
  inline the shims: the linker must be lld — the LLVM linker that
  reads bitcode; passing `-flto` to the linker driver is NOT a
  substitute — and fat LTO must really be on.
- **The version-match disclosure.** Everywhere the recipe appears
  (README, the `cargo:warning`, this file, `probes/lto_ab.sh`) and in
  the build.rs panic it says WHICH clang: the clang AND its lld must
  match `rustc -vV`'s LLVM version (Beast today: rustc 1.96.0 /
  LLVM 22.1.2; Debian's apt clang is 19 — the rustc book's own table
  pairs clang 19 with Rust 1.82-1.86 — and will NOT link this rustc's
  bitcode).
- **README "LTO-ready shims" section**: the what (bindgen cannot
  translate static-inline; LTO restores the wrapper-boundary half; the
  ops-table indirect dispatch stays), the verbatim consumer recipe,
  and the honest magnitude: ~1-3 ns per op boundary — unmeasurable
  noise on `tcp;ofi_rxm` at ~4.3 µs/op (`osu_latency` 8 B median
  half-RTT, `BENCHES.md`; `osu_atomic` ~5 µs/op at 0.209 ops/µs — the
  gap is provider emulation),
  a few tenths of a percent on hardware providers (CXI) with ~1 µs
  ops. Notes that the fat-LTO-across-Rust-crates win (+19% measured at
  `gups` in the earlier campaign) is already available to any consumer
  via `lto = "fat"` regardless of this PR.
- **A/B runbook (`probes/lto_ab.sh`, committed + referenced from the
  README)**: two `--target-dir`s (A = default gcc shims, B =
  `FI_SHIM_LTO=1` + the consumer LTO link), md5 of both binaries
  BEFORE timing (numbers only count when the md5s differ — identical
  md5 means the same binary, not an A/B), interleaved reps, medians.
  Expected honest result on `tcp;ofi_rxm`: ~no delta, DISCLOSED as such
  in the script and the README — the verdict measurement belongs on
  CXI hardware.

### Unchanged (by construction)

- **Default path: byte-identical compiler flags.** No env, same
  `cc::Build` flags as before; CI never sets `FI_SHIM_LTO` (Tier 0 /
  MSRV / Tier 1 images have no clang) — the LTO path is opt-in and not
  exercised by CI, so the default-path CI jobs are unaffected.

### Gates

- Beast (default env): `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`,
  `cargo test -- --test-threads=1` — all green (counts unchanged from
  main); `bash -n probes/lto_ab.sh` clean; `cargo build --offline`
  green.
- Beast (`FI_SHIM_LTO=1`): the build fails LOUDLY at the clang probe
  with the required message — expected and captured as evidence in the
  PR body.

## v0.1.0-dev — CXI portability PR: FI_MR_ENDPOINT negotiation + endpoint-bound MRs

The Slingshot portability PR: everything a `cxi`-provider domain
demands of the MR surface, negotiated per the man pages, with the
hardware-behavior claims explicitly split into probed-on-Beast and
target-verified (Beast has no Cassini NIC — `fi_cxi(7)` facts are
cited, never claimed as measured).

### What fi_mr(3) actually says (the semantics this implements)

FI_MR_ENDPOINT, quoted verbatim from the 1.22.0 man page: "This mode
bit indicates that the provider associates memory regions with
endpoints rather than domains. Memory regions that are registered
with the provider are created in a disabled state and must be bound
to an endpoint prior to being enabled. To bind the MR with an
endpoint, the application must use fi_mr_bind(). To enable the
memory region, the application must call fi_mr_enable()." Plus the
negotiation protocol the same page defines: "By setting an mr_mode
bit, the application has agreed to adjust its behavior as indicated.
Importantly, applications that choose to support an mr_mode must be
prepared to handle the case where the mr_mode is not required. A
provider will clear an mr_mode bit if it is not needed." — and
fi_cxi(7) v1.22.0: "The provider implements scalable memory
registration. The provider requires FI_MR_ENDPOINT. FI_MR_ALLOCATED
is required if ODP in not enabled or not desired. Client specified
32-bit MR keys are the default unless FI_MR_PROV_KEY is specified."

### Surface (greenfield additions; no breaking change was needed)

- `info::MrMode`: typed `fi_domain_attr.mr_mode` bit set — all ten
  1.22 bits (`LOCAL/RAW/VIRT_ADDR/ALLOCATED/PROV_KEY/MMU_NOTIFY/
  RMA_EVENT/ENDPOINT/HMEM/COLLECTIVE`) plus the `BASIC`/`SCALABLE`
  compat values (must-not-combine documented), `contains`/`intersects`/
  `is_basic`/`is_scalable`, and a `Display` that decodes in the same
  canonical ascending-bit order the probe prints.
- `FabricInfo::get_negotiated(caps, supported_mr_modes)`: the fi_mr(3)
  ACK path — hints whose `domain_attr.mr_mode` are exactly the bits
  the app supports; providers clear what they don't need, and only
  records whose requirements fit the ACK set come back.
- `Info::mr_mode()` / `Info::mr_key_size()` (fi_domain(3): requested
  keys must fit the reported size — CXI's are 32-bit).
- `Domain::mr_mode()`: the domain remembers the requirement set of
  the info it was opened from, so post-negotiation code can branch.
- `Mr::bind_ep(&Ep) -> MrEp`: `fi_mr_bind(mr, ep, 0)` (flags 0 per
  fi_mr(3) "When binding the memory region to an endpoint, flags
  should be 0") + `fi_mr_enable` — consumes the `Mr`, returns an
  `MrEp` borrowing the endpoint, so the MR-before-EP close order is
  borrow-checked. New `fi_shim_mr_bind`/`fi_shim_mr_enable` shims
  (the 1.22 inlines dispatch through `mr->fid.ops`).
- `MrEp`: endpoint-scoped key/desc/len accessors; key documented as
  valid only through the bound endpoint on FI_MR_ENDPOINT providers.
  Pinned `!Send + !Sync` (compile_fail doctest + assert matrix).

### Probed on Beast (1.22.0), committed probes

- `probes/cxi_mode_probe.c` (new, the deliverable for CXI hosts —
  header documents that Beast cannot run the CXI path): prints
  fi_version, provider/domain/ep-type/caps/threading/progress, the
  decoded mr_mode bits, mr_key_size/mr_cnt, the full
  atomic/fetch/compare validity matrix on i64/u64/i32/u32, and
  executes the live register→bind→enable→key-readback→close
  sequence with openshmem-rs's `0x5EED0001` client key. Verified
  runnable here against `tcp;ofi_rxm` (115 lines of reference
  output; `mr_mode 0x0 [FI_MR_UNSPEC]`, `fi_mr_bind(ep) -38`,
  key readback `0x5eed0001`, clean close).
- Scratch-probe facts folded into the docs and tests: every installed
  provider reports mr_mode 0 (shm and sm2 included — every enumerated
  provider on this install) under NULL and caps-hinted queries; rxm clears every
  acked bit it doesn't need (full-ACK and `ENDPOINT|ALLOCATED`-only
  hints both return mr_mode 0 records); a `FI_MR_BASIC` hint
  round-trips uncleaned (fi_mr(3): not cleared by the provider);
  plain `tcp` and `tcp;ofi_rxm` both answer `-FI_ENOSYS` for
  `fi_mr_bind`/`fi_mr_enable` and close the MR cleanly afterwards —
  which pinned the loud-failure test. The stale doc claim that
  plain tcp runs `FI_MR_BASIC`/`FI_MR_PROV_KEY` (contradicted: tcp
  honors `requested_key`, measured) was corrected.

### Target-verified (explicitly NOT claimed as measured)

CXI's actual returned mr_mode bits, the on-hardware bind→enable→
requested-key-equality, the Cassini AMO validity matrix, and the
close of a bound MR on any FI_MR_ENDPOINT provider other than CXI
(source-verified instead: 1.22.0 `cxip_mr_close` disables the MR and
releases the endpoint reference; `cxip_mr_bind` requires an already-
enabled endpoint and a not-yet-enabled, single-bound MR; fi_mr(3)
permits `-FI_EBUSY` for associated MRs on other providers).

### Gates

fmt, clippy `-D warnings`, `RUSTDOCFLAGS=-D warnings cargo doc`,
tests `--test-threads=1` — all green on Beast; CI on head.

## v0.1.0-dev — Atomic ops surface PR: bitwise + Min/Max AMOs, fetch swap, 32-bit datatypes

A surface-extension PR, not a redesign: **no new shims** —
`fi_atomic`/`fi_fetch_atomic` and the three `fi_*_atomicvalid`
inlines were already wrapped in Epic 3; only the typed enum
members and the `AtomicElem` datatype surface grow, to the exact
shape the committed probe validates. **The consumer is the
openshmem-rs transport backend**: it needs the bitwise AMOs
(BOR/BAND/BXOR), Min/Max and the fetch-family swap (WRITE), and
needs them on **32-bit** cells for 32-bit AMOs. This is why the
Epic 3 "not surfaced, future work" entries flip: a consumer exists
now.

### The probe first (`probes/atomic_ops_probe.c`, committed)

Standalone gcc probe (build/run line in its header), bootstrapping
through the same caps-hinted `FI_RMA|FI_ATOMICS` getinfo route the
tests use, endpoint built from the caps-advertised record, printing
every (datatype, op) cell of all THREE validity families on FOUR
datatypes. Every cell below is that probe's output on Beast,
libfabric 1.22.0, `tcp;ofi_rxm`:

- **The 32-bit answer (decision-critical): VALID.** `FI_INT32` and
  `FI_UINT32` answer exactly like the 8-byte types — atomic family
  Write/Add/Min/Max/Bor/Band/Bxor all `rc = 0`, max_count **4072**
  (vs 2036 on the 8-byte types); fetch family those PLUS
  `FI_ATOMIC_READ` (4072); compare family CSWAP/CSWAP_NE/MSWAP
  **2036** (vs 1018 on the 8-byte types). openshmem-rs 32-bit AMOs
  are therefore **wrapped, not skipped**.
- **Cross-family rejections, identical on all four datatypes:**
  `FI_ATOMIC_READ` rejected in the plain atomic family, `FI_CSWAP`
  rejected in BOTH data families (`-FI_EOPNOTSUPP`, −95), and the
  data ops rejected in the compare family (MIN/BOR probed as the
  representatives). Cross-family pairs stay unrepresentable in the
  per-family enums — that is the type-checking working.
- **The logical ops** LOR/LAND/LXOR and the product op PROD probed
  VALID on both data families (trivially — same tables) and **not
  surfaced**: no consumer. Same honest position as Epic 3's
  CSWAP_NE/MSWAP remainder.

### Added

- **`AtomicElem` grows: `i32` (`FI_INT32`), `u32` (`FI_UINT32`)** —
  sealed like the 8-byte pair, so no third-party type can fabricate
  a datatype. All three family wrappers and probes take them;
  the 32-bit validity cells above are the evidence.
- **`AtomicOp` grows: `Min`, `Max`, `Bor`, `Band`, `Bxor`** (raw
  ops FI_MIN/FI_MAX/FI_BOR/FI_BAND/FI_BXOR). Operand semantics per
  fi_atomic.3 stated on the enum: the remote cell becomes
  `cell OP operand`; the bitwise forms are commutative, so no
  operand order is observable — the tests assert VALUES, never
  order.
- **`FetchAtomicOp` grows: `Write`** (FI_ATOMIC_WRITE in the FETCH
  family — the plain swap: cell ← operand, old value returned; the
  openshmem-rs fetch-swap), **plus `Min`/`Max`/`Bor`/`Band`/`Bxor`**
  (fetching forms of the same raw ops).
- **Unit test growth**: `atomic_validity_matrix_positive` now walks
  every wrapped (datatype, op) pair — 7 atomic + 8 fetch ops on all
  four datatypes plus the 4 compare Cswap cells — positive checks
  only (rejections are the forced-provider test's and the probe's
  territory).
- **`tests/rma_amo_ping.rs` legs 9–21**: 13 new strict-ping-pong
  legs driving the growth on both sides of the wire — MIN/MAX on
  atomic and fetch i64 (legs 9–12), fetch WRITE i64 (leg 13),
  BOR/BAND/BXOR u64 (legs 14–16), MIN/MAX i32 (legs 17–18) and
  BOR/BAND/BXOR u32 (legs 19–21) at 4-aligned offsets of the
  registered 64-byte target. PE1 asserts every fetched pre-op
  value; PE0's `check_leg` asserts every new cell value; a
  count=1 Min/Max/Write result is always the cell (a no-op's
  result) or the operand (Write's result), so those legs post
  2-element vectors with one element on each side of the cell,
  and the bitwise legs run on non-zero cells seeded by earlier
  legs — every leg's expected values are then shared by no other
  wrapped op in its family, and each leg's comment names the
  wrong ops it rejects (bitwise ops are commutative — the VALUE is
  pinned, not an order).

### Changed

- `README.md` surface table: the atomics row names the
  i32/i64/u32/u64 surface and the wrapped op set.
- The Epic 3 matrix's "not surfaced, future work" sentence is now
  history: Min/Max, the bitwise ops and fetch Write ARE surfaced
  (this PR). The probed-valid-but-unwrapped remainder is named,
  not waved at: PROD and LOR/LAND/LXOR on the data families,
  compare's CSWAP_NE/MSWAP, and the ordered compare swaps
  CSWAP_LE/CSWAP_LT/CSWAP_GE/CSWAP_GT (recorded probed-valid in
  Epic 3) — all no consumer. The rejected remainder (swaps on
  the data families, ATOMIC_READ on the plain atomic family) is
  unchanged and accurate.

### Gates

- Beast (libfabric 1.22.0, default env): `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`,
  `cargo test -- --test-threads=1` — 21 tests + 14 doctests green
  (doctest count unchanged: the compile_fail pins are threading
  pins on handles; no doctest enumerates the atomic enums).
- CI green on the PR head (see the PR checks).

## v0.1.0-dev — Epic 6 PR: OSU-style microbenchmarks (both arches, numbers in-tree)

### Added

- **`bench` workspace member (`bench/`)** — the v1 done-line
  deliverable: OSU-style multi-process microbenchmarks running on this
  crate, measuring **wrapper + provider** (what a `libfabric-rs` user
  gets), not libfabric internals. Four bins (`bench/src/bin/`), a
  shared harness lib (`bench/src/lib.rs`):

  - `osu_latency` — tagged ping-pong (`fi_tsend`/`fi_trecv`),
    per-rep RTT/2 over 10 000 reps/size (sizes 0/8/64/512/4096/65536)
    after 1 000×8B global + 200/size warmup. PE1 asserts every
    payload's length + lead byte every rep.
  - `osu_bw` — unidirectional `fi_write` stream into the peer's MR
    (key exchange via the `rma_amo_ping` `MrWire` pattern), windows of
    posts + completion reads (`512 KiB/size` clamped [1,64]), one
    flush/ack per size, sizes 4 KiB…1 MiB. Target PE `read_volatile`
    verifies **every covered byte** each size before acking.
  - `osu_bibw` — both PEs `fi_write`-streaming into each other
    simultaneously (symmetric, wait-free flush/ack exchange; the ack
    carries the peer's elapsed ns for the symmetry check). Combined
    2× rate, sizes 64 KiB…1 MiB, both sides verify.
  - `osu_atomic` — `fi_atomic` FI_SUM i64 (+1) add rate on a remote
    cell, 10 240 adds in 64-post windows; warmup adds land in a
    scratch cell; PE0 verifies the cell equals exactly 10 240 and
    prints the whole record (PE1 ships its measurements in the done
    message — one process owns the `.txt`).

- **Honest harness discipline (`bench/src/lib.rs`)** — the
  `tagged_ping` self-spawning pattern (both PEs of the run spawned by
  the parent, roles via env, temp-file address handshake, forced
  `FI_PROVIDER`, default `tcp;ofi_rxm`), inherited stdio so the
  measuring PE's tables go straight to the terminal, `-FI_EAGAIN`
  retry with progress-polling (stream variant drains expected
  completions mid-window instead of failing), `FI_PROGRESS_MANUAL`
  priced into every timed phase, warmup outside every timed phase,
  percentile summaries by rank `round((n−1)·p/100)` over the FULL
  sample sets — no trimming, no cherry-picking.

- **Numbers on BOTH charter arches, committed in-tree** —
  `bench/results/beast-*` (x86_64, libfabric 1.22.0) and
  `bench/results/spark-*` (aarch64 GB10, libfabric 1.22.0), same-node
  loopback runs of the identical release binaries. Headlines:
  latency 4.3/24.7 µs (8 B/64 KiB, Beast) vs 7.3/26.1 µs (Spark);
  RMA write 8.3 GB/s (Beast) vs 10.0 GB/s (Spark) at 512 KiB;
  bidirectional 4.5 GB/s (Beast, noisy host) vs 11.4 GB/s (Spark);
  atomic add ~0.2 ops/µs on both (the fully-synchronous per-op cost
  of the crate's completion model — stated honestly, not as a
  provider saturation rate).

- **`BENCHES.md`** — methodology (reps, warmup, medians, window
  model, progress-driving cost), environment table for both arches,
  the full side-by-side number tables with distributions, the
  verification story per bench, and the one caveat set (no CPU
  pinning, no turbo control, window=1 tail variance, recorded
  anomalies reported as measured). `README.md` gains a benchmark
  summary table pointing at it.

### Changed

- Root `Cargo.toml`: workspace members += `bench` (publish = false;
  path-deps on `libfabric-rs` + `fi-sys` only). `Cargo.lock` updated.
- `README.md`: Benchmarks (Epic 6) section.

### Gates

- Beast: `cargo fmt --check`, `cargo clippy --all-targets -D warnings`,
  `RUSTDOCFLAGS=-D warnings cargo doc --no-deps`, `cargo test
  --test-threads=1` (21 tests + 14 doctests) — all green (default
  environment; Beast's enumeration has no ucx provider).
- Spark (aarch64, rustc 1.100.1): `RUSTDOCFLAGS=-D warnings cargo doc
  --no-deps --locked` green; the four bench binaries all exit 0 (the
  harness pins `FI_PROVIDER` on both PEs by construction). The
  earlier claim that the whole suite runs green on Spark is
  RETRACTED (see the fix-round section: a default-env run SIGSEGVs in
  Spark's ucx provider — a defect outside this diff — and a
  provider-pinned run is not an
  equivalent gate: five enumeration/matrix tests fail under
  `FI_PROVIDER=tcp;ofi_rxm` on BOTH arches). The suite's aarch64
  coverage is the doc gate, the pinned bench runs, and CI's hosted
  x86_64 test jobs; fmt/clippy components are not installed on Spark
  (CI runs them on hosted x86_64 runners).

### Gate-review fix round (head after b68a6216)

The gate review of PR #6 (`REQUEST_CHANGES` on b68a6216) found four
blockers plus a not-blocker set; this round fixes all of them on the
same branch, and every cited number below is verbatim from an
existing raw column under `bench/results/`.

**Citations the raw files do not contain (blocker).** BENCHES.md's
bibw note claimed a Beast 512 KiB p10–p90 whose upper end matched no
raw cell of that file; the row reads p10 1735.66 / p90 4659.70 MB/s
(1.7–4.7 GB/s). The bw note claimed a "slow first window" with
"its own p90 8549 MB/s"; the raw file has no per-window order, so
"first" was not a measurement — the note now cites the columns that
exist (agg 6494.06, median 8260.43, p10 2689.74, p90 8549.05 at the
Beast 1 MiB row).

**The set-wide medians claim was an `osu_latency`-only fact
(blocker).** README and the PR body described the whole recorded set
as medians over every rep; `osu_bw`/`osu_bibw` are windowed
aggregates and `osu_atomic` is 160 windows × 64 adds. The sentences
now say that; the table digits were never wrong (the raw files were
always windowed aggregates).

**The gates paragraph did not survive contact with the machine
(blocker).** Beast's suite is 21 tests + 14 doctests (the original
35+14 form had already summed the doctests in and then counted them
again). Spark's suite-green claim was not reproducible, and the honest
resolution is retraction, not pinning: measured on the fix-round
head, a default-env `cargo test` on Spark dies with signal 11 in the
ucx provider its `fi_info` enumeration lists first (`Av::lookup` →
`ucx_av_lookup` → memcpy from NULL, len 1024 — a provider defect
outside this diff), and a `FI_PROVIDER=tcp;ofi_rxm` pinned run is not
an equivalent gate either: the provider-matrix tests assert over the
full default enumeration, and the same five tests
(`getinfo_enumerates_providers`, `srx_…`, `sep_…`, both
`collective_…`) fail under the pin on BOTH arches (12/17 lib tests
pass pinned on Spark). The corrected Gates above state exactly what
runs where.

**The `osu_atomic` record was racy (blocker).** Both PEs wrote the
result to unsynced inherited stdout, and the committed records prove
the race (the verification line landed first in one run, between
banner and aggregate in another). Fixed by construction: PE1 ships
its measured record (aggregate, elapsed, full distribution) inside
the 80-byte done message (`RecordWire`, size-asserted), and PE0 — the
verifying PE — prints the whole `.txt` after the exact-sum assert;
PE1 never writes the record. Re-run twice on BOTH arches: the record
is now one process's four lines in a fixed order (numbers move with
the host; the shape does not). The committed
`{beast,spark}-osu_atomic.txt` are the new clean records.

**Same-pass fixes (the review's not-blockers).** `osu_bw` now writes
with the EXCHANGED peer key (both sides request 0x1234 and assert
it, so the recorded runs moved data — but the wire, not the local
registration, names the peer's MR). The bw/bibw warmups paint the
bit-flipped pattern, so the post-stream byte checks prove the timed
writes rather than warmup leftovers (the `osu_atomic` scratch-cell
lesson, applied to the streams). The flush/done "ordered after the
writes" comments now say provider observation — rxm runs both
through one ordered tcp msg_ep, and the hinted record's
`max_order_waw_size` is 0 — like `rma_amo_ping`. The percentile text
names the formula `summarize()` actually runs
(`sorted[round((n−1)·p/100)]`, not NIST's ceil-based nearest rank)
in the harness docs, BENCHES.md and the latency banner; the latency
records were re-run on both arches to carry the corrected banner,
and every latency-derived table (BENCHES.md, README, PR body) was
regenerated from the new raw files. `raw_stdout`'s doc now matches
its body (the std handle with line-buffered flush, not a raw fd),
the unused `f3()` helper is gone, and `BENCHES.md` ends with a
newline.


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
  (mr_mode FI_MR_BASIC) assigns its own. **[Correction, cxi-mode PR:
  the `tcp` half of that sentence was a false measurement — plain
  `tcp` on this install is mr_mode 0 and honors `requested_key`;
  see the CXI portability section's re-probe.]**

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

## v0.1.0-dev — Epic 4 PR: completion counters, shared Rx contexts, scalable endpoints

### Added

- **`fi-sys` shim growth (Epic 4 set, nothing speculative).** New
  extern wrappers for the static-inline dispatchers this PR wraps:
  `fi_shim_cntr_open` (domain->ops->cntr_open), the five counter
  value ops `fi_shim_cntr_read`/`readerr`/`add`/`set`/`wait` (all
  inline `cntr->ops` dispatches in 1.22), `fi_shim_srx_context`
  (domain->ops->srx_ctx), `fi_shim_scalable_ep`
  (domain->ops->scalable_ep), `fi_shim_tx_context`/`rx_context`
  (ep->ops->tx_ctx/rx_ctx), and `fi_shim_rx_addr` (the inline
  receive-context address arithmetic; 1.22 headers have NO
  `fi_tx_addr` — transmit contexts share the SEP's base address).
  The committed bindings were regenerated via
  `FI_GENERATE_BINDINGS=1` and copied back: the diff is exactly the
  11 new extern declarations, zero churn elsewhere.

- **`cntr`: completion counters.** `Cntr<'d>`
  (`Domain::cntr_open` via `fi_cntr_open` — 1.22 has NO
  endpoint-scoped counter open; ep association happens by BINDING, a
  `domain->ops` entry point only), `CntrEvents`/`CntrWait`
  (FI_CNTR_EVENTS_COMP/BYTES; FI_WAIT_UNSPEC/NONE/YIELD only —
  FD/MUTEX_COND/SET need the un-wrapped `fi_control` `FI_GETWAIT`
  surface), and the ops with the semantics the probe verified on
  1.22.0 sockets/tcp/tcp;ofi_rxm/shm: `add` accumulates, `set` moves
  the value (the fi_cntr(3) NOTES lost-update caveat documented),
  `read`/`readerr` poll the two counts (success + errors — a counter
  is really two values), `wait(threshold, timeout_ms)` returns 0 only
  at `read() >= threshold` and `-FI_ETIMEDOUT` (-110, probed)
  otherwise, negative timeout = forever. Counters are the
  light-weight completion mechanism next to the CQ: they carry no
  payload/tag/context — the multi-process test uses them as the
  *progress* signal and the CQ only for payload verification. One
  counter binds to MANY endpoints (the credit pattern; probed).

- **`Ep` bind lifecycle extended: counters and shared Rx.** `Ep`
  gained two lifetime parameters (`'c` for the bound counter pair,
  `'sr` for the bound srx), with the bind-before-`fi_enable`
  lifecycle the CQ path uses: `Domain::endpoint_cntr` (TX counter
  `FI_SEND`, RX counter `FI_RECV`), `Domain::endpoint_srx` (srx,
  flags 0), `Domain::endpoint_cntr_srx` (both — 8 args, allowed:
  each is one bound resource, the `fi_ep_bind` list stated
  explicitly). No handle leaks on partial bring-up (the shared
  bind/enable tail closes the half-built ep on any failure).

- **`srx`: shared receive contexts.** `Srx<'d>`
  (`Domain::srx_context`, configured by the info record's rx_attr —
  the fabtests pattern; probed: a NULL attr SEGFAULTS inside
  `xnet_srx_context`, it is not optional) with `Srx::trecv` posting
  to the shared queue. The multi-endpoint RX dispatch contract is
  documented honestly from fi_endpoint(3) + probe: buffers posted to
  the srx may be consumed by a message arriving on ANY bound
  endpoint (first match wins), completions land in the receiving
  ENDPOINT's RX CQ (an srx has no CQ), srx-sharing endpoints must
  share their AV. **Provider matrix (all probed on 1.22.0/Beast,
  re-runnable via `probes/epic4_probe.c`, committed with this PR):** `sockets` — opens,
  binds to RDM eps, real data path; `tcp;ofi_rxm` —
  `-FI_ENOSYS` at open (rxm installs `fi_no_srx_context`; its own
  srx is internal to the core provider); `tcp` — opens, but the
  RDM-ep bind is refused `-FI_EINVAL` (xnet RDM eps are internally
  srx-backed; the app srx is for FI_EP_MSG eps, which need the
  EQ/CM surface this crate has not wrapped); `shm` — returns
  `-FI_EINVAL` at open on the `rx_attr` path (FI_PEER-only
  implementation; an error the caller handles, and the test asserts
  it by name). NULL `attr` is the segfault (probed: tcp and shm,
  exit 139) — which is why `Domain::srx_context` forwards the
  info's non-NULL `rx_attr`.

- **`sep`: scalable endpoints.** `ScalableEp<'d,'av>`
  (`Domain::scalable_ep` — the context counts are written into a
  private `fi_dupinfo` copy, the caller's Info node is never
  mutated; AV bound with `fi_scalable_ep_bind` flags 0),
  `ScalableEp::tx_context`/`rx_context` (retrieve, CQ-bind
  FI_TRANSMIT/FI_RECV, enable — the full per-context lifecycle in
  one call, so no half-built context escapes), `ScalableEp::enable`
  (after all contexts, the fabtests order), `ScalableEp::getname`
  (the single transport address, valid after enable),
  `SepTx::tsend`/`SepRx::trecv` (the SEP itself carries no data
  ops, fi_endpoint(3)), and `sep::rx_addr` (fi_rx_addr: rx index in
  the AV's `rx_ctx_bits` HIGH bits; assert-checked to fit).
  **Provider matrix (probed):** `sockets` — works end to end
  (contexts, addressing, tagged exchange through the addressed
  receive context; unit-tested); `tcp`, `tcp;ofi_rxm`, `shm` —
  `-FI_ENOSYS` (`fi_no_scalable_ep` in all three 1.22.0 sources).
  The SEP threading doc states the honest position: a SEP is the
  multi-thread surface, but which thread touches which context is
  the application's FI_THREAD_* contract, so the handles stay
  pinned `!Send + !Sync` (an `MtWorker`-style per-model wrapper is
  future work with its own audited promise).

- **`Info::ep_type`** (the record's `fi_info.ep_attr.type`) — the
  srx/sep matrix tests select RDM records with it (MSG records need
  the EQ/CM surface; skipping them is printed, not silent).

- **Tests.** Unit: `cntr_add_set_read_wait_roundtrip` (add/set/read/
  readerr/wait-threshold/`-FI_ETIMEDOUT` semantics on the first
  provider that opens a counter),
  `srx_provider_matrix_matches_probe` (asserts the probed matrix
  per provider NAME — sockets opens+binds, tcp opens+refuses-EINVAL,
  rxm ENOSYS, shm returns `-FI_EINVAL` at open — every leg asserted
  by name, no skips; at least one leg must run),
  `sep_provider_matrix_and_lifecycle` (ENOSYS asserted per name;
  on sockets: two SEPs, tx ctx 0 → rx ctx 1 via
  `rx_addr(base, 1, 1)`, tagged exchange with the completion read
  from the ADDRESSED context's CQ — the steering a SEP exists
  for). Multi-process (`tests/cntr_srx_ping.rs`, forced
  `FI_PROVIDER=sockets`, the only probed working srx; loud skip if
  absent): 2 PEs, N=8 messages. PE1: one endpoint via
  `endpoint_cntr`, sends to PE0's TWO endpoints (alternating),
  TX counter reaching N is the only send-completion signal, RX
  counter reaching N the only receive signal. PE0: TWO endpoints
  sharing ONE srx (`endpoint_cntr_srx`) but with PER-ENDPOINT
  TX/RX CQ pairs and TX/RX counter pairs — fi_cq_tagged_entry has
  no endpoint id, so a shared CQ or counter would prove only "N
  completions somewhere"; the per-endpoint counters reaching N/2
  each, and the per-endpoint CQ drains observing even-index pings
  in rx_a and odd-index in rx_b, PROVE the multi-ep RX dispatch
  (the first draft shared one CQ/counter pair and over-claimed;
  the gate review corrected the test to observe per endpoint).
  Replies alternate endpoints and each per-endpoint TX counter
  reaches N/2. Progress is counter-driven ONLY (poll_cntr =
  `fi_cntr_read` + 1ms `fi_cntr_wait`); CQs are drained after the
  counters fired, purely to verify payloads (the tag SET, not the
  order — in-flight messages complete in any order). readerr==0
  asserted on every counter before success is declared.

### Honest provider limitations found by probing

(`probes/epic4_probe.c` is committed with this PR — standalone gcc,
header comment has the build/run line; the reviewer is expected to
re-probe every cell)

- `fi_srx_context` on `tcp;ofi_rxm` is `-FI_ENOSYS`: rxm has no
  application-facing shared Rx context (the internal one rxm uses
  lives in the core provider). The initial epic assumption "shared
  Rx contexts ARE supported by rxm" was WRONG for the 1.22.0
  application surface and is corrected here.
- `shm`'s `smr_srx_context` serves only `FI_PEER` srx: with the
  info's `rx_attr` (no `FI_PEER` in op_flags) it returns `-FI_EINVAL`
  — an error, not a fault, and the tests ASSERT it (the first draft
  of this entry claimed the rx_attr path segfaults and skipped shm;
  the gate reviewer's re-probe of the same committed probe corrected
  it). NULL `attr` DOES segfault on shm and tcp (`attr->op_flags`
  dereference, probed: exit 139), which is why `Domain::srx_context`
  forwards the info's non-NULL `rx_attr` and never NULL.
- `tcp`'s RDM endpoints are always internally srx-backed; binding an
  app srx to one is `-FI_EINVAL` (probed). The tcp app srx is for
  MSG endpoints, which need EQ/CM — out of scope until that epic.
- `fi_scalable_ep` is `-FI_ENOSYS` on tcp/tcp;ofi_rxm/shm 1.22.0
  (all three install `fi_no_scalable_ep`); SEP is live only on
  `sockets` among the installed providers.
- The counters ARE universal on the installed providers (open on
  sockets/tcp/tcp;ofi_rxm/shm, identical add/set/read/wait
  semantics, one counter binds cleanly to two endpoints) — the
  multi-PE test's progress model rests on that probe.

## v0.1.0-dev — Epic 5 PR: fabric collectives (join lifecycle, AV sets, barrier/broadcast/allreduce/..., event queues)

### The probe first (`probes/epic5_probe.c`, committed)

Four passes, every matrix cell below is this probe's output on
Beast (libfabric 1.22.0; installed providers: `tcp`, `tcp;ofi_rxm`,
`udp;ofi_rxd`, `shm`, `sockets`, `sm2`):

- **Pass A** — default-view getinfo (`FI_MSG|FI_TAGGED`, RDM): no
  record of ANY provider carries `FI_COLLECTIVE` in its caps.
- **Pass B** — getinfo with `FI_COLLECTIVE` added to the caps hint
  (unhinted provider name): **only `tcp;ofi_rxm` answers**, with
  records whose caps carry `FI_COLLECTIVE`. Which NAMED hints answer
  was measured by the fix-round probe (`probes/epic5_fix_probe.c`,
  cell H): a `prov_name=tcp` hint returns rc `0` with
  `tcp;ofi_rxm` records carrying the cap (tcp resolves to the
  rxm-over-tcp stack); named `udp;ofi_rxd`, `shm`, `sockets`, `sm2`
  answer `-FI_ENODATA` (`61`).
- **Pass C** — per default-view provider stack: `fi_query_collective`
  is `-FI_ENOSYS` for all nine `fi_collective_op` values on every
  provider (the zeroed-attr form; the fix-probe Q tail shows the
  typed-input form answers the same); `fi_av_set` is `-FI_ENOSYS`;
  `fi_join_collective` is `-FI_ENOSYS` on tcp, rxd, shm, sockets,
  sm2 — the probe SKIPPED the join on the rxm stacks (its
  `rxm_no_coll` check — name plus cap; not an av_set fact): on the
  cap-less stack the join call does not exist (`fi_av_set` there is
  `-FI_ENOSYS`), and on the caps domain fix-probe N2 (a cap-less EP
  on that domain, the other shape) shows any join is a segfault,
  not an ENOSYS; the ep
  collective ops table is NULL (tcp, rxd, shm, sockets, sm2) or the
  `fi_coll_no_*` stub table (rxm's default-view eps: `fi_barrier`
  returns `-FI_ENOSYS`, safely).
- **Pass D** — the `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack (the
  application route pass B advertises): `fi_query_collective`
  returns `0` for FI_BARRIER/FI_BROADCAST/FI_ALLREDUCE/
  FI_ALLGATHER/FI_SCATTER (max_members = INT32_MAX) and
  `-FI_ENOSYS` for FI_ALLTOALL/FI_REDUCE_SCATTER/FI_REDUCE/
  FI_GATHER (the fix round re-measured this split with the typed
  inputs of fi_collective(3) — see the fix-round section: the
  zeroed attr the original pass used is secretly "MIN on INT8",
  both enum 0); `fi_av_set` + insert/remove/union/intersect/diff/addr
  all return `0`; `fi_join_collective` returns `0` and completes
  with `FI_JOIN_COMPLETE` on the bound EQ (after progress pumping —
  the tcp core is manual-progress, `fi_cq_read` drives the util
  engine); live group ops verified with data: `fi_barrier`,
  `fi_barrier2`, `fi_allreduce` (sum/min/max on u64, sum on i64,
  result `7`/`9`), `fi_broadcast` (root=self, buf kept),
  `fi_allgather` (slot 0 filled); **every collective completion
  surfaced in the bound TX CQ** with the posted context — none in
  the RX CQ; `fi_alltoall`/`fi_reduce`/`fi_reduce_scatter`/
  `fi_gather` return `-FI_ENOSYS` (rxm wires `fi_coll_no_*`).
- **Offload mode** (`PROBE_PEER_TRANSFER=1 PROBE_OFFLOAD_ONLY=1`):
  the only getinfo-visible collective provider, `off_coll`, is an
  OFFLOAD provider — invisible to normal enumeration
  (`-FI_ENODATA`), reachable only with `FI_PEER_TRANSFER` in the
  hints' mode plus the internal `OFI_OFFLOAD_PROV_ONLY` getinfo
  flag, and `fi_domain` returns `-FI_ENOSYS` standalone. It exists
  to be layered by rxm internally (`rxm_fabric_init_coll` opens it
  exactly this way) — applications never open it directly.

### What "fabric collectives" (the charter scope item) resolves to

**The surface is real and works on 1.22.0 — on `tcp;ofi_rxm`, and
only when the whole stack is built from an `FI_COLLECTIVE`-caps
record.** The epic brief's working assumption ("collectives in 1.22
are rare, expect ENOSYS everywhere") was wrong in an interesting
way: the cap never appears in default enumeration, so a casual
probe sees nothing, but the hinted query reveals rxm's util-coll
implementation (barrier/broadcast/allreduce/allgather/scatter
implemented; alltoall/reduce_scatter/reduce/gather stubbed to
`-FI_ENOSYS`). No other installed provider implements any of it.
The wrapper therefore ships a FULLY WORKING positive path (tested
end-to-end below), not a compile-only surface — plus the per-name
ENOSYS matrix for every other provider.

### Added

- **`fi-sys` shims (Epic 5 section).** `fi_shim_query_collective`,
  `fi_shim_av_set` (+ insert/remove/union/intersect/diff/addr),
  `fi_shim_join_collective`, `fi_shim_mc_addr`,
  `fi_shim_eq_open`/`eq_read`/`eq_readerr`, and the ten collective
  op shims. **One documented deviation from the raw 1.22 inlines:**
  `fi_barrier`/`fi_broadcast`/... deref `ep->collective` UNCHECKED
  (only `fi_barrier2`/`msg` are `FI_CHECK_OP`-guarded, and
  `fi_barrier2` with flags 0 falls through to the unguarded
  `fi_barrier`); every non-collective installed provider leaves the
  table NULL (probed, pass C), so the raw inline is a NULL-deref
  crash there. The shims add the guard and return `-FI_ENOSYS` —
  the errno the checked 1.22 ops already return for absent
  functionality. Bindings regenerated (`FI_GENERATE_BINDINGS=1`),
  purely additive, copied back.

- **`eq` module (event queues).** `fi_eq_open`/`fi_eq_read`/
  `fi_eq_readerr` wrapper (`Eq`, `EqAttr`, `EqEntry`, `EqErrEntry`,
  `EqEvent`): the join contract requires an EQ bound to the ep
  before `fi_join_collective` (fi_collective(3)), so the collective
  epic needs the EQ lifecycle. Polling reads only; no `fi_eq_sread`
  wrapper — the util `sread` drives its wait object, not the
  domain's progress engine (probed: the bare-sread join wait times
  out; the CQ-pump loop completes in 0 ms).

- **`ep` module.** `Ep` gains a 7th lifetime `'eq` (the bound EQ
  borrow — same one-lifetime-per-bound-resource discipline as
  `'c`/`'sr`), the `Domain::endpoint_coll` constructor (binds EQ
  with flags 0 before enable, the fi_collective(3) contract; since
  the fix round it returns a dedicated `CollEp` type and refuses
  cap-less info), and a recorded `FI_COLLECTIVE`-caps bit of the
  info the ep was built from (the defense-in-depth input of the
  join gate).

- **`coll` module (the collective surface).** `CollDataOp` (the
  eight data collectives) + `CollQuery` (the typed INPUT of
  `fi_query_collective`: Barrier with its mandated `FI_NOOP`/
  `FI_VOID` pair, or Data(op, datatype) per fi_collective(3)) +
  `QueryOp`/`QueryDatatype` (the probed `fi_op`/`fi_datatype`
  input values); `Domain::query_collective` → `CollAttr` (the
  OUTPUT fields: `datatype_attr` count/size + `max_members`);
  `AvSetAttr` + `Av::set_create` → `AvSet` with insert/remove/
  union/intersect/diff/`coll_addr` (union/intersect/diff carry a
  runtime same-AV check — see the fix-round section);
  `CollEp::join_collective` → `Mc` (group handle, `coll_addr()`
  accessor, `Drop` = the documented group leave); the ep
  collective ops: safe `barrier`/`barrier2` (no application buffer
  involved; context opaque), unsafe typed
  `broadcast`/`alltoall`/`allreduce`/`allgather`/`reduce_scatter`/
  `reduce`/`scatter`/`gather` over the existing `AtomicElem`
  (i64/u64) surface with `ReduceOp` (Sum/Min/Max — the probed
  combining ops).

- **Three 1.22.0 crash hazards closed by construction** (each
  probed/source-cited in `coll` module docs):
  1. `fi_join_collective` with a NULL set (the "application-managed"
     form of fi_collective(3)) segfaults the only implementation —
     `coll_join_collective` derefs `set` unconditionally
     (prov/coll/src/coll_coll.c). `join_collective` takes a
     NON-OPTIONAL `AvSet`; the application-managed form does not
     exist on 1.22.0 and is not exposed as a crashable call.
  2. ANY join on an rxm ep built from cap-less info segfaults —
     the non-NULL-set form included (fix-probe N2;
     `rxm_join_coll` derefs the NULL `util_coll_ep`,
     prov/rxm/src/rxm_ep.c) — reachable via safe code as a cap-less
     ep on a caps domain. `endpoint_coll` refuses cap-less info
     (`-FI_ENOSYS`) and the join re-checks the recorded cap as
     defense-in-depth.
  3. A join on a caps ep with NO bound EQ is ACCEPTED (rc 0,
     non-NULL mc) and the first progress pump afterwards segfaults
     (fix-probe N1; `coll_join_comp` container_ofs `ep->util_ep.eq`,
     prov/coll/src/coll_coll.c) — the gate-review hole the original
     caps-bit gate did not close. Closed by the `CollEp` type:
     `join_collective` exists only on the one type whose
     constructor binds the EQ.

- **Threading pins.** `Eq`, `AvSet`, `Mc`, `CollEp` pinned
  `!Send + !Sync` (`src/threading_assert.rs` + compile_fail
  doctests in the crate docs): the EQ-consuming thread, group
  membership edits and group-op issuance are FI_THREAD_* application
  contracts.

- **Tests (probe-gated, per provider NAME, legs counted):**
  `collective_default_view_matrix` (all six providers: query ×9
  with typed inputs, av_set, barrier — all `-FI_ENOSYS`, asserted
  per name, unprobed answers reported not asserted, at least one
  leg required); `collective_join_gate_on_capless_ep`
  (the constructor refusal of cap-less info — the ep whose any
  join is signal 11 — plus the type gate's runtime side; a
  compile_fail doctest asserts the join is not callable on a
  plain `Ep`); `collective_rxm_caps_lifecycle` (the probe's pass D
  rebuilt on the wrapper: the typed query matrix with measured
  attribute values, all six membership ops + the cross-AV
  refusal, join → `FI_JOIN_COMPLETE` via the progress-pump loop,
  barrier + allreduce sum/min/max + i64 sum + broadcast +
  allgather — each with its own buffers and a drained TX-CQ
  completion — plus the four probed-ENOSYS ops asserted and the
  BOR/DOUBLE `-FI_EOPNOTSUPP` rejection); `eq_open_and_empty_read`.

### Honest provider matrix (the PR's headline)

| provider | default view | `FI_COLLECTIVE`-hinted (named) | query | av_set | join | group ops |
|---|---|---|---|---|---|---|
| `tcp` | no caps | named `tcp` hint → rc 0, `tcp;ofi_rxm` caps records (fix-probe H) | ENOSYS×9 | ENOSYS | ENOSYS | table NULL |
| `tcp;ofi_rxm` (cap-less stack) | no caps | — | ENOSYS×9 | ENOSYS | join **not measured** (the stack's own `fi_av_set` is ENOSYS — no join call exists; pass C skipped it on its `rxm_no_coll` check, not on this fact) | stub table → ENOSYS |
| `tcp;ofi_rxm` (cap-less EP on the caps domain) | — | — | — | **works** | **any join segfaults**, non-NULL set included: signal 11 (fix-probe N2; `rxm_join_coll` derefs the NULL `util_coll_ep`, prov/rxm/src/rxm_ep.c) — closed by `endpoint_coll`'s cap refusal | stub table → ENOSYS |
| `tcp;ofi_rxm` (**caps stack**) | — | **YES** | 5 ops `0` / 4 ENOSYS (fix-probe Q, typed inputs) | **works** | **works** (EQ event) | **barrier/barrier2/broadcast/allreduce/allgather/scatter work; alltoall/reduce/reduce_scatter/gather ENOSYS** |
| `udp;ofi_rxd` | no caps | named hint → `-FI_ENODATA` (fix-probe H) | ENOSYS×9 | ENOSYS | ENOSYS | table NULL |
| `shm` | no caps | named hint → `-FI_ENODATA` (fix-probe H) | ENOSYS×9 | ENOSYS | ENOSYS | table NULL |
| `sockets` | no caps | named hint → `-FI_ENODATA` (fix-probe H) | ENOSYS×9 | ENOSYS | ENOSYS | table NULL |
| `sm2` | no caps | named hint → `-FI_ENODATA` (fix-probe H) | ENOSYS×9 | ENOSYS | ENOSYS | table NULL |
| `off_coll` | never enumerated | — | peer-only offload (`fi_domain` = ENOSYS standalone) | — | — | — |

Completion semantics, probed: every collective completion lands in
the bound **TX** CQ with the posted context; the join completes on
the bound **EQ** (`FI_JOIN_COMPLETE`).

### Gate-review fix round (head after e5b4707)

The gate review of PR #5 (`REQUEST_CHANGES` on e5b4707) found two
holes in the original Epic 5 surface and several doc/test claims
that cited probe cells the probe never produced. This round fixes
all of it; every new claim traces to the committed
`probes/epic5_fix_probe.c` (cells cited as fix-probe Q/E1/N1/N2/H).

**The EQ-gate hole (blocker).** The original gate was a caps bit
copied from the info — but a caps record built via `Domain::endpoint`
(no EQ bind) also set it, and on 1.22.0 such a join is **accepted**
(rc 0, non-NULL mc) with the first progress pump afterwards a
segfault (fix-probe N1: the control CQ read before the join is a
clean `-FI_EAGAIN`; `coll_join_comp` container_ofs `ep->util_ep.eq`,
prov/coll/src/coll_coll.c). A bool copied from `info.caps()` is the
wrong predicate and a dummy `'eq` lifetime cannot distinguish bound
from unbound. Fixed with a type-state gate: `Domain::endpoint_coll`
now returns a dedicated **`CollEp`** (the only type with a
`join_collective` method; a plain `Ep` cannot even name the join —
asserted by a compile_fail doctest), the constructor mandatorily
binds the EQ before enable, and it also refuses cap-less info
because ANY join on a cap-less rxm ep is signal 11, non-NULL set
included (fix-probe N2 — a cap-less EP on the CAPS DOMAIN, the
shape pass C's rxm_no_coll skip sidestepped; `rxm_join_coll` derefs
the NULL `util_coll_ep`, prov/rxm/src/rxm_ep.c). The recorded caps
bit stays as defense-in-depth inside the join.

**The query inversion (blocker).** `fi_query_collective`'s `op`
and `datatype` are INPUTS (fi_collective.3: barrier wants
`FI_NOOP`/`FI_VOID`; data collectives must specify both); the
outputs are `datatype_attr.count/size` and `max_members`. The
original wrapper zeroed the attr and reported `op`/`datatype` as
provider outputs "that come back zero" — but `FI_MIN` and `FI_INT8`
are both enum value 0, so the zeroed query was secretly "MIN on
INT8", and the "reports zeroes" citation was false. The API is now
typed: `CollQuery::Barrier` (NOOP/VOID) or
`CollQuery::Data(CollDataOp, QueryOp, QueryDatatype)`, with the
measured truth asserted in the lifecycle test (fix-probe Q):
SUM/INT64 → `0`, size 8, count **2036** (SUM/UINT64, MIN/INT64,
MAX/INT64 identical); barrier/broadcast/allgather/scatter → `0`
with size 0 count 0 (only allreduce fills `datatype_attr`);
**BOR/DOUBLE → `-FI_EOPNOTSUPP`** (-95) — the op/datatype rejection;
max_members `2147483647` for every answering op.

**Same-pass fixes.**

- The cap-less rxm join cell in the matrix above no longer claims
  "ENOSYS + NULL-set segfaults": pass C skipped every join on the
  rxm stacks (its rxm_no_coll check — not an av_set fact; the
  cap-less stack's own `fi_av_set` is ENOSYS besides). Fix-probe N2
  measured the OTHER shape — a cap-less EP on the CAPS domain —
  and any join there is signal 11. The NULL-set segfault is a
  different function, on the caps stack
  (`coll_join_collective`, prov/coll/src/coll_coll.c).
- `EqEntry::fid` no longer claims identity with the returned `Mc`:
  the join event is a 24-byte `fi_eq_entry` read through a 16-byte
  `fi_eq_cm_entry` buffer (`fid` is the first field of both, so the
  pointer is right), and 1.22.0's `coll_join_comp` writes the
  PARENT group's fid — which differs from the new `mc` (fix-probe
  E1, `same=0`).
- The `-FI_ENODATA` claim is now what the probe printed: a named
  `tcp` hint returns rc 0 with `tcp;ofi_rxm` records carrying the
  cap; named `udp;ofi_rxd`/`shm`/`sockets`/`sm2` return `-61`
  (fix-probe H).
- The crate-root completion paragraph's false Epic-3 sentence is
  repaired: RMA/atomic result buffers are trustworthy only after
  the completion is READ from the bound TX CQ (the Epic 5 edit had
  dropped that ending mid-sentence).
- `barrier2`'s comment now matches the shim: the 1.22 inline falls
  through to the UNGUARDED `fi_barrier` when `flags == 0` (not
  "nonzero flags fall back"); the shim guards both paths.
- `AvSet::union`/`intersect`/`diff` no longer claim the type
  proves same-AV (two AVs of one domain type-check): they carry a
  real runtime check on the recorded AV handle and answer
  `-FI_EINVAL` on mismatch — the 1.22.0 provider would only
  `assert(src_av_set->av == dst_av_set->av)` and abort
  (prov/coll/src/coll_av_set.c). Asserted in the lifecycle test
  with a second AV of the same domain.
- `collective_rxm_caps_lifecycle` no longer overlaps allreduce
  min/max into one result buffer with NULL contexts and reads
  before the completions surface: each op gets its own buffers and
  context, and the TX CQ is drained for that completion before the
  result is read — the contract the method docs state.
