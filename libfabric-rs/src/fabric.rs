// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fabric provider bootstrap: `fi_fabric`.

use crate::error::{check, Error};
use crate::info::Info;

/// A fabric handle: the root object of a libfabric instance
/// (`fi_fabric`), from which [`crate::domain::Domain`]s are opened.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_fabric` returned by
/// `fi_fabric` — it is closed exactly once, in `Drop`, via `fi_close`.
/// The CONTRACT it demands: all domains (and later, endpoints) opened
/// from this fabric must be closed *before* it is dropped; `Domain`
/// enforces its half of that order by borrowing the `Fabric`
/// (`Domain<'a>`), and future endpoint types will chain the same way.
/// It is pinned `!Send + !Sync` (charter discipline,
/// `src/threading_assert.rs`): libfabric's own threading promises depend
/// on the domain's FI_THREAD_* model, which this type does not know, so
/// moving or sharing a `Fabric` through safe code must not compile.
pub struct Fabric {
    fid: *mut fi_sys::bindings::fid_fabric,
}

impl Fabric {
    /// Open the fabric described by `info` (`fi_fabric`): a handle to the
    /// provider behind [`Info::provider`].
    ///
    /// SAFETY contract: libfabric copies what it needs from the
    /// `fi_fabric_attr` (name, provider name) during the call — the
    /// standard usage frees the `fi_info` right after `fi_fabric`, so
    /// `info` is only read for this call, not retained.
    pub fn new(info: &Info<'_>) -> Result<Fabric, Error> {
        let mut fid: *mut fi_sys::bindings::fid_fabric = std::ptr::null_mut();
        // SAFETY: `attr` points into a live fi_info from fi_getinfo (the
        // lifetime ties it to the owning FabricInfo); `fid` is a valid
        // out-pointer; context is NULL, which libfabric documents as
        // permitted. On failure fid stays NULL.
        let rc = unsafe {
            fi_sys::bindings::fi_fabric(info.fabric_attr_ptr(), &mut fid, std::ptr::null_mut())
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_fabric returned 0 but a NULL fabric");
        Ok(Fabric { fid })
    }

    pub(crate) fn as_ptr(&self) -> *mut fi_sys::bindings::fid_fabric {
        self.fid
    }
}

impl Drop for Fabric {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: self.fid is the handle fi_fabric returned; this type
            // keeps sole ownership and closes it exactly once, here. The
            // CONTRACT: every Domain borrowed from this Fabric has been
            // dropped before this runs (the borrow checker enforces it).
            // fi_shim_close is the shim for fi_close (see fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}
