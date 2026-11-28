// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Rust bindings for libfabric (Open Fabrics Interfaces).
//!
//! This crate is the safe-as-possible surface over the raw `fi-sys`
//! bindings: [`info`] (provider enumeration via `fi_getinfo`), [`fabric`]
//! (`fi_fabric`) and [`domain`] (`fi_domain`). Later PRs add endpoints,
//! AVs, CQs, tagged messaging, RMA and atomics per the charter's v1 scope.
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
//! # Completion semantics (honest docs, no papering over)
//!
//! libfabric is request/CQ-based, unlike UCX's status-return calls: data
//! operations queue completions that the application must read from
//! completion queues (or counters). No wrapper in this crate will hide
//! that behind a synchronous-looking return; the CQ reading surface
//! (later PR) will model completion reading explicitly, and every
//! operation's docs will state its completion mechanism.
//!
//! # Version
//!
//! This scaffold targets libfabric API **1.22** (charter baseline), the
//! version Beast and Spark run. The `fi-sys` build script rejects any
//! other header API version at build time.

pub mod domain;
pub mod error;
pub mod fabric;
pub mod info;

#[cfg(test)]
mod threading_assert;

pub use domain::Domain;
pub use error::Error;
pub use fabric::Fabric;
pub use info::{FabricInfo, Info};
