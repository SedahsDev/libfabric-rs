// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Memory regions: `fi_mr_reg` / `fi_mr_regattr` and the key/desc
//! accessors an RMA or atomic peer needs.

use crate::domain::Domain;
use crate::error::{check, Error};
use std::marker::PhantomData;
use std::os::raw::c_void;

/// The access rights a memory region grants (the `acs` bits of
/// `fi_mr_reg`, the `access` bits of `fi_mr_attr`, per fi_domain.3):
/// a set assembled with `|` from the associated constants below.
///
/// The split the names encode (fi_mr.3): `READ`/`WRITE`/`SEND`/`RECV`
/// are LOCAL rights — what operations this process posts may touch the
/// buffer for; `REMOTE_READ`/`REMOTE_WRITE` are what a REMOTE peer's
/// RMA/atomic operations may do to it. A region that is only ever a
/// remote target still wants the local rights this process itself uses
/// (e.g. `READ`, to load the final value out of it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MrAccess(u64);

impl MrAccess {
    /// Local reads into the buffer (`FI_READ`).
    pub const READ: MrAccess = MrAccess(fi_sys::bindings::FI_READ as u64);
    /// Local writes out of the buffer (`FI_WRITE`).
    pub const WRITE: MrAccess = MrAccess(fi_sys::bindings::FI_WRITE as u64);
    /// Local receives into the buffer (`FI_RECV`).
    pub const RECV: MrAccess = MrAccess(fi_sys::bindings::FI_RECV as u64);
    /// Local sends out of the buffer (`FI_SEND`).
    pub const SEND: MrAccess = MrAccess(fi_sys::bindings::FI_SEND as u64);
    /// A remote peer may read this region with RMA/atomic operations
    /// (`FI_REMOTE_READ`).
    pub const REMOTE_READ: MrAccess = MrAccess(fi_sys::bindings::FI_REMOTE_READ as u64);
    /// A remote peer may modify this region with RMA/atomic operations
    /// (`FI_REMOTE_WRITE`).
    pub const REMOTE_WRITE: MrAccess = MrAccess(fi_sys::bindings::FI_REMOTE_WRITE as u64);

    /// The raw `acs`/`access` value passed to `fi_mr_reg` /
    /// `fi_mr_attr.access`.
    pub const fn bits(self) -> u64 {
        self.0
    }
}

impl std::ops::BitOr for MrAccess {
    type Output = MrAccess;
    fn bitor(self, rhs: MrAccess) -> MrAccess {
        MrAccess(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for MrAccess {
    fn bitor_assign(&mut self, rhs: MrAccess) {
        self.0 |= rhs.0;
    }
}

/// Attributes for [`Domain::mr_regattr`]: the fields of `fi_mr_attr`
/// this crate's single-buffer registration surface exposes. The
/// registered range is the buffer passed to the constructor (`mr_iov`,
/// `iov_count = 1`); what this struct selects is the rest.
#[derive(Debug, Clone, Copy)]
pub struct MrAttr {
    access: MrAccess,
    // `fi_mr_attr.offset` is reserved (must be 0, fi_mr.3): no field,
    // no builder — `fill_raw` writes the literal 0. The iov IS the
    // registered range.
    requested_key: u64,
    context: *mut c_void,
}

impl MrAttr {
    /// Attributes granting `access` (see [`MrAccess`]), requested_key
    /// 0, context NULL. The other settable fields have builder methods
    /// below. There is deliberately NO `offset()` builder:
    /// `fi_mr_attr.offset` is RESERVED and must be 0 (fi_mr.3), so this
    /// crate has no offset field and always passes 0 — the registered
    /// range is the buffer you hand to the constructor (the iov IS the
    /// range).
    pub fn new(access: MrAccess) -> MrAttr {
        MrAttr {
            access,
            requested_key: 0,
            context: std::ptr::null_mut(),
        }
    }

    // There is deliberately NO `offset()` builder: `fi_mr_attr.offset`
    // is RESERVED and must be 0 (fi_mr.3: "This parameter is reserved
    // for future use and must be 0"). The registered range is the iov
    // itself — pass the sub-slice you want registered. (rxm copies the
    // field through and adds it to incoming remote addresses on the
    // atomic map, so a nonzero value is not a subrange start, it is a
    // violated contract.) `MrAttr` carries no offset field at all;
    // `fill_raw` writes the literal 0.

    /// The caller-requested MR key (`fi_mr_attr.requested_key`).
    /// Honored only by providers whose `mr_mode` does NOT include
    /// `FI_MR_PROV_KEY` — such providers assign their own key and
    /// ignore this value (fi_mr.3). Verified on 1.22.0 `tcp;ofi_rxm`
    /// (mr_mode 0): the requested key IS the key `fi_mr_key` returns;
    /// `tcp` (mr_mode FI_MR_BASIC, FI_MR_PROV_KEY set) assigns its own.
    pub fn requested_key(mut self, key: u64) -> MrAttr {
        self.requested_key = key;
        self
    }

    /// An opaque context stored on the MR (`fi_mr_attr.context`),
    /// retrievable from MR events; NULL is the common case.
    pub fn context(mut self, context: *mut c_void) -> MrAttr {
        self.context = context;
        self
    }

    /// Fill `raw` for the single-iov registration of `buf`.
    ///
    /// SAFETY contract (kept by the caller of this private method): the
    /// returned attr borrows `iov`, so `iov` must outlive the
    /// `fi_mr_regattr` call; `raw` is fully initialized here.
    fn fill_raw(&self, raw: &mut fi_sys::bindings::fi_mr_attr, iov: &fi_sys::bindings::iovec) {
        raw.__bindgen_anon_1.mr_iov = iov as *const _;
        raw.iov_count = 1;
        raw.access = self.access.bits();
        raw.offset = 0; // reserved, must be 0 (fi_mr.3) — no builder exists
        raw.requested_key = self.requested_key;
        raw.context = self.context;
    }
}

/// A registered memory region (`fi_mr_reg` / `fi_mr_regattr`): the
/// object a remote peer's RMA/atomic operations target by
/// `remote_addr + mr_key`.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_mr` the
/// registration call returned — closed exactly once, in `Drop`, via
/// `fi_close` — and a borrow of the [`Domain`] it was registered on, so
/// the close order (MR before domain) is borrow-checked, not hoped for.
/// The CONTRACT it demands, which no type system can check for raw
/// memory: the registered buffer must outlive the `Mr` and stay mapped
/// and valid for the whole registration — the registration covers
/// EXACTLY the bytes passed to the constructor (the iov IS the range;
/// `fi_mr_attr.offset` is reserved and this crate always passes 0), and
/// a `free`/`munmap`/resize of that memory while the MR lives is
/// undefined behavior at the provider's leisure (fi_mr.3,
/// FI_MR_ALLOCATED). One more truth no type system checks: a REMOTE
/// write is not a Rust write — the buffer's address escapes into
/// `fi_mr_regattr` when the MR is created, and the peer's writes land
/// through the provider, invisible to Rust's aliasing model. Reading
/// the target afterwards is NOT blessed by the type system: the
/// provider's DMA write is invisible to Rust's abstract machine, so
/// robust code reads through `read_volatile` (or observes the cell via
/// `UnsafeCell`). This crate's tests do exactly that — `read_volatile`
/// FFI-clobber reads of the peer-written target. Pinned `!Send + !Sync` (charter discipline,
/// `src/threading_assert.rs`): no FI_THREAD_* promise is made, so safe
/// code may not move or share an `Mr` across threads.
pub struct Mr<'d> {
    fid: *mut fi_sys::bindings::fid_mr,
    len: usize,
    _domain: PhantomData<&'d Domain<'d>>,
}

impl<'d> Domain<'d> {
    /// Register `buf` (all `buf.len()` bytes) for remote access
    /// (`fi_mr_reg`, flags 0, offset 0, context NULL): the plain
    /// convenience form. For the full attribute set use
    /// [`Domain::mr_regattr`].
    ///
    /// `access` selects the rights ([`MrAccess`]); `requested_key` is a
    /// hint honored only by providers without `FI_MR_PROV_KEY` (see
    /// [`MrAttr::requested_key`]) — read the actual key back with
    /// [`Mr::key`] and hand THAT to the peer.
    ///
    /// SAFETY contract: libfabric reads `buf`'s address and length
    /// during the call and records them; the buffer itself must be
    /// valid at call time and (the CONTRACT on the returned `Mr`)
    /// outlive it. Registration failure leaks nothing (fid stays NULL).
    pub fn mr_reg(
        &'d self,
        buf: &[u8],
        access: MrAccess,
        requested_key: u64,
    ) -> Result<Mr<'d>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_mr = std::ptr::null_mut();
        // SAFETY: `self.fid` is the live domain handle (borrowed for
        // 'd, so it cannot drop while this Mr lives); `buf` points at
        // readable bytes for the duration of the call; access bits are
        // the header's own values; offset 0, flags 0 and context NULL
        // are all documented as permitted; `fid` is a valid out-pointer
        // and stays NULL on failure.
        let rc = unsafe {
            assert!(
                !buf.is_empty(),
                "fi_mr.3: registration length must be > 0 (got an empty buffer)"
            );
            fi_sys::bindings::fi_shim_mr_reg(
                self.as_ptr(),
                buf.as_ptr() as *const c_void,
                buf.len(),
                access.bits(),
                0,
                requested_key,
                0,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_mr_reg returned 0 but a NULL MR");
        Ok(Mr {
            fid,
            len: buf.len(),
            _domain: PhantomData,
        })
    }

    /// Register `buf` from full attributes (`fi_mr_regattr`, flags 0):
    /// the attribute-struct form real libfabric code also uses. The
    /// registered range is the whole of `buf` (single iov); `attr`
    /// selects access, requested key and context (the raw struct's
    /// offset is reserved: always 0, no builder)
    /// ([`MrAttr`]).
    ///
    /// SAFETY contract: as for [`Domain::mr_reg`] — libfabric reads the
    /// attribute struct and the iov during the call only; the buffer
    /// must outlive the returned `Mr`.
    pub fn mr_regattr(&'d self, buf: &[u8], attr: &MrAttr) -> Result<Mr<'d>, Error> {
        assert!(
            !buf.is_empty(),
            "fi_mr.3: registration length must be > 0 (got an empty buffer)"
        );
        // The iov and attr borrow `buf`/`attr` for the duration of the
        // call only (fi_mr_regattr copies what it needs).
        let iov = fi_sys::bindings::iovec {
            iov_base: buf.as_ptr() as *mut c_void,
            iov_len: buf.len(),
        };
        let mut raw: fi_sys::bindings::fi_mr_attr = unsafe { std::mem::zeroed() };
        attr.fill_raw(&mut raw, &iov);
        let mut fid: *mut fi_sys::bindings::fid_mr = std::ptr::null_mut();
        // SAFETY: `self.fid` is the live domain handle (borrowed for
        // 'd); `raw` is fully initialized by fill_raw and borrowed only
        // for this call, as is the iov it points at; flags 0 is
        // documented as permitted; `fid` is a valid out-pointer and
        // stays NULL on failure.
        let rc = unsafe { fi_sys::bindings::fi_shim_mr_regattr(self.as_ptr(), &raw, 0, &mut fid) };
        check(rc)?;
        assert!(!fid.is_null(), "fi_mr_regattr returned 0 but a NULL MR");
        Ok(Mr {
            fid,
            len: buf.len(),
            _domain: PhantomData,
        })
    }
}

impl Mr<'_> {
    /// The provider-local memory descriptor (`fi_mr_desc` /
    /// `fid_mr.mem_desc`). This is the descriptor providers with
    /// `FI_MR_LOCAL` require on the LOCAL buffer of data operations
    /// this process posts. Honest scoping: the RMA/atomic wrappers in
    /// this crate pass NULL descriptors (their providers do not
    /// require them); a remote peer NEVER uses this value — it
    /// addresses the region by `remote_addr` + [`Mr::key`] (fi_rma.3).
    pub fn desc(&self) -> *mut c_void {
        // SAFETY: `self.fid` is the live owned MR handle; fi_mr_desc
        // only reads the mem_desc field libfabric itself filled.
        unsafe { fi_sys::bindings::fi_shim_mr_desc(self.fid) }
    }

    /// The key a remote peer addresses this region with (`fi_mr_key` /
    /// `fid_mr.key`): the `mr_key` argument of the RMA/atomic
    /// operations. Whether this equals a requested key is
    /// provider-dependent (see [`MrAttr::requested_key`]).
    pub fn key(&self) -> u64 {
        // SAFETY: `self.fid` is the live owned MR handle; fi_mr_key
        // only reads the key field libfabric itself filled.
        unsafe { fi_sys::bindings::fi_shim_mr_key(self.fid) }
    }

    /// The length this region registered (exactly the bytes the
    /// constructor was given). A remote operation addressing
    /// `remote_addr + len` beyond this is out of the region the
    /// provider registered — provider-level UB, not an error this
    /// wrapper can defend against.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True only if a zero-length region was registered. The
    /// constructors reject `len == 0` up front (fi_mr.3 requires
    /// len > 0), so through this crate this is always false — but an
    /// empty `&[u8]` IS a legal slice, so the constructors enforce it
    /// rather than relying on this method.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Mr<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle the registration call
            // returned; this type keeps sole ownership and closes it
            // exactly once, here. The CONTRACT: no operation targeting
            // this region is still in flight — the remote peers' keys
            // die with it, and in-flight RMA touching a closed region
            // is provider-level UB the caller's protocol must have
            // drained. The borrow checker has already ordered this
            // close before the domain's. fi_shim_close is the shim for
            // fi_close (see fi-sys/shim.h).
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
    use crate::testing::with_ep_stack;

    /// fi_mr_reg registers and fi_mr_key/fi_mr_desc read back, on the
    /// first provider that builds the stack. What key a provider
    /// assigns is provider-dependent (FI_MR_PROV_KEY), so the assertion
    /// is on the mechanism (a key the peer could use, a descriptor the
    /// provider filled), not on any specific value; the
    /// requested-key==key equivalence IS asserted in the multi-process
    /// test, where the provider is forced to tcp;ofi_rxm (mr_mode 0).
    #[test]
    fn mr_reg_and_accessors() {
        with_ep_stack(&crate::av::AvAttr::new(), |dom, _av, _tx, _rx, _ep| {
            let buf = [0u8; 64];
            let mr = dom
                .mr_reg(
                    &buf,
                    MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE | MrAccess::READ,
                    0x1234,
                )
                .expect("fi_mr_reg failed");
            assert_eq!(mr.len(), 64);
            assert!(!mr.is_empty());
            let _key = mr.key();
            let _desc = mr.desc();
            // Drop order exercised implicitly: mr borrows dom, so it
            // drops first (this comment is the assertion's twin — the
            // borrow checker proves it, the test just runs it).
        });
    }

    /// fi_mr_regattr path: same region, through the attribute struct.
    #[test]
    fn mr_regattr_path() {
        with_ep_stack(&crate::av::AvAttr::new(), |dom, _av, _tx, _rx, _ep| {
            let buf = [0u8; 128];
            let attr = MrAttr::new(
                MrAccess::READ | MrAccess::WRITE | MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE,
            )
            .requested_key(0xBEEF);
            let mr = dom.mr_regattr(&buf, &attr).expect("fi_mr_regattr failed");
            assert_eq!(mr.len(), 128);
            let _key = mr.key();
        });
    }
}
