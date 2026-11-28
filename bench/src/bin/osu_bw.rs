// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `osu_bw`-style multi-process unidirectional RMA write stream.
//!
//! The binary spawns two PEs of itself on the provider named by
//! `FI_PROVIDER` (default `tcp;ofi_rxm`). PE1 registers the target
//! region and passes `(base_vaddr, key)` to PE0 by tagged message
//! (the `tests/rma_amo_ping.rs` wire pattern). Per message size
//! (4 KiB … 1 MiB): after a one-window warmup, PE0 streams
//! `fi_write`s into PE1's region in windows of posts followed by
//! window completion reads — the honest pipelined completion model
//! under `FI_PROGRESS_MANUAL`, no completion ever ignored. One
//! window-end flush/ack exchange per size ends the phase and orders
//! PE1's verification: PE1 checks every covered target byte against
//! the sender's pattern before PE0 proceeds, so the numbers describe
//! real data movement.
//!
//! Bandwidth = messages × size / timed stream (aggregate), plus the
//! per-window rate distribution over ALL windows (median + spread).
//! Messages per size: `64 MiB / size`, clamped to [100, 2000];
//! window: `512 KiB / size` outstanding posts, clamped to [1, 64].

use bench::{provider, raw_stderr, raw_stdout, spawn_pair, summarize, Fail, MrWire};
use libfabric_rs::{
    Av, AvAttr, Cq, CqAttr, CqFormat, Domain, Fabric, FabricInfo, MrAccess, MrAttr, FI_ADDR_UNSPEC,
};
use std::os::raw::c_void;
use std::process::exit;
use std::time::Instant;

const ROLE_ENV: &str = "LFRS_BENCH_BW_ROLE";
const DIR_ENV: &str = "LFRS_BENCH_BW_DIR";

const T_KEY: u64 = 0x5159; // "QY": PE1 -> PE0, the (vaddr, key) pair
const T_FLUSH: u64 = 0xF1; // PE0 -> PE1, "size stream done"
const T_ACK: u64 = 0xA0; // PE1 -> PE0, "verified, proceed"

/// Message sizes, 4 KiB to 1 MiB.
const SIZES: [usize; 9] = [
    4096, 8192, 16384, 32768, 65536, 131072, 262144, 524288, 1048576,
];
/// Roughly how many bytes each size should stream (clamped below).
const BYTES_BUDGET: u64 = 64 * 1024 * 1024;
const MIN_MSGS: u64 = 100;
const MAX_MSGS: u64 = 2000;
/// Outstanding bytes one window may hold.
const WINDOW_BYTES: u64 = 512 * 1024;
/// Writes rotate over this many size-slots of the target so the
/// verification covers a moving region, not one hot line.
const SLOTS: u64 = 4;

fn msg_count(size: u64) -> u64 {
    (BYTES_BUDGET / size).clamp(MIN_MSGS, MAX_MSGS)
}

fn window(size: u64) -> u64 {
    (WINDOW_BYTES / size).clamp(1, 64)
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

    // Caps-hinted enumeration (NOT the hintless query): hintless
    // `tcp;ofi_rxm` records lack FI_RMA/FI_ATOMICS, the hinted query
    // returns them (observed on 1.22.0, the `rma_amo_ping` lesson).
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

    let my_name = ep.getname()?;
    let my_file = dir.join(format!("pe{role}.addr"));
    let peer_file = dir.join(format!("pe{}.addr", 1 - role));
    std::fs::write(&my_file, &my_name)
        .map_err(|e| Fail::Harness(format!("cannot write {my_file:?}: {e}")))?;
    let peer_name = bench::wait_for_file(&peer_file)?;
    let dest = av.insert(&peer_name)?;

    // The target: SLOTS × largest message. PE1 registers it and
    // publishes the addressing pair; PE0 fills its own send buffer
    // with the pattern and streams writes into PE1's region.
    let target = vec![0u8; SLOTS as usize * SIZES[8]];
    let attr = MrAttr::new(
        MrAccess::READ | MrAccess::WRITE | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE,
    )
    .requested_key(0x1234);
    let mr = domain.mr_regattr(&target, &attr)?;
    let key = mr.key();
    assert_eq!(key, 0x1234, "rxm (mr_mode 0) must honor requested_key");
    let wire = MrWire {
        base_vaddr: target.as_ptr() as u64,
        key,
    };

    let mut op_ctx: u64 = 0x0;
    let op_ctx_ptr = &mut op_ctx as *mut u64 as *mut c_void;
    let mut io_ctx: u64 = 0x10;
    let io_ctx_ptr = &mut io_ctx as *mut u64 as *mut c_void;

    // Key exchange, both roles mirrored so either side may start
    // posting first. The send's completion is consumed before any
    // stream begins, so the key message is fully out. PE0 keeps the
    // EXCHANGED pair — its `fi_write`s address the PEER's region, and
    // the wire pair (not PE0's own registration) is what names that
    // region (the `rma_amo_ping` pattern; both sides request key
    // 0x1234 and assert it, so the recorded runs moved data either
    // way — the wire is the honest addressing source).
    // SAFETY: one live PE stack, dest names the peer (the send/recv
    // helper contracts).
    let peer_key = unsafe {
        if role == 0 {
            let peer_wire = bench::recv_mr_wire(&ep, &tx, &rx, T_KEY)?;
            assert_eq!(peer_wire.key, 0x1234, "peer key");
            peer_wire.key
        } else {
            // PE1 posts no writes in this bench (unidirectional): it
            // registers the target and hands the pair to PE0.
            bench::send_mr_wire(&ep, &tx, &rx, dest, T_KEY, wire)?;
            key
        }
    };

    let mut send_buf = vec![0u8; SIZES[8]];

    if role == 0 {
        raw_stdout(&format!(
            "# lfrs-bench osu_bw — provider {}, 2 PEs self-spawned, \
             1 warmup window, msgs = 64 MiB/size clamped to [{MIN_MSGS},{MAX_MSGS}], \
             window = 512 KiB/size clamped to [1,64], one flush/ack per size\n",
            provider()
        ));
        raw_stdout("# bytes     msgs   window MB/s(agg)   median    p10       p90\n");
    }

    for (si, &size) in SIZES.iter().enumerate() {
        let n = msg_count(size as u64);
        let w = window(size as u64);
        let pattern = 0xA0 | (si as u8 & 0x0F);
        // Warmup paints the bit-flipped pattern so the post-stream
        // byte check proves the TIMED writes (a dropped timed write
        // leaves `!pattern` or 0 in the slot and fails the check,
        // instead of hiding under warmup's own pattern — the
        // `osu_atomic` scratch-cell lesson, applied to the streams).
        for byte in send_buf.iter_mut() {
            *byte = !pattern;
        }

        match role {
            0 => {
                // Warmup: one window posted and completed, discarded —
                // connection setup, pools and provider state are
                // never inside a timed phase.
                bench::stream_windows("fi_write warmup", w, w, &tx, &rx, |idx| {
                    let offset = (idx % SLOTS) as usize * size;
                    // SAFETY: send_buf stays valid and untouched until
                    // the window's completions are read (the fi_write
                    // contract).
                    unsafe {
                        ep.write(&send_buf[..size], dest, offset as u64, peer_key, op_ctx_ptr)
                    }
                })?;

                // Repaint the sender's pattern, then time the stream.
                for byte in send_buf.iter_mut() {
                    *byte = pattern;
                }

                // Timed stream: posting + completion reads, only.
                let t0 = Instant::now();
                let samples = bench::stream_windows("fi_write", n, w, &tx, &rx, |idx| {
                    let offset = (idx % SLOTS) as usize * size;
                    // SAFETY: send_buf stays valid and untouched until
                    // the window's completions are read (the fi_write
                    // contract).
                    unsafe {
                        ep.write(&send_buf[..size], dest, offset as u64, peer_key, op_ctx_ptr)
                    }
                })?;
                let elapsed = t0.elapsed().as_secs_f64();
                // Window rates (MB/s) over ALL windows.
                let win_mb_s: Vec<f64> = samples
                    .iter()
                    .map(|&(c, s)| c as f64 * size as f64 / s / 1024.0 / 1024.0)
                    .collect();
                let s = summarize(&win_mb_s);
                let agg = n as f64 * size as f64 / elapsed / 1024.0 / 1024.0;

                // End the size: flush, then consume the ack before the
                // next size. The flush landing after every timed write
                // is a PROVIDER OBSERVATION — rxm runs the writes and
                // the tagged send through one ordered tcp msg_ep —
                // not an fi_info WAW promise (the hinted record's
                // max_order_waw_size is 0, the `rma_amo_ping` lesson);
                // PE1's byte check is what catches a mis-order.
                let mut ack_buf = [0u8; 8];
                // SAFETY: locals stay valid until their completions
                // are read (the trecv/tsend contracts).
                unsafe {
                    bench::post_retry(
                        "PE0 trecv(ack)",
                        || ep.trecv(&mut ack_buf, FI_ADDR_UNSPEC, T_ACK, 0, io_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                    bench::post_retry(
                        "PE0 tsend(flush)",
                        || ep.tsend(b"F", dest, T_FLUSH, io_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&rx, "PE0 RX: ack recv completion")?;
                assert_eq!(entry.op_context, io_ctx_ptr, "ack recv context");
                let entry = bench::poll_read(&tx, "PE0 TX: flush send completion")?;
                assert_eq!(entry.op_context, io_ctx_ptr, "flush send context");

                raw_stdout(&format!(
                    "{size:<10} {n:<6} {w:<6} {agg:<12.2} {median:<10.2} {p10:<10.2} {p90:<10.2}\n",
                    median = s.median,
                    p10 = s.p10,
                    p90 = s.p90,
                ));
            }
            _ => {
                // PE1: the flush recv is posted before the stream, so
                // it cannot miss; polling it IS this side's progress
                // engine (rendezvous write acks need the target to
                // run). Then: verify every covered byte, then ack.
                let mut flush_buf = [0u8; 8];
                // SAFETY: flush_buf stays valid until the recv
                // completion is read (the trecv contract).
                unsafe {
                    bench::post_retry(
                        "PE1 trecv(flush)",
                        || ep.trecv(&mut flush_buf, FI_ADDR_UNSPEC, T_FLUSH, 0, io_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&rx, "PE1 RX: flush recv completion")?;
                assert_eq!(entry.op_context, io_ctx_ptr, "flush recv context");

                let covered = SLOTS as usize * size;
                for i in 0..covered {
                    // SAFETY: `ptr` stays within the first `covered`
                    // readable bytes of `target` (i < covered) — the
                    // MR CONTRACT read (peer-written memory, FFI
                    // clobber, so read_volatile, not an ordinary read).
                    let ptr = unsafe { target.as_ptr().add(i) };
                    let got = unsafe { std::ptr::read_volatile(ptr) };
                    assert_eq!(got, pattern, "target byte {i} after {n} writes");
                }

                // SAFETY: ack_buf stays valid until the send
                // completion is read (the tsend contract).
                let ack_buf = *b"A";
                unsafe {
                    bench::post_retry(
                        "PE1 tsend(ack)",
                        || ep.tsend(&ack_buf, dest, T_ACK, io_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&tx, "PE1 TX: ack send completion")?;
                assert_eq!(entry.op_context, io_ctx_ptr, "ack send context");
            }
        }
    }

    if role == 0 {
        raw_stdout("# PE1 verified every covered target byte each size; PE0 consumed one completion per write\n");
    }

    drop(ep);
    drop(mr);
    drop((tx, rx));
    drop(av);
    drop(domain);
    drop(fabric);
    drop(target);
    drop(send_buf);
    Ok(())
}
