// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Multi-thread cost of the `SafeDomain` close gates (PR #18, gate
//! round 2). One process, one SAFE `tcp;ofi_rxm` domain, `T` threads,
//! a fixed wall time per cell; prints calls per second per thread and
//! ns per call. Uses only the public `SafeDomain` API, so the SAME
//! source builds against a crate without gates (the A side of an A/B)
//! and against one with them (the B side).
//!
//! Cells:
//!
//! - `cq-shared`: every thread loops `SafeCq::read_tagged` on ONE empty
//!   CQ (bound to one endpoint). The per-object gate's worst case:
//!   all threads share its cache line.
//! - `cq-private`: each thread loops `read_tagged` on its OWN CQ (its
//!   own endpoint), the PRIVATE-context shape. No shared gate.
//! - `post-private`: each thread posts 8-byte `inject_write`s to its own
//!   endpoint's registered region on its own endpoint (reading its own
//!   CQ on `-FI_EAGAIN`). The data path: the per-object design adds no
//!   gate here.
//! - `lock-shared` / `lock-private`: the bare primitive, no libfabric
//!   call: each thread takes and releases a read hold of one shared
//!   `RwLock<()>` / of its own.
//!
//! `--domain-lock` wraps every libfabric call of every cell in a READ
//! of one process-wide `RwLock<()>`: the cost model of the
//! domain-wide-lock alternative (design (a) in the PR), measured on the
//! same calls.
//!
//! Usage: `close_gate [--domain-lock] [--secs S] [--threads 1,2,4,8]`.
//! Not an OSU benchmark; it has no peer process.

use libfabric_rs::{
    AvAttr, CqAttr, CqFormat, Domain, Fabric, FabricInfo, Hints, MrAccess, MrAttr, SafeDomain,
    Threading,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Barrier, RwLock};
use std::time::{Duration, Instant};

static DOMAIN_LOCK: RwLock<()> = RwLock::new(());

fn guarded<R>(on: bool, f: impl FnOnce() -> R) -> R {
    if on {
        let _g = DOMAIN_LOCK.read().unwrap_or_else(|e| e.into_inner());
        f()
    } else {
        f()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cell {
    CqShared,
    CqPrivate,
    PostPrivate,
    LockShared,
    LockPrivate,
}

impl Cell {
    fn name(self) -> &'static str {
        match self {
            Cell::CqShared => "cq-shared",
            Cell::CqPrivate => "cq-private",
            Cell::PostPrivate => "post-private",
            Cell::LockShared => "lock-shared",
            Cell::LockPrivate => "lock-private",
        }
    }
}

const FI_EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

fn main() {
    let mut domain_lock = false;
    let mut secs = 1.0_f64;
    let mut threads: Vec<usize> = vec![1, 2, 4, 8];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--domain-lock" => domain_lock = true,
            "--secs" => secs = args.next().and_then(|s| s.parse().ok()).expect("--secs S"),
            "--threads" => {
                threads = args
                    .next()
                    .expect("--threads 1,2,4")
                    .split(',')
                    .map(|t| t.parse().expect("thread count"))
                    .collect()
            }
            other => panic!("unknown argument {other}"),
        }
    }
    let caps = (fi_sys::bindings::FI_MSG
        | fi_sys::bindings::FI_TAGGED
        | fi_sys::bindings::FI_RMA
        | fi_sys::bindings::FI_ATOMICS) as u64;
    let list = FabricInfo::get_with_hints(
        &Hints::new()
            .caps(caps)
            .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
            .provider("tcp;ofi_rxm")
            .threading(Threading::Safe),
    )
    .expect("tcp;ofi_rxm fi_getinfo");
    let info = list.first();
    let fabric = Fabric::new(&info).expect("fi_fabric");
    let safe = SafeDomain::new(Domain::new(&fabric, &info).expect("fi_domain")).expect("SAFE");
    let max_t = *threads.iter().max().expect("a thread count");
    let av = safe.av_open(&AvAttr::new()).expect("av");
    let cqs: Vec<_> = (0..max_t)
        .map(|_| safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("cq"))
        .collect();
    let eps: Vec<_> = cqs
        .iter()
        .map(|cq| safe.endpoint(&info, &av, cq, cq).expect("endpoint"))
        .collect();
    let addrs: Vec<_> = eps
        .iter()
        .map(|ep| av.insert(&ep.getname().expect("name")).expect("insert"))
        .collect();
    // One 4 KiB target region per thread, keys 0x100 + i.
    let targets: Vec<Vec<u64>> = (0..max_t).map(|_| vec![0u64; 512]).collect();
    let mrs: Vec<_> = targets
        .iter()
        .enumerate()
        .map(|(i, t)| {
            // SAFETY: each vector outlives its registration (dropped
            // after `mrs`, below) and is never resized; the provider
            // writes are read back by nobody.
            let bytes = unsafe { std::slice::from_raw_parts(t.as_ptr().cast::<u8>(), 4096) };
            safe.mr_regattr(
                bytes,
                &MrAttr::new(MrAccess::REMOTE_WRITE).requested_key(0x100 + i as u64),
            )
            .expect("mr")
        })
        .collect();
    let keys: Vec<u64> = mrs.iter().map(|m| m.key()).collect();
    println!(
        "# close_gate: tcp;ofi_rxm SAFE, {secs} s per cell, domain-lock emulation {}",
        if domain_lock { "ON" } else { "off" }
    );
    println!("# cell          T   Mcalls/s/thread   ns/call   (sum Mcalls/s)");
    let private_locks: Vec<RwLock<()>> = (0..max_t).map(|_| RwLock::new(())).collect();
    for cell in [
        Cell::CqShared,
        Cell::CqPrivate,
        Cell::PostPrivate,
        Cell::LockShared,
        Cell::LockPrivate,
    ] {
        for &t in &threads {
            let stop = AtomicBool::new(false);
            let start = Barrier::new(t + 1);
            let counts: Vec<AtomicU64> = (0..t).map(|_| AtomicU64::new(0)).collect();
            let elapsed = std::thread::scope(|s| {
                for i in 0..t {
                    let (stop, start, count) = (&stop, &start, &counts[i]);
                    let cq = if cell == Cell::CqShared {
                        &cqs[0]
                    } else {
                        &cqs[i]
                    };
                    let (ep, addr, key) = (&eps[i], addrs[i], keys[i]);
                    let lock = if cell == Cell::LockShared {
                        &DOMAIN_LOCK
                    } else {
                        &private_locks[i]
                    };
                    s.spawn(move || {
                        let payload = 7u64.to_ne_bytes();
                        let mut n = 0u64;
                        start.wait();
                        while !stop.load(Ordering::Relaxed) {
                            for _ in 0..64 {
                                match cell {
                                    Cell::LockShared | Cell::LockPrivate => {
                                        // The bare primitive: one shared
                                        // hold, no libfabric call.
                                        let g = lock.read().unwrap_or_else(|e| e.into_inner());
                                        std::hint::black_box(&g);
                                    }
                                    Cell::CqShared | Cell::CqPrivate => {
                                        let _ = guarded(domain_lock, || cq.read_tagged());
                                    }
                                    Cell::PostPrivate => {
                                        let off = (n % 512) * 8;
                                        match guarded(domain_lock, || {
                                            ep.inject_write(&payload, addr, off, key)
                                        }) {
                                            Ok(()) => {}
                                            Err(e) if e.0 == FI_EAGAIN => {
                                                let _ = guarded(domain_lock, || cq.read_tagged());
                                            }
                                            Err(e) => panic!("inject_write: {e}"),
                                        }
                                    }
                                }
                                n += 1;
                            }
                        }
                        count.store(n, Ordering::Relaxed);
                    });
                }
                start.wait();
                let t0 = Instant::now();
                std::thread::sleep(Duration::from_secs_f64(secs));
                stop.store(true, Ordering::Relaxed);
                t0.elapsed()
            });
            // Let the posts drain before the next cell.
            for cq in &cqs {
                for _ in 0..1000 {
                    let _ = cq.read_tagged();
                }
            }
            let per: Vec<f64> = counts
                .iter()
                .map(|c| c.load(Ordering::Relaxed) as f64 / elapsed.as_secs_f64())
                .collect();
            let sum: f64 = per.iter().sum();
            let mean = sum / t as f64;
            println!(
                "{:<14} {:>2}   {:>15.3}   {:>7.1}   ({:.3})",
                cell.name(),
                t,
                mean / 1e6,
                1e9 / mean,
                sum / 1e6
            );
        }
    }
    drop(mrs);
    drop(eps);
}
