// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `osu_bibw`-style multi-process bidirectional RMA write stream.
//!
//! Both PEs register a target region and exchange `(vaddr, key)`
//! pairs (the `rma_amo_ping` wire pattern). Per message size
//! (64 KiB … 1 MiB): after a one-window warmup, BOTH sides
//! simultaneously stream `fi_write` windows into the PEER's region —
//! the same window/completion discipline as `osu_bw`, run
//! symmetrically. One flush/ack exchange ends the size (both sides
//! post the ack receive, then send their flush); the ack carries
//! PE1's elapsed nanoseconds so PE0 can report the pair's symmetry.
//! Both sides verify every covered byte of their own target before
//! acking, so the numbers describe real data movement in both
//! directions.
//!
//! Reported bandwidth is the combined 2 × messages × size / PE0's
//! timed stream (identical workload on both sides), plus the
//! per-window rate distribution over ALL windows.

use bench::{provider, raw_stderr, raw_stdout, spawn_pair, summarize, Fail, MrWire};
use libfabric_rs::{
    Av, AvAttr, Cq, CqAttr, CqFormat, Domain, Fabric, FabricInfo, MrAccess, MrAttr, FI_ADDR_UNSPEC,
};
use std::os::raw::c_void;
use std::process::exit;
use std::time::Instant;

const ROLE_ENV: &str = "LFRS_BENCH_BIBW_ROLE";
const DIR_ENV: &str = "LFRS_BENCH_BIBW_DIR";

const T_KEY: u64 = 0x5159; // both ways: the (vaddr, key) pair
const T_FLUSH: u64 = 0xF2; // both ways: "my size stream is done"
const T_ACK: u64 = 0xA1; // both ways: "verified your stream, proceed"

/// Message sizes. Bidirectional streams are memory-heavy on both
/// sides (send + target buffers), so this curve starts at 64 KiB.
const SIZES: [usize; 5] = [65536, 131072, 262144, 524288, 1048576];
const BYTES_BUDGET: u64 = 64 * 1024 * 1024;
const MIN_MSGS: u64 = 100;
const MAX_MSGS: u64 = 2000;
const WINDOW_BYTES: u64 = 512 * 1024;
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

    // My own target (what the PEER writes) and my send buffer (what I
    // write). Both roles are fully symmetric.
    let target = vec![0u8; SLOTS as usize * SIZES[4]];
    let attr = MrAttr::new(
        MrAccess::READ | MrAccess::WRITE | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE,
    )
    .requested_key(0x1234);
    let mr = domain.mr_regattr(&target, &attr)?;
    let key = mr.key();
    assert_eq!(key, 0x1234, "rxm (mr_mode 0) must honor requested_key");
    let my_wire = MrWire {
        base_vaddr: target.as_ptr() as u64,
        key,
    };

    // Key exchange: PE0 sends first then receives, PE1 receives then
    // sends — a symmetric recv-then-send from BOTH sides would
    // deadlock (each waits for a message the other will only post
    // after its own receive completes). The tagged send/recv helpers
    // consume their own completions before returning, so this
    // exchange is a clean two-message ping-pong either way round.
    // SAFETY: one live PE stack, dest names the peer.
    let peer_wire = if role == 0 {
        unsafe { bench::send_mr_wire(&ep, &tx, &rx, dest, T_KEY, my_wire)? };
        unsafe { bench::recv_mr_wire(&ep, &tx, &rx, T_KEY)? }
    } else {
        let w = unsafe { bench::recv_mr_wire(&ep, &tx, &rx, T_KEY)? };
        unsafe { bench::send_mr_wire(&ep, &tx, &rx, dest, T_KEY, my_wire)? };
        w
    };
    assert_eq!(peer_wire.key, 0x1234, "peer key");

    let mut op_ctx: u64 = 0x0;
    let op_ctx_ptr = &mut op_ctx as *mut u64 as *mut c_void;
    let mut io_ctx: u64 = 0x20;
    let io_ctx_ptr = &mut io_ctx as *mut u64 as *mut c_void;
    let peer_key = peer_wire.key;
    let mut send_buf = vec![0u8; SIZES[4]];

    if role == 0 {
        raw_stdout(&format!(
            "# lfrs-bench osu_bibw — provider {}, 2 PEs self-spawned symmetric, \
             1 warmup window, msgs = 64 MiB/size clamped to [{MIN_MSGS},{MAX_MSGS}], \
             window = 512 KiB/size clamped to [1,64], one flush/ack per size\n",
            provider()
        ));
        raw_stdout(
            "# bytes     msgs   window MB/s(agg 2x) median    p10       p90       peer(s)\n",
        );
    }

    for (si, &size) in SIZES.iter().enumerate() {
        let n = msg_count(size as u64);
        let w = window(size as u64);
        let pattern = 0xB0 | (si as u8 & 0x0F);
        // Warmup paints the bit-flipped pattern so the post-stream
        // byte check proves the TIMED peer writes (a dropped timed
        // write leaves `!pattern` or 0 in the slot and fails the
        // check, instead of hiding under warmup's own pattern — the
        // `osu_atomic` scratch-cell lesson, applied to the streams).
        for byte in send_buf.iter_mut() {
            *byte = !pattern;
        }

        // Warmup: one window posted and completed, discarded — into
        // the same slots, but painted `!pattern` so it cannot
        // satisfy the byte check on its own.
        bench::stream_windows("fi_write warmup", w, w, &tx, &rx, |idx| {
            let offset = (idx % SLOTS) as usize * size;
            // SAFETY: send_buf stays valid and untouched until the
            // window's completions are read (the fi_write contract).
            unsafe { ep.write(&send_buf[..size], dest, offset as u64, peer_key, op_ctx_ptr) }
        })?;

        // Repaint the sender's pattern, then time the stream.
        for byte in send_buf.iter_mut() {
            *byte = pattern;
        }

        // Timed stream: both sides post the identical window schedule.
        let t0 = Instant::now();
        let samples = bench::stream_windows("fi_write", n, w, &tx, &rx, |idx| {
            let offset = (idx % SLOTS) as usize * size;
            // SAFETY: send_buf stays valid and untouched until the
            // window's completions are read (the fi_write contract).
            unsafe { ep.write(&send_buf[..size], dest, offset as u64, peer_key, op_ctx_ptr) }
        })?;
        let elapsed = t0.elapsed().as_secs_f64();
        let win_mb_s: Vec<f64> = samples
            .iter()
            .map(|&(c, s)| c as f64 * size as f64 / s / 1024.0 / 1024.0)
            .collect();
        let s = summarize(&win_mb_s);

        // End the size (SYMMETRIC — no role split, so the sequence
        // must be wait-free for both sides at once):
        // 1. post the ack recv (before anything can ack me),
        // 2. send my flush — the peer may start verifying once it
        //    lands; its landing after MY writes is a PROVIDER
        //    OBSERVATION (rxm runs both through one ordered tcp
        //    msg_ep), not an fi_info WAW promise (the hinted record's
        //    max_order_waw_size is 0, the `rma_amo_ping` lesson); the
        //    byte check below is what catches a mis-order,
        // 3. post my flush recv, poll it, verify my target,
        // 4. send my ack — WITHOUT waiting for the peer's ack first
        //    (a symmetric wait-for-ack-before-ack deadlocks),
        // 5. then collect the peer's ack (its payload: the peer's
        //    elapsed ns) and my own send completion, in any order of
        //    arrival — the recv was already posted in step 1.
        let mut ack_buf = [0u8; 8];
        let mut flush_buf = [0u8; 8];
        let elapsed_ns = (elapsed * 1.0e9) as u64;
        let mut my_ack = [0u8; 8];
        my_ack.copy_from_slice(&elapsed_ns.to_le_bytes());
        // SAFETY: ack_buf/flush_buf/my_ack stay valid until their
        // completions are read below (the trecv/tsend contracts).
        unsafe {
            bench::post_retry(
                "trecv(peer ack)",
                || ep.trecv(&mut ack_buf, FI_ADDR_UNSPEC, T_ACK, 0, io_ctx_ptr),
                &tx,
                &rx,
            )?;
            bench::post_retry(
                "tsend(flush)",
                || ep.tsend(b"F2", dest, T_FLUSH, io_ctx_ptr),
                &tx,
                &rx,
            )?;
            bench::post_retry(
                "trecv(flush)",
                || ep.trecv(&mut flush_buf, FI_ADDR_UNSPEC, T_FLUSH, 0, io_ctx_ptr),
                &tx,
                &rx,
            )?;
        }

        // The peer's flush lands after ITS stream and before its ack
        // on this provider (the same ordered-msg_ep observation as
        // step 2) — assert the tags so a mis-order fails loudly, not
        // silently.
        let entry = bench::poll_read(&rx, "flush recv completion")?;
        assert_eq!(entry.op_context, io_ctx_ptr, "flush recv context");
        assert_eq!(entry.tag, T_FLUSH, "first recv must be the flush");

        let covered = SLOTS as usize * size;
        for i in 0..covered {
            // SAFETY: `ptr` stays within the first `covered` readable
            // bytes of `target` (i < covered) — the MR CONTRACT read
            // (peer-written memory, FFI clobber, so read_volatile).
            let ptr = unsafe { target.as_ptr().add(i) };
            let got = unsafe { std::ptr::read_volatile(ptr) };
            assert_eq!(got, pattern, "target byte {i} after {n} peer writes");
        }

        // Send my ack (carrying my elapsed ns). TWO send completions
        // are now outstanding on my TX CQ — the flush (posted before
        // my verification, step 2) and this ack. Both are consumed;
        // they surface in post order on this provider, and the
        // asserts below correlate by context, not by order.
        unsafe {
            bench::post_retry(
                "tsend(ack)",
                || ep.tsend(&my_ack, dest, T_ACK, io_ctx_ptr),
                &tx,
                &rx,
            )?;
        }
        let entry = bench::poll_read(&tx, "flush send completion")?;
        assert_eq!(entry.op_context, io_ctx_ptr, "flush send context");
        let entry = bench::poll_read(&tx, "ack send completion")?;
        assert_eq!(entry.op_context, io_ctx_ptr, "ack send context");

        // The peer's ack (it verified before acking) — its payload is
        // the peer's elapsed nanoseconds.
        let entry = bench::poll_read(&rx, "ack recv completion")?;
        assert_eq!(entry.op_context, io_ctx_ptr, "ack recv context");
        assert_eq!(entry.tag, T_ACK, "second recv must be the ack");

        if role == 0 {
            let peer_ns = u64::from_le_bytes(ack_buf);
            let agg = 2.0 * n as f64 * size as f64 / elapsed / 1024.0 / 1024.0;
            raw_stdout(&format!(
                "{size:<10} {n:<6} {w:<6} {agg:<12.2} {median:<10.2} {p10:<10.2} {p90:<10.2} {peer:<10.3}\n",
                median = s.median,
                p10 = s.p10,
                p90 = s.p90,
                peer = peer_ns as f64 / 1.0e9,
            ));
        }
    }

    if role == 0 {
        raw_stdout("# both PEs verified every covered target byte each size (4-slot rotation)\n");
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
