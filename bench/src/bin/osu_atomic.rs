// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `osu_atomic`-style multi-process atomic add rate.
//!
//! The binary spawns two PEs of itself on the provider named by
//! `FI_PROVIDER` (default `tcp;ofi_rxm`). PE0 registers an i64 cell
//! and passes `(vaddr, key)` to PE1 (the `rma_amo_ping` wire
//! pattern). After a one-window warmup, PE1 posts 10 240
//! `fi_atomic` FI_SUM adds (`i64`, +1, window of 64 posts followed by
//! 64 completion reads — the honest pipelined completion model under
//! `FI_PROGRESS_MANUAL`; per-op completion waits would measure the
//! CQ read, not the provider, and the window model states that cost
//! in `BENCHES.md`). One done exchange ends the run: PE1 ships its
//! measured record (aggregate + window distribution) to PE0, and PE0
//! reads its cell (`read_volatile` — peer-written memory) and asserts
//! the exact sum 10 240, so the rate counts only ops that actually
//! landed. The done message landing after all of PE1's adds is a
//! provider observation — rxm runs atomics and the tagged send
//! through one ordered tcp msg_ep — not an fi_info WAW promise (the
//! hinted record's `max_order_waw_size` is 0); the exact-sum assert
//! is what catches a mis-order.
//!
//! **One PE owns the result record.** PE0 — the verifying PE — prints
//! the whole `.txt`: two PEs writing unsynced stdout interleaved
//! their lines between runs (observed on both arches), so PE1 ships
//! its numbers inside the done message and never writes the record
//! itself.
//!
//! Reported rate = ops / timed stream (aggregate ops/us) plus the
//! per-window op rate distribution over ALL 160 windows. No CPU
//! pinning; both PEs compete for cores like any libfabric-rs user's
//! processes would.

use bench::{provider, raw_stderr, raw_stdout, spawn_pair, summarize, Fail, MrWire};
use libfabric_rs::{
    Av, AvAttr, Cq, CqAttr, CqFormat, Domain, Error, Fabric, FabricInfo, MrAccess, MrAttr,
    FI_ADDR_UNSPEC,
};
use std::os::raw::c_void;
use std::process::exit;
use std::time::Instant;

const ROLE_ENV: &str = "LFRS_BENCH_AMO_ROLE";
const DIR_ENV: &str = "LFRS_BENCH_AMO_DIR";

const T_KEY: u64 = 0x5159; // "QY": PE0 -> PE1, the (vaddr, key) pair
const T_DONE: u64 = 0xD0; // PE1 -> PE0, "all adds posted+completed"

/// Adds posted and completed (window-divisible: 160 windows of 64).
const OPS: u64 = 10_240;
const WINDOW: u64 = 64;
/// Each add adds this to the cell.
const ADDEND: i64 = 1;

/// PE1's measured record, shipped to PE0 inside the done message so
/// the VERIFYING PE owns the whole result `.txt` — two PEs writing
/// unsynced stdout interleaved their lines between runs, so the
/// verifier is the record's only writer.
#[repr(C)]
#[derive(Clone, Copy)]
struct RecordWire {
    aggregate: f64,
    elapsed_s: f64,
    windows: u64,
    median: f64,
    p10: f64,
    p25: f64,
    p75: f64,
    p90: f64,
    min: f64,
    max: f64,
}

/// Plain f64/u64 fields, no padding: the wire image is exactly
/// 80 bytes on both arches (both PEs run this same binary).
const _: () = assert!(std::mem::size_of::<RecordWire>() == 80);

impl RecordWire {
    /// Serialize `self` into 80 wire bytes (plain byte copy — both
    /// bench PEs run the same binary, so layout and endianness are
    /// identical by construction; the wire format is fixed-size
    /// bytes either way).
    fn to_bytes(self) -> [u8; 80] {
        let mut out = [0u8; 80];
        // SAFETY: RecordWire is repr(C), 80 bytes of plain f64/u64
        // (the const assert above); copying its byte image into a
        // same-size local array touches no invalid memory.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &self as *const RecordWire as *const u8,
                out.as_mut_ptr(),
                80,
            );
        }
        out
    }

    /// Read `self` back from 80 wire bytes (`to_bytes`'s inverse).
    fn from_bytes(bytes: &[u8; 80]) -> RecordWire {
        // SAFETY: the array is 80 readable bytes; reading a
        // repr(C) plain-f64 struct from its exact-size byte image
        // is the inverse of `to_bytes`. unaligned-safe read.
        unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const RecordWire) }
    }
}

fn main() {
    match std::env::var(ROLE_ENV) {
        Ok(role) => run_pe(role.parse().expect("PE role must be 0 or 1")),
        Err(_) => spawn_pair(ROLE_ENV, DIR_ENV),
    }
}

fn run_pe(role: u32) -> ! {
    match pe_main(role) {
        Ok(()) => {
            raw_stderr(&format!("PE{role} OK\n"));
            exit(0);
        }
        Err(e) => {
            raw_stderr(&format!("PE{role} FAILED: {e}\n"));
            exit(1);
        }
    }
}

fn pe_main(role: u32) -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    let caps = (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64
        | (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64;
    let list = FabricInfo::get_with_caps(caps)?;
    assert!(
        !list.is_empty(),
        "caps-hinted fi_getinfo returned nothing (FI_PROVIDER?)"
    );
    let info = list.first();
    let need = (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64;
    assert_eq!(
        info.caps() & need,
        need,
        "provider {} lacks FI_RMA|FI_ATOMICS caps: {:#x}",
        info.provider(),
        info.caps()
    );
    raw_stderr(&format!(
        "PE{role}: provider {} fabric {} domain {} caps {:#x}\n",
        info.provider(),
        info.fabric_name(),
        info.domain_name(),
        info.caps()
    ));

    let fabric = Fabric::new(&info)?;
    let domain = Domain::new(&fabric, &info)?;
    let av = Av::new(&domain, &AvAttr::new())?;
    let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let ep = domain.endpoint(&info, &av, &tx, &rx)?;

    // The atomic validity matrix the add stream relies on (forced
    // provider, so the positive check is deterministic).
    assert!(
        ep.atomic_valid::<i64>(libfabric_rs::AtomicOp::Add)? >= 1,
        "atomic(i64, Add) must be supported"
    );

    let my_name = ep.getname()?;
    let my_file = dir.join(format!("pe{role}.addr"));
    let peer_file = dir.join(format!("pe{}.addr", 1 - role));
    std::fs::write(&my_file, &my_name)
        .map_err(|e| Fail::Harness(format!("cannot write {my_file:?}: {e}")))?;
    let peer_name = bench::wait_for_file(&peer_file)?;
    let dest = av.insert(&peer_name)?;

    // PE0's target: TWO i64 cells — cell 0 is the verified sum, cell
    // 1 (offset 8) is the warmup scratch so discarded warmup adds
    // never land in the verified cell (u64 storage keeps the byte
    // image honest on both endiannesses; the cell value fits either
    // way).
    let target = [0u64; 2];
    let attr = MrAttr::new(
        MrAccess::READ | MrAccess::WRITE | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE,
    )
    .requested_key(0x1234);
    // SAFETY: `target` is 16 readable, 8-aligned bytes of the
    // original array (not a copy at another address).
    let target_as_bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(target.as_ptr() as *const u8, 16) };
    let mr = domain.mr_regattr(target_as_bytes, &attr)?;
    let key = mr.key();
    assert_eq!(key, 0x1234, "rxm (mr_mode 0) must honor requested_key");

    let mut op_ctx: u64 = 0x0;
    let op_ctx_ptr = &mut op_ctx as *mut u64 as *mut c_void;
    let mut io_ctx: u64 = 0x30;
    let io_ctx_ptr = &mut io_ctx as *mut u64 as *mut c_void;

    let mut final_cell: Option<i64> = None;
    let mut record: Option<RecordWire> = None;

    match role {
        0 => {
            // Publish the addressing pair, then wait for PE1's done.
            let wire = MrWire {
                base_vaddr: target.as_ptr() as u64,
                key,
            };
            // SAFETY: one live PE stack, dest names the peer.
            unsafe { bench::send_mr_wire(&ep, &tx, &rx, dest, T_KEY, wire)? };

            // The done message carries PE1's measured record: PE0 —
            // the verifying PE — is the result .txt's ONLY writer.
            let mut done_buf = [0u8; 80];
            // SAFETY: done_buf stays valid until the recv completion
            // is read (the trecv contract).
            unsafe {
                bench::post_retry(
                    "PE0 trecv(done)",
                    || ep.trecv(&mut done_buf, FI_ADDR_UNSPEC, T_DONE, 0, io_ctx_ptr),
                    &tx,
                    &rx,
                )?;
            }
            let entry = bench::poll_read(&rx, "PE0 RX: done recv completion")?;
            assert_eq!(entry.op_context, io_ctx_ptr, "done recv context");
            assert_eq!(entry.tag, T_DONE, "done recv tag");
            assert_eq!(entry.len, 80, "done record wire length");
            record = Some(RecordWire::from_bytes(&done_buf));

            // The done landing after ALL of PE1's adds (PE1 consumed
            // every window completion before posting it) is a
            // provider observation — rxm runs the atomics and the
            // tagged send through one ordered tcp msg_ep — not an
            // fi_info WAW promise (the hinted record's
            // max_order_waw_size is 0, the `rma_amo_ping` lesson).
            // The exact-sum assert below is what catches a mis-order.
            //
            // The MR CONTRACT read: peer-written memory, FFI clobber.
            // SAFETY: cell 0 of the 2-cell array, read as the i64 the
            // atomics target (same 8 bytes).
            let cell = unsafe { std::ptr::read_volatile(target.as_ptr() as *const i64) };
            final_cell = Some(cell);
        }
        1 => {
            let wire = unsafe { bench::recv_mr_wire(&ep, &tx, &rx, T_KEY) }?;
            assert_eq!(wire.key, 0x1234, "peer key");

            let addend = [ADDEND];
            let post_add = |off: u64| -> Result<(), Error> {
                // SAFETY: addend stays valid and untouched until the
                // window's completions are read (the fi_atomic
                // contract); mr_mode 0 → 0-based offset addressing.
                unsafe {
                    ep.atomic::<i64>(
                        &addend,
                        libfabric_rs::AtomicOp::Add,
                        dest,
                        off,
                        wire.key,
                        op_ctx_ptr,
                    )
                }
            };

            // Warmup: one window posted and completed, discarded —
            // into the SCRATCH cell (offset 8), so the discarded
            // adds cannot touch the verified sum.
            bench::stream_windows("fi_atomic warmup", WINDOW, WINDOW, &tx, &rx, |idx| {
                let _ = idx;
                post_add(8)
            })?;

            // Timed stream: posting + completion reads, only.
            let t0 = Instant::now();
            let samples = bench::stream_windows("fi_atomic", OPS, WINDOW, &tx, &rx, |idx| {
                let _ = idx;
                post_add(0)
            })?;
            let elapsed = t0.elapsed().as_secs_f64();

            let ops_us: Vec<f64> = samples.iter().map(|&(c, s)| c as f64 / s / 1.0e6).collect();
            let s = summarize(&ops_us);
            let agg = OPS as f64 / elapsed / 1.0e6;

            // Done exchange: PE1 ships its measured record; PE0
            // verifies the exact sum and prints the whole result
            // (one .txt writer — see the module docs).
            let done_buf = RecordWire {
                aggregate: agg,
                elapsed_s: elapsed,
                windows: s.n as u64,
                median: s.median,
                p10: s.p10,
                p25: s.p25,
                p75: s.p75,
                p90: s.p90,
                min: s.min,
                max: s.max,
            }
            .to_bytes();
            // SAFETY: done_buf stays valid until the send completion
            // is read (the tsend contract).
            unsafe {
                bench::post_retry(
                    "PE1 tsend(done)",
                    || ep.tsend(&done_buf, dest, T_DONE, io_ctx_ptr),
                    &tx,
                    &rx,
                )?;
            }
            let entry = bench::poll_read(&tx, "PE1 TX: done send completion")?;
            assert_eq!(entry.op_context, io_ctx_ptr, "done send context");
        }
        r => panic!("role must be 0 or 1, got {r}"),
    }

    // PE0 owns the result record: verify first, then print the whole
    // .txt from ONE process — no second stdout writer exists to
    // interleave with (the pre-fix race).
    if let (Some(cell), Some(rec)) = (final_cell, record) {
        assert_eq!(cell, OPS as i64, "target cell must equal exactly OPS adds");
        raw_stdout(&format!(
            "# lfrs-bench osu_atomic — provider {}, 2 PEs self-spawned, \
             1 warmup window, {OPS} adds (i64 FI_SUM +{ADDEND}) in {WINDOW}-post windows\n",
            provider()
        ));
        raw_stdout(&format!(
            "# target cell after {OPS} +{ADDEND} adds: {cell} — verified exact\n"
        ));
        raw_stdout(&format!(
            "# aggregate {} ops/us over {:.3} s; window-rate distribution over all {} windows\n",
            rec.aggregate, rec.elapsed_s, rec.windows
        ));
        raw_stdout(&format!(
            "# ops/us: median {:.3}  p10 {:.3}  p25 {:.3}  p75 {:.3}  p90 {:.3}  \
             min {:.3}  max {:.3}\n",
            rec.median, rec.p10, rec.p25, rec.p75, rec.p90, rec.min, rec.max
        ));
    }

    drop(ep);
    drop(mr);
    drop((tx, rx));
    drop(av);
    drop(domain);
    drop(fabric);
    Ok(())
}
