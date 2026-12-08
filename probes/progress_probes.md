# Passive-progress / remote-completion probes (libfabric-rs #11)

Findings that the `hints`, `progress`, `cntr` and `ep` docs cite by ID
(Q1a, S7, ...). Measured on Beast (x86_64), libfabric 1.22.0, two
processes on one host, every probe under `timeout(1)`, at least 5 runs
per cell. The semantic results were identical in every run of a cell.
Timings were taken under background load (load average ~10), so only
their order of magnitude matters here.

Sources:
- `progress_pp.c`: two-process harness. The parent is the INITIATOR, the
  forked child the TARGET. `FI_EP_RDM`, `FI_AV_MAP`, tagged TX/RX CQs and
  TX/RX counters, caps `FI_MSG|FI_TAGGED|FI_RMA|FI_ATOMIC`. The target
  heap is a `MAP_SHARED` mapping created before `fork`, so the initiator
  can check with a plain load whether the data is in target memory at the
  moment it reads its completion. The target runs a 3 s window that is
  `passive` (no libfabric calls), `thread` (a pthread calls `fi_cntr_read`
  or `fi_cq_read` every N µs) or `active`.
- `progress_info_probe.c`: the `fi_getinfo` hint/grant matrix, thread
  counts at each open step, AMO validity.

Build: `cc -O1 -g -I$FI_PREFIX/include X.c -L$FI_PREFIX/lib
-Wl,-rpath,$FI_PREFIX/lib -lfabric -lpthread`.

The Rust tests that re-assert some of these on every CI run:
`tests/progress_handle.rs` (Q1b, Q3b, S7) and the `hints` unit tests in
`src/info.rs` (Q1a, Q2a, S3).

## Q1a: what `tcp;ofi_rxm` accepts and grants (hints carry the caps above)

| hint | result (first record) |
|---|---|
| caps only | 24 records; threading SAFE, control AUTO, data MANUAL, `tx_op_flags` 0, `mr_mode` 0, `inject_size` 64 |
| `tx_attr.op_flags = FI_DELIVERY_COMPLETE` | granted, echoed in all 24 records |
| `msg_order = FI_ORDER_RAW\|FI_ORDER_WAW` | `-FI_ENODATA` (fi_rxm(7): with `FI_ATOMIC` the generic orders cannot be supported) |
| `msg_order = RMA_RAW\|RMA_WAW` | granted; tx/rx `msg_order` = `RAS\|WAS\|SAS\|RMA_RAR\|RMA_RAW\|RMA_WAW\|ATOMIC_RAR\|ATOMIC_RAW\|ATOMIC_WAW`, `comp_order` NONE |

## Q1b: one RMA write against a PASSIVE MANUAL target

| op | TX completion | target memory held the data at TX completion |
|---|---|---|
| `fi_write`, `op_flags` 0 (default) | 13–23 µs, inside the window | 0/5 (local completion only, every size 8 B–1 MiB) |
| `fi_write` with the `FI_DELIVERY_COMPLETE` tx hint | ≈ 3000.03 ms: only after the window | 5/5 |
| `fi_writemsg(FI_DELIVERY_COMPLETE)` | ≈ 3000.03 ms | 5/5 |
| atomics (any flag) | ≈ 3000.03 ms (request/response on rxm) | 5/5 |

**X1**: the same DC write with NO warm-up (connection setup inside the
window) completed at ≈ 3028 ms: connection setup itself needs target
progress, so tests warm up first.

## Q2a: data progress grants

`tcp;ofi_rxm`: MANUAL by default, AUTO granted when hinted (one provider
thread appears at `fi_enable`). `sockets`: AUTO by default.

**S1**: plain `tcp` (RDM, no `FI_ATOMIC`) grants `FI_PROGRESS_AUTO` but
starts no thread and completes nothing while the target makes no calls
(15/15). A granted AUTO is a claim, not a measurement.

## Q3b: a target thread calling `fi_cntr_read` every N µs, main thread passive

| op (median TX completion) | N = 0 (yield) | 10 µs | 100 µs | 1000 µs |
|---|---|---|---|---|
| DC write | 38 µs | 141 µs | 203 µs | 1.07 ms |
| atomic SUM | 117 µs | 81 µs | 178 µs | 1.08 ms |

Every cell: completion inside the window 5/5, data in target memory at
completion 5/5. A counter bound `FI_RECV` (the RX counter) drives
progress as well as the TX counter (`q3_rxcntr`: DC write 138–271 µs,
10/10 in window). `fi_cq_read` from the thread progresses too, but it
consumes the completions the owning thread is waiting for.

## Q3c: concurrency under FI_THREAD_SAFE

10⁵ mixed 8-byte writes and atomics, up to 256 in flight; the initiator's
main thread posts and drains its CQs while a second thread calls
`fi_cntr_read`, the target runs a progress thread. 6 cells × 5 runs
(3 × 10⁶ operations): no post error, no CQ error, no lost completion,
the AMO totals exact. Cell C5 bound the TX counter
`FI_SEND|FI_WRITE|FI_READ`: it read 100 002 per run (10⁵ + 2 warm-ups).

## S3: rxm always grants FI_THREAD_SAFE; plain tcp does not

Threading hints UNSPEC, SAFE, DOMAIN and COMPLETION all return SAFE on
`tcp;ofi_rxm`. shm, sockets and rxd honor DOMAIN and COMPLETION, and so
does plain `tcp`: an RDM hint with `FI_THREAD_DOMAIN` is granted
`FI_THREAD_DOMAIN` (found by the PR #12 gate review's probe, confirmed by
`foreign_domain_binds_are_refused_on_tcp`). So the `None` branch of
`progress_handle` is tested twice: on the decision function with every
mocked grant, and live on a plain-tcp DOMAIN domain.

**Cross-domain binds.** The same review probe opened a SAFE domain and a
DOMAIN domain on ONE fabric and bound the SAFE domain's counter to an
endpoint of the DOMAIN domain in raw C. On `tcp` and `shm`, `fi_ep_bind`
returned 0 and `fi_enable` returned 0. On `sockets`, `fi_ep_bind`
returned `-FI_EINVAL`. 1.22 util does not compare domains
(`ofi_ep_bind_cntr`). Such a bind would let `fi_cntr_read` on the SAFE
counter progress an endpoint whose `ep->lock` is `OFI_LOCK_NOOP`
(`util_ep.c`, every model but SAFE), racing the owner thread: on `shm`
(and rxm) the counter's read is `ofi_cntr_progress`, which walks every
bound endpoint. (Plain `tcp`'s counter read does not walk the bound
endpoints: `xnet_cntr_read` / `xnet_cntr_progress` run `xnet_progress`
on the counter's own domain, prov/tcp/src/xnet_cq.c. The crate refuses
the bind on every provider all the same.) That is why every bind in this
crate refuses an AV, CQ, counter or srx of another domain with
`-FI_EINVAL` before calling `fi_ep_bind` (`Domain::check_same_domain`),
and `Mr::bind_ep` refuses an endpoint of another domain before
`fi_mr_bind`.

The crate-level matrix for 1.22.0 on Beast. The left column is the crate
with its domain check disabled (raw libfabric behaviour through the same
constructors). The right column is the crate as shipped. "weak" is the
`FI_THREAD_DOMAIN` domain and "safe" the `FI_THREAD_SAFE` domain, both on
one fabric (RDM, caps `FI_MSG|FI_TAGGED`).

| bind | tcp raw | shm raw | sockets raw | crate (all three) |
|---|---|---|---|---|
| safe counter → weak endpoint (TX or RX) | bound + enabled | bound + enabled | `-FI_EINVAL` | `-FI_EINVAL` |
| weak counter → safe endpoint | bound + enabled | bound + enabled | `-FI_EINVAL` | `-FI_EINVAL` |
| foreign AV / TX CQ / RX CQ | bound + enabled | bound + enabled | `-FI_EINVAL` | `-FI_EINVAL` |
| foreign srx | (tcp srx unusable: `-FI_EINVAL` even same-domain) | (no srx) | **bound + enabled** | `-FI_EINVAL` |
| SEP with a foreign AV | `-FI_ENOSYS` (no SEPs) | `-FI_ENOSYS` | `-FI_EINVAL` | `-FI_EINVAL` |
| same-domain endpoint (control) | bound + enabled | bound + enabled | bound + enabled | bound + enabled |

The crate's tests assert the discriminating cells: `tcp` for the
counter/AV/CQ binds, and `sockets` for the srx bind and for a foreign CQ
on a SEP context (raw sockets does not refuse that one: the crate test
fails with the check removed). The SEP AV check has no discriminating
provider here, because sockets already refuses that bind itself.

Two 1.22.0 `sockets` crashes seen while building these tests. Both are
reachable only through binds the crate now refuses, or are pre-existing:
- With the crate's srx check disabled, the foreign-srx endpoint binds and
  enables, and the process then dies with SIGSEGV during teardown.
- Pre-existing, reproduced on main a768035 with safe code and ONE domain:
  bring an srx endpoint up and down while the srx stays open, then create
  a SEP with contexts on the same domain. That segfaults in
  `sock_pe_progress_rx_ctx` on the provider's progress thread, in most
  runs. The crate's tests keep srx and SEP work on separate fabrics. A
  crate-level fix is a follow-up.

## S4: `FI_TRANSMIT_COMPLETE` on tcp waited for the target

Like delivery complete (≈ 3000.03 ms). Only `op_flags` 0 or
`FI_COMPLETION` gave local completion. Ask for `FI_DELIVERY_COMPLETE`
when remote completion is the point.

## S7: an `FI_SEND`-only TX counter never counts RMA or AMO completions

`Domain::endpoint_cntr` binds the TX counter `FI_SEND`: it stayed 0 over
RMA writes, reads and atomics. Bound `FI_SEND|FI_WRITE|FI_READ` it
counted exactly (3 for warm read + warm atomic + write; 100 002 in C5).
