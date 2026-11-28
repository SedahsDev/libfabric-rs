// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `osu_latency`-style multi-process tagged ping-pong.
//!
//! The binary spawns two PEs of itself on the provider named by
//! `FI_PROVIDER` (default `tcp;ofi_rxm`). Per message size
//! (0/8/64/512/4096/65536 bytes): after warmup, PE0 runs 10 000
//! `tsend` → own TX completion → wait pong recv completion
//! round trips while PE1 mirrors (`trecv` → TX-completed `tsend`
//! back), so each rep is a full RTT through the provider. Reported
//! latency is RTT/2. Every rep's half-latency is a sample; the table
//! prints the median and the full p10/p25/p75/p90/min/max spread —
//! medians over all reps, no trimming. Under `FI_PROGRESS_MANUAL`
//! the busy-poll CQ reads that drive progress are part of the
//! measured time (see `BENCHES.md`).
//!
//! PE1 asserts every received payload's length and lead byte against
//! the per-size pattern, so the numbers describe real data movement.

use bench::{provider, raw_stderr, raw_stdout, spawn_pair, summarize, Fail};
use libfabric_rs::{Av, AvAttr, Cq, CqAttr, CqFormat, Domain, Fabric, FabricInfo, FI_ADDR_UNSPEC};
use std::os::raw::c_void;
use std::process::exit;
use std::time::Instant;

const ROLE_ENV: &str = "LFRS_BENCH_LAT_ROLE";
const DIR_ENV: &str = "LFRS_BENCH_LAT_DIR";

const T_PING: u64 = 0xB0;
const T_PONG: u64 = 0xB1;

/// Message sizes: OSU's small-message curve plus one 64 KiB point.
const SIZES: [usize; 6] = [0, 8, 64, 512, 4096, 65536];
/// Connection/pool warmup at 8 bytes, before any size is measured.
const WARMUP_GLOBAL: usize = 1000;
/// Per-size warmup, discarded.
const WARMUP_PER_SIZE: usize = 200;
/// Measured round trips per size.
const REPS: usize = 10_000;
/// Largest message, so one buffer serves every size.
const MAX_SIZE: usize = 65536;
/// Payload byte: nonzero so a zeroed buffer can never pass by
/// accident.
const PATTERN: u8 = 0xA5;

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

/// One PE. The object stack lives as locals (the `tagged_ping`
/// pattern): the objects borrow each other, so the drop order at the
/// end is exactly the borrow-checked chain.
fn pe_main(role: u32) -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    let list = FabricInfo::get()?;
    assert!(
        !list.is_empty(),
        "fi_getinfo returned nothing (FI_PROVIDER?)"
    );
    let info = list.first();
    raw_stderr(&format!(
        "PE{role}: provider {} fabric {} domain {}\n",
        info.provider(),
        info.fabric_name(),
        info.domain_name()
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

    // One buffer serves send and receive sides of every size; the
    // pattern byte is written once per size and asserted by PE1 on
    // every rep (lead byte + length), a cheap check that stays well
    // under the smallest measured RTT.
    let mut buf = vec![0u8; MAX_SIZE];
    let mut send_ctx: u64 = 0xC0DE;
    let mut recv_ctx: u64 = 0xFEED;
    let send_ctx_ptr = &mut send_ctx as *mut u64 as *mut c_void;
    let recv_ctx_ptr = &mut recv_ctx as *mut u64 as *mut c_void;

    // One strict round trip at `size`. The recv for the incoming leg
    // is posted BEFORE the outgoing leg is sent, so no message can
    // arrive unposted (strict alternation: at most one op in flight
    // in each direction at any moment).
    let round_trip = |buf: &mut [u8], size: usize| -> Result<(), Fail> {
        match role {
            0 => {
                // SAFETY: buf/recv_ctx/send_ctx stay valid and
                // untouched until the completions below read them
                // (the trecv/tsend contracts).
                unsafe {
                    bench::post_retry(
                        "PE0 trecv(pong)",
                        || ep.trecv(buf, FI_ADDR_UNSPEC, T_PONG, 0, recv_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                    bench::post_retry(
                        "PE0 tsend(ping)",
                        || ep.tsend(&buf[..size], dest, T_PING, send_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&tx, "PE0 TX: ping send completion")?;
                assert_eq!(entry.op_context, send_ctx_ptr, "send completion context");
                let entry = bench::poll_read(&rx, "PE0 RX: pong recv completion")?;
                assert_eq!(entry.op_context, recv_ctx_ptr, "recv completion context");
                assert_eq!(entry.len, size, "pong length");
            }
            1 => {
                // SAFETY: same contract as role 0.
                unsafe {
                    bench::post_retry(
                        "PE1 trecv(ping)",
                        || ep.trecv(buf, FI_ADDR_UNSPEC, T_PING, 0, recv_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&rx, "PE1 RX: ping recv completion")?;
                assert_eq!(entry.op_context, recv_ctx_ptr, "recv completion context");
                assert_eq!(entry.len, size, "ping length");
                if size > 0 {
                    assert_eq!(buf[0], PATTERN, "ping payload lead byte");
                }
                // SAFETY: same contract as role 0.
                unsafe {
                    bench::post_retry(
                        "PE1 tsend(pong)",
                        || ep.tsend(&buf[..size], dest, T_PONG, send_ctx_ptr),
                        &tx,
                        &rx,
                    )?;
                }
                let entry = bench::poll_read(&tx, "PE1 TX: pong send completion")?;
                assert_eq!(entry.op_context, send_ctx_ptr, "send completion context");
            }
            r => panic!("role must be 0 or 1, got {r}"),
        }
        Ok(())
    };

    // Global warmup at 8 bytes: connection setup, eager pools,
    // provider state — all outside every timed phase. The pattern is
    // in place first so PE1's per-rep lead-byte assert sees real
    // payload bytes from the very first warmup ping.
    for byte in buf.iter_mut().take(8) {
        *byte = PATTERN;
    }
    for _ in 0..WARMUP_GLOBAL {
        round_trip(&mut buf, 8)?;
    }

    if role == 0 {
        raw_stdout(&format!(
            "# lfrs-bench osu_latency — provider {}, 2 PEs self-spawned, \
             warmup {WARMUP_GLOBAL}x8B + {WARMUP_PER_SIZE}/size, {REPS} reps/size\n",
            provider()
        ));
        raw_stdout(
            "# latency = per-rep RTT / 2, us; distribution = percentiles by rank round((n-1)p/100) \
             over ALL reps\n",
        );
        raw_stdout(
            "# bytes      p10       p25       median    p75       p90       min       max\n",
        );
    }

    for &size in SIZES.iter() {
        for _ in 0..WARMUP_PER_SIZE {
            round_trip(&mut buf, size)?;
        }
        for byte in buf.iter_mut().take(size) {
            *byte = PATTERN;
        }

        if role == 0 {
            let mut samples: Vec<f64> = Vec::with_capacity(REPS);
            for _ in 0..REPS {
                let t0 = Instant::now();
                round_trip(&mut buf, size)?;
                let half_us = t0.elapsed().as_secs_f64() * 1.0e6 / 2.0;
                samples.push(half_us);
            }
            let s = summarize(&samples);
            raw_stdout(&format!(
                "{size:<12} {:<9.3} {:<9.3} {:<9.3} {:<9.3} {:<9.3} {:<9.3} {:.3}\n",
                s.p10, s.p25, s.median, s.p75, s.p90, s.min, s.max
            ));
        } else {
            for _ in 0..REPS {
                round_trip(&mut buf, size)?;
            }
        }
    }

    if role == 0 {
        raw_stdout("# PE1 asserted every payload's length and lead byte on every rep\n");
    }

    // Drop order = the borrow-checked chain.
    drop(ep);
    drop((tx, rx));
    drop(av);
    drop(domain);
    drop(fabric);
    Ok(())
}
