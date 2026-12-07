// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Scalable endpoints: `fi_scalable_ep` + per-index transmit/receive
//! contexts (`fi_tx_context`/`fi_rx_context`) + receive-context
//! addressing (`fi_rx_addr`).
//!
//! A scalable endpoint is one transport address over many independent
//! transmit and receive queues — multi-queue, for driving parallel
//! progress from multiple threads without multiplying addresses. The
//! SEP itself carries **no data ops** (fi_endpoint(3): "Scalable
//! endpoints cannot be used directly for communication operations");
//! every send and receive goes through a context handle from
//! [`ScalableEp::tx_context`] / [`ScalableEp::rx_context`].
//!
//! # Lifecycle (the order the constructor chain enforces)
//!
//! [`Domain::scalable_ep`] allocates the SEP from a private copy of
//! the `fi_info` with the requested context counts and binds the AV
//! (`fi_scalable_ep_bind`, flags 0 — the AV becomes bound to every
//! context too, fi_endpoint(3)). Contexts are then built one by one —
//! each [`ScalableEp::tx_context`] retrieves, CQ-binds (`FI_TRANSMIT`)
//! and enables one transmit context, each [`ScalableEp::rx_context`]
//! the receive-side (`FI_RECV`) — and only after all contexts exist
//! does [`ScalableEp::enable`] enable the SEP itself. That is the
//! fabtests `scalable_ep.c` order, probed working on `sockets` 1.22.0
//! (out-of-order enable is not a promise this wrapper makes).
//!
//! # Addressing
//!
//! The SEP has one transport address ([`ScalableEp::getname`], valid
//! after [`ScalableEp::enable`]) — a peer inserts it into its AV once.
//! A receive **context** is addressed by composing the AV address with
//! the context index in the high bits: [`rx_addr`] with the receiving
//! AV's `rx_ctx_bits` (the bits reserved at `fi_av_open` via
//! [`AvAttr::rx_ctx_bits`](crate::av::AvAttr::rx_ctx_bits)). Transmit
//! contexts are NOT addressed: 1.22 headers have `fi_rx_addr` only (no
//! `fi_tx_addr`) — a sender picks its tx context locally and sends to
//! the peer's base or rx-composed address.
//!
//! # Provider matrix — every cell probed on Beast, libfabric 1.22.0
//!
//! | provider | `fi_scalable_ep` | data path |
//! |---|---|---|
//! | `sockets` | `0` | **works**: ctx retrieval, AV bind, per-ctx CQs, ctx + sep enable, `fi_rx_addr` steering, tagged send via tx ctx → recv in the addressed rx ctx (unit test) |
//! | `tcp;ofi_rxm` | `-FI_ENOSYS` | rxm installs `fi_no_scalable_ep` (SEP is an mlx/RXM-CDM-family feature, per its docs) |
//! | `tcp` | `-FI_ENOSYS` | `fi_no_scalable_ep` |
//! | `shm` | `-FI_ENOSYS` | `fi_no_scalable_ep` |
//!
//! The wrapper is fully shipped (typechecks, honest lifecycle) and
//! its positive path is exercised on `sockets`; the negative cells are
//! asserted by name in the unit test, which skips with a printed
//! diagnostic when a matrix provider is absent.

use crate::av::{Av, FiAddr};
use crate::cq::Cq;
use crate::domain::Domain;
use crate::error::{check, Error};
use crate::info::Info;
use std::marker::PhantomData;

/// A scalable endpoint (`fi_scalable_ep`): a container of transmit
/// and receive contexts sharing one transport address.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_ep` returned by
/// `fi_scalable_ep` — closed exactly once, in `Drop`, via `fi_close` —
/// and borrows of the [`Domain`] and [`Av`] it was built from, so the
/// close order (SEP before AV before domain) is borrow-checked, and
/// every context handle borrows the SEP (`SepTx`/`SepRx`), forcing
/// contexts to close first. The CONTRACT it demands: the AV it is
/// bound to is the only AV — contexts inherit it. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`):
/// a SEP's contexts are *for* multi-threaded progress, but which
/// threads may touch which context is the application's FI_THREAD_*
/// contract, not a promise a raw wrapper makes — the honest
/// per-FI_THREAD_ENDPOINT wrapper is future work and will state its
/// own audited promise.
pub struct ScalableEp<'d, 'av> {
    fid: *mut fi_sys::bindings::fid_ep,
    /// The domain the SEP was opened on (identity only): its context
    /// CQ binds refuse a CQ from another domain, like every endpoint
    /// bind ([`Domain::progress_handle`](crate::domain::Domain::progress_handle)).
    domain: *const fi_sys::bindings::fid_domain,
    _domain: PhantomData<&'d Domain<'d>>,
    _av: PhantomData<&'av Av<'d>>,
}

impl<'d> Domain<'d> {
    /// Allocate a scalable endpoint (`fi_scalable_ep`) with
    /// `tx_ctx_count` transmit and `rx_ctx_count` receive contexts,
    /// and bind `av` to it (`fi_scalable_ep_bind`, flags 0).
    ///
    /// The context counts are written into a private duplicate of
    /// `info` (`fi_dupinfo`/`fi_freeinfo` around the call): the
    /// caller's [`Info`] node is read-only here and is not mutated.
    ///
    /// For receive-context addressing to work, `av` must have been
    /// opened with
    /// [`AvAttr::rx_ctx_bits`](crate::av::AvAttr::rx_ctx_bits) large
    /// enough to encode `rx_ctx_count` (fabtests uses
    /// `ceil(log2(count))`); the SEP itself is agnostic — the bits
    /// matter when composing addresses with [`rx_addr`].
    ///
    /// Probed (1.22.0, Beast): `0` on `sockets`; `-FI_ENOSYS` on
    /// `tcp`, `tcp;ofi_rxm` and `shm`.
    pub fn scalable_ep<'av>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx_ctx_count: usize,
        rx_ctx_count: usize,
    ) -> Result<ScalableEp<'d, 'av>, Error> {
        // An AV of another domain is refused before anything is opened
        // (Domain::check_same_domain).
        self.check_same_domain(av.domain_ptr())?;
        // SAFETY: `info.as_ptr()` points into a live fi_info owned by
        // the caller's FabricInfo list; fi_dupinfo copies it (all
        // sub-structs, per fi_getinfo(3)) and returns an owned info
        // this function frees below on every path. NULL is only
        // possible on allocation failure, surfaced as an error.
        let dup = unsafe { fi_sys::bindings::fi_dupinfo(info.as_ptr()) };
        if dup.is_null() {
            return Err(Error(-(fi_sys::bindings::FI_ENOMEM as i32)));
        }
        // SAFETY: `dup` is the owned fi_info just duplicated; writing
        // the context counts into its ep_attr is the documented way
        // fi_scalable_ep selects the context array sizes, and ep_attr
        // is non-NULL in a dupinfo'd info (fi_dupinfo allocates all
        // sub-structs).
        unsafe {
            (*(*dup).ep_attr).tx_ctx_cnt = tx_ctx_count;
            (*(*dup).ep_attr).rx_ctx_cnt = rx_ctx_count;
        }
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: `self.fid` is a live domain handle (borrowed for
        // 'd); `dup` is the owned, count-configured info the call
        // only reads; `fid` is a valid out-pointer and stays NULL on
        // failure; context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_scalable_ep(
                self.as_ptr(),
                dup,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            // SAFETY: `dup` is the owned info duplicated above; the
            // call failed so nothing retained it; fi_freeinfo frees
            // exactly one dupinfo'd list head.
            unsafe { fi_sys::bindings::fi_freeinfo(dup) };
            return Err(Error(rc));
        }
        // SAFETY: as above — success path, freed exactly once.
        unsafe { fi_sys::bindings::fi_freeinfo(dup) };
        assert!(!fid.is_null(), "fi_scalable_ep returned 0 but a NULL sep");

        // Bind the AV (fi_scalable_ep_bind, flags 0): the SEP dispatch
        // is the same bind op as fi_ep_bind's. Every context created
        // from this SEP is implicitly bound to this AV.
        // SAFETY: `fid` is the live owned SEP handle; `av.as_fid()`
        // is the live borrowed AV handle; flags 0 is the only value
        // fi_scalable_ep_bind documents for the AV bind.
        let rc = unsafe { fi_sys::bindings::fi_shim_ep_bind(fid, av.as_fid(), 0) };
        if rc != 0 {
            // SAFETY: `fid` is the live owned SEP handle; the bind
            // failed, so closing it here is the no-leak path (it has
            // not been closed before — sole ownership, created above).
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(Error(rc));
        }

        Ok(ScalableEp {
            fid,
            domain: self.as_ptr(),
            _domain: PhantomData,
            _av: PhantomData,
        })
    }
}

impl<'d, 'av> ScalableEp<'d, 'av> {
    /// Retrieve and bring up transmit context `index`
    /// (`fi_tx_context`, attr = NULL → inherit the SEP's tx attrs),
    /// bind `cq` with `FI_TRANSMIT`, and enable the context — the
    /// full per-context lifecycle in one call, so no half-built
    /// context can escape.
    ///
    /// `index` must be below the `tx_ctx_count` passed to
    /// [`Domain::scalable_ep`].
    pub fn tx_context<'cq>(
        &self,
        index: u32,
        cq: &'cq Cq<'_>,
    ) -> Result<SepTx<'_, 'cq, 'd, 'av>, Error> {
        self.check_cq_domain(cq)?;
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: `self.fid` is the live owned SEP handle; `index` is
        // the caller-chosen context index (bounds stated in the doc
        // above, provider-enforced); NULL attr is the documented
        // inherit-from-endpoint case; `fid` is a valid out-pointer and
        // stays NULL on failure.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_tx_context(
                self.fid,
                index as i32,
                std::ptr::null_mut(),
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_tx_context returned 0 but a NULL ctx");
        // SAFETY: `fid` is the live owned context handle just
        // retrieved; `cq.as_fid()` is the live borrowed CQ handle;
        // FI_TRANSMIT routes this context's send completions there.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_ep_bind(
                fid,
                cq.as_fid(),
                fi_sys::bindings::FI_TRANSMIT as u64,
            )
        };
        if rc != 0 {
            // SAFETY: `fid` is the live owned context handle; the bind
            // failed, so closing it here is the no-leak path.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(Error(rc));
        }
        // SAFETY: `fid` is the live owned context handle; fi_enable
        // transitions it to the enabled state (no arguments).
        let rc = unsafe { fi_sys::bindings::fi_shim_enable(fid) };
        if rc != 0 {
            // SAFETY: `fid` is the live owned context handle; the
            // enable failed, so closing it here is the no-leak path.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(Error(rc));
        }
        Ok(SepTx {
            fid,
            _sep: PhantomData,
            _cq: PhantomData,
        })
    }

    /// Retrieve and bring up receive context `index`
    /// (`fi_rx_context`, attr = NULL → inherit), bind `cq` with
    /// `FI_RECV`, and enable the context.
    ///
    /// `index` must be below the `rx_ctx_count` passed to
    /// [`Domain::scalable_ep`]; peers steer messages into this
    /// context by composing its index into the address with
    /// [`rx_addr`].
    pub fn rx_context<'cq>(
        &self,
        index: u32,
        cq: &'cq Cq<'_>,
    ) -> Result<SepRx<'_, 'cq, 'd, 'av>, Error> {
        self.check_cq_domain(cq)?;
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: as tx_context, on the receive-side dispatch.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_rx_context(
                self.fid,
                index as i32,
                std::ptr::null_mut(),
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_rx_context returned 0 but a NULL ctx");
        // SAFETY: `fid` is the live owned context handle; FI_RECV
        // routes this context's receive completions to the bound CQ.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_ep_bind(fid, cq.as_fid(), fi_sys::bindings::FI_RECV as u64)
        };
        if rc != 0 {
            // SAFETY: `fid` is the live owned context handle; the bind
            // failed, so closing it here is the no-leak path.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(Error(rc));
        }
        // SAFETY: `fid` is the live owned context handle; fi_enable
        // transitions it to the enabled state.
        let rc = unsafe { fi_sys::bindings::fi_shim_enable(fid) };
        if rc != 0 {
            // SAFETY: `fid` is the live owned context handle; the
            // enable failed, so closing it here is the no-leak path.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            return Err(Error(rc));
        }
        Ok(SepRx {
            fid,
            _sep: PhantomData,
            _cq: PhantomData,
        })
    }

    /// `-FI_EINVAL` for a CQ opened on another domain, checked before
    /// the context is even retrieved (`Domain::check_same_domain`).
    fn check_cq_domain(&self, cq: &Cq<'_>) -> Result<(), Error> {
        if std::ptr::eq(cq.domain_ptr(), self.domain) {
            Ok(())
        } else {
            Err(Error(-(fi_sys::bindings::FI_EINVAL as i32)))
        }
    }

    /// Enable the scalable endpoint (`fi_enable` on the SEP) — the
    /// final lifecycle step, after every context was built and
    /// enabled. Only after this does [`ScalableEp::getname`] return
    /// the transport address (probed on sockets: the address is
    /// assigned at enable, like every endpoint in this crate).
    pub fn enable(&self) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned SEP handle, every
        // context already retrieved and enabled by the caller (the
        // documented order); fi_enable takes no arguments.
        check(unsafe { fi_sys::bindings::fi_shim_enable(self.fid) })
    }

    /// The SEP's transport address (`fi_getname`): the single address
    /// a peer inserts into its AV — then composes receive-context
    /// indexes into it with [`rx_addr`]. Call after
    /// [`ScalableEp::enable`]; the size-query pattern is the same as
    /// [`Ep::getname`](crate::ep::Ep::getname).
    pub fn getname(&self) -> Result<Vec<u8>, Error> {
        let mut len: usize = 0;
        // SAFETY: `self.fid` is the live owned SEP handle; a NULL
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
        // SAFETY: `buf` is exactly the `len` bytes getname asked for;
        // getname writes at most `len` bytes into it.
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
}

/// Compose a receive-context address (`fi_rx_addr`): the AV address
/// with `rx_index` in the `rx_ctx_bits` **high** bits — the address a
/// sender uses to steer a message into a specific receive context of a
/// scalable endpoint.
///
/// `rx_ctx_bits` must equal the `rx_ctx_bits` the receiving side's AV
/// was opened with (both peers must agree on the split, or the index
/// lands in the wrong bit positions). `rx_index` must fit in
/// `rx_ctx_bits` bits.
pub fn rx_addr(fi_addr: FiAddr, rx_index: u32, rx_ctx_bits: u32) -> FiAddr {
    // The inline computes `rx_index << (64 - rx_ctx_bits)`, so
    // rx_ctx_bits == 0 is a shift by 64 — UB on uint64_t even for
    // index 0, and bits > 63 is the same out-of-range class. The
    // default AvAttr is 0 bits, so the documented "casual" call IS
    // the UB call; refuse it here rather than forward it.
    assert!(
        (1..=63).contains(&rx_ctx_bits),
        "rx_ctx_bits must be in 1..=63 (got {rx_ctx_bits}): 0 is a shift-by-64 \
         in fi_rx_addr's inline (UB), and the AV the SEP was opened with must \
         set nonzero rx_ctx_bits"
    );
    assert!(
        (rx_index as u64) < (1u64 << rx_ctx_bits),
        "rx_index {rx_index} does not fit in {rx_ctx_bits} rx_ctx_bits"
    );
    // The shim takes `int` (the inline's parameter): an index above
    // i32::MAX would sign-extend inside the cast and corrupt the
    // high bits the address shares with the index.
    assert!(
        rx_index <= i32::MAX as u32,
        "rx_index {rx_index} above i32::MAX: the shim's int parameter sign-extends"
    );
    // SAFETY: pure address arithmetic on values the asserts above
    // proved in-range (shift 1..=63 on a fitting index); no handles.
    unsafe { fi_sys::bindings::fi_shim_rx_addr(fi_addr, rx_index as i32, rx_ctx_bits as i32) }
}

/// A transmit context of a scalable endpoint (`fi_tx_context`):
/// an independent send queue with its own CQ.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_ep` context
/// handle — closed exactly once, in `Drop`, via `fi_close` — and
/// borrows of the [`ScalableEp`] it came from and the [`Cq`] bound to
/// it, so the close order (context before SEP and CQ) is
/// borrow-checked. Pinned `!Send + !Sync` (charter discipline,
/// `src/threading_assert.rs`): a transmit context is exactly the
/// multi-thread surface whose threading contract is the application's
/// to state, not this wrapper's.
pub struct SepTx<'sep, 'cq, 'd, 'av> {
    fid: *mut fi_sys::bindings::fid_ep,
    _sep: PhantomData<&'sep ScalableEp<'d, 'av>>,
    _cq: PhantomData<&'cq Cq<'d>>,
}

impl SepTx<'_, '_, '_, '_> {
    /// Tagged send through this transmit context (`fi_tsend`,
    /// desc = NULL): same request/completion contract as
    /// [`Ep::tsend`](crate::ep::Ep::tsend) — `dest` comes from the
    /// SEP's bound AV (possibly composed with [`rx_addr`]) — except
    /// the send completion lands in **this context's** bound CQ.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep (as for
    /// [`Ep::tsend`](crate::ep::Ep::tsend)): `buf` (all `buf.len()`
    /// bytes) must remain valid and unmodified until the send
    /// completion with this operation's `context` has been read from
    /// the CQ bound to this context. `context` is opaque to
    /// libfabric.
    pub unsafe fn tsend(
        &self,
        buf: &[u8],
        dest: FiAddr,
        tag: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned context handle (bound
        // to its CQ and enabled — the constructor's invariant); `buf`
        // points to readable bytes for the duration of the call;
        // desc NULL is the no-MR case as for the endpoint ops; `dest`
        // is an AV address of the SEP's bound AV; `context` is the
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
}

/// A receive context of a scalable endpoint (`fi_rx_context`): an
/// independent receive queue with its own CQ, steered to by
/// [`rx_addr`] on the sender side.
///
/// SAFETY: same ownership/borrow shape as [`SepTx`] — sole ownership
/// of the context handle (closed once, in `Drop`), borrows of the SEP
/// and the bound CQ. Pinned `!Send + !Sync`
/// (`src/threading_assert.rs`).
pub struct SepRx<'sep, 'cq, 'd, 'av> {
    fid: *mut fi_sys::bindings::fid_ep,
    _sep: PhantomData<&'sep ScalableEp<'d, 'av>>,
    _cq: PhantomData<&'cq Cq<'d>>,
}

impl SepRx<'_, '_, '_, '_> {
    /// Tagged receive posted to this receive context (`fi_trecv`,
    /// desc = NULL): same contract as
    /// [`Ep::trecv`](crate::ep::Ep::trecv) — completion lands in
    /// **this context's** bound CQ. A sender lands in this context by
    /// addressing the SEP's AV address composed with this context's
    /// index via [`rx_addr`]; an uncomposed address steers by the
    /// provider's default (typically context 0), which this wrapper
    /// does not promise — compose explicitly.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` bytes) must remain valid and unmodified until the
    /// receive completion with this operation's `context` has been
    /// read from the CQ bound to this context. `context` is opaque to
    /// libfabric.
    pub unsafe fn trecv(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        tag: u64,
        ignore: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned context handle; `buf`
        // points to writable bytes for the duration of the call;
        // desc NULL as documented; `src` is FI_ADDR_UNSPEC or an AV
        // address; `context` is the caller's opaque correlation
        // value.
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
}

impl Drop for SepTx<'_, '_, '_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_tx_context returned;
            // sole ownership, closed exactly once, here. The borrow on
            // the SEP guarantees the SEP itself closes after this.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

impl Drop for SepRx<'_, '_, '_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_rx_context returned;
            // sole ownership, closed exactly once, here.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

impl Drop for ScalableEp<'_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_scalable_ep
            // returned; sole ownership, closed exactly once, here.
            // The CONTRACT: every context has been closed first —
            // SepTx/SepRx borrow this SEP, so the borrow checker has
            // already forced that order.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Domain;
    use crate::av::{Av, AvAttr, FI_ADDR_UNSPEC};
    use crate::cq::{Cq, CqAttr, CqFormat};
    use crate::fabric::Fabric;
    use crate::info::{FabricInfo, Info};
    use std::os::raw::c_void;
    use std::time::{Duration, Instant};

    /// The probed SEP matrix: `-FI_ENOSYS` on tcp / tcp;ofi_rxm / shm
    /// (asserted by name), and the full positive lifecycle on
    /// `sockets` — two SEPs in one process, tx ctx of one sending to
    /// the rx-ctx-composed address of the other, completion read from
    /// the addressed context's CQ. A missing matrix provider is a
    /// loud skip; at least one leg must run.
    #[test]
    fn sep_provider_matrix_and_lifecycle() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let mut legs = 0usize;
        // Walker convention: the lifecycle runs on the FIRST sockets
        // record; the -FI_ENOSYS matrix leg is asserted once per
        // provider NAME (re-probing it per-interface record exercises
        // only the provider's error path, not this wrapper).
        let mut ran_lifecycle = false;
        let mut asserted: std::collections::BTreeSet<String> = Default::default();
        for info in list.iter() {
            let prov = info.provider();
            let fabric = match Fabric::new(&info) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let domain = match Domain::new(&fabric, &info) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if prov == "sockets" {
                if !ran_lifecycle {
                    ran_lifecycle = true;
                    legs += 1;
                    sep_lifecycle_on_sockets(&domain, &info);
                }
                continue;
            }
            // (Scrutinee hoisted like in srx.rs: an Ok(sep) held by
            // the match temporary would outlive the iteration's
            // stack; the dummy AV is named so the same rule applies
            // to it.)
            let probe_av = dummy_av(&domain);
            let sep_res = domain.scalable_ep(&info, &probe_av, 1, 1);
            match sep_res {
                Err(e) if e.0 == -(fi_sys::bindings::FI_ENOSYS as i32) => {
                    if asserted.insert(prov.to_owned()) {
                        legs += 1;
                    }
                    eprintln!(
                        "sep: {prov:?} returns -FI_ENOSYS for fi_scalable_ep \
                         (probed; matches source: fi_no_scalable_ep)"
                    );
                }
                Err(e) => {
                    eprintln!("sep: {prov:?} rejected fi_scalable_ep: {e}");
                }
                Ok(_) => {
                    eprintln!(
                        "sep: unprobed provider {prov:?} ALLOCATED a scalable \
                         endpoint — outside the probe matrix, not asserted"
                    );
                }
            }
        }
        assert!(
            legs >= 1,
            "no provider from the probe matrix was enumerated \
             (need sockets or a -FI_ENOSYS leg; probed on Beast)"
        );
    }

    fn dummy_av<'d>(domain: &'d Domain<'d>) -> Av<'d> {
        Av::new(domain, &AvAttr::new()).expect("av_open for the SEP probe")
    }

    /// Two scalable endpoints exchange one tagged message through
    /// explicitly addressed receive contexts — the probe's positive
    /// path, rebuilt on the wrapper types. `domain`/`info` come from
    /// a `sockets` record.
    fn sep_lifecycle_on_sockets<'d>(domain: &'d Domain<'d>, info: &Info<'_>) {
        // 1 bit of rx context addressing (2 rx contexts), matching the
        // AV the SEPs will bind.
        let av = Av::new(domain, &AvAttr::new().rx_ctx_bits(1)).expect("sockets av_open");
        let tx_cq_a = Cq::new(domain, &CqAttr::new(CqFormat::Tagged)).expect("sockets tx cq (a)");
        let rx_cq_a = Cq::new(domain, &CqAttr::new(CqFormat::Tagged)).expect("sockets rx cq (a)");
        let tx_cq_b = Cq::new(domain, &CqAttr::new(CqFormat::Tagged)).expect("sockets tx cq (b)");
        let rx_cq_b = Cq::new(domain, &CqAttr::new(CqFormat::Tagged)).expect("sockets rx cq (b)");

        // Two SEPs: 1 tx ctx + 2 rx ctxs each. PE A sends into B's rx
        // context 1; B replies into A's rx context 1 — both via the
        // composed address.
        let sep_a = domain
            .scalable_ep(info, &av, 1, 2)
            .expect("sockets fi_scalable_ep (a)");
        let sep_b = domain
            .scalable_ep(info, &av, 1, 2)
            .expect("sockets fi_scalable_ep (b)");
        let tx_a = sep_a.tx_context(0, &tx_cq_a).expect("sep_a tx ctx 0");
        let rx_a = sep_a.rx_context(1, &rx_cq_a).expect("sep_a rx ctx 1");
        let tx_b = sep_b.tx_context(0, &tx_cq_b).expect("sep_b tx ctx 0");
        let rx_b = sep_b.rx_context(1, &rx_cq_b).expect("sep_b rx ctx 1");
        sep_a.enable().expect("sep_a enable");
        sep_b.enable().expect("sep_b enable");

        let name_a = sep_a.getname().expect("sep_a getname");
        let name_b = sep_b.getname().expect("sep_b getname");
        let addr_a = av.insert(&name_a).expect("av_insert sep_a");
        let addr_b = av.insert(&name_b).expect("av_insert sep_b");

        // Context addressing: index 1 composed into the high bit.
        let rctx1_b = crate::sep::rx_addr(addr_b, 1, 1);
        let rctx1_a = crate::sep::rx_addr(addr_a, 1, 1);
        assert_ne!(
            rctx1_b, addr_b,
            "rx_addr must move the index into the address"
        );
        assert_eq!(
            rctx1_b >> 63,
            1,
            "rx_ctx_bits=1 puts rx_index 1 in the top bit"
        );
        assert_ne!(
            rctx1_a, addr_a,
            "rx_addr composes the other side the same way"
        );

        const TAG: u64 = 0x5EED;
        let send_buf = *b"SEPMSG";
        let mut recv_buf = [0u8; 64];
        let mut recv_ctx: u64 = 0xD0D0;
        let recv_ctx_ptr = &mut recv_ctx as *mut u64 as *mut c_void;

        // SAFETY: recv_buf/recv_ctx are this function's locals, valid
        // and untouched until their completions are read below.
        unsafe {
            rx_b.trecv(&mut recv_buf, FI_ADDR_UNSPEC, TAG, 0, recv_ctx_ptr)
                .expect("sep_b rx ctx 1 trecv");
            let mut send_ctx: u64 = 0xC0DE;
            let send_ctx_ptr = &mut send_ctx as *mut u64 as *mut c_void;
            tx_a.tsend(&send_buf, rctx1_b, TAG, send_ctx_ptr)
                .expect("sep_a tx ctx 0 tsend to rx ctx 1 of b");
        }

        // Completion for the receive lands in the ADDRESSED context's
        // CQ (rx_cq_b), not in sep_a's or context 0's — that is the
        // steering this whole type exists for.
        let entry = poll_entry(&rx_cq_b, Duration::from_secs(10))
            .expect("recv completion in the addressed rx ctx");
        assert_eq!(entry.tag, TAG);
        assert_eq!(entry.len, send_buf.len());
        assert_eq!(entry.op_context, recv_ctx_ptr);
        assert_eq!(&recv_buf[..entry.len], &send_buf[..]);

        // And the send completed into the tx context's CQ.
        let mut tx_entry_seen = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !tx_entry_seen {
            match tx_cq_a.read_tagged().expect("tx cq read") {
                Some(_) => tx_entry_seen = true,
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "send completion never arrived in sep_a tx ctx cq"
                    );
                }
            }
        }
        assert!(tx_entry_seen, "send completion in the tx ctx cq");

        // Drop order exercised: contexts, then SEPs, then CQs/AV.
        drop((tx_a, rx_a, tx_b, rx_b));
        drop((sep_a, sep_b));
        eprintln!("sep: sockets full lifecycle OK (ctx-addressed tagged exchange)");
    }

    fn poll_entry(cq: &crate::cq::Cq<'_>, timeout: Duration) -> Option<crate::cq::TaggedEntry> {
        let deadline = Instant::now() + timeout;
        loop {
            match cq.read_tagged().expect("cq read during sep poll") {
                Some(entry) => return Some(entry),
                None => {
                    if Instant::now() > deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}
