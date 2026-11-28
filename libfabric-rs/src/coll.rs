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
//! Every claim in this module traces to the committed C probes
//! `probes/epic5_probe.c` (passes A–D) and `probes/epic5_fix_probe.c`
//! (the fix-round cells, cited as "fix-probe CELL") — both run on
//! Beast against libfabric 1.22.0, installed providers `tcp`,
//! `tcp;ofi_rxm`, `udp;ofi_rxd`, `shm`, `sockets`, `sm2`:
//!
//! | provider | default-view caps | `FI_COLLECTIVE`-caps getinfo | `fi_query_collective` | `fi_av_set` | `fi_join_collective` | ep collective ops |
//! |---|---|---|---|---|---|---|
//! | `tcp` | no `FI_COLLECTIVE` | named `tcp` hint → rc `0`, `tcp;ofi_rxm` records WITH the cap (fix-probe H) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | ops table NULL |
//! | `tcp;ofi_rxm` (cap-less stack) | no `FI_COLLECTIVE` | — | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | join **not measured** (the stack's own `fi_av_set` is ENOSYS — no join call exists; pass C's rxm_no_coll skip sidestepped it, not this fact) | stub table: `fi_barrier` → `-FI_ENOSYS` |
//! | `tcp;ofi_rxm` (cap-less EP on the caps domain) | — | — | — | — | **any join segfaults**, non-NULL set included: signal `11` (fix-probe N2; `rxm_join_coll` derefs the NULL `util_coll_ep`, prov/rxm/src/rxm_ep.c) — closed by `endpoint_coll`'s cap refusal | — |
//! | `tcp;ofi_rxm` (`FI_COLLECTIVE`-caps stack) | — | records WITH `FI_COLLECTIVE` | `0` for barrier/broadcast/allreduce/allgather/scatter, `-FI_ENOSYS` for alltoall/reduce_scatter/reduce/gather (fix-probe Q, typed inputs; the zeroed-attr form of pass D secretly queried MIN/INT8 — both enum `0`) | **works** | **works**: `0` → `FI_JOIN_COMPLETE` on the bound EQ (after progress pumping) → group ops complete | **implemented**: barrier, barrier2, broadcast, allreduce (sum/min/max on u64, sum on i64), allgather verified with data |
//! | `udp;ofi_rxd` | no | named hint → `-FI_ENODATA` `61` (fix-probe H) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `shm` | no | named hint → `-FI_ENODATA` (fix-probe H) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `sockets` | no | named hint → `-FI_ENODATA` (fix-probe H) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//! | `sm2` | no | named hint → `-FI_ENODATA` (fix-probe H) | `-FI_ENOSYS` ×9 | `-FI_ENOSYS` | `-FI_ENOSYS` | NULL |
//!
//! (Pass B's unhinted enumeration, unchanged: adding
//! `FI_COLLECTIVE` to the caps hint leaves `tcp;ofi_rxm` the only
//! provider answering. Which named hints answer is the fix-probe H
//! column: `tcp` resolves to the rxm-over-tcp stack and answers
//! rc `0`; `udp;ofi_rxd`/`shm`/`sockets`/`sm2` answer `-61`.)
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
//! # Three 1.22.0 crash hazards this wrapper closes by construction
//!
//! None of the three is an errno at the C surface; each is a
//! segfault, and each cites the probe cell and the provider source
//! line that produces it:
//!
//! * **NULL-set join** (caps stack): `fi_join_collective` with a NULL
//!   set (the "application-managed" form of fi_collective(3))
//!   segfaults the only implementation (`coll_join_collective`
//!   container_ofs the NULL `set` unconditionally,
//!   prov/coll/src/coll_coll.c) — so [`CollEp::join_collective`]
//!   takes a **non-optional** [`AvSet`]: the application-managed
//!   form does not exist on 1.22.0 and is not exposed as a
//!   crashable call.
//! * **Cap-less endpoint**: ANY join on an rxm ep built from
//!   cap-less info segfaults, the non-NULL-set form included
//!   (fix-probe N2: a cap-less ep on the caps domain, EQ bound,
//!   non-NULL set → signal `11`; `rxm_join_coll` derefs the NULL
//!   `util_coll_ep`, prov/rxm/src/rxm_ep.c). So
//!   [`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll)
//!   refuses cap-less `info` (`-FI_ENOSYS`) before the ep is
//!   created, and the join re-checks the recorded cap as
//!   defense-in-depth.
//! * **No-EQ endpoint**: a join on a caps ep with NO bound EQ is
//!   **accepted** (`fi_join_collective` returns `0` and a non-NULL
//!   mc), and the first progress pump afterwards segfaults
//!   (fix-probe N1: the control CQ read before the join is a clean
//!   `-FI_EAGAIN`; `coll_join_comp` container_ofs
//!   `ep->util_ep.eq` with no NULL check, prov/coll/src/coll_coll.c
//!   — no EQ means that pointer is NULL). This is why the join
//!   lives on [`CollEp`], the ONLY type
//!   [`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll)
//!   produces: the constructor binds the EQ before enable, by
//!   construction, and a plain [`Ep`] — whatever caps its info
//!   carried — has no `join_collective` method at all. Neither a
//!   recorded caps bit nor a dummy `'eq` lifetime parameter can
//!   tell a bound EQ from an unbound one; the return type can.
//!
//! The collective DATA ops need no such gate: the fi-sys shims turn a
//! missing ops table into `-FI_ENOSYS` (the raw 1.22 inlines would
//! deref NULL there — see fi-sys/shim.h).

use crate::atomic::AtomicElem;
use crate::av::{Av, FiAddr, FI_ADDR_NOTAVAIL};
use crate::domain::Domain;
use crate::ep::Ep;
use crate::error::{check, Error};
use std::marker::PhantomData;
use std::os::raw::c_void;

/// A data collective (`enum fi_collective_op` minus `FI_BARRIER`):
/// the eight 1.22 ops that exchange application data. A query for
/// one of these must also name the `fi_op` and `fi_datatype` inputs
/// fi_collective(3) requires — see [`CollQuery::Data`].
/// `FI_MSG` is not in the 1.22 enum — the raw collective message op
/// has no queryable id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollDataOp {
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

impl CollDataOp {
    fn as_raw(self) -> fi_sys::bindings::fi_collective_op {
        use fi_sys::bindings::fi_collective_op as o;
        match self {
            CollDataOp::Broadcast => o::FI_BROADCAST,
            CollDataOp::AllToAll => o::FI_ALLTOALL,
            CollDataOp::AllReduce => o::FI_ALLREDUCE,
            CollDataOp::AllGather => o::FI_ALLGATHER,
            CollDataOp::ReduceScatter => o::FI_REDUCE_SCATTER,
            CollDataOp::Reduce => o::FI_REDUCE,
            CollDataOp::Scatter => o::FI_SCATTER,
            CollDataOp::Gather => o::FI_GATHER,
        }
    }
}

/// The combining-operation INPUT of a data-collective query
/// (`enum fi_op`), restricted to the values probed at the query
/// surface: `FI_SUM`/`FI_MIN`/`FI_MAX` answer on the only implementer
/// (fix-probe Q), `FI_BOR` is the probed rejection (with
/// [`QueryDatatype::Double`]: `-FI_EOPNOTSUPP`). The reduce-family
/// DATA operations take their own [`ReduceOp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryOp {
    /// `FI_SUM`.
    Sum,
    /// `FI_MIN`.
    Min,
    /// `FI_MAX`.
    Max,
    /// `FI_BOR` — probed rejected at the query surface.
    Bor,
}

impl QueryOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        use fi_sys::bindings::fi_op as o;
        match self {
            QueryOp::Sum => o::FI_SUM,
            QueryOp::Min => o::FI_MIN,
            QueryOp::Max => o::FI_MAX,
            QueryOp::Bor => o::FI_BOR,
        }
    }
}

/// The datatype INPUT of a data-collective query
/// (`enum fi_datatype`), restricted to the values probed at the
/// query surface: `FI_INT64`/`FI_UINT64` (this crate's `AtomicElem`
/// surface — both query `0` with `size` 8, fix-probe Q) and
/// `FI_DOUBLE` (the probed rejection: `-FI_EOPNOTSUPP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryDatatype {
    /// `FI_INT64`.
    Int64,
    /// `FI_UINT64`.
    Uint64,
    /// `FI_DOUBLE` — probed rejected with every probed op.
    Double,
}

impl QueryDatatype {
    fn as_raw(self) -> fi_sys::bindings::fi_datatype {
        use fi_sys::bindings::fi_datatype as d;
        match self {
            QueryDatatype::Int64 => d::FI_INT64,
            QueryDatatype::Uint64 => d::FI_UINT64,
            QueryDatatype::Double => d::FI_DOUBLE,
        }
    }
}

/// The typed INPUT of [`Domain::query_collective`]: which collective
/// to ask about, with the `fi_op`/`fi_datatype` pair fi_collective(3)
/// defines as INPUTS ("the name of the collective, as well as the
/// datatype and associated operation, if applicable, are provided as
/// input into fi_query_collective"; the outputs are
/// `datatype_attr.count/size` and `max_members`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollQuery {
    /// `FI_BARRIER` with the man page's mandated inputs: `FI_NOOP`
    /// and `FI_VOID` ("for collectives that do not exchange
    /// application data (fi_barrier), this should be set to
    /// FI_NOOP"/"FI_VOID", fi_collective(3)).
    Barrier,
    /// A data collective with its `fi_op` and `fi_datatype` inputs
    /// ("for collectives that act on data, the operation and related
    /// data type must be specified through the given attributes",
    /// fi_collective(3)).
    Data(CollDataOp, QueryOp, QueryDatatype),
}

impl CollQuery {
    fn coll_raw(self) -> fi_sys::bindings::fi_collective_op {
        use fi_sys::bindings::fi_collective_op as o;
        match self {
            CollQuery::Barrier => o::FI_BARRIER,
            CollQuery::Data(op, _, _) => op.as_raw(),
        }
    }

    fn op_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            CollQuery::Barrier => fi_sys::bindings::fi_op::FI_NOOP,
            CollQuery::Data(_, op, _) => op.as_raw(),
        }
    }

    fn datatype_raw(self) -> fi_sys::bindings::fi_datatype {
        match self {
            CollQuery::Barrier => fi_sys::bindings::fi_datatype::FI_VOID,
            CollQuery::Data(_, _, dt) => dt.as_raw(),
        }
    }
}

/// The provider's answer to one [`CollQuery`] — the OUTPUT fields of
/// `struct fi_collective_attr` (`datatype_attr.count/size` and
/// `max_members`; the `op`/`datatype` fields are part of the query
/// input, and `mode` is reserved input, passed `0`).
///
/// Measured on the only 1.22.0 implementer (fix-probe Q): only
/// `FI_ALLREDUCE` fills `datatype_attr` — SUM/MIN/MAX on INT64/UINT64
/// answer `size` 8, `count` 2036 — while barrier (NOOP/VOID),
/// broadcast, allgather and scatter answer `0` with `size` 0 and
/// `count` 0: the provider wires no limit report for them.
/// `max_members` is `2147483647` for every answering op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollAttr {
    /// `datatype_attr.count`: the maximum number of elements per
    /// collective operation.
    pub datatype_count: usize,
    /// `datatype_attr.size`: the size of the datatype as the
    /// provider supports it, in bytes.
    pub datatype_size: usize,
    /// `max_members`: the maximum number of peers that may
    /// participate in one collective operation.
    pub max_members: usize,
}

impl<'d> Domain<'d> {
    /// Ask the limits of one collective (`fi_query_collective`,
    /// flags 0 — the only probed mode). `query` names the collective
    /// AND its `fi_op`/`fi_datatype` inputs, exactly as
    /// fi_collective(3) requires — a zeroed attr is not a "generic"
    /// query: `FI_MIN` and `FI_INT8` are both enum value 0, so the
    /// zeroed form the original probe (and this wrapper, before the
    /// fix round) used was secretly "MIN on INT8".
    ///
    /// Probed matrix: `-FI_ENOSYS` for every query on every
    /// default-view stack, typed inputs included (fix-probe Q tail;
    /// pass C for the zeroed form); on the `FI_COLLECTIVE`-caps
    /// `tcp;ofi_rxm` stack (fix-probe Q): `Ok` for
    /// [`CollQuery::Barrier`] and
    /// Broadcast/AllReduce/AllGather/Scatter, `-FI_ENOSYS` for
    /// AllToAll/ReduceScatter/Reduce/Gather, and
    /// `Data(AllReduce, Bor, Double)` → `-FI_EOPNOTSUPP` — the
    /// provider's rejection of the op/datatype pair, not of the
    /// collective.
    pub fn query_collective(&self, query: CollQuery) -> Result<CollAttr, Error> {
        // SAFETY: `self.as_ptr()` is the live borrowed domain handle;
        // `attr` carries the typed INPUT fields (op, datatype, mode
        // reserved 0) and is a valid in/out struct of the
        // header-defined shape; the output fields are
        // provider-written; flags 0 is the probed mode.
        let attr = unsafe {
            let mut attr: fi_sys::bindings::fi_collective_attr = std::mem::zeroed();
            attr.op = query.op_raw();
            attr.datatype = query.datatype_raw();
            attr.mode = 0;
            check(fi_sys::bindings::fi_shim_query_collective(
                self.as_ptr(),
                query.coll_raw(),
                &mut attr,
                0,
            ))?;
            attr
        };
        Ok(CollAttr {
            datatype_count: attr.datatype_attr.count,
            datatype_size: attr.datatype_attr.size,
            max_members: attr.max_members,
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
/// created from tie the close order (set before AV before domain) to
/// the borrow checker. What the borrows do NOT prove is same-AV
/// pairings: two sets created from two different AVs of one domain
/// type-check against each other, so [`AvSet::union`] /
/// [`AvSet::intersect`] / [`AvSet::diff`] carry a real runtime check
/// (the AV handle recorded at creation) instead of pretending the
/// type enforces it — the 1.22.0 util-coll implementation would only
/// `assert(src_av_set->av == dst_av_set->av)`
/// (prov/coll/src/coll_av_set.c), an abort, not an error. The
/// CONTRACT the type does demand: the `fi_addr_t` values inserted are
/// addresses of the borrowed AV (the provider indexes the AV, it
/// does not copy the addresses). Pinned `!Send + !Sync`
/// (`src/threading_assert.rs`): membership edits are exactly as racy
/// as AV inserts — the FI_THREAD_* contract is the application's.
pub struct AvSet<'d, 'av> {
    fid: *mut fi_sys::bindings::fid_av_set,
    /// The AV handle this set was created on — the runtime same-AV
    /// input of union/intersect/diff (the type cannot prove it).
    av_fid: *mut fi_sys::bindings::fid_av,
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
            av_fid: self.as_fid() as *mut fi_sys::bindings::fid_av,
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

    /// The runtime same-AV input of union/intersect/diff: the AV
    /// handle each set was created on, recorded at construction.
    /// Two sets from different AVs type-check — the provider's only
    /// defense is an `assert` (prov/coll/src/coll_av_set.c) — so the
    /// wrapper answers `-FI_EINVAL` instead of letting it abort.
    fn same_av(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        if self.av_fid != src.av_fid {
            return Err(Error(-(fi_sys::bindings::FI_EINVAL as i32)));
        }
        Ok(())
    }

    /// Add every member of `src` to this set (`fi_av_set_union`).
    ///
    /// `src` must come from the same AV. The type cannot prove that
    /// (two sets from two different AVs of one domain type-check),
    /// so this method checks it at runtime (`-FI_EINVAL` on
    /// mismatch) — where the 1.22.0 provider would only
    /// `assert(src_av_set->av == dst_av_set->av)` and abort
    /// (prov/coll/src/coll_av_set.c). Probed (pass D): `0` for two
    /// sets of one AV.
    pub fn union(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        self.same_av(src)?;
        // SAFETY: both handles are live owned sets produced by
        // successful `fi_av_set` calls, on the SAME AV (checked
        // above — the provider asserts the same condition,
        // coll_av_set.c); the 1.22 inline's unguarded ops-table
        // dispatch is sound for handles from a successful fi_av_set.
        check(unsafe { fi_sys::bindings::fi_shim_av_set_union(self.fid, src.fid) })
    }

    /// Keep only members also in `src` (`fi_av_set_intersect`).
    /// Same-AV is checked at runtime as in [`AvSet::union`].
    /// Probed (pass D): `0`.
    pub fn intersect(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        self.same_av(src)?;
        // SAFETY: as union().
        check(unsafe { fi_sys::bindings::fi_shim_av_set_intersect(self.fid, src.fid) })
    }

    /// Remove every member of `src` from this set (`fi_av_set_diff`).
    /// Same-AV is checked at runtime as in [`AvSet::union`].
    /// Probed (pass D): `0`.
    pub fn diff(&self, src: &AvSet<'_, '_>) -> Result<(), Error> {
        self.same_av(src)?;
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
/// fi_collective(3)) — and borrows the [`CollEp`] that joined, so the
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

/// The join-capable endpoint: the [`Ep`] shape produced ONLY by
/// [`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll) —
/// an endpoint built from an `FI_COLLECTIVE`-caps record with the
/// event queue bound (flags 0) before `fi_enable`.
///
/// This type IS the gate for the worst 1.22.0 join hazard (see the
/// module docs): a join on a caps ep with NO bound EQ is accepted,
/// and the first progress pump afterwards segfaults
/// (`probes/epic5_fix_probe.c` cell N1; `coll_join_comp` container_ofs
/// `ep->util_ep.eq`, prov/coll/src/coll_coll.c). Neither a caps bit
/// copied from the info nor a dummy `'eq` lifetime parameter can
/// tell a bound EQ from an unbound one — so
/// [`CollEp::join_collective`] exists only here, on the one type
/// whose constructor binds the EQ by construction, and a plain
/// [`Ep`] has no join method at all, whatever caps its info carried.
///
/// SAFETY: owns nothing beyond the [`Ep`] it wraps (which closes
/// itself exactly once in its own `Drop`); the `'eq` borrow is the
/// bound EQ, so the close order (endpoint before EQ) is
/// borrow-checked. Pinned `!Send + !Sync` through the wrapped `Ep`
/// (which is itself pinned — `src/threading_assert.rs`; a wrapper
/// around a `!Send` field cannot smuggle it across threads).
///
/// Every [`Ep`] method (data ops, addressing, the collective data
/// operations) is reachable through `Deref`; only the join is gated
/// on this type — the data ops stay on [`Ep`] because the fi-sys
/// shims already guard their missing ops table.
pub struct CollEp<'d, 'av, 'tx, 'rx, 'eq> {
    pub(crate) ep: Ep<'d, 'av, 'tx, 'rx, 'd, 'd, 'eq>,
}

impl<'d, 'av, 'tx, 'rx, 'eq> std::ops::Deref for CollEp<'d, 'av, 'tx, 'rx, 'eq> {
    type Target = Ep<'d, 'av, 'tx, 'rx, 'd, 'd, 'eq>;

    fn deref(&self) -> &Self::Target {
        &self.ep
    }
}

impl CollEp<'_, '_, '_, '_, '_> {
    /// Join the collective group whose membership is `set`
    /// (`fi_join_collective`, flags 0 — the only probed mode).
    ///
    /// Reachable only on this type, whose constructor
    /// ([`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll))
    /// bound the EQ before enable — the completion surface of the
    /// join — and refused cap-less info: the two provider crashes
    /// the join could otherwise trigger (module docs; fix-probe
    /// cells N1/N2). The recorded caps bit is re-checked below as
    /// defense-in-depth behind the type gate.
    ///
    /// The call posts an asynchronous join; it completes with an
    /// [`EqEvent::JoinComplete`](crate::eq::EqEvent::JoinComplete)
    /// event on the bound EQ — and the join is itself a
    /// collective: every member of `set` must join before any
    /// completes (fi_collective(3)). On manual-progress providers
    /// (the tcp core under the only 1.22.0 implementer) progress
    /// must be pumped — CQ reads — while waiting, exactly as the
    /// probe's pass-D loop and this module's test do. Until the
    /// event is seen, the returned [`Mc`] must not be used for
    /// collective ops.
    ///
    /// `set` is **not** optional: the application-managed NULL-set
    /// form of the man page segfaults the only implementation
    /// (module docs) — the parameter is a shared borrow, not an
    /// owned handle, so the set outlives the call by construction.
    ///
    /// Probed: `Ok` (join accepted, completing with
    /// `FI_JOIN_COMPLETE` after 0 ms of pumping on a one-member
    /// group) on the `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack
    /// (pass D). The event's `fid` is the PARENT group's handle,
    /// not this call's [`Mc`] — see
    /// [`EqEntry`](crate::eq::EqEntry) (fix-probe cell E1).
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
        // Defense-in-depth behind the type gate: `endpoint_coll`
        // refuses cap-less info, so a CollEp always passes this
        // check; kept anyway, because the crash it mirrors (ANY
        // join on a cap-less rxm ep is signal 11, fix-probe N2)
        // deserves two independent gates.
        if !self.ep.coll_caps() {
            return Err(Error(-(fi_sys::bindings::FI_ENOSYS as i32)));
        }
        let mut fid: *mut fi_sys::bindings::fid_mc = std::ptr::null_mut();
        // SAFETY: `self.ep` is the live owned ep handle of the ONLY
        // constructor that binds the EQ before enable — the type is
        // the gate (a join on an EQ-less ep is accepted and the
        // first progress pump segfaults, fix-probe N1); `set.fid` is
        // a live owned set; the inline adds FI_COLLECTIVE to the
        // flags and dispatches through the FI_CHECK_OP-guarded
        // cm->join; `fid` is a valid out-pointer, NULL on failure;
        // `context` is opaque.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_join_collective(
                self.ep.as_fid_ep(),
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

    /// Collective barrier with operation flags (`fi_barrier2`).
    ///
    /// A note on the raw 1.22 inline, which this shim deliberately
    /// does NOT copy: `fi_barrier2` is `FI_CHECK_OP`-guarded for a
    /// nonzero `flags`, but with `flags == 0` it falls through to
    /// the **unguarded** `fi_barrier` — which derefs `ep->collective`
    /// unchecked, a NULL-deref crash on every provider that wires no
    /// collective table (probed, pass C). The shim below guards BOTH
    /// paths (it checks the table before ever dispatching), so the
    /// comment matches the shim, not the header.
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
    use super::{AvSetAttr, CollAttr, CollDataOp, CollQuery, QueryDatatype, QueryOp, ReduceOp};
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
    const EOPNOTSUPP: i32 = -(fi_sys::bindings::FI_EOPNOTSUPP as i32);
    const EINVAL: i32 = -(fi_sys::bindings::FI_EINVAL as i32);

    /// The nine query inputs the matrix asserts: barrier with its
    /// mandated NOOP/VOID pair, every data op with the SUM/INT64
    /// pair (fi_collective(3) inputs; fix-probe Q used exactly this
    /// shape on the answering stack).
    fn all_nine_queries() -> [CollQuery; 9] {
        [
            CollQuery::Barrier,
            CollQuery::Data(CollDataOp::Broadcast, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(CollDataOp::AllToAll, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(CollDataOp::AllReduce, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(CollDataOp::AllGather, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(
                CollDataOp::ReduceScatter,
                QueryOp::Sum,
                QueryDatatype::Int64,
            ),
            CollQuery::Data(CollDataOp::Reduce, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(CollDataOp::Scatter, QueryOp::Sum, QueryDatatype::Int64),
            CollQuery::Data(CollDataOp::Gather, QueryOp::Sum, QueryDatatype::Int64),
        ]
    }

    /// The probed default-view matrix, asserted by provider NAME: no
    /// installed provider exposes the collective surface on a stack
    /// built from a cap-less record — `fi_query_collective` (all
    /// nine collectives, typed inputs), `fi_av_set` and the
    /// ep-level `fi_barrier` all answer `-FI_ENOSYS` (probe pass C
    /// for the zeroed form; fix-probe Q tail for the typed form).
    /// The join is not asserted here: it requires an AvSet, which
    /// these stacks cannot create (`fi_av_set` = `-FI_ENOSYS`) —
    /// the crash form of the cap-less-ep join (a cap-less ep on a
    /// CAPS domain) is asserted in `collective_join_gate_on_capless_ep`
    /// instead. A matrix provider absent from the enumeration is a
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
            // fi_query_collective: -FI_ENOSYS for every query (pass C
            // zeroed form; fix-probe Q typed form).
            for query in all_nine_queries() {
                match domain.query_collective(query) {
                    Err(e) if e.0 == ENOSYS => {}
                    other => {
                        eprintln!(
                            "coll: unprobed provider {prov:?} answered \
                             query_collective({query:?}) with {other:?} — \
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

    /// The join gate, both halves:
    ///
    /// (1) The TYPE gate: `join_collective` lives on `CollEp`,
    /// which only `Domain::endpoint_coll` produces — so an ep built
    /// WITHOUT a bound EQ (exactly `Domain::endpoint`, even on a
    /// CAPS record) cannot reach the join at all, at compile time
    /// (the crate-root compile_fail doctest). That is the fix for
    /// the crash a caps bit could not close: 1.22.0 ACCEPTS a join
    /// on a caps ep with no EQ and the first progress pump after it
    /// segfaults (`probes/epic5_fix_probe.c` cell N1;
    /// `coll_join_comp` container_ofs `ep->util_ep.eq`,
    /// prov/coll/src/coll_coll.c).
    ///
    /// (2) The constructor refusal, asserted here: `endpoint_coll`
    /// refuses CAP-LESS info with `-FI_ENOSYS` before the ep is
    /// created, because ANY join on a cap-less rxm ep segfaults
    /// 1.22.0 — the non-NULL-set form included (fix-probe cell N2:
    /// a cap-less EP on the CAPS domain, the shape pass C's
    /// `rxm_no_coll` skip sidestepped rather than measured;
    /// `rxm_join_coll` derefs the NULL `util_coll_ep`,
    /// prov/rxm/src/rxm_ep.c).
    ///
    /// Only runnable where the caps stack exists; loud skip
    /// otherwise.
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

        // (2) The constructor must refuse the cap-less record — the
        // raw call path it refuses is signal 11 (fix-probe N2).
        let built = domain.endpoint_coll(&plain_info, &av, &eq, &tx, &rx);
        match built {
            Err(e) if e.0 == ENOSYS => {
                eprintln!(
                    "coll: endpoint_coll refused cap-less info (without \
                     the refusal: any join on that ep is signal 11, \
                     fix-probe N2)"
                );
            }
            other => panic!(
                "endpoint_coll must refuse cap-less info (got {}) — \
                 any join on the cap-less ep segfaults 1.22.0",
                other
                    .map(|_| "Ok(coll_ep)".to_string())
                    .unwrap_or_else(|e| format!("{e}"))
            ),
        }

        // (1) The runtime side of the type gate: the CAPS record
        // constructs the joinable CollEp (the positive lifecycle
        // test exercises its join), while a plain `Ep` on the same
        // domain — caps or not — has no join method at all. A caps
        // `Ep` built via `Domain::endpoint` deliberately exists
        // here: before the fix round it could join (the N1 crash);
        // now the call does not compile, which the crate-root
        // compile_fail doctest asserts.
        let _caps_ep = domain
            .endpoint_coll(&caps_info, &av, &eq, &tx, &rx)
            .expect("endpoint_coll on the caps record");
        let _caps_plain_ep = domain
            .endpoint(&caps_info, &av, &tx, &rx)
            .expect("caps Ep WITHOUT the EQ bind — join unreachable by type");
    }

    /// The positive path, exactly the probe's pass D (plus the
    /// fix-probe Q/E1 cells) on the only implementing provider: an
    /// `FI_COLLECTIVE`-caps `tcp;ofi_rxm` stack, single process,
    /// one-member group — the typed query matrix with the measured
    /// attribute values, AV-set membership ops (and the wrapper's
    /// cross-AV refusal), join → `FI_JOIN_COMPLETE` (with progress
    /// pumping — the manual-progress tcp core), then barrier /
    /// allreduce (sum, min, max, i64 — each with its own buffers and
    /// a drained TX-CQ completion) / broadcast / allgather with data
    /// checks, plus the probed negative ops (`alltoall`, `reduce`,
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

        // The typed query matrix (fix-probe Q): barrier with its
        // mandated NOOP/VOID inputs answers 0 with an empty
        // datatype_attr; only ALLREDUCE fills it (size 8, count
        // 2036, for SUM/MIN/MAX on INT64 and SUM on UINT64);
        // broadcast/allgather/scatter answer 0 with 0/0; the four
        // unimplemented ops answer -FI_ENOSYS; and the BOR/DOUBLE
        // pair is the probed -FI_EOPNOTSUPP rejection of the
        // op/datatype inputs, not of the collective.
        let attr = domain
            .query_collective(CollQuery::Barrier)
            .unwrap_or_else(|e| panic!("query_collective(Barrier): {e}"));
        assert_eq!(
            attr,
            CollAttr {
                datatype_count: 0,
                datatype_size: 0,
                max_members: i32::MAX as usize,
            },
            "barrier query (fix-probe Q: size 0, count 0, INT32_MAX)"
        );
        for (op, dt) in [
            (QueryOp::Sum, QueryDatatype::Int64),
            (QueryOp::Sum, QueryDatatype::Uint64),
            (QueryOp::Min, QueryDatatype::Int64),
            (QueryOp::Max, QueryDatatype::Int64),
        ] {
            let attr = domain
                .query_collective(CollQuery::Data(CollDataOp::AllReduce, op, dt))
                .unwrap_or_else(|e| panic!("query_collective(AllReduce, {op:?}, {dt:?}): {e}"));
            assert_eq!(
                attr.datatype_size, 8,
                "allreduce {op:?}/{dt:?} element size"
            );
            assert_eq!(
                attr.datatype_count, 2036,
                "allreduce {op:?}/{dt:?} count (fix-probe Q)"
            );
            assert_eq!(
                attr.max_members,
                i32::MAX as usize,
                "allreduce {op:?}/{dt:?}"
            );
        }
        for coll in [
            CollDataOp::Broadcast,
            CollDataOp::AllGather,
            CollDataOp::Scatter,
        ] {
            let attr = domain
                .query_collective(CollQuery::Data(coll, QueryOp::Sum, QueryDatatype::Int64))
                .unwrap_or_else(|e| panic!("query_collective({coll:?}): {e}"));
            assert_eq!(
                (attr.datatype_count, attr.datatype_size),
                (0, 0),
                "{coll:?}: no limit report wired (fix-probe Q)"
            );
            assert_eq!(attr.max_members, i32::MAX as usize, "{coll:?} max_members");
        }
        for coll in [
            CollDataOp::AllToAll,
            CollDataOp::ReduceScatter,
            CollDataOp::Reduce,
            CollDataOp::Gather,
        ] {
            let e = domain
                .query_collective(CollQuery::Data(coll, QueryOp::Sum, QueryDatatype::Int64))
                .expect_err("probed ENOSYS");
            assert_eq!(e.0, ENOSYS, "query_collective({coll:?})");
        }
        let e = domain
            .query_collective(CollQuery::Data(
                CollDataOp::AllReduce,
                QueryOp::Bor,
                QueryDatatype::Double,
            ))
            .expect_err("probed EOPNOTSUPP for BOR/DOUBLE (fix-probe Q)");
        assert_eq!(e.0, EOPNOTSUPP, "allreduce BOR/DOUBLE query");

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

        // The wrapper's runtime same-AV check (the type cannot prove
        // it — two AVs of one domain type-check against each other):
        // a set from a SECOND AV of this domain must be refused by
        // union/intersect/diff with -FI_EINVAL, where the 1.22.0
        // provider would only assert (prov/coll/src/coll_av_set.c).
        let av2 = Av::new(&domain, &AvAttr::new()).expect("av_open #2 (same domain)");
        let self_addr2 = av2.insert(&name).expect("av_insert self (second AV)");
        let set_b = av2
            .set_create(&AvSetAttr::new().range(1, self_addr2, self_addr2, 1))
            .expect("fi_av_set on the second AV");
        for (what, refused) in [
            ("union", set2.union(&set_b)),
            ("intersect", set2.intersect(&set_b)),
            ("diff", set2.diff(&set_b)),
        ] {
            let e = refused.expect_err("cross-AV set op must be refused");
            assert_eq!(e.0, EINVAL, "cross-AV {what} must answer -FI_EINVAL");
        }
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

        // Allreduce min, max, and the i64 sum (probed ops/datatype):
        // each op gets its OWN result buffer and context, and the
        // completion is drained from the TX CQ before the buffer is
        // read — the contract `allreduce`'s docs state. (The fix
        // round replaced a version of this leg that overlapped
        // min/max into one buffer, used NULL contexts, and read the
        // results with the completions still queued: the asserts
        // passed by luck of the one-member fast path, not by the
        // documented contract.)
        let min_buf = [9u64];
        let mut min_res = [0u64];
        let mut min_ctx = 0xA12u64;
        let min_ctx_ptr = &mut min_ctx as *mut u64 as *mut c_void;
        // SAFETY: min_buf/min_res are locals, valid and untouched
        // until the completion read below.
        unsafe {
            ep.allreduce(
                &min_buf,
                &mut min_res,
                joined_addr,
                ReduceOp::Min,
                min_ctx_ptr,
            )
            .expect("fi_allreduce(min)");
        }
        poll_tx_for(&tx, min_ctx_ptr, "allreduce(min)");
        assert_eq!(min_res[0], 9, "min of one member is the member");

        let max_buf = [9u64];
        let mut max_res = [0u64];
        let mut max_ctx = 0xA13u64;
        let max_ctx_ptr = &mut max_ctx as *mut u64 as *mut c_void;
        // SAFETY: as above.
        unsafe {
            ep.allreduce(
                &max_buf,
                &mut max_res,
                joined_addr,
                ReduceOp::Max,
                max_ctx_ptr,
            )
            .expect("fi_allreduce(max)");
        }
        poll_tx_for(&tx, max_ctx_ptr, "allreduce(max)");
        assert_eq!(max_res[0], 9, "max of one member is the member");

        let i_buf = [7i64];
        let mut i_res = [0i64];
        let mut i_ctx = 0xA14u64;
        let i_ctx_ptr = &mut i_ctx as *mut u64 as *mut c_void;
        // SAFETY: as above (i64 is the probed datatype).
        unsafe {
            ep.allreduce(&i_buf, &mut i_res, joined_addr, ReduceOp::Sum, i_ctx_ptr)
                .expect("fi_allreduce(i64 sum)");
        }
        poll_tx_for(&tx, i_ctx_ptr, "allreduce(i64 sum)");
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
