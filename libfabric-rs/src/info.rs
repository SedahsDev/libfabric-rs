// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Provider enumeration: `fi_getinfo` / `fi_info`.
//!
//! [`FabricInfo`] owns the list of provider records returned by one
//! `fi_getinfo` call (freed with `fi_freeinfo` on drop);
//! [`FabricInfo::iter`] borrows the records as [`Info`] nodes.

use crate::error::{check, Error};
use std::ffi::CStr;
use std::marker::PhantomData;

/// The list of providers matching a query: the `fi_info` linked list
/// returned by one `fi_getinfo` call.
///
/// SAFETY: this type KEEPS sole ownership of the whole `fi_info` list
/// (the head pointer returned by `fi_getinfo`); nothing else may free it
/// or mutate the list structure. The CONTRACT of every accessor is that
/// it only reads fields libfabric filled in. It is pinned `!Send +
/// !Sync` (charter discipline, `src/threading_assert.rs`): no wrapper
/// here promises any FI_THREAD_* model, so safe code must not move or
/// share it.
pub struct FabricInfo {
    head: *mut fi_sys::bindings::fi_info,
}

impl FabricInfo {
    /// Enumerate providers: `fi_getinfo(NULL, NULL, NULL, 0, NULL)` — no
    /// node/service, no hints, every provider that accepts the default
    /// capability set. Returns `-FI_ENODATA` as an error when no provider
    /// matches; treat an `Ok` list as non-empty.
    pub fn get() -> Result<FabricInfo, Error> {
        FabricInfo::query(std::ptr::null_mut())
    }

    /// Enumerate providers requiring capability bits (`fi_getinfo` with
    /// hints whose `caps` are exactly `caps`, everything else default).
    /// This is how a caller that will post RMA or atomic operations
    /// selects providers that implement them: verified on 1.22.0
    /// `tcp;ofi_rxm`, the HINTLESS record advertises caps without
    /// `FI_ATOMICS` (0x…13f0e) while the caps-hinted query returns
    /// records with `FI_RMA | FI_ATOMICS` set (0x…13f1e).
    ///
    /// `caps` uses the `FI_*` capability bits (`FI_MSG`, `FI_TAGGED`,
    /// `FI_RMA`, `FI_ATOMICS`, ...). Returns `-FI_ENODATA` when no
    /// provider matches.
    pub fn get_with_caps(caps: u64) -> Result<FabricInfo, Error> {
        // SAFETY: fi_shim_allocinfo (fi_allocinfo) either returns a
        // fully-zeroed fi_info with allocated sub-structs — freed
        // exactly once below — or NULL, which the assert rejects.
        let hints: *mut fi_sys::bindings::fi_info =
            unsafe { fi_sys::bindings::fi_shim_allocinfo() };
        assert!(!hints.is_null(), "fi_allocinfo failed");
        // SAFETY: `hints` is the fresh allocinfo struct, writable for
        // the duration of this function; caps is the only field set.
        unsafe { (*hints).caps = caps };
        let list = FabricInfo::query(hints);
        // SAFETY: `hints` was allocated by fi_shim_allocinfo above and
        // is freed exactly once, here — after the query that read it.
        unsafe { fi_sys::bindings::fi_freeinfo(hints) };
        list
    }

    fn query(hints: *mut fi_sys::bindings::fi_info) -> Result<FabricInfo, Error> {
        let mut head: *mut fi_sys::bindings::fi_info = std::ptr::null_mut();
        // SAFETY: `version` is the API this crate was COMPILED AGAINST —
        // hardcoded from the bindings' own version macros, per fi_setup(7):
        // the application must pass the version it was written for, because
        // this argument selects the struct FORMAT of every returned fi_info
        // (fi_getinfo(3)). `fi_version()` would instead report the loaded
        // .so's runtime version — paired with the documented rpath caveat,
        // a different libfabric.so.1 could negotiate a struct layout these
        // 1.22 bindings do not describe. `head` is a valid out-pointer;
        // node/service are NULL ("match anything"); `hints` is NULL (the
        // hintless query) or an allocinfo struct the caller keeps alive
        // until this call returns. On failure head stays NULL.
        let compiled_against = {
            let major = fi_sys::bindings::FI_MAJOR_VERSION;
            let minor = fi_sys::bindings::FI_MINOR_VERSION;
            debug_assert_eq!(major, 1);
            debug_assert_eq!(minor, 22);
            (major << 16) | minor
        };
        let rc = unsafe {
            fi_sys::bindings::fi_getinfo(
                compiled_against,
                std::ptr::null(),
                std::ptr::null(),
                0,
                hints,
                &mut head,
            )
        };
        check(rc)?;
        assert!(!head.is_null(), "fi_getinfo returned 0 but a NULL list");
        Ok(FabricInfo { head })
    }

    /// Iterate the providers in the list, in `fi_getinfo`'s priority order.
    pub fn iter(&self) -> impl Iterator<Item = Info<'_>> {
        let mut next = self.head;
        std::iter::from_fn(move || {
            if next.is_null() {
                None
            } else {
                // SAFETY: `next` is a node of the list this FabricInfo
                // owns; the nodes stay alive as long as `self` (freed only
                // in Drop), and the borrow in Info<'_> is what enforces it.
                let node = unsafe { &*next };
                next = node.next;
                Some(Info {
                    ptr: node as *const _,
                    _list: PhantomData,
                })
            }
        })
    }

    /// Number of providers in the list.
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// True only for a query that matched no provider (cannot happen for
    /// [`FabricInfo::get()`], which errors on the empty match).
    pub fn is_empty(&self) -> bool {
        self.head.is_null()
    }

    /// The first (highest-priority) provider record.
    pub fn first(&self) -> Info<'_> {
        self.iter().next().expect("FabricInfo list is empty")
    }
}

impl Drop for FabricInfo {
    fn drop(&mut self) {
        if !self.head.is_null() {
            // SAFETY: self.head is the pointer fi_getinfo returned and
            // this type's invariant is that it is freed exactly once, here.
            unsafe { fi_sys::bindings::fi_freeinfo(self.head) };
            self.head = std::ptr::null_mut();
        }
    }
}

/// One provider record, borrowed from a [`FabricInfo`] list.
///
/// SAFETY: this type KEEPS nothing — it borrows a `fi_info` node owned
/// by the parent list, and the `'a` lifetime pins the node to it. The
/// CONTRACT of every accessor is that it only reads fields libfabric
/// filled in, never mutates them. Pinned `!Send + !Sync` like every
/// handle in this crate (see the crate docs).
pub struct Info<'a> {
    ptr: *const fi_sys::bindings::fi_info,
    _list: PhantomData<&'a ()>,
}

impl Info<'_> {
    /// The provider that produced this record, e.g. `"tcp"` or `"shm"`.
    pub fn provider(&self) -> &str {
        self.cstr(self.fabric_attr().prov_name)
    }

    /// The fabric name (may be empty for unnamed fabrics).
    pub fn fabric_name(&self) -> &str {
        self.cstr(self.fabric_attr().name)
    }

    /// The domain name, e.g. the interface or device this record targets.
    pub fn domain_name(&self) -> &str {
        self.cstr(self.domain_attr().name)
    }

    /// The endpoint type this record builds (`fi_info.ep_attr.type`):
    /// `FI_EP_MSG` (connected, needs the EQ/CM surface this crate has
    /// not wrapped), `FI_EP_RDM` (connectionless, AV-addressed — the
    /// type every endpoint in this crate is brought up on) or
    /// `FI_EP_DGRAM` (out of charter scope). Exposed as the raw
    /// `fi_ep_type` value; compare against
    /// `fi_sys::bindings::fi_ep_type::FI_EP_RDM`.
    pub fn ep_type(&self) -> fi_sys::bindings::fi_ep_type {
        self.ep_attr().type_
    }

    /// The capability bits this record advertises (`fi_info.caps`) as
    /// the raw FI_* bit set (`FI_MSG`, `FI_TAGGED`, `FI_RMA`,
    /// `FI_ATOMICS`, ... — the `fi-sys` constants). Callers that will
    /// post RMA or atomic operations select records with those bits
    /// set: a record without the capability gives no promise that its
    /// endpoints accept the corresponding operations.
    pub fn caps(&self) -> u64 {
        self.info().caps
    }

    /// The raw `fi_info` pointer, for the crate-internal bootstrap calls
    /// (`fi_fabric`, `fi_domain`) that take attributes out of it.
    pub(crate) fn as_ptr(&self) -> *const fi_sys::bindings::fi_info {
        self.ptr
    }

    /// Raw `fi_fabric_attr` pointer for `Fabric::new` (`fi_fabric`).
    pub(crate) fn fabric_attr_ptr(&self) -> *mut fi_sys::bindings::fi_fabric_attr {
        let p = self.info().fabric_attr;
        assert!(!p.is_null(), "fi_info.fabric_attr is NULL");
        p
    }

    fn ep_attr(&self) -> &fi_sys::bindings::fi_ep_attr {
        // SAFETY: as info(): ep_attr is a sub-struct the list filled
        // in and owns for as long as the node lives.
        let p = self.info().ep_attr;
        assert!(!p.is_null(), "fi_info.ep_attr is NULL");
        unsafe { &*p }
    }

    fn info(&self) -> &fi_sys::bindings::fi_info {
        // SAFETY: `ptr` was obtained from the owning list in
        // FabricInfo::iter, is never freed while the borrow lives, and is
        // only read here.
        unsafe { &*self.ptr }
    }

    /// SAFETY: libfabric fills every `fabric_attr`/`domain_attr` of a
    /// `fi_getinfo` result; the assert keeps a corrupt list honest
    /// instead of dereferencing NULL.
    fn fabric_attr(&self) -> &fi_sys::bindings::fi_fabric_attr {
        let p = self.info().fabric_attr;
        assert!(!p.is_null(), "fi_info.fabric_attr is NULL");
        unsafe { &*p }
    }

    fn domain_attr(&self) -> &fi_sys::bindings::fi_domain_attr {
        let p = self.info().domain_attr;
        assert!(!p.is_null(), "fi_info.domain_attr is NULL");
        unsafe { &*p }
    }

    /// SAFETY contract: libfabric fills C strings in fi_info with
    /// either NULL or NUL-terminated bytes; names are ASCII
    /// device/interface names in practice, and the conversion keeps the
    /// accessor honest if one ever is not UTF-8.
    fn cstr(&self, ptr: *const std::os::raw::c_char) -> &str {
        if ptr.is_null() {
            ""
        } else {
            // SAFETY: non-NULL points at a NUL-terminated string owned by
            // the fi_info node (alive for the borrow, per above).
            unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real `fi_getinfo` enumeration: must list at least one provider
    /// on any machine with a working libfabric (Beast: tcp over enp6s0;
    /// CI: the tcp/shm/util providers built from source). No skip path:
    /// a machine that cannot enumerate providers cannot run this crate's
    /// tests at all.
    #[test]
    fn getinfo_enumerates_providers() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let providers: Vec<String> = list.iter().map(|i| i.provider().to_string()).collect();
        assert!(
            !providers.is_empty(),
            "fi_getinfo returned an empty provider list"
        );
        for p in &providers {
            assert!(!p.is_empty(), "provider with empty name in {providers:?}");
        }
        eprintln!("providers: {providers:?}");
        // tcp is the v1 baseline provider (charter: sockets/tcp paths).
        assert!(
            providers.iter().any(|p| *p == "tcp"),
            "tcp provider missing; found {providers:?}"
        );
    }

    /// Dropping the list frees it; a second query right after exercises
    /// the full get/free cycle for leaks and reuse.
    #[test]
    fn getinfo_drop_and_requery() {
        let names = FabricInfo::get()
            .expect("first fi_getinfo failed")
            .iter()
            .map(|i| i.provider().to_string())
            .collect::<Vec<_>>();
        drop(names);
        let again = FabricInfo::get().expect("second fi_getinfo failed");
        assert!(!again.is_empty());
    }
}
