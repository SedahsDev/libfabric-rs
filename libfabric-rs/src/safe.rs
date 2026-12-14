// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A thread-safe domain: [`SafeDomain`] and the `Send + Sync` handles
//! it hands out ([`SafeAv`], [`SafeCq`], [`SafeCntr`], [`SafeEp`]).
//!
//! # Why
//!
//! Every raw handle in this crate ([`Domain`], [`Ep`], [`Cq`],
//! [`Cntr`], [`Av`], ...) is pinned `!Send + !Sync`
//! (`src/threading_assert.rs`): libfabric's `FI_THREAD_*` models are
//! application contracts, and a raw wrapper does not know which one the
//! domain was opened under. An OpenSHMEM `SHMEM_THREAD_MULTIPLE`
//! program (openshmem-rs, slice 26) needs the opposite: several user
//! threads posting on one endpoint, reading one CQ and progressing one
//! counter at the same time, with no crate lock.
//!
//! `FI_THREAD_SAFE` is the libfabric model that permits exactly that.
//! fi_domain(3) (1.22.0 `man/fi_domain.3.md:297-301`): "A thread safe
//! serialization model allows a multi-threaded application to access
//! any allocated resources through any interface without restriction."
//! [`SafeDomain::new`] takes a [`Domain`] whose GRANTED threading
//! ([`Domain::threading`], read back from the provider's `fi_info`
//! record at [`Domain::new`], not the application's hint) is
//! [`Threading::Safe`], and refuses every other grant. Every handle it
//! hands out is `Send + Sync`.
//!
//! What this module does NOT change: the raw types keep their
//! `!Send + !Sync` pins, and [`ProgressHandle`](crate::progress::ProgressHandle)
//! stays `Send` and not `Sync`. A `SafeDomain` user does not need a
//! `ProgressHandle`: a [`SafeCntr`] is itself `Sync`, and
//! [`SafeCntr::progress`] is the same `fi_cntr_read`.
//!
//! # The handles
//!
//! | Handle | Opened by | Calls it makes |
//! |---|---|---|
//! | [`SafeAv`] | [`SafeDomain::av_open`] | `fi_av_insert`, `fi_av_lookup`, `fi_av_straddr` |
//! | [`SafeCq`] | [`SafeDomain::cq_open`] | `fi_cq_read`, `fi_cq_readerr` |
//! | [`SafeCntr`] | [`SafeDomain::cntr_open`] | `fi_cntr_read`/`readerr`/`add`/`set`/`wait` |
//! | [`SafeEp`] | [`SafeDomain::endpoint`], [`SafeDomain::endpoint_cntr_with`] | `fi_getname`, tagged, RMA and atomic data ops, `*_atomicvalid` |
//!
//! [`SafeDomain::mr_reg`] / [`SafeDomain::mr_regattr`] return a plain
//! [`Mr`] (`!Send + !Sync`): the region's key travels by value
//! ([`Mr::key`]), and the registered memory is the CONTRACT on `Mr`,
//! not something a `Sync` wrapper could add.
//!
//! # Semantics that do not change across threads
//!
//! - **A CQ read consumes.** Any thread may read a [`SafeCq`]. Whichever
//!   thread reads an entry owns it; a thread that waits for "its"
//!   completion must route entries by `op_context` itself (the same
//!   reason [`ProgressHandle`](crate::progress::ProgressHandle) has no
//!   CQ variant). For progress without consuming, use
//!   [`SafeCntr::progress`].
//! - **The data-operation contracts are per buffer, not per thread.**
//!   [`SafeEp::write`] and friends keep the unsafe CONTRACT of the raw
//!   [`Ep`] operation: the buffer stays valid until the completion with
//!   that `context` has been read from the TX CQ. If another thread
//!   reads that completion, the thread that then reuses the buffer
//!   needs a happens-before edge with that read (its own read, or the
//!   program's own synchronization after it).
//! - **[`SafeCntr::wait`] holds no lock across the wait** where 1.22.0
//!   installs the util wait: `ofi_cntr_wait` loops progress, check,
//!   `fi_wait` with a bounded quantum (`prov/util/src/util_cntr.c:143-183`).
//!   rxm counters get it outside rxm's passthru mode
//!   (`prov/rxm/src/rxm_domain.c:287-301`), and so do plain tcp's
//!   counters unless opened with `FI_WAIT_NONE` (an `FI_WAIT_UNSPEC`
//!   counter on a SAFE tcp domain becomes `FI_WAIT_FD`,
//!   `prov/tcp/src/xnet_cq.c:460-478`). A [`CntrWait::None`] counter is
//!   refused by [`SafeCntr::wait`] (`-FI_ENOSYS`, no libfabric call):
//!   fi_cntr(3) makes that wait invalid and util answers `-FI_ENOSYS`
//!   (`util_cntr.c:358-362`, `src/enosys.c:503-506`), but 1.22.0 plain
//!   tcp installs `xnet_cntr_ops` for it, whose comment asks that no
//!   other thread update the counter or wait on it in parallel
//!   (`xnet_cq.c:422-426`). With the wait refused, what is left of
//!   those ops is `ofi_atomic` updates that skip the wait-object signal
//!   and reads that run the locked progress (`xnet_cq.c:333-389`).
//! - **On plain tcp a counter's wait object can start a provider
//!   thread.** `xnet_cntr_open` adds the progress fd to an
//!   `FI_WAIT_FD` counter's wait set, but for any other wait object
//!   except `FI_WAIT_NONE` (a [`CntrWait::Yield`] counter, or `FD`
//!   without epoll) it calls `xnet_start_progress`
//!   (`xnet_cq.c:477-488`): tcp's own progress thread then runs for the
//!   domain, and data moves without any application call. An rxm
//!   counter starts none itself, but in rxm's passthru mode it opens a
//!   tcp counter with the same attributes (`rxm_domain.c:292-298`).
//!
//! # Endpoint bring-up and close
//!
//! A [`SafeEp`] can be built and dropped on any thread while other
//! threads keep calling the AV, CQs and counters it binds. libfabric
//! 1.22.0 does not order that itself (rxm frees an endpoint's internal
//! CQ before taking it off its CQs' and counters' lists, and links it
//! into them before that CQ exists; `src/gate.rs` has the source
//! lines), so this crate does: every [`SafeAv`], [`SafeCq`] and
//! [`SafeCntr`] method holds that object's close gate shared for its
//! libfabric call, and an endpoint's bring-up and close hold the gates
//! of everything it binds exclusive. Consequences:
//!
//! - Calls on one CQ or counter stay concurrent with each other. The
//!   gate is per object, not per domain: threads on different CQs never
//!   share one, and the endpoint data operations ([`SafeEp::write`] and
//!   friends) take none.
//! - Building or dropping an endpoint waits for the calls in flight on
//!   its AV, CQs and counters to return, and new calls there wait for
//!   it. [`SafeCntr::wait`] waits in slices of at most 10 ms, so a
//!   waiter holds up a close for one slice, not for its whole timeout.
//!
//! # Lifetimes
//!
//! Every handle borrows the `SafeDomain` (`'d`), and a [`SafeEp`]
//! borrows the AV, CQs and counters it is bound to (`'r`), so the
//! close order is borrow-checked exactly as for the raw types. Sharing
//! with `std::thread::scope` needs nothing else. For
//! `std::thread::spawn`, leak the [`Fabric`] and the `SafeDomain` (and
//! the handles) for the process lifetime, the pattern openshmem-rs
//! already uses for its raw domain.
//!
//! ```
//! use libfabric_rs::{
//!     AvAttr, CntrAttr, CntrBind, CqAttr, CqFormat, Domain, Fabric, FabricInfo, Hints,
//!     SafeDomain, Threading,
//! };
//!
//! let hints = Hints::new().provider("tcp;ofi_rxm").threading(Threading::Safe);
//! let list = FabricInfo::get_with_hints(&hints).expect("fi_getinfo");
//! let info = list.first();
//! let fabric = Fabric::new(&info).expect("fi_fabric");
//! let domain = Domain::new(&fabric, &info).expect("fi_domain");
//! // Refused (and handed back) unless the provider GRANTED FI_THREAD_SAFE.
//! let safe = match SafeDomain::new(domain) {
//!     Ok(safe) => safe,
//!     Err(refused) => {
//!         eprintln!("granted {:?}, not FI_THREAD_SAFE", refused.granted());
//!         return;
//!     }
//! };
//! let av = safe.av_open(&AvAttr::new()).expect("fi_av_open");
//! let cq = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("fi_cq_open");
//! let cntr = safe.cntr_open(&CntrAttr::new()).expect("fi_cntr_open");
//! let ep = safe
//!     .endpoint_cntr_with(&info, &av, &cq, &cq, &cntr, CntrBind::SEND | CntrBind::WRITE,
//!                         &cntr, CntrBind::RECV)
//!     .expect("endpoint");
//! std::thread::scope(|s| {
//!     // Two threads progress the same counter; a third could post on `ep`.
//!     s.spawn(|| cntr.progress());
//!     s.spawn(|| cntr.progress());
//!     s.spawn(|| ep.getname().expect("fi_getname"));
//! });
//! ```
//!
//! # Pins
//!
//! A domain that already has raw objects open on it cannot be wrapped:
//! [`SafeDomain::new`] takes the [`Domain`] by value, and a borrowed
//! value cannot move. So every object opened on a `SafeDomain`'s domain
//! was opened through the `SafeDomain`.
//!
//! ```compile_fail,E0505
//! use libfabric_rs::{CqAttr, CqFormat, Cq, Domain, Fabric, Info, SafeDomain};
//! fn wrap_with_a_live_cq(fabric: &Fabric, info: &Info<'_>) {
//!     let domain = Domain::new(fabric, info).unwrap();
//!     let cq = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).unwrap();
//!     let _safe = SafeDomain::new(domain); // moves `domain` while `cq` borrows it
//!     drop(cq);
//! }
//! ```
//!
//! The raw handle inside a safe one is not reachable, so it cannot be
//! bound by a raw constructor or shared as a raw `&Cntr`:
//!
//! ```compile_fail,E0616
//! use libfabric_rs::{Cntr, SafeCntr};
//! fn raw<'a>(cntr: &'a SafeCntr<'a>) -> &'a Cntr<'a> {
//!     &cntr.cntr
//! }
//! ```
//!
//! ```compile_fail,E0616
//! use libfabric_rs::{Domain, SafeDomain};
//! fn raw<'a>(safe: &'a SafeDomain<'a>) -> &'a Domain<'a> {
//!     &safe.domain
//! }
//! ```
//!
//! An endpoint cannot outlive the counter it is bound to:
//!
//! ```compile_fail,E0515
//! use libfabric_rs::{CntrAttr, CntrBind, Info, SafeAv, SafeCq, SafeDomain, SafeEp};
//! fn outlive<'d>(
//!     safe: &'d SafeDomain<'d>,
//!     info: &Info<'_>,
//!     av: &'d SafeAv<'d>,
//!     cq: &'d SafeCq<'d>,
//! ) -> SafeEp<'d, 'd> {
//!     let cntr = safe.cntr_open(&CntrAttr::new()).unwrap();
//!     safe.endpoint_cntr_with(info, av, cq, cq, &cntr, CntrBind::WRITE, &cntr, CntrBind::RECV)
//!         .unwrap()
//! }
//! ```
//!
//! [`Fabric`]: crate::fabric::Fabric

use crate::atomic::{AtomicElem, AtomicOp, CompareAtomicOp, FetchAtomicOp};
use crate::av::{Av, AvAttr, FiAddr};
use crate::cntr::{Cntr, CntrAttr, CntrBind, CntrWait};
use crate::cq::{Cq, CqAttr, CqErrEntry, TaggedEntry};
use crate::domain::Domain;
use crate::ep::Ep;
use crate::error::Error;
use crate::hints::{Progress, Threading};
use crate::info::{Info, MrMode};
use crate::mr::{Mr, MrAccess, MrAttr};
use std::os::raw::c_void;

/// A [`Domain`] whose granted threading model is `FI_THREAD_SAFE`,
/// checked at construction. `Send + Sync`, and so is every handle it
/// opens (module docs).
///
/// SAFETY: this type KEEPS sole ownership of the wrapped `Domain`
/// (closed in the `Domain`'s `Drop`, after every handle that borrows
/// this `SafeDomain` has dropped), and the fact checked by
/// [`SafeDomain::new`]: the domain's granted threading is
/// [`Threading::Safe`]. The raw domain is never handed out, so every
/// AV, CQ, counter and endpoint on it is opened through the methods
/// below, as a `Send + Sync` handle of this module. The CONTRACT it
/// demands is the one the borrow checker enforces: nothing opened on
/// it outlives it.
pub struct SafeDomain<'f> {
    domain: Domain<'f>,
}

/// The refusal of [`SafeDomain::new`]: the domain's granted threading
/// is not `FI_THREAD_SAFE`. Carries the domain back unchanged
/// ([`NotThreadSafe::into_domain`]) so the caller can fall back to a
/// lower thread level on the same domain. `!Send + !Sync`, like the
/// [`Domain`] it holds.
pub struct NotThreadSafe<'f> {
    domain: Domain<'f>,
}

impl<'f> NotThreadSafe<'f> {
    /// The threading model the provider granted instead.
    pub fn granted(&self) -> Threading {
        self.domain.threading()
    }

    /// The refused domain, unchanged and still open.
    pub fn into_domain(self) -> Domain<'f> {
        self.domain
    }
}

impl std::fmt::Debug for NotThreadSafe<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotThreadSafe")
            .field("granted", &self.granted())
            .finish()
    }
}

impl std::fmt::Display for NotThreadSafe<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "domain granted threading {:?}, not FI_THREAD_SAFE",
            self.granted()
        )
    }
}

impl std::error::Error for NotThreadSafe<'_> {}

/// The decision [`SafeDomain::new`] makes from a granted threading
/// model. Only `FI_THREAD_SAFE` lets any thread call any interface
/// (fi_domain(3)); every other model, including `FI_THREAD_UNSPEC` and
/// a value this crate does not name, leaves some serialization to the
/// application.
pub(crate) fn grant_is_thread_safe(granted: Threading) -> bool {
    granted == Threading::Safe
}

/// `Ok` when `info`'s `domain_attr.threading` is `FI_THREAD_SAFE`,
/// `-FI_EINVAL` otherwise, checked by both `SafeDomain` endpoint
/// constructors before any libfabric call. `fi_endpoint` takes the
/// `fi_info` too, and an endpoint built from a weaker record would mix
/// two threading values on one object. The util endpoint picks its lock
/// from the DOMAIN's threading (`prov/util/src/util_ep.c:250-252`), so
/// on the audited providers this changes nothing; it keeps the argument
/// from depending on how an unaudited provider reads the record.
fn ensure_safe_info(info: &Info<'_>) -> Result<(), Error> {
    if grant_is_thread_safe(info.threading()) {
        Ok(())
    } else {
        Err(Error(-(fi_sys::bindings::FI_EINVAL as i32)))
    }
}

impl<'f> SafeDomain<'f> {
    /// Wrap `domain` if its GRANTED threading ([`Domain::threading`]) is
    /// [`Threading::Safe`]. Otherwise the domain comes back in the error,
    /// unchanged ([`NotThreadSafe::into_domain`]).
    ///
    /// Taking the domain by value is part of the soundness argument: a
    /// domain with live raw objects is borrowed and cannot move here
    /// (module docs, the `E0505` pin), so after this call every object
    /// on the domain is opened through the `SafeDomain`.
    ///
    /// Request the grant with
    /// [`Hints::threading`](crate::hints::Hints::threading)`(Threading::Safe)`.
    /// 1.22.0 `tcp;ofi_rxm` grants SAFE for every hint on Beast
    /// (`probes/progress_probes.md` S3); plain `tcp` grants
    /// `FI_THREAD_DOMAIN` when that is hinted, which this refuses.
    pub fn new(domain: Domain<'f>) -> Result<SafeDomain<'f>, NotThreadSafe<'f>> {
        if grant_is_thread_safe(domain.threading()) {
            Ok(SafeDomain { domain })
        } else {
            Err(NotThreadSafe { domain })
        }
    }

    /// Always [`Threading::Safe`]: the grant [`SafeDomain::new`] checked.
    pub fn threading(&self) -> Threading {
        self.domain.threading()
    }

    /// The granted data progress model ([`Domain::data_progress`]).
    pub fn data_progress(&self) -> Progress {
        self.domain.data_progress()
    }

    /// The domain's memory-registration mode ([`Domain::mr_mode`]).
    pub fn mr_mode(&self) -> MrMode {
        self.domain.mr_mode()
    }

    /// Open an address vector on this domain (`fi_av_open`), as a
    /// `Send + Sync` [`SafeAv`].
    pub fn av_open(&self, attr: &AvAttr) -> Result<SafeAv<'_>, Error> {
        Ok(SafeAv {
            av: Av::new(&self.domain, attr)?,
        })
    }

    /// Open a completion queue on this domain (`fi_cq_open`), as a
    /// `Send + Sync` [`SafeCq`].
    pub fn cq_open(&self, attr: &CqAttr) -> Result<SafeCq<'_>, Error> {
        Ok(SafeCq {
            cq: Cq::new(&self.domain, attr)?,
        })
    }

    /// Open a completion counter on this domain (`fi_cntr_open`), as a
    /// `Send + Sync` [`SafeCntr`].
    pub fn cntr_open(&self, attr: &CntrAttr) -> Result<SafeCntr<'_>, Error> {
        Ok(SafeCntr {
            cntr: self.domain.cntr_open(attr)?,
            wait: attr.wait_obj(),
        })
    }

    /// Create an enabled endpoint bound to `av` and the TX/RX CQs
    /// ([`Domain::endpoint`]), as a `Send + Sync` [`SafeEp`].
    ///
    /// The resources must come from THIS `SafeDomain`: one from another
    /// domain (even another `SafeDomain`) is refused with `-FI_EINVAL`
    /// before any libfabric call, the check every endpoint bring-up in
    /// this crate runs. So is an `info` whose threading is not
    /// [`Threading::Safe`]: `fi_endpoint` reads that record too.
    pub fn endpoint<'d, 'r>(
        &'d self,
        info: &Info<'_>,
        av: &'r SafeAv<'d>,
        tx: &'r SafeCq<'d>,
        rx: &'r SafeCq<'d>,
    ) -> Result<SafeEp<'d, 'r>, Error> {
        ensure_safe_info(info)?;
        Ok(SafeEp {
            ep: self.domain.endpoint(info, &av.av, &tx.cq, &rx.cq)?,
        })
    }

    /// Like [`SafeDomain::endpoint`], also binding `tx_cntr` with
    /// `tx_bind` and `rx_cntr` with `rx_bind` before `fi_enable`
    /// ([`Domain::endpoint_cntr_with`]). For a TX counter that counts
    /// one-sided operations, bind `CntrBind::WRITE | CntrBind::READ`:
    /// `FI_SEND` alone never counts RMA or atomic completions. The same
    /// `-FI_EINVAL` checks apply, the same-domain one to both counters.
    #[allow(clippy::too_many_arguments)]
    pub fn endpoint_cntr_with<'d, 'r>(
        &'d self,
        info: &Info<'_>,
        av: &'r SafeAv<'d>,
        tx: &'r SafeCq<'d>,
        rx: &'r SafeCq<'d>,
        tx_cntr: &'r SafeCntr<'d>,
        tx_bind: CntrBind,
        rx_cntr: &'r SafeCntr<'d>,
        rx_bind: CntrBind,
    ) -> Result<SafeEp<'d, 'r>, Error> {
        ensure_safe_info(info)?;
        Ok(SafeEp {
            ep: self.domain.endpoint_cntr_with(
                info,
                &av.av,
                &tx.cq,
                &rx.cq,
                &tx_cntr.cntr,
                tx_bind,
                &rx_cntr.cntr,
                rx_bind,
            )?,
        })
    }

    /// Register memory on this domain ([`Domain::mr_reg`]). The returned
    /// [`Mr`] is the raw, `!Send + !Sync` region: its key and descriptor
    /// travel by value, and its CONTRACT (the buffer outlives the
    /// registration) is unchanged.
    pub fn mr_reg(
        &self,
        buf: &[u8],
        access: MrAccess,
        requested_key: u64,
    ) -> Result<Mr<'_>, Error> {
        self.domain.mr_reg(buf, access, requested_key)
    }

    /// Register memory from full attributes ([`Domain::mr_regattr`]);
    /// as for [`SafeDomain::mr_reg`].
    pub fn mr_regattr(&self, buf: &[u8], attr: &MrAttr) -> Result<Mr<'_>, Error> {
        self.domain.mr_regattr(buf, attr)
    }
}

/// An address vector of a [`SafeDomain`]: [`Av`], `Send + Sync`.
pub struct SafeAv<'d> {
    av: Av<'d>,
}

impl SafeAv<'_> {
    /// [`Av::insert`] (`fi_av_insert`, one address).
    pub fn insert(&self, addr: &[u8]) -> Result<FiAddr, Error> {
        let _shared = self.av.gate().enter();
        self.av.insert(addr)
    }

    /// [`Av::lookup`] (`fi_av_lookup`).
    pub fn lookup(&self, addr: FiAddr) -> Result<Vec<u8>, Error> {
        let _shared = self.av.gate().enter();
        self.av.lookup(addr)
    }

    /// [`Av::straddr`] (`fi_av_straddr`).
    pub fn straddr(&self, addr: &[u8]) -> Result<String, Error> {
        let _shared = self.av.gate().enter();
        self.av.straddr(addr)
    }
}

/// A completion queue of a [`SafeDomain`]: [`Cq`], `Send + Sync`.
///
/// A read CONSUMES the entry it returns, whichever thread reads it
/// (module docs).
pub struct SafeCq<'d> {
    cq: Cq<'d>,
}

impl SafeCq<'_> {
    /// [`Cq::read_tagged`] (`fi_cq_read`, one entry, polling). Also the
    /// progress call of a `FI_PROGRESS_MANUAL` domain. Panics on a CQ
    /// not opened with [`CqFormat::Tagged`](crate::cq::CqFormat::Tagged),
    /// as the raw call does.
    pub fn read_tagged(&self) -> Result<Option<TaggedEntry>, Error> {
        let _shared = self.cq.gate().enter();
        self.cq.read_tagged()
    }

    /// [`Cq::readerr`] (`fi_cq_readerr`, polling).
    pub fn readerr(&self) -> Result<CqErrEntry, Error> {
        let _shared = self.cq.gate().enter();
        self.cq.readerr()
    }
}

/// A completion counter of a [`SafeDomain`]: [`Cntr`], `Send + Sync`.
///
/// Any number of threads may call [`SafeCntr::progress`] at once; that
/// is the background-progress lever of a `FI_PROGRESS_MANUAL` domain
/// without a [`ProgressHandle`](crate::progress::ProgressHandle).
pub struct SafeCntr<'d> {
    cntr: Cntr<'d>,
    /// The wait object REQUESTED at [`SafeDomain::cntr_open`]:
    /// [`SafeCntr::wait`] refuses a [`CntrWait::None`] counter before
    /// calling libfabric. It is not re-read from the provider: a
    /// provider that rewrites its C copy of the attribute (1.22.0 shm
    /// turns `FI_WAIT_UNSPEC` into `FI_WAIT_YIELD`,
    /// prov/shm/src/smr_cntr.c:42-43) is not visible here. On the
    /// audited providers the request decides the dangerous install:
    /// plain tcp installs its no-parallel-waiter ops only for an
    /// explicit `FI_WAIT_NONE` (prov/tcp/src/xnet_cq.c:477-478).
    wait: CntrWait,
}

/// The longest single `fi_cntr_wait` [`SafeCntr::wait`] makes while
/// holding the counter's close gate: an endpoint close on that counter
/// waits at most this long (plus the call in flight) for a waiter.
const WAIT_SLICE_MS: u64 = 10;

impl SafeCntr<'_> {
    /// Drive provider progress by reading the counter (`fi_cntr_read`)
    /// and return its value. The same call as [`SafeCntr::read`], named
    /// for the progress-thread use. Never blocks. On 1.22.0 rxm and shm
    /// it progresses every endpoint bound to this counter
    /// (`ofi_cntr_progress`, `prov/util/src/util_cntr.c:281-294`); on
    /// plain tcp it runs the progress engine of this counter's own
    /// domain (`xnet_cntr_read`, `prov/tcp/src/xnet_cq.c:333-340`).
    pub fn progress(&self) -> u64 {
        let _shared = self.cntr.gate().enter();
        self.cntr.read()
    }

    /// [`Cntr::read`] (`fi_cntr_read`): the current value, after a
    /// progress round (see [`SafeCntr::progress`]).
    pub fn read(&self) -> u64 {
        let _shared = self.cntr.gate().enter();
        self.cntr.read()
    }

    /// [`Cntr::readerr`] (`fi_cntr_readerr`). Also a progress round on
    /// util counters (`ofi_cntr_readerr`, util_cntr.c:82-90).
    pub fn readerr(&self) -> u64 {
        let _shared = self.cntr.gate().enter();
        self.cntr.readerr()
    }

    /// [`Cntr::add`] (`fi_cntr_add`).
    pub fn add(&self, value: u64) -> Result<(), Error> {
        let _shared = self.cntr.gate().enter();
        self.cntr.add(value)
    }

    /// [`Cntr::set`] (`fi_cntr_set`). The fi_cntr(3) caveat of the raw
    /// call holds, and across threads it is sharper: a `set` racing
    /// completions or another thread's `add` can lose them.
    pub fn set(&self, value: u64) -> Result<(), Error> {
        let _shared = self.cntr.gate().enter();
        self.cntr.set(value)
    }

    /// [`Cntr::wait`] (`fi_cntr_wait`): block until the value reaches
    /// `threshold` or `timeout_ms` elapses (negative: no timeout).
    /// Holds no libfabric lock across the wait on the audited providers,
    /// so other threads keep using the counter and its endpoints
    /// (module docs).
    ///
    /// The wait is made of `fi_cntr_wait` calls of at most 10 ms, each
    /// holding the counter's close gate, and it continues while a slice
    /// times out before `timeout_ms` does. So an endpoint close or
    /// bring-up on this counter waits at most one slice for a waiter,
    /// instead of the whole timeout.
    ///
    /// A counter opened with [`CntrWait::None`] is refused with
    /// `-FI_ENOSYS` before any libfabric call: fi_cntr(3) makes that
    /// wait invalid, and 1.22.0 plain tcp's ops table for such a counter
    /// assumes no thread waits in parallel (module docs).
    pub fn wait(&self, threshold: u64, timeout_ms: i32) -> Result<(), Error> {
        use std::time::{Duration, Instant};
        if self.wait == CntrWait::None {
            return Err(Error(-(fi_sys::bindings::FI_ENOSYS as i32)));
        }
        let etimedout = -(fi_sys::bindings::FI_ETIMEDOUT as i32);
        let deadline = u64::try_from(timeout_ms)
            .ok()
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        loop {
            let slice = match deadline {
                None => WAIT_SLICE_MS,
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now()).as_micros();
                    // Round up, so a sub-millisecond remainder still waits.
                    u64::try_from(left.div_ceil(1000))
                        .unwrap_or(WAIT_SLICE_MS)
                        .min(WAIT_SLICE_MS)
                }
            };
            let result = {
                let _shared = self.cntr.gate().enter();
                // `slice` <= WAIT_SLICE_MS, so the cast is lossless.
                self.cntr.wait(threshold, slice as i32)
            };
            match result {
                Err(e) if e.0 == etimedout && deadline.map_or(true, |d| Instant::now() < d) => {}
                other => return other,
            }
        }
    }
}

/// An enabled endpoint of a [`SafeDomain`]: [`Ep`], `Send + Sync`.
/// `'d` is the `SafeDomain` borrow, `'r` the borrow of the
/// [`SafeAv`], [`SafeCq`]s and [`SafeCntr`]s it is bound to.
///
/// Every data operation is the raw [`Ep`] operation with its CONTRACT
/// unchanged; see the module docs for what "the completion has been
/// read" means when another thread reads it.
pub struct SafeEp<'d, 'r> {
    ep: Ep<'d, 'r, 'r, 'r, 'r, 'd, 'd>,
}

impl SafeEp<'_, '_> {
    /// [`Ep::getname`] (`fi_getname`).
    pub fn getname(&self) -> Result<Vec<u8>, Error> {
        self.ep.getname()
    }

    /// [`Ep::tsend`] (`fi_tsend`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::tsend`].
    pub unsafe fn tsend(
        &self,
        buf: &[u8],
        dest: FiAddr,
        tag: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::tsend's CONTRACT (this fn's own).
        unsafe { self.ep.tsend(buf, dest, tag, context) }
    }

    /// [`Ep::trecv`] (`fi_trecv`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::trecv`].
    pub unsafe fn trecv(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        tag: u64,
        ignore: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::trecv's CONTRACT (this fn's own).
        unsafe { self.ep.trecv(buf, src, tag, ignore, context) }
    }

    /// [`Ep::tinject`] (`fi_tinject`): no send completion.
    pub fn tinject(&self, buf: &[u8], dest: FiAddr, tag: u64) -> Result<(), Error> {
        self.ep.tinject(buf, dest, tag)
    }

    /// [`Ep::write`] (`fi_write`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::write`].
    pub unsafe fn write(
        &self,
        buf: &[u8],
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::write's CONTRACT (this fn's own).
        unsafe { self.ep.write(buf, dest, remote_addr, mr_key, context) }
    }

    /// [`Ep::read`] (`fi_read`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::read`].
    pub unsafe fn read(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::read's CONTRACT (this fn's own).
        unsafe { self.ep.read(buf, src, remote_addr, mr_key, context) }
    }

    /// [`Ep::inject_write`] (`fi_inject_write`): no send completion.
    pub fn inject_write(
        &self,
        buf: &[u8],
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
    ) -> Result<(), Error> {
        self.ep.inject_write(buf, dest, remote_addr, mr_key)
    }

    /// [`Ep::atomic`] (`fi_atomic`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::atomic`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn atomic<T: AtomicElem>(
        &self,
        operands: &[T],
        op: AtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::atomic's CONTRACT (this fn's own).
        unsafe {
            self.ep
                .atomic(operands, op, dest, remote_addr, mr_key, context)
        }
    }

    /// [`Ep::fetch_atomic`] (`fi_fetch_atomic`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::fetch_atomic`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn fetch_atomic<T: AtomicElem>(
        &self,
        operands: &[T],
        results: &mut [T],
        op: FetchAtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::fetch_atomic's CONTRACT (this
        // fn's own).
        unsafe {
            self.ep
                .fetch_atomic(operands, results, op, dest, remote_addr, mr_key, context)
        }
    }

    /// [`Ep::compare_atomic`] (`fi_compare_atomic`).
    ///
    /// # Safety
    ///
    /// The CONTRACT of [`Ep::compare_atomic`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn compare_atomic<T: AtomicElem>(
        &self,
        values: &[T],
        compares: &[T],
        results: &mut [T],
        op: CompareAtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: the caller keeps Ep::compare_atomic's CONTRACT (this
        // fn's own).
        unsafe {
            self.ep.compare_atomic(
                values,
                compares,
                results,
                op,
                dest,
                remote_addr,
                mr_key,
                context,
            )
        }
    }

    /// [`Ep::atomic_valid`] (`fi_atomicvalid`).
    pub fn atomic_valid<T: AtomicElem>(&self, op: AtomicOp) -> Result<usize, Error> {
        self.ep.atomic_valid::<T>(op)
    }

    /// [`Ep::fetch_atomic_valid`] (`fi_fetch_atomicvalid`).
    pub fn fetch_atomic_valid<T: AtomicElem>(&self, op: FetchAtomicOp) -> Result<usize, Error> {
        self.ep.fetch_atomic_valid::<T>(op)
    }

    /// [`Ep::compare_atomic_valid`] (`fi_compare_atomicvalid`).
    pub fn compare_atomic_valid<T: AtomicElem>(&self, op: CompareAtomicOp) -> Result<usize, Error> {
        self.ep.compare_atomic_valid::<T>(op)
    }
}

// SAFETY (all ten impls below): the Send + Sync promise rests on four
// facts, each enforced by this crate, plus the provider's own promise.
//
// 1. A CHECKED FI_THREAD_SAFE grant. `SafeDomain::new` is the only
//    constructor of a `SafeDomain`, and it refuses any domain whose
//    `Domain::threading()` is not `Threading::Safe`. That value is the
//    threading of the `fi_info` record the domain was opened from,
//    recorded by `Domain::new`: on an fi_getinfo record it is the
//    provider's grant, not the application's hint. fi_domain(3)
//    (1.22.0 man/fi_domain.3.md:297-301): FI_THREAD_SAFE "allows a
//    multi-threaded application to access any allocated resources
//    through any interface without restriction". Control interfaces
//    (open, bind, close) are thread safe under every model unless
//    control progress is FI_PROGRESS_CONTROL_UNIFIED (fi_domain.3.md:
//    241-243), and under SAFE they are covered by the SAFE model either
//    way. The promise is the provider's; this crate checks that it was
//    made. What the audited 1.22.0 sources do with it (evidence, not a
//    claim that every call takes a lock):
//    - util endpoints get a real `ep->lock` only under SAFE
//      (prov/util/src/util_ep.c:250-252), and rxm's endpoint progress
//      runs under it (prov/rxm/src/rxm_cq.c:1857-1862). The CQ, counter
//      and AV `ep_list_lock`s are real mutexes for every model except
//      DOMAIN/COMPLETION with CONTROL_UNIFIED (include/ofi_util.h:
//      1375-1380; util_cq.c:740-742, util_cntr.c:394-396,
//      util_av.c:558-560), and the util AV `lock` is always a mutex
//      (util_av.c:547). A util CQ's `cq_lock` follows the domain's lock
//      type under SAFE (util_cq.c:730-736): a mutex on rxm
//      (rxm_domain.c:897-898), OFI_LOCK_NONE on plain tcp
//      (xnet_domain.c:233-234), where tcp serializes instead with its
//      progress `active_lock`, a mutex for RDM endpoints under every
//      threading model (xnet_progress.c:1783-1806) and taken around CQ
//      reads, counter progress and MR registration (xnet_cq.c:41-66,
//      xnet_progress.c:1566-1571, xnet_domain.c:64-122).
//    - Some calls take no lock and need none: counter values are
//      `ofi_atomic` loads/adds (util_cntr.c:72-80, xnet_cq.c:333-389),
//      and rxm's `fi_getname` and `fi_*atomicvalid` are queries of
//      fixed state (rxm_ep.c:379-385, rxm_atomic.c:538-550).
//    Providers not audited here rest on fi_domain(3)'s promise alone.
// 2. Everything a call reaches belongs to that SAFE domain. A handle's
//    C calls reach its own object and, through progress, the objects
//    bound to it. On rxm and shm a CQ read or counter read progresses
//    every endpoint on that CQ's/counter's `ep_list` (util_cq.c:263-292
//    and 516-525, util_cntr.c:72-80 and 281-294), and each endpoint
//    writes its bound CQs, counters and AV; on plain tcp both run the
//    progress engine of the object's own domain instead (xnet_cq.c:
//    41-52 and 79-84, 333-340). Binds into the util lists happen only
//    in `fi_ep_bind` (util_ep.c:40-67, 102-160), so the question is
//    what safe code can bind to whom:
//    - The raw objects inside these handles are private (the E0616
//      pins) and the raw `Domain` is never handed out, so no raw
//      constructor can bind a `SafeCq`/`SafeCntr`/`SafeAv`, and no raw
//      endpoint, CQ, counter, AV or srx can be opened on the SAFE
//      domain. `SafeDomain::new` takes the `Domain` by value, so no raw
//      object opened before the wrap can be alive (E0505 pin).
//    - The only binds are `SafeDomain::endpoint*`, which go through
//      `Domain::endpoint*` -> `ep_bring_up`: every resource whose
//      domain is not the endpoint's is refused with -FI_EINVAL before
//      any libfabric call (`Domain::check_same_domain`), so a resource
//      of another `SafeDomain`, or of any weaker domain, is never
//      bound. They bind no srx and no EQ (no fabric-scoped object), and
//      they refuse an `fi_info` whose threading is not SAFE
//      (`ensure_safe_info`), so no endpoint is created from a weaker
//      record on the SAFE domain.
//    - `mr_reg`/`mr_regattr` return a raw `Mr`; `Mr::bind_ep` needs a
//      raw `Ep`, which no `SafeEp` lends, and refuses a foreign one
//      anyway (`ensure_same_domain`).
//    Therefore every endpoint on a `SafeCq`'s or `SafeCntr`'s list is a
//    `SafeEp` of the same SAFE domain, and every object such progress
//    touches is in that domain. Nothing can be attached after the check
//    either: there is no later bind path. The one call that reaches
//    past the domain is its close: util `ofi_domain_close` unlinks the
//    domain from the fabric's list under `fabric->lock`
//    (util_domain.c:84-86), always a mutex (util_fabric.c:64), the
//    lock `ofi_domain_init` takes when another domain opens on the
//    same fabric (util_domain.c:156-158).
// 3. No Rust-side state can race. The wrapped `Domain`, `Av`, `Cq`,
//    `Cntr` and `Ep` hold their fid and values written once at
//    construction (domain identity, grant, format, the collective-caps
//    bit, an endpoint's set of gate `Arc`s); every method takes
//    `&self` and only passes them to libfabric. The one piece of shared
//    Rust state is each AV/CQ/counter's close gate, an
//    `Arc<RwLock<()>>` (point 4): the endpoint stores clones, so a move
//    of the object (including after a lifetime transmute) does not
//    dangle the lock. `SafeCntr::wait` reads a plain
//    field. Lifetimes are the raw types' borrows: an `Ep` cannot
//    outlive its AV/CQs/counters, a handle cannot outlive its
//    `SafeDomain`, so no fid is used after its close. The raw `Ep`
//    holds `PhantomData<&Av>` etc. and `Arc` clones of its bound
//    objects' gates (the `Arc` is `Send + Sync`; the fid pointer is
//    this endpoint's own handle). Those borrows are of the private
//    inner objects of `Sync` safe handles (the `'r` borrow), so sending
//    the borrow is sending a `&SafeAv`/`&SafeCq`/`&SafeCntr`, which is
//    `Send`.
// 4. No call is inside libfabric on an object while an endpoint on its
//    list is half-built or being closed. libfabric 1.22.0 does NOT
//    order this itself: the `ep_list_lock` a CQ or counter progress
//    walk holds (util_cq.c:516-529, util_cntr.c:281-294) only orders
//    the list, not the listed endpoint's state. rxm closes an
//    endpoint's `msg_cq` (rxm_ep.c:1236-1243) before
//    `ofi_endpoint_close` unlinks it (rxm_ep.c:1267, util_ep.c:270-301),
//    and `fi_ep_bind` links it (util_ep.c:67, 160) before `fi_enable`
//    opens that `msg_cq` (rxm_ep.c:1571), so a concurrent walk runs
//    `rxm_ep_do_progress` on a freed or NULL `msg_cq` (rxm_cq.c:1813;
//    reproduced as SIGSEGVs, `safe::tests::safe_ep_*`). shm frees its
//    srx before the unlink (smr_ep.c:847-855) and walks the AV's list
//    with no lock held on insert (smr_av.c:94, 130-137). The crate
//    orders it instead, with the close gates (src/gate.rs): every
//    `SafeAv`/`SafeCq`/`SafeCntr` method holds its object's gate shared
//    across its libfabric call; `ep_bring_up` holds the gates of every
//    bound AV/CQ/counter exclusive from the first `fi_ep_bind` to the
//    end of `fi_enable` (or the failure-path close), and `Ep`'s Drop
//    holds them exclusive across `fi_close`. Calls that take no gate do
//    not reach another endpoint through these lists: a `SafeEp`'s own
//    methods borrow it, so it cannot drop under them, and on rxm they
//    progress only that endpoint (rxm_rma.c:235-237). The domain-wide
//    progress engines of plain tcp and of the tcp msg domain under rxm
//    reach other endpoints only under the provider's own progress lock,
//    which those endpoints' close paths take (src/gate.rs, "The other
//    close paths"). AV/CQ/counter/domain closes follow every bound
//    endpoint and every borrow; MRs leave the key map under the
//    key-check lock before they are freed (src/gate.rs).
//
// Buffers named by the unsafe data operations are the caller's
// CONTRACT, unchanged (module docs: the happens-before rule when
// another thread reads the completion). The raw types keep their
// `!Send + !Sync` pins (src/threading_assert.rs): these impls are for
// the wrappers only.
unsafe impl Send for SafeDomain<'_> {}
unsafe impl Sync for SafeDomain<'_> {}
unsafe impl Send for SafeAv<'_> {}
unsafe impl Sync for SafeAv<'_> {}
unsafe impl Send for SafeCq<'_> {}
unsafe impl Sync for SafeCq<'_> {}
unsafe impl Send for SafeCntr<'_> {}
unsafe impl Sync for SafeCntr<'_> {}
unsafe impl Send for SafeEp<'_, '_> {}
unsafe impl Sync for SafeEp<'_, '_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cq::CqFormat;
    use crate::fabric::Fabric;
    use crate::hints::Hints;
    use crate::info::FabricInfo;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    const FI_EAGAIN: i32 = -(fi_sys::bindings::FI_EAGAIN as i32);

    fn tagged_caps() -> u64 {
        (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64
    }

    fn rma_caps() -> u64 {
        tagged_caps() | (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64
    }

    /// The decision on every grant, mocked: only SAFE passes.
    #[test]
    fn grant_is_thread_safe_only_for_safe() {
        assert!(grant_is_thread_safe(Threading::Safe));
        for t in [
            Threading::Unspec,
            Threading::Fid,
            Threading::Domain,
            Threading::Completion,
            Threading::Endpoint,
            Threading::Other(1 << 20),
        ] {
            assert!(!grant_is_thread_safe(t), "{t:?} must be refused");
        }
    }

    /// A plain `tcp` record with the given GRANTED threading (1.22.0
    /// plain tcp honors a DOMAIN hint, probes/progress_probes.md S3).
    fn tcp_list(t: Threading) -> FabricInfo {
        FabricInfo::get_with_hints(
            &Hints::new()
                .caps(tagged_caps())
                .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
                .provider("tcp")
                .threading(t),
        )
        .unwrap_or_else(|e| panic!("tcp {t:?} fi_getinfo: {e}"))
    }

    /// A live FI_THREAD_DOMAIN grant is refused, and the domain comes
    /// back open and usable; a live SAFE grant on the same provider and
    /// fabric is accepted, and refuses to build an endpoint from the
    /// DOMAIN record.
    #[test]
    fn new_refuses_a_domain_grant_and_hands_the_domain_back() {
        let weak_list = tcp_list(Threading::Domain);
        let weak_info = weak_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Domain)
            .expect("plain tcp grants FI_THREAD_DOMAIN when hinted (1.22.0)");
        let safe_list = tcp_list(Threading::Safe);
        let safe_info = safe_list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Safe)
            .expect("a plain tcp record granting FI_THREAD_SAFE");
        let fabric = Fabric::new(&weak_info).expect("fi_fabric");

        let weak = Domain::new(&fabric, &weak_info).expect("DOMAIN fi_domain");
        let refused = match SafeDomain::new(weak) {
            Ok(_) => panic!("a FI_THREAD_DOMAIN grant was wrapped as thread safe"),
            Err(refused) => refused,
        };
        assert_eq!(refused.granted(), Threading::Domain);
        assert!(refused.to_string().contains("Domain"), "{refused}");
        let weak = refused.into_domain();
        assert_eq!(weak.threading(), Threading::Domain);
        let cntr = weak
            .cntr_open(&CntrAttr::new())
            .expect("the domain is still open");
        cntr.add(3).expect("fi_cntr_add");
        assert_eq!(cntr.read(), 3);

        let safe = SafeDomain::new(Domain::new(&fabric, &safe_info).expect("SAFE fi_domain"))
            .expect("a FI_THREAD_SAFE grant is wrapped");
        assert_eq!(safe.threading(), Threading::Safe);

        // An endpoint from the DOMAIN record on the SAFE domain is
        // refused before fi_endpoint; the SAFE record builds.
        let av = safe.av_open(&AvAttr::new()).expect("av");
        let cq = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("cq");
        assert_eq!(
            safe.endpoint(&weak_info, &av, &cq, &cq).err().map(|e| e.0),
            Some(-(fi_sys::bindings::FI_EINVAL as i32)),
            "a FI_THREAD_DOMAIN info on a SafeDomain"
        );
        let ep = safe
            .endpoint(&safe_info, &av, &cq, &cq)
            .expect("the SAFE record builds an endpoint");
        drop(ep);
    }

    /// The `tcp;ofi_rxm` SAFE stack for a loopback RMA test: the info
    /// list (the caller picks `.first()`).
    fn rxm_rma_list() -> FabricInfo {
        FabricInfo::get_with_hints(
            &Hints::new()
                .caps(rma_caps())
                .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
                .provider("tcp;ofi_rxm")
                .threading(Threading::Safe),
        )
        .expect("tcp;ofi_rxm fi_getinfo")
    }

    /// The acceptance test of #17: on a SAFE `tcp;ofi_rxm` domain, two
    /// threads call `progress` on the SAME handed-out counter
    /// concurrently, with no crate lock, while a third thread posts
    /// loopback writes on the shared endpoint. The posting thread never
    /// reads a CQ or the counter, and the main thread makes no
    /// libfabric call, so the counter reaches N through the progress
    /// threads' reads plus whatever progress rxm runs inside a post
    /// itself (an `-FI_EAGAIN` post calls `rxm_ep_do_progress`,
    /// prov/rxm/src/rxm_rma.c:235-237: not "only" the progress
    /// threads). Both progress threads must run and return. Bounded:
    /// 20 s.
    #[test]
    fn two_threads_progress_one_counter_while_a_third_posts() {
        const N: u64 = 64;
        let list = rxm_rma_list();
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let safe = SafeDomain::new(Domain::new(&fabric, &info).expect("fi_domain"))
            .expect("tcp;ofi_rxm grants FI_THREAD_SAFE (1.22.0)");
        // MANUAL: no provider thread completes the writes behind the
        // test's back (probes/progress_probes.md: rxm's default).
        assert_eq!(safe.data_progress(), Progress::Manual);
        let av = safe.av_open(&AvAttr::new()).expect("av");
        let tx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        let tx_cntr = safe.cntr_open(&CntrAttr::new()).expect("tx cntr");
        let rx_cntr = safe.cntr_open(&CntrAttr::new()).expect("rx cntr");
        let ep = safe
            .endpoint_cntr_with(
                &info,
                &av,
                &tx,
                &rx,
                &tx_cntr,
                CntrBind::SEND | CntrBind::WRITE | CntrBind::READ,
                &rx_cntr,
                CntrBind::RECV,
            )
            .expect("SAFE endpoint");
        let me = av.insert(&ep.getname().expect("fi_getname")).expect("self");

        let target = vec![0_u64; N as usize];
        // SAFETY: the vector stays alive and unresized until after every
        // write's completion is drained below; read back with volatile
        // loads (the provider's writes are not Rust writes, mr.rs).
        let bytes =
            unsafe { std::slice::from_raw_parts(target.as_ptr().cast::<u8>(), target.len() * 8) };
        let mr = safe
            .mr_regattr(
                bytes,
                &MrAttr::new(MrAccess::REMOTE_WRITE | MrAccess::REMOTE_READ).requested_key(0x17),
            )
            .expect("fi_mr_regattr");
        let key = mr.key();
        let sources: Vec<u64> = (0..N).map(|i| 0x5afe_0000 + i).collect();

        let stop = AtomicBool::new(false);
        let rounds = [AtomicU64::new(0), AtomicU64::new(0)];
        // The highest counter value either progress thread has seen. The
        // main thread watches this, not the counter: any counter read
        // (or wait) would progress the provider from the main thread too.
        let seen = AtomicU64::new(0);
        let deadline = Instant::now() + Duration::from_secs(20);
        std::thread::scope(|s| {
            for r in &rounds {
                let (cntr, stop, seen) = (&tx_cntr, &stop, &seen);
                s.spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        seen.fetch_max(cntr.progress(), Ordering::AcqRel);
                        r.fetch_add(1, Ordering::Relaxed);
                        assert!(Instant::now() < deadline, "progress thread ran past 20 s");
                    }
                });
            }
            let (ep, sources) = (&ep, &sources);
            s.spawn(move || {
                for (i, v) in sources.iter().enumerate() {
                    loop {
                        // SAFETY: `sources` outlives the scope and every
                        // completion is drained after it; the address
                        // and key are this endpoint's own region, in
                        // bounds (offset i * 8 of N u64 cells).
                        match unsafe {
                            ep.write(
                                &v.to_ne_bytes(),
                                me,
                                (i * 8) as u64,
                                key,
                                std::ptr::null_mut(),
                            )
                        } {
                            Ok(()) => break,
                            Err(e) if e.0 == FI_EAGAIN => std::thread::yield_now(),
                            Err(e) => panic!("fi_write {i}: {e}"),
                        }
                        assert!(Instant::now() < deadline, "write {i} never queued");
                    }
                }
            });
            // The main thread makes no libfabric call here: only the two
            // progress threads move the writes.
            while seen.load(Ordering::Acquire) < N {
                assert!(Instant::now() < deadline, "the writes never completed");
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Release);
        });
        let r0 = rounds[0].load(Ordering::Relaxed);
        let r1 = rounds[1].load(Ordering::Relaxed);
        assert!(r0 > 0 && r1 > 0, "both progress threads ran ({r0}, {r1})");
        assert_eq!(tx_cntr.read(), N);
        assert_eq!(tx_cntr.readerr(), 0);

        // Drain the N TX completions before the buffers drop.
        let mut seen = 0;
        while seen < N {
            match tx.read_tagged() {
                Ok(Some(_)) => seen += 1,
                Ok(None) => assert!(Instant::now() < deadline, "TX CQ short: {seen}/{N}"),
                Err(e) => panic!("TX CQ: {e}"),
            }
        }
        for (i, want) in sources.iter().enumerate() {
            // SAFETY: an in-bounds, aligned u64 of the live vector.
            let got = unsafe { std::ptr::read_volatile(target.as_ptr().add(i)) };
            assert_eq!(got, *want, "cell {i}");
        }
        drop(mr);
    }

    /// What the racing thread of a close/bring-up race body calls in a
    /// loop on the handles the endpoint is bound to.
    #[derive(Clone, Copy)]
    enum Racer {
        /// `SafeCq::read_tagged` on the endpoint's TX CQ.
        CqRead,
        /// `SafeCntr::progress` on the endpoint's TX counter.
        CntrProgress,
    }

    /// Rounds per child. On e62a5f4 (no close gate) each of the drop and
    /// bring-up children died with SIGSEGV in round 0, 20 runs out of
    /// 20 (PR #18 "Gate round 2"); with the gate a 200-round child takes
    /// about 6 s.
    const RACE_ROUNDS: usize = 200;

    /// Child body: on a SAFE `tcp;ofi_rxm` domain, one thread loops
    /// `racer` on the CQ / counter a `SafeEp` is bound to while the
    /// main thread DROPS that endpoint. Without a close gate, rxm
    /// closes the endpoint's `msg_cq` (prov/rxm/src/rxm_ep.c:1236-1243)
    /// before `ofi_endpoint_close` unlinks it from the CQ's / counter's
    /// `ep_list` (rxm_ep.c:1267, prov/util/src/util_ep.c:270-301), while
    /// `ofi_cq_progress` / `ofi_cntr_progress` call `rxm_ep_progress` on
    /// every listed endpoint (util_cq.c:516-529, util_cntr.c:281-294):
    /// a use-after-free of `msg_cq` in `rxm_ep_do_progress`
    /// (rxm_cq.c:1813).
    fn ep_drop_race_body(racer: Racer) {
        if !crate::testing::in_race_child() {
            eprintln!("race body: run only as a child (testing::run_child)");
            return;
        }
        let list = rxm_rma_list();
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let safe = SafeDomain::new(Domain::new(&fabric, &info).expect("fi_domain"))
            .expect("tcp;ofi_rxm grants FI_THREAD_SAFE (1.22.0)");
        let av = safe.av_open(&AvAttr::new()).expect("av");
        let tx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        let tx_cntr = safe.cntr_open(&CntrAttr::new()).expect("tx cntr");
        let rx_cntr = safe.cntr_open(&CntrAttr::new()).expect("rx cntr");
        for round in 0..RACE_ROUNDS {
            let ep = safe
                .endpoint_cntr_with(
                    &info,
                    &av,
                    &tx,
                    &rx,
                    &tx_cntr,
                    CntrBind::SEND | CntrBind::WRITE | CntrBind::READ,
                    &rx_cntr,
                    CntrBind::RECV,
                )
                .expect("SAFE endpoint");
            let stop = AtomicBool::new(false);
            let calls = AtomicU64::new(0);
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Acquire) {
                        match racer {
                            Racer::CqRead => {
                                let _ = tx.read_tagged();
                            }
                            Racer::CntrProgress => {
                                let _ = tx_cntr.progress();
                            }
                        }
                        calls.fetch_add(1, Ordering::Release);
                    }
                });
                // Let the racer get going, then close under it.
                while calls.load(Ordering::Acquire) < 4 {
                    std::hint::spin_loop();
                }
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

    /// Child body: one thread loops `SafeCq::read_tagged` on a CQ while
    /// the main thread BUILDS an endpoint bound to it. Without a gate,
    /// `fi_ep_bind` links the rxm endpoint into the CQ's `ep_list`
    /// (util_ep.c:67) before `fi_enable` opens its `msg_cq`
    /// (rxm_ep.c:1571), so a concurrent `ofi_cq_progress` runs
    /// `rxm_ep_do_progress` on an endpoint whose `msg_cq` is still
    /// NULL (rxm_cq.c:1813). The endpoint is dropped after the racer
    /// stops, so only the bring-up races.
    fn ep_bring_up_race_body() {
        if !crate::testing::in_race_child() {
            eprintln!("race body: run only as a child (testing::run_child)");
            return;
        }
        let list = rxm_rma_list();
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let safe = SafeDomain::new(Domain::new(&fabric, &info).expect("fi_domain"))
            .expect("tcp;ofi_rxm grants FI_THREAD_SAFE (1.22.0)");
        let av = safe.av_open(&AvAttr::new()).expect("av");
        let tx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        for round in 0..RACE_ROUNDS {
            let stop = AtomicBool::new(false);
            let calls = AtomicU64::new(0);
            let ep = std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Acquire) {
                        let _ = tx.read_tagged();
                        calls.fetch_add(1, Ordering::Release);
                    }
                });
                while calls.load(Ordering::Acquire) < 4 {
                    std::hint::spin_loop();
                }
                let ep = safe.endpoint(&info, &av, &tx, &rx).expect("SAFE endpoint");
                stop.store(true, Ordering::Release);
                ep
            });
            drop(ep);
            if round % 50 == 0 {
                eprintln!(
                    "round {round}: {} racing calls",
                    calls.load(Ordering::Relaxed)
                );
            }
        }
    }

    #[test]
    #[ignore = "child process of safe_ep_drop_while_its_cq_is_read"]
    fn race_child_ep_drop_vs_cq_read() {
        ep_drop_race_body(Racer::CqRead);
    }

    #[test]
    #[ignore = "child process of safe_ep_drop_while_its_cntr_progresses"]
    fn race_child_ep_drop_vs_cntr_progress() {
        ep_drop_race_body(Racer::CntrProgress);
    }

    #[test]
    #[ignore = "child process of safe_ep_bring_up_while_its_cq_is_read"]
    fn race_child_ep_bring_up_vs_cq_read() {
        ep_bring_up_race_body();
    }

    /// Child body: on a SAFE `shm` domain, one thread loops
    /// `SafeAv::insert` on the AV an endpoint is bound to while the main
    /// thread builds and drops that endpoint. 1.22.0 `smr_av_insert`
    /// walks the AV's `ep_list` with no lock held and calls into each
    /// endpoint's region and srx (prov/shm/src/smr_av.c:94, 130-137),
    /// while `fi_ep_bind` links (util_ep.c:95-97) and `smr_ep_close`
    /// frees the srx (smr_ep.c:847-853) before `ofi_endpoint_close`
    /// unlinks (smr_ep.c:855, util_ep.c:297-300).
    ///
    /// NOT a red test: it passed 20/20 on e62a5f4 (and 5/5 with
    /// `MALLOC_PERTURB_=165`); the freed srx is not unmapped, so a hit
    /// is silent. It is kept as the concurrency smoke of the AV gate
    /// (shared inserts against exclusive bring-up and close, no
    /// deadlock); the AV gate itself rests on the source reading above.
    #[test]
    #[ignore = "child process of safe_ep_churn_while_its_av_inserts"]
    fn race_child_ep_churn_vs_av_insert() {
        if !crate::testing::in_race_child() {
            eprintln!("race body: run only as a child (testing::run_child)");
            return;
        }
        let list = FabricInfo::get_with_hints(
            &Hints::new()
                .caps(tagged_caps())
                .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
                .provider("shm")
                .threading(Threading::Safe),
        )
        .expect("shm fi_getinfo");
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let safe = SafeDomain::new(Domain::new(&fabric, &info).expect("fi_domain"))
            .expect("shm grants FI_THREAD_SAFE (1.22.0)");
        let av = safe.av_open(&AvAttr::new()).expect("av");
        let cq = safe.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("cq");
        // A long-lived peer whose name the racer inserts over and over.
        let peer = safe.endpoint(&info, &av, &cq, &cq).expect("peer endpoint");
        let name = peer.getname().expect("fi_getname");
        for round in 0..RACE_ROUNDS {
            let stop = AtomicBool::new(false);
            let calls = AtomicU64::new(0);
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Acquire) {
                        let _ = av.insert(&name);
                        calls.fetch_add(1, Ordering::Release);
                    }
                });
                while calls.load(Ordering::Acquire) < 4 {
                    std::hint::spin_loop();
                }
                let ep = safe.endpoint(&info, &av, &cq, &cq).expect("SAFE endpoint");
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
        drop(peer);
    }

    /// The AV path of the close gate: building and dropping a `SafeEp`
    /// while another thread inserts into its AV (shm walks the AV's
    /// endpoint list on insert).
    #[test]
    fn safe_ep_churn_while_its_av_inserts() {
        crate::testing::run_child(
            "safe::tests::race_child_ep_churn_vs_av_insert",
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The gate round 2 blocker (grok-4.7 on e62a5f4): dropping a
    /// `SafeEp` while another thread is inside `SafeCq::read_tagged` on
    /// its CQ must not be a use-after-free. Run in a child process so a
    /// SIGSEGV is a test failure.
    #[test]
    fn safe_ep_drop_while_its_cq_is_read() {
        crate::testing::run_child(
            "safe::tests::race_child_ep_drop_vs_cq_read",
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The same close race through `SafeCntr::progress`
    /// (`ofi_cntr_progress`, util_cntr.c:281-294).
    #[test]
    fn safe_ep_drop_while_its_cntr_progresses() {
        crate::testing::run_child(
            "safe::tests::race_child_ep_drop_vs_cntr_progress",
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The bring-up half: building a `SafeEp` on a CQ another thread is
    /// reading must not progress the half-built endpoint.
    #[test]
    fn safe_ep_bring_up_while_its_cq_is_read() {
        crate::testing::run_child(
            "safe::tests::race_child_ep_bring_up_vs_cq_read",
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// A resource of ANOTHER SafeDomain (both SAFE, one fabric) is
    /// refused at endpoint bring-up with -FI_EINVAL; same-domain
    /// controls build.
    #[test]
    fn a_resource_of_another_safe_domain_is_refused() {
        let einval = -(fi_sys::bindings::FI_EINVAL as i32);
        let list = rxm_rma_list();
        let info = list.first();
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let a = SafeDomain::new(Domain::new(&fabric, &info).expect("domain a")).expect("SAFE a");
        let b = SafeDomain::new(Domain::new(&fabric, &info).expect("domain b")).expect("SAFE b");
        let av_a = a.av_open(&AvAttr::new()).expect("av a");
        let cq_a = a.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("cq a");
        let cntr_a = a.cntr_open(&CntrAttr::new()).expect("cntr a");
        let av_b = b.av_open(&AvAttr::new()).expect("av b");
        let cq_b = b.cq_open(&CqAttr::new(CqFormat::Tagged)).expect("cq b");
        let cntr_b = b.cntr_open(&CntrAttr::new()).expect("cntr b");
        let code = |r: Result<SafeEp<'_, '_>, Error>| r.err().map(|e| e.0);
        assert_eq!(
            code(b.endpoint(&info, &av_a, &cq_b, &cq_b)),
            Some(einval),
            "foreign AV"
        );
        assert_eq!(
            code(b.endpoint(&info, &av_b, &cq_a, &cq_b)),
            Some(einval),
            "foreign TX CQ"
        );
        assert_eq!(
            code(b.endpoint_cntr_with(
                &info,
                &av_b,
                &cq_b,
                &cq_b,
                &cntr_a,
                CntrBind::WRITE,
                &cntr_b,
                CntrBind::RECV
            )),
            Some(einval),
            "foreign TX counter"
        );
        let ep = b
            .endpoint_cntr_with(
                &info,
                &av_b,
                &cq_b,
                &cq_b,
                &cntr_b,
                CntrBind::WRITE,
                &cntr_b,
                CntrBind::RECV,
            )
            .expect("same-domain control");
        drop(ep);
        let ep = a
            .endpoint(&info, &av_a, &cq_a, &cq_a)
            .expect("same-domain control");
        drop(ep);
    }

    /// `SafeCntr::wait` refuses a `CntrWait::None` counter before any
    /// libfabric call. On 1.22.0 plain tcp the raw wait on such a
    /// counter is `xnet_cntr_wait` and succeeds at a met threshold, so
    /// the -FI_ENOSYS is the crate's refusal, not the provider's.
    #[test]
    fn wait_on_a_wait_none_counter_is_refused() {
        let enosys = -(fi_sys::bindings::FI_ENOSYS as i32);
        let list = tcp_list(Threading::Safe);
        let info = list
            .iter()
            .find(|i| i.provider() == "tcp" && i.threading() == Threading::Safe)
            .expect("a plain tcp record granting FI_THREAD_SAFE");
        let fabric = Fabric::new(&info).expect("fi_fabric");
        let raw_domain = Domain::new(&fabric, &info).expect("raw SAFE domain");
        let raw = raw_domain
            .cntr_open(&CntrAttr::new().wait(CntrWait::None))
            .expect("raw WAIT_NONE counter");
        assert_eq!(
            raw.wait(0, 0).err().map(|e| e.0),
            None,
            "plain tcp's raw wait on a WAIT_NONE counter answers itself"
        );
        drop(raw);
        drop(raw_domain);

        let safe =
            SafeDomain::new(Domain::new(&fabric, &info).expect("SAFE domain")).expect("SAFE grant");
        let none = safe
            .cntr_open(&CntrAttr::new().wait(CntrWait::None))
            .expect("WAIT_NONE counter");
        assert_eq!(none.wait(0, 0).err().map(|e| e.0), Some(enosys));
        let unspec = safe
            .cntr_open(&CntrAttr::new())
            .expect("WAIT_UNSPEC counter");
        unspec
            .wait(0, 0)
            .expect("a met threshold on a waitable counter");
    }
}
