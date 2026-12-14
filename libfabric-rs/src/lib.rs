// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Rust bindings for libfabric (Open Fabrics Interfaces).
//!
//! This crate is the safe-as-possible surface over the raw `fi-sys`
//! bindings: [`info`] (provider enumeration via `fi_getinfo`), [`fabric`]
//! (`fi_fabric`), [`domain`] (`fi_domain`), [`av`] (address vectors,
//! `fi_av_*`), [`cq`] (completion queues, `fi_cq_*`), [`ep`]
//! (endpoints + tagged messaging, `fi_endpoint`/`fi_ep_bind`/
//! `fi_enable`/`fi_tsend`/`fi_trecv`/`fi_tinject`), [`mr`] (memory
//! regions, `fi_mr_reg`/`fi_mr_regattr` — plus the CXI/Slingshot
//! `FI_MR_ENDPOINT` path: the typed [`MrMode`] bits of
//! `fi_domain_attr.mr_mode`, the ACK-negotiation of fi_mr(3) through
//! [`FabricInfo::get_negotiated`], and the endpoint-bound region
//! [`Mr::bind_ep`](mr::Mr::bind_ep) implementing fi_mr(3)'s
//! bind-then-enable lifecycle), [`rma`] (one-sided writes
//! and reads, `fi_write`/`fi_read`/`fi_inject_write`) and [`atomic`]
//! (remote atomics, `fi_atomic`/`fi_fetch_atomic`/
//! `fi_compare_atomic` + validity probes), [`cntr`] (completion
//! counters (`fi_cntr_open`/`fi_cntr_add`/`fi_cntr_set`/
//! `fi_cntr_read`/`fi_cntr_wait`), [`srx`] (shared receive contexts,
//! `fi_srx_context`, one receive queue for many endpoints) and
//! [`sep`] (scalable endpoints, `fi_scalable_ep` +
//! `fi_tx_context`/`fi_rx_context` + `fi_rx_addr` addressing). Epic 5
//! adds [`coll`] (fabric collectives: `fi_query_collective`, the
//! AV-set membership object, the `fi_join_collective` lifecycle and
//! the barrier/broadcast/allreduce/... operations on the joined
//! endpoint — implemented on 1.22.0 by `tcp;ofi_rxm` stacks built
//! from `FI_COLLECTIVE`-caps info, every other installed provider
//! answers `-FI_ENOSYS`; see the `coll` module docs for the probed
//! matrix) and [`eq`] (event queues, the EQ the join contract
//! requires). Later PRs add the rest of the charter's v1 scope.
//!
//! # Born LLM-generated
//!
//! This project is **born LLM-generated** (see `CHARTER.md` in the
//! repository root): every commit, every review and every merge in this
//! repository is agent work under the SedahsDev pipeline; nothing
//! human-written ships. The owner (ShadesFox) holds veto power and
//! reviews campaign summaries. The charter — architecture principles,
//! threading discipline, test/CI baseline and the v1 done line — is the
//! single authoritative document this crate answers to. When code and
//! charter disagree, the charter wins and the code is the bug.
//!
//! # Threading model (the FI_THREAD_* discipline)
//!
//! libfabric lets each domain pick a threading model at creation
//! (`FI_THREAD_UNSPEC`, `FI_THREAD_COMPLETION`, `FI_THREAD_DOMAIN`,
//! `FI_THREAD_SAFE`, `FI_THREAD_FID`, `FI_THREAD_ENDPOINT`, ...),
//! exactly the shape of the Send/Sync trap that
//! ucx-rs documented in its #235/#48 lessons: the *library* may permit
//! multi-threaded access, but a blanket `Send + Sync` on a wrapper is a
//! promise the wrapper cannot keep, because the application contract
//! ("progress on one thread", "serialize all calls") lives outside the
//! type. This crate therefore pins its object handles **`!Send` and
//! `!Sync`** by construction (raw pointers) and by test
//! (the `src/threading_assert.rs` matrix + compile_fail doctests below): a
//! consumer whose threading model genuinely permits transfer asserts
//! that at its own audited boundary, not through safe code here. Each
//! wrapper that does cross threads states in its SAFETY docs which
//! promise it keeps and why. There are two, both gated on the domain's
//! GRANTED threading being `FI_THREAD_SAFE` (checked at runtime,
//! [`Domain::threading`]):
//!
//! - [`ProgressHandle`] ([`progress`], #11): a `Send`, not `Sync`,
//!   handle that can only call `fi_cntr_read`, handed out by
//!   [`Domain::progress_handle`]. It is how a background thread drives
//!   progress for a passive target under `FI_PROGRESS_MANUAL` while
//!   the rest of the stack stays raw.
//! - [`SafeDomain`] ([`safe`], #17): takes a `Domain` by value, refuses
//!   any other grant, and opens `Send + Sync` AV, CQ, counter and
//!   endpoint handles ([`SafeAv`], [`SafeCq`], [`SafeCntr`],
//!   [`SafeEp`]) for programs where several threads post, read and
//!   progress concurrently.
//!
//! The hints that request the grant are [`Hints`] ([`hints`]); the
//! granted values are read back on [`Info`].
//!
//! The pins are executable documentation. These doctests fail to compile
//! for exactly one reason: the pin holds.
//!
//! ```compile_fail
//! // Fabric is pinned !Send: moving it to another thread via safe code
//! // must not compile.
//! use libfabric_rs::fabric::Fabric;
//! fn assert_send<T: Send>() {}
//! assert_send::<Fabric>();
//! ```
//!
//! ```compile_fail
//! // Domain is pinned !Sync: sharing it across threads via safe code
//! // must not compile.
//! use libfabric_rs::domain::Domain;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<Domain<'static>>();
//! ```
//!
//! ```compile_fail
//! // Domain is pinned !Send too: even a domain whose granted threading
//! // is FI_THREAD_SAFE does not move through safe code as a raw Domain;
//! // it crosses threads only inside a SafeDomain (src/safe.rs), and its
//! // counters through the read-only ProgressHandle (src/progress.rs).
//! use libfabric_rs::domain::Domain;
//! fn assert_send<T: Send>() {}
//! assert_send::<Domain<'static>>();
//! ```
//!
//! ```compile_fail
//! // Cntr is pinned !Sync: a ProgressHandle borrowing it is the only
//! // way a counter is read from another thread.
//! use libfabric_rs::cntr::Cntr;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<Cntr<'static>>();
//! ```
//!
//! ```compile_fail
//! // Hints own an fi_allocinfo'd fi_info: pinned !Send like a handle.
//! use libfabric_rs::Hints;
//! fn assert_send<T: Send>() {}
//! assert_send::<Hints>();
//! ```
//!
//! ```compile_fail
//! // ProgressHandle is Send (justified by the runtime-checked
//! // FI_THREAD_SAFE grant) but NOT Sync.
//! use libfabric_rs::ProgressHandle;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<ProgressHandle<'static>>();
//! ```
//!
//! ```
//! // ...and it IS Send: the positive half of the pin.
//! use libfabric_rs::ProgressHandle;
//! fn assert_send<T: Send>() {}
//! assert_send::<ProgressHandle<'static>>();
//! ```
//!
//! ```compile_fail
//! // Av is pinned !Send: moving it to another thread via safe code
//! // must not compile.
//! use libfabric_rs::av::Av;
//! fn assert_send<T: Send>() {}
//! assert_send::<Av<'static>>();
//! ```
//!
//! ```compile_fail
//! // Cq is pinned !Send: moving it to another thread via safe code
//! // must not compile.
//! use libfabric_rs::cq::Cq;
//! fn assert_send<T: Send>() {}
//! assert_send::<Cq<'static>>();
//! ```
//!
//! ```compile_fail
//! // Ep is pinned !Sync: sharing it across threads via safe code
//! // must not compile (the 'static outlives every borrow Ep holds).
//! use libfabric_rs::ep::Ep;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<Ep<'static, 'static, 'static, 'static, 'static, 'static, 'static>>();
//! ```
//!
//! ```compile_fail
//! // Mr is pinned !Send: moving it to another thread via safe code
//! // must not compile.
//! use libfabric_rs::mr::Mr;
//! fn assert_send<T: Send>() {}
//! assert_send::<Mr<'static>>();
//! ```
//!
//! ```compile_fail
//! // MrEp is pinned !Send: an endpoint-bound MR inherits the bound
//! // Ep's FI_THREAD_* contract (which thread may post through it),
//! // so safe code must not move it across threads either.
//! use libfabric_rs::mr::MrEp;
//! fn assert_send<T: Send>() {}
//! assert_send::<MrEp<'static, 'static, 'static, 'static, 'static, 'static, 'static, 'static>>();
//! ```
//!
//! ```compile_fail
//! // Cntr is pinned !Send: moving it to another thread via safe code
//! // must not compile.
//! use libfabric_rs::cntr::Cntr;
//! fn assert_send<T: Send>() {}
//! assert_send::<Cntr<'static>>();
//! ```
//!
//! ```compile_fail
//! // Srx is pinned !Sync: sharing it across threads via safe code
//! // must not compile (a shared receive context is shared across
//! // ENDPOINTS, not threads — the threading contract is the
//! // application's).
//! use libfabric_rs::srx::Srx;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<Srx<'static>>();
//! ```
//!
//! ```compile_fail
//! // ScalableEp is pinned !Send: moving it to another thread via safe
//! // code must not compile (a SEP's contexts are the multi-thread
//! // surface — but which thread may touch which context is an
//! // FI_THREAD_* contract, not a raw wrapper's promise).
//! use libfabric_rs::sep::ScalableEp;
//! fn assert_send<T: Send>() {}
//! assert_send::<ScalableEp<'static, 'static>>();
//! ```
//!
//! ```compile_fail
//! // Eq is pinned !Send: moving it to another thread via safe code
//! // must not compile (which thread pumps the EQ is the
//! // application's FI_THREAD_* contract, exactly like the CQ).
//! use libfabric_rs::eq::Eq;
//! fn assert_send<T: Send>() {}
//! assert_send::<Eq<'static>>();
//! ```
//!
//! ```compile_fail
//! // AvSet is pinned !Sync: sharing it across threads via safe code
//! // must not compile (membership edits race exactly like AV
//! // inserts — the FI_THREAD_* contract is the application's).
//! use libfabric_rs::coll::AvSet;
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<AvSet<'static, 'static>>();
//! ```
//!
//! ```compile_fail
//! // Mc is pinned !Send: moving a joined collective group to another
//! // thread via safe code must not compile (the group's progress is
//! // coordinated by the provider; issuing group ops from several
//! // threads is an FI_THREAD_* contract, not a wrapper promise).
//! use libfabric_rs::coll::Mc;
//! fn assert_send<T: Send>() {}
//! assert_send::<Mc<'static>>();
//! ```
//!
//! ```compile_fail
//! // CollEp is pinned !Send: the join-capable endpoint carries the
//! // wrapped Ep (itself !Send), so safe code must not move it
//! // across threads either.
//! use libfabric_rs::coll::CollEp;
//! fn assert_send<T: Send>() {}
//! assert_send::<CollEp<'static, 'static, 'static, 'static, 'static>>();
//! ```
//!
//! ```compile_fail
//! // The join is unreachable on a plain Ep: `join_collective` lives
//! // on CollEp, the ONLY type Domain::endpoint_coll produces (it
//! // binds the EQ before enable — a join on an EQ-less caps ep is
//! // accepted by 1.22.0 and the first progress pump segfaults,
//! // probes/epic5_fix_probe.c cell N1 — so the wrapper makes it a
//! // type error, not a runtime check).
//! use libfabric_rs::coll::AvSet;
//! use libfabric_rs::ep::Ep;
//! use libfabric_rs::FiAddr;
//! use std::os::raw::c_void;
//! fn join_plain_ep(
//!     ep: &Ep<'_, '_, '_, '_, '_, '_, '_>,
//!     set: &AvSet<'_, '_>,
//!     coll_addr: FiAddr,
//!     context: *mut c_void,
//! ) {
//!     let _ = ep.join_collective(coll_addr, set, context);
//! }
//! ```
//!
//! # Completion semantics (honest docs, no papering over)
//!
//! libfabric is request/CQ-based, unlike UCX's status-return calls: data
//! operations queue completions that the application must read from
//! completion queues (or counters). No wrapper in this crate hides
//! that behind a synchronous-looking return. Counters
//! ([`cntr::Cntr`]) are the light-weight completion mechanism next
//! to the CQ: a bound counter grows with each completion and can be
//! polled (`read`) or blocked on (`wait`), but it carries no payload,
//! tag or context — when the data matters, the CQ is still the
//! mechanism, and the multi-process tests use counters as the
//! *progress* signal with a final CQ drain only for payload
//! verification. The reading surface is
//! [`cq::Cq::read_tagged`] (one `FI_CQ_FORMAT_TAGGED` entry per call,
//! polling) plus [`cq::Cq::readerr`] for error completions, and every
//! operation's docs state its completion mechanism: `tsend`/`trecv`
//! complete into the bound TX/RX CQ with the posted `context` pointer
//! as the correlation key; `tinject` produces **no** send completion
//! (the peer's receive completion is the only evidence). The Epic 3
//! one-sided operations follow the same discipline: `write`, `read`,
//! `atomic`, `fetch_atomic` and `compare_atomic` complete into the
//! bound TX CQ with the posted `context` pointer (a READ and every
//! fetching/comparing atomic are transmit-side requests — their
//! result buffers are written lazily and trustworthy only after the
//! completion is READ from the bound TX CQ); `inject_write` produces
//! **no** send completion, exactly like `tinject`. The Epic 5
//! collective operations follow
//! the same discipline with one probed quirk: every collective
//! completion ([`coll`] barrier/barrier2/broadcast/allreduce/
//! allgather, `tcp;ofi_rxm` 1.22.0) surfaced in the bound **TX** CQ
//! — none in the RX CQ — and the join itself completes as an EQ
//! event ([`eq`]), not a CQ entry. The memory-region ([`mr::Mr`]) and
//! addressing ([`rma`]) docs state the `remote_addr` + `mr_key` model
//! and the per-provider `mr_mode` conventions.
//!
//! # Version
//!
//! This scaffold targets libfabric API **1.22** (charter baseline), the
//! version Beast and Spark run. The `fi-sys` build script rejects any
//! other header API version at build time.

pub mod atomic;
pub mod av;
pub mod cntr;
pub mod coll;
pub mod cq;
pub mod domain;
pub mod ep;
pub mod eq;
pub mod error;
pub mod fabric;
pub mod hints;
pub mod info;
pub mod mr;
pub mod progress;
pub mod rma;
pub mod safe;
pub mod sep;
pub mod srx;

mod gate;

#[cfg(test)]
mod threading_assert;

#[cfg(test)]
mod testing;

pub use atomic::{AtomicElem, AtomicOp, CompareAtomicOp, FetchAtomicOp};
pub use av::{Av, AvAttr, AvType, FiAddr, FI_ADDR_NOTAVAIL, FI_ADDR_UNSPEC};
pub use cntr::{Cntr, CntrAttr, CntrBind, CntrEvents, CntrWait};
pub use coll::{
    AvSet, AvSetAttr, CollAttr, CollDataOp, CollEp, CollQuery, Mc, QueryDatatype, QueryOp, ReduceOp,
};
pub use cq::{Cq, CqAttr, CqErrEntry, CqFormat, TaggedEntry};
pub use domain::Domain;
pub use ep::Ep;
pub use eq::{Eq, EqAttr, EqEntry, EqErrEntry, EqEvent, EqWait};
pub use error::Error;
pub use fabric::Fabric;
pub use hints::{Hints, MsgOrder, OpFlags, Progress, Threading};
pub use info::{FabricInfo, Info, MrMode};
pub use mr::{Mr, MrAccess, MrAttr, MrEp};
pub use progress::ProgressHandle;
pub use safe::{NotThreadSafe, SafeAv, SafeCntr, SafeCq, SafeDomain, SafeEp};
pub use sep::{rx_addr, ScalableEp, SepRx, SepTx};
pub use srx::Srx;
