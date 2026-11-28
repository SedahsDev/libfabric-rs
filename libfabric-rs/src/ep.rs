// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Endpoint: `fi_endpoint` + `fi_ep_bind` + `fi_enable`, and the tagged
//! messaging operations (`fi_tsend`/`fi_trecv`/`fi_tinject`).

use crate::av::{Av, FiAddr};
use crate::cq::Cq;
use crate::domain::Domain;
use crate::error::{check, Error};
use crate::info::Info;
use std::marker::PhantomData;

/// An active endpoint (`fi_endpoint`): the object that transmits and
/// receives, bound to its address vector and completion queues
/// (`fi_ep_bind`) and enabled (`fi_enable`) by the constructor.
///
/// The constructor performs the full, mandatory lifecycle from
/// fi_endpoint(3): create from an `fi_info` hint → bind the AV → bind
/// the TX CQ with `FI_TRANSMIT` → bind the RX CQ with `FI_RECV` →
/// `fi_enable`. There is no way to obtain an unbound or unenabled
/// `Ep` through safe code, so no data operation can be posted to a
/// half-built endpoint.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_ep` returned by
/// `fi_endpoint` — closed exactly once, in `Drop`, via `fi_close` — and
/// borrows of the [`Domain`], [`Av`] and both [`Cq`]s it was built
/// from, so the close order (endpoint **before** every bound resource)
/// is borrow-checked, not hoped for: an `Ep` cannot outlive the AV or
/// CQs it dispatches through. The CONTRACT it demands for the unsafe
/// tagged operations is per-operation and stated on each. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`): the
/// domain's FI_THREAD_* model is unknown to this wrapper, so safe code
/// may not move or share an `Ep` across threads.
pub struct Ep<'d, 'av, 'tx, 'rx> {
    fid: *mut fi_sys::bindings::fid_ep,
    _domain: PhantomData<&'d Domain<'d>>,
    _av: PhantomData<&'av Av<'d>>,
    _tx_cq: PhantomData<&'tx Cq<'d>>,
    _rx_cq: PhantomData<&'rx Cq<'d>>,
}

impl<'d> Domain<'d> {
    /// Create an endpoint from the `fi_info` hint `info` and bring it
    /// to the enabled state (`fi_endpoint` → `fi_ep_bind` AV →
    /// `fi_ep_bind` TX CQ with `FI_TRANSMIT` → `fi_ep_bind` RX CQ with
    /// `FI_RECV` → `fi_enable`).
    ///
    /// `tx` receives completions for transmit operations
    /// ([`Ep::tsend`]), `rx` for receives ([`Ep::trecv`]); both must be
    /// on this domain (the `'d` borrow states it). On any step's
    /// failure the partially-built endpoint is closed and the error
    /// returned — no handle leaks.
    pub fn endpoint<'av, 'tx, 'rx>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: `self.fid` is a live domain handle (borrowed for
        // 'd); `info` points into a live fi_info the call only reads;
        // `fid` is a valid out-pointer and stays NULL on failure;
        // context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_endpoint(
                self.as_ptr(),
                info.as_ptr() as *mut _,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_endpoint returned 0 but a NULL ep");

        // From here on the endpoint exists and must be closed on
        // failure: run the bind/enable sequence through a closure so
        // the error path is written exactly once.
        // SAFETY: `fid` is the live endpoint handle just created; the
        // bound fids are live (borrowed for the endpoint's whole
        // lifetime below); flags are the fi_ep_bind(3) completion-route
        // bits; fi_enable takes no arguments. All calls only touch
        // libfabric state through valid handles.
        let bring_up = || unsafe {
            check(fi_sys::bindings::fi_shim_ep_bind(fid, av.as_fid(), 0))?;
            check(fi_sys::bindings::fi_shim_ep_bind(
                fid,
                tx.as_fid(),
                fi_sys::bindings::FI_TRANSMIT as u64,
            ))?;
            check(fi_sys::bindings::fi_shim_ep_bind(
                fid,
                rx.as_fid(),
                fi_sys::bindings::FI_RECV as u64,
            ))?;
            check(fi_sys::bindings::fi_shim_enable(fid))
        };
        if let Err(e) = bring_up() {
            // SAFETY: `fid` is the live, owned endpoint handle; the
            // bind sequence failed, so closing it here is the
            // no-leak path. It has not been closed before (sole
            // ownership, created above) and the failure return drops
            // the only reference to it.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(e);
        }

        Ok(Ep {
            fid,
            _domain: PhantomData,
            _av: PhantomData,
            _tx_cq: PhantomData,
            _rx_cq: PhantomData,
        })
    }
}

impl Ep<'_, '_, '_, '_> {
    pub(crate) fn as_fid_ep(&self) -> *mut fi_sys::bindings::fid_ep {
        self.fid
    }

    /// This endpoint's raw provider address (`fi_getname`), the byte
    /// blob a peer inserts into its [`Av`] to obtain the `fi_addr_t`
    /// it sends to.
    ///
    /// Size-query pattern (verified against 1.22 tcp and tcp;ofi_rxm):
    /// the first call with a NULL buffer returns `-FI_ETOOSMALL` and
    /// writes the needed size through `len`; the second call with a
    /// buffer of that size copies the address out.
    ///
    /// Honest docs: the address is stable for the lifetime of the
    /// endpoint on 1.22's tcp-family providers; nothing here relies on
    /// cross-provider address stability, and no such promise is made.
    pub fn getname(&self) -> Result<Vec<u8>, Error> {
        let mut len: usize = 0;
        // SAFETY: `self.fid` is the live owned endpoint handle; a NULL
        // buffer with a valid length out-pointer is the size query.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_getname(
                self.fid as *mut fi_sys::bindings::fid,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc < 0 && rc != -(fi_sys::bindings::FI_ETOOSMALL as i32) {
            return Err(Error(rc));
        }
        assert!(len > 0, "fi_getname size query returned length 0");
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is exactly the `len` bytes getname itself asked
        // for; getname writes at most `len` bytes into it.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_getname(
                self.fid as *mut fi_sys::bindings::fid,
                buf.as_mut_ptr() as *mut _,
                &mut len,
            )
        };
        check(rc)?;
        if len <= buf.len() {
            buf.truncate(len);
        }
        Ok(buf)
    }

    /// Tagged send (`fi_tsend`, desc = NULL): queue `buf` to `dest`
    /// with tag `tag`. Returns when the operation is *queued* —
    /// completion is asynchronous, reported as a `fi_cq_tagged_entry`
    /// in the TX CQ with `op_context` == `context`.
    ///
    /// **`-FI_EAGAIN` is transient, not failure**: like every fi data
    /// operation, this call can refuse to queue (connection
    /// establishment in progress, transient queue pressure). Verified
    /// against 1.22.0 `tcp;ofi_rxm`: the *first* send to a new peer
    /// always returns `-FI_EAGAIN` while rxm's eager connection
    /// handshake runs. The caller retries, driving
    /// `FI_PROGRESS_MANUAL` progress with CQ reads
    /// ([`Cq::read_tagged`]) between attempts. This wrapper does NOT
    /// hide the retry behind a loop — that would paper over the
    /// request-based semantics the charter forbids hiding.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep (this is why the
    /// operation is `unsafe`): `buf` (all `buf.len()` bytes) must
    /// remain valid and unmodified until the send completion with this
    /// operation's `context` has been read from the TX CQ — libfabric
    /// reads the buffer lazily during transfer, not during this call.
    /// `context` is opaque to libfabric (never dereferenced by it);
    /// keep it valid until the completion is read and use it to
    /// correlate.
    ///
    /// `desc` is NULL: providers requiring a memory-region descriptor
    /// with every send (mr_mode `FI_MR_LOCAL`) are not supported until
    /// the MR epic; the tcp-family providers 1.22 exercises do not.
    pub unsafe fn tsend(
        &self,
        buf: &[u8],
        dest: FiAddr,
        tag: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle (bound
        // to the AV and CQs, enabled — the constructor's invariant);
        // `buf` points to readable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL is the no-MR case documented
        // above; `dest` came from this ep's bound AV; `context` is the
        // caller's opaque correlation value.
        let rc = fi_sys::bindings::fi_shim_tsend(
            self.fid,
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            dest,
            tag,
            context,
        );
        check(rc as i32)
    }

    /// Tagged receive (`fi_trecv`, desc = NULL): post `buf` to receive
    /// a message with tag `tag` from `src`
    /// ([`FI_ADDR_UNSPEC`](crate::av::FI_ADDR_UNSPEC) accepts any
    /// source), ignoring the `ignore` low-order tag bits when
    /// matching. Returns when the receive is *posted* — completion is
    /// asynchronous, reported as a `fi_cq_tagged_entry` in the RX CQ
    /// with `op_context` == `context`, `len` = received bytes, `tag` =
    /// matched tag, `buf` = this buffer.
    ///
    /// `-FI_EAGAIN` is transient (receive-entry pool pressure): retry
    /// with progress in between, as for [`Ep::tsend`].
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` bytes) must remain valid and unmodified until the
    /// receive completion with this operation's `context` has been
    /// read from the RX CQ — the provider writes into it lazily, not
    /// during this call. `context` is opaque to libfabric.
    ///
    /// `desc` is NULL: as for [`Ep::tsend`], until the MR epic.
    pub unsafe fn trecv(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        tag: u64,
        ignore: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // points to writable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL as documented; `src` is
        // FI_ADDR_UNSPEC or an AV address; `context` is the caller's
        // opaque correlation value.
        let rc = fi_sys::bindings::fi_shim_trecv(
            self.fid,
            buf.as_mut_ptr() as *mut _,
            buf.len(),
            std::ptr::null_mut(),
            src,
            tag,
            ignore,
            context,
        );
        check(rc as i32)
    }

    /// Eager tagged send (`fi_tinject`): the provider copies `buf`
    /// synchronously into its own eager buffer, so the buffer may die
    /// the moment this returns — this operation is **safe** for that
    /// exact reason. **No send completion is generated** for an
    /// inject **that completes successfully** — a FAILED inject can
    /// still queue an error completion into the error CQ (fi_msg.3's
    /// wording), so drain errors the same way as other ops; the
    /// peer's receive completion is the only evidence a successful
    /// operation happened, and `context` correlation does not apply.
    ///
    /// Returns `-FI_EMSGSIZE` (as `Err`) when `buf` exceeds the
    /// endpoint's `inject_size` (from the `fi_info` hint it was built
    /// from); poll that error case in code instead of trying large
    /// buffers blind.
    pub fn tinject(&self, buf: &[u8], dest: FiAddr, tag: u64) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // is readable for the duration of the call and the provider
        // copies it synchronously (that is fi_inject's contract — it
        // is why this wrapper is safe); `dest` came from the bound AV.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_tinject(
                self.fid,
                buf.as_ptr() as *const _,
                buf.len(),
                dest,
                tag,
            )
        };
        check(rc as i32)
    }
}

impl Drop for Ep<'_, '_, '_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_endpoint returned;
            // this type keeps sole ownership and closes it exactly
            // once, here. The CONTRACT: nothing was still in flight
            // that required the endpoint — posted-but-unread
            // completions in the bound CQs are dropped with it (their
            // buffers' validity contracts end here). The borrow
            // checker has already ordered every close after this one:
            // AV, CQs and domain outlive this Ep by construction.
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
    use crate::testing::with_ep_stack;

    /// fi_getname is stable across calls and returns the exact bytes
    /// the AV accepts (insert+lookup agreement is asserted in the AV
    /// tests; here it is the ep's own API under test).
    #[test]
    fn ep_getname_is_stable() {
        with_ep_stack(&crate::av::AvAttr::new(), |_dom, _av, _tx, _rx, ep| {
            let a = ep.getname().expect("fi_getname failed");
            let b = ep.getname().expect("second fi_getname failed");
            assert!(!a.is_empty(), "fi_getname returned an empty address");
            assert_eq!(a, b, "fi_getname must be stable while the ep lives");
        });
    }
}
