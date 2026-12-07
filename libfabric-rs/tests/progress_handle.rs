// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Multi-process passive-progress tests for #11: [`ProgressHandle`],
//! the delivery-complete hint and counter bind flags, on a real
//! two-process `tcp;ofi_rxm` exchange (the `rma_amo_ping` pattern: the
//! test binary spawns two children of itself, which handshake through
//! files in a temp dir).
//!
//! PE0 is the TARGET: it registers a 64-byte region. PE1 is the
//! INITIATOR. Both build their endpoint from [`Hints`] with
//! `FI_THREAD_SAFE` and, for the window scenarios, a
//! `tx_op_flags = FI_DELIVERY_COMPLETE` hint, so PE1's write
//! completion means "the data is in PE0's memory" and PE0 must make
//! progress for it to arrive. The domains are `FI_PROGRESS_MANUAL`
//! (asserted).
//!
//! Scenarios (one `#[test]` each):
//!
//! - **thread**: PE0 hands a [`ProgressHandle`] on its RX counter to a
//!   scoped thread that calls `progress()` every 100 µs, while its MAIN
//!   thread makes no libfabric call for a 2 s window (it spins on
//!   volatile loads of its own memory and polls marker files). PE1's
//!   delivery-complete write must land AND complete INSIDE the window:
//!   PE1 sees its completion before PE0's `window.end` marker exists,
//!   and PE0 sees both the value and PE1's completion marker during the
//!   window.
//! - **none**: the same without the progress thread. The write must
//!   NOT land during the window, and PE1's completion must arrive only
//!   AFTER the window: when it arrives, `window.end` already exists.
//!   PE0 writes that marker before its first libfabric call after the
//!   window, so the order is exact, not "eventually".
//! - **cntr**: PE1's TX counter is bound `CntrBind::WRITE |
//!   CntrBind::READ` with [`Domain::endpoint_cntr_with`]; after N
//!   writes and N reads it reads exactly 2N (an `FI_SEND`-only TX
//!   counter reads 0, `probes/progress_probes.md` S7).
//!
//! Every wait is bounded: per-step deadlines inside the PEs, and the
//! parent kills both children after `PARENT_TIMEOUT`.

use libfabric_rs::{
    Av, AvAttr, CntrAttr, CntrBind, Cq, CqAttr, CqFormat, Domain, Ep, Error, Fabric, FabricInfo,
    FiAddr, Hints, MrAccess, MrAttr, OpFlags, Progress, Threading,
};
use std::fmt;
use std::fs::File;
use std::io::Write;
use std::os::raw::c_void;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const ROLE_ENV: &str = "LFRS_PROGRESS_ROLE";
const DIR_ENV: &str = "LFRS_PROGRESS_DIR";
const SCEN_ENV: &str = "LFRS_PROGRESS_SCENARIO";

/// Each PE step (handshake, completion poll) gives up after this.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// The parent kills both PEs after this.
const PARENT_TIMEOUT: Duration = Duration::from_secs(90);
/// PE0's passive window: no libfabric call on its main thread.
const WINDOW: Duration = Duration::from_secs(2);
/// The progress thread's interval (the probe's N = 100 µs cell).
const PROGRESS_INTERVAL: Duration = Duration::from_micros(100);

const KEY: u64 = 0x11AB;
const WARM: u64 = 0x5741_524D; // "WARM"
const MAGIC: u64 = 0xD0D0_CAFE_F00D_0011;
/// The cntr scenario's operation count per kind (N writes + N reads).
const N_OPS: u64 = 8;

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

fn harness<T>(msg: String) -> Result<T, Fail> {
    Err(Fail::Harness(msg))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scenario {
    Thread,
    NoThread,
    Cntr,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::Thread => "thread",
            Scenario::NoThread => "none",
            Scenario::Cntr => "cntr",
        }
    }

    fn parse(s: &str) -> Scenario {
        match s {
            "thread" => Scenario::Thread,
            "none" => Scenario::NoThread,
            "cntr" => Scenario::Cntr,
            other => panic!("unknown scenario {other}"),
        }
    }
}

#[test]
fn passive_target_with_progress_handle_completes_dc_write_in_window() {
    dispatch(
        Scenario::Thread,
        "passive_target_with_progress_handle_completes_dc_write_in_window",
    );
}

#[test]
fn passive_target_without_progress_completes_dc_write_only_after_window() {
    dispatch(
        Scenario::NoThread,
        "passive_target_without_progress_completes_dc_write_only_after_window",
    );
}

#[test]
fn endpoint_cntr_with_write_read_bind_counts_exactly() {
    dispatch(
        Scenario::Cntr,
        "endpoint_cntr_with_write_read_bind_counts_exactly",
    );
}

fn dispatch(scenario: Scenario, test_name: &str) {
    match std::env::var(ROLE_ENV) {
        Ok(role) => {
            let scen = Scenario::parse(&std::env::var(SCEN_ENV).expect("scenario env"));
            assert_eq!(scen, scenario, "child filtered to the wrong test");
            run_pe(role.parse().expect("PE role must be 0 or 1"), scen);
        }
        Err(_) => run_parent(scenario, test_name),
    }
}

fn run_parent(scenario: Scenario, test_name: &str) {
    let dir = std::env::temp_dir().join(format!(
        "lfrs-progress-{}-{}",
        scenario.name(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("cannot create handshake dir");
    let exe = std::env::current_exe().expect("cannot find own test binary");

    let mut children = Vec::new();
    for role in 0..=1u32 {
        let out = File::create(dir.join(format!("pe{role}.stdout"))).expect("stdout file");
        let err = File::create(dir.join(format!("pe{role}.stderr"))).expect("stderr file");
        let child = Command::new(&exe)
            .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
            .env(ROLE_ENV, role.to_string())
            .env(DIR_ENV, &dir)
            .env(SCEN_ENV, scenario.name())
            .env("FI_PROVIDER", "tcp;ofi_rxm")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("cannot spawn PE child");
        children.push((role, child));
    }

    // Bounded wait: kill both PEs at the deadline.
    let deadline = Instant::now() + PARENT_TIMEOUT;
    let mut statuses = [None, None];
    while statuses.iter().any(Option::is_none) {
        for (i, (_, child)) in children.iter_mut().enumerate() {
            if statuses[i].is_none() {
                statuses[i] = child.try_wait().expect("try_wait");
            }
        }
        if Instant::now() > deadline {
            for (_, child) in children.iter_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let logs = collect_logs(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            panic!("PEs did not finish within {PARENT_TIMEOUT:?}; killed.\n{logs}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let logs = collect_logs(&dir);
    let mut failures = Vec::new();
    for (i, (role, _)) in children.iter().enumerate() {
        let status = statuses[i].expect("collected above");
        let stdout =
            std::fs::read_to_string(dir.join(format!("pe{role}.stdout"))).unwrap_or_default();
        if !status.success() || !stdout.contains(&format!("PE{role} OK\n")) {
            failures.push(format!("PE{role} {status}"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    if !failures.is_empty() {
        panic!("{}: {failures:?}\n{logs}", scenario.name());
    }
    eprintln!("{logs}");
}

fn collect_logs(dir: &Path) -> String {
    let mut s = String::new();
    for role in 0..=1 {
        for kind in ["stdout", "stderr"] {
            let text =
                std::fs::read_to_string(dir.join(format!("pe{role}.{kind}"))).unwrap_or_default();
            s.push_str(&format!("--- PE{role} {kind} ---\n{text}"));
        }
    }
    s
}

fn run_pe(role: u32, scenario: Scenario) -> ! {
    match pe_main(role, scenario) {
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

fn rma_caps() -> u64 {
    (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64
        | (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn put_marker(path: &Path, contents: &[u8]) -> Result<(), Fail> {
    // Write to a temp name and rename: the reader never sees a partial
    // file.
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents)
        .map_err(|e| Fail::Harness(format!("cannot write {tmp:?}: {e}")))?;
    std::fs::rename(&tmp, path).map_err(|e| Fail::Harness(format!("cannot rename {path:?}: {e}")))
}

fn wait_for_file(path: &Path) -> Result<Vec<u8>, Fail> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        if Instant::now() > deadline {
            return harness(format!("timed out waiting for {path:?}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The volatile read of a peer-written cell (provider DMA is invisible
/// to the abstract machine; the rma_amo_ping discipline).
fn cell(target: &[u64; 8], idx: usize) -> u64 {
    // SAFETY: idx < 8 at every call site; a plain aligned u64 read.
    unsafe { std::ptr::read_volatile(&target[idx]) }
}

fn pe_main(role: u32, scenario: Scenario) -> Result<(), Fail> {
    let dir: PathBuf = std::env::var(DIR_ENV)
        .map(Into::into)
        .map_err(|_| Fail::Harness("no handshake dir".into()))?;

    let window_scenario = scenario != Scenario::Cntr;
    let mut hints = Hints::new()
        .caps(rma_caps())
        .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
        .threading(Threading::Safe);
    if window_scenario {
        hints = hints.tx_op_flags(OpFlags::DELIVERY_COMPLETE);
    }
    let list = FabricInfo::get_with_hints(&hints)?;
    let info = list.first();
    raw_stderr(&format!(
        "PE{role}: provider {} threading {:?} data_progress {:?} tx_op_flags {}\n",
        info.provider(),
        info.threading(),
        info.data_progress(),
        info.tx_op_flags()
    ));
    // The premises every scenario rests on, asserted on the grant.
    if info.threading() != Threading::Safe {
        return harness(format!(
            "granted threading {:?}, need Safe",
            info.threading()
        ));
    }
    if info.data_progress() != Progress::Manual {
        return harness(format!(
            "granted data_progress {:?}: the passive scenarios need MANUAL",
            info.data_progress()
        ));
    }
    if window_scenario && !info.tx_op_flags().contains(OpFlags::DELIVERY_COMPLETE) {
        return harness(format!(
            "DELIVERY_COMPLETE hint not granted: tx_op_flags {}",
            info.tx_op_flags()
        ));
    }

    let fabric = Fabric::new(&info)?;
    let domain = Domain::new(&fabric, &info)?;
    assert_eq!(domain.threading(), Threading::Safe);
    assert_eq!(domain.data_progress(), Progress::Manual);
    let av = Av::new(&domain, &AvAttr::new())?;
    let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let tx_cntr = domain.cntr_open(&CntrAttr::new())?;
    let rx_cntr = domain.cntr_open(&CntrAttr::new())?;
    let ep = if scenario == Scenario::Cntr {
        domain.endpoint_cntr_with(
            &info,
            &av,
            &tx,
            &rx,
            &tx_cntr,
            CntrBind::WRITE | CntrBind::READ,
            &rx_cntr,
            CntrBind::RECV,
        )?
    } else {
        // The legacy constructor (what openshmem-rs uses): the progress
        // handle must work on its RX counter.
        domain.endpoint_cntr(&info, &av, &tx, &rx, &tx_cntr, &rx_cntr)?
    };

    put_marker(&marker(&dir, &format!("pe{role}.addr")), &ep.getname()?)?;
    let peer_name = wait_for_file(&marker(&dir, &format!("pe{}.addr", 1 - role)))?;
    let peer = av.insert(&peer_name)?;

    if role == 0 {
        let target = [0u64; 8];
        let attr = MrAttr::new(MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE).requested_key(KEY);
        // SAFETY: [u64; 8] is 64 readable bytes of `target`, borrowed
        // for its lifetime (the MR covers the original array).
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(target.as_ptr().cast(), 64) };
        let mr = domain.mr_regattr(bytes, &attr)?;
        if mr.key() != KEY {
            return harness(format!("requested key not honored: {:#x}", mr.key()));
        }
        put_marker(&marker(&dir, "key"), &mr.key().to_le_bytes())?;
        target_main(
            scenario, &dir, &domain, &tx, &rx, &tx_cntr, &rx_cntr, &target,
        )?;
        drop(mr);
    } else {
        let key = u64::from_le_bytes(
            wait_for_file(&marker(&dir, "key"))?
                .try_into()
                .map_err(|_| Fail::Harness("bad key file".into()))?,
        );
        initiator_main(scenario, &dir, &ep, peer, key, &tx, &rx, &tx_cntr, &rx_cntr)?;
    }
    Ok(())
}

/// One round of active progress on the target (what an active PE's
/// library calls do): read both counters and both CQs. Nothing is
/// posted by the target, so a CQ entry is a protocol bug.
fn active_progress(
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    tx_cntr: &libfabric_rs::Cntr<'_>,
    rx_cntr: &libfabric_rs::Cntr<'_>,
) -> Result<(), Fail> {
    tx_cntr.read();
    rx_cntr.read();
    if let Some(e) = tx.read_tagged()? {
        return harness(format!("unexpected target TX completion {e:?}"));
    }
    if let Some(e) = rx.read_tagged()? {
        return harness(format!("unexpected target RX completion {e:?}"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn target_main(
    scenario: Scenario,
    dir: &Path,
    domain: &Domain<'_>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    tx_cntr: &libfabric_rs::Cntr<'_>,
    rx_cntr: &libfabric_rs::Cntr<'_>,
    target: &[u64; 8],
) -> Result<(), Fail> {
    let done = marker(dir, "pe1.done");
    if scenario == Scenario::Cntr {
        // An ACTIVE target: progress until the initiator is done.
        let deadline = Instant::now() + STEP_TIMEOUT;
        while !done.exists() {
            active_progress(tx, rx, tx_cntr, rx_cntr)?;
            if Instant::now() > deadline {
                return harness("initiator never finished (cntr)".into());
            }
            std::thread::yield_now();
        }
        return check_initiator_verdict(&done);
    }

    // Warm-up while ACTIVE: the connection setup and the first write
    // need the target's progress (`probes/progress_probes.md` X1), so they stay out of the
    // window.
    let deadline = Instant::now() + STEP_TIMEOUT;
    while !(cell(target, 0) == WARM && marker(dir, "warm.done").exists()) {
        active_progress(tx, rx, tx_cntr, rx_cntr)?;
        if Instant::now() > deadline {
            return harness("warm-up never completed".into());
        }
        std::thread::yield_now();
    }

    let handle = if scenario == Scenario::Thread {
        Some(
            domain
                .progress_handle(rx_cntr)
                .ok_or_else(|| Fail::Harness("SAFE domain gave no ProgressHandle".into()))?,
        )
    } else {
        None
    };
    let stop = AtomicBool::new(false);
    let iterations = AtomicU64::new(0);
    let mut value_seen_in_window = false;
    let mut done_seen_in_window = false;
    let mut value_at_done = 0u64;

    std::thread::scope(|s| -> Result<(), Fail> {
        if let Some(handle) = handle {
            let stop = &stop;
            let iterations = &iterations;
            s.spawn(move || {
                let handle = handle;
                while !stop.load(Ordering::Relaxed) {
                    handle.progress();
                    iterations.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(PROGRESS_INTERVAL);
                }
            });
        }
        // The window: from here to `window.end` the main thread makes
        // NO libfabric call — only volatile loads of its own memory and
        // marker-file checks.
        put_marker(&marker(dir, "go"), b"go")?;
        let start = Instant::now();
        let mut last_fs = start;
        while start.elapsed() < WINDOW {
            if !value_seen_in_window && cell(target, 1) == MAGIC {
                value_seen_in_window = true;
            }
            if !done_seen_in_window && last_fs.elapsed() >= Duration::from_millis(1) {
                last_fs = Instant::now();
                if done.exists() {
                    done_seen_in_window = true;
                    // Delivery complete: at the initiator's completion
                    // the data is in target memory, so it must be
                    // visible no later than the completion marker.
                    value_at_done = cell(target, 1);
                }
            }
            std::hint::spin_loop();
        }
        // Marker BEFORE the first libfabric call after the window: the
        // initiator compares its completion against it.
        put_marker(&marker(dir, "window.end"), b"end")?;
        stop.store(true, Ordering::Relaxed);
        Ok(())
    })?;
    let iters = iterations.load(Ordering::Relaxed);
    raw_stderr(&format!(
        "PE0: window done: progress-thread iterations {iters}, value seen in window \
         {value_seen_in_window}, initiator completion seen in window {done_seen_in_window}\n"
    ));

    // Active again until the initiator reports.
    let deadline = Instant::now() + STEP_TIMEOUT;
    while !done.exists() {
        active_progress(tx, rx, tx_cntr, rx_cntr)?;
        if Instant::now() > deadline {
            return harness("initiator never completed after the window".into());
        }
        std::thread::yield_now();
    }
    if cell(target, 1) != MAGIC {
        return harness(format!("write never landed: cell {:#x}", cell(target, 1)));
    }

    match scenario {
        Scenario::Thread => {
            if iters == 0 {
                return harness("progress thread never ran".into());
            }
            if !value_seen_in_window {
                return harness(
                    "write did not land during the window despite the progress thread".into(),
                );
            }
            if !done_seen_in_window {
                return harness(
                    "initiator's DC completion did not arrive during the window".into(),
                );
            }
            if value_at_done != MAGIC {
                return harness(format!(
                    "initiator completed (DC) before the value was visible: {value_at_done:#x}"
                ));
            }
        }
        Scenario::NoThread => {
            if value_seen_in_window {
                return harness("write landed on a passive MANUAL target without progress".into());
            }
            if done_seen_in_window {
                return harness("DC completion arrived while the target made no calls".into());
            }
        }
        Scenario::Cntr => unreachable!(),
    }
    check_initiator_verdict(&done)
}

fn check_initiator_verdict(done: &Path) -> Result<(), Fail> {
    let verdict = std::fs::read_to_string(done).unwrap_or_default();
    if verdict.starts_with("ok") {
        Ok(())
    } else {
        harness(format!("initiator reported {verdict:?}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn initiator_main(
    scenario: Scenario,
    dir: &Path,
    ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
    peer: FiAddr,
    key: u64,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    tx_cntr: &libfabric_rs::Cntr<'_>,
    rx_cntr: &libfabric_rs::Cntr<'_>,
) -> Result<(), Fail> {
    let done = marker(dir, "pe1.done");
    let result = initiator_body(scenario, dir, ep, peer, key, tx, rx, tx_cntr, rx_cntr);
    let verdict = match &result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("failed: {e}"),
    };
    put_marker(&done, verdict.as_bytes())?;
    result
}

#[allow(clippy::too_many_arguments)]
fn initiator_body(
    scenario: Scenario,
    dir: &Path,
    ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
    peer: FiAddr,
    key: u64,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
    tx_cntr: &libfabric_rs::Cntr<'_>,
    rx_cntr: &libfabric_rs::Cntr<'_>,
) -> Result<(), Fail> {
    let mut ctx: u64 = 0;
    let ctx_ptr = &mut ctx as *mut u64 as *mut c_void;

    if scenario == Scenario::Cntr {
        if tx_cntr.read() != 0 {
            return harness("fresh TX counter is not 0".into());
        }
        for i in 0..N_OPS {
            let buf = (0xA000 + i).to_le_bytes();
            // SAFETY: `buf` stays alive and untouched until its
            // completion is read just below.
            post_retry(
                "write",
                || unsafe { ep.write(&buf, peer, 8 * (i % 8), key, ctx_ptr) },
                tx,
                rx,
            )?;
            wait_completion(tx, ctx_ptr, "write")?;
            let mut back = [0u8; 8];
            // SAFETY: `back` stays alive and untouched until its
            // completion is read just below.
            post_retry(
                "read",
                || unsafe { ep.read(&mut back, peer, 8 * (i % 8), key, ctx_ptr) },
                tx,
                rx,
            )?;
            wait_completion(tx, ctx_ptr, "read")?;
            if back != buf {
                return harness(format!("read-back {back:?} != written {buf:?}"));
            }
        }
        let want = 2 * N_OPS;
        // Every completion above was already read from the CQ; the
        // counter must have counted each one exactly once.
        let deadline = Instant::now() + Duration::from_secs(5);
        while tx_cntr.read() < want && Instant::now() < deadline {
            std::thread::yield_now();
        }
        // Settle: more progress must not move it further.
        for _ in 0..1000 {
            tx_cntr.read();
        }
        let got = tx_cntr.read();
        if got != want || tx_cntr.readerr() != 0 {
            return harness(format!(
                "TX counter bound WRITE|READ read {got} (errors {}) after {N_OPS} writes + {N_OPS} reads, want {want}",
                tx_cntr.readerr()
            ));
        }
        if rx_cntr.read() != 0 {
            return harness(format!("RX counter (RECV) counted {}", rx_cntr.read()));
        }
        raw_stderr(&format!(
            "PE1: TX counter (WRITE|READ) = {got} after {want} ops\n"
        ));
        return Ok(());
    }

    // Warm-up, target active: one DC write.
    let warm = WARM.to_le_bytes();
    // SAFETY: `warm` lives until its completion is read below.
    post_retry(
        "warm write",
        || unsafe { ep.write(&warm, peer, 0, key, ctx_ptr) },
        tx,
        rx,
    )?;
    wait_completion(tx, ctx_ptr, "warm write")?;
    put_marker(&marker(dir, "warm.done"), b"warm")?;

    wait_for_file(&marker(dir, "go"))?;
    let window_end = marker(dir, "window.end");
    if window_end.exists() {
        return harness("window already over when GO was seen".into());
    }
    let magic = MAGIC.to_le_bytes();
    let posted = Instant::now();
    // SAFETY: `magic` lives until its completion is read below.
    post_retry(
        "window write",
        || unsafe { ep.write(&magic, peer, 8, key, ctx_ptr) },
        tx,
        rx,
    )?;
    wait_completion(tx, ctx_ptr, "window write")?;
    let elapsed = posted.elapsed();
    let after_window = window_end.exists();
    raw_stderr(&format!(
        "PE1: DC write completed after {elapsed:?}; target window over at completion: {after_window}\n"
    ));
    match scenario {
        Scenario::Thread if after_window => {
            harness(format!("DC completion only after the window ({elapsed:?})"))
        }
        Scenario::NoThread if !after_window => harness(format!(
            "DC completion during the passive window ({elapsed:?}) without target progress"
        )),
        _ => Ok(()),
    }
}

/// Poll the TX CQ for the one outstanding operation's completion.
fn wait_completion(tx: &Cq<'_>, ctx: *mut c_void, what: &str) -> Result<(), Fail> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        match tx.read_tagged() {
            Ok(Some(e)) => {
                if e.op_context != ctx {
                    return harness(format!("{what}: completion for another context"));
                }
                return Ok(());
            }
            Ok(None) => {}
            Err(e) => {
                let detail = tx
                    .readerr()
                    .map(|x| format!(" ({x:?})"))
                    .unwrap_or_default();
                return harness(format!("{what}: CQ error {e}{detail}"));
            }
        }
        if Instant::now() > deadline {
            return harness(format!("timed out waiting for the {what} completion"));
        }
        std::thread::yield_now();
    }
}

const EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

/// Post, retrying `-FI_EAGAIN` with progress in between (the
/// rma_amo_ping pattern). One operation in flight at a time, so any
/// completion here is a protocol bug.
fn post_retry(
    what: &str,
    mut post: impl FnMut() -> Result<(), Error>,
    tx: &Cq<'_>,
    rx: &Cq<'_>,
) -> Result<(), Fail> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        match post() {
            Ok(()) => return Ok(()),
            Err(Error(e)) if e == EAGAIN => {
                if tx.read_tagged()?.is_some() || rx.read_tagged()?.is_some() {
                    return harness(format!("unexpected completion while retrying {what}"));
                }
                if Instant::now() > deadline {
                    return harness(format!("timed out retrying {what}"));
                }
                std::thread::yield_now();
            }
            Err(e) => return Err(Fail::Fi(e)),
        }
    }
}
