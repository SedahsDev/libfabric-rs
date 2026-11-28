// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Shared harness for the OSU-style microbenchmarks (`src/bin/`).
//!
//! Every benchmark is a REAL two-PE exchange, self-spawning: the
//! binary run by the user is the parent, which spawns two child
//! processes of itself (PE0/PE1, role selected by an env var, the
//! `tests/tagged_ping.rs` pattern — no launcher; libfabric needs
//! no PMIx/rte) with **inherited stdio**, so the measuring PE's
//! tables go straight to the parent's terminal. The children
//! bootstrap the full stack on the provider named by `FI_PROVIDER`
//! (default `tcp;ofi_rxm`) and exchange endpoint addresses through
//! a temp-file handshake.
//!
//! These benchmarks measure the **wrapper + provider** — what a user
//! of the `libfabric-rs` crate actually gets — not libfabric
//! internals. All completion discipline is the crate's honest model:
//! `FI_PROGRESS_MANUAL`, completions consumed from CQs, `-FI_EAGAIN`
//! retried with progress-polling in between. The progress cost is
//! part of the measured numbers and is called out in `BENCHES.md`.
//!
//! Measurement discipline (the charter's review rules): fixed rep
//! counts printed in the banner, warmup before every timed phase,
//! medians over ALL reps with the distribution (p10/p25/p75/p90,
//! min/max) printed — no cherry-picking. One caveat set, noted once:
//! no CPU pinning is done and turbo/frequency scaling is whatever
//! the host does; both arches run the identical binaries and method.

use libfabric_rs::{Cq, Error, TaggedEntry};
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::{exit, Command};
use std::time::{Duration, Instant};

/// How long any single poll/retry may spin before the harness gives
/// up — generous, because the peer is a sibling process that may be
/// descheduled by CI noise, but finite, because a hung protocol must
/// fail loudly instead of hanging the job.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);

/// `-FI_EAGAIN` from the committed bindings, not hardcoded: the EAGAIN
/// posts retry on exactly this value.
pub const EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

/// `-FI_ETIMEDOUT` (counter waits return it per poll slice).
pub const ETIMEDOUT: i32 = -(fi_sys::bindings::FI_ETIMEDOUT as i32);

/// The provider both PEs use: `FI_PROVIDER` when the caller set it,
/// else the charter baseline `tcp;ofi_rxm`. The parent resolves this
/// once and stamps it on both children, so both sides always agree.
pub fn provider() -> String {
    std::env::var("FI_PROVIDER").unwrap_or_else(|_| "tcp;ofi_rxm".to_string())
}

/// Write to the standard Rust stdout handle (the `tagged_ping`
/// pattern): every write is a full record line ending in `\n`, and
/// `Stdout`'s line buffering flushes it before returning — so
/// nothing is left in a userspace buffer when the PE hard-exits
/// with `process::exit` (which skips destructors and flushes). This
/// is the ordinary `std::io::stdout()` handle, not a raw `write(2)`
/// call: the inherited fd behind it IS the terminal either way.
pub fn raw_stdout(s: &str) {
    let _ = std::io::stdout().write_all(s.as_bytes());
}

/// See [`raw_stdout`] (same contract, the stderr handle).
pub fn raw_stderr(s: &str) {
    let _ = std::io::stderr().write_all(s.as_bytes());
}

/// A PE's error type: either a real libfabric error or a harness
/// failure (spawn/fs/timeout) that has no fi_errno.
pub enum Fail {
    Fi(Error),
    Harness(String),
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Fi(e) => write!(f, "{e}"),
            Fail::Harness(s) => write!(f, "harness failure: {s}"),
        }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        Fail::Fi(e)
    }
}

/// The parent side of a benchmark: spawn PE0 and PE1 of the current
/// executable (role via `role_env`, handshake dir via `dir_env`,
/// provider via [`provider`]) with **inherited stdio**, wait for
/// both, and hard-exit with the aggregate status. Children print
/// directly to the user's terminal; the exit code is the gate.
pub fn spawn_pair(role_env: &str, dir_env: &str) -> ! {
    let dir = std::env::temp_dir().join(format!("lfrs-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("cannot create handshake dir");
    let exe = std::env::current_exe().expect("cannot find own bench binary");
    let prov = provider();

    // Spawn BOTH PEs before waiting on either: they handshake with
    // each other, so a blocking spawn-wait per child would deadlock
    // them.
    let mut children = Vec::new();
    for role in 0..=1u32 {
        children.push(
            Command::new(&exe)
                .env(role_env, role.to_string())
                .env(dir_env, &dir)
                .env("FI_PROVIDER", &prov)
                .spawn()
                .unwrap_or_else(|e| panic!("cannot spawn PE child {role}: {e}")),
        );
    }
    let mut failed = String::new();
    for (i, mut child) in children.into_iter().enumerate() {
        let status = child.wait().expect("waiting for PE child");
        if !status.success() {
            failed.push_str(&format!("PE{i} exited with {status}; "));
        }
    }
    // Only after BOTH children are done is the handshake dir dead.
    let _ = std::fs::remove_dir_all(&dir);
    if failed.is_empty() {
        exit(0);
    }
    raw_stderr(&format!("FAILED: {failed}\n"));
    exit(1);
}

/// Wait for the peer's handshake file (non-empty) to appear.
pub fn wait_for_file(path: &Path) -> Result<Vec<u8>, Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        if Instant::now() > deadline {
            return Err(Fail::Harness(format!(
                "timed out waiting for handshake file {path:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Poll `cq` until one completion arrives or the deadline passes.
/// The repeated `fi_cq_read` IS the progress engine under
/// `FI_PROGRESS_MANUAL` — its cost is part of what the benchmarks
/// measure.
pub fn poll_read(cq: &Cq<'_>, what: &str) -> Result<TaggedEntry, Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match cq.read_tagged()? {
            Some(entry) => return Ok(entry),
            None => {
                if Instant::now() > deadline {
                    return Err(Fail::Harness(format!("timed out waiting for {what}")));
                }
                std::thread::yield_now();
            }
        }
    }
}

/// Post one operation, retrying on `-FI_EAGAIN`, for the STRICT
/// one-op-at-a-time protocols (latency ping-pong): the first op to a
/// new peer returns it while the eager connection handshake runs, and
/// between attempts both CQs are polled, which is what drives
/// progress. Because at most one operation is ever in flight here, a
/// completion surfacing during a retry is a protocol bug and fails
/// the PE loudly.
pub fn post_retry(
    what: &str,
    mut post: impl FnMut() -> Result<(), Error>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
) -> Result<(), Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match post() {
            Ok(()) => return Ok(()),
            Err(Error(e)) if e == EAGAIN => {
                if let Some(entry) = tx.read_tagged()? {
                    return Err(Fail::Harness(format!(
                        "unexpected TX completion while retrying {what}: {entry:?}"
                    )));
                }
                if let Some(entry) = rx.read_tagged()? {
                    return Err(Fail::Harness(format!(
                        "unexpected RX completion while retrying {what}: {entry:?}"
                    )));
                }
                if Instant::now() > deadline {
                    return Err(Fail::Harness(format!("timed out retrying {what}")));
                }
                std::thread::yield_now();
            }
            Err(e) => return Err(Fail::Fi(e)),
        }
    }
}

/// Post one operation of a WINDOWED stream, retrying on
/// `-FI_EAGAIN`. Unlike [`post_retry`], completions of the current
/// window ARE expected mid-post (the TX CQ fills while the window is
/// still being posted): each EAGAIN retry drains at most one TX
/// completion into `drained` — that drain is also the progress that
/// frees provider TX resources. An RX completion mid-stream is still
/// a protocol bug (no tagged traffic is in flight during a window)
/// and fails loudly.
pub fn post_retry_drain(
    what: &str,
    mut post: impl FnMut() -> Result<(), Error>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    drained: &mut usize,
) -> Result<(), Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match post() {
            Ok(()) => return Ok(()),
            Err(Error(e)) if e == EAGAIN => {
                if tx.read_tagged()?.is_some() {
                    *drained += 1;
                }
                if let Some(entry) = rx.read_tagged()? {
                    return Err(Fail::Harness(format!(
                        "unexpected RX completion while streaming {what}: {entry:?}"
                    )));
                }
                if Instant::now() > deadline {
                    return Err(Fail::Harness(format!("timed out streaming {what}")));
                }
                std::thread::yield_now();
            }
            Err(e) => return Err(Fail::Fi(e)),
        }
    }
}

/// Run `total` one-shot operations in windows of `window` posts: post
/// the window (EAGAIN drains counted), then consume the remaining
/// TX completions. Returns one `(ops_in_window, seconds)` sample per
/// window, in order — the caller derives rates. This is the honest
/// pipelined completion model for `FI_PROGRESS_MANUAL`: completions
/// are never ignored, only batched per window.
pub fn stream_windows(
    what: &str,
    total: u64,
    window: u64,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    mut post_one: impl FnMut(u64) -> Result<(), Error>,
) -> Result<Vec<(u64, f64)>, Fail> {
    let mut samples = Vec::new();
    let mut op: u64 = 0;
    while op < total {
        let count = window.min(total - op);
        let t0 = Instant::now();
        let mut drained: usize = 0;
        for _ in 0..count {
            let idx = op;
            post_retry_drain(what, || post_one(idx), tx, rx, &mut drained)?;
            op += 1;
        }
        for _ in drained..count as usize {
            poll_read(tx, what)?;
        }
        samples.push((count, t0.elapsed().as_secs_f64()));
    }
    Ok(samples)
}

/// The addressing pair a remote peer needs for RMA/atomics, as
/// exchanged over tagged messaging (the `tests/rma_amo_ping.rs`
/// `MrWire` pattern): the target's base virtual address (what a
/// `FI_MR_VIRT_ADDR` provider would address) and the `fi_mr_key`.
/// Under `tcp;ofi_rxm` (mr_mode 0) the remote side addresses the
/// region as 0-based offset + key.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MrWire {
    pub base_vaddr: u64,
    pub key: u64,
}

impl MrWire {
    /// Serialize `self` into 16 wire bytes (plain byte copy — both
    /// bench PEs run the same endianness by construction, but the
    /// wire format is fixed-size bytes either way).
    pub fn to_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        // SAFETY: MrWire is repr(C), 16 bytes of plain u64s; copying
        // its byte image into a same-size local array touches no
        // invalid memory.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &self as *const MrWire as *const u8,
                out.as_mut_ptr(),
                16,
            );
        }
        out
    }

    /// Read `self` back from 16 wire bytes.
    ///
    /// # Panics
    /// Panics if `bytes` is not 16 bytes long.
    pub fn from_bytes(bytes: &[u8]) -> MrWire {
        assert_eq!(bytes.len(), 16, "MrWire wire image must be 16 bytes");
        // SAFETY: the slice is 16 readable bytes; reading a repr(C)
        // two-u64 struct from its exact-size byte image is the
        // inverse of `to_bytes`. unaligned-safe read in case the
        // recv buffer slid.
        unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const MrWire) }
    }
}

/// Send one `MrWire` by tagged message and consume its send
/// completion before returning — the caller may then safely begin
/// one-sided traffic (the key message is fully out).
///
/// # Safety
/// The caller guarantees `ep`/`tx`/`rx` belong to one live PE stack
/// and `dest` names the peer — the `tsend` contract (buffer validity
/// until completion) is met by the internal wire local.
pub unsafe fn send_mr_wire(
    ep: &libfabric_rs::Ep<'_, '_, '_, '_, '_, '_, '_>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    dest: libfabric_rs::FiAddr,
    tag: u64,
    wire: MrWire,
) -> Result<(), Fail> {
    let bytes = wire.to_bytes();
    let mut ctx: u64 = 0x5719;
    let ctx_ptr = &mut ctx as *mut u64 as *mut std::os::raw::c_void;
    // SAFETY: bytes/ctx are this function's locals; they stay valid
    // until the completion below is read (the tsend contract).
    unsafe {
        post_retry(
            "send MrWire",
            || ep.tsend(&bytes, dest, tag, ctx_ptr),
            tx,
            rx,
        )?
    };
    let entry = poll_read(tx, "MrWire send completion")?;
    assert_eq!(entry.op_context, ctx_ptr, "MrWire send completion context");
    Ok(())
}

/// Post the receive, then wait for the tagged message carrying the
/// peer's `MrWire` and read it out.
///
/// # Safety
/// The caller guarantees `ep`/`tx`/`rx` belong to one live PE stack —
/// the `trecv` contract (buffer validity until completion) is met by
/// the internal wire local.
pub unsafe fn recv_mr_wire(
    ep: &libfabric_rs::Ep<'_, '_, '_, '_, '_, '_, '_>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    tag: u64,
) -> Result<MrWire, Fail> {
    let mut bytes = [0u8; 16];
    let mut ctx: u64 = 0x5719;
    let ctx_ptr = &mut ctx as *mut u64 as *mut std::os::raw::c_void;
    // SAFETY: bytes/ctx stay valid until the recv completion is read
    // (the trecv contract).
    unsafe {
        post_retry(
            "recv MrWire",
            || ep.trecv(&mut bytes, libfabric_rs::FI_ADDR_UNSPEC, tag, 0, ctx_ptr),
            tx,
            rx,
        )?
    };
    let entry = poll_read(rx, "MrWire recv completion")?;
    assert_eq!(entry.op_context, ctx_ptr, "MrWire recv completion context");
    assert_eq!(entry.len, 16, "MrWire wire image length");
    Ok(MrWire::from_bytes(&bytes))
}

/// Distribution summary of a sample set: percentiles selected by
/// rank `round((n−1)·p/100)` over the FULL sorted set — a real
/// sample value at that rank, never interpolated (this is what
/// `summarize()` runs; it is not NIST's ceil-based nearest rank).
/// Medians and spreads come from every rep, no trimming, no
/// cherry-picking.
#[derive(Clone, Copy, Debug)]
pub struct Summary {
    pub n: usize,
    pub min: f64,
    pub p10: f64,
    pub p25: f64,
    pub median: f64,
    pub p75: f64,
    pub p90: f64,
    pub max: f64,
}

/// Summarize `samples` (min / p10 / p25 / median / p75 / p90 / max).
/// Each percentile is `sorted[round((n−1)·p/100)]` — the sample at
/// that rank, no interpolation. Panics on an empty set — a phase
/// that produced no samples is a harness bug and must fail loudly.
pub fn summarize(samples: &[f64]) -> Summary {
    assert!(!samples.is_empty(), "summarize of an empty sample set");
    let mut sorted: Vec<f64> = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).expect("samples must not be NaN"));
    let rank = |pct: f64| -> f64 {
        let idx = ((pct / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    };
    Summary {
        n: sorted.len(),
        min: sorted[0],
        p10: rank(10.0),
        p25: rank(25.0),
        median: rank(50.0),
        p75: rank(75.0),
        p90: rank(90.0),
        max: sorted[sorted.len() - 1],
    }
}
