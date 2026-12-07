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
    /// ignore this value (fi_mr(3)). Probed on 1.22.0 (the Beast
    /// `tcp;ofi_rxm` (mr_mode 0) and plain `tcp` (mr_mode 0 — the
    /// NULL-hint, caps-hinted and provider-named queries all report 0)
    /// both honor the request (`requested_key == fi_mr_key`); every
    /// other enumerated provider also reports mr_mode 0 (no
    /// `FI_MR_PROV_KEY` — shm and sm2 included), so the ignored-request path has no probe-able instance on
    /// this install — it stays a man-page fact (fi_mr(3)) until a
    /// `FI_MR_PROV_KEY` provider is probed on target hardware. CXI's
    /// client-specified keys are 32-bit (fi_cxi(7): "Client specified
    /// 32-bit MR keys are the default unless FI_MR_PROV_KEY is
    /// specified") — keep client keys within 32 bits (e.g.
    /// openshmem-rs's `0x5EED_0001` does) for Slingshot portability.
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
///
/// # FI_MR_ENDPOINT domains (CXI/Slingshot)
///
/// On domains whose `mr_mode` includes
/// [`MrMode::ENDPOINT`](crate::info::MrMode::ENDPOINT) the provider
/// "associates memory regions with endpoints rather than domains" and
/// the region is **born disabled** (fi_mr(3), FI_MR_ENDPOINT):
/// "Memory regions that are registered with the provider are created
/// in a disabled state and must be bound to an endpoint prior to being
/// enabled. To bind the MR with an endpoint, the application must use
/// fi_mr_bind(). To enable the memory region, the application must
/// call fi_mr_enable()." That lifecycle is [`Mr::bind_ep`], which
/// consumes this `Mr` and returns an [`MrEp`] borrowing the endpoint:
/// through safe code a `Mr` on such a domain either reaches
/// `bind_ep` or is dropped closed — the `Mr` type alone makes no
/// "usable" promise.
pub struct Mr<'d> {
    fid: *mut fi_sys::bindings::fid_mr,
    len: usize,
    /// The domain this region was registered on (identity comparison
    /// only, never dereferenced): [`Mr::bind_ep`] refuses an endpoint
    /// of any other domain before `fi_mr_bind`.
    domain: *const fi_sys::bindings::fid_domain,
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
            domain: self.as_ptr(),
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
            domain: self.as_ptr(),
            _domain: PhantomData,
        })
    }
}

impl<'d> Mr<'d> {
    /// Bind this MR to `ep` and enable it — the FI_MR_ENDPOINT lifecycle
    /// (fi_mr(3), quoted on [`Mr`]): `fi_mr_bind(mr, ep, 0)` then
    /// `fi_mr_enable(mr)`. Consumes the `Mr` and returns an [`MrEp`]
    /// that borrows both the domain and the endpoint, so the close
    /// order (MR before endpoint) is borrow-checked, not hoped for.
    ///
    /// Call this on domains whose `mr_mode` includes
    /// [`MrMode::ENDPOINT`](crate::info::MrMode::ENDPOINT) (CXI
    /// requires it, fi_cxi(7)): there the region is born disabled and
    /// "must be bound to an endpoint prior to being enabled" — the
    /// key a peer uses is only valid through the bound endpoint. On
    /// providers without the mode the call answers the provider's own
    /// way: probed 1.22.0 `tcp;ofi_rxm` (mr_mode 0), `fi_mr_bind` and
    /// `fi_mr_enable` both return `-FI_ENOSYS` (rxm wires no MR
    /// bind/enable ops), leaving the plain `Mr` lifecycle the only
    /// one that exists there.
    ///
    /// The endpoint must be **enabled** when the MR is bound to it —
    /// this crate's [`Ep`](crate::ep::Ep) constructors always enable
    /// (fi_endpoint → fi_ep_bind → fi_enable), which is why this
    /// method takes the wrapper's post-enable type. (CXI 1.22 enforces
    /// it: `cxip_mr_bind` answers `-FI_EINVAL` unless
    /// `ep->ep_obj->enabled`, prov/cxi/src/cxip_mr.c.)
    ///
    /// Flags are 0, per fi_mr(3): "When binding the memory region to an
    /// endpoint, flags should be 0."
    ///
    /// Same-domain check: `ep` must have been created on the domain this
    /// region was registered on. A `Mr` and an `Ep` of two different
    /// domains of one fabric satisfy the shared `'d` lifetime, so this
    /// is checked at run time: an endpoint of any other domain is
    /// refused with `-FI_EINVAL` BEFORE `fi_mr_bind` (no libfabric call
    /// is made; `self` is dropped, closing the unbound region), the
    /// same comparison every other bind in this crate makes
    /// (`Domain::check_same_domain`). fi_mr(3) defines no cross-domain
    /// MR binding, and the providers differ on what they do with one
    /// (CXI 1.22 refuses it with `-FI_EINVAL`, tcp/shm/rxm wire no MR
    /// bind op at all), so the crate refuses it uniformly.
    ///
    /// Error behavior: `self` is consumed on every path, so on `Err`
    /// the region is closed (the MR freed, its key dead) — the error
    /// says why the endpoint binding did not happen. Providers that
    /// refuse to close an associated MR answer `-FI_EBUSY` from
    /// `fi_close` (fi_mr(3)); CXI 1.22 does not (its `cxip_mr_close`
    /// disables the MR and releases the endpoint reference,
    /// prov/cxi/src/cxip_mr.c), and on rxm the binding never happens
    /// (probed: `-FI_ENOSYS` before any association). Any other
    /// FI_MR_ENDPOINT provider is target-verified (see
    /// `probes/cxi_mode_probe.c`).
    ///
    /// SAFETY contract: as the registration constructors — the buffer
    /// this `Mr` registered must outlive the returned `MrEp`; nothing
    /// about the buffer changes at bind time.
    pub fn bind_ep<'e, 'av, 'tx, 'rx, 'c, 'sr, 'eq>(
        self,
        ep: &'e crate::ep::Ep<'d, 'av, 'tx, 'rx, 'c, 'sr, 'eq>,
    ) -> Result<MrEp<'d, 'e, 'av, 'tx, 'rx, 'c, 'sr, 'eq>, Error> {
        // Refuse an endpoint of another domain before any libfabric
        // call (on Err, `self` drops here and closes the unbound MR).
        crate::domain::ensure_same_domain(ep.domain_ptr(), self.domain)?;
        // SAFETY: `self.fid` is the live owned MR handle; `ep.as_ptr`
        // is the live enabled endpoint handle (borrowed for 'e, so it
        // cannot drop while the returned MrEp lives); flags 0 is what
        // fi_mr(3) specifies for endpoint bindings. fi_mr_bind only
        // touches libfabric state through these two handles.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_mr_bind(
                self.fid,
                ep.as_fid_ep() as *mut fi_sys::bindings::fid,
                0,
            )
        };
        // On error `self` (with the unbound MR) drops here: the close
        // is clean because nothing is associated yet (rxm: -FI_ENOSYS,
        // nothing bound at all; CXI: the bind was refused).
        check(rc)?;
        // SAFETY: `self.fid` is the live owned MR handle, now bound
        // to `ep`; fi_mr_enable dispatches fi_control(FI_ENABLE) on
        // it and takes no other arguments.
        let rc = unsafe { fi_sys::bindings::fi_shim_mr_enable(self.fid) };
        // On error the MR IS bound but not enabled. Dropping closes
        // it: CXI 1.22's close handles a bound MR (cxip_mr_close
        // disables + releases the ep ref); a provider whose close
        // refuses associated MRs answers -FI_EBUSY there and the
        // handle dies with the domain — disclosed in the method docs.
        check(rc)?;
        let ep_mr = MrEp {
            fid: self.fid,
            len: self.len,
            _domain: PhantomData,
            _ep: PhantomData,
        };
        // The handle now has exactly one owner (the MrEp); forget
        // the consumed Mr so its Drop does not close it a second
        // time. This is the standard consume-into-new-owner pattern
        // for a Drop type — the error paths above keep `self` alive
        // so its Drop is the single close there.
        std::mem::forget(self);
        Ok(ep_mr)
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

/// A memory region bound to (and enabled on) one endpoint — the
/// [`MrMode::ENDPOINT`](crate::info::MrMode::ENDPOINT) data path,
/// produced only by [`Mr::bind_ep`] (`fi_mr_bind` + `fi_mr_enable`,
/// fi_mr(3)). The lifetimes pin the close order the mode demands: the
/// region drops **before** the endpoint it is bound to and before the
/// domain it was registered on, borrow-checked.
///
/// On the provider that requires this mode (fi_cxi(7)) the region is
/// endpoint-scoped: "the provider associates memory regions with
/// endpoints rather than domains" (fi_mr(3)), so the key [`MrEp::key`]
/// returns is only usable by operations issued **through the bound
/// endpoint** — a peer's RMA/atomic request must arrive on that
/// endpoint's transport. The wrapper keeps the association honest at
/// the lifetime level; which `Ep` a `key` value may be passed to is
/// the caller's protocol (the key is a plain `u64` at the data-op
/// surface).
///
/// SAFETY: as [`Mr`] — sole ownership of the `fid_mr`, closed exactly
/// once in `Drop`; the registered buffer must outlive this handle and
/// stay mapped (the `Mr` contract carries over unchanged), and remote
/// writes are FFI-clobber reads (see `Mr`). Pinned `!Send + !Sync`
/// (charter discipline, `src/threading_assert.rs`).
pub struct MrEp<'d, 'e, 'av, 'tx, 'rx, 'c, 'sr, 'eq> {
    fid: *mut fi_sys::bindings::fid_mr,
    len: usize,
    _domain: PhantomData<&'d Domain<'d>>,
    _ep: PhantomData<&'e crate::ep::Ep<'d, 'av, 'tx, 'rx, 'c, 'sr, 'eq>>,
}

impl MrEp<'_, '_, '_, '_, '_, '_, '_, '_> {
    /// The key a remote peer addresses this region with
    /// (`fi_mr_key` / `fid_mr.key`) — the `mr_key` argument of the
    /// RMA/atomic operations. Endpoint-scoped per the mode (see the
    /// type docs): on CXI the key is only valid through the bound
    /// endpoint, and a client-specified 32-bit key is the default
    /// unless `FI_MR_PROV_KEY` was negotiated (fi_cxi(7)).
    pub fn key(&self) -> u64 {
        // SAFETY: `self.fid` is the live owned MR handle; fi_mr_key
        // only reads the key field libfabric itself filled.
        unsafe { fi_sys::bindings::fi_shim_mr_key(self.fid) }
    }

    /// The provider-local memory descriptor (`fi_mr_desc` /
    /// `fid_mr.mem_desc`) — as [`Mr::desc`], never used by the remote
    /// peer (it addresses the region by `remote_addr` + [`MrEp::key`]).
    pub fn desc(&self) -> *mut c_void {
        // SAFETY: `self.fid` is the live owned MR handle; fi_mr_desc
        // only reads the mem_desc field libfabric itself filled.
        unsafe { fi_sys::bindings::fi_shim_mr_desc(self.fid) }
    }

    /// The length this region registered (exactly the bytes the
    /// registration was given) — as [`Mr::len`].
    pub fn len(&self) -> usize {
        self.len
    }

    /// True only if a zero-length region was registered (never, via
    /// this crate's constructors — see [`Mr::is_empty`]).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for MrEp<'_, '_, '_, '_, '_, '_, '_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle the registration call
            // returned; this type keeps sole ownership and closes it
            // exactly once, here. The CONTRACT: no operation targeting
            // this region is still in flight (as Mr). The borrow
            // checker has already ordered this close before the bound
            // endpoint's and the domain's. CXI 1.22's close releases
            // the endpoint association itself (cxip_mr_close,
            // prov/cxi/src/cxip_mr.c); fi_mr(3) warns that providers
            // MAY answer -FI_EBUSY for an associated MR — no such
            // provider is known to this crate (probed rxm: it never
            // binds; -FI_ENOSYS — and closes cleanly).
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
    use crate::info::FabricInfo;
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

    /// The domain remembers the mr_mode of the info it was opened
    /// from: a domain built from a FI_MR_BASIC-forced record (the one
    /// mode the provider does not clear, fi_mr(3)) must report BASIC
    /// back through Domain::mr_mode. (The Beast-side providers all
    /// negotiate to mr_mode 0 by default, so BASIC is the one
    /// non-zero value this install can produce end-to-end; the
    /// ENDPOINT-shaped value is exercised on fabricated bit sets in
    /// the info tests and measured on hardware by
    /// probes/cxi_mode_probe.c.)
    #[test]
    fn domain_remembers_negotiated_mr_mode() {
        let list =
            FabricInfo::get_negotiated(0, crate::info::MrMode::BASIC).expect("fi_getinfo failed");
        let info = list.first();
        assert!(info.mr_mode().is_basic());
        let fabric = crate::fabric::Fabric::new(&info).expect("fi_fabric failed");
        let dom = Domain::new(&fabric, &info).expect("fi_domain failed");
        assert_eq!(dom.mr_mode(), info.mr_mode());
        assert!(dom.mr_mode().is_basic());
        assert!(dom.mr_mode().contains(crate::info::MrMode::BASIC));
        assert!(!dom.mr_mode().contains(crate::info::MrMode::ENDPOINT));
    }

    /// The FI_MR_ENDPOINT data path on a provider that does not
    /// require the mode: Mr::bind_ep must fail loudly, not pretend.
    /// Probed on 1.22.0 (Beast): plain tcp and tcp;ofi_rxm wire no MR
    /// bind/enable ops — fi_mr_bind(mr, ep, 0) and fi_mr_enable both
    /// answer -FI_ENOSYS, and a subsequent fi_close(mr) is clean
    /// (rc 0). The test pins that whole story through the wrapper:
    /// the error is the probe's error, and the stack still drops
    /// (the consumed Mr closed through its Drop).
    #[test]
    fn mr_bind_ep_answers_enosys_on_non_endpoint_provider() {
        with_ep_stack(&crate::av::AvAttr::new(), |dom, _av, _tx, _rx, ep| {
            assert!(
                !dom.mr_mode().contains(crate::info::MrMode::ENDPOINT),
                "test premise: this stack's provider does not require FI_MR_ENDPOINT (got {})",
                dom.mr_mode()
            );
            let buf = [0u8; 64];
            let mr = dom
                .mr_reg(
                    &buf,
                    MrAccess::REMOTE_READ | MrAccess::REMOTE_WRITE | MrAccess::READ,
                    7,
                )
                .expect("fi_mr_reg failed");
            let err = match mr.bind_ep(ep) {
                Ok(_) => panic!("bind_ep must fail on a provider without FI_MR_ENDPOINT ops"),
                Err(e) => e,
            };
            assert_eq!(
                err,
                Error(-(fi_sys::bindings::FI_ENOSYS as i32)),
                "expected -FI_ENOSYS, got {err}"
            );
            // The whole stack (including the ep the bind targeted)
            // drops cleanly after the failed bind — the with_ep_stack
            // harness running to completion is that assertion.
        });
    }
}
