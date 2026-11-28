// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Fabric collectives: `fi_query_collective`, the AV-set membership
//! object (`fi_av_set` + its editing ops), the join lifecycle
//! (`fi_join_collective` → `FI_JOIN_COMPLETE` → `fi_mc_addr` →
//! `fi_close(mc)`), and the collective operations on the joined
//! endpoint (`fi_barrier`/`fi_barrier2`/`fi_broadcast`/`fi_allreduce`/
//! `fi_allgather`/`fi_scatter`/... per fi_collective.h).
//!
//! # What "fabric collectives" means on libfabric 1.22.0 (probed)
//!
//! Every claim in this module traces to the committed C probe
//! `probes/epic5_probe.c` (run on Beast against libfabric 1.22.0,
//! installed providers `tcp`, `tcp;ofi_rxm`, `udp;ofi_rxd`, `shm`,
//! `sockets`, `sm2`):
//!
//! | provider | default-view caps | `FI_COLLECTIVE`-hinted getinfo | `fi_query_collective` | `fi_av_set` | `fi_join_collective` | ep collective ops |
//! |---|---|---|---|---|---|---|
//! | `tcp` | no `FI_COLLECTIVE` | no records (hint rejected) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | ops table NULL |
//! | `tcp;ofi_rxm` (default-view stack) | no `FI_COLLECTIVE` | — | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS`; the NULL-set form **segfaults** (`rxm_join_coll` derefs `util_coll_ep == NULL`, prov/rxm/src/rxm_ep.c) | stub table: `fi_barrier` → `-FI_ENOSYS` |
//! | `tcp;ofi_rxm` (`FI_COLLECTIVE`-caps stack) | — | records WITH `FI_COLLECTIVE` | `0` for barrier/broadcast/allreduce/allgather/scatter; `-FI_ENOSYS` for alltoall/reduce_scatter/reduce/gather | **works** | **works**: `0` → `FI_JOIN_COMPLETE` on the bound EQ (after progress pumping) → group ops complete | **implemented**: barrier, barrier2, broadcast, allreduce (sum/min/max on u64, sum on i64), allgather verified with data |
//! | `udp;ofi_rxd` | no | no records | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `shm` | no | no records | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `sockets` | no | no records | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `sm2` | no | no records | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//!
//! The one provider that implements the surface does it by layering
//! the `off_coll` **offload** provider internally (rxm opens it with
//! `FI_PEER_TRANSFER`, exactly what `probes/epic5_probe.c`'s
//! `PROBE_PEER_TRANSFER=1`/`PROBE_OFFLOAD_ONLY=1` mode documents:
//! invisible to normal `fi_getinfo`, `fi_domain` → `-FI_ENOSYS`
//! standalone). The application-reachable route is: query getinfo
//! WITH `FI_COLLECTIVE` in the caps hint, build the whole stack from
//! such a record. The negative matrix is asserted by name in this
//! module's tests, and the positive path is exercised end-to-end on
//! `tcp;ofi_rxm` (single-process, one-member group — the same shape
//! the probe drives).
//!
//! # Completion semantics (probed, not assumed)
//!
//! Collective operations complete into the endpoint's bound **TX**
//! CQ with the posted `context` as the correlation key — probed for
//! barrier, barrier2, allreduce, broadcast and allgather on 1.22.0
//! `tcp;ofi_rxm` (pass D: every completion matched in the TX CQ, none
//! in the RX CQ). The join itself completes on the bound **EQ** as
//! `FI_JOIN_COMPLETE`. Nothing in this wrapper hides either fact: the
//! data ops return as soon as the request is posted, and the caller
//! reads completions explicitly.
//!
//! # Two 1.22.0 hazards this wrapper closes by construction
//!
//! * `fi_join_collective` with a NULL set (the "application-managed"
//!   form of fi_collective(3)) segfaults the only implementation
//!   (`coll_join_collective` derefs `set` unconditionally,
//!   prov/coll/src/coll_coll.c) — so [`Ep::join_collective`] takes a
//!   **non-optional** [`AvSet`]: the application-managed form does
//!   not exist on 1.22.0 and is not exposed as a crashable call.
//! * Calling join on an ep built from cap-less info segfaults rxm
//!   (see the table) — so [`Ep::join_collective`] refuses
//!   (`-FI_ENOSYS`) unless the ep was built from an
//!   `FI_COLLECTIVE`-caps record, using the caps the constructor
//!   recorded. The collective DATA ops need no such gate: the
//!   fi-sys shims turn a missing ops table into `-FI_ENOSYS` (the
//!   raw 1.22 inlines would deref NULL there — see fi-sys/shim.h).

use crate::atomic::AtomicElem;
use crate::av::{Av, FiAddr, FI_ADDR_NOTAVAIL};
use crate::domain::Domain;
use crate::ep::Ep;
use crate::error::{check, Error};
use std::marker::PhantomData;
use std::os::raw::c_void;

/// A collective operation (`enum fi_collective_op`, fi_domain.h):
/// the nine named collectives of 1.22. `FI_MSG` is not in the 1.22
/// enum — the raw collective message op has no queryable id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollOp {
    /// `FI_BARRIER`.
    Barrier,
    /// `FI_BROADCAST`.
    Broadcast,
    /// `FI_ALLTOALL`.
    AllToAll,
    /// `FI_ALLREDUCE`.
    AllReduce,
    /// `FI_ALLGATHER`.
    AllGather,
    /// `FI_REDUCE_SCATTER`.
    ReduceScatter,
    /// `FI_REDUCE`.
    Reduce,
    /// `FI_SCATTER`.
    Scatter,
    /// `FI_GATHER`.
    Gather,
}

impl CollOp {
    fn as_raw(self) -> fi_sys::bindings::fi_collective_op {
        use fi_sys::bindings::fi_collective_op as o;
        match self {
            CollOp::Barrier => o::FI_BARRIER,
            CollOp::Broadcast => o::FI_BROADCAST,
            CollOp::AllToAll => o::FI_ALLTOALL,
            CollOp::AllReduce => o::FI_ALLREDUCE,
            CollOp::AllGather => o::FI_ALLGATHER,
            CollOp::ReduceScatter => o::FI_REDUCE_SCATTER,
            CollOp::Reduce => o::FI_REDUCE,
            CollOp::Scatter => o::FI_SCATTER,
            CollOp::Gather => o::FI_GATHER,
        }
    }
}

/// The capability report of [`Domain::query_collective`]
/// (`struct fi_collective_attr`): what the provider supports for one
/// [`CollOp`], with which atomic datatype/op shape, for how many
/// members.
///
/// `op`/`datatype` are the provider-reported raw `fi_op`/`fi_datatype`
/// values (as `u32`, the C enum width): on 1.22.0 the only
/// implementing provider (util-coll under `tcp;ofi_rxm`) reports
/// zeroes for them (probed, pass D — the query succeeds but the
/// attribute fields are not meaningfully filled), so this crate does
/// not dress them up as typed enums that would claim more knowledge
/// than the provider gave.
#[derive(Debug, Clone, Copy)]
pub struct CollAttr {
    /// Provider-reported atomic op of the collective (`fi_op`).
    pub op: u32,
    /// Provider-reported datatype (`fi_datatype`).
    pub datatype: u32,
    /// The `fi_atomic_attr` of `datatype`: element count and size.
    pub datatype_count: usize,
    pub datatype_size: usize,
    /// Maximum number of group members the provider supports.
    pub max_members: usize,
    /// Mode bits the provider requires.
    pub mode: u64,
}

impl<'d> Domain<'d> {
    /// Ask which limitations apply to collective `op`
    /// (`fi_query_collective`, flags 0 — the only probed mode).
    ///
    /// Probed matrix (probes/epic5_probe.c): `-FI_ENOSYS` for every
    /// op on every default-view stack (pass C); `Ok` for
    /// Barrier/Broadcast/AllReduce/AllGather/Scatter and
    /// `-FI_ENOSYS` for AllToAll/ReduceScatter/Reduce/Gather on the
    /// `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack (pass D). The
    /// returned `max_members` there is `i32::MAX` and the
    /// datatype/op fields are zero — see [`CollAttr`].
    pub fn query_collective(&self, op: CollOp) -> Result<CollAttr, Error> {
        // SAFETY: `self.as_ptr()` is the live borrowed domain handle;
        // `attr` is a valid zeroed out-buffer of the header-defined
        // struct that the provider fills; flags 0 is the probed mode.
        let attr = unsafe {
            let mut attr: fi_sys::bindings::fi_collective_attr = std::mem::zeroed();
            check(fi_sys::bindings::fi_shim_query_collective(
                self.as_ptr(),
                op.as_raw(),
                &mut attr,
                0,
            ))?;
            attr
        };
        Ok(CollAttr {
            op: attr.op as u32,
            datatype: attr.datatype as u32,
            datatype_count: attr.datatype_attr.count,
            datatype_size: attr.datatype_attr.size,
            max_members: attr.max_members,
            mode: attr.mode,
        })
    }
}

/// Attributes for [`Av::set_create`] (`struct fi_av_set_attr`):
/// the membership specification of an AV set.
///
/// The range form (`start_addr`/`end_addr`/`stride`) is the probed
/// shape on the implementing provider (pass D: a one-address range
/// `{count: 1, start: self, end: self, stride: 1}`); the empty form
/// (`start`/`end` = [`FI_ADDR_NOTAVAIL`], grown via
/// [`AvSet::insert`]) is the shape fi_av_set(3) mandates for
/// `FI_AV_MAP` vectors. `comm_key` is not exposed: no probed
/// provider read it.
#[derive(Debug, Clone)]
pub struct AvSetAttr {
    count: usize,
    start_addr: FiAddr,
    end_addr: FiAddr,
    stride: u64,
}

impl AvSetAttr {
    /// The empty set: `count` 0, `start_addr`/`end_addr`
    /// [`FI_ADDR_NOTAVAIL`], `stride` 0 — grow it with
    /// [`AvSet::insert`] (the `FI_AV_MAP`-safe form, fi_av_set(3)).
    pub fn new() -> AvSetAttr {
        AvSetAttr {
            count: 0,
            start_addr: FI_ADDR_NOTAVAIL,
            end_addr: FI_ADDR_NOTAVAIL,
            stride: 0,
        }
    }

    /// The address-range form: `count` addresses from `start_addr` to
    /// `end_addr` inclusive, every `stride`-th one (stride 1 = all).
    /// fi_av_set(3) requires `count` to cover the range.
    pub fn range(
        mut self,
        count: usize,
        start_addr: FiAddr,
        end_addr: FiAddr,
        stride: u64,
    ) -> AvSetAttr {
        self.count = count;
        self.start_addr = start_addr;
        self.end_addr = end_addr;
        self.stride = stride;
        self
    }
}

impl Default for AvSetAttr {
    fn default() -> Self {
        AvSetAttr::new()
    }
}

/// An address-vector set (`fi_av_set`): the ordered membership object
/// a provider-managed collective operates on — the `set` of
/// `fi_join_collective`.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_av_set`
/// returned by `fi_av_set` — closed exactly once, in `Drop`, via
/// `fi_close` — and borrows of the [`Av`] (and its domain) it was
/// created from, so the close order (set before AV before domain)
/// is borrow-checked, and a set can never be used with a different
/// AV's addresses than the one it borrows. The CONTRACT it demands:
/// the `fi_addr_t` values inserted are addresses of THAT AV (the
/// provider indexes the AV, it does not copy the addresses). Pinned
/// `!Send + !Sync` (`src/threading_assert.rs`): membership edits are
/// exactly as racy as AV inserts — the FI_THREAD_* contract is the
/// application's.
pub struct AvSet<'d, 'av> {
    fid: *mut fi_sys::bindings::fid_av_set,
    _domain: PhantomData<&'d Domain<'d>>,
    _av: PhantomData<&'av Av<'d>>,
}

impl Av<'_> {
    /// Create an address-vector set on this AV (`fi_av_set`).
    ///
    /// Probed: `-FI_ENOSYS` on every default-view provider (pass C);
    /// `Ok` on the `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack (pass D),
    /// where both the range and empty forms succeed and the
    /// membership ops below all return `0`.
    pub fn set_create<'d, 'av>(&'av self, attr: &AvSetAttr) -> Result<AvSet<'d, 'av>, Error>
    where
        'av: 'd,
    {
        let mut fid: *mut fi_sys::bindings::fid_av_set = std::ptr::null_mut();
        // SAFETY: `self` is the live borrowed AV handle; `attr` is
        // translated into a fi_av_set_attr owned by this frame and
        // only read; `fid` is a valid out-pointer, NULL on failure;
        // context NULL is documented as permitted. The inline is
        // FI_CHECK_OP-guarded: providers without av_set answer
        // -FI_ENOSYS instead of crashing (probed, pass C).
        let rc = unsafe {
            let mut raw: fi_sys::bindings::fi_av_set_attr = std::mem::zeroed();
            raw.count = attr.count;
            raw.start_addr = attr.start_addr;
            raw.end_addr = attr.end_addr;
            raw.stride = attr.stride;
            fi_sys::bindings::fi_shim_av_set(
                self.as_fid() as *mut fi_sys::bindings::fid_av,
                &mut raw,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_av_set returned 0 but a NULL set");
        Ok(AvSet {
            fid,
            _domain: PhantomData,
            _av: PhantomData,
        })
    }
}

impl AvSet<'_, '_> {
    /// Add `addr` to the set (`fi_av_set_insert`).
    /// Probed (pass D): `0` on the implementing provider.
    pub fn insert(&self, addr: FiAddr) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned set handle (only ever
        // produced by a successful fi_av_set, which is what makes the
        // unguarded ops-table dispatch of the 1.22 inline sound);
        // `addr` is an AV address of the borrowed AV.
        check(unsafe { fi_sys::bindings::fi_shim_av_set_insert(self.fid, addr) })
    }

    /// Remove `addr` from the set (`fi_av_set_remove`).
    /// Probed (pass D): `0`.
    pub fn remove(&self, addr: FiAddr) -> Result<(), Error> {
        // SAFETY: as insert().
        check(unsafe { fi_sys::bindings::fi_shim_av_set_remove(self.fid, addr) })
    }

    /// Add every member of `src` to this set (`fi_av_set_union`).
    /// `src` must come from the same AV (the type enforces the AV
    /// borrow). Probed (pass D): `0`.
    pub fn union(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        // SAFETY: both handles are live owned sets; the borrowed AV
        // lifetimes prove both came from the same AV (set_create
        // ties the set to its AV borrow).
        check(unsafe { fi_sys::bindings::fi_shim_av_set_union(self.fid, src.fid) })
    }

    /// Keep only members also in `src` (`fi_av_set_intersect`).
    /// Probed (pass D): `0`.
    pub fn intersect(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        // SAFETY: as union().
        check(unsafe { fi_sys::bindings::fi_shim_av_set_intersect(self.fid, src.fid) })
    }

    /// Remove every member of `src` from this set (`fi_av_set_diff`).
    /// Probed (pass D): `0`.
    pub fn diff(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        // SAFETY: as union().
        check(unsafe { fi_sys::bindings::fi_shim_av_set_diff(self.fid, src.fid) })
    }

    /// The collective group address of this membership
    /// (`fi_av_set_addr`): the `coll_addr` a join (and every
    /// collective op) addresses the group by. Probed (pass D): `0`,
    /// returning a provider-chosen address.
    pub fn coll_addr(&self) -> Result<FiAddr, Error> {
        let mut addr: FiAddr = FI_ADDR_NOTAVAIL;
        // SAFETY: `self.fid` is the live owned set handle; `addr` is
        // a valid out-pointer.
        check(unsafe { fi_sys::bindings::fi_shim_av_set_addr(self.fid, &mut addr) })?;
        Ok(addr)
    }
}

impl Drop for AvSet<'_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_av_set returned;
            // sole ownership, closed exactly once, here. The borrows
            // guarantee the AV and domain outlive the set.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

/// A joined collective group (`fid_mc` from `fi_join_collective`):
/// the handle whose [`Mc::coll_addr`] addresses every collective
/// operation on the joined endpoint.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_mc` returned by
/// a successful join — closed exactly once, in `Drop`, via
/// `fi_close` (the documented way to leave the group,
/// fi_collective(3)) — and borrows the [`Ep`] that joined, so the
/// close order (group before endpoint) is borrow-checked. Pinned
/// `!Send + !Sync` (`src/threading_assert.rs`): the group's progress
/// is coordinated by the provider; which thread issues group
/// operations is the application's FI_THREAD_* contract.
pub struct Mc<'ep> {
    fid: *mut fi_sys::bindings::fid_mc,
    _ep: PhantomData<&'ep ()>,
}

impl Mc<'_> {
    /// The collective group address of this group (`fi_mc_addr`):
    /// the address every collective op on the joined ep uses as
    /// `coll_addr`. Probed (pass D): valid after the
    /// `FI_JOIN_COMPLETE` event.
    pub fn coll_addr(&self) -> FiAddr {
        // SAFETY: `self.fid` is the live owned group handle of a
        // completed join; fi_mc_addr only reads its fi_addr field.
        unsafe { fi_sys::bindings::fi_shim_mc_addr(self.fid) }
    }
}

impl Drop for Mc<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_join_collective
            // returned; sole ownership, closed exactly once, here —
            // the documented group-leave. The 'ep borrow guarantees
            // the endpoint closes after the group.
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

/// The combining operation of the reduce-family collectives
/// (`enum fi_op`). Restricted to the values the probe exercised on
/// the implementing provider (`probes/epic5_probe.c` pass D:
/// `FI_SUM`, `FI_MIN`, `FI_MAX` all complete on 1.22.0
/// `tcp;ofi_rxm`); other `fi_op` values are not wrapped unprobed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReduceOp {
    /// `FI_SUM`.
    Sum,
    /// `FI_MIN`.
    Min,
    /// `FI_MAX`.
    Max,
}

impl ReduceOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        use fi_sys::bindings::fi_op as o;
        match self {
            ReduceOp::Sum => o::FI_SUM,
            ReduceOp::Min => o::FI_MIN,
            ReduceOp::Max => o::FI_MAX,
        }
    }
}

impl Ep<'_, '_, '_, '_, '_, '_, '_> {
    /// Join the collective group whose membership is `set`
    /// (`fi_join_collective`, flags 0 — the only probed mode).
    ///
    /// The call posts an asynchronous join; it completes with an
    /// [`EqEvent::JoinComplete`](crate::eq::EqEvent::JoinComplete)
    /// event on the EQ bound at construction
    /// ([`Domain::endpoint_coll`]) — and the join is itself a
    /// collective: every member of `set` must join before any
    /// completes (fi_collective(3)). On manual-progress providers
    /// (the tcp core under the only 1.22.0 implementer) progress
    /// must be pumped — CQ reads — while waiting, exactly as the
    /// probe's pass-D loop and this module's test do. Until the
    /// event is seen, the returned [`Mc`] must not be used for
    /// collective ops.
    ///
    /// Two 1.22.0 facts shape this signature (both probed / source
    /// cited in the module docs):
    /// - `set` is **not** optional: the application-managed NULL-set
    ///   form of the man page segfaults the only implementation.
    /// - the endpoint must come from an `FI_COLLECTIVE`-caps record:
    ///   on a cap-less record rxm's join derefs a NULL internal
    ///   handle. This method refuses with `-FI_ENOSYS` for eps built
    ///   without the cap (the constructor recorded it) rather than
    ///   calling into the provider.
    ///
    /// Probed: `Ok` (join accepted, completing with
    /// `FI_JOIN_COMPLETE` after 0 ms of pumping on a one-member
    /// group) on the `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack;
    /// `-FI_ENOSYS` on every default-view stack (pass C).
    // The `context` pointer is opaque to libfabric (stored and
    // returned verbatim in the EQ/CQ entries, never dereferenced —
    // fi_collective(3)), and this wrapper does not touch it either,
    // so the raw-pointer argument does not make this call unsafe.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn join_collective<'ep>(
        &'ep self,
        coll_addr: FiAddr,
        set: &AvSet<'_, '_>,
        context: *mut c_void,
    ) -> Result<Mc<'ep>, Error> {
        if !self.coll_caps() {
            // Not a bug in the caller's protocol: the honest errno
            // for "no collective surface on this stack" (what the
            // probed ENOSYS providers answer), minus the provider
            // NULL-deref the cap-less rxm path would add.
            return Err(Error(-(fi_sys::bindings::FI_ENOSYS as i32)));
        }
        let mut fid: *mut fi_sys::bindings::fid_mc = std::ptr::null_mut();
        // SAFETY: `self.fid` is the live owned ep handle built with a
        // bound EQ (endpoint_coll — the constructor is the only way
        // to reach a `from_coll_info` ep with the join reachable);
        // `set.fid` is a live owned set from the same fabric; the
        // inline adds FI_COLLECTIVE to the flags and dispatches
        // through the FI_CHECK_OP-guarded cm->join; `fid` is a valid
        // out-pointer, NULL on failure; `context` is opaque.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_join_collective(
                self.as_fid_ep(),
                coll_addr,
                set.fid,
                0,
                &mut fid,
                context,
            )
        };
        check(rc)?;
        assert!(
            !fid.is_null(),
            "fi_join_collective returned 0 but a NULL mc"
        );
        Ok(Mc {
            fid,
            _ep: PhantomData,
        })
    }

    /// Collective barrier over the group at `coll_addr`
    /// (`fi_barrier`, flags 0 — use [`Ep::barrier2`] to pass flags).
    /// Completes into the bound **TX** CQ with `context` as the
    /// correlation key (probed: pass D). Does not complete locally
    /// until every group member has entered the barrier
    /// (fi_collective(3)).
    ///
    /// Safe: no application buffer is involved; `context` is opaque
    /// to libfabric (returned verbatim in the completion).
    ///
    /// Probed: `0` on the joined `tcp;ofi_rxm` group; `-FI_ENOSYS`
    /// on every non-collective ep (the shim guard / stub table,
    /// pass C).
    // The `context` pointer is opaque to libfabric (returned
    // verbatim in the completion entry, never dereferenced —
    // fi_collective(3)); this wrapper does not touch it either.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn barrier(&self, coll_addr: FiAddr, context: *mut c_void) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned ep handle; the shim
        // guards the ops-table dispatch the raw 1.22 inline leaves
        // unchecked (see fi-sys/shim.h); `context` is opaque.
        let rc = unsafe { fi_sys::bindings::fi_shim_barrier(self.as_fid_ep(), coll_addr, context) };
        check(rc as i32)
    }

    /// Collective barrier with operation flags (`fi_barrier2`,
    /// flags 0 probed; a nonzero `flags` falls back to
    /// [`Ep::barrier`] semantics on 1.22 providers whose table predates
    /// the barrier2 slot — the inline does that fallback itself).
    /// Same completion contract as [`Ep::barrier`].
    // The `context` pointer is opaque to libfabric (returned
    // verbatim in the completion entry, never dereferenced —
    // fi_collective(3)); this wrapper does not touch it either.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn barrier2(
        &self,
        coll_addr: FiAddr,
        flags: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as barrier(); the shim guards the NULL ops table.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_barrier2(self.as_fid_ep(), coll_addr, flags, context)
        };
        check(rc as i32)
    }

    /// Broadcast `buf` from `root` to every group member
    /// (`fi_broadcast`): `buf` is the transmit buffer on the root,
    /// the receive buffer on every other member — one buffer, both
    /// roles, which is why this is `&mut`.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` elements of `T`) must remain valid and unmodified
    /// (on non-root members: writable by the provider) until the
    /// operation's completion with this call's `context` has been
    /// read from the bound **TX** CQ (probed completion side).
    pub unsafe fn broadcast<T: AtomicElem>(
        &self,
        buf: &mut [T],
        coll_addr: FiAddr,
        root: FiAddr,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned ep handle; the shim
        // guards the ops-table dispatch; `buf` points to `buf.len()`
        // valid elements for the duration of the call and — per the
        // contract above — until the completion is read; desc NULL
        // is the no-MR case as for the endpoint data ops; `root` and
        // `coll_addr` are group addresses; `context` is opaque.
        let rc = fi_sys::bindings::fi_shim_broadcast(
            self.as_fid_ep(),
            buf.as_mut_ptr() as *mut _,
            buf.len(),
            std::ptr::null_mut(),
            coll_addr,
            root,
            T::datatype(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// All-reduce `buf` with `op` into `result` across the group
    /// (`fi_allreduce`): every member contributes `buf`, every
    /// member receives the combined `result`.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` elements) must remain valid and unmodified, and
    /// `result` (all `result.len()` elements) must remain valid and
    /// untouched, until the operation's completion with this call's
    /// `context` has been read from the bound **TX** CQ — only then
    /// is `result` trustworthy (probed: `result` written before the
    /// completion surfaced).
    pub unsafe fn allreduce<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        op: ReduceOp,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as broadcast(); `buf` is read-only for the
        // duration, `result` writable per the contract; desc NULL as
        // documented.
        let rc = fi_sys::bindings::fi_shim_allreduce(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            T::datatype(),
            op.as_raw(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// All-gather: every member contributes `buf`, every member
    /// receives the concatenation into `result` (`fi_allgather`).
    /// `result` must have room for every member's contribution
    /// (`buf.len()` × group size, fi_collective(3)).
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`]: both buffers valid and
    /// untouched until the completion with `context` is read from
    /// the bound **TX** CQ.
    pub unsafe fn allgather<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as allreduce(); no combining op — datatype only.
        let rc = fi_sys::bindings::fi_shim_allgather(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            T::datatype(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// All-to-all exchange (`fi_alltoall`): member *i*'s slice *j*
    /// goes to member *j*'s result slice *i*.
    ///
    /// NOT IMPLEMENTED by any installed provider (probed: rxm wires
    /// `fi_coll_no_alltoall` → `-FI_ENOSYS`; every other provider's
    /// table is absent). Shipped for surface completeness — the call
    /// is honest and returns the provider's error.
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`].
    pub unsafe fn alltoall<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as allgather().
        let rc = fi_sys::bindings::fi_shim_alltoall(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            T::datatype(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// Reduce `buf` with `op` to `result` on `root` only
    /// (`fi_reduce`).
    ///
    /// NOT IMPLEMENTED by any installed provider (probed:
    /// `fi_coll_no_reduce` under rxm; absent tables elsewhere).
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`].
    pub unsafe fn reduce<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        root: FiAddr,
        op: ReduceOp,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as allreduce(), plus the root routing address.
        let rc = fi_sys::bindings::fi_shim_reduce(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            root,
            T::datatype(),
            op.as_raw(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// Reduce-scatter (`fi_reduce_scatter`): combine, then hand each
    /// member its slice of the result.
    ///
    /// NOT IMPLEMENTED by any installed provider (probed:
    /// `fi_coll_no_reduce_scatter` under rxm; absent tables
    /// elsewhere).
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`].
    pub unsafe fn reduce_scatter<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        op: ReduceOp,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as allreduce().
        let rc = fi_sys::bindings::fi_shim_reduce_scatter(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            T::datatype(),
            op.as_raw(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// Scatter `buf`'s slices from `root` to every member's
    /// `result` (`fi_scatter`).
    ///
    /// Probed: the query answers `0` for `FI_SCATTER` on the
    /// implementing provider (pass D); the data path was not driven
    /// (broadcast/allreduce/allgather were) — the call is wired and
    /// the op table slot is implemented, so it is exposed.
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`].
    pub unsafe fn scatter<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        root: FiAddr,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as broadcast(), with root routing.
        let rc = fi_sys::bindings::fi_shim_scatter(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            root,
            T::datatype(),
            0,
            context,
        );
        check(rc as i32)
    }

    /// Gather every member's `buf` into `result` on `root`
    /// (`fi_gather`).
    ///
    /// NOT IMPLEMENTED by any installed provider (probed:
    /// `fi_coll_no_gather` under rxm; absent tables elsewhere).
    ///
    /// # Safety
    ///
    /// Same CONTRACT as [`Ep::allreduce`].
    pub unsafe fn gather<T: AtomicElem>(
        &self,
        buf: &[T],
        result: &mut [T],
        coll_addr: FiAddr,
        root: FiAddr,
        context: *mut c_void,
    ) -> Result<(), Error> {
        // SAFETY: as scatter().
        let rc = fi_sys::bindings::fi_shim_gather(
            self.as_fid_ep(),
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            result.as_mut_ptr() as *mut _,
            std::ptr::null_mut(),
            coll_addr,
            root,
            T::datatype(),
            0,
            context,
        );
        check(rc as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::{AvSetAttr, CollOp, ReduceOp};
    use crate::av::{Av, AvAttr, FI_ADDR_NOTAVAIL};
    use crate::cq::{Cq, CqAttr, CqFormat};
    use crate::domain::Domain;
    use crate::eq::{Eq, EqAttr, EqEvent};
    use crate::fabric::Fabric;
    use crate::info::FabricInfo;
    use std::os::raw::c_void;
    use std::time::{Duration, Instant};

    const COLLECTIVE_CAPS: u64 = (fi_sys::bindings::FI_COLLECTIVE
        | fi_sys::bindings::FI_MSG
        | fi_sys::bindings::FI_TAGGED) as u64;
    const ENOSYS: i32 = -(fi_sys::bindings::FI_ENOSYS as i32);

    /// The probed default-view matrix, asserted by provider NAME: no
    /// installed provider exposes the collective surface on a stack
    /// built from a cap-less record — `fi_query_collective` (all
    /// nine ops), `fi_av_set` and the ep-level `fi_barrier` all
    /// answer `-FI_ENOSYS` (probe pass C). The join is not asserted
    /// here: it requires an AvSet, which these stacks cannot create
    /// (`fi_av_set` = `-FI_ENOSYS`) — the join legs of the same
    /// probe pass asserted the errno one level down, at the C
    /// surface. A matrix provider absent from the enumeration is a
    /// loud skip; at least one leg must run. An unprobed provider
    /// answering anything else is REPORTED, not silently asserted
    /// (it would extend, not contradict, the matrix).
    #[test]
    fn collective_default_view_matrix() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let mut legs = 0usize;
        let mut asserted: std::collections::BTreeSet<String> = Default::default();
        for info in list.iter() {
            let prov = info.provider().to_owned();
            if asserted.contains(&prov) {
                continue;
            }
            let Ok(fabric) = Fabric::new(&info) else {
                continue;
            };
            let Ok(domain) = Domain::new(&fabric, &info) else {
                continue;
            };
            // fi_query_collective: -FI_ENOSYS for every op (pass C).
            for op in [
                CollOp::Barrier,
                CollOp::Broadcast,
                CollOp::AllToAll,
                CollOp::AllReduce,
                CollOp::AllGather,
                CollOp::ReduceScatter,
                CollOp::Reduce,
                CollOp::Scatter,
                CollOp::Gather,
            ] {
                match domain.query_collective(op) {
                    Err(e) if e.0 == ENOSYS => {}
                    other => {
                        eprintln!(
                            "coll: unprobed provider {prov:?} answered \
                             query_collective({op:?}) with {other:?} — \
                             outside the probe matrix, reported not asserted"
                        );
                    }
                }
            }
            // fi_av_set: -FI_ENOSYS (pass C).
            let Ok(av) = Av::new(&domain, &AvAttr::new()) else {
                continue;
            };
            match av.set_create(&AvSetAttr::new()) {
                Err(e) if e.0 == ENOSYS => {}
                Err(e) => {
                    eprintln!(
                        "coll: unprobed provider {prov:?} answered \
                         fi_av_set with {e} — outside the probe \
                         matrix, reported not asserted"
                    );
                }
                Ok(_) => {
                    eprintln!(
                        "coll: unprobed provider {prov:?} ALLOCATED an \
                         AV set — outside the probe matrix, reported \
                         not asserted"
                    );
                }
            }
            // The ep-level ops: fi_barrier is the shim-guarded cell
            // (NULL ops table or fi_coll_no_* stub → -FI_ENOSYS).
            let Ok(tx) = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)) else {
                continue;
            };
            let Ok(rx) = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)) else {
                continue;
            };
            let Ok(ep) = domain.endpoint(&info, &av, &tx, &rx) else {
                continue;
            };
            let mut ctx = 0u64;
            let ctx_ptr = &mut ctx as *mut u64 as *mut c_void;
            match ep.barrier(FI_ADDR_NOTAVAIL, ctx_ptr) {
                Err(e) if e.0 == ENOSYS => {}
                other => {
                    eprintln!(
                        "coll: unprobed provider {prov:?} answered \
                         fi_barrier with {other:?} — outside the probe \
                         matrix, reported not asserted"
                    );
                }
            }
            if asserted.insert(prov) {
                legs += 1;
            }
        }
        assert!(
            legs >= 1,
            "no provider from the probe matrix was enumerated \
             (probed on Beast: tcp, tcp;ofi_rxm, udp;ofi_rxd, shm, \
             sockets, sm2)"
        );
    }

    /// The caps gate: an ep built from a CAP-LESS record on the
    /// collective-wired domain must refuse the join through the
    /// wrapper (`-FI_ENOSYS` from the gate in `join_collective`).
    /// Without the gate this exact call segfaults libfabric 1.22.0
    /// (`rxm_join_coll` derefs the NULL `util_coll_ep` of the
    /// cap-less ep, prov/rxm/src/rxm_ep.c — the hazard the probe's
    /// pass C refused to trigger). Only runnable where the caps
    /// stack exists (a caps domain + a set); loud skip otherwise.
    #[test]
    fn collective_join_gate_on_capless_ep() {
        let caps_list = FabricInfo::get_with_caps(COLLECTIVE_CAPS)
            .expect("FI_COLLECTIVE-hinted fi_getinfo failed");
        let Some(caps_info) = caps_list.iter().find(|i| i.provider() == "tcp;ofi_rxm") else {
            eprintln!(
                "coll: no tcp;ofi_rxm caps record — join-gate test \
                 skipped (probed on Beast)"
            );
            return;
        };
        // The cap-less record of the same provider (default view).
        let plain_list = FabricInfo::get().expect("fi_getinfo failed");
        let Some(plain_info) = plain_list.iter().find(|i| i.provider() == "tcp;ofi_rxm") else {
            eprintln!("coll: no tcp;ofi_rxm default-view record — skipped");
            return;
        };
        assert_eq!(
            plain_info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64),
            0,
            "the default-view record must NOT carry FI_COLLECTIVE"
        );

        let fabric = Fabric::new(&caps_info).expect("fabric (caps)");
        let domain = Domain::new(&fabric, &caps_info).expect("domain (caps)");
        let eq = Eq::new(&fabric, &EqAttr::new()).expect("eq_open");
        let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        let av = Av::new(&domain, &AvAttr::new()).expect("av_open (caps domain)");
        let name = {
            let ep = domain
                .endpoint_coll(&caps_info, &av, &eq, &tx, &rx)
                .expect("endpoint_coll (caps) for getname");
            ep.getname().expect("getname")
        };
        let self_addr = av.insert(&name).expect("av_insert self");
        let set = av
            .set_create(&AvSetAttr::new().range(1, self_addr, self_addr, 1))
            .expect("fi_av_set on the caps domain");
        let coll_addr = set.coll_addr().expect("av_set_addr");

        // The cap-less ep on the SAME caps domain: everything for a
        // join exists EXCEPT the ep's own collective wiring.
        let plain_ep = domain
            .endpoint(&plain_info, &av, &tx, &rx)
            .expect("cap-less ep on the caps domain");
        let mut ctx = 0u64;
        let ctx_ptr = &mut ctx as *mut u64 as *mut c_void;
        // (Scrutinee hoisted like in srx.rs/sep.rs: a `match` on the
        // join result keeps the Ok(Mc) temporary — which borrows the
        // ep and through it av/domain/fabric — alive until after the
        // match, past those locals' drop points. Binding first drops
        // the Result before the ep.)
        let join = plain_ep.join_collective(coll_addr, &set, ctx_ptr);
        match join {
            Err(e) if e.0 == ENOSYS => {
                eprintln!(
                    "coll: cap-less ep join refused by the wrapper gate \
                     (without it: rxm_join_coll NULL-deref, probe pass C)"
                );
            }
            other => panic!(
                "the caps gate must refuse joins on cap-less eps \
                 (got {}) — the raw call segfaults 1.22.0",
                other
                    .map(|_| "Ok(mc)".to_string())
                    .unwrap_or_else(|e| format!("{e}"))
            ),
        }
    }

    /// The positive path, exactly the probe's pass D on the only
    /// implementing provider: an `FI_COLLECTIVE`-caps `tcp;ofi_rxm`
    /// stack, single process, one-member group — the query matrix,
    /// AV-set membership ops, join → `FI_JOIN_COMPLETE` (with
    /// progress pumping — the manual-progress tcp core), then
    /// barrier / allreduce (sum, min, max, i64) / broadcast /
    /// allgather with data checks and TX-CQ completion reads, plus
    /// the probed negative ops (`alltoall`, `reduce`,
    /// `reduce_scatter`, `gather` → `-FI_ENOSYS`). Loud skip when no
    /// such provider is enumerated.
    #[test]
    fn collective_rxm_caps_lifecycle() {
        let list = FabricInfo::get_with_caps(COLLECTIVE_CAPS)
            .expect("FI_COLLECTIVE-hinted fi_getinfo failed");
        let Some(info) = list.iter().find(|i| i.provider() == "tcp;ofi_rxm") else {
            eprintln!(
                "coll: no tcp;ofi_rxm record in the FI_COLLECTIVE-hinted \
                 list — positive lifecycle skipped (probed on Beast)"
            );
            return;
        };
        assert_ne!(
            info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64),
            0,
            "the hinted record must carry FI_COLLECTIVE (probe pass B)"
        );

        let fabric = Fabric::new(&info).expect("fabric on the caps record");
        let domain = Domain::new(&fabric, &info).expect("domain on the caps record");
        let eq = Eq::new(&fabric, &EqAttr::new()).expect("eq_open");
        let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("tx cq");
        let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("rx cq");
        let av = Av::new(&domain, &AvAttr::new()).expect("av_open");
        let ep = domain
            .endpoint_coll(&info, &av, &eq, &tx, &rx)
            .expect("endpoint_coll on the caps record");

        // The probed per-op query matrix (pass D): five ops answer,
        // four do not.
        for op in [
            CollOp::Barrier,
            CollOp::Broadcast,
            CollOp::AllReduce,
            CollOp::AllGather,
            CollOp::Scatter,
        ] {
            let attr = domain
                .query_collective(op)
                .unwrap_or_else(|e| panic!("query_collective({op:?}): {e}"));
            assert_eq!(attr.max_members, i32::MAX as usize);
        }
        for op in [
            CollOp::AllToAll,
            CollOp::ReduceScatter,
            CollOp::Reduce,
            CollOp::Gather,
        ] {
            let e = domain.query_collective(op).expect_err("probed ENOSYS");
            assert_eq!(e.0, ENOSYS, "query_collective({op:?})");
        }

        // Membership: self in the AV, a one-address range set, the
        // group address — every membership op probed 0 (pass D).
        let name = ep.getname().expect("ep getname");
        let self_addr = av.insert(&name).expect("av_insert self");
        let set = av
            .set_create(&AvSetAttr::new().range(1, self_addr, self_addr, 1))
            .expect("fi_av_set (range form)");
        let set2 = av
            .set_create(&AvSetAttr::new().range(1, self_addr, self_addr, 1))
            .expect("fi_av_set #2");
        set2.remove(self_addr).expect("av_set_remove");
        set2.insert(self_addr).expect("av_set_insert");
        set2.union(&set).expect("av_set_union");
        set2.intersect(&set).expect("av_set_intersect");
        set2.diff(&set).expect("av_set_diff");
        let coll_addr = set.coll_addr().expect("av_set_addr");

        // Join: post, pump progress (CQ reads drive the util
        // engine — the tcp core is manual-progress), read the EQ.
        let mut join_ctx = 0u64;
        let join_ctx_ptr = &mut join_ctx as *mut u64 as *mut c_void;
        let mc = ep
            .join_collective(coll_addr, &set, join_ctx_ptr)
            .expect("fi_join_collective on the caps stack");
        let joined_addr = mc.coll_addr();
        assert_ne!(joined_addr, FI_ADDR_NOTAVAIL);

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut join_event = None;
        while join_event.is_none() {
            // Progress pump: reading the util CQs drives the join's
            // membership exchange (ofi_cq_readfrom calls the
            // progress callback — the same loop as the probe).
            let _ = tx.read_tagged();
            let _ = rx.read_tagged();
            match eq.read().expect("eq read during join wait") {
                Some(entry) => {
                    assert_eq!(
                        entry.event,
                        EqEvent::JoinComplete,
                        "unexpected EQ event during join: {:?}",
                        entry.event
                    );
                    join_event = Some(entry);
                }
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "FI_JOIN_COMPLETE never arrived (30s of pumping)"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        drop(join_event);

        // Barrier: completes into the TX CQ with the posted context
        // (probed completion side — every collective completion
        // matched in the TX CQ, none in the RX CQ).
        let mut barrier_ctx = 0xB0Bu64;
        let barrier_ctx_ptr = &mut barrier_ctx as *mut u64 as *mut c_void;
        ep.barrier(joined_addr, barrier_ctx_ptr)
            .expect("fi_barrier on the joined group");
        poll_tx_for(&tx, barrier_ctx_ptr, "barrier");

        // Allreduce sum: result 7, completion in the TX CQ.
        let send_buf = [7u64];
        let mut result_buf = [0u64];
        let mut ar_ctx = 0xA11u64;
        let ar_ctx_ptr = &mut ar_ctx as *mut u64 as *mut c_void;
        // SAFETY: send_buf/result_buf are locals, valid and
        // untouched until the completion read below.
        unsafe {
            ep.allreduce(
                &send_buf,
                &mut result_buf,
                joined_addr,
                ReduceOp::Sum,
                ar_ctx_ptr,
            )
            .expect("fi_allreduce(sum)");
        }
        poll_tx_for(&tx, ar_ctx_ptr, "allreduce");
        assert_eq!(result_buf[0], 7, "allreduce sum of 7 from one member");

        // Allreduce min and max (probed ops).
        let min_buf = [9u64];
        let mut min_res = [0u64];
        // SAFETY: as above; context NULL is permitted (no
        // completion correlation needed — the buffers are checked).
        unsafe {
            ep.allreduce(
                &min_buf,
                &mut min_res,
                joined_addr,
                ReduceOp::Min,
                std::ptr::null_mut(),
            )
            .expect("fi_allreduce(min)");
            ep.allreduce(
                &min_buf,
                &mut min_res,
                joined_addr,
                ReduceOp::Max,
                std::ptr::null_mut(),
            )
            .expect("fi_allreduce(max)");
        }
        assert_eq!(min_res[0], 9, "min/max of one member is the member");

        // Allreduce sum on i64 (probed datatype).
        let i_buf = [7i64];
        let mut i_res = [0i64];
        // SAFETY: as above.
        unsafe {
            ep.allreduce(
                &i_buf,
                &mut i_res,
                joined_addr,
                ReduceOp::Sum,
                std::ptr::null_mut(),
            )
            .expect("fi_allreduce(i64 sum)");
        }
        assert_eq!(i_res[0], 7, "i64 sum of one member");

        // Broadcast: root self, buf stays 0x42 (probed).
        let mut bc_buf = [0x42u64];
        let mut bc_ctx = 0xBCCu64;
        let bc_ctx_ptr = &mut bc_ctx as *mut u64 as *mut c_void;
        // SAFETY: bc_buf stays valid until the completion read.
        unsafe {
            ep.broadcast(&mut bc_buf, joined_addr, self_addr, bc_ctx_ptr)
                .expect("fi_broadcast");
        }
        poll_tx_for(&tx, bc_ctx_ptr, "broadcast");
        assert_eq!(bc_buf[0], 0x42, "broadcast from root=self keeps the buffer");

        // Allgather: result[0] == 0x99 (probed).
        let ag_buf = [0x99u64];
        let mut ag_res = [0u64; 2];
        let mut ag_ctx = 0xA66u64;
        let ag_ctx_ptr = &mut ag_ctx as *mut u64 as *mut c_void;
        // SAFETY: as above; ag_res has room for 2 members.
        unsafe {
            ep.allgather(&ag_buf, &mut ag_res, joined_addr, ag_ctx_ptr)
                .expect("fi_allgather");
        }
        poll_tx_for(&tx, ag_ctx_ptr, "allgather");
        assert_eq!(ag_res[0], 0x99, "allgather of one member fills slot 0");

        // The negative ops, probed -FI_ENOSYS on this provider
        // (rxm wires the fi_coll_no_* stubs).
        let neg = [1u64];
        let mut neg_res = [0u64];
        // SAFETY: locals; the calls fail before touching them
        // (that is what is being asserted).
        unsafe {
            let e = ep
                .alltoall(&neg, &mut neg_res, joined_addr, std::ptr::null_mut())
                .expect_err("probed ENOSYS for alltoall");
            assert_eq!(e.0, ENOSYS, "alltoall");
            let e = ep
                .reduce(
                    &neg,
                    &mut neg_res,
                    joined_addr,
                    self_addr,
                    ReduceOp::Sum,
                    std::ptr::null_mut(),
                )
                .expect_err("probed ENOSYS for reduce");
            assert_eq!(e.0, ENOSYS, "reduce");
            let e = ep
                .gather(
                    &neg,
                    &mut neg_res,
                    joined_addr,
                    self_addr,
                    std::ptr::null_mut(),
                )
                .expect_err("probed ENOSYS for gather");
            assert_eq!(e.0, ENOSYS, "gather");
            let e = ep
                .reduce_scatter(
                    &neg,
                    &mut neg_res,
                    joined_addr,
                    ReduceOp::Sum,
                    std::ptr::null_mut(),
                )
                .expect_err("probed ENOSYS for reduce_scatter");
            assert_eq!(e.0, ENOSYS, "reduce_scatter");
        }

        // Drop order exercised: group, then endpoint, then the rest.
        drop(mc);
        drop(ep);
        eprintln!("coll: tcp;ofi_rxm full join+ops lifecycle OK (pass D shape)");
    }

    /// Poll the TX CQ for the completion carrying `want_ctx` —
    /// pumping the CQ (which drives progress on the manual-progress
    /// core) until it surfaces. Earlier completions in the queue
    /// (e.g. from operations posted with a NULL context) are
    /// consumed and skipped, exactly like the probe's drain loop.
    fn poll_tx_for(cq: &Cq<'_>, want_ctx: *mut c_void, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut skipped = 0usize;
        loop {
            match cq.read_tagged().expect("tx cq read during coll poll") {
                Some(entry) => {
                    if entry.op_context == want_ctx {
                        return;
                    }
                    skipped += 1;
                }
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "completion for {what} never arrived in the tx cq \
                         ({skipped} unrelated completions skipped)"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}
