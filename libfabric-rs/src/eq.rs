// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Event queue: `fi_eq_open` / `fi_eq_read` / `fi_eq_readerr`.
//!
//! libfabric reports management (CM) events — as opposed to data
//! completions, which go to [`Cq`](crate::cq::Cq) — through an event
//! queue bound to the endpoint. This crate's v1 surface needs the EQ
//! for exactly one flow: the collective join
//! ([`CollEp::join_collective`](crate::coll::CollEp::join_collective)), whose
//! contract is "the endpoint must be bound to an EQ before calling
//! `fi_join_collective`" (fi_collective(3)) and whose completion is
//! reported as an `FI_JOIN_COMPLETE` EQ event (probed: the event
//! arrives after pumping progress through CQ reads, since the join
//! is itself a collective — see `probes/epic5_probe.c`, pass D).
//! Connection-management events (connect/accept/reject) belong to
//! `FI_EP_MSG` and are out of the charter's v1 scope; this module
//! wraps the reading surface without interpreting events beyond the
//! standard event ids.
//!
//! Reading is polling: [`Eq::read`] returns `Ok(None)` on
//! `-FI_EAGAIN`. No `fi_eq_sread` wrapper ships in this PR (the
//! util-providers' `sread` drives its wait object, not the domain's
//! progress engine — the join test would stall exactly like the
//! bare-`fi_eq_sread` probe leg did before the probe switched to the
//! CQ-pump loop).

use crate::error::{check, Error};
use crate::fabric::Fabric;
use std::marker::PhantomData;

/// The event ids an EQ can report (`fi_eq_read`'s event out-parameter,
/// the `enum` of `FI_NOTIFY`..`FI_JOIN_COMPLETE` in fi_eq.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqEvent {
    /// `FI_NOTIFY`: a wakeup posted via `fi_eq_write`/fi_cntr_add-style
    /// signaling — no structured payload.
    Notify,
    /// `FI_CONNREQ`: connection request (`FI_EP_MSG`; out of v1 scope,
    /// mapped for completeness).
    Connreq,
    /// `FI_CONNECTED`: connection established (`FI_EP_MSG`).
    Connected,
    /// `FI_SHUTDOWN`: connection shutdown (`FI_EP_MSG`).
    Shutdown,
    /// `FI_MR_COMPLETE`: memory-region threshold event.
    MrComplete,
    /// `FI_AV_COMPLETE`: address-vector insertion event.
    AvComplete,
    /// `FI_JOIN_COMPLETE`: the join operation of
    /// [`CollEp::join_collective`](crate::coll::CollEp::join_collective)
    /// finished — the `fid_mc` it returned is now a usable group
    /// handle (the probed join flow, `probes/epic5_probe.c` pass D).
    /// Note the event's `fid` is the parent group's handle, not the
    /// returned `mc` — see [`EqEntry::fid`].
    JoinComplete,
}

impl EqEvent {
    fn from_raw(raw: u32) -> EqEvent {
        use fi_sys::bindings as b;
        match raw {
            x if x == b::FI_NOTIFY as u32 => EqEvent::Notify,
            x if x == b::FI_CONNREQ as u32 => EqEvent::Connreq,
            x if x == b::FI_CONNECTED as u32 => EqEvent::Connected,
            x if x == b::FI_SHUTDOWN as u32 => EqEvent::Shutdown,
            x if x == b::FI_MR_COMPLETE as u32 => EqEvent::MrComplete,
            x if x == b::FI_AV_COMPLETE as u32 => EqEvent::AvComplete,
            x if x == b::FI_JOIN_COMPLETE as u32 => EqEvent::JoinComplete,
            // 1.22 defines exactly the seven ids above; anything else
            // maps to the closest honest carrier rather than guessing.
            _ => EqEvent::Notify,
        }
    }
}

/// One EQ event read out of the queue: the event id plus the entry
/// payload (the `fid` the event is about, and any trailing event
/// data copied out).
#[derive(Debug, PartialEq)]
pub struct EqEntry {
    /// Which event fired.
    pub event: EqEvent,
    /// The `fid` the event concerns — a raw libfabric handle
    /// pointer, opaque here, never dereferenced by this crate.
    ///
    /// Parsing note: the provider writes different entry structs
    /// for different events; [`Eq::read`] hands the provider a
    /// 16-byte `fi_eq_cm_entry`-shaped buffer with trailing slack,
    /// while the join event is actually a 24-byte `fi_eq_entry`
    /// (`{fid, context, data}`, prov/coll/src/coll_coll.c
    /// `coll_join_comp`). `fid` is the first field of both structs,
    /// so the pointer read below is correct. The `context`
    /// (offset 8) sits INSIDE that header — the reader loads it as
    /// `fi_eq_cm_entry::info` and drops it — and `data` is only
    /// whatever bytes the provider wrote past offset 16 (the join
    /// event leaves them zeroed).
    ///
    /// For [`EqEvent::JoinComplete`] this is **NOT** the `fid_mc`
    /// the caller's join returned: 1.22.0's `coll_join_comp` writes
    /// `&coll_op->mc->mc_fid.fid` — the handle of the PARENT group
    /// the join goes through — which differs from the new `mc`
    /// (probed, `probes/epic5_fix_probe.c` cell E1: `same=0`). Do
    /// not use this field to correlate the event with an
    /// [`Mc`](crate::coll::Mc).
    ///
    /// The join's correlation `context` is the posted value at
    /// offset 8 of the 24-byte entry — this wrapper does NOT
    /// surface it: the read parses the 16-byte
    /// `fi_eq_cm_entry`-shaped header (loading that offset as
    /// `info`), so a caller looking for their posted context in
    /// [`EqEntry::data`] will not find it there (`data` is the
    /// zeroed bytes at offset 16). Correlate by the event id
    /// (this wrapper reads one EQ; keep one outstanding join)
    /// — do not use `data` as a join correlation key.
    pub fid: *mut std::os::raw::c_void,
    /// Trailing event bytes beyond the entry header, copied out of
    /// the queue (empty when the provider wrote none).
    pub data: Vec<u8>,
}

/// An error event read via `fi_eq_readerr`: the payload of
/// `fi_eq_err_entry`, minus `err_data` (which the provider owns only
/// until the next EQ read — copying it out would lie about its
/// lifetime; use [`Error::message`] on `err` instead).
#[derive(Debug, Clone, Copy)]
pub struct EqErrEntry {
    /// The `fid` the error concerns (raw handle pointer, opaque).
    pub fid: *mut std::os::raw::c_void,
    /// Provider-independent error (a `-FI_...` errno).
    pub err: i32,
    /// Provider-specific error code.
    pub prov_errno: i32,
    /// Event-specific data (its meaning depends on `err`).
    pub data: u64,
}

/// The blocking/polling object an EQ waits on (`fi_eq_attr.wait_obj`).
///
/// [`Eq::new`] defaults to [`EqWait::Unspec`] (the provider's pick —
/// the probed mode; `probes/epic5_probe.c` pass D runs with it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqWait {
    /// `FI_WAIT_UNSPEC`: provider's choice.
    Unspec,
    /// `FI_WAIT_FD`: a file descriptor the app may poll itself.
    Fd,
    /// `FI_WAIT_YIELD`: blocking read spins with yield.
    Yield,
}

impl EqWait {
    fn as_raw(self) -> fi_sys::bindings::fi_wait_obj {
        use fi_sys::bindings::fi_wait_obj as w;
        match self {
            EqWait::Unspec => w::FI_WAIT_UNSPEC,
            EqWait::Fd => w::FI_WAIT_FD,
            EqWait::Yield => w::FI_WAIT_YIELD,
        }
    }
}

/// Attributes for [`Eq::new`]: `fi_eq_attr` restricted to the fields
/// this crate's surface reads (size 0 = provider default, proven by
/// the probe's default-size EQ; wait object). `signaling_vector` and
/// `flags` are not exposed — unprobed, and no wrapper here reads them
/// back.
#[derive(Debug, Clone)]
pub struct EqAttr {
    size: usize,
    wait_obj: EqWait,
}

impl EqAttr {
    /// Provider-default size (0), `FI_WAIT_UNSPEC` — the probed
    /// configuration (`probes/epic5_probe.c`, every pass).
    pub fn new() -> EqAttr {
        EqAttr {
            size: 0,
            wait_obj: EqWait::Unspec,
        }
    }

    /// Request a queue size (0 = provider default).
    pub fn size(mut self, size: usize) -> EqAttr {
        self.size = size;
        self
    }

    /// Select the wait object the EQ blocks on.
    pub fn wait_obj(mut self, wait_obj: EqWait) -> EqAttr {
        self.wait_obj = wait_obj;
        self
    }
}

impl Default for EqAttr {
    fn default() -> Self {
        EqAttr::new()
    }
}

/// An event queue (`fi_eq_open`): the management-event counterpart of
/// the completion queue.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_eq` returned
/// by `fi_eq_open` — closed exactly once, in `Drop`, via `fi_close` —
/// and a borrow of the [`Fabric`] it was opened on, so the close
/// order (EQ before fabric, and — via the `'eq` borrow parameter on
/// [`Ep`](crate::ep::Ep) — every endpoint it is bound to before the
/// EQ) is borrow-checked, not hoped for. The CONTRACT it demands:
/// events are consumed exactly once — a read event is gone from the
/// queue after [`Eq::read`] returns it. Pinned `!Send + !Sync`
/// (charter discipline, `src/threading_assert.rs`): which thread may
/// pump the EQ is the application's FI_THREAD_* contract, not a
/// promise a raw wrapper makes.
pub struct Eq<'f> {
    fid: *mut fi_sys::bindings::fid_eq,
    _fabric: PhantomData<&'f Fabric>,
}

impl Eq<'_> {
    /// Open an event queue on `fabric` (`fi_eq_open`).
    pub fn new<'f>(fabric: &'f Fabric, attr: &EqAttr) -> Result<Eq<'f>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_eq = std::ptr::null_mut();
        // SAFETY: `fabric.as_ptr()` is a live fabric handle (borrowed
        // for 'f, so it cannot close while this Eq exists); `attr` is
        // translated into a fi_eq_attr owned by this call frame and
        // only read; `fid` is a valid out-pointer that stays NULL on
        // failure; context NULL is documented as permitted.
        let rc = unsafe {
            let mut raw = std::mem::zeroed::<fi_sys::bindings::fi_eq_attr>();
            raw.size = attr.size;
            raw.wait_obj = attr.wait_obj.as_raw();
            fi_sys::bindings::fi_shim_eq_open(
                fabric.as_ptr(),
                &mut raw,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_eq_open returned 0 but a NULL eq");
        Ok(Eq {
            fid,
            _fabric: PhantomData,
        })
    }

    /// Poll one event out of the queue (`fi_eq_read`, flags 0).
    /// `Ok(None)` means the queue is empty (`-FI_EAGAIN`) — polling
    /// is the reading model of this crate's EQ surface; there is no
    /// blocking read here (see the module docs for why `sread` is
    /// deliberately absent).
    ///
    /// The entry is copied out: reading an event consumes it, and
    /// each event may be consumed exactly once (the CONTRACT above).
    pub fn read(&self) -> Result<Option<EqEntry>, Error> {
        // SAFETY: `self.fid` is the live owned EQ handle; `raw` is a
        // valid write buffer of the struct size the header defines
        // plus room for the provider's trailing event data; the event
        // out-pointer is written by the call; flags 0 is the only
        // mode probed (probes/epic5_probe.c pass D reads join events
        // with flags 0).
        let rc = unsafe {
            let mut event: u32 = 0;
            let mut raw = [0u8; std::mem::size_of::<fi_sys::bindings::fi_eq_cm_entry>() + 64];
            let len = raw.len();
            let rc = fi_sys::bindings::fi_shim_eq_read(
                self.fid,
                &mut event,
                raw.as_mut_ptr() as *mut _,
                len,
                0,
            );
            if rc > 0 {
                let header = std::mem::size_of::<fi_sys::bindings::fi_eq_cm_entry>();
                let entry: fi_sys::bindings::fi_eq_cm_entry =
                    std::ptr::read(raw.as_ptr() as *const _);
                let data_len = (rc as usize).saturating_sub(header).min(len - header);
                return Ok(Some(EqEntry {
                    event: EqEvent::from_raw(event),
                    fid: entry.fid as *mut _,
                    data: raw[header..header + data_len].to_vec(),
                }));
            }
            rc
        };
        if rc == -(fi_sys::bindings::FI_EAGAIN as isize) {
            return Ok(None);
        }
        if rc < 0 {
            return Err(Error(rc as i32));
        }
        // rc == 0: an event of zero size — carries no payload; report
        // it as an empty entry rather than dropping it silently.
        Ok(Some(EqEntry {
            event: EqEvent::Notify,
            fid: std::ptr::null_mut(),
            data: Vec::new(),
        }))
    }

    /// Read the pending error event, if any (`fi_eq_readerr`, flags
    /// 0). Error events are queued **behind** a `-FI_EAVAIL` marker
    /// that [`Eq::read`] surfaces; this call consumes the error
    /// entry. `err_data` is deliberately not copied out (the
    /// provider invalidates it on the next read — see
    /// [`EqErrEntry`]).
    pub fn readerr(&self) -> Result<Option<EqErrEntry>, Error> {
        // SAFETY: `self.fid` is the live owned EQ handle; `raw` is a
        // valid write buffer of exactly the struct size the header
        // defines; flags 0 is the only mode probed.
        let rc = unsafe {
            let mut raw: fi_sys::bindings::fi_eq_err_entry = std::mem::zeroed();
            let rc = fi_sys::bindings::fi_shim_eq_readerr(self.fid, &mut raw, 0);
            if rc >= 0 {
                return Ok(Some(EqErrEntry {
                    fid: raw.fid as *mut _,
                    err: raw.err,
                    prov_errno: raw.prov_errno,
                    data: raw.data,
                }));
            }
            rc
        };
        if rc == -(fi_sys::bindings::FI_EAGAIN as isize) {
            return Ok(None);
        }
        Err(Error(rc as i32))
    }

    pub(crate) fn as_fid(&self) -> *mut fi_sys::bindings::fid {
        self.fid as *mut fi_sys::bindings::fid
    }
}

impl Drop for Eq<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_eq_open returned;
            // sole ownership, closed exactly once, here. The CONTRACT:
            // every endpoint this EQ was bound to (via
            // Domain::endpoint_coll) has been closed first — the 'eq
            // borrow parameter on Ep enforces that order.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Eq, EqAttr};
    use crate::fabric::Fabric;
    use crate::info::FabricInfo;

    /// Open an EQ and observe the empty-queue read: `Ok(None)` (the
    /// `-FI_EAGAIN` polling contract), on the first provider that
    /// opens a fabric at all.
    #[test]
    fn eq_open_and_empty_read() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let mut opened = 0usize;
        for info in list.iter() {
            let Ok(fabric) = Fabric::new(&info) else {
                continue;
            };
            let eq = Eq::new(&fabric, &EqAttr::new()).expect("fi_eq_open with default attrs");
            opened += 1;
            assert_eq!(
                eq.read().expect("fi_eq_read on an empty queue"),
                None,
                "an untouched EQ must read as empty, not error"
            );
            // A second read must behave the same: reading None does
            // not poison the queue.
            assert_eq!(
                eq.read().expect("second fi_eq_read"),
                None,
                "repeated empty reads must stay None"
            );
            break;
        }
        assert!(opened >= 1, "no enumerated provider could open an EQ");
    }
}
