// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Multi-process tagged ping: a REAL two-PE exchange (no loopback
//! shortcut — an endpoint cannot send to itself, so completion reads
//! are only provable against a peer).
//!
//! The test binary spawns two child processes of itself (`std::process`,
//! no launcher: libfabric needs no PMIx/rte — the charter is explicit
//! that this crate is standalone). The children select their PE role via
//! an env var, bootstrap the full tagged stack on the `tcp;ofi_rxm`
//! provider, exchange endpoint addresses through a temp-file handshake,
//! and run a tagged ping (`fi_tsend`/`fi_trecv` with context-correlated
//! completions on both sides) plus an eager leg (`fi_tinject`).
//!
//! Sequence (tags are distinct, matching exactly):
//! - PE0 → PE1: `PING?` tag T_PING (tsend; PE0 asserts its send
//!   completion, PE1 its recv completion — payload, tag and context
//!   checked on both).
//! - PE1 → PE0: `PONG!` tag T_PONG (tsend; both sides assert again).
//! - PE0 → PE1: `EAGER` tag T_EAGER (tinject: no send completion by
//!   design — fi_tinject's contract; PE1 asserts the recv completion).
//!
//! The parent asserts both children exit 0 with the "PEn OK" marker on
//! stdout.

use libfabric_rs::{
    Av, AvAttr, Cq, CqAttr, CqFormat, Domain, Error, Fabric, FabricInfo, TaggedEntry,
    FI_ADDR_UNSPEC,
};
use std::fmt;
use std::io::Write;
use std::os::raw::c_void;
use std::path::Path;
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

/// Write straight to the real stdout/stderr file descriptors, bypassing
/// libtest's output capture: a PE hard-exits with `process::exit`, and
/// the harness never gets to dump captured output for a test that
/// ended that way — without this, PE diagnostics ("provider ...",
/// "FAILED: ...") and the OK marker would be swallowed.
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

const ROLE_ENV: &str = "LFRS_TAGGED_PING_ROLE";
const DIR_ENV: &str = "LFRS_TAGGED_PING_DIR";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

const T_PING: u64 = 0x1111;
const T_PONG: u64 = 0x2222;
const T_EAGER: u64 = 0x3333;

#[test]
fn tagged_ping_two_pes() {
    match std::env::var(ROLE_ENV) {
        Ok(role) => {
            // Child process: run the PE role and hard-exit — the rest
            // of this test harness must not run in a PE.
            run_pe(role.parse().expect("PE role must be 0 or 1"));
        }
        Err(_) => run_parent(),
    }
}

fn run_parent() {
    let dir = std::env::temp_dir().join(format!("lfrs-tagged-ping-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("cannot create handshake dir");
    let exe = std::env::current_exe().expect("cannot find own test binary");

    // Spawn BOTH PEs before waiting on either: they handshake with each
    // other, so a blocking spawn-wait per child would deadlock them
    // (PE1 cannot even start before PE0 exits). Pipes capture their
    // raw-fd output for the assertions below.
    let mut handles = Vec::new();
    for role in 0..=1u32 {
        handles.push((role, {
            Command::new(&exe)
                .env(ROLE_ENV, role.to_string())
                .env(DIR_ENV, &dir)
                // The multi-PE path is the charter's sockets/tcp
                // baseline: rxm over tcp gives FI_EP_RDM + FI_TAGGED,
                // the ep type an AV-based ping needs. Both PEs must
                // pick the same provider: forcing it via FI_PROVIDER is
                // the honest, deterministic way (hintless getinfo
                // priority order would agree too, but "both sides use
                // the same provider" is a property the test should not
                // have to re-derive).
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
    eprintln!("both PEs completed the tagged ping");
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

/// One PE. The whole object stack (fabric → domain → AV → CQs → ep)
/// lives in this one function as locals, because the objects borrow
/// each other (ep borrows AV/CQs/domain, those borrow fabric) — the
/// drop order at the end is exactly the borrow-checked chain, and no
/// lie about lifetimes is needed to keep them together.
fn pe_main(role: u32) -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    // Bootstrap on the forced provider (parent set FI_PROVIDER): the
    // list holds only rxm records; the first must build or this PE
    // fails loudly.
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

    // Handshake: publish my endpoint address, wait for the peer's.
    let my_name = ep.getname()?;
    let my_file = dir.join(format!("pe{role}.addr"));
    let peer_file = dir.join(format!("pe{}.addr", 1 - role));
    std::fs::write(&my_file, &my_name)
        .map_err(|e| Fail::Harness(format!("cannot write {my_file:?}: {e}")))?;
    let peer_name = wait_for_file(&peer_file)?;

    let dest = av.insert(&peer_name)?;
    raw_stderr(&format!(
        "PE{role}: my addr {}, peer fi_addr {dest:#x}\n",
        av.straddr(&my_name)?
    ));

    // The two roles are mirror images; each posts its receives before
    // the matching traffic can arrive.
    let mut recv_buf = [0u8; 64];
    let mut recv_ctx: u64 = 0xFEED;
    let mut send_ctx: u64 = 0xC0DE;
    let recv_ctx_ptr = &mut recv_ctx as *mut u64 as *mut c_void;
    let send_ctx_ptr = &mut send_ctx as *mut u64 as *mut c_void;

    match role {
        0 => {
            // SAFETY: recv_buf/recv_ctx/send_ctx are the function's
            // locals; they stay valid and untouched until the
            // completions below read them (the tsend/trecv contracts).
            unsafe {
                post_retry(
                    "PE0 trecv(pong)",
                    || ep.trecv(&mut recv_buf, FI_ADDR_UNSPEC, T_PONG, 0, recv_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            raw_stderr("PE0: pong recv posted\n");
            unsafe {
                post_retry(
                    "PE0 tsend(ping)",
                    || ep.tsend(b"PING?", dest, T_PING, send_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            raw_stderr("PE0: ping sent\n");

            // Send completion for the ping, correlated by context.
            let entry = poll_read(&tx, "PE0 TX: ping send completion")?;
            assert_eq!(entry.op_context, send_ctx_ptr, "send completion context");
            // No tag assertion on SEND completions: rxm zeroes the tag
            // (and len/buf/data) fields for TX completions
            // (rxm_cq_write_tx_comp in the 1.22.0 source) — the
            // correlation key this crate's tagged API promises is
            // op_context, which is asserted above. Tags are asserted
            // on the receive side, where they carry the message.

            // Recv completion for the pong: payload + tag + context.
            let entry = poll_read(&rx, "PE0 RX: pong recv completion")?;
            assert_eq!(entry.op_context, recv_ctx_ptr, "recv completion context");
            assert_eq!(entry.tag, T_PONG);
            assert_eq!(entry.len, b"PONG!".len());
            assert_eq!(&recv_buf[..entry.len], b"PONG!");

            // Eager leg: inject produces NO send completion
            // (fi_tinject's contract) — the peer's recv completion is
            // the only evidence, so nothing to poll on TX here. The
            // provider copies the buffer synchronously, which is why
            // the call is safe.
            ep.tinject(b"EAGER", dest, T_EAGER)?;
            raw_stderr("PE0: ping sent+completed, pong received, eager injected\n");
        }
        1 => {
            // SAFETY: same contract as role 0 — locals stay valid and
            // untouched until their completions are read.
            unsafe {
                post_retry(
                    "PE1 trecv(ping)",
                    || ep.trecv(&mut recv_buf, FI_ADDR_UNSPEC, T_PING, 0, recv_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            raw_stderr("PE1: ping recv posted\n");
            let entry = poll_read(&rx, "PE1 RX: ping recv completion")?;
            assert_eq!(entry.op_context, recv_ctx_ptr, "recv completion context");
            assert_eq!(entry.tag, T_PING);
            assert_eq!(entry.len, b"PING?".len());
            assert_eq!(&recv_buf[..entry.len], b"PING?");

            unsafe {
                post_retry(
                    "PE1 tsend(pong)",
                    || ep.tsend(b"PONG!", dest, T_PONG, send_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            raw_stderr("PE1: pong sent\n");
            let entry = poll_read(&tx, "PE1 TX: pong send completion")?;
            assert_eq!(entry.op_context, send_ctx_ptr, "send completion context");
            // No tag assertion: see the PE0 send-completion note —
            // rxm zeroes the tag field for TX completions.

            unsafe {
                post_retry(
                    "PE1 trecv(eager)",
                    || ep.trecv(&mut recv_buf, FI_ADDR_UNSPEC, T_EAGER, 0, recv_ctx_ptr),
                    &tx,
                    &rx,
                )?
            };
            raw_stderr("PE1: eager recv posted\n");
            let entry = poll_read(&rx, "PE1 RX: eager recv completion")?;
            assert_eq!(entry.op_context, recv_ctx_ptr, "recv completion context");
            assert_eq!(entry.tag, T_EAGER);
            assert_eq!(entry.len, b"EAGER".len());
            assert_eq!(&recv_buf[..entry.len], b"EAGER");
            raw_stderr("PE1: ping received, pong sent+completed, eager received\n");
        }
        r => panic!("role must be 0 or 1, got {r}"),
    }

    // Drop order = the borrow-checked chain: ep first (its bound
    // resources after it), then CQs/AV, then domain, then fabric.
    drop(ep);
    drop((tx, rx));
    drop(av);
    drop(domain);
    drop(fabric);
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

/// Post one tagged operation, retrying on `-FI_EAGAIN`: with the
/// tcp;ofi_rxm baseline, the FIRST send to a new peer returns it while
/// rxm's eager connection handshake runs (verified against 1.22.0),
/// and the domain's progress mode is FI_PROGRESS_MANUAL — so between
/// attempts this polls both CQs, which is what drives libfabric's
/// progress. The ping protocol posts at most one operation at a time
/// and drains completions between phases, so no completion can be
/// pending at post time: any entry the progress-poll returns is a
/// protocol bug and fails the PE loudly instead of being swallowed.
const EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32); // from the bindings, not hardcoded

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
