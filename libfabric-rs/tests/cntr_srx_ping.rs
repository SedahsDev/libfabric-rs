// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Multi-process counters + shared receive context ping: the Epic 4
//! exchange, with **counters as the completion mechanism** and one
//! shared receive context bound to TWO endpoints.
//!
//! The test spawns two child processes of itself (the tagged_ping.rs
//! pattern: libfabric needs no launcher). Both PEs force the `sockets`
//! provider via `FI_PROVIDER` — probed on 1.22.0/Beast, it is the one
//! installed provider that accepts an application srx bound to RDM
//! endpoints (`tcp;ofi_rxm`: `-FI_ENOSYS` at open; `tcp`: `-FI_EINVAL`
//! at the ep bind; `shm`: `-FI_EINVAL` on the rx_attr path; see
//! `src/srx.rs` for the matrix and the probe that produced it). If the environment
//! enumerates no `sockets` record the parent prints a loud diagnostic
//! and skips — a skip is never silent.
//!
//! Protocol (N = 8 messages, tags T+i / R+i):
//!
//! - **PE1 (pinger)**: one endpoint via
//!   [`Domain::endpoint_cntr`](libfabric_rs::domain::Domain::endpoint_cntr)
//!   (TX counter `FI_SEND`, RX counter `FI_RECV`). Posts N receives,
//!   sends N messages alternating PE0's two endpoint addresses.
//! - **PE0 (ponger)**: TWO endpoints sharing ONE srx (via
//!   [`Domain::endpoint_cntr_srx`](libfabric_rs::domain::Domain::endpoint_cntr_srx))
//!   with PER-ENDPOINT TX/RX CQ pairs and TX/RX counter pairs — the
//!   multi-endpoint binds this epic exists for, and per-endpoint
//!   observation: a shared CQ or counter would prove only "N
//!   completions somewhere", but each endpoint's own counters
//!   reaching N/2 (and each own CQ drained with the tag sets matching
//!   PE1's alternation) OBSERVE the srx dispatch. Posts its N
//!   receives on the SRX (`Srx::trecv`), so each message PE1 sends to
//!   EITHER endpoint consumes a buffer from the shared queue and
//!   completes into the receiving endpoint's RX CQ.
//!
//! Progress discipline (the point of the test): every wait is a
//! counter wait — `fi_cntr_wait`/`fi_cntr_read` drive the protocol
//! forward; no CQ read ever gates progress. CQs are drained once the
//! counters fired, purely to verify payloads/tags (a counter cannot
//! carry data — the crate docs state that trade honestly).
//!
//! Leg sequence: PE1 sends N, alternating PE0's two endpoints
//! (PE1's TX counter reaches N) → each of PE0's per-endpoint RX
//! counters reaches N/2 → PE0 replies N from alternating endpoints
//! (each per-endpoint TX counter reaches N/2) → PE1's RX counter
//! reaches N. The parent asserts both children exit 0.

use libfabric_rs::{
    Av, AvAttr, Cntr, CntrAttr, Cq, CqAttr, CqFormat, Domain, Error, Fabric, FabricInfo,
    FI_ADDR_UNSPEC,
};
use std::fmt;
use std::io::Write;
use std::os::raw::c_void;
use std::path::Path;
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

/// Write straight to the real stdout/stderr, bypassing libtest capture
/// (the PEs hard-exit; see tagged_ping.rs for the why).
fn raw_stdout(s: &str) {
    let _ = std::io::stdout().write_all(s.as_bytes());
}

fn raw_stderr(s: &str) {
    let _ = std::io::stderr().write_all(s.as_bytes());
}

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

const ROLE_ENV: &str = "LFRS_CNTR_SRX_PING_ROLE";
const DIR_ENV: &str = "LFRS_CNTR_SRX_PING_DIR";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const N: usize = 8;
const TAG_BASE: u64 = 0x1000;
const RTAG_BASE: u64 = 0x2000;

#[test]
fn cntr_srx_ping_two_pes() {
    match std::env::var(ROLE_ENV) {
        Ok(role) => {
            // Child process: run the PE role and hard-exit — the rest
            // of the harness must not run in a PE.
            run_pe(role.parse().expect("PE role must be 0 or 1"));
        }
        Err(_) => run_parent(),
    }
}

fn run_parent() {
    // Test gate: this exchange needs the sockets provider (the probed
    // srx matrix — see the module docs). No sockets record in this
    // environment means the srx leg cannot run here; skip LOUDLY.
    let list = FabricInfo::get().expect("fi_getinfo failed");
    let has_sockets = list.iter().any(|info| info.provider() == "sockets");
    if !has_sockets {
        eprintln!(
            "cntr_srx_ping: SKIP — no 'sockets' provider enumerated in \
             this environment; the srx multi-ep leg is probed to work \
             only there (tcp;ofi_rxm/-FI_ENOSYS, tcp/-FI_EINVAL at bind, \
             shm/-FI_EINVAL on the rx_attr path). Everything else in this test run is unaffected."
        );
        return;
    }

    let dir = std::env::temp_dir().join(format!("lfrs-cntr-srx-ping-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("cannot create handshake dir");
    let exe = std::env::current_exe().expect("cannot find own test binary");

    let mut handles = Vec::new();
    for role in 0..=1u32 {
        handles.push((role, {
            Command::new(&exe)
                .env(ROLE_ENV, role.to_string())
                .env(DIR_ENV, &dir)
                // The only probed provider with a working app-facing
                // srx (see module docs). Both PEs must agree on it.
                .env("FI_PROVIDER", "sockets")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("cannot spawn PE child")
        }));
    }
    let outputs: Vec<_> = handles
        .into_iter()
        .map(|(role, child)| {
            (
                role,
                child.wait_with_output().expect("waiting for PE child"),
            )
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
    eprintln!("both PEs completed the counter-driven srx ping");
}

fn run_pe(role: u32) -> ! {
    let body = match role {
        0 => ponger(),
        1 => pinger(),
        r => panic!("role must be 0 or 1, got {r}"),
    };
    match body {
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

/// PE1: one counter-instrumented endpoint; sends N tagged messages to
/// PE0's two endpoints, then waits for N replies — counters only.
fn pinger() -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    let list = FabricInfo::get()?;
    assert!(
        !list.is_empty(),
        "fi_getinfo(FI_PROVIDER=sockets) returned nothing"
    );
    let info = list.first();
    raw_stderr(&format!(
        "PE1: provider {} domain {}\n",
        info.provider(),
        info.domain_name()
    ));

    let fabric = Fabric::new(&info)?;
    let domain = Domain::new(&fabric, &info)?;
    let av = Av::new(&domain, &AvAttr::new())?;
    let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let tx_cntr = domain.cntr_open(&CntrAttr::new())?;
    let rx_cntr = domain.cntr_open(&CntrAttr::new())?;
    let ep = domain.endpoint_cntr(&info, &av, &tx, &rx, &tx_cntr, &rx_cntr)?;

    // Handshake: publish my address, fetch PE0's TWO endpoint
    // addresses (the ponger runs two eps).
    let my_name = ep.getname()?;
    std::fs::write(dir.join("pe1.addr"), &my_name)
        .map_err(|e| Fail::Harness(format!("cannot write pe1.addr: {e}")))?;
    let name_a = wait_for_file(&dir.join("pe0a.addr"))?;
    let name_b = wait_for_file(&dir.join("pe0b.addr"))?;
    let dest_a = av.insert(&name_a)?;
    let dest_b = av.insert(&name_b)?;
    raw_stderr(&format!(
        "PE1: two PE0 endpoints inserted (a={dest_a:#x}, b={dest_b:#x})\n"
    ));

    // Post the N reply receives BEFORE any send can complete, so the
    // exchange has no ordering assumption on the provider.
    let mut recv_bufs = vec![vec![0u8; 32]; N];
    let mut recv_ctx: Vec<u64> = vec![0x100 + 1; N];
    for (i, buf) in recv_bufs.iter_mut().enumerate() {
        let ctx = &mut recv_ctx[i] as *mut u64 as *mut c_void;
        // SAFETY: the buffers and the context cells are this
        // function's locals, untouched until their completions are
        // read below (the trecv contract).
        unsafe {
            post_retry_cntr(
                &format!("PE1 trecv(reply {i})"),
                || ep.trecv(buf, FI_ADDR_UNSPEC, RTAG_BASE + i as u64, 0, ctx),
                &rx_cntr,
            )?
        };
    }
    raw_stderr("PE1: all reply recvs posted\n");

    // Send N messages, alternating PE0's two endpoints. The TX
    // counter (FI_SEND) counts them all.
    let mut send_bufs = vec![vec![0u8; 32]; N];
    let mut send_ctx: Vec<u64> = vec![0; N];
    for i in 0..N {
        let payload = format!("PING {i}");
        send_bufs[i][..payload.len()].copy_from_slice(payload.as_bytes());
        let dest = if i % 2 == 0 { dest_a } else { dest_b };
        let sb: &mut [u8] = &mut send_bufs[i][..payload.len()];
        let ctx = &mut send_ctx[i] as *mut u64 as *mut c_void;
        // SAFETY: send_bufs/send_ctx are this function's locals and
        // stay valid and untouched until the counter-driven phase
        // below confirms completion (the tsend contract).
        unsafe {
            post_retry_cntr(
                &format!("PE1 tsend(ping {i})"),
                || ep.tsend(sb, dest, TAG_BASE + i as u64, ctx),
                &tx_cntr,
            )?
        };
    }
    raw_stderr("PE1: all pings posted\n");

    // The TX counter reaching N is the ONLY send-completion signal.
    poll_cntr(&tx_cntr, N as u64, "PE1 TX counter (N pings)")?;
    assert_eq!(tx_cntr.readerr(), 0, "PE1 TX counter must have 0 errors");
    raw_stderr("PE1: TX counter reached N — all pings completed\n");

    // The RX counter reaching N is the ONLY receive-completion signal.
    poll_cntr(&rx_cntr, N as u64, "PE1 RX counter (N replies)")?;
    assert_eq!(rx_cntr.readerr(), 0, "PE1 RX counter must have 0 errors");
    raw_stderr("PE1: RX counter reached N — all replies received\n");

    // Counters cannot carry payloads: drain the RX CQ now, purely to
    // verify the data. Exactly N entries — the TAG SET R..R+N-1, each
    // payload matching its own tag (in-flight messages complete in
    // any order; order is not a promise this exchange made).
    let mut seen: std::collections::BTreeMap<u64, Vec<u8>> = Default::default();
    for _ in 0..N {
        let entry = poll_read(&rx, "PE1 reply completion")?;
        let bytes =
            unsafe { std::slice::from_raw_parts(entry.buf as *const u8, entry.len) }.to_vec();
        let tag = entry.tag;
        assert!(
            tag >= RTAG_BASE && tag < RTAG_BASE + N as u64,
            "reply tag {tag:#x} outside the exchange's tag range"
        );
        assert!(
            seen.insert(tag, bytes).is_none(),
            "duplicate reply tag {tag:#x}"
        );
    }
    for i in 0..N {
        let want = format!("REPLY {i}");
        assert_eq!(
            seen[&(RTAG_BASE + i as u64)],
            want.as_bytes(),
            "reply {i} payload"
        );
    }

    drop(ep);
    drop((tx, rx, tx_cntr, rx_cntr));
    drop(av);
    drop(domain);
    drop(fabric);
    Ok(())
}

/// PE0: TWO endpoints sharing one srx, each endpoint with its own
/// TX/RX CQ pair and TX/RX counter pair — the multi-endpoint binds,
/// observed per endpoint. Receives land through the shared queue;
/// replies go back from alternating endpoints.
fn ponger() -> Result<(), Fail> {
    let dir = std::env::var(DIR_ENV)
        .map(Into::into)
        .unwrap_or_else(|_| std::env::temp_dir());

    let list = FabricInfo::get()?;
    assert!(
        !list.is_empty(),
        "fi_getinfo(FI_PROVIDER=sockets) returned nothing"
    );
    let info = list.first();
    raw_stderr(&format!(
        "PE0: provider {} domain {}\n",
        info.provider(),
        info.domain_name()
    ));

    let fabric = Fabric::new(&info)?;
    let domain = Domain::new(&fabric, &info)?;
    // One AV for both endpoints — mandatory when an srx is shared
    // between them (fi_endpoint(3)). Each endpoint gets its OWN
    // TX/RX CQ pair and its OWN TX/RX counter pair: a shared RX CQ
    // or counter would prove "N completions somewhere", not WHICH
    // endpoint received — the multi-ep dispatch contract is only
    // OBSERVED by per-endpoint counters (fi_cq_tagged_entry has no
    // endpoint id).
    let av = Av::new(&domain, &AvAttr::new())?;
    let tx_a = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx_a = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let tx_b = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx_b = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let tx_cntr_a = domain.cntr_open(&CntrAttr::new())?;
    let rx_cntr_a = domain.cntr_open(&CntrAttr::new())?;
    let tx_cntr_b = domain.cntr_open(&CntrAttr::new())?;
    let rx_cntr_b = domain.cntr_open(&CntrAttr::new())?;
    let srx = domain.srx_context(&info)?;

    let ep_a = domain.endpoint_cntr_srx(&info, &av, &tx_a, &rx_a, &tx_cntr_a, &rx_cntr_a, &srx)?;
    let ep_b = domain.endpoint_cntr_srx(&info, &av, &tx_b, &rx_b, &tx_cntr_b, &rx_cntr_b, &srx)?;
    raw_stderr("PE0: two endpoints share one srx; per-ep CQ/counter pairs\n");

    let name_a = ep_a.getname()?;
    let name_b = ep_b.getname()?;
    std::fs::write(dir.join("pe0a.addr"), &name_a)
        .map_err(|e| Fail::Harness(format!("cannot write pe0a.addr: {e}")))?;
    std::fs::write(dir.join("pe0b.addr"), &name_b)
        .map_err(|e| Fail::Harness(format!("cannot write pe0b.addr: {e}")))?;
    let peer_name = wait_for_file(&dir.join("pe1.addr"))?;
    let dest = av.insert(&peer_name)?;

    // N receives posted on the SHARED queue: a message to EITHER
    // endpoint can consume ANY of these buffers (first tag match
    // wins), and completions land in the receiving endpoint's RX CQ —
    // the dispatch contract documented in src/srx.rs. The retry
    // counter is a progress driver only (any counter read advances
    // the domain); it does not affect where completions land.
    let mut recv_bufs = vec![vec![0u8; 32]; N];
    let mut recv_ctx: Vec<u64> = vec![0; N];
    for (i, buf) in recv_bufs.iter_mut().enumerate() {
        let ctx = &mut recv_ctx[i] as *mut u64 as *mut c_void;
        // SAFETY: the buffers and context cells are this function's
        // locals, untouched until their completions are read below.
        unsafe {
            post_retry_cntr(
                &format!("PE0 srx trecv(ping {i})"),
                || srx.trecv(buf, FI_ADDR_UNSPEC, TAG_BASE + i as u64, 0, ctx),
                &rx_cntr_a,
            )?
        };
    }
    raw_stderr("PE0: all srx recvs posted\n");

    // PER-ENDPOINT RX counters: PE1 alternates pings (even i -> ep_a,
    // odd -> ep_b), so each endpoint's own counter must reach N/2 —
    // this OBSERVES the dispatch, not just the total.
    poll_cntr(
        &rx_cntr_a,
        (N / 2) as u64,
        "PE0 ep_a RX counter (N/2 pings)",
    )?;
    poll_cntr(
        &rx_cntr_b,
        (N / 2) as u64,
        "PE0 ep_b RX counter (N/2 pings)",
    )?;
    assert_eq!(
        rx_cntr_a.readerr(),
        0,
        "PE0 ep_a RX counter must have 0 errors"
    );
    assert_eq!(
        rx_cntr_b.readerr(),
        0,
        "PE0 ep_b RX counter must have 0 errors"
    );
    raw_stderr("PE0: per-endpoint RX counters both reached N/2\n");

    // Verify the payloads AND which endpoint received which ping:
    // drain each endpoint's OWN RX CQ (N/2 each) and assert the tag
    // sets match PE1's alternation (even i in rx_a, odd i in rx_b) —
    // the observed dispatch, not the intended one.
    let mut seen_a: std::collections::BTreeMap<u64, Vec<u8>> = Default::default();
    let mut seen_b: std::collections::BTreeMap<u64, Vec<u8>> = Default::default();
    for _ in 0..N / 2 {
        let entry = poll_read(&rx_a, "PE0 ep_a ping completion")?;
        let bytes =
            unsafe { std::slice::from_raw_parts(entry.buf as *const u8, entry.len) }.to_vec();
        let tag = entry.tag;
        assert!(
            tag >= TAG_BASE && tag < TAG_BASE + N as u64,
            "ping tag {tag:#x} outside the exchange's tag range"
        );
        assert!(
            seen_a.insert(tag, bytes).is_none(),
            "duplicate ping tag {tag:#x} in rx_a"
        );
    }
    for _ in 0..N / 2 {
        let entry = poll_read(&rx_b, "PE0 ep_b ping completion")?;
        let bytes =
            unsafe { std::slice::from_raw_parts(entry.buf as *const u8, entry.len) }.to_vec();
        let tag = entry.tag;
        assert!(
            tag >= TAG_BASE && tag < TAG_BASE + N as u64,
            "ping tag {tag:#x} outside the exchange's tag range"
        );
        assert!(
            seen_b.insert(tag, bytes).is_none(),
            "duplicate ping tag {tag:#x} in rx_b"
        );
    }
    for i in 0..N {
        let want = format!("PING {i}");
        let tag = TAG_BASE + i as u64;
        let which = if i % 2 == 0 { &seen_a } else { &seen_b };
        let want_cq = if i % 2 == 0 { "rx_a" } else { "rx_b" };
        assert_eq!(
            which[&tag],
            want.as_bytes(),
            "ping {i} payload via srx (in {want_cq})"
        );
    }
    // The observed tags are exactly the alternation: even in a, odd in b.
    assert!(
        seen_a.keys().all(|t| (t - TAG_BASE) % 2 == 0),
        "rx_a observed an odd-index ping: dispatch is not the probed alternation"
    );
    assert!(
        seen_b.keys().all(|t| (t - TAG_BASE) % 2 == 1),
        "rx_b observed an even-index ping: dispatch is not the probed alternation"
    );

    // Replies from alternating endpoints; each endpoint's OWN TX
    // counter must reach N/2 — the sends are OBSERVED per endpoint,
    // not just intended.
    let mut send_bufs = vec![vec![0u8; 32]; N];
    let mut send_ctx: Vec<u64> = vec![0; N];
    for i in 0..N {
        let payload = format!("REPLY {i}");
        send_bufs[i][..payload.len()].copy_from_slice(payload.as_bytes());
        let (ep, cntr) = if i % 2 == 0 {
            (&ep_a, &tx_cntr_a)
        } else {
            (&ep_b, &tx_cntr_b)
        };
        let sb: &mut [u8] = &mut send_bufs[i][..payload.len()];
        let ctx = &mut send_ctx[i] as *mut u64 as *mut c_void;
        // SAFETY: send_bufs/send_ctx are this function's locals and
        // stay valid until the per-endpoint TX counter confirms
        // completion (the tsend contract).
        unsafe {
            post_retry_cntr(
                &format!("PE0 tsend(reply {i})"),
                || ep.tsend(sb, dest, RTAG_BASE + i as u64, ctx),
                cntr,
            )?
        };
    }
    poll_cntr(
        &tx_cntr_a,
        (N / 2) as u64,
        "PE0 ep_a TX counter (N/2 replies)",
    )?;
    poll_cntr(
        &tx_cntr_b,
        (N / 2) as u64,
        "PE0 ep_b TX counter (N/2 replies)",
    )?;
    assert_eq!(
        tx_cntr_a.readerr(),
        0,
        "PE0 ep_a TX counter must have 0 errors"
    );
    assert_eq!(
        tx_cntr_b.readerr(),
        0,
        "PE0 ep_b TX counter must have 0 errors"
    );
    raw_stderr("PE0: per-endpoint TX counters both reached N/2\n");

    drop((ep_a, ep_b));
    drop(srx);
    drop((
        tx_a, rx_a, tx_b, rx_b, tx_cntr_a, rx_cntr_a, tx_cntr_b, rx_cntr_b,
    ));
    drop(av);
    drop(domain);
    drop(fabric);
    Ok(())
}

/// Poll a counter to a threshold, driving progress ONLY through
/// `fi_cntr_wait` (1ms budget per attempt) and `fi_cntr_read` — the
/// counter-as-progress-mechanism discipline this test exists to prove.
/// `-FI_ETIMEDOUT` from the 1ms wait is the expected "not yet" signal
/// (the wrapper's docs state those semantics), never an error here.
fn poll_cntr(cntr: &Cntr<'_>, threshold: u64, what: &str) -> Result<(), Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        if cntr.read() >= threshold {
            return Ok(());
        }
        match cntr.wait(threshold, 1) {
            Ok(()) => return Ok(()),
            Err(Error(e)) if e == -(fi_sys::bindings::FI_ETIMEDOUT as i32) => {}
            Err(e) => return Err(Fail::Fi(e)),
        }
        if Instant::now() > deadline {
            return Err(Fail::Harness(format!(
                "timed out waiting for {what} (counter at {})",
                cntr.read()
            )));
        }
    }
}

/// Post one tagged operation, retrying on `-FI_EAGAIN`; the retry loop
/// drives progress through the counter (wait+read), not through CQ
/// reads — the Epic 4 progress model. Any CQ entry surfacing at drain
/// time is checked there; the post loop touches no CQ.
const EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

fn post_retry_cntr(
    what: &str,
    mut post: impl FnMut() -> Result<(), Error>,
    cntr: &Cntr<'_>,
) -> Result<(), Fail> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match post() {
            Ok(()) => return Ok(()),
            Err(Error(e)) if e == EAGAIN => {
                let _ = cntr.wait(0, 1);
                if Instant::now() > deadline {
                    return Err(Fail::Harness(format!("timed out retrying {what}")));
                }
                std::thread::yield_now();
            }
            Err(e) => return Err(Fail::Fi(e)),
        }
    }
}

/// Drain one completion, polling (used only AFTER counters fired, for
/// payload verification).
fn poll_read(cq: &Cq<'_>, what: &str) -> Result<libfabric_rs::TaggedEntry, Fail> {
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
