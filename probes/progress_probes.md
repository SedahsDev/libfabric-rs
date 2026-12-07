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

## S3: rxm always grants FI_THREAD_SAFE

Threading hints UNSPEC, SAFE, DOMAIN and COMPLETION all return SAFE on
`tcp;ofi_rxm`. (shm, sockets and rxd honor DOMAIN and COMPLETION.) No
provider reachable through rxm here grants less than SAFE, which is why
`progress_handle`'s `None` branch is unit-tested on the decision
function.

## S4: `FI_TRANSMIT_COMPLETE` on tcp waited for the target

Like delivery complete (≈ 3000.03 ms). Only `op_flags` 0 or
`FI_COMPLETION` gave local completion. Ask for `FI_DELIVERY_COMPLETE`
when remote completion is the point.

## S7: an `FI_SEND`-only TX counter never counts RMA or AMO completions

`Domain::endpoint_cntr` binds the TX counter `FI_SEND`: it stayed 0 over
RMA writes, reads and atomics. Bound `FI_SEND|FI_WRITE|FI_READ` it
counted exactly (3 for warm read + warm atomic + write; 100 002 in C5).
