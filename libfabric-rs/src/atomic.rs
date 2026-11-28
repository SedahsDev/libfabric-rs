// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Remote atomics: `fi_atomic` / `fi_fetch_atomic` /
//! `fi_compare_atomic`, plus the `fi_*_atomicvalid` probes, on a typed
//! i64/u64 surface.
//!
//! The typing is the point (charter: honest unsafe, no silent UB):
//! the datatype is fixed by the Rust type argument ([`AtomicElem`],
//! implemented for `i64` and `u64` — the 8-byte integer types the
//! tcp-family providers' standard atomic tables cover) and the op by
//! the per-family enums ([`AtomicOp`], [`FetchAtomicOp`],
//! [`CompareAtomicOp`]). A datatype/op pair the provider does not
//! implement surfaces as a real error — from the `*_valid` probe up
//! front, or the same errno from the data op — never as a wild
//! dispatch.

use crate::av::FiAddr;
use crate::ep::Ep;
use crate::error::{check, Error};
use std::os::raw::c_void;

mod sealed {
    pub trait Sealed {}
}

use sealed::Sealed;

/// An atomic element type this crate maps onto a `fi_datatype`.
/// Implemented for `i64` (`FI_INT64`) and `u64` (`FI_UINT64`) only —
/// sealed, so no third-party type can fabricate a datatype value the
/// provider never declared.
pub trait AtomicElem: Sealed + Copy {
    /// The `fi_datatype` this Rust type maps onto.
    fn datatype() -> fi_sys::bindings::fi_datatype;
}

impl Sealed for i64 {}
impl AtomicElem for i64 {
    fn datatype() -> fi_sys::bindings::fi_datatype {
        fi_sys::bindings::fi_datatype::FI_INT64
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicOp {
    /// Store the operand (`FI_ATOMIC_WRITE`).
    Write,
    /// Add the operand (`FI_SUM` — the integer add operation of
    /// fi_atomic.3; there is no FI_ATOMIC_ADD opcode, the sum IS add).
    Add,
}

impl AtomicOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            AtomicOp::Write => fi_sys::bindings::fi_op::FI_ATOMIC_WRITE,
            AtomicOp::Add => fi_sys::bindings::fi_op::FI_SUM,
        }
    }
}

/// A fetching atomic operation (`fi_fetch_atomic`): applies the
/// operand AND returns the pre-operation value of the remote cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchAtomicOp {
    /// Add the operand, fetch the old value (`FI_SUM`).
    Add,
    /// Fetch the value without modifying it (`FI_ATOMIC_READ`, the
    /// RMA read expressed as an atomic).
    Read,
}

impl FetchAtomicOp {
    fn as_raw(self) -> fi_sys::bindings::fi_op {
        match self {
            FetchAtomicOp::Add => fi_sys::bindings::fi_op::FI_SUM,
            FetchAtomicOp::Read => fi_sys::bindings::fi_op::FI_ATOMIC_READ,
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
    /// 1.22.0 `tcp;ofi_rxm` for both i64 and u64: Write/Add supported
    /// (max_count 2036); Read and the swap ops are rejected in this
    /// family (they belong to fetch/compare).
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
    /// 1.22.0 `tcp;ofi_rxm` for both i64 and u64: Add/Read supported
    /// (max_count 2036); the swap ops are rejected in this family.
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
    /// 1.22.0 `tcp;ofi_rxm` for both i64 and u64: Cswap supported
    /// (max_count 1018); every non-compare op is rejected in this
    /// family.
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
    /// the standard 8-byte integer pairs are supported (positive
    /// checks only — which pairs a provider REJECTS is
    /// provider-specific and asserted in the forced-provider
    /// multi-process test, not here, where the provider is walked).
    #[test]
    fn atomic_validity_matrix_positive() {
        with_rma_stack(|ep| {
            let n = ep
                .atomic_valid::<i64>(AtomicOp::Write)
                .expect("provider without fi_atomic(i64, write) walked into the rma stack");
            assert!(n >= 1, "max_count must admit count=1, got {n}");
            assert!(
                ep.atomic_valid::<i64>(AtomicOp::Add)
                    .expect("fi_atomic i64/add")
                    >= 1
            );
            assert!(
                ep.atomic_valid::<u64>(AtomicOp::Add)
                    .expect("fi_atomic u64/add")
                    >= 1
            );
            assert!(
                ep.fetch_atomic_valid::<i64>(FetchAtomicOp::Add)
                    .expect("fetch i64/add")
                    >= 1
            );
            assert!(
                ep.fetch_atomic_valid::<u64>(FetchAtomicOp::Read)
                    .expect("fetch u64/read")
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
