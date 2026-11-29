// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Multi-process RMA + atomics: a REAL two-PE exchange — one-sided
//! operations only prove themselves against a peer that owns the
//! target memory.
//!
//! The test binary spawns two child processes of itself (the
//! tagged_ping pattern: no launcher — the charter is explicit that
//! this crate is standalone). Both PEs bootstrap the full stack on
//! `tcp;ofi_rxm` and exchange endpoint addresses through a temp-file
//! handshake. Then:
//!
//! - PE0 registers a 64-byte target region (`fi_mr_regattr`, full
//!   access set, requested_key 0x1234) and sends the peer the
//!   addressing pair `(base_vaddr, key)` by tagged message.
//! - PE1 drives every one-sided leg; PE0 checks its OWN memory after
//!   each leg and only then lets PE1 proceed.
//!
//! The legs, each a strict ping-pong (op → TX completion on PE1 →
//! tagged ack → PE0 checks its buffer → tagged go → next leg — the
//! first C probe run showed why the strictness is load-bearing: with a
//! one-way ack, PE1 ran ahead of PE0's checks and a later atomic had
//! already landed when PE0 read its buffer):
//!
//! 0. `fi_write` "RMA WRITE" (9 bytes) into the target at offset 0.
//! 1. `fi_inject_write` "INJECT" at offset 32, followed by a plain
//!    1-byte write at offset 63 whose TX completion is the ordering
//!    barrier (no completion exists for the inject; on THIS provider
//!    both ops go out the same tcp msg_ep, so a later op's completion
//!    implies the earlier eager inject was delivered — the fabtests
//!    pattern. NOTE: this is a provider-observation, not an fi_info
//!    WAW promise; the hinted record's max_order_waw_size is 0).
//! 2. `fi_read` the first 9 bytes back into PE1's buffer (the round
//!    trip) — PE1 asserts the fetched bytes.
//! 3. `fi_atomic` FI_ATOMIC_WRITE: i64 cell at offset 16 ← 100.
//! 4. `fi_fetch_atomic` FI_SUM: i64 += 5, fetched old value asserted
//!    on PE1 (100), new value asserted on PE0 (105).
//! 5. `fi_compare_atomic` FI_CSWAP i64: 105 → 999; old value asserted
//!    on PE1 (105), new on PE0 (999).
//! 6. `fi_compare_atomic` FI_CSWAP u64 at offset 24: 0 → 0xC0FFEE
//!    (the u64 datatype leg).
//! 7. `fi_compare_atomic` FI_CSWAP i64 with a MISMATCHED compare
//!    (≠ 999): no swap, PE1 asserts the returned old value (999), PE0
//!    asserts the cell is untouched.
//! 8. `fi_fetch_atomic` FI_ATOMIC_READ u64: value fetched (0xC0FFEE),
//!    cell untouched — the atomic-read-as-RMA leg.
//!
//! 9..21. The surfaced-op growth legs (every new enum member and both
//!    new 32-bit datatypes exercised at least once per family where
//!    wrapped, value-asserted on BOTH sides): MIN/MAX on atomic and
//!    fetch i64 (legs 9–12), the fetch-family swap WRITE i64 (leg 13),
//!    BOR/BAND/BXOR on u64 (legs 14–16), and the 32-bit legs MIN/MAX
//!    i32 (legs 17–18) plus BOR/BAND/BXOR u32 (legs 19–21). Operand
//!    semantics per fi_atomic.3: every op is `cell OP operand`; the
//!    bitwise ops are commutative, so the asserts pin VALUES, never
//!    operand order.
//!
//! Addressing honesty (fi_mr.3): tcp;ofi_rxm 1.22.0 reports mr_mode 0
//! — no FI_MR_VIRT_ADDR, no FI_MR_PROV_KEY — so the peer addresses the
//! region as 0-based offset + key, and PE0's requested_key IS the key
//! the test asserts. The wire message also carries the target's base
//! virtual address, which is the value a FI_MR_VIRT_ADDR provider
//! would need instead of the offset; under this provider it travels
//! for documentation, and a future provider with FI_MR_VIRT_ADDR would
//! make the offset-addressed legs fail loudly rather than silently
//! corrupt. `fi_mr_desc` is deliberately NOT in the wire message: the
//! descriptor is meaningful only inside the registering domain — the
//! remote peer never uses it (fi_rma.3).

use libfabric_rs::{
    AtomicElem, AtomicOp, Av, AvAttr, CompareAtomicOp, Cq, CqAttr, CqFormat, Domain, Ep, Error,
    Fabric, FabricInfo, FetchAtomicOp, MrAccess, MrAttr, TaggedEntry, FI_ADDR_UNSPEC,
};
use std::fmt;
use std::io::Write;
use std::os::raw::c_void;
use std::path::Path;
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

/// Write straight to the real stdout/stderr file descriptors, bypassing
/// libtest's output capture (the tagged_ping pattern: a PE hard-exits
/// with `process::exit`, and the harness never dumps captured output
/// for a test that ended that way).
fn raw_stdout(s: &str) {
    let _ = std::io::stdout().write_all(s.as_bytes());
}

fn raw_stderr(s: &str) {
    let _ = std::io::stderr().write_all(s.as_bytes());
}

/// The PE's error type: either a real libfabric error or a harness
/// failure (spawn/fs/timeout) that has no fi_errno.
enum Fail {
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

const ROLE_ENV: &str = "LFRS_RMA_AMO_ROLE";
const DIR_ENV: &str = "LFRS_RMA_AMO_DIR";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

const T_KEY: u64 = 0x5159; // "QY": the (vaddr, key) pair PE0 → PE1
const T_ACK: u64 = 0x4143; // "AC": PE1 → PE0, "leg done"
const T_GO: u64 = 0x474F; // "GO": PE0 → PE1, "check passed, proceed"

/// The addressing pair a remote peer needs, as exchanged over tagged
/// messaging. `base_vaddr` is the target's virtual address (what a
/// FI_MR_VIRT_ADDR provider addresses); `key` is the fi_mr_key. Under
/// tcp;ofi_rxm (mr_mode 0, no FI_MR_VIRT_ADDR) the legs below address
/// the region as 0-based offset + key — see the module docs.
#[repr(C)]
struct MrWire {
    base_vaddr: u64,
    key: u64,
}

#[test]
fn rma_amo_two_pes() {
    match std::env::var(ROLE_ENV) {
        Ok(role) => {
            // Child process: run the PE role and hard-exit.
            run_pe(role.parse().expect("PE role must be 0 or 1"));
        }
        Err(_) => run_parent(),
    }
}

fn run_parent() {
    let dir = std::env::temp_dir().join(format!("lfrs-rma-amo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("cannot create handshake dir");
    let exe = std::env::current_exe().expect("cannot find own test binary");

    // Spawn BOTH PEs before waiting on either (they handshake with each
    // other), forcing the tcp;ofi_rxm provider for determinism — the
    // addressing model this test asserts (offset-based remote_addr,
    // requested_key honored) is this provider's mr_mode 0 contract.
    let mut handles = Vec::new();
    for role in 0..=1u32 {
        handles.push((role, {
            Command::new(&exe)
                .env(ROLE_ENV, role.to_string())
                .env(DIR_ENV, &dir)
                .env("FI_PROVIDER", "tcp;ofi_rxm")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("cannot spawn PE child")
        }));
    }
    let outputs: Vec<_> = handles
        .into_iter()
        .map(|(role, child)| {
            let out = child.wait_with_output().expect("waiting for PE child");
            (role, out)
        })
        .collect();
    let _ = std::fs::remove_dir_all(&dir);

    for (role, out) in outputs {
        let ok_marker = format!("PE{role} OK\n");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.trim().is_empty() {
            eprintln!("PE{role} stderr:\n{stderr}");
        }
        assert!(
            out.status.success(),
            "PE{role} failed with {}: stdout={stdout:?} stderr={stderr:?}",
            out.status
        );
        assert!(
            stdout.contains(&ok_marker),
            "PE{role} exited 0 but did not report {ok_marker:?}: {stdout:?}"
        );
    }
    eprintln!("both PEs completed the RMA + atomics exchange");
}

fn run_pe(role: u32) -> ! {
    match pe_main(role) {
        Ok(()) => {
            raw_stdout(&format!("PE{role} OK\n"));
            exit(0);
        }
        Err(e) => {
            raw_stderr(&format!("PE{role} FAILED: {e}\n"));
            exit(1);
        }
    }
}

/// A volatile byte-image snapshot of the target buffer (assertions
/// compare against it; addressing in the legs goes through
/// `target.as_ptr()`, not through this snapshot).
fn target_bytes(target: &[u64; 8]) -> Vec<u8> {
    // The peer writes this memory through the provider's DMA — invisible
    // to Rust's abstract machine — so every read here is a read_volatile
    // FFI clobber (per the Mr CONTRACT in src/mr.rs), not an ordinary
    // read of an immutable local. Reading the raw byte image (not a
    // to_le_bytes rebuild) is correct on BOTH endiannesses.
    let mut out = vec![0u8; 64];
    for (i, slot) in out.iter_mut().enumerate() {
        // SAFETY: `byte` stays within target's 64 readable bytes (i < 64).
        let byte = unsafe { target.as_ptr().cast::<u8>().add(i) };
        *slot = unsafe { std::ptr::read_volatile(byte) };
    }
    out
}

/// The u64 cell at `idx` of the target, read the same volatile way as
/// `tb_i64` — peer-written memory, FFI-clobber reads only.
fn tb_u64(target: &[u64; 8], idx: usize) -> u64 {
    unsafe { std::ptr::read_volatile(&target[idx]) }
}

/// One PE. The whole object stack lives in this function as locals
/// (the tagged_ping pattern): the objects borrow each other, so the
/// drop order at the end is exactly the borrow-checked chain.
fn pe_main(role: u32) -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    // Caps-hinted enumeration (NOT the hintless query): hintless
    // tcp;ofi_rxm records lack FI_ATOMICS, while the hinted query
    // returns records advertising FI_RMA|FI_ATOMICS — probed on
    // 1.22.0 (0x…13f0e hintless vs 0x…13f1e hinted). The endpoint the
    // legs post RMA/atomic ops on is built from THIS record.
    let list = FabricInfo::get_with_caps(
        (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64
            | (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64,
    )?;
    assert!(
        !list.is_empty(),
        "caps-hinted fi_getinfo returned nothing (FI_PROVIDER?)"
    );
    let info = list.first();
    // The record must advertise the caps the one-sided legs need —
    // assert it so a provider change fails loudly here, not as a
    // segfault inside an ops-table dispatch.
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

    // Handshake: publish my endpoint address, wait for the peer's.
    let my_name = ep.getname()?;
    let my_file = dir.join(format!("pe{role}.addr"));
    let peer_file = dir.join(format!("pe{}.addr", 1 - role));
    std::fs::write(&my_file, &my_name)
        .map_err(|e| Fail::Harness(format!("cannot write {my_file:?}: {e}")))?;
    let peer_name = wait_for_file(&peer_file)?;
    let dest = av.insert(&peer_name)?;
    raw_stderr(&format!("PE{role}: peer fi_addr {dest:#x}\n"));

    // The validity matrix this test's legs rely on (forced provider,
    // so the positive checks are deterministic — observed on 1.22.0
    // tcp;ofi_rxm by probing the same ep in C first,
    // probes/atomic_ops_probe.c): the pre-existing pairs
    // (atomic i64 Write; fetch i64 Add; fetch u64 Read;
    // compare i64/u64 CSWAP) plus the growth pairs legs 9–21 post —
    // Min/Max/Write on both data families and Bor/Band/Bxor on both
    // widths, all four datatypes. The cross-family pairs (e.g. CSWAP
    // in the fetch family) are unrepresentable in the typed enum
    // surface — that is the type-checking working, not an omission.
    assert!(ep.atomic_valid::<i64>(AtomicOp::Write)? >= 1);
    assert!(ep.atomic_valid::<i64>(AtomicOp::Add)? >= 1);
    assert!(ep.fetch_atomic_valid::<i64>(FetchAtomicOp::Add)? >= 1);
    assert!(ep.fetch_atomic_valid::<u64>(FetchAtomicOp::Read)? >= 1);
    assert!(ep.compare_atomic_valid::<i64>(CompareAtomicOp::Cswap)? >= 1);
    assert!(ep.compare_atomic_valid::<u64>(CompareAtomicOp::Cswap)? >= 1);
    // The growth pairs, every (datatype, op) leg 9–21 posts:
    for op in [
        AtomicOp::Min,
        AtomicOp::Max,
        AtomicOp::Bor,
        AtomicOp::Band,
        AtomicOp::Bxor,
    ] {
        assert!(ep.atomic_valid::<i64>(op)? >= 1, "atomic i64 {op:?}");
        assert!(ep.atomic_valid::<u64>(op)? >= 1, "atomic u64 {op:?}");
        assert!(ep.atomic_valid::<i32>(op)? >= 1, "atomic i32 {op:?}");
        assert!(ep.atomic_valid::<u32>(op)? >= 1, "atomic u32 {op:?}");
    }
    for op in [
        FetchAtomicOp::Write,
        FetchAtomicOp::Min,
        FetchAtomicOp::Max,
        FetchAtomicOp::Bor,
        FetchAtomicOp::Band,
        FetchAtomicOp::Bxor,
    ] {
        assert!(ep.fetch_atomic_valid::<i64>(op)? >= 1, "fetch i64 {op:?}");
        assert!(ep.fetch_atomic_valid::<u64>(op)? >= 1, "fetch u64 {op:?}");
        assert!(ep.fetch_atomic_valid::<i32>(op)? >= 1, "fetch i32 {op:?}");
        assert!(ep.fetch_atomic_valid::<u32>(op)? >= 1, "fetch u32 {op:?}");
    }
    assert!(ep.compare_atomic_valid::<i32>(CompareAtomicOp::Cswap)? >= 1);
    assert!(ep.compare_atomic_valid::<u32>(CompareAtomicOp::Cswap)? >= 1);

    // The one-op-at-a-time data-op context: both PEs post at most one
    // operation at a time and correlate it by this pointer.
    let mut op_ctx: u64 = 0x0;
    let op_ctx_ptr = &mut op_ctx as *mut u64 as *mut c_void;

    match role {
        0 => {
            // PE0's ack/go channels: plain locals (one op in flight at
            // a time on this PE).
            let mut ack_buf = [0u8; 8];
            let go_buf = [0u8; 8];
            let mut ack_ctx: u64 = 0xA;
            let mut go_ctx: u64 = 0x6;
            let ack_ctx_ptr = &mut ack_ctx as *mut u64 as *mut c_void;
            let go_ctx_ptr = &mut go_ctx as *mut u64 as *mut c_void;
            let mut key_wire = [0u8; 16];
            // The target: 64 registered bytes, 8-aligned so the i64
            // cell at offset 16 and the u64 cells at 24/32 are aligned.
            let target = [0u64; 8];
            // Full access set (fabtests' ft_reg_mr shape): the remote
            // rights the legs need (REMOTE_READ for the read/fetch
            // legs, REMOTE_WRITE for write/inject/atomics) plus the
            // local rights PE0 itself uses to check the buffer.
            let attr = MrAttr::new(
                MrAccess::READ | MrAccess::WRITE | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE,
            )
            .requested_key(0x1234);
            // The MR must cover the ORIGINAL target array (not a
            // read_volatile snapshot — that would be a heap copy at a
            // different address). Borrow the array's own bytes.
            // SAFETY: [u64; 8] is 64 readable, 8-aligned bytes of
            // `target`, borrowed for `target`'s lifetime.
            let target_as_bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(target.as_ptr() as *const u8, 64) };
            let mr = domain.mr_regattr(target_as_bytes, &attr)?;
            let key = mr.key();
            // mr_mode 0 (no FI_MR_PROV_KEY): the requested key is THE
            // key. A provider with FI_MR_PROV_KEY would assign its own
            // and this assert would fail loudly — which is exactly
            // what the honest-docs discipline wants: the test asserts
            // the provider contract it relies on, not a lucky value.
            assert_eq!(key, 0x1234, "rxm (mr_mode 0) must honor requested_key");
            raw_stderr(&format!(
                "PE0: target vaddr={:#x} key={key:#x} desc={:?}\n",
                target.as_ptr() as usize,
                mr.desc()
            ));

            // Publish the addressing pair. PE1 posts its receive
            // first (its side runs the same sequence below/above).
            let wire = MrWire {
                base_vaddr: target.as_ptr() as u64,
                key,
            };
            // SAFETY: key_wire is this function's local; it stays
            // valid until the send completion is read (the tsend
            // contract).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &wire as *const MrWire as *const u8,
                    key_wire.as_mut_ptr(),
                    16,
                )
            };
            unsafe {
                post_retry(
                    "PE0 tsend(key)",
                    || ep.tsend(&key_wire, dest, T_KEY, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            let entry = poll_read(&tx, "PE0 TX: key send completion")?;
            assert_eq!(entry.op_context, op_ctx_ptr, "key send completion context");

            // Leg loop: wait ack → check own memory → send go. The
            // ack recv for leg N is posted BEFORE the go for leg N-1
            // is sent, so no ack can arrive unposted (and the strict
            // ping-pong means no op lands while a check runs).
            for leg in 0..22u32 {
                // SAFETY: ack_buf/ack_ctx stay valid until the recv
                // completion is read (the trecv contract); posted
                // fresh each leg.
                unsafe {
                    post_retry(
                        "PE0 trecv(ack)",
                        || ep.trecv(&mut ack_buf, FI_ADDR_UNSPEC, T_ACK, 0, ack_ctx_ptr),
                        &tx,
                        &rx,
                    )?
                };
                let entry = poll_read(&rx, &format!("PE{leg} ack recv completion"))?;
                assert_eq!(entry.op_context, ack_ctx_ptr, "ack recv context");
                check_leg(leg, &target);
                // SAFETY: go_buf/go_ctx stay valid until the send
                // completion is read (the tsend contract).
                unsafe {
                    post_retry(
                        "PE0 tsend(go)",
                        || ep.tsend(&go_buf[..1], dest, T_GO, go_ctx_ptr),
                        &tx,
                        &rx,
                    )?
                };
                let entry = poll_read(&tx, "PE0 TX: go send completion")?;
                assert_eq!(entry.op_context, go_ctx_ptr, "go send completion context");
            }
            raw_stderr("PE0: all legs checked, target memory holds the final values\n");
        }
        1 => {
            // The addressing-pair receive buffer and the leg-tail
            // channels.
            let mut key_wire = [0u8; 16];
            let mut leg_io = LegIo {
                dest,
                ack_buf: [0u8; 8],
                go_buf: [0u8; 8],
                ack_ctx: 0xA,
                go_ctx: 0x6,
            };
            // Receive the addressing pair, then drive the legs.
            // SAFETY: key_wire stays valid until the recv completion
            // is read (the trecv contract).
            unsafe {
                post_retry(
                    "PE1 trecv(key)",
                    || ep.trecv(&mut key_wire, FI_ADDR_UNSPEC, T_KEY, 0, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            let entry = poll_read(&rx, "PE1 RX: key recv completion")?;
            assert_eq!(entry.op_context, op_ctx_ptr, "key recv completion context");
            // SAFETY: key_wire is 16 readable bytes copied out of the
            // recv; reading the MrWire back is the sender's format.
            let wire = unsafe { std::ptr::read_unaligned(key_wire.as_ptr() as *const MrWire) };
            let key = wire.key;
            raw_stderr(&format!(
                "PE1: peer key={key:#x} base_vaddr={:#x} (offset addressing per mr_mode 0)\n",
                wire.base_vaddr
            ));

            // Leg 0: fi_write 9 bytes at offset 0.
            let send_buf = *b"RMA WRITE";
            // SAFETY: send_buf stays valid until the completion below
            // is read (the fi_write contract: local buffer read lazily).
            unsafe {
                post_retry(
                    "PE1 fi_write",
                    || ep.write(&send_buf, dest, 0, key, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: write completion")?;
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 1: inject_write at offset 32 (no completion by
            // design), then a plain 1-byte write at offset 63 whose
            // TX completion is the ordering barrier — on THIS provider
            // both ops share one ordered tcp msg_ep, so a later op's
            // completion implies the earlier eager inject was
            // delivered (the fabtests pattern; provider observation,
            // not an fi_info WAW promise — hinted record has
            // max_order_waw_size 0).
            let inject_buf = *b"INJECT";
            let bang = *b"!";
            ep.inject_write(&inject_buf, dest, 32, key)?;
            // SAFETY: bang stays valid until the completion below is
            // read (the fi_write contract).
            unsafe {
                post_retry(
                    "PE1 fi_write(barrier)",
                    || ep.write(&bang, dest, 63, key, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: barrier write completion")?;
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 2: fi_read 9 bytes from offset 0 back here — the
            // round trip. SAFETY: read_buf stays valid until the
            // completion below is read (the fi_read contract: the
            // provider writes into it lazily).
            let mut read_buf = [0u8; 9];
            unsafe {
                post_retry(
                    "PE1 fi_read",
                    || ep.read(&mut read_buf, dest, 0, key, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: read completion")?;
            assert_eq!(&read_buf, b"RMA WRITE", "fi_read fetched the leg-0 bytes");
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 3: fi_atomic write i64 100 at offset 16.
            let hundred = [100i64];
            // SAFETY: hundred stays valid until the completion below
            // is read (the fi_atomic contract).
            unsafe {
                post_retry(
                    "PE1 fi_atomic(write)",
                    || ep.atomic::<i64>(&hundred, AtomicOp::Write, dest, 16, key, op_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: atomic write completion")?;
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 4: fetch_atomic add i64 +5; the fetched old value
            // lands in result only after the completion is read.
            let five = [5i64];
            let mut result = [0i64; 1];
            // SAFETY: five and result stay valid until the completion
            // below is read (the fi_fetch_atomic contract: both
            // buffers are touched lazily).
            unsafe {
                post_retry(
                    "PE1 fi_fetch_atomic(add)",
                    || {
                        ep.fetch_atomic::<i64>(
                            &five,
                            &mut result,
                            FetchAtomicOp::Add,
                            dest,
                            16,
                            key,
                            op_ctx_ptr,
                        )
                    },
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: fetch add completion")?;
            assert_eq!(result[0], 100, "fetch must return the pre-op value");
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 5: compare_atomic cswap i64 105 → 999.
            let nine_hundred_nine = [999i64];
            let cmp105 = [105i64];
            let mut swap_result = [0i64; 1];
            // SAFETY: all three buffers stay valid until the
            // completion below is read (the fi_compare_atomic
            // contract).
            unsafe {
                post_retry(
                    "PE1 fi_compare_atomic(cswap i64)",
                    || {
                        ep.compare_atomic::<i64>(
                            &nine_hundred_nine,
                            &cmp105,
                            &mut swap_result,
                            CompareAtomicOp::Cswap,
                            dest,
                            16,
                            key,
                            op_ctx_ptr,
                        )
                    },
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: cswap i64 completion")?;
            assert_eq!(swap_result[0], 105, "cswap must return the pre-op value");
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 6: compare_atomic cswap u64 at offset 24: 0 → 0xC0FFEE.
            let coffee = [0xC0FFEEu64];
            let cmp0 = [0u64];
            let mut u_result = [0u64; 1];
            // SAFETY: as leg 5, on the u64 datatype.
            unsafe {
                post_retry(
                    "PE1 fi_compare_atomic(cswap u64)",
                    || {
                        ep.compare_atomic::<u64>(
                            &coffee,
                            &cmp0,
                            &mut u_result,
                            CompareAtomicOp::Cswap,
                            dest,
                            24,
                            key,
                            op_ctx_ptr,
                        )
                    },
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: cswap u64 completion")?;
            assert_eq!(u_result[0], 0, "cswap u64 must return the pre-op value");
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 7: cswap with a MISMATCHED compare (12345 ≠ 999):
            // no swap, the old value still comes back.
            let dead = [0xDEADi64];
            let cmp_wrong = [12345i64];
            let mut miss_result = [0i64; 1];
            // SAFETY: as leg 5.
            unsafe {
                post_retry(
                    "PE1 fi_compare_atomic(cswap mismatch)",
                    || {
                        ep.compare_atomic::<i64>(
                            &dead,
                            &cmp_wrong,
                            &mut miss_result,
                            CompareAtomicOp::Cswap,
                            dest,
                            16,
                            key,
                            op_ctx_ptr,
                        )
                    },
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: cswap mismatch completion")?;
            assert_eq!(
                miss_result[0], 999,
                "failed cswap must still return the pre-op value"
            );
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Leg 8 (last): fetch_atomic ATOMIC_READ u64 at offset 24 —
            // fetch without modification.
            let dummy = [0u64];
            let mut read_result = [0u64; 1];
            // SAFETY: dummy and read_result stay valid until the
            // completion below is read (the fi_fetch_atomic
            // contract).
            unsafe {
                post_retry(
                    "PE1 fi_fetch_atomic(read)",
                    || {
                        ep.fetch_atomic::<u64>(
                            &dummy,
                            &mut read_result,
                            FetchAtomicOp::Read,
                            dest,
                            24,
                            key,
                            op_ctx_ptr,
                        )
                    },
                    &tx,
                    &rx,
                )?
            };
            assert_op_completion(&tx, op_ctx_ptr, "PE1 TX: fetch read completion")?;
            assert_eq!(read_result[0], 0xC0FFEE, "atomic read fetches the value");
            // Final leg-8 tail: the same ack/go exchange as every leg.
            leg_io.ack_and_wait_go(&ep, &tx, &rx)?;

            // Legs 9–21: the surfaced-op growth (new enum members and
            // the 32-bit AtomicElem types). Every op is
            // `cell OP operand` per fi_atomic.3; the fetched old
            // value is asserted HERE, the new cell value by PE0's
            // check_leg after the ack. The legs choose operands so a
            // no-op or a wrong op would fail the value assert (the
            // bitwise ops are commutative — only the VALUE is
            // pinned, never an operand order).

            // Leg 9: atomic MIN i64 @16 — cell 999, operand 500 → 500.
            atomic_leg(
                "PE1 fi_atomic(min i64)",
                500i64,
                AtomicOp::Min,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                16,
                key,
                op_ctx_ptr,
            )?;

            // Leg 10: fetch MAX i64 @16 — cell 500, operand 900 → 900;
            // the fetched old value is the 500 leg 9 left.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(max i64)",
                900i64,
                FetchAtomicOp::Max,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                16,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 500, "fetch max must return the pre-op value");

            // Leg 11: atomic MAX i64 @16 — cell 900, operand 950 → 950.
            atomic_leg(
                "PE1 fi_atomic(max i64)",
                950i64,
                AtomicOp::Max,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                16,
                key,
                op_ctx_ptr,
            )?;

            // Leg 12: fetch MIN i64 @16 — cell 950, operand 901 → 901.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(min i64)",
                901i64,
                FetchAtomicOp::Min,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                16,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 950, "fetch min must return the pre-op value");

            // Leg 13: fetch WRITE i64 @16 — the swap: cell ← 0x1234,
            // old 901 fetched back.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(write i64)",
                0x1234i64,
                FetchAtomicOp::Write,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                16,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 901, "fetch write must return the pre-op value");

            // Leg 14: atomic BOR u64 @24 — cell 0xC0FFEE, operand
            // 0x0F → 0xC0FFEE | 0x0F = 0xC0FFEF.
            atomic_leg(
                "PE1 fi_atomic(bor u64)",
                0x0000000Fu64,
                AtomicOp::Bor,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                24,
                key,
                op_ctx_ptr,
            )?;

            // Leg 15: fetch BAND u64 @24 — cell 0xC0FFEF, operand
            // 0xFFFF00FF → 0xC0FFEF & 0xFFFF00FF = 0xC000EF.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(band u64)",
                0xFFFF00FFu64,
                FetchAtomicOp::Band,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                24,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 0xC0FFEF, "fetch band must return the pre-op value");

            // Leg 16: atomic BXOR u64 @24 — cell 0xC000EF, operand
            // 0x000F000F → 0xC000EF ^ 0x000F000F = 0xCF00E0.
            atomic_leg(
                "PE1 fi_atomic(bxor u64)",
                0x000F000Fu64,
                AtomicOp::Bxor,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                24,
                key,
                op_ctx_ptr,
            )?;

            // Leg 17: atomic MIN i32 @40 — cell 0, operand -5 → -5
            // (the first 32-bit datatype leg; the cell is the low
            // half of u64 slot 5).
            atomic_leg(
                "PE1 fi_atomic(min i32)",
                -5i32,
                AtomicOp::Min,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                40,
                key,
                op_ctx_ptr,
            )?;

            // Leg 18: fetch MAX i32 @44 — cell 0 (the high half of
            // slot 5), operand 3 → 3, old 0 fetched.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(max i32)",
                3i32,
                FetchAtomicOp::Max,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                44,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 0, "fetch max i32 must return the pre-op value");

            // Leg 19: fetch BOR u32 @48 — cell 0 (low half of slot 6),
            // operand 0x55 → 0x55, old 0 fetched.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(bor u32)",
                0x55u32,
                FetchAtomicOp::Bor,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                48,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 0, "fetch bor u32 must return the pre-op value");

            // Leg 20: atomic BAND u32 @48 — cell 0x55, operand
            // 0x0F0F → 0x55 & 0x0F0F = 0x05.
            atomic_leg(
                "PE1 fi_atomic(band u32)",
                0x0F0Fu32,
                AtomicOp::Band,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                48,
                key,
                op_ctx_ptr,
            )?;

            // Leg 21 (last): fetch BXOR u32 @52 — cell 0 (the high
            // half of slot 6), operand 0x1234 → 0x1234, old 0 fetched.
            let old = fetch_leg(
                "PE1 fi_fetch_atomic(bxor u32)",
                0x1234u32,
                FetchAtomicOp::Bxor,
                &ep,
                &tx,
                &rx,
                &mut leg_io,
                52,
                key,
                op_ctx_ptr,
            )?;
            assert_eq!(old, 0, "fetch bxor u32 must return the pre-op value");
        }
        r => panic!("role must be 0 or 1, got {r}"),
    }

    // Drop order = the borrow-checked chain (mr is dropped inside the
    // role-0 arm before target ends).
    drop(ep);
    drop((tx, rx));
    drop(av);
    drop(domain);
    drop(fabric);
    Ok(())
}

/// PE0's per-leg value assertions on its own memory. Called only after
/// the leg's ack recv completion — under the strict ping-pong, no
/// remote op can be in flight while this runs.
fn check_leg(leg: u32, target: &[u64; 8]) {
    let tb = target_bytes(target);
    match leg {
        0 => assert_eq!(&tb[0..9], b"RMA WRITE", "fi_write leg"),
        1 => {
            assert_eq!(&tb[32..38], b"INJECT", "fi_inject_write leg");
            assert_eq!(tb[63], b'!', "barrier write leg");
        }
        2 => { /* the read leg's assertions live on PE1 */ }
        3 => assert_eq!(tb_i64(target, 2), 100, "atomic write leg"),
        4 => assert_eq!(tb_i64(target, 2), 105, "fetch add leg"),
        5 => assert_eq!(tb_i64(target, 2), 999, "cswap leg"),
        6 => assert_eq!(tb_u64(target, 3), 0xC0FFEE, "cswap u64 leg"),
        7 => {
            // The mismatched cswap must not have swapped.
            assert_eq!(tb_i64(target, 2), 999, "failed cswap leaves the cell");
            assert_eq!(
                tb_u64(target, 3),
                0xC0FFEE,
                "u64 cell untouched by the i64 cswap"
            );
        }
        8 => {
            // FI_ATOMIC_READ fetches without modifying.
            assert_eq!(tb_u64(target, 3), 0xC0FFEE, "atomic read leaves the cell");
        }
        9 => assert_eq!(tb_i64(target, 2), 500, "atomic min leg (999 vs 500)"),
        10 => assert_eq!(tb_i64(target, 2), 900, "fetch max leg (500 vs 900)"),
        11 => assert_eq!(tb_i64(target, 2), 950, "atomic max leg (900 vs 950)"),
        12 => assert_eq!(tb_i64(target, 2), 901, "fetch min leg (950 vs 901)"),
        13 => assert_eq!(tb_i64(target, 2), 0x1234, "fetch write leg (the swap)"),
        14 => assert_eq!(
            tb_u64(target, 3),
            0xC0FFEF,
            "atomic bor leg (0xC0FFEE | 0x0F)"
        ),
        15 => assert_eq!(
            tb_u64(target, 3),
            0xC000EF,
            "fetch band leg (0xC0FFEF & 0xFFFF00FF)"
        ),
        16 => assert_eq!(
            tb_u64(target, 3),
            0xCF00E0,
            "atomic bxor leg (0xC000EF ^ 0x000F000F)"
        ),
        17 => assert_eq!(tb_i32_off(target, 40), -5, "atomic min i32 leg (0 vs -5)"),
        18 => assert_eq!(tb_i32_off(target, 44), 3, "fetch max i32 leg (0 vs 3)"),
        19 => assert_eq!(tb_u32_off(target, 48), 0x55, "fetch bor u32 leg (0 | 0x55)"),
        20 => assert_eq!(
            tb_u32_off(target, 48),
            0x05,
            "atomic band u32 leg (0x55 & 0x0F0F)"
        ),
        21 => assert_eq!(
            tb_u32_off(target, 52),
            0x1234,
            "fetch bxor u32 leg (0 ^ 0x1234)"
        ),
        n => panic!("PE0 has no check for leg {n}"),
    }
    raw_stderr(&format!("PE0: leg {leg} check passed\n"));
}

/// The i64 cell at u64-slot `idx` of the target (same bytes, read as
/// i64 — the atomic legs' datatype).
fn tb_i64(target: &[u64; 8], idx: usize) -> i64 {
    // read_volatile per the Mr CONTRACT: the cell is peer-written via DMA.
    unsafe { std::ptr::read_volatile(&target[idx]) as i64 }
}

/// The i32 cell at byte `off` of the target (the 32-bit legs'
/// datatype), read the same volatile way as `tb_i64` — peer-written
/// memory, FFI-clobber reads only. `off` must be 4-aligned (the
/// legs use 40/44).
fn tb_i32_off(target: &[u64; 8], off: usize) -> i32 {
    debug_assert_eq!(off % 4, 0, "i32 cell must be 4-aligned");
    // SAFETY: `off + 4 <= 64` for every legs' offset, and the u8* →
    // i32* cast keeps the 4-alignment of `off` (the target base is
    // 8-aligned). read_volatile per the Mr CONTRACT.
    unsafe { std::ptr::read_volatile(target.as_ptr().cast::<u8>().add(off).cast::<i32>()) }
}

/// The u32 cell at byte `off` of the target, read as `tb_i32_off`.
fn tb_u32_off(target: &[u64; 8], off: usize) -> u32 {
    debug_assert_eq!(off % 4, 0, "u32 cell must be 4-aligned");
    // SAFETY: as tb_i32_off.
    unsafe { std::ptr::read_volatile(target.as_ptr().cast::<u8>().add(off).cast::<u32>()) }
}

/// PE1's per-leg protocol channels: the ack/go message buffers, their
/// context correlation keys, and the peer address — everything the
/// ack/go tail of a leg touches, so the tail is one method call.
struct LegIo {
    dest: libfabric_rs::FiAddr,
    ack_buf: [u8; 8],
    go_buf: [u8; 8],
    ack_ctx: u64,
    go_ctx: u64,
}

impl LegIo {
    /// PE1's per-leg tail: ack the leg, then wait for PE0's go before
    /// the next one. The ack is a tagged send with its completion
    /// drained; the go recv is posted BEFORE the ack is sent, so it
    /// can never miss.
    fn ack_and_wait_go(
        &mut self,
        ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
        tx: &Cq<'_>,
        rx: &Cq<'_>,
    ) -> Result<(), Fail> {
        let ack_ctx_ptr = &mut self.ack_ctx as *mut u64 as *mut c_void;
        let go_ctx_ptr = &mut self.go_ctx as *mut u64 as *mut c_void;
        // SAFETY: self.go_buf stays valid until the go recv completion
        // is read (the trecv contract); posted before the ack so the
        // go cannot arrive unposted.
        unsafe {
            post_retry(
                "PE1 trecv(go)",
                || ep.trecv(&mut self.go_buf, FI_ADDR_UNSPEC, T_GO, 0, go_ctx_ptr),
                tx,
                rx,
            )?
        };
        // SAFETY: self.ack_buf stays valid until the ack send
        // completion is read (the tsend contract).
        unsafe {
            post_retry(
                "PE1 tsend(ack)",
                || ep.tsend(&self.ack_buf[..1], self.dest, T_ACK, ack_ctx_ptr),
                tx,
                rx,
            )?
        };
        let entry = poll_read(tx, "PE1 TX: ack send completion")?;
        assert_eq!(entry.op_context, ack_ctx_ptr, "ack send completion context");
        let entry = poll_read(rx, "PE1 RX: go recv completion")?;
        assert_eq!(entry.op_context, go_ctx_ptr, "go recv completion context");
        Ok(())
    }
}

/// PE1's non-fetching atomic-leg driver (legs 9–21): post one `T`-typed
/// operand through the EAGAIN retry path, drain the context-correlated
/// TX completion, then run the strict ack/go tail so PE0 checks its
/// own memory before the next leg lands. The operands are chosen so
/// the op's effect is observable (a no-op would fail PE0's check).
// 10 args: what/operand/op + the ep/Cq pair + the LegIo tail state +
// the addressing pair + the context pointer — the same shape every
// leg posts; collapsing it would hide the one-op-per-leg protocol.
#[allow(clippy::too_many_arguments)]
fn atomic_leg<T: AtomicElem>(
    what: &str,
    operand: T,
    op: AtomicOp,
    ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    leg_io: &mut LegIo,
    remote_addr: u64,
    key: u64,
    op_ctx_ptr: *mut c_void,
) -> Result<(), Fail> {
    let operand = [operand];
    // SAFETY: `operand` stays valid and untouched until the
    // completion below is read (the fi_atomic CONTRACT).
    unsafe {
        post_retry(
            what,
            || ep.atomic::<T>(&operand, op, leg_io.dest, remote_addr, key, op_ctx_ptr),
            tx,
            rx,
        )?
    };
    let entry = poll_read(tx, &format!("{what} completion"))?;
    assert_eq!(entry.op_context, op_ctx_ptr, "{what}: op_context");
    leg_io.ack_and_wait_go(ep, tx, rx)
}

/// PE1's fetching atomic-leg driver: as `atomic_leg`, but the
/// pre-operation value comes back and is returned for the PE1-side
/// assert (results are written lazily — the completion above is
/// drained before the value is read).
#[allow(clippy::missing_panics_doc)]
// 10 args, as `atomic_leg`: one fetch leg's full post shape.
#[allow(clippy::too_many_arguments)]
fn fetch_leg<T: AtomicElem + Default>(
    what: &str,
    operand: T,
    op: FetchAtomicOp,
    ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    leg_io: &mut LegIo,
    remote_addr: u64,
    key: u64,
    op_ctx_ptr: *mut c_void,
) -> Result<T, Fail> {
    let operand = [operand];
    let mut result = [T::default()];
    // SAFETY: `operand` and `result` both stay valid and untouched
    // until the completion below is read (the fi_fetch_atomic
    // CONTRACT: results are written lazily).
    unsafe {
        post_retry(
            what,
            || {
                ep.fetch_atomic::<T>(
                    &operand,
                    &mut result,
                    op,
                    leg_io.dest,
                    remote_addr,
                    key,
                    op_ctx_ptr,
                )
            },
            tx,
            rx,
        )?
    };
    let entry = poll_read(tx, &format!("{what} completion"))?;
    assert_eq!(entry.op_context, op_ctx_ptr, "{what}: op_context");
    leg_io.ack_and_wait_go(ep, tx, rx)?;
    Ok(result[0])
}

/// Poll the TX CQ for the one expected data-op completion and assert
/// its op_context (the correlation key every one-sided op posts).
fn assert_op_completion(tx: &Cq<'_>, op_ctx_ptr: *mut c_void, what: &str) -> Result<(), Fail> {
    let entry = poll_read(tx, what)?;
    assert_eq!(entry.op_context, op_ctx_ptr, "{what}: op_context");
    Ok(())
}

/// Poll `cq` until one completion arrives or the deadline passes.
fn poll_read(cq: &Cq<'_>, what: &str) -> Result<TaggedEntry, Fail> {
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

/// Post one operation, retrying on `-FI_EAGAIN` (the tagged_ping
/// pattern): the first op to a new peer returns it while rxm's eager
/// connection handshake runs, and the domain is FI_PROGRESS_MANUAL, so
/// between attempts this polls both CQs, which is what drives
/// libfabric's progress. The protocol posts at most one operation at a
/// time, so any entry the progress-poll returns is a protocol bug and
/// fails the PE loudly.
const EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

fn post_retry(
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

/// Wait for the peer's handshake file (non-empty) to appear.
fn wait_for_file(path: &Path) -> Result<Vec<u8>, Fail> {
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
