// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Communication domain: `fi_domain`.

use crate::error::{check, Error};
use crate::fabric::Fabric;
use crate::info::{Info, MrMode};
use std::marker::PhantomData;

/// A domain handle (`fi_domain`): the object that scopes endpoints,
/// address vectors, completion queues and memory regions, and that owns
/// the FI_THREAD_* threading model this crate refuses to paper over.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_domain` returned
/// by `fi_domain` — closed exactly once, in `Drop`, via `fi_close` — and
/// a borrow of the [`Fabric`] it came from, so the drop order (domain
/// before fabric) is enforced by the borrow checker, not by hope. The
/// CONTRACT it demands: everything opened from the domain (endpoints,
/// AVs, CQs, MRs — later PRs) must be closed before it is dropped.
/// Pinned `!Send + !Sync` (charter discipline, `src/threading_assert.rs`):
/// the closest 1.22 mode is `FI_THREAD_COMPLETION` (one thread per
/// completion context — a single-context user is effectively
/// single-threaded), and even `FI_THREAD_SAFE` only makes *libfabric's*
/// internals concurrent — it is not a promise this wrapper makes about
/// your protocol, so safe code must not move or share a `Domain` across
/// threads. A per-model wrapper (the `MtWorker` pattern from ucx-rs) is
/// future work and will state its own audited promise.
pub struct Domain<'f> {
    fid: *mut fi_sys::bindings::fid_domain,
    /// The mr_mode of the `fi_info` this domain was opened from, read
    /// at construction (the info record is not retained). This is the
    /// domain's memory-registration REQUIREMENT set — what
    /// [`Domain::mr_mode`] reports and what the MR surface branches on.
    mr_mode: MrMode,
    fabric: PhantomData<&'f Fabric>,
}

impl Domain<'_> {
    /// Open a domain on `fabric`, configured by `info` (`fi_domain`):
    /// capabilities, MR mode, and the threading/progress models
    /// (`info.domain_attr.threading`) that this crate's future handles
    /// will honor.
    ///
    /// SAFETY contract: libfabric copies what it needs from the
    /// `fi_domain_attr` during the call; `info` is read, not retained.
    pub fn new<'f>(fabric: &'f Fabric, info: &Info<'_>) -> Result<Domain<'f>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_domain = std::ptr::null_mut();
        // SAFETY: `fabric.fid` is a live fabric handle (borrowed, so not
        // closed while this Domain exists); `info` points into a live
        // fi_info (lifetime tied to the owning FabricInfo); `fid` is a
        // valid out-pointer; context is NULL, which libfabric documents
        // as permitted. On failure fid stays NULL.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_domain(
                fabric.as_ptr(),
                info.as_ptr() as *mut fi_sys::bindings::fi_info,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_domain returned 0 but a NULL domain");
        // The mr_mode the domain was negotiated with: read from the
        // same info record fi_domain consumed (its domain_attr is
        // filled by fi_getinfo), before the caller's Info borrow ends.
        let mr_mode = info.mr_mode();
        Ok(Domain {
            fid,
            mr_mode,
            fabric: PhantomData,
        })
    }

    /// The memory-registration mode this domain requires — the
    /// `mr_mode` of the `fi_info` record it was opened from
    /// ([`crate::info::MrMode`]). After a
    /// [`FabricInfo::get_negotiated`](crate::info::FabricInfo::get_negotiated)
    /// query this is the provider's surviving requirement set: the
    /// caller ACKed every bit in it, so the domain's endpoints and
    /// memory regions behave per those bits. The FI_MR_ENDPOINT check
    /// lives here: `domain.mr_mode().contains(MrMode::ENDPOINT)` is
    /// when [`crate::mr::Mr::bind_ep`] (bind → enable) is the
    /// mandatory MR lifecycle — fi_mr(3): "Memory regions that are
    /// registered with the provider are created in a disabled state
    /// and must be bound to an endpoint prior to being enabled".
    pub fn mr_mode(&self) -> MrMode {
        self.mr_mode
    }

    pub(crate) fn as_ptr(&self) -> *mut fi_sys::bindings::fid_domain {
        self.fid
    }
}

impl Drop for Domain<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: self.fid is the handle fi_domain returned; the
            // type keeps sole ownership and closes it exactly once, here.
            // The CONTRACT: everything opened from this domain has been
            // closed (future types will enforce their half via borrows,
            // like this type does for Fabric). fi_shim_close is the shim
            // for fi_close (see fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}
