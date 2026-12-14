// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Communication domain: `fi_domain`.

use crate::error::{check, Error};
use crate::fabric::Fabric;
use crate::hints::{Progress, Threading};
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
/// threads as a raw `Domain`. Two wrappers cross threads, each with its
/// own audited promise and each only when the recorded grant
/// ([`Domain::threading`]) is `FI_THREAD_SAFE`: a
/// [`ProgressHandle`](crate::progress::ProgressHandle)
/// ([`Domain::progress_handle`], read-only counter progress), and a
/// [`SafeDomain`](crate::safe::SafeDomain), which takes the domain by
/// value and opens `Send + Sync` AV/CQ/counter/endpoint handles on it.
pub struct Domain<'f> {
    fid: *mut fi_sys::bindings::fid_domain,
    /// The mr_mode of the `fi_info` this domain was opened from, read
    /// at construction (the info record is not retained). This is the
    /// domain's memory-registration REQUIREMENT set — what
    /// [`Domain::mr_mode`] reports and what the MR surface branches on.
    mr_mode: MrMode,
    /// The GRANTED threading model of the `fi_info` this domain was
    /// opened from (read at construction like `mr_mode`): the input of
    /// the [`Domain::progress_handle`] decision.
    threading: Threading,
    /// The GRANTED data progress model of that `fi_info`.
    data_progress: Progress,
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
        // The threading/progress grant, from the same record: fi_domain
        // opens the domain under exactly the domain_attr it is given
        // (fi_domain(3)), and an fi_getinfo record carries the
        // provider's grant, not the application's hint.
        let threading = info.threading();
        let data_progress = info.data_progress();
        Ok(Domain {
            fid,
            mr_mode,
            threading,
            data_progress,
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

    /// The threading model this domain was opened under: the GRANTED
    /// `domain_attr.threading` of the `fi_info` record passed to
    /// [`Domain::new`] ([`Info::threading`]), recorded at
    /// construction. [`Domain::progress_handle`] hands out a `Send`
    /// handle only when this is [`Threading::Safe`].
    pub fn threading(&self) -> Threading {
        self.threading
    }

    /// The data progress model this domain was opened under (the
    /// GRANTED `domain_attr.data_progress` of its `fi_info` record,
    /// [`Info::data_progress`]). Under [`Progress::Manual`] a target
    /// that makes no libfabric calls makes no progress: one-sided
    /// operations aimed at it (and their delivery-complete
    /// acknowledgements) wait until it calls in again, which is what a
    /// [`ProgressHandle`](crate::progress::ProgressHandle) thread
    /// fixes.
    pub fn data_progress(&self) -> Progress {
        self.data_progress
    }

    pub(crate) fn as_ptr(&self) -> *mut fi_sys::bindings::fid_domain {
        self.fid
    }

    /// `Ok` when a resource opened on `resource_domain` may be bound to
    /// an object of THIS domain, `-FI_EINVAL` otherwise.
    ///
    /// Every bind in this crate (endpoint AV/CQ/counter/srx binds in
    /// `ep.rs`, the SEP AV and context CQ binds in `sep.rs`) calls this
    /// BEFORE `fi_ep_bind`, and `Mr::bind_ep` runs the same comparison
    /// ([`ensure_same_domain`]) BEFORE `fi_mr_bind`. libfabric 1.22 does
    /// not check it for `fi_ep_bind`
    /// (`ofi_ep_bind_cntr` and friends accept a resource of any domain
    /// on the same fabric; `probes/progress_probes.md` S3), and the
    /// `'d` lifetimes only tie a resource to the FABRIC's lifetime, not
    /// to a domain identity. A cross-domain bind would mix two
    /// threading grants on one object graph: a counter of an
    /// `FI_THREAD_SAFE` domain whose `fi_cntr_read` progresses an
    /// endpoint of an `FI_THREAD_DOMAIN` domain, whose endpoint and CQ
    /// locks are no-ops in util (shm and rxm counter reads walk the
    /// bound endpoints via `ofi_cntr_progress`). That is what the `Send`
    /// [`ProgressHandle`](crate::progress::ProgressHandle) relies on not
    /// happening.
    pub(crate) fn check_same_domain(
        &self,
        resource_domain: *const fi_sys::bindings::fid_domain,
    ) -> Result<(), Error> {
        ensure_same_domain(resource_domain, self.as_ptr())
    }
}

/// `Ok` when two recorded domain identities are the same domain,
/// `-FI_EINVAL` otherwise: the comparison behind
/// [`Domain::check_same_domain`], usable where only the recorded
/// pointers are at hand (`Mr::bind_ep` holds an `Mr` and an `Ep`, no
/// `Domain`). Identity comparison only, nothing is dereferenced.
pub(crate) fn ensure_same_domain(
    a: *const fi_sys::bindings::fid_domain,
    b: *const fi_sys::bindings::fid_domain,
) -> Result<(), Error> {
    if std::ptr::eq(a, b) {
        Ok(())
    } else {
        Err(Error(-(fi_sys::bindings::FI_EINVAL as i32)))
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
