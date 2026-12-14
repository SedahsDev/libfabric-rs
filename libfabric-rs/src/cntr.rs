// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Completion counters: `fi_cntr_open` and the counter value ops
//! (`fi_cntr_add`/`fi_cntr_set`/`fi_cntr_read`/`fi_cntr_readerr`/
//! `fi_cntr_wait`).
//!
//! A counter is the light-weight completion mechanism next to the
//! [`Cq`](crate::cq::Cq): it reports *how many* operations completed,
//! not what they were. Counters cannot carry payloads, tags or contexts
//! — the CQ remains the mechanism for anything a data path needs to
//! look at. What counters buy is a single `u64` that moves when work
//! lands, cheap to poll from a retry loop (`fi_cntr_read`) or to block
//! on (`fi_cntr_wait`).
//!
//! Counters are domain-scoped at open time (`fi_cntr_open` is a
//! `domain->ops->cntr_open` dispatch — 1.22 has no endpoint-scoped
//! counterpart) and become endpoint-associated by *binding*:
//! [`Domain::endpoint_cntr`](crate::domain::Domain::endpoint_cntr) binds
//! one TX counter with `FI_SEND` and one RX counter with `FI_RECV`
//! before `fi_enable`, exactly the bind-before-enable lifecycle the CQ
//! path uses. A TX counter bound `FI_SEND` only never counts RMA or
//! atomic completions (`probes/progress_probes.md` S7);
//! [`Domain::endpoint_cntr_with`](crate::domain::Domain::endpoint_cntr_with)
//! takes the bind flags explicitly ([`CntrBind`]: `FI_SEND`, `FI_RECV`,
//! `FI_WRITE`, `FI_READ`, and the `FI_RMA_EVENT`-gated
//! `FI_REMOTE_WRITE`/`FI_REMOTE_READ`).
//!
//! A counter is also the progress lever of a background thread: see
//! [`crate::progress`] ([`Domain::progress_handle`](crate::domain::Domain::progress_handle)).
//!
//! One counter may be bound to **multiple** endpoints (the credit /
//! responder-counting pattern fi_cntr(3) names), exercised by the
//! committed C probe (`probes/epic4_probe.c`, 1.22.0 on Beast):
//! - cntrep mode binds one RX counter and one TX counter to two
//!   endpoints (bringup rc=0 on `sockets`, `tcp`, `tcp;ofi_rxm`,
//!   `shm`); its exchange is ep0->ep1 only, so it proves the BINDS
//!   and ep1-side counting, not that both endpoints' receives count.
//! - the default srx path (SOCKETS ONLY) binds the RX counter to two
//!   srx-bound endpoints and the TX counter to ep0 alone: the shared
//!   RX counter reads 1 after the ping (ep1) and 2 after the pong
//!   (ep0) — the one run where a shared counter demonstrably counts
//!   BOTH endpoints' receives.
//!
//! The Rust multi-process test (`tests/cntr_srx_ping.rs`) uses
//! PER-ENDPOINT counter pairs so it observes which endpoint
//! received, and is not the witness for the sharing pattern.

use crate::domain::Domain;
use crate::error::{check, Error};
use crate::gate::CloseGate;
use std::marker::PhantomData;

/// Which events a counter counts (`enum fi_cntr_events`).
///
/// `Bytes` semantics per fi_cntr(3): initiator counters count requested
/// transfer bytes; target-side counters count received user bytes. The
/// tests and this crate's data paths use `Comp` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CntrEvents {
    /// `FI_CNTR_EVENTS_COMP`: +1 per successful completion.
    Comp,
    /// `FI_CNTR_EVENTS_BYTES`: +transfer size in bytes.
    Bytes,
}

impl CntrEvents {
    fn as_raw(self) -> fi_sys::bindings::fi_cntr_events {
        match self {
            CntrEvents::Comp => fi_sys::bindings::fi_cntr_events::FI_CNTR_EVENTS_COMP,
            CntrEvents::Bytes => fi_sys::bindings::fi_cntr_events::FI_CNTR_EVENTS_BYTES,
        }
    }
}

/// The wait object behind a counter (`enum fi_wait_obj`): what
/// [`Cntr::wait`] blocks on.
///
/// Only the three self-contained objects are exposed. `FI_WAIT_FD`,
/// `FI_WAIT_MUTEX_COND` and `FI_WAIT_SET` need the `fi_control`
/// `FI_GETWAIT` / wait-set surface, which this crate has not wrapped
/// (future epic); a wait-set handle cannot be constructed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CntrWait {
    /// `FI_WAIT_UNSPEC`: wait only through `fi_cntr_wait`; the provider
    /// picks its object. This is what the tests use.
    Unspec,
    /// `FI_WAIT_NONE`: the counter will not be waited on — the
    /// application polls [`Cntr::read`]. Per fi_cntr(3) it is invalid
    /// to call [`Cntr::wait`] on a `None` counter.
    None,
    /// `FI_WAIT_YIELD`: `fi_cntr_wait` spins with a yield, no wait
    /// object.
    Yield,
}

impl CntrWait {
    fn as_raw(self) -> fi_sys::bindings::fi_wait_obj {
        match self {
            CntrWait::Unspec => fi_sys::bindings::fi_wait_obj::FI_WAIT_UNSPEC,
            CntrWait::None => fi_sys::bindings::fi_wait_obj::FI_WAIT_NONE,
            CntrWait::Yield => fi_sys::bindings::fi_wait_obj::FI_WAIT_YIELD,
        }
    }
}

/// Which completions a counter bound to an endpoint counts: the
/// `fi_ep_bind(3)` counter flags, passed to
/// [`Domain::endpoint_cntr_with`](crate::domain::Domain::endpoint_cntr_with).
/// A set assembled with `|`.
///
/// fi_endpoint(3): `FI_SEND` counts successful send operations (tagged
/// and untagged messages), `FI_RECV` successful receives, `FI_WRITE`
/// and `FI_READ` the RMA writes and reads (and atomics, which complete
/// as writes or reads) INITIATED by the endpoint, and `FI_REMOTE_WRITE`
/// / `FI_REMOTE_READ` the RMA and atomic operations a PEER performs on
/// this endpoint's memory. The remote flags need the `FI_RMA_EVENT`
/// capability in the endpoint's `fi_info` (and, under
/// `FI_MR_RMA_EVENT`, memory regions created for it); this crate's
/// memory-region surface does not wrap that path, so expect the bind
/// to fail on records without `FI_RMA_EVENT`.
///
/// Measured on 1.22.0 `tcp;ofi_rxm` (`probes/progress_probes.md` S7): a TX counter
/// bound with `FI_SEND` alone counts no RMA or atomic completion; with
/// `FI_SEND | FI_WRITE | FI_READ` it counts every one exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CntrBind(u64);

impl CntrBind {
    /// `FI_SEND`: successful sends (tagged and untagged).
    pub const SEND: CntrBind = CntrBind(fi_sys::bindings::FI_SEND as u64);
    /// `FI_RECV`: successful receives.
    pub const RECV: CntrBind = CntrBind(fi_sys::bindings::FI_RECV as u64);
    /// `FI_WRITE`: RMA writes (and writing atomics) this endpoint
    /// initiates.
    pub const WRITE: CntrBind = CntrBind(fi_sys::bindings::FI_WRITE as u64);
    /// `FI_READ`: RMA reads (and fetching atomics) this endpoint
    /// initiates.
    pub const READ: CntrBind = CntrBind(fi_sys::bindings::FI_READ as u64);
    /// `FI_REMOTE_WRITE`: RMA writes peers perform on this endpoint's
    /// memory. Needs `FI_RMA_EVENT` (type docs).
    pub const REMOTE_WRITE: CntrBind = CntrBind(fi_sys::bindings::FI_REMOTE_WRITE as u64);
    /// `FI_REMOTE_READ`: RMA reads peers perform on this endpoint's
    /// memory. Needs `FI_RMA_EVENT` (type docs).
    pub const REMOTE_READ: CntrBind = CntrBind(fi_sys::bindings::FI_REMOTE_READ as u64);

    /// The raw `fi_ep_bind` flags.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// True when every flag in `other` is also set here.
    pub const fn contains(self, other: CntrBind) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for CntrBind {
    type Output = CntrBind;
    fn bitor(self, rhs: CntrBind) -> CntrBind {
        CntrBind(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for CntrBind {
    fn bitor_assign(&mut self, rhs: CntrBind) {
        self.0 |= rhs.0;
    }
}

/// Attributes for [`Domain::cntr_open`] (`struct fi_cntr_attr`): event type and
/// wait object. `flags` is reserved by libfabric (must be 0, fi_cntr(3))
/// and `wait_set` needs the un-wrapped wait-set surface; neither is
/// carried here.
#[derive(Debug, Clone)]
pub struct CntrAttr {
    events: CntrEvents,
    wait: CntrWait,
}

impl CntrAttr {
    /// Default attributes: count completions, `FI_WAIT_UNSPEC`.
    pub fn new() -> CntrAttr {
        CntrAttr {
            events: CntrEvents::Comp,
            wait: CntrWait::Unspec,
        }
    }

    /// Select the event type (`fi_cntr_attr.events`).
    pub fn events(mut self, events: CntrEvents) -> CntrAttr {
        self.events = events;
        self
    }

    /// Select the wait object (`fi_cntr_attr.wait_obj`).
    pub fn wait(mut self, wait: CntrWait) -> CntrAttr {
        self.wait = wait;
        self
    }

    /// The selected wait object: [`SafeCntr::wait`](crate::safe::SafeCntr::wait)
    /// refuses a [`CntrWait::None`] counter.
    pub(crate) fn wait_obj(&self) -> CntrWait {
        self.wait
    }

    fn as_raw(&self) -> fi_sys::bindings::fi_cntr_attr {
        // SAFETY: fi_cntr_attr is a plain repr(C) value struct with no
        // pointers that matter here (wait_set stays NULL, flags 0 — the
        // two fields this type does not model); zeroed is a valid
        // starting point for every field we do set.
        let mut raw: fi_sys::bindings::fi_cntr_attr = unsafe { std::mem::zeroed() };
        raw.events = self.events.as_raw();
        raw.wait_obj = self.wait.as_raw();
        raw
    }
}

impl Default for CntrAttr {
    fn default() -> Self {
        Self::new()
    }
}

/// A completion counter (`fi_cntr_open`): the growing-only count of
/// completed operations on every endpoint it is bound to, plus a
/// separate error count.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_cntr` returned
/// by `fi_cntr_open` — closed exactly once, in `Drop`, via `fi_close` —
/// the identity of its domain's `fid_domain` (compared, never
/// dereferenced, by [`Domain::progress_handle`]),
/// and a borrow of the [`Domain`] it was opened on, so the close order
/// (counter before domain) is borrow-checked. The CONTRACT it demands:
/// no endpoint may still be bound to this counter when it drops —
/// [`crate::ep::Ep`] keeps its half by borrowing the `Cntr`, and
/// fi_cntr(3) documents that closing a counter with endpoints still
/// associated returns `-FI_EBUSY`. Pinned `!Send + !Sync` (charter
/// discipline, `src/threading_assert.rs`): no FI_THREAD_* promise is
/// made about the counter's update paths, so safe code may not move or
/// share a `Cntr` across threads. The cross-thread uses, both on an
/// `FI_THREAD_SAFE` domain only, are a
/// [`ProgressHandle`](crate::progress::ProgressHandle) that borrows the
/// counter and only calls `fi_cntr_read`, and a
/// [`SafeCntr`](crate::safe::SafeCntr) opened on a
/// [`SafeDomain`](crate::safe::SafeDomain).
pub struct Cntr<'d> {
    fid: *mut fi_sys::bindings::fid_cntr,
    /// The `fid_domain` this counter was opened on (identity only,
    /// never dereferenced): [`Domain::progress_handle`] refuses a
    /// counter from another domain, whose threading grant it has not
    /// checked.
    domain: *const fi_sys::bindings::fid_domain,
    /// The close gate ([`crate::gate`]): shared by every cross-thread
    /// call on this counter, exclusive across the bring-up and close of
    /// each endpoint bound to it.
    gate: CloseGate,
    _domain: PhantomData<&'d Domain<'d>>,
}

impl<'d> Domain<'d> {
    /// Open a completion counter on this domain (`fi_cntr_open`).
    ///
    /// Probed (1.22.0, Beast): opens with
    /// `FI_CNTR_EVENTS_COMP` + `FI_WAIT_UNSPEC` on `sockets`, `tcp`,
    /// `tcp;ofi_rxm` and `shm` — the counter domain-op is universal
    /// where the srx/SEP ops are not.
    pub fn cntr_open(&'d self, attr: &CntrAttr) -> Result<Cntr<'d>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_cntr = std::ptr::null_mut();
        // SAFETY: `self.fid` is a live domain handle (borrowed for
        // 'd, so it cannot drop while this Cntr lives); `attr` is a
        // fully-initialized fi_cntr_attr that libfabric only reads
        // during the call; `fid` is a valid out-pointer and stays NULL
        // on failure; context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_cntr_open(
                self.as_ptr(),
                &mut attr.as_raw(),
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_cntr_open returned 0 but a NULL cntr");
        Ok(Cntr {
            fid,
            domain: self.as_ptr(),
            gate: CloseGate::new(),
            _domain: PhantomData,
        })
    }
}

impl Cntr<'_> {
    /// Increment the counter by `value` (`fi_cntr_add`): the
    /// application-side bump, on top of the completions that arrive
    /// from bound endpoints.
    pub fn add(&self, value: u64) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned counter handle; the call
        // only touches counter state through that handle.
        check(unsafe { fi_sys::bindings::fi_shim_cntr_add(self.fid, value) })
    }

    /// Set the counter to `value` (`fi_cntr_set`) — the only operation
    /// that can move the value **backwards**; "growing-only" is what
    /// completions do, not a wrapper guarantee.
    ///
    /// Honest edge from fi_cntr(3) NOTES: provider implementations may
    /// delay the visibility of `add`/`set` updates to `read`, and a
    /// `set` issued while prior updates are still in flight can lose
    /// them — only `set` a counter whose value is stable (all prior
    /// updates observed). The tests therefore only `set` immediately
    /// after observing the value they reset.
    pub fn set(&self, value: u64) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned counter handle; the call
        // only touches counter state through that handle.
        check(unsafe { fi_sys::bindings::fi_shim_cntr_set(self.fid, value) })
    }

    /// The current counter value (`fi_cntr_read`): poll-shaped, never
    /// blocks. On `FI_PROGRESS_MANUAL`-style providers this read is
    /// also a progress driver (probed: rxm's `fi_cntr_read` runs the
    /// provider progress engine, rxm_domain.c in 1.22.0), which is
    /// what makes counters usable as *the* completion mechanism in
    /// retry loops — the multi-process test relies on exactly that.
    pub fn read(&self) -> u64 {
        // SAFETY: `self.fid` is the live owned counter handle; the call
        // only reads counter state through that handle.
        unsafe { fi_sys::bindings::fi_shim_cntr_read(self.fid) }
    }

    /// The number of operations that completed **in error** and did
    /// not increment the main count (`fi_cntr_readerr`). A counter is
    /// really two values: successful completions and errors. An error
    /// completion also unblocks a blocked [`Cntr::wait`] (fi_cntr(3)).
    pub fn readerr(&self) -> u64 {
        // SAFETY: `self.fid` is the live owned counter handle; the call
        // only reads counter state through that handle.
        unsafe { fi_sys::bindings::fi_shim_cntr_readerr(self.fid) }
    }

    /// Block until the counter is `>= threshold`, or `timeout_ms`
    /// elapses (`fi_cntr_wait`).
    ///
    /// Threshold semantics (fi_cntr(3), probed on all four Beast
    /// providers): a successful return guarantees `read() >=
    /// threshold`; a threshold at or below the current value returns
    /// immediately; an unreachable threshold returns
    /// `Err(Error(-FI_ETIMEDOUT))` (probed: `-110`) with the counter
    /// unchanged. `timeout_ms < 0` means forever, `0` polls. An error
    /// completion on a bound endpoint unblocks the wait — after any
    /// `wait` that timed out while ops were in flight, check
    /// [`Cntr::readerr`].
    ///
    /// Invalid (per fi_cntr(3)) on counters opened with
    /// [`CntrWait::None`] or with a wait set (not exposed here).
    pub fn wait(&self, threshold: u64, timeout_ms: i32) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned counter handle; the
        // call only reads counter state and the wait object through
        // that handle; `timeout_ms` is the raw C timeout contract
        // (negative = infinite).
        check(unsafe { fi_sys::bindings::fi_shim_cntr_wait(self.fid, threshold, timeout_ms) })
    }

    pub(crate) fn as_fid(&self) -> *mut fi_sys::bindings::fid {
        self.fid as *mut _
    }

    pub(crate) fn as_raw(&self) -> *mut fi_sys::bindings::fid_cntr {
        self.fid
    }

    /// The domain this counter was opened on (identity comparison only).
    pub(crate) fn domain_ptr(&self) -> *const fi_sys::bindings::fid_domain {
        self.domain
    }

    /// This counter's close gate ([`crate::gate`]).
    pub(crate) fn gate(&self) -> &CloseGate {
        &self.gate
    }
}

impl Drop for Cntr<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_cntr_open returned;
            // this type keeps sole ownership and closes it exactly
            // once, here. The CONTRACT: no endpoint is still bound to
            // this counter — `Ep` borrows the `Cntr`, so the borrow
            // checker has already forced every `Ep` to drop first.
            // fi_shim_close is the shim for fi_close (see
            // fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fabric::Fabric;
    use crate::info::FabricInfo;

    /// fi_cntr add/read/set/wait semantics against a live provider
    /// (walks the hintless getinfo list like every unit test here;
    /// first provider whose domain opens a counter runs the probe).
    /// All semantics below were probed independently in C against
    /// sockets/tcp/tcp;ofi_rxm/shm 1.22.0 before being asserted here.
    #[test]
    fn cntr_add_set_read_wait_roundtrip() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        for info in list.iter() {
            let fabric = match Fabric::new(&info) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let domain = match Domain::new(&fabric, &info) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let cntr = match domain.cntr_open(&CntrAttr::new()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("provider {} cannot open a counter: {e}", info.provider());
                    continue;
                }
            };
            eprintln!("counter roundtrip on provider {}", info.provider());

            // add accumulates; read observes it.
            cntr.add(1).expect("fi_cntr_add(1)");
            cntr.add(2).expect("fi_cntr_add(2)");
            assert_eq!(cntr.read(), 3, "add(1)+add(2) must read 3");

            // set moves the value (including backwards), and the set is
            // immediately visible here: the value was stable when set
            // ran (observed 3 above).
            cntr.set(0).expect("fi_cntr_set(0)");
            assert_eq!(cntr.read(), 0, "set(0) must read 0");
            assert_eq!(cntr.readerr(), 0, "fresh counter must have 0 errors");

            // wait at-or-below threshold returns 0 immediately.
            cntr.wait(0, 0).expect("wait(0, nowait) must succeed");

            // wait above threshold with a 200ms budget times out with
            // -FI_ETIMEDOUT (-110, probed) and leaves the value alone.
            match cntr.wait(5, 200) {
                Err(e) if e.0 == -(fi_sys::bindings::FI_ETIMEDOUT as i32) => {}
                other => panic!(
                    "wait(5, 200ms) at value 0 must return -FI_ETIMEDOUT, \
                     got {other:?}"
                ),
            }
            assert_eq!(cntr.read(), 0, "timed-out wait must not change the value");

            // wait succeeds the moment the threshold is met.
            cntr.set(5).expect("fi_cntr_set(5)");
            cntr.wait(5, 0).expect("wait(5, nowait) at 5 must succeed");

            return;
        }
        panic!("no enumerated provider could open a fi_cntr");
    }
}
