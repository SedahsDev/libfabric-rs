// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Completion queue: `fi_cq_open` / `fi_cq_read` / `fi_cq_readerr`.
//!
//! libfabric reports operation completion through CQ entries, not
//! return values: an operation queues an entry into the completion
//! queue bound to it at `fi_ep_bind` time (transmit ops → the CQ bound
//! with `FI_TRANSMIT`, receives → the CQ bound with `FI_RECV`), and the
//! application reads entries out. Nothing in this crate hides that
//! (charter, architecture principle 3): [`Cq::read_tagged`] is the
//! explicit reading surface for `FI_CQ_FORMAT_TAGGED`, and
//! [`Cq::readerr`] drains error completions.

use crate::domain::Domain;
use crate::error::{check, Error};
use crate::gate::CloseGate;
use std::marker::PhantomData;

/// The entry layout a CQ reports per completion: `fi_cq_format`.
///
/// The format fixes BOTH the `fi_cq_read` buffer layout and which
/// fields carry meaning; [`Cq::read_tagged`] asserts that the CQ was
/// opened with [`CqFormat::Tagged`] before interpreting its buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CqFormat {
    /// `FI_CQ_FORMAT_UNSPEC`: provider's choice (this crate does not
    /// interpret such CQs — no typed reader exists for them).
    Unspec,
    /// `FI_CQ_FORMAT_CONTEXT`: only `op_context`.
    Context,
    /// `FI_CQ_FORMAT_MSG`: `op_context`, `flags`, `len`.
    Msg,
    /// `FI_CQ_FORMAT_DATA`: `op_context`, `flags`, `len`, `data`.
    Data,
    /// `FI_CQ_FORMAT_TAGGED`: `op_context`, `flags`, `len`, `buf`,
    /// `data`, `tag` — the format [`Cq::read_tagged`] reads.
    Tagged,
}

impl CqFormat {
    fn as_raw(self) -> fi_sys::bindings::fi_cq_format {
        use fi_sys::bindings::fi_cq_format as f;
        match self {
            CqFormat::Unspec => f::FI_CQ_FORMAT_UNSPEC,
            CqFormat::Context => f::FI_CQ_FORMAT_CONTEXT,
            CqFormat::Msg => f::FI_CQ_FORMAT_MSG,
            CqFormat::Data => f::FI_CQ_FORMAT_DATA,
            CqFormat::Tagged => f::FI_CQ_FORMAT_TAGGED,
        }
    }
}

/// Attributes for [`Cq::new`]: `fi_cq_attr` for the surface this crate
/// exposes (size + format). `wait_obj`/`wait_cond` (blocking read
/// objects) are a later epic; every CQ here is read by polling
/// (`fi_cq_read`), which needs no wait object.
#[derive(Debug, Clone)]
pub struct CqAttr {
    size: usize,
    format: CqFormat,
}

impl CqAttr {
    /// Attributes for a CQ of `format` entries, size 0 (the provider
    /// chooses a default queue depth).
    pub fn new(format: CqFormat) -> CqAttr {
        CqAttr { size: 0, format }
    }

    /// A hint for how many entries the CQ should buffer before
    /// overrun errors (`fi_cq_attr.size`); 0 lets the provider pick.
    pub fn size(mut self, size: usize) -> CqAttr {
        self.size = size;
        self
    }

    fn as_raw(&self) -> fi_sys::bindings::fi_cq_attr {
        let mut attr: fi_sys::bindings::fi_cq_attr = unsafe { std::mem::zeroed() };
        attr.size = self.size;
        attr.format = self.format.as_raw();
        attr
    }
}

/// One completion entry from a `FI_CQ_FORMAT_TAGGED` CQ:
/// `fi_cq_tagged_entry`, copied out of the queue by
/// [`Cq::read_tagged`].
///
/// `op_context` is the exact context pointer the completed operation
/// was posted with — the send/receive correlation mechanism of this
/// crate's tagged API. `buf` is the buffer pointer a receive was posted
/// with. `flags` carries direction bits (`FI_SEND`/`FI_RECV` etc.).
///
/// Honest field validity: `tag`, `len`, `buf` and `data` are populated
/// for **receive** completions; on **send** completions providers may
/// zero them (rxm 1.22.0 does — `rxm_cq_write_tx_comp` writes only
/// `op_context` and `flags`), so correlate sends by `op_context` and
/// assert payload/tag on the receive side only.
#[derive(Debug, Clone, Copy)]
pub struct TaggedEntry {
    /// Context pointer the operation was posted with (`op_context`).
    pub op_context: *mut std::os::raw::c_void,
    /// Operation flags (`FI_SEND`/`FI_RECV`/`FI_MULTI_RECV`/...).
    pub flags: u64,
    /// Completed data length in bytes (`len`).
    pub len: usize,
    /// For receives: the buffer the data landed in (`buf`).
    pub buf: *mut std::os::raw::c_void,
    /// Remote-initiated CQ data, if the sender supplied it (`data`).
    pub data: u64,
    /// The message tag (`tag`).
    pub tag: u64,
}

impl From<fi_sys::bindings::fi_cq_tagged_entry> for TaggedEntry {
    fn from(e: fi_sys::bindings::fi_cq_tagged_entry) -> TaggedEntry {
        TaggedEntry {
            op_context: e.op_context,
            flags: e.flags,
            len: e.len,
            buf: e.buf,
            data: e.data,
            tag: e.tag,
        }
    }
}

/// One error completion drained by [`Cq::readerr`]:
/// `fi_cq_err_entry`. A failed operation consumes its error entry from
/// the CQ exactly once; `err` is the libfabric error code, `prov_errno`
/// the provider's additional detail (decodable with `fi_cq_strerror`,
/// a later epic).
#[derive(Debug, Clone, Copy)]
pub struct CqErrEntry {
    /// Context pointer the failed operation was posted with.
    pub op_context: *mut std::os::raw::c_void,
    /// Operation flags.
    pub flags: u64,
    /// For truncated receives, the completed length (`len`).
    pub len: usize,
    /// For receives: the posted buffer (`buf`).
    pub buf: *mut std::os::raw::c_void,
    /// Remote CQ data, if any (`data`).
    pub data: u64,
    /// The message tag (`tag`).
    pub tag: u64,
    /// Length the result overflowed the receive buffer by (`olen`).
    pub olen: usize,
    /// The libfabric error code (`err`) as an [`Error`].
    pub err: Error,
    /// Provider-specific error detail (`prov_errno`).
    pub prov_errno: i32,
    /// Provider error data (`err_data`), readable for `err_data_size`.
    /// CONTRACT: valid only until the NEXT CQ read (the C header's
    /// lifetime rule) — copy out anything that must outlive it.
    /// bytes.
    pub err_data: *mut std::os::raw::c_void,
    /// Size of `err_data` in bytes (`err_data_size`).
    pub err_data_size: usize,
    /// Source address, `FI_ADDR_NOTAVAIL` when the CQ cannot report
    /// one (set by `fi_cq_readerr` itself for older providers).
    pub src_addr: crate::av::FiAddr,
}

impl From<fi_sys::bindings::fi_cq_err_entry> for CqErrEntry {
    fn from(e: fi_sys::bindings::fi_cq_err_entry) -> CqErrEntry {
        CqErrEntry {
            op_context: e.op_context,
            flags: e.flags,
            len: e.len,
            buf: e.buf,
            data: e.data,
            tag: e.tag,
            olen: e.olen,
            // fi_cq.3: `err` is a POSITIVE fabric errno, not the
            // negative fi_* return this crate's `Error` holds (the
            // sign convention Error's docs and every constructor
            // here follow). Negate on the way in so that
            // `entry.err == Error(-FI_ETRUNC)` actually matches;
            // `fi_strerror` forgives the sign either way, but
            // `PartialEq` does not.
            err: Error(-e.err),
            prov_errno: e.prov_errno,
            err_data: e.err_data,
            err_data_size: e.err_data_size,
            src_addr: e.src_addr,
        }
    }
}

/// A completion queue (`fi_cq_open`): the object operation completions
/// are queued into.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_cq` returned by
/// `fi_cq_open` — closed exactly once, in `Drop`, via `fi_close` — and
/// a borrow of the [`Domain`] it was opened on, so the close order (CQ
/// before domain) is borrow-checked. The CONTRACT it demands: no
/// endpoint may still be bound to this CQ when it drops —
/// [`crate::ep::Ep`] keeps its half by borrowing the `Cq`. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`): no
/// FI_THREAD_* promise is made, so safe code may not move or share a
/// `Cq` across threads.
pub struct Cq<'d> {
    fid: *mut fi_sys::bindings::fid_cq,
    format: CqFormat,
    /// The `fid_domain` this CQ was opened on (identity only,
    /// never dereferenced): every endpoint bind in this crate refuses a
    /// CQ from another domain (`-FI_EINVAL`, see
    /// [`Domain::progress_handle`](crate::domain::Domain::progress_handle)).
    domain: *const fi_sys::bindings::fid_domain,
    /// The close gate ([`crate::gate`]): shared by every cross-thread
    /// call on this CQ, exclusive across the bring-up and close of
    /// each endpoint bound to it.
    gate: CloseGate,
    _domain: PhantomData<&'d Domain<'d>>,
}

impl<'d> Cq<'d> {
    /// Open a completion queue on `domain` (`fi_cq_open`). The chosen
    /// [`CqFormat`] fixes the entry layout every read must interpret;
    /// [`Cq::read_tagged`] only works on a Cq opened with
    /// [`CqFormat::Tagged`] and asserts so.
    pub fn new(domain: &'d Domain<'d>, attr: &CqAttr) -> Result<Cq<'d>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_cq = std::ptr::null_mut();
        // SAFETY: `domain.fid` is a live domain handle (borrowed for
        // 'd, so it cannot drop while this Cq lives); `attr.raw` is a
        // fully-initialized fi_cq_attr that libfabric only reads
        // during the call; `fid` is a valid out-pointer and stays NULL
        // on failure; context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_cq_open(
                domain.as_ptr(),
                &mut attr.as_raw(),
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_cq_open returned 0 but a NULL CQ");
        Ok(Cq {
            fid,
            format: attr.format,
            domain: domain.as_ptr(),
            gate: CloseGate::new(),
            _domain: PhantomData,
        })
    }

    /// Read one completion entry (`fi_cq_read`, count = 1), polling:
    /// never blocks. Takes `&self`, not `&mut self`: a CQ is read
    /// *while* the endpoint that borrows it is alive (the canonical
    /// pattern — post, then poll), and `fi_cq_read` itself needs no
    /// exclusivity; the `!Sync` pin is what stops cross-thread sharing.
    ///
    /// This call is also the progress engine for
    /// `FI_PROGRESS_MANUAL` domains (the tcp;ofi_rxm baseline among
    /// them): retry loops for ops that returned `-FI_EAGAIN` drive
    /// progress through CQ reads like this one.
    ///
    /// - `Ok(Some(entry))` — one completion was dequeued.
    /// - `Ok(None)` — the queue is empty (`-FI_EAGAIN`).
    /// - `Err(Error(-259 /* FI_EAVAIL */))` — an **error** completion is
    ///   queued; drain it with [`Cq::readerr`] to learn what failed.
    /// - `Err(e)` — a real read failure.
    ///
    /// Panics if the CQ was not opened with [`CqFormat::Tagged`]:
    /// reading a different format's entries as
    /// `fi_cq_tagged_entry` would be a type confusion, and a wrong
    /// `format` field is a programming error, not a runtime condition.
    pub fn read_tagged(&self) -> Result<Option<TaggedEntry>, Error> {
        assert_eq!(
            self.format,
            CqFormat::Tagged,
            "read_tagged on a CQ opened with format {:?} (not Tagged): \
             the fi_cq_read buffer layout would be a type confusion",
            self.format
        );
        let mut entry: fi_sys::bindings::fi_cq_tagged_entry = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fid` is the live owned CQ handle; `entry` is a
        // valid fi_cq_tagged_entry the CQ writes into (the format
        // assert above guarantees the layout matches this CQ); count 1
        // requests at most one entry.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_cq_read(self.fid, &mut entry as *mut _ as *mut _, 1)
        };
        match rc {
            1 => Ok(Some(entry.into())),
            n if n == -(fi_sys::bindings::FI_EAGAIN as isize) => Ok(None),
            // An error completion is queued: hand the caller the errno
            // and the drain path (readerr) instead of swallowing it.
            n if n == -(fi_sys::bindings::FI_EAVAIL as isize) => {
                Err(Error(-(fi_sys::bindings::FI_EAVAIL as i32)))
            }
            0 => Ok(None),
            n if n < 0 => Err(Error(n as i32)),
            // count was 1, so >1 entries per read is a broken provider.
            n => panic!("fi_cq_read returned {n} entries for count = 1"),
        }
    }

    /// Drain the pending error completion (`fi_cq_readerr`,
    /// flags = 0), polling: never blocks.
    ///
    /// - `Ok(entry)` — one error completion was dequeued; `entry.err`
    ///   is the failure's libfabric errno.
    /// - `Err(Error(-FI_EAGAIN))` — no error completion is queued.
    /// - `Err(e)` — a real readerr failure.
    ///
    /// Read this only after a `fi_cq_read`-family call returned
    /// `-FI_EAVAIL`: the error entry exists because that read said so.
    pub fn readerr(&self) -> Result<CqErrEntry, Error> {
        let mut entry: fi_sys::bindings::fi_cq_err_entry = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fid` is the live owned CQ handle; `entry` is a
        // valid fi_cq_err_entry the CQ fills; flags 0 is documented as
        // permitted (the only 1.22 flag, FI_PEek, would be wrong
        // here anyway). fi_cq_readerr (the inline the shim calls)
        // itself presets entry.src_addr = FI_ADDR_NOTAVAIL.
        let rc = unsafe { fi_sys::bindings::fi_shim_cq_readerr(self.fid, &mut entry, 0) };
        match rc {
            1 => Ok(entry.into()),
            n if n == -(fi_sys::bindings::FI_EAGAIN as isize) => {
                Err(Error(-(fi_sys::bindings::FI_EAGAIN as i32)))
            }
            n if n < 0 => Err(Error(n as i32)),
            n => panic!("fi_cq_readerr returned {n} entries; the call reads one"),
        }
    }

    pub(crate) fn as_fid(&self) -> *mut fi_sys::bindings::fid {
        self.fid as *mut _
    }

    /// The domain this CQ was opened on (identity comparison only).
    pub(crate) fn domain_ptr(&self) -> *const fi_sys::bindings::fid_domain {
        self.domain
    }

    /// This CQ's close gate ([`crate::gate`]).
    pub(crate) fn gate(&self) -> &CloseGate {
        &self.gate
    }
}

impl Drop for Cq<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_cq_open returned; this
            // type keeps sole ownership and closes it exactly once,
            // here. The CONTRACT: no endpoint is still bound to this
            // CQ — `Ep` borrows the `Cq`, so the borrow checker has
            // already forced every `Ep` to drop first. fi_shim_close
            // is the shim for fi_close (see fi-sys/shim.h).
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
    use crate::av::AvAttr;
    use crate::testing::with_ep_stack;

    /// A freshly opened CQ reads empty: fi_cq_read → -FI_EAGAIN, and
    /// fi_cq_readerr → -FI_EAGAIN too (no error completion is queued).
    /// Real completion reads cannot be faked on one endpoint (an ep
    /// cannot send to itself — there is no loopback address), so
    /// entry-producing reads are proven by the multi-process ping test
    /// in tests/tagged_ping.rs.
    #[test]
    fn cq_fresh_reads_empty() {
        with_ep_stack(&AvAttr::new(), |dom, _av, _tx, _rx, _ep| {
            let cq = Cq::new(dom, &CqAttr::new(CqFormat::Tagged)).expect("fi_cq_open failed");
            assert!(cq.read_tagged().expect("fi_cq_read failed").is_none());
            let err = cq
                .readerr()
                .expect_err("fi_cq_readerr must report no entry");
            assert_eq!(err, Error(-(fi_sys::bindings::FI_EAGAIN as i32)));
        });
    }

    /// read_tagged must refuse to interpret a different format's
    /// entries — that would be a buffer type confusion.
    #[test]
    #[should_panic(expected = "not Tagged")]
    fn read_tagged_rejects_other_formats() {
        with_ep_stack(&AvAttr::new(), |dom, _av, _tx, _rx, _ep| {
            let cq = Cq::new(dom, &CqAttr::new(CqFormat::Msg)).expect("fi_cq_open failed");
            let _ = cq.read_tagged();
        });
    }
}
