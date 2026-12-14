// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A `Send` progress handle for a background progress thread:
//! [`Domain::progress_handle`] and [`ProgressHandle`].
//!
//! # Why
//!
//! Under `FI_PROGRESS_MANUAL` (1.22.0 `tcp;ofi_rxm`'s default data
//! progress) a provider moves data only inside libfabric calls. A
//! target process that computes without calling libfabric does not
//! apply incoming RMA writes or atomics, and does not send the
//! delivery-complete acknowledgements its peers wait for. Measured on
//! 1.22.0 `tcp;ofi_rxm` (`probes/progress_probes.md` Q1b/Q3b): a delivery-complete
//! write to a passive target completed only after the target's 3 s
//! compute window, and with a target thread calling `fi_cntr_read`
//! every 100 µs it completed in about 200 µs.
//!
//! Every raw handle in this crate is pinned `!Send + !Sync`, so a
//! background thread cannot call `fi_cntr_read` through the [`Cntr`]
//! itself. [`ProgressHandle`] is the `Send` handle for a raw stack: it
//! can do exactly one thing (read the counter, which drives provider
//! progress), and it exists only when the domain's GRANTED threading
//! model is `FI_THREAD_SAFE`. (A program that wraps its domain in a
//! [`SafeDomain`](crate::safe::SafeDomain) instead gets `Sync`
//! counters, [`SafeCntr`](crate::safe::SafeCntr), and needs no
//! `ProgressHandle`.)
//!
//! # Why a counter and not a CQ
//!
//! There is deliberately no CQ variant. `fi_cq_read` CONSUMES
//! completions: a second reader would take entries out of the queue
//! that the owning thread correlates by context, and the owner would
//! never see them. `fi_cntr_read` only returns a number, so the
//! progress thread drives the provider without stealing anything. On
//! rxm both bindings drive progress equally well: a counter bound with
//! `FI_SEND` or with `FI_RECV` (`probes/progress_probes.md` Q3b).
//!
//! # The `'static` problem and the two patterns
//!
//! `std::thread::spawn` needs a `'static` closure, and a
//! `ProgressHandle<'c>` borrows its counter for `'c`. Two ways out:
//!
//! 1. **`std::thread::scope`**: spawn the progress thread inside a
//!    scope that the counter outlives (the example below). The scope
//!    joins the thread before the counter can drop.
//! 2. **Leak for the process lifetime**: `Box::leak` the [`Fabric`],
//!    [`Domain`] and the [`Cntr`] (the openshmem-rs backend already
//!    leaks its domain), so the counter is `&'static` and the handle
//!    is `ProgressHandle<'static>`, which `std::thread::spawn` accepts.
//!    The provider objects are then never closed; the process exit
//!    reclaims them.
//!
//! ```
//! use libfabric_rs::{CntrAttr, Domain, Fabric, FabricInfo, Hints, Threading};
//! use std::sync::atomic::{AtomicBool, Ordering};
//! use std::time::Duration;
//!
//! let hints = Hints::new().provider("tcp;ofi_rxm").threading(Threading::Safe);
//! let list = FabricInfo::get_with_hints(&hints).expect("fi_getinfo");
//! let info = list.first();
//! let fabric = Fabric::new(&info).expect("fi_fabric");
//! let domain = Domain::new(&fabric, &info).expect("fi_domain");
//! let cntr = domain.cntr_open(&CntrAttr::new()).expect("fi_cntr_open");
//! // In a real program the counter is bound to an endpoint
//! // (Domain::endpoint_cntr / endpoint_cntr_with) before progress
//! // matters; the reads below are valid either way.
//!
//! // `None` unless the provider GRANTED FI_THREAD_SAFE.
//! if let Some(handle) = domain.progress_handle(&cntr) {
//!     let stop = AtomicBool::new(false);
//!     std::thread::scope(|s| {
//!         s.spawn(|| {
//!             // `handle` moves into the thread (ProgressHandle: Send).
//!             let handle = handle;
//!             while !stop.load(Ordering::Relaxed) {
//!                 handle.progress();
//!                 std::thread::sleep(Duration::from_micros(100));
//!             }
//!         });
//!         // ... the owning thread computes, posts and reads its CQs ...
//!         std::thread::sleep(Duration::from_millis(5));
//!         stop.store(true, Ordering::Relaxed);
//!     }); // the scope joins the thread here, before `cntr` drops
//! }
//! ```
//!
//! The handle cannot outlive its counter:
//!
//! ```compile_fail,E0515
//! use libfabric_rs::{CntrAttr, Domain, ProgressHandle};
//! fn outlive<'d>(domain: &'d Domain<'d>) -> Option<ProgressHandle<'d>> {
//!     let cntr = domain.cntr_open(&CntrAttr::new()).unwrap();
//!     domain.progress_handle(&cntr) // returns a borrow of the local `cntr`
//! }
//! ```
//!
//! and a handle over a non-`'static` counter cannot go to
//! `std::thread::spawn` (use `std::thread::scope` or leak, above):
//!
//! ```compile_fail,E0597
//! use libfabric_rs::{CntrAttr, Domain};
//! fn spawn_borrowed(domain: &'static Domain<'static>) {
//!     let cntr = domain.cntr_open(&CntrAttr::new()).unwrap();
//!     let handle = domain.progress_handle(&cntr).unwrap();
//!     std::thread::spawn(move || {
//!         handle.progress();
//!     });
//! }
//! ```
//!
//! [`Fabric`]: crate::fabric::Fabric

use crate::cntr::Cntr;
use crate::domain::Domain;
use crate::gate::CloseGate;
use crate::hints::Threading;
use std::marker::PhantomData;

/// A handle that drives provider progress from another thread by
/// reading one counter (`fi_cntr_read`). Obtained from
/// [`Domain::progress_handle`], which returns it only when the
/// domain's granted threading is `FI_THREAD_SAFE`.
///
/// The handle is `Send` and NOT `Sync` (and not `Clone`). `Send` is
/// what the background-thread pattern needs: move the handle into the
/// progress thread. `Sync` would add sharing one handle among several
/// threads. The soundness argument below would cover that too
/// (`FI_THREAD_SAFE` serializes any number of threads), but it is a
/// promise no caller needs, since another handle is one
/// `progress_handle` call away. So it is not made, and the measured
/// shape stays one owner thread plus one progress thread per handle
/// (`probes/progress_probes.md` Q3c: 3 × 10⁶ concurrent operations clean on rxm).
///
/// See the [module docs](crate::progress) for the `'static` patterns.
pub struct ProgressHandle<'c> {
    /// The counter's `fid_cntr`. Only ever passed to `fi_cntr_read`.
    cntr: *mut fi_sys::bindings::fid_cntr,
    /// The counter's close gate ([`crate::gate`]), an `Arc` clone held
    /// shared across each `fi_cntr_read`: an endpoint bound to the
    /// counter cannot be brought up or closed while a progress call
    /// walks its list. A clone, not a pointer into the `Cntr`, so a
    /// move of the counter after a lifetime extension does not dangle
    /// it. The `fid_cntr` above still requires the counter itself not
    /// to move; the `'c` borrow enforces that in safe code.
    gate: CloseGate,
    /// The borrow of the [`Cntr`]: the handle cannot outlive the
    /// counter, and therefore not its domain or fabric either (the
    /// `Cntr` borrows its `Domain`, which borrows its `Fabric`).
    _cntr: PhantomData<&'c Cntr<'c>>,
}

// SAFETY: what keeps a `ProgressHandle` sound on another thread is
// four facts, each enforced by this crate, not by caller discipline:
//
// 1. The counter's domain has a CHECKED FI_THREAD_SAFE grant. The only
//    constructor, `Domain::progress_handle`, returns `Some` only when
//    `Domain::threading()` is `Threading::Safe` (the threading the
//    provider GRANTED in the `fi_info` record the domain was opened
//    with, recorded by `Domain::new`, not the application's hint), and
//    only for a counter whose recorded domain (`Cntr::domain_ptr`) IS
//    that domain. fi_domain(3) on FI_THREAD_SAFE: "A thread safe
//    serialization model allows a multi-threaded application to access
//    any allocated resources through any interface without
//    restriction." In 1.22 util terms: a SAFE domain's endpoints get a
//    real `ep->lock` (prov/util/src/util_ep.c installs OFI_LOCK_NOOP for
//    every other model), its CQs a real `cq_lock` (util_cq.c: NOOP for
//    DOMAIN/COMPLETION), its counters a real `ep_list_lock` (which
//    orders a counter's endpoint list, not the listed endpoints' close:
//    point 3).
// 2. What `fi_cntr_read` reaches stays inside that SAFE domain. The
//    1.22 providers differ in HOW a counter read progresses:
//    - shm and rxm counters install the util `ofi_cntr_progress`
//      (smr_cntr.c, rxm_domain.c): `ofi_cntr_read` calls it, it walks
//      the counter's `ep_list` and progresses EVERY bound endpoint, and
//      each of those writes into its own bound CQs, counters, AV and
//      srx. (`tcp;ofi_rxm` is this case: the counter is rxm's.)
//    - plain tcp's own counter does NOT walk `ep_list`: its read
//      (`xnet_cntr_read`, or `ofi_cntr_read` -> `xnet_cntr_progress`,
//      depending on the counter's wait object; prov/tcp/src/xnet_cq.c)
//      runs `xnet_progress` on the progress engine of the counter's
//      OWN domain (`xnet_cntr2_progress`, xnet.h).
//    Both shapes reach only the counter's domain and the endpoints
//    bound to the counter. (Other providers are not audited here; for
//    them the argument rests on point 1's FI_THREAD_SAFE promise plus
//    the crate-side bind check below, which is provider-independent.)
//    libfabric 1.22 does not check domains at
//    bind time (`ofi_ep_bind_cntr` accepts a counter of any domain on
//    the fabric; a SAFE counter bound to an FI_THREAD_DOMAIN endpoint
//    binds and enables on `tcp` and `shm`, `probes/progress_probes.md`
//    S3), so THIS CRATE does: every bind it performs refuses an object
//    of another domain with -FI_EINVAL before the libfabric bind call.
//    `Domain::endpoint*` (via `ep_bring_up`; `SafeDomain::endpoint*`
//    delegates to them) and the SEP AV and
//    context CQ binds refuse a foreign AV, CQ, counter or srx before
//    `fi_ep_bind` (`Domain::check_same_domain`); `Mr::bind_ep` refuses
//    a foreign endpoint before `fi_mr_bind` (`ensure_same_domain`; not
//    on the `fi_cntr_read` path, since in 1.22 util only
//    `ofi_ep_bind_cntr`, reached from `fi_ep_bind`, inserts into a
//    counter's `ep_list`, but checked so the rule has no exception).
//    The crate has no other bind path (and no unsafe cross-domain bind
//    either). Therefore every endpoint bound to the counter belongs to
//    the checked SAFE domain, and every object their progress touches
//    belongs to it (the fabric-scoped EQ excepted: util EQs always lock
//    a real mutex). It does not matter whether the bind happens before
//    or after the handle exists: every bind went through that check.
// 3. The handle BORROWS the counter (`'c`), and the borrow chain
//    `Cntr<'d>` -> `Domain<'f>` -> `Fabric` means none of the three can
//    be closed while the handle lives, so the fid is never dangling.
//    Endpoints bound to the counter may be built and closed on the
//    owner thread while the handle progresses (they borrow the counter
//    too, shared), and libfabric 1.22 does NOT order that: the
//    `ep_list_lock` `ofi_cntr_progress` holds across its walk
//    (util_cntr.c:281-294) orders the list only, while rxm closes an
//    endpoint's `msg_cq` (prov/rxm/src/rxm_ep.c:1236-1243) before
//    `ofi_endpoint_close` unlinks it (rxm_ep.c:1267,
//    util_ep.c:270-301), and `fi_ep_bind` links it (util_ep.c:160)
//    before `fi_enable` opens that `msg_cq` (rxm_ep.c:1571); a walk in
//    either window runs `rxm_ep_do_progress` on a freed or NULL
//    `msg_cq` (rxm_cq.c:1813; reproduced as a SIGSEGV on main by
//    `progress_handle_survives_endpoint_close`). This crate orders it:
//    `progress` holds the counter's close gate shared across the
//    `fi_cntr_read`, and every endpoint holds the gates of the counters
//    it binds exclusive across its bring-up and its close (src/gate.rs).
//    A scoped thread or a leaked counter (module docs) is the only way
//    to put the handle on another thread.
// 4. The handle only ever calls `fi_cntr_read`: read-only progress. It
//    consumes no completion (no CQ access), posts nothing, and the only
//    Rust-side state it touches is the counter's close gate, a
//    `std::sync::RwLock<()>` (point 3): `Cntr` and `Domain` keep no
//    other mutable Rust state a second thread could race on. Buffers
//    the provider writes during that progress (RMA read results,
//    receive buffers) are already
//    provider-owned until the owner READS their completion (each data
//    operation's unsafe CONTRACT), and under FI_THREAD_SAFE that read is
//    serialized after the progress call that filled them, which is the
//    happens-before the owner needs. It is the same situation as a
//    provider's own FI_PROGRESS_AUTO thread.
//
// Not `Sync` (see the type docs): sharing one handle across threads is
// not needed, so not promised. `Domain` and `Cntr` themselves stay
// `!Send + !Sync` (src/threading_assert.rs, crate-level compile_fail
// doctests): this impl is for the read-only handle only.
unsafe impl Send for ProgressHandle<'_> {}

impl ProgressHandle<'_> {
    /// Drive provider progress once by reading the counter
    /// (`fi_cntr_read`) and return its current value. Never blocks.
    /// On 1.22.0 rxm, `ofi_cntr_read` runs the counter's progress
    /// function (the bound endpoints' progress engine) before reading
    /// (prov/util/src/util_cntr.c). A plain-tcp counter's read instead
    /// runs the progress engine of the counter's own domain
    /// (`xnet_progress`, prov/tcp/src/xnet_cq.c).
    ///
    /// The value is informational: the counter keeps counting the
    /// operations bound to it, and the owning thread reads it the usual
    /// way.
    pub fn progress(&self) -> u64 {
        let _shared = self.gate.enter();
        // SAFETY: `self.cntr` is the live counter handle (borrowed for
        // 'c, so not closed); the call only reads counter state and runs
        // provider progress, which the FI_THREAD_SAFE grant checked at
        // construction serializes against every other thread, and the
        // gate held above keeps every endpoint on the counter's list
        // fully built until it returns (see the `unsafe impl Send`).
        unsafe { fi_sys::bindings::fi_shim_cntr_read(self.cntr) }
    }
}

/// The decision [`Domain::progress_handle`] makes from a domain's
/// GRANTED threading model: a cross-thread progress handle is sound
/// only under `FI_THREAD_SAFE`. Every other model (`DOMAIN`,
/// `COMPLETION`, `ENDPOINT`, `FID`, `UNSPEC`, an unknown value) makes
/// the application serialize some access itself, which a second thread
/// calling `fi_cntr_read` would break.
pub(crate) fn handle_allowed(granted: Threading) -> bool {
    granted == Threading::Safe
}

impl<'d> Domain<'d> {
    /// A `Send` handle that drives provider progress by reading `cntr`
    /// (`fi_cntr_read`) from another thread: the background progress
    /// thread a passive target needs under `FI_PROGRESS_MANUAL` (module
    /// docs).
    ///
    /// Returns `Some` ONLY when this domain's granted threading
    /// ([`Domain::threading`]) is [`Threading::Safe`], and `cntr` was
    /// opened on this domain. Otherwise `None`. Request
    /// `FI_THREAD_SAFE` with [`Hints::threading`](crate::hints::Hints::threading)
    /// (1.22.0 rxm grants it for every hint, `probes/progress_probes.md` S3).
    ///
    /// `cntr` should be bound to the endpoint whose progress matters
    /// ([`Domain::endpoint_cntr`] / [`Domain::endpoint_cntr_with`]):
    /// rxm's counter progress runs the endpoints bound to that counter.
    /// Those constructors refuse a counter (or AV, CQ, srx) of another
    /// domain with `-FI_EINVAL`, so the endpoints this handle
    /// progresses are always endpoints of this SAFE domain, whether
    /// they are bound before or after the handle is taken.
    pub fn progress_handle<'c>(&self, cntr: &'c Cntr<'_>) -> Option<ProgressHandle<'c>> {
        if !handle_allowed(self.threading()) {
            return None;
        }
        if !std::ptr::eq(cntr.domain_ptr(), self.as_ptr()) {
            // A counter from another domain: its domain's grant was
            // never checked here.
            return None;
        }
        Some(ProgressHandle {
            cntr: cntr.as_raw(),
            gate: cntr.gate().clone(),
            _cntr: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cntr::CntrAttr;
    use crate::fabric::Fabric;
    use crate::hints::Hints;
    use crate::info::FabricInfo;

    /// The decision function on every grant, mocked: no provider on
    /// this host grants less than FI_THREAD_SAFE through rxm (`probes/progress_probes.md` S3), so
    /// the `None` branch is tested here directly.
    #[test]
    fn handle_allowed_only_for_thread_safe() {
        assert!(handle_allowed(Threading::Safe));
        for t in [
            Threading::Unspec,
            Threading::Fid,
            Threading::Domain,
            Threading::Completion,
            Threading::Endpoint,
            Threading::Other(1 << 20),
        ] {
            assert!(!handle_allowed(t), "{t:?} must not allow a handle");
        }
    }

    /// Two infos of one provider on ONE fabric: an FI_THREAD_SAFE grant
    /// and an FI_THREAD_DOMAIN grant (plain `tcp` honors a DOMAIN hint
    /// on 1.22.0, probes/progress_probes.md S3).
    fn safe_and_domain_infos(prov: &str) -> (FabricInfo, FabricInfo) {
        let caps = (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64;
        let q = |t: Threading| {
            FabricInfo::get_with_hints(
                &Hints::new()
                    .caps(caps)
                    .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
                    .provider(prov)
                    .threading(t),
            )
            .unwrap_or_else(|e| panic!("{prov} {t:?} fi_getinfo: {e}"))
        };
        (q(Threading::Safe), q(Threading::Domain))
    }

    /// BLOCKING-1 regression (grok gate on 19d06d5): a counter of a
    /// SAFE domain must not reach an endpoint of a DOMAIN-threaded
    /// domain on the same fabric, or `ProgressHandle::progress` would
    /// progress an endpoint whose locks are no-ops. libfabric 1.22
    /// accepts that bind on plain `tcp` (probed); every endpoint
    /// constructor refuses it, and a foreign AV/CQ, with -FI_EINVAL.
    /// The handle is taken BEFORE the bind attempts (the order the
    /// reviewer used). The positive controls prove the weak domain can
    /// build endpoints, so the EINVALs are the crate's check.
    #[test]
    fn foreign_domain_binds_are_refused_on_tcp() {
        use crate::av::{Av, AvAttr};
        use crate::cntr::CntrBind;
        use crate::cq::{Cq, CqAttr, CqFormat};
        let einval = -(fi_sys::bindings::FI_EINVAL as i32);
        let (safe_list, weak_list) = safe_and_domain_infos("tcp");
        let safe_info = safe_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Safe)
            .expect("a plain tcp record granting FI_THREAD_SAFE");
        let weak_info = weak_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Domain)
            .expect("plain tcp grants FI_THREAD_DOMAIN when hinted (1.22.0)");
        let fabric = Fabric::new(&safe_info).expect("fi_fabric");
        let safe = Domain::new(&fabric, &safe_info).expect("SAFE fi_domain");
        let weak = Domain::new(&fabric, &weak_info).expect("DOMAIN fi_domain on the same fabric");
        assert_eq!(safe.threading(), Threading::Safe);
        assert_eq!(weak.threading(), Threading::Domain);

        let safe_cntr = safe.cntr_open(&CntrAttr::new()).expect("safe cntr");
        let weak_cntr = weak.cntr_open(&CntrAttr::new()).expect("weak cntr");
        // A live DOMAIN grant gets no handle (the None branch, real).
        assert!(weak.progress_handle(&weak_cntr).is_none());
        let handle = safe.progress_handle(&safe_cntr).expect("SAFE handle");

        let safe_av = Av::new(&safe, &AvAttr::new()).expect("safe av");
        let safe_cq = Cq::new(&safe, &CqAttr::new(CqFormat::Tagged)).expect("safe cq");
        let weak_av = Av::new(&weak, &AvAttr::new()).expect("weak av");
        let weak_tx = Cq::new(&weak, &CqAttr::new(CqFormat::Tagged)).expect("weak tx cq");
        let weak_rx = Cq::new(&weak, &CqAttr::new(CqFormat::Tagged)).expect("weak rx cq");

        let code = |r: Result<crate::ep::Ep<'_, '_, '_, '_, '_, '_, '_>, crate::error::Error>| {
            r.err().map(|e| e.0)
        };
        // The reviewer's case: a SAFE counter onto a DOMAIN endpoint.
        assert_eq!(
            code(
                weak.endpoint_cntr(
                    &weak_info, &weak_av, &weak_tx, &weak_rx, &safe_cntr, &weak_cntr
                )
            ),
            Some(einval),
            "endpoint_cntr took a foreign TX counter"
        );
        assert_eq!(
            code(weak.endpoint_cntr_with(
                &weak_info,
                &weak_av,
                &weak_tx,
                &weak_rx,
                &weak_cntr,
                CntrBind::SEND | CntrBind::WRITE | CntrBind::READ,
                &safe_cntr,
                CntrBind::RECV,
            )),
            Some(einval),
            "endpoint_cntr_with took a foreign RX counter"
        );
        // The reverse direction: a weak counter onto a SAFE endpoint.
        assert_eq!(
            code(
                safe.endpoint_cntr(
                    &safe_info, &safe_av, &safe_cq, &safe_cq, &weak_cntr, &safe_cntr
                )
            ),
            Some(einval),
            "a SAFE endpoint took a DOMAIN-domain counter"
        );
        // Foreign AV and foreign CQs (the progress path writes them).
        assert_eq!(
            code(weak.endpoint(&weak_info, &safe_av, &weak_tx, &weak_rx)),
            Some(einval),
            "foreign AV accepted"
        );
        assert_eq!(
            code(weak.endpoint(&weak_info, &weak_av, &safe_cq, &weak_rx)),
            Some(einval),
            "foreign TX CQ accepted"
        );
        assert_eq!(
            code(weak.endpoint(&weak_info, &weak_av, &weak_tx, &safe_cq)),
            Some(einval),
            "foreign RX CQ accepted"
        );

        // Positive controls: same-domain endpoints build on both.
        let weak_ep = weak
            .endpoint_cntr(
                &weak_info, &weak_av, &weak_tx, &weak_rx, &weak_cntr, &weak_cntr,
            )
            .expect("same-domain DOMAIN endpoint");
        let safe_ep = safe
            .endpoint_cntr(
                &safe_info, &safe_av, &safe_cq, &safe_cq, &safe_cntr, &safe_cntr,
            )
            .expect("same-domain SAFE endpoint");
        // The handle taken before the binds still progresses, now with
        // exactly one (same-domain) endpoint on its counter.
        assert_eq!(handle.progress(), 0);
        drop(safe_ep);
        drop(weak_ep);
    }

    /// `Mr::bind_ep` refuses an endpoint of another domain (issue #14):
    /// a SAFE and a DOMAIN plain-`tcp` domain on one fabric, an MR on
    /// each, an endpoint on each. Both cross pairs answer -FI_EINVAL
    /// from the crate's check. The same-domain controls answer
    /// -FI_ENOSYS: 1.22.0 tcp wires no MR bind op (`xnet_mr_fi_ops.bind
    /// = fi_no_bind`, prov/tcp/src/xnet_domain.c), so the provider would
    /// answer -FI_ENOSYS to the cross pairs too if `fi_mr_bind` were
    /// reached; the EINVALs are therefore the crate's refusal, made
    /// before any libfabric call.
    #[test]
    fn foreign_domain_mr_bind_is_refused_on_tcp() {
        use crate::av::{Av, AvAttr};
        use crate::cq::{Cq, CqAttr, CqFormat};
        use crate::mr::MrAccess;
        let einval = -(fi_sys::bindings::FI_EINVAL as i32);
        let enosys = -(fi_sys::bindings::FI_ENOSYS as i32);
        let (safe_list, weak_list) = safe_and_domain_infos("tcp");
        let safe_info = safe_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Safe)
            .expect("a plain tcp record granting FI_THREAD_SAFE");
        let weak_info = weak_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Domain)
            .expect("plain tcp grants FI_THREAD_DOMAIN when hinted (1.22.0)");
        let fabric = Fabric::new(&safe_info).expect("fi_fabric");
        let safe = Domain::new(&fabric, &safe_info).expect("SAFE fi_domain");
        let weak = Domain::new(&fabric, &weak_info).expect("DOMAIN fi_domain on the same fabric");
        assert_eq!(safe.threading(), Threading::Safe);
        assert_eq!(weak.threading(), Threading::Domain);

        let safe_av = Av::new(&safe, &AvAttr::new()).expect("safe av");
        let safe_cq = Cq::new(&safe, &CqAttr::new(CqFormat::Tagged)).expect("safe cq");
        let weak_av = Av::new(&weak, &AvAttr::new()).expect("weak av");
        let weak_cq = Cq::new(&weak, &CqAttr::new(CqFormat::Tagged)).expect("weak cq");
        let safe_ep = safe
            .endpoint(&safe_info, &safe_av, &safe_cq, &safe_cq)
            .expect("same-domain SAFE endpoint");
        let weak_ep = weak
            .endpoint(&weak_info, &weak_av, &weak_cq, &weak_cq)
            .expect("same-domain DOMAIN endpoint");

        let access = MrAccess::READ | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE;
        let buf_safe = [0u8; 64];
        let buf_weak = [0u8; 64];
        let code = |r: Result<
            crate::mr::MrEp<'_, '_, '_, '_, '_, '_, '_, '_>,
            crate::error::Error,
        >| { r.err().map(|e| e.0) };

        // Cross pairs, both directions: the crate's -FI_EINVAL.
        let mr = safe.mr_reg(&buf_safe, access, 1).expect("safe fi_mr_reg");
        assert_eq!(
            code(mr.bind_ep(&weak_ep)),
            Some(einval),
            "a SAFE-domain MR bound to a DOMAIN-domain endpoint"
        );
        let mr = weak.mr_reg(&buf_weak, access, 2).expect("weak fi_mr_reg");
        assert_eq!(
            code(mr.bind_ep(&safe_ep)),
            Some(einval),
            "a DOMAIN-domain MR bound to a SAFE-domain endpoint"
        );

        // Same-domain controls: the check lets them through to
        // fi_mr_bind, and tcp's own answer comes back.
        let mr = safe.mr_reg(&buf_safe, access, 3).expect("safe fi_mr_reg");
        assert_eq!(
            code(mr.bind_ep(&safe_ep)),
            Some(enosys),
            "same-domain SAFE bind must reach fi_mr_bind (tcp: -FI_ENOSYS)"
        );
        let mr = weak.mr_reg(&buf_weak, access, 4).expect("weak fi_mr_reg");
        assert_eq!(
            code(mr.bind_ep(&weak_ep)),
            Some(enosys),
            "same-domain DOMAIN bind must reach fi_mr_bind (tcp: -FI_ENOSYS)"
        );
        drop(safe_ep);
        drop(weak_ep);
    }

    /// One sockets RDM info, or `None` (loud skip) without sockets.
    fn sockets_info() -> Option<FabricInfo> {
        let caps = (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64;
        match FabricInfo::get_with_hints(
            &Hints::new()
                .caps(caps)
                .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
                .provider("sockets"),
        ) {
            Ok(list) => Some(list),
            Err(e) => {
                eprintln!("SKIP: no sockets provider here ({e})");
                None
            }
        }
    }

    /// The srx bind refuses a foreign domain. Raw 1.22.0 `sockets`
    /// ACCEPTS a foreign srx (measured with the crate check disabled,
    /// probes/progress_probes.md S3), so this assertion is the crate's
    /// check. Its own fabric: on 1.22.0 sockets, a SEP created on a
    /// domain after an srx endpoint came up and went down there
    /// segfaults in the provider's progress thread (pre-existing,
    /// reproduced on main a768035), so the SEP test runs separately.
    #[test]
    fn foreign_domain_srx_bind_is_refused_on_sockets() {
        use crate::av::{Av, AvAttr};
        use crate::cq::{Cq, CqAttr, CqFormat};
        let einval = -(fi_sys::bindings::FI_EINVAL as i32);
        let Some(list) = sockets_info() else { return };
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let a = Domain::new(&fabric, &info).expect("domain a");
        let b = Domain::new(&fabric, &info).expect("domain b");
        let av_b = Av::new(&b, &AvAttr::new()).expect("av b");
        let tx_b = Cq::new(&b, &CqAttr::new(CqFormat::Tagged)).expect("tx cq b");
        let rx_b = Cq::new(&b, &CqAttr::new(CqFormat::Tagged)).expect("rx cq b");
        let srx_a = a.srx_context(&info).expect("srx on domain a");
        let srx_b = b.srx_context(&info).expect("srx on domain b");
        assert_eq!(
            b.endpoint_srx(&info, &av_b, &tx_b, &rx_b, &srx_a)
                .err()
                .map(|e| e.0),
            Some(einval),
            "endpoint_srx took a foreign srx"
        );
        let ep = b
            .endpoint_srx(&info, &av_b, &tx_b, &rx_b, &srx_b)
            .expect("same-domain srx endpoint");
        drop(ep);
    }

    /// The SEP binds (AV at `scalable_ep`, CQ at `tx_context` /
    /// `rx_context`) refuse a foreign domain too. Scalable endpoints are
    /// live only on `sockets` (sep.rs matrix). Raw sockets refuses the
    /// foreign AV itself but not a foreign context CQ.
    #[test]
    fn foreign_domain_sep_binds_are_refused_on_sockets() {
        use crate::av::{Av, AvAttr};
        use crate::cq::{Cq, CqAttr, CqFormat};
        let einval = -(fi_sys::bindings::FI_EINVAL as i32);
        let Some(list) = sockets_info() else { return };
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let a = Domain::new(&fabric, &info).expect("domain a");
        let b = Domain::new(&fabric, &info).expect("domain b");
        let av_a = Av::new(&a, &AvAttr::new()).expect("av a");
        let av_b = Av::new(&b, &AvAttr::new()).expect("av b");
        let cq_a = Cq::new(&a, &CqAttr::new(CqFormat::Tagged)).expect("cq a");
        let tx_b = Cq::new(&b, &CqAttr::new(CqFormat::Tagged)).expect("tx cq b");
        let rx_b = Cq::new(&b, &CqAttr::new(CqFormat::Tagged)).expect("rx cq b");
        assert_eq!(
            b.scalable_ep(&info, &av_a, 1, 1).err().map(|e| e.0),
            Some(einval),
            "scalable_ep took a foreign AV"
        );
        let sep = b.scalable_ep(&info, &av_b, 1, 1).expect("same-domain sep");
        assert_eq!(sep.tx_context(0, &cq_a).err().map(|e| e.0), Some(einval));
        assert_eq!(sep.rx_context(0, &cq_a).err().map(|e| e.0), Some(einval));
        let tx = sep.tx_context(0, &tx_b).expect("same-domain tx ctx");
        let rx = sep.rx_context(0, &rx_b).expect("same-domain rx ctx");
        drop((tx, rx));
    }

    /// Child body (minor note 4 of the PR #18 gate): a `ProgressHandle`
    /// progresses a raw SAFE `tcp;ofi_rxm` counter from a scoped thread
    /// while the owning thread drops (and, the next round, builds) a
    /// raw endpoint bound to that counter. The raw `Ep` is `!Send`, but
    /// it never leaves the owner thread: this compiles on main. Same
    /// rxm window as `safe::tests::ep_drop_race_body`
    /// (prov/rxm/src/rxm_ep.c:1236-1267, prov/util/src/util_cntr.c:281-294).
    #[test]
    #[ignore = "child process of progress_handle_survives_endpoint_close"]
    fn race_child_progress_handle_vs_ep_close() {
        use crate::av::{Av, AvAttr};
        use crate::cntr::CntrBind;
        use crate::cq::{Cq, CqAttr, CqFormat};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        if !crate::testing::in_race_child() {
            eprintln!("race body: run only as a child (testing::run_child)");
            return;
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
        let domain = Domain::new(&fabric, &info).expect("fi_domain");
        let av = Av::new(&domain, &AvAttr::new()).expect("av");
        let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        let cntr = domain.cntr_open(&CntrAttr::new()).expect("cntr");
        for round in 0..200 {
            let handle = domain.progress_handle(&cntr).expect("SAFE handle");
            let stop = AtomicBool::new(false);
            let calls = AtomicU64::new(0);
            std::thread::scope(|s| {
                let (stop, calls) = (&stop, &calls);
                s.spawn(move || {
                    let handle = handle;
                    while !stop.load(Ordering::Acquire) {
                        let _ = handle.progress();
                        calls.fetch_add(1, Ordering::Release);
                    }
                });
                while calls.load(Ordering::Acquire) < 4 {
                    std::hint::spin_loop();
                }
                let ep = domain
                    .endpoint_cntr_with(
                        &info,
                        &av,
                        &tx,
                        &rx,
                        &cntr,
                        CntrBind::SEND | CntrBind::WRITE | CntrBind::READ,
                        &cntr,
                        CntrBind::RECV,
                    )
                    .expect("raw SAFE endpoint");
                drop(ep);
                stop.store(true, Ordering::Release);
            });
            if round % 50 == 0 {
                eprintln!(
                    "round {round}: {} racing calls",
                    calls.load(Ordering::Relaxed)
                );
            }
        }
    }

    /// Minor note 4 of the PR #18 gate, a pre-existing hole in the
    /// `Send` `ProgressHandle`: an endpoint bound to the handle's
    /// counter, built and closed on the owner thread while the handle
    /// progresses on another, must not be a use-after-free. Child
    /// process, so a SIGSEGV is a test failure.
    #[test]
    fn progress_handle_survives_endpoint_close() {
        crate::testing::run_child(
            "progress::tests::race_child_progress_handle_vs_ep_close",
            std::time::Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// End to end on a real domain: `tcp;ofi_rxm` grants
    /// FI_THREAD_SAFE, the handle exists, progresses from a scoped
    /// thread and reads the counter's value; a counter from a SECOND
    /// domain is refused.
    #[test]
    fn progress_handle_on_safe_domain_and_foreign_counter_refused() {
        let hints = Hints::new()
            .provider("tcp;ofi_rxm")
            .threading(Threading::Safe);
        let list = FabricInfo::get_with_hints(&hints).expect("tcp;ofi_rxm fi_getinfo");
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let domain = Domain::new(&fabric, &info).expect("fi_domain");
        assert_eq!(domain.threading(), Threading::Safe);
        let cntr = domain.cntr_open(&CntrAttr::new()).expect("fi_cntr_open");
        cntr.add(7).expect("fi_cntr_add");
        let handle = domain
            .progress_handle(&cntr)
            .expect("SAFE grant gives a handle");
        let seen = std::thread::scope(|s| {
            s.spawn(move || {
                let mut v = 0;
                for _ in 0..10 {
                    v = handle.progress();
                }
                v
            })
            .join()
            .unwrap()
        });
        assert_eq!(seen, 7);

        let other = Domain::new(&fabric, &info).expect("second fi_domain");
        assert!(
            other.progress_handle(&cntr).is_none(),
            "a counter from another domain must be refused"
        );
    }
}
