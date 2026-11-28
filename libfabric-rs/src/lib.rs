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
//! regions, `fi_mr_reg`/`fi_mr_regattr`), [`rma`] (one-sided writes
//! and reads, `fi_write`/`fi_read`/`fi_inject_write`) and [`atomic`]
//! (remote atomics, `fi_atomic`/`fi_fetch_atomic`/
//! `fi_compare_atomic` + validity probes). Later PRs add counters,
//! scalable endpoints and more per the charter's v1 scope.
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
//! that at its own audited boundary, not through safe code here. When
//! per-model wrappers arrive (the `FI_THREAD_COMPLETION`/`FI_THREAD_DOMAIN`
//! equivalents of ucx-rs's `MtWorker`), each one will state in its SAFETY
//! docs which promise it keeps and why.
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
//! assert_sync::<Ep<'static, 'static, 'static, 'static>>();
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
//! # Completion semantics (honest docs, no papering over)
//!
//! libfabric is request/CQ-based, unlike UCX's status-return calls: data
//! operations queue completions that the application must read from
//! completion queues (or counters). No wrapper in this crate hides
//! that behind a synchronous-looking return. The reading surface is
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
//! completion is read); `inject_write` produces **no** send completion,
//! exactly like `tinject`. The memory-region ([`mr::Mr`]) and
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
pub mod cq;
pub mod domain;
pub mod ep;
pub mod error;
pub mod fabric;
pub mod info;
pub mod mr;
pub mod rma;

#[cfg(test)]
mod threading_assert;

#[cfg(test)]
mod testing;

pub use atomic::{AtomicElem, AtomicOp, CompareAtomicOp, FetchAtomicOp};
pub use av::{Av, AvAttr, AvType, FiAddr, FI_ADDR_NOTAVAIL, FI_ADDR_UNSPEC};
pub use cq::{Cq, CqAttr, CqErrEntry, CqFormat, TaggedEntry};
pub use domain::Domain;
pub use ep::Ep;
pub use error::Error;
pub use fabric::Fabric;
pub use info::{FabricInfo, Info};
pub use mr::{Mr, MrAccess, MrAttr};
