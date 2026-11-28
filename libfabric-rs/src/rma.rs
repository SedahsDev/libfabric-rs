// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! RMA: `fi_write` / `fi_read` / `fi_inject_write` — the one-sided
//! operations that move bytes between PEs without a matching post at
//! the target.

use crate::av::FiAddr;
use crate::ep::Ep;
use crate::error::{check, Error};
use std::os::raw::c_void;

impl Ep<'_, '_, '_, '_, '_, '_, '_> {
    /// Remote write (`fi_write`, desc = NULL): copy `buf.len()` bytes
    /// from this endpoint into the peer `dest`'s memory region, at
    /// `remote_addr` within the region registered with `mr_key`.
    /// Returns when the operation is *queued* — completion is
    /// asynchronous, reported as an entry in the TX CQ with
    /// `op_context` == `context`.
    ///
    /// **The addressing model** (fi_rma.3, fi_mr.3): the pair
    /// (`remote_addr`, `mr_key`) names a byte range inside a region
    /// the PEER registered — obtained by the peer calling
    /// [`crate::mr::Mr::key`] on its region and sending key and base
    /// address to you. How `remote_addr` maps into the region is the
    /// peer provider's `mr_mode`: a 0-based offset into the region
    /// when `FI_MR_VIRT_ADDR` is clear (verified: 1.22.0
    /// `tcp;ofi_rxm`, mr_mode 0), the peer's virtual address when it is
    /// set. This crate does not know the peer's mr_mode — the
    /// application's address exchange must agree on which convention
    /// the pair uses.
    ///
    /// **`-FI_EAGAIN` is transient, not failure**: as with the tagged
    /// operations, the first RMA op to a new peer can refuse to queue
    /// while the provider's connection handshake runs; retry with
    /// progress ([`crate::cq::Cq::read_tagged`]) in between. Not hidden
    /// here — that would paper over the request-based semantics the
    /// charter forbids hiding.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep (why this is `unsafe`):
    /// `buf` (all `buf.len()` bytes) must remain valid and unmodified
    /// until the completion with this operation's `context` has been
    /// read from the TX CQ — libfabric reads it lazily. `context` is
    /// opaque to libfabric. `remote_addr` + `mr_key` must address a
    /// region the peer registered with remote-write access and still
    /// has live — writing outside it is provider-level UB, not an
    /// error return.
    ///
    /// `desc` is NULL: providers requiring a local memory descriptor
    /// with every operation (`FI_MR_LOCAL`) are not supported; the
    /// tcp-family providers 1.22 exercises do not (the same caveat as
    /// [`Ep::tsend`]).
    pub unsafe fn write(
        &self,
        buf: &[u8],
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle (bound
        // and enabled — the constructor's invariant); `buf` points to
        // readable bytes for the duration of the call (keeping them
        // valid until completion is the caller's CONTRACT above); desc
        // NULL as documented; `dest` came from this ep's bound AV;
        // `remote_addr`/`mr_key` are the caller's peer-addressing pair;
        // `context` is the caller's opaque correlation value.
        let rc = fi_sys::bindings::fi_shim_write(
            self.as_fid_ep(),
            buf.as_ptr() as *const c_void,
            buf.len(),
            std::ptr::null_mut(),
            dest,
            remote_addr,
            mr_key,
            context,
        );
        check(rc as i32)
    }

    /// Remote read (`fi_read`, desc = NULL): fetch `buf.len()` bytes
    /// from the peer `src`'s memory region — at `remote_addr` within
    /// the region registered with `mr_key` — into `buf`. Returns when
    /// the operation is *queued*; the data lands in `buf` lazily, and
    /// completion is reported in the TX CQ with `op_context` ==
    /// `context` (a READ is a transmit-side operation: the request
    /// travels to the peer and the data comes back).
    ///
    /// The addressing model and the `-FI_EAGAIN` retry semantics are
    /// as for [`Ep::write`].
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` bytes) must remain valid and untouched until the
    /// completion with this operation's `context` has been read from
    /// the TX CQ — the provider writes the fetched data into it lazily.
    /// `context` is opaque to libfabric. `remote_addr` + `mr_key` must
    /// address a region the peer registered with remote-read access
    /// and still has live.
    ///
    /// `desc` is NULL, as for [`Ep::write`].
    pub unsafe fn read(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // points to writable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL as documented; `src` came from the
        // bound AV; `remote_addr`/`mr_key` are the caller's
        // peer-addressing pair; `context` is the caller's opaque
        // correlation value.
        let rc = fi_sys::bindings::fi_shim_read(
            self.as_fid_ep(),
            buf.as_mut_ptr() as *mut c_void,
            buf.len(),
            std::ptr::null_mut(),
            src,
            remote_addr,
            mr_key,
            context,
        );
        check(rc as i32)
    }

    /// Eager remote write (`fi_inject_write`): the provider copies
    /// `buf` synchronously into its own eager buffer, so the buffer
    /// may die the moment this returns — safe for that exact reason.
    /// **No send completion is generated** for a successful inject (a
    /// FAILED one can still queue an error completion into the error
    /// CQ — drain errors the same way as other ops); the only evidence
    /// the write landed is protocol-level, and `context` correlation
    /// does not apply.
    ///
    /// Returns `-FI_EMSGSIZE` (as `Err`) when `buf` exceeds the
    /// endpoint's `inject_size` (64 bytes on 1.22.0 `tcp;ofi_rxm`).
    /// Addressing model as for [`Ep::write`]; retry-on-EAGAIN as for
    /// the other one-sided ops (this one, too, can meet the
    /// connection-handshake EAGAIN).
    pub fn inject_write(
        &self,
        buf: &[u8],
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // is readable for the duration of the call and the provider
        // copies it synchronously (fi_inject's contract — why this
        // wrapper is safe); `dest` came from the bound AV;
        // `remote_addr`/`mr_key` are the caller's peer-addressing pair.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_inject_write(
                self.as_fid_ep(),
                buf.as_ptr() as *const c_void,
                buf.len(),
                dest,
                remote_addr,
                mr_key,
            )
        };
        check(rc as i32)
    }
}
