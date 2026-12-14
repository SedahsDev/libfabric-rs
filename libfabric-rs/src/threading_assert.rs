// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Compile-time threading pins for the object handles.
//!
//! The charter (architecture principle 2) pins every object handle
//! `!Send + !Sync` unless a wrapper can honestly state the promise it
//! keeps: libfabric's FI_THREAD_* models are *application contracts*
//! (which threads may call what, and how calls are serialized), not
//! properties a raw wrapper can vouch for — the same lesson as ucx-rs
//! #235/#48. The negative matrix below is a unit test; the compile_fail
//! doctests in `src/lib.rs` are the same pins executable from the docs.
//! A justified wrapper gets a positive `assert_impl_all` entry HERE
//! together with the SAFETY docs that state why: `ProgressHandle`
//! (#11, `src/progress.rs`) and the `SafeDomain` family (#17,
//! `src/safe.rs`, the FI_THREAD_SAFE-domain handle).

#[cfg(test)]
mod asserts {
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    // Object handles: no FI_THREAD_* promise is made, so nothing moves
    // or shares through safe code.
    assert_not_impl_any!(crate::fabric::Fabric: Send, Sync);
    assert_not_impl_any!(crate::domain::Domain<'static>: Send, Sync);
    assert_not_impl_any!(crate::info::FabricInfo: Send, Sync);
    assert_not_impl_any!(crate::info::Info<'static>: Send, Sync);
    // Epic 2 surface: the AV/CQ/EP handles are bound by the same
    // discipline — a CQ's consumer thread and an EP's protocol threads
    // are the application's FI_THREAD_* contract, not ours.
    assert_not_impl_any!(crate::av::Av<'static>: Send, Sync);
    assert_not_impl_any!(crate::cq::Cq<'static>: Send, Sync);
    assert_not_impl_any!(
        crate::ep::Ep<'static, 'static, 'static, 'static, 'static, 'static, 'static>: Send,
        Sync
    );
    // Epic 3 surface: an MR is an object handle in the same domain —
    // its registration and the provider's key maps are not promises a
    // wrapper can make thread-safe.
    assert_not_impl_any!(crate::mr::Mr<'static>: Send, Sync);
    // CXI portability (Epic 7): the endpoint-bound MR carries the
    // bound Ep's FI_THREAD_* contract on top of the MR's — same pin.
    assert_not_impl_any!(
        crate::mr::MrEp<'static, 'static, 'static, 'static, 'static, 'static, 'static, 'static>:
            Send,
            Sync
    );
    // Epic 4 surface: Cntr/Srx/ScalableEp handles are bound by the
    // same discipline. The subtle ones: an Srx is *shared* across
    // endpoints (its whole point) — that is endpoint-sharing, not
    // thread-sharing, and a Cntr is exactly the credit-tracking
    // surface a multi-threaded app would want — the promise still
    // belongs to the application's FI_THREAD_* contract, not to a
    // raw wrapper (compile_fail doctests in src/lib.rs pin the
    // negative for Cntr, Srx and ScalableEp too).
    assert_not_impl_any!(crate::cntr::Cntr<'static>: Send, Sync);
    assert_not_impl_any!(crate::srx::Srx<'static>: Send, Sync);
    assert_not_impl_any!(crate::sep::ScalableEp<'static, 'static>: Send, Sync);
    assert_not_impl_any!(crate::sep::SepTx<'static, 'static, 'static, 'static>: Send, Sync);
    assert_not_impl_any!(crate::sep::SepRx<'static, 'static, 'static, 'static>: Send, Sync);
    // Epic 5 surface: the collective join path adds three handles —
    // the EQ (whose consuming thread is an FI_THREAD_* contract, the
    // same reasoning as the CQ), the AV set (a membership object
    // owned by the AV's domain — group edits race exactly like AV
    // inserts) and the joined group handle Mc (owned by the endpoint
    // that joined; the collective group's progress is coordinated by
    // the provider, not by a thread-safe handle here).
    assert_not_impl_any!(crate::eq::Eq<'static>: Send, Sync);
    assert_not_impl_any!(crate::coll::AvSet<'static, 'static>: Send, Sync);
    assert_not_impl_any!(crate::coll::Mc<'static>: Send, Sync);
    // The join-capable endpoint wrapper: carries the (already
    // pinned) Ep, so it is !Send/!Sync automatically — pinned
    // explicitly anyway, same discipline as every handle.
    assert_not_impl_any!(
        crate::coll::CollEp<'static, 'static, 'static, 'static, 'static>: Send,
        Sync
    );

    // POD values copied out of libfabric carry no handle, but they do
    // carry raw pointers (op_context, buf, err_data), so the type
    // system already holds them !Send + !Sync — no override here.
    assert_not_impl_any!(crate::cq::TaggedEntry: Send, Sync);
    assert_not_impl_any!(crate::cq::CqErrEntry: Send, Sync);

    // Error is a plain negative-errno value: thread-safe by construction.
    assert_impl_all!(crate::error::Error: Send, Sync);

    // #11: the fi_getinfo hints own an allocinfo'd fi_info (raw
    // pointer): pinned like every handle.
    assert_not_impl_any!(crate::hints::Hints: Send, Sync);
    // ProgressHandle moves to a progress thread, justified by the
    // FI_THREAD_SAFE grant that Domain::progress_handle checks at
    // runtime (SAFETY text on the unsafe impl in src/progress.rs). Not
    // Sync: no caller needs one handle shared by several threads, so
    // that is not promised.
    assert_impl_all!(crate::progress::ProgressHandle<'static>: Send);
    assert_not_impl_any!(crate::progress::ProgressHandle<'static>: Sync);
    // #17: the SafeDomain family is Send + Sync, justified by the
    // FI_THREAD_SAFE grant SafeDomain::new checks at runtime, the
    // same-domain bind check, and the private raw inner handles (SAFETY
    // text on the unsafe impls in src/safe.rs). The raw pins above
    // (Domain, Av, Cq, Cntr, Ep) do not move. The refusal carries a raw
    // Domain and stays pinned like one.
    assert_impl_all!(crate::safe::SafeDomain<'static>: Send, Sync);
    assert_impl_all!(crate::safe::SafeAv<'static>: Send, Sync);
    assert_impl_all!(crate::safe::SafeCq<'static>: Send, Sync);
    assert_impl_all!(crate::safe::SafeCntr<'static>: Send, Sync);
    assert_impl_all!(crate::safe::SafeEp<'static, 'static>: Send, Sync);
    assert_not_impl_any!(crate::safe::NotThreadSafe<'static>: Send, Sync);
    // The plain values are thread-safe by construction.
    assert_impl_all!(crate::hints::Threading: Send, Sync);
    assert_impl_all!(crate::hints::Progress: Send, Sync);
    assert_impl_all!(crate::hints::OpFlags: Send, Sync);
    assert_impl_all!(crate::hints::MsgOrder: Send, Sync);
    assert_impl_all!(crate::cntr::CntrBind: Send, Sync);
}
