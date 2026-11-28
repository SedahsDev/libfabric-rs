// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Low-level Rust bindings for libfabric (Open Fabrics Interfaces).
//!
//! Generated from the libfabric headers (`rdma/fabric.h` and the
//! `rdma/fi_*.h` API sub-headers, see `wrapper.h`) via bindgen, with the
//! generated bindings **committed** as [`bindings`]: a build never needs
//! bindgen to produce matching output — but it DOES always need a C
//! compiler, because `build.rs` compiles `shim.c` (the extern wrappers
//! around libfabric's static-inline ops-table dispatch that bindgen
//! cannot translate). Set
//! `FI_GENERATE_BINDINGS=1` to regenerate into `OUT_DIR` against the
//! libfabric found via `FI_PREFIX` (default: `$HOME/opt/libfabric`, then
//! `/usr`, then pkg-config).
//!
//! This is a raw `*-sys` crate: everything here is `unsafe` C in Rust
//! clothing, with C types and C semantics. For a usable surface see the
//! `libfabric-rs` crate. The bindings are version-guarded: the headers
//! must advertise libfabric API 1.22 (the committed bindings were
//! generated from 1.22.0 headers).
//!
//! No rustdoc beyond this module docs: the bindings themselves are
//! generated code (charter: "no claim the binary contradicts" starts with
//! not hand-writing promises next to bindgen output).

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
// `unnecessary_transmutes` only exists in newer compilers; older ones (MSRV)
// warn about the unknown lint name, so allow that too (ucx-sys pattern).
#![allow(unknown_lints)]
#![allow(unnecessary_transmutes)]
#![allow(clippy::upper_case_acronyms)]

pub mod bindings {
    // Generated code (bindgen). It triggers doc-lints (missing SAFETY
    // sections on __IncompleteArrayField) and type_complexity (the ops-table
    // fn-pointer signatures) that are not ours to fix; the crate's honest
    // unsafe lives in libfabric-rs's wrappers, not here.
    #![allow(clippy::missing_safety_doc, clippy::type_complexity)]

    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
