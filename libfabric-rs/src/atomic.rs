// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Remote atomics: `fi_atomic` / `fi_fetch_atomic` /
//! `fi_compare_atomic`, plus the `fi_*_atomicvalid` probes, on a typed
//! i32/i64/u32/u64 surface.
//!
//! The typing is the point (charter: honest unsafe, no silent UB):
//! the datatype is fixed by the Rust type argument ([`AtomicElem`],
//! implemented for `i32`, `i64`, `u32` and `u64` — the 4- and 8-byte
//! integer types the tcp-family providers' standard atomic tables
//! cover) and the op by the per-family enums ([`AtomicOp`],
//! [`FetchAtomicOp`], [`CompareAtomicOp`]). A datatype/op pair the
//! provider does not implement surfaces as a real error — from the
//! `*_valid` probe up front, or the same errno from the data op —
//! never as a wild dispatch.
//!
//! The observed 1.22.0 `tcp;ofi_rxm` validity matrix behind this
//! surface (probed by `probes/atomic_ops_probe.c`, committed with the
//! PR that grew the enums; every cell re-runnable): on ALL FOUR
//! datatypes the atomic family supports
//! Write/Add/Min/Max/Bor/Band/Bxor, the fetch family those plus
//! Read, and the compare family the swaps — cross-family pairs
//! (`FI_ATOMIC_READ` in the plain family, any data op in compare,
//! `FI_CSWAP` outside compare) are rejected `-FI_EOPNOTSUPP`. PROD
//! and the logical ops LOR/LAND/LXOR are probed VALID on both data
//! families and NOT surfaced (no consumer; future work).

use crate::av::FiAddr;
use crate::ep::Ep;
use crate::error::{check, Error};
use std::os::raw::c_void;

mod sealed {
    pub trait Sealed {}
}

use sealed::Sealed;

/// An atomic element type this crate maps onto a `fi_datatype`.
/// Implemented for `i32` (`FI_INT32`), `i64` (`FI_INT64`), `u32`
/// (`FI_UINT32`) and `u64` (`FI_UINT64`) only — sealed, so no
/// third-party type can fabricate a datatype value the provider never
/// declared.
pub trait AtomicElem: Sealed + Copy {
    /// The `fi_datatype` this Rust type maps onto.
    fn datatype() -> fi_sys::bindings::fi_datatype;
}

impl Sealed for i32 {}
impl AtomicElem for i32 {
    fn datatype() -> fi_sys::bindings::fi_datatype {
        fi_sys::bindings::fi_datatype::FI_INT32
    }
}

impl Sealed for i64 {}
impl AtomicElem for i64 {
    fn datatype() -> fi_sys::bindings::fi_datatype {
        fi_sys::bindings::fi_datatype::FI_INT64
    }
}

impl Sealed for u32 {}
impl AtomicElem for u32 {
    fn datatype() -> fi_sys::bindings::fi_datatype {
        fi_sys::bindings::fi_datatype::FI_UINT32
    }
}

impl Sealed for u64 {}
impl AtomicElem for u64 {
    fn datatype() -> fi_sys::bindings::fi_datatype {
        fi_sys::bindings::fi_datatype::FI_UINT64
    }
}

/// A non-fetching atomic operation (`fi_atomic`): the remote cell is
/// overwritten with the operand's effect, nothing comes back.
/// Operand semantics per fi_atomic.3: the remote cell becomes
/// `cell OP operand` (Write: `operand`; Add: `cell + operand`;
/// Min/Max: the smaller/larger of the two; Bor/Band/Bxor:
/// `cell | / & / ^ operand` — the bitwise forms are commutative, so
/// no operand order is observable, and the product op PROD and the
/// logical forms (LOR/LAND/LXOR) are deliberately not part of this
/// enum: they are probed valid on 1.22.0 `tcp;ofi_rxm` but
/// unwrapped — no consumer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicOp {
    /// Store the operand (`FI_ATOMIC_WRITE`).
    Write,
    /// Add the operand (`FI_SUM` — the integer add operation of
    /// fi_atomic.3; there is no FI_ATOMIC_ADD opcode, the sum IS add).
    Add,
    /// Store the smaller of cell and operand (`FI_MIN`).
    Min,
    /// Store the larger of cell and operand (`FI_MAX`).
    Max,
    /// Store the bitwise-or `cell | operand` (`FI_BOR`).
    Bor,
    /// Store the bitwise-and `cell & operand` (`FI_BAND`).
    Band,
    /// Store the bitwise-xor `cell ^ operand` (`FI_BXOR`).
    Bxor,
}

impl AtomicOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            AtomicOp::Write => fi_sys::bindings::fi_op::FI_ATOMIC_WRITE,
            AtomicOp::Add => fi_sys::bindings::fi_op::FI_SUM,
            AtomicOp::Min => fi_sys::bindings::fi_op::FI_MIN,
            AtomicOp::Max => fi_sys::bindings::fi_op::FI_MAX,
            AtomicOp::Bor => fi_sys::bindings::fi_op::FI_BOR,
            AtomicOp::Band => fi_sys::bindings::fi_op::FI_BAND,
            AtomicOp::Bxor => fi_sys::bindings::fi_op::FI_BXOR,
        }
    }
}

/// A fetching atomic operation (`fi_fetch_atomic`): applies the
/// operand AND returns the pre-operation value of the remote cell
/// (same `cell OP operand` semantics as [`AtomicOp`], plus the swap
/// form Write and the no-op Read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchAtomicOp {
    /// Add the operand, fetch the old value (`FI_SUM`).
    Add,
    /// Fetch the value without modifying it (`FI_ATOMIC_READ`, the
    /// RMA read expressed as an atomic).
    Read,
    /// Store the operand, fetch the old value (`FI_ATOMIC_WRITE` in
    /// the FETCH family — the plain swap; same store as
    /// [`AtomicOp::Write`] with the old value returned).
    Write,
    /// Store the smaller of cell and operand, fetch the old value
    /// (`FI_MIN`).
    Min,
    /// Store the larger of cell and operand, fetch the old value
    /// (`FI_MAX`).
    Max,
    /// Store the bitwise-or, fetch the old value (`FI_BOR`).
    Bor,
    /// Store the bitwise-and, fetch the old value (`FI_BAND`).
    Band,
    /// Store the bitwise-xor, fetch the old value (`FI_BXOR`).
    Bxor,
}

impl FetchAtomicOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            FetchAtomicOp::Add => fi_sys::bindings::fi_op::FI_SUM,
            FetchAtomicOp::Read => fi_sys::bindings::fi_op::FI_ATOMIC_READ,
            FetchAtomicOp::Write => fi_sys::bindings::fi_op::FI_ATOMIC_WRITE,
            FetchAtomicOp::Min => fi_sys::bindings::fi_op::FI_MIN,
            FetchAtomicOp::Max => fi_sys::bindings::fi_op::FI_MAX,
            FetchAtomicOp::Bor => fi_sys::bindings::fi_op::FI_BOR,
            FetchAtomicOp::Band => fi_sys::bindings::fi_op::FI_BAND,
            FetchAtomicOp::Bxor => fi_sys::bindings::fi_op::FI_BXOR,
        }
    }
}

/// A comparing atomic operation (`fi_compare_atomic`): the write
/// happens only if the remote cell equals the compare operand, and the
/// pre-operation value always comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareAtomicOp {
    /// Compare-and-swap (`FI_CSWAP`): store `value` if the remote cell
    /// equals `compare`, else leave it; the old value is returned
    /// either way.
    Cswap,
}

impl CompareAtomicOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            CompareAtomicOp::Cswap => fi_sys::bindings::fi_op::FI_CSWAP,
        }
    }
}

impl Ep<'_, '_, '_, '_, '_, '_, '_> {
    /// Non-fetching remote atomic (`fi_atomic`): apply `op` to the
    /// `operands.len()` remote cells of type `T` starting at
    /// `remote_addr` in the peer's region `mr_key`. Returns when the
    /// operation is *queued*; completion is an entry in the TX CQ with
    /// `op_context` == `context`. The remote cell is modified at most
    /// once, atomically per element (fi_atomic.3).
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `operands` must
    /// remain valid and unmodified until the completion with this
    /// operation's `context` has been read from the TX CQ;
    /// `remote_addr + operands.len() * size_of::<T>()` must stay
    /// inside the peer's registered region — outside it is
    /// provider-level UB, not an error return. The datatype/op pair
    /// must be one the peer's provider implements: probe with
    /// [`Ep::atomic_valid`], or take the `Err` the provider returns —
    /// a rejected pair is an error, never UB.
    ///
    /// `desc` is NULL (the `FI_MR_LOCAL` caveat of [`Ep::tsend`]).
    pub unsafe fn atomic<T: AtomicElem>(
        &self,
        operands: &[T],
        op: AtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        assert!(
            !operands.is_empty(),
            "fi_atomic with count 0 is a programming error"
        );
        // SAFETY: `self.fid` is the live owned endpoint handle;
        // `operands` points to `count` readable T's for the duration
        // of the call (valid-until-completion is the caller's
        // CONTRACT); desc NULL as documented; `dest` from the bound AV;
        // the datatype comes from the sealed AtomicElem impl (never a
        // fabricated value); `context` is the caller's opaque
        // correlation value.
        let rc = fi_sys::bindings::fi_shim_atomic(
            self.as_fid_ep(),
            operands.as_ptr() as *const c_void,
            operands.len(),
            std::ptr::null_mut(),
            dest,
            remote_addr,
            mr_key,
            T::datatype(),
            op.as_raw(),
            context,
        );
        check(rc as i32)
    }

    /// Fetching remote atomic (`fi_fetch_atomic`): apply `op` to the
    /// remote cells AND fetch their pre-operation values into
    /// `results` (one result element per operand, same order).
    /// Completion is an entry in the TX CQ with `op_context` ==
    /// `context`; the provider writes `results` lazily — the values
    /// are trustworthy only after the completion is read.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: BOTH `operands` and
    /// `results` must remain valid and unmodified until the completion
    /// with this operation's `context` has been read from the TX CQ —
    /// `results` is written lazily by the provider; reading it earlier
    /// races the fetch. Slice lengths must match (asserted). The
    /// datatype/op pair must be provider-implemented:
    /// [`Ep::fetch_atomic_valid`] probes; rejection is an error, never
    /// UB.
    ///
    /// `desc`/`result_desc` are NULL (the `FI_MR_LOCAL` caveat).
    // The argument count mirrors fi_fetch_atomic's own parameter list
    // one for one; collapsing it would invent a struct libfabric does
    // not have.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn fetch_atomic<T: AtomicElem>(
        &self,
        operands: &[T],
        results: &mut [T],
        op: FetchAtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        assert_eq!(
            operands.len(),
            results.len(),
            "fi_fetch_atomic: one result element per operand"
        );
        assert!(
            !operands.is_empty(),
            "fi_fetch_atomic with count 0 is a programming error"
        );
        // SAFETY: as for `atomic`, plus: `results` points to
        // `count` writable T's for the duration of the call
        // (valid-until-completion is the caller's CONTRACT); the length
        // assert above pins result_count == count.
        let rc = fi_sys::bindings::fi_shim_fetch_atomic(
            self.as_fid_ep(),
            operands.as_ptr() as *const c_void,
            operands.len(),
            std::ptr::null_mut(),
            results.as_mut_ptr() as *mut c_void,
            std::ptr::null_mut(),
            dest,
            remote_addr,
            mr_key,
            T::datatype(),
            op.as_raw(),
            context,
        );
        check(rc as i32)
    }

    /// Comparing remote atomic (`fi_compare_atomic`): for each
    /// element, store `values[i]` into the remote cell ONLY if the
    /// cell currently equals `compares[i]`; the pre-operation value
    /// lands in `results[i]` regardless of whether the swap happened.
    /// Completion is an entry in the TX CQ with `op_context` ==
    /// `context`; `results` is written lazily — trustworthy only after
    /// the completion is read.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `values`, `compares`
    /// and `results` must all remain valid and unmodified until the
    /// completion with this operation's `context` has been read from
    /// the TX CQ. Slice lengths must match (asserted). The datatype/op
    /// pair must be provider-implemented:
    /// [`Ep::compare_atomic_valid`] probes; rejection is an error,
    /// never UB.
    ///
    /// `desc`/`compare_desc`/`result_desc` are NULL (the
    /// `FI_MR_LOCAL` caveat).
    // As for fetch_atomic: the argument count mirrors
    // fi_compare_atomic's own parameter list one for one.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn compare_atomic<T: AtomicElem>(
        &self,
        values: &[T],
        compares: &[T],
        results: &mut [T],
        op: CompareAtomicOp,
        dest: FiAddr,
        remote_addr: u64,
        mr_key: u64,
        context: *mut c_void,
    ) -> Result<(), Error> {
        assert_eq!(
            values.len(),
            compares.len(),
            "fi_compare_atomic: one compare element per value"
        );
        assert_eq!(
            values.len(),
            results.len(),
            "fi_compare_atomic: one result element per value"
        );
        assert!(
            !values.is_empty(),
            "fi_compare_atomic with count 0 is a programming error"
        );
        // SAFETY: as for `fetch_atomic`, plus: `compares` points to
        // `count` readable T's for the duration of the call; both
        // length asserts above pin the counts the C call passes.
        let rc = fi_sys::bindings::fi_shim_compare_atomic(
            self.as_fid_ep(),
            values.as_ptr() as *const c_void,
            values.len(),
            std::ptr::null_mut(),
            compares.as_ptr() as *const c_void,
            std::ptr::null_mut(),
            results.as_mut_ptr() as *mut c_void,
            std::ptr::null_mut(),
            dest,
            remote_addr,
            mr_key,
            T::datatype(),
            op.as_raw(),
            context,
        );
        check(rc as i32)
    }

    /// Probe a non-fetching pair (`fi_atomicvalid`): `Ok(max_count)`
    /// when the provider implements `op` on `T`, `Err` (typically
    /// `-FI_EOPNOTSUPP`) when it rejects the pair. A rejection here is
    /// what the data op would return too — probing is the cheap way to
    /// fail loudly instead of UB-ing silently. Observed matrix on
    /// 1.22.0 `tcp;ofi_rxm` (probes/atomic_ops_probe.c), IDENTICAL in
    /// shape on all four of i32/i64/u32/u64: Write/Add/Min/Max/
    /// Bor/Band/Bxor supported — max_count 4072 on the 32-bit types,
    /// 2036 on the 64-bit ones; Read and the swap ops are rejected in
    /// this family (they belong to fetch/compare); PROD and the
    /// logical ops LOR/LAND/LXOR are supported-but-unwrapped
    /// (no consumer).
    pub fn atomic_valid<T: AtomicElem>(&self, op: AtomicOp) -> Result<usize, Error> {
        let mut count: usize = 0;
        // SAFETY: `self.fid` is the live owned endpoint handle; the
        // datatype comes from the sealed AtomicElem impl; `count` is a
        // valid out-pointer. fi_atomicvalid only probes the ops table.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_atomicvalid(
                self.as_fid_ep(),
                T::datatype(),
                op.as_raw(),
                &mut count,
            )
        };
        check(rc)?;
        Ok(count)
    }

    /// Probe a fetching pair (`fi_fetch_atomicvalid`). Observed on
    /// 1.22.0 `tcp;ofi_rxm` (probes/atomic_ops_probe.c), identical in
    /// shape on all four datatypes: Write/Add/Min/Max/Bor/Band/Bxor
    /// AND Read supported (max_count 4072 on the 32-bit types, 2036
    /// on the 64-bit ones); the swap ops are rejected in this family
    /// (compare-only); PROD and the logical LOR/LAND/LXOR
    /// supported-but-unwrapped.
    pub fn fetch_atomic_valid<T: AtomicElem>(&self, op: FetchAtomicOp) -> Result<usize, Error> {
        let mut count: usize = 0;
        // SAFETY: as for atomic_valid; fi_fetch_atomicvalid only probes
        // the ops table.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_fetch_atomicvalid(
                self.as_fid_ep(),
                T::datatype(),
                op.as_raw(),
                &mut count,
            )
        };
        check(rc)?;
        Ok(count)
    }

    /// Probe a comparing pair (`fi_compare_atomicvalid`). Observed on
    /// 1.22.0 `tcp;ofi_rxm` (probes/atomic_ops_probe.c), identical in
    /// shape on all four datatypes: Cswap supported (max_count 1018
    /// on the 64-bit types, 2036 on the 32-bit ones). Unwrapped but
    /// also valid per the Epic 3 probe: Cswap_ne (`FI_CSWAP_NE`),
    /// Mswap (`FI_MSWAP`), and the ordered swaps Cswap_le/lt/ge/gt
    /// (`FI_CSWAP_LE/LT/GE/GT` — recorded there, not re-measured by
    /// this PR's probe) — this is NOT a closed list of the valid
    /// compare ops; every non-compare op is rejected in this family.
    pub fn compare_atomic_valid<T: AtomicElem>(&self, op: CompareAtomicOp) -> Result<usize, Error> {
        let mut count: usize = 0;
        // SAFETY: as for atomic_valid; fi_compare_atomicvalid only
        // probes the ops table.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_compare_atomicvalid(
                self.as_fid_ep(),
                T::datatype(),
                op.as_raw(),
                &mut count,
            )
        };
        check(rc)?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::with_rma_stack;

    /// The validity probes agree with the provider's own atomic tables:
    /// the standard 4- and 8-byte integer pairs of every WRAPPED op
    /// are supported (positive checks only — which pairs a provider
    /// REJECTS is provider-specific and asserted in the forced-provider
    /// multi-process test and the committed probe, not here, where the
    /// provider is walked).
    #[test]
    fn atomic_validity_matrix_positive() {
        with_rma_stack(|ep| {
            for op in [
                AtomicOp::Write,
                AtomicOp::Add,
                AtomicOp::Min,
                AtomicOp::Max,
                AtomicOp::Bor,
                AtomicOp::Band,
                AtomicOp::Bxor,
            ] {
                assert!(
                    ep.atomic_valid::<i32>(op).expect("fi_atomic i32") >= 1,
                    "atomic i32 {op:?}"
                );
                assert!(
                    ep.atomic_valid::<u32>(op).expect("fi_atomic u32") >= 1,
                    "atomic u32 {op:?}"
                );
                assert!(
                    ep.atomic_valid::<i64>(op).expect("fi_atomic i64") >= 1,
                    "atomic i64 {op:?}"
                );
                assert!(
                    ep.atomic_valid::<u64>(op).expect("fi_atomic u64") >= 1,
                    "atomic u64 {op:?}"
                );
            }
            for op in [
                FetchAtomicOp::Add,
                FetchAtomicOp::Read,
                FetchAtomicOp::Write,
                FetchAtomicOp::Min,
                FetchAtomicOp::Max,
                FetchAtomicOp::Bor,
                FetchAtomicOp::Band,
                FetchAtomicOp::Bxor,
            ] {
                assert!(
                    ep.fetch_atomic_valid::<i32>(op)
                        .expect("fi_fetch_atomic i32")
                        >= 1,
                    "fetch i32 {op:?}"
                );
                assert!(
                    ep.fetch_atomic_valid::<u32>(op)
                        .expect("fi_fetch_atomic u32")
                        >= 1,
                    "fetch u32 {op:?}"
                );
                assert!(
                    ep.fetch_atomic_valid::<i64>(op)
                        .expect("fi_fetch_atomic i64")
                        >= 1,
                    "fetch i64 {op:?}"
                );
                assert!(
                    ep.fetch_atomic_valid::<u64>(op)
                        .expect("fi_fetch_atomic u64")
                        >= 1,
                    "fetch u64 {op:?}"
                );
            }
            assert!(
                ep.compare_atomic_valid::<i32>(CompareAtomicOp::Cswap)
                    .expect("compare i32/cswap")
                    >= 1
            );
            assert!(
                ep.compare_atomic_valid::<u32>(CompareAtomicOp::Cswap)
                    .expect("compare u32/cswap")
                    >= 1
            );
            assert!(
                ep.compare_atomic_valid::<i64>(CompareAtomicOp::Cswap)
                    .expect("compare i64/cswap")
                    >= 1
            );
            assert!(
                ep.compare_atomic_valid::<u64>(CompareAtomicOp::Cswap)
                    .expect("compare u64/cswap")
                    >= 1
            );
        });
    }
}
