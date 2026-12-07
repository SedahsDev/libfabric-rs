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
//! Every handle in this crate is pinned `!Send + !Sync`, so a
//! background thread cannot call `fi_cntr_read` through the [`Cntr`]
//! itself. [`ProgressHandle`] is the one `Send` type: it can do exactly
//! one thing (read the counter, which drives provider progress), and
//! it exists only when the domain's GRANTED threading model is
//! `FI_THREAD_SAFE`.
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
    /// The borrow of the [`Cntr`]: the handle cannot outlive the
    /// counter, and therefore not its domain or fabric either (the
    /// `Cntr` borrows its `Domain`, which borrows its `Fabric`).
    _cntr: PhantomData<&'c Cntr<'c>>,
}

// SAFETY: what keeps a `ProgressHandle` sound on another thread is
// three facts, each enforced by this type, not by caller discipline:
//
// 1. The FI_THREAD_SAFE grant is CHECKED AT RUNTIME. The only
//    constructor, `Domain::progress_handle`, returns `Some` only when
//    `Domain::threading()` is `Threading::Safe`: the threading the
//    provider GRANTED in the `fi_info` record the domain was opened
//    with (recorded by `Domain::new`), not the application's hint. It
//    also refuses a counter that was opened on a different domain, so
//    the checked grant is the one that governs this counter.
//    fi_domain(3) on FI_THREAD_SAFE: "A thread safe serialization model
//    allows a multi-threaded application to access any allocated
//    resources through any interface without restriction." So the
//    provider serializes this thread's `fi_cntr_read` against every
//    call the owning thread makes on the domain's objects (posts, CQ
//    reads, counter ops, closes of other objects).
// 2. The handle BORROWS the counter (`'c`). The `Cntr`, its `Domain`
//    and `Fabric` cannot be closed while the handle lives, so the fid
//    is never dangling. A scoped thread or a leaked counter (module
//    docs) is the only way to get it onto another thread.
// 3. The handle only ever calls `fi_cntr_read`: read-only progress. It
//    consumes no completion (no CQ access), posts nothing and touches
//    no Rust-side state: `Cntr` and `Domain` keep no mutable Rust state
//    a second thread could race on. Buffers the provider writes during
//    that progress (RMA read results, receive buffers) are already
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
    /// (prov/util/src/util_cntr.c).
    ///
    /// The value is informational: the counter keeps counting the
    /// operations bound to it, and the owning thread reads it the usual
    /// way.
    pub fn progress(&self) -> u64 {
        // SAFETY: `self.cntr` is the live counter handle (borrowed for
        // 'c, so not closed); the call only reads counter state and runs
        // provider progress, which the FI_THREAD_SAFE grant checked at
        // construction serializes against every other thread (see the
        // `unsafe impl Send` above).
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
