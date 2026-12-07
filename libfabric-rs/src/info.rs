// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Provider enumeration: `fi_getinfo` / `fi_info`.
//!
//! [`FabricInfo`] owns the list of provider records returned by one
//! `fi_getinfo` call (freed with `fi_freeinfo` on drop);
//! [`FabricInfo::iter`] borrows the records as [`Info`] nodes.

use crate::error::{check, Error};
use crate::hints::{Hints, MsgOrder, OpFlags, Progress, Threading};
use std::ffi::CStr;
use std::marker::PhantomData;

/// The memory-registration mode bits (`fi_domain_attr.mr_mode`, the
/// `FI_MR_*` bits of fi_mr(3) / fi_domain(3)): a set assembled with `|`
/// from the associated constants below.
///
/// These bits are the *negotiation channel* between application and
/// provider, and the exact protocol is fi_mr(3)'s (quoted):
///
/// > "The following mr_mode bits are provided as input into fi_getinfo.
/// > If a provider requires the behavior defined for an mr_mode bit, it
/// > will leave the bit set on output to fi_getinfo. Otherwise, the
/// > provider can clear the bit to indicate that the behavior is not
/// > needed. By setting an mr_mode bit, the application has agreed to
/// > adjust its behavior as indicated. Importantly, applications that
/// > choose to support an mr_mode must be prepared to handle the case
/// > where the mr_mode is not required. A provider will clear an
/// > mr_mode bit if it is not needed."
///
/// So: **set on input = the application ACKs the behavior** (agrees to
/// perform the extra steps the bit defines), and **set on output = the
/// provider REQUIRES it**. Bits the provider does not need come back
/// cleared, which is why an application that acked a bit must also work
/// when it is absent ([`MrMode::contains`] on the returned
/// [`Info::mr_mode`] is the check). Providers whose *required* bits
/// exceed what the hints acked are filtered out of the result entirely
/// (`-FI_ENODATA` for that provider, fi_getinfo(3)).
///
/// The compatibility values [`MrMode::BASIC`] and [`MrMode::SCALABLE`]
/// (libfabric ≤ 1.4 encodings, deprecated but still honored) are NOT
/// combinable with the bits — fi_mr(3): "FI_MR_BASIC must be set alone
/// and not paired with mr_mode bits", and unlike the bits, "if
/// FI_MR_BASIC is set on input to fi_getinfo(), it will not be cleared
/// by the provider" (it *forces* basic registration; probed on 1.22.0
/// `tcp;ofi_rxm`: a `FI_MR_BASIC` hint comes back as `FI_MR_BASIC`).
/// An all-zero value is `FI_MR_UNSPEC` — per fi_domain(3) it "may be
/// used to indicate support for any registration mode".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MrMode(u32);

impl MrMode {
    /// `FI_MR_BASIC` (1): the deprecated ≤ 1.4 encoding that *forces*
    /// basic registration when set as a hint. Equivalent in behavior to
    /// `FI_MR_VIRT_ADDR | FI_MR_ALLOCATED | FI_MR_PROV_KEY` (fi_mr(3)),
    /// but must be passed alone and is not cleared by the provider.
    /// Prefer the explicit bits for new code.
    pub const BASIC: MrMode = MrMode(fi_sys::bindings::fi_mr_mode::FI_MR_BASIC as u32);
    /// `FI_MR_SCALABLE` (2): the deprecated ≤ 1.4 encoding for scalable
    /// registration; the default behavior since 1.5 when no bits are
    /// set. Must not be combined with other bits.
    pub const SCALABLE: MrMode = MrMode(fi_sys::bindings::fi_mr_mode::FI_MR_SCALABLE as u32);
    /// `FI_MR_LOCAL`: all data buffers touched by the local hardware
    /// must be registered and a valid `desc` passed into applicable
    /// data transfer operations (fi_mr(3)).
    pub const LOCAL: MrMode = MrMode(fi_sys::bindings::FI_MR_LOCAL);
    /// `FI_MR_RAW`: keys are raw — the application must use
    /// `fi_mr_raw_attr()` locally and `fi_mr_map_raw()` at the peer
    /// before targeting the region (fi_mr(3).
    pub const RAW: MrMode = MrMode(fi_sys::bindings::FI_MR_RAW);
    /// `FI_MR_VIRT_ADDR`: peers address the region by its virtual
    /// address (plus offset), not by a 0-based offset into the
    /// registered range — addressing data must be exchanged with peers
    /// (fi_mr(3).
    pub const VIRT_ADDR: MrMode = MrMode(fi_sys::bindings::FI_MR_VIRT_ADDR);
    /// `FI_MR_ALLOCATED`: registered ranges must be backed by physical
    /// pages at registration time, and the virtual↔physical mapping
    /// must not change (no `free()` of a registered MR) while the MR
    /// lives (fi_mr(3). CXI requires this unless ODP is enabled
    /// (fi_cxi(7)).
    pub const ALLOCATED: MrMode = MrMode(fi_sys::bindings::FI_MR_ALLOCATED);
    /// `FI_MR_PROV_KEY`: the provider does NOT support
    /// application-requested keys — it assigns its own, returned by
    /// `fi_mr_key()`, and `fi_mr_attr.requested_key` is ignored
    /// (fi_mr(3). The one bit an openshmem-style client-key transport
    /// must NOT ack: a provider that requires it cannot honor
    /// `requested_key` at all.
    pub const PROV_KEY: MrMode = MrMode(fi_sys::bindings::FI_MR_PROV_KEY);
    /// `FI_MR_MMU_NOTIFY`: the application must notify the provider
    /// (`fi_mr_refresh()`) that physical pages back the region before
    /// it is accessed by a data transfer (fi_mr(3).
    pub const MMU_NOTIFY: MrMode = MrMode(fi_sys::bindings::FI_MR_MMU_NOTIFY);
    /// `FI_MR_RMA_EVENT`: memory regions associated with RMA events or
    /// completion counters must be created with the `FI_RMA_EVENT`
    /// flag, are born disabled, and must be enabled with
    /// `fi_mr_enable()` after all counter bindings (fi_mr(3).
    pub const RMA_EVENT: MrMode = MrMode(fi_sys::bindings::FI_MR_RMA_EVENT);
    /// `FI_MR_ENDPOINT`: the provider associates memory regions with
    /// **endpoints** rather than domains — MRs are created in a
    /// disabled state, must be bound to an endpoint (`fi_mr_bind()`)
    /// and then enabled (`fi_mr_enable()`) before use (fi_mr(3)). CXI
    /// (Slingshot) requires this bit (fi_cxi(7): "The provider
    /// implements scalable memory registration. The provider requires
    /// FI_MR_ENDPOINT"). The data-path handling this crate grows for it
    /// is [`crate::mr::Mr::bind_ep`].
    pub const ENDPOINT: MrMode = MrMode(fi_sys::bindings::FI_MR_ENDPOINT);
    /// `FI_MR_HMEM`: device-allocated buffers must be registered via
    /// `fi_mr_regattr` with the `iface`/`device` fields filled out
    /// (fi_mr(3); tied to the `FI_HMEM` capability).
    pub const HMEM: MrMode = MrMode(fi_sys::bindings::FI_MR_HMEM);
    /// `FI_MR_COLLECTIVE`: buffers used in collective operations must
    /// be registered with the `FI_COLLECTIVE` flag (fi_mr(3); tied to
    /// the `FI_COLLECTIVE` capability).
    pub const COLLECTIVE: MrMode = MrMode(fi_sys::bindings::FI_MR_COLLECTIVE);

    /// The raw `fi_domain_attr.mr_mode` value (the `FI_MR_*` bits).
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The bit set from a raw `mr_mode` value. Values with bits this
    /// 1.22 surface does not name are preserved verbatim in `bits()`
    /// (never silently dropped).
    pub const fn from_bits(bits: u32) -> MrMode {
        MrMode(bits)
    }

    /// `FI_MR_UNSPEC` (0): per fi_domain(3), "may be used to indicate
    /// support for any registration mode".
    pub const UNSPEC: MrMode = MrMode(0);

    /// True when every bit set in `other` is also set here.
    pub const fn contains(self, other: MrMode) -> bool {
        self.0 & other.0 == other.0
    }

    /// True when any bit of `other` is set here.
    pub const fn intersects(self, other: MrMode) -> bool {
        self.0 & other.0 != 0
    }

    /// True for the deprecated `FI_MR_BASIC` encoding (the value 1
    /// alone, not combinable with the bits).
    pub const fn is_basic(self) -> bool {
        self.0 == fi_sys::bindings::fi_mr_mode::FI_MR_BASIC as u32
    }

    /// True for the deprecated `FI_MR_SCALABLE` encoding (the value 2
    /// alone).
    pub const fn is_scalable(self) -> bool {
        self.0 == fi_sys::bindings::fi_mr_mode::FI_MR_SCALABLE as u32
    }
}

impl std::ops::BitOr for MrMode {
    type Output = MrMode;
    fn bitor(self, rhs: MrMode) -> MrMode {
        MrMode(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for MrMode {
    fn bitor_assign(&mut self, rhs: MrMode) {
        self.0 |= rhs.0;
    }
}

/// Decoded like the probe output (`FI_MR_ENDPOINT|FI_MR_ALLOCATED`),
/// so logs on any host can be compared against `probes/cxi_mode_probe.c`
/// without a decoding table.
impl std::fmt::Display for MrMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_basic() {
            return write!(f, "FI_MR_BASIC");
        }
        if self.is_scalable() {
            return write!(f, "FI_MR_SCALABLE");
        }
        if self.0 == 0 {
            return write!(f, "FI_MR_UNSPEC");
        }
        let mut first = true;
        let mut bit =
            |f: &mut std::fmt::Formatter<'_>, name: &str, set: bool| -> std::fmt::Result {
                if set {
                    if !first {
                        write!(f, "|")?;
                    }
                    first = false;
                    write!(f, "{name}")
                } else {
                    Ok(())
                }
            };
        bit(f, "FI_MR_LOCAL", self.intersects(MrMode::LOCAL))?;
        bit(f, "FI_MR_RAW", self.intersects(MrMode::RAW))?;
        bit(f, "FI_MR_VIRT_ADDR", self.intersects(MrMode::VIRT_ADDR))?;
        bit(f, "FI_MR_ALLOCATED", self.intersects(MrMode::ALLOCATED))?;
        bit(f, "FI_MR_PROV_KEY", self.intersects(MrMode::PROV_KEY))?;
        bit(f, "FI_MR_MMU_NOTIFY", self.intersects(MrMode::MMU_NOTIFY))?;
        bit(f, "FI_MR_RMA_EVENT", self.intersects(MrMode::RMA_EVENT))?;
        bit(f, "FI_MR_ENDPOINT", self.intersects(MrMode::ENDPOINT))?;
        bit(f, "FI_MR_HMEM", self.intersects(MrMode::HMEM))?;
        bit(f, "FI_MR_COLLECTIVE", self.intersects(MrMode::COLLECTIVE))?;
        // Anything the 1.22 surface does not name: hex, never dropped.
        let named = MrMode::LOCAL.0
            | MrMode::RAW.0
            | MrMode::VIRT_ADDR.0
            | MrMode::ALLOCATED.0
            | MrMode::PROV_KEY.0
            | MrMode::MMU_NOTIFY.0
            | MrMode::RMA_EVENT.0
            | MrMode::ENDPOINT.0
            | MrMode::HMEM.0
            | MrMode::COLLECTIVE.0;
        let unknown = self.0 & !named;
        if unknown != 0 {
            if !first {
                write!(f, "|")?;
            }
            write!(f, "0x{unknown:x}")?;
        }
        Ok(())
    }
}

/// The list of providers matching a query: the `fi_info` linked list
/// returned by one `fi_getinfo` call.
///
/// SAFETY: this type KEEPS sole ownership of the whole `fi_info` list
/// (the head pointer returned by `fi_getinfo`); nothing else may free it
/// or mutate the list structure. The CONTRACT of every accessor is that
/// it only reads fields libfabric filled in. It is pinned `!Send +
/// !Sync` (charter discipline, `src/threading_assert.rs`): no wrapper
/// here promises any FI_THREAD_* model, so safe code must not move or
/// share it.
pub struct FabricInfo {
    head: *mut fi_sys::bindings::fi_info,
}

impl FabricInfo {
    /// Enumerate providers: `fi_getinfo(NULL, NULL, NULL, 0, NULL)` — no
    /// node/service, no hints, every provider that accepts the default
    /// capability set. Returns `-FI_ENODATA` as an error when no provider
    /// matches; treat an `Ok` list as non-empty.
    pub fn get() -> Result<FabricInfo, Error> {
        FabricInfo::query(std::ptr::null())
    }

    /// Enumerate providers requiring capability bits (`fi_getinfo` with
    /// hints whose `caps` are exactly `caps`, everything else default).
    /// This is how a caller that will post RMA or atomic operations
    /// selects providers that implement them: verified on 1.22.0
    /// `tcp;ofi_rxm`, the HINTLESS record advertises caps without
    /// `FI_ATOMICS` (0x…13f0e) while the caps-hinted query returns
    /// records with `FI_RMA | FI_ATOMICS` set (0x…13f1e).
    ///
    /// `caps` uses the `FI_*` capability bits (`FI_MSG`, `FI_TAGGED`,
    /// `FI_RMA`, `FI_ATOMICS`, ...). Returns `-FI_ENODATA` when no
    /// provider matches.
    pub fn get_with_caps(caps: u64) -> Result<FabricInfo, Error> {
        // A thin wrapper: the same zeroed fi_allocinfo hint with only
        // `caps` set, freed after the query (Hints' Drop) — the exact
        // hint this function built inline before the Hints builder.
        FabricInfo::get_with_hints(&Hints::new().caps(caps))
    }

    /// Negotiate providers for `caps` and the memory-registration
    /// behaviors the application supports
    /// (`fi_getinfo` with hints whose `caps` are `caps` and whose
    /// `domain_attr.mr_mode` is `supported_mr_modes`).
    ///
    /// This is the fi_mr(3) ACK path, verbatim: "By setting an mr_mode
    /// bit, the application has agreed to adjust its behavior as
    /// indicated" — every bit set in `supported_mr_modes` is a behavior
    /// the caller promises to perform (register before local use for
    /// `FI_MR_LOCAL`, exchange virtual addresses for `FI_MR_VIRT_ADDR`,
    /// bind-then-enable for `FI_MR_ENDPOINT`, ...). Providers then keep
    /// the bits they *require* and clear the rest ("A provider will
    /// clear an mr_mode bit if it is not needed"), so on the returned
    /// records [`Info::mr_mode`] is always a subset of
    /// `supported_mr_modes`; a provider that requires a bit the caller
    /// did not ack is filtered out of the list with `-FI_ENODATA` for
    /// that provider (fi_getinfo(3)). Bits that remain set are the
    /// provider's requirements — an application must keep working
    /// when an acked bit comes back cleared ("applications that choose
    /// to support an mr_mode must be prepared to handle the case where
    /// the mr_mode is not required").
    ///
    /// The CXI (Slingshot) portability example: fi_cxi(7) — "The
    /// provider implements scalable memory registration. The provider
    /// requires FI_MR_ENDPOINT. FI_MR_ALLOCATED is required if ODP in
    /// not enabled or not desired. Client specified 32-bit MR keys are
    /// the default unless FI_MR_PROV_KEY is specified" — so an
    /// application that binds its MRs to an endpoint
    /// ([`crate::mr::Mr::bind_ep`]) and uses client keys acks at least
    /// `FI_MR_ENDPOINT | FI_MR_ALLOCATED`, and one that needs its own
    /// `requested_key` honored acks everything EXCEPT
    /// `FI_MR_PROV_KEY`. What CXI actually returns on hardware is
    /// measured by `probes/cxi_mode_probe.c` (no Cassini NIC on the
    /// dev machine — that part is target-verified, see the README).
    ///
    /// An empty `supported_mr_modes` is `FI_MR_UNSPEC` — per
    /// fi_domain(3) it "may be used to indicate support for any
    /// registration mode". `caps` uses the `FI_*` capability bits.
    /// Returns `-FI_ENODATA` when no provider matches.
    pub fn get_negotiated(caps: u64, supported_mr_modes: MrMode) -> Result<FabricInfo, Error> {
        // A thin wrapper: the zeroed fi_allocinfo hint with exactly the
        // caps + acked mr_mode pair set, as before the Hints builder.
        FabricInfo::get_with_hints(&Hints::new().caps(caps).mr_mode(supported_mr_modes))
    }

    /// Enumerate providers matching `hints` (`fi_getinfo` with the
    /// hints' `fi_info`). The returned records carry the GRANTED
    /// attributes, which can differ from the hints: read them with
    /// [`Info::threading`], [`Info::data_progress`],
    /// [`Info::tx_op_flags`], [`Info::tx_msg_order`], ... before relying
    /// on a hinted behaviour.
    ///
    /// Returns `-FI_ENODATA` as an error when no provider accepts the
    /// hints (for example a provider name that does not exist, or
    /// `MsgOrder::RAW | MsgOrder::WAW` with `FI_ATOMICS` caps on
    /// `tcp;ofi_rxm`, which fi_rxm(7) cannot support).
    pub fn get_with_hints(hints: &Hints) -> Result<FabricInfo, Error> {
        FabricInfo::query(hints.as_ptr())
    }

    fn query(hints: *const fi_sys::bindings::fi_info) -> Result<FabricInfo, Error> {
        let mut head: *mut fi_sys::bindings::fi_info = std::ptr::null_mut();
        // SAFETY: `version` is the API this crate was COMPILED AGAINST —
        // hardcoded from the bindings' own version macros, per fi_setup(7):
        // the application must pass the version it was written for, because
        // this argument selects the struct FORMAT of every returned fi_info
        // (fi_getinfo(3)). `fi_version()` would instead report the loaded
        // .so's runtime version — paired with the documented rpath caveat,
        // a different libfabric.so.1 could negotiate a struct layout these
        // 1.22 bindings do not describe. `head` is a valid out-pointer;
        // node/service are NULL ("match anything"); `hints` is NULL (the
        // hintless query) or the allocinfo struct of a live `Hints`
        // the caller borrows until this call returns (fi_getinfo only
        // reads it: `const struct fi_info *hints`). On failure head stays NULL.
        let compiled_against = {
            let major = fi_sys::bindings::FI_MAJOR_VERSION;
            let minor = fi_sys::bindings::FI_MINOR_VERSION;
            debug_assert_eq!(major, 1);
            debug_assert_eq!(minor, 22);
            (major << 16) | minor
        };
        let rc = unsafe {
            fi_sys::bindings::fi_getinfo(
                compiled_against,
                std::ptr::null(),
                std::ptr::null(),
                0,
                hints,
                &mut head,
            )
        };
        check(rc)?;
        assert!(!head.is_null(), "fi_getinfo returned 0 but a NULL list");
        Ok(FabricInfo { head })
    }

    /// Iterate the providers in the list, in `fi_getinfo`'s priority order.
    pub fn iter(&self) -> impl Iterator<Item = Info<'_>> {
        let mut next = self.head;
        std::iter::from_fn(move || {
            if next.is_null() {
                None
            } else {
                // SAFETY: `next` is a node of the list this FabricInfo
                // owns; the nodes stay alive as long as `self` (freed only
                // in Drop), and the borrow in Info<'_> is what enforces it.
                let node = unsafe { &*next };
                next = node.next;
                Some(Info {
                    ptr: node as *const _,
                    _list: PhantomData,
                })
            }
        })
    }

    /// Number of providers in the list.
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// True only for a query that matched no provider (cannot happen for
    /// [`FabricInfo::get()`], which errors on the empty match).
    pub fn is_empty(&self) -> bool {
        self.head.is_null()
    }

    /// The first (highest-priority) provider record.
    pub fn first(&self) -> Info<'_> {
        self.iter().next().expect("FabricInfo list is empty")
    }
}

impl Drop for FabricInfo {
    fn drop(&mut self) {
        if !self.head.is_null() {
            // SAFETY: self.head is the pointer fi_getinfo returned and
            // this type's invariant is that it is freed exactly once, here.
            unsafe { fi_sys::bindings::fi_freeinfo(self.head) };
            self.head = std::ptr::null_mut();
        }
    }
}

/// One provider record, borrowed from a [`FabricInfo`] list.
///
/// SAFETY: this type KEEPS nothing — it borrows a `fi_info` node owned
/// by the parent list, and the `'a` lifetime pins the node to it. The
/// CONTRACT of every accessor is that it only reads fields libfabric
/// filled in, never mutates them. Pinned `!Send + !Sync` like every
/// handle in this crate (see the crate docs).
pub struct Info<'a> {
    ptr: *const fi_sys::bindings::fi_info,
    _list: PhantomData<&'a ()>,
}

impl Info<'_> {
    /// The provider that produced this record, e.g. `"tcp"` or `"shm"`.
    pub fn provider(&self) -> &str {
        self.cstr(self.fabric_attr().prov_name)
    }

    /// The fabric name (may be empty for unnamed fabrics).
    pub fn fabric_name(&self) -> &str {
        self.cstr(self.fabric_attr().name)
    }

    /// The domain name, e.g. the interface or device this record targets.
    pub fn domain_name(&self) -> &str {
        // SAFETY: `domain_attr_ptr` is the node's non-NULL domain_attr;
        // `name` is a plain pointer field, read through the raw pointer.
        self.cstr(unsafe { (*self.domain_attr_ptr()).name })
    }

    /// The endpoint type this record builds (`fi_info.ep_attr.type`):
    /// `FI_EP_MSG` (connected, needs the EQ/CM surface this crate has
    /// not wrapped), `FI_EP_RDM` (connectionless, AV-addressed — the
    /// type every endpoint in this crate is brought up on) or
    /// `FI_EP_DGRAM` (out of charter scope). Exposed as the raw
    /// `fi_ep_type` value; compare against
    /// `fi_sys::bindings::fi_ep_type::FI_EP_RDM`.
    ///
    /// The field is read as its raw integer ([`Info::ep_type_raw`]) and
    /// decoded, never read as the bindgen Rust enum, so an unknown
    /// value is not undefined behaviour.
    ///
    /// # Panics
    ///
    /// If the record carries an endpoint type outside the 1.22 set
    /// (`UNSPEC`/`MSG`/`DGRAM`/`RDM`), e.g. from a newer provider. Use
    /// [`Info::ep_type_raw`] for a total read. (The signature is kept
    /// for API compatibility; the old body read the enum directly.)
    pub fn ep_type(&self) -> fi_sys::bindings::fi_ep_type {
        use fi_sys::bindings::fi_ep_type as t;
        match self.ep_type_raw() {
            x if x == t::FI_EP_UNSPEC as u32 => t::FI_EP_UNSPEC,
            x if x == t::FI_EP_MSG as u32 => t::FI_EP_MSG,
            x if x == t::FI_EP_DGRAM as u32 => t::FI_EP_DGRAM,
            x if x == t::FI_EP_RDM as u32 => t::FI_EP_RDM,
            other => panic!(
                "fi_info.ep_attr.type = {other} is not a libfabric 1.22 endpoint type; \
                 use Info::ep_type_raw"
            ),
        }
    }

    /// The raw `fi_info.ep_attr.type` value (total: any `u32`).
    /// `fi_sys::bindings::fi_ep_type::FI_EP_RDM as u32` and friends name
    /// the 1.22 values.
    pub fn ep_type_raw(&self) -> u32 {
        let p = self.info().ep_attr;
        assert!(!p.is_null(), "fi_info.ep_attr is NULL");
        // SAFETY: `p` is the node's live, non-NULL ep_attr; `type_` is
        // a #[repr(u32)] enum field read as raw u32 through the raw
        // pointer, so no reference to a possibly-invalid enum exists.
        unsafe { Info::raw_u32(std::ptr::addr_of!((*p).type_)) }
    }

    /// The capability bits this record advertises (`fi_info.caps`) as
    /// the raw FI_* bit set (`FI_MSG`, `FI_TAGGED`, `FI_RMA`,
    /// `FI_ATOMICS`, ... — the `fi-sys` constants). Callers that will
    /// post RMA or atomic operations select records with those bits
    /// set: a record without the capability gives no promise that its
    /// endpoints accept the corresponding operations.
    pub fn caps(&self) -> u64 {
        self.info().caps
    }

    /// The memory-registration mode this record's domains require
    /// (`fi_domain_attr.mr_mode`), as typed bits ([`MrMode`]). On a
    /// record returned by [`FabricInfo::get`] / `get_with_caps` this is
    /// the provider's *unnegotiated* requirement set (probed 1.22.0:
    /// every installed provider reports `FI_MR_UNSPEC`, the scalable
    /// default); on a record returned by [`FabricInfo::get_negotiated`]
    /// every bit here was acked by the caller's hints and survived the
    /// provider's clearing — the bits that remain are what the domain
    /// WILL require (fi_mr(3): "If a provider requires the behavior
    /// defined for an mr_mode bit, it will leave the bit set on
    /// output to fi_getinfo").
    pub fn mr_mode(&self) -> MrMode {
        // SAFETY: as domain_name: a plain c_int field read through the
        // raw domain_attr pointer.
        MrMode::from_bits(unsafe { (*self.domain_attr_ptr()).mr_mode } as u32)
    }

    /// The MR key size this record's domains produce
    /// (`fi_domain_attr.mr_key_size`, in bytes). fi_domain(3):
    /// "Applications that request their own MR key must select a value
    /// within the range specified by this value" — CXI's
    /// client-specified keys are 32-bit (fi_cxi(7)), so a
    /// hardware-portable client key stays within 32 bits (e.g.
    /// openshmem-rs's `0x5EED_0001` heap key does). Probed 1.22.0
    /// `tcp;ofi_rxm`: 8.
    pub fn mr_key_size(&self) -> usize {
        // SAFETY: as domain_name: a plain usize field.
        unsafe { (*self.domain_attr_ptr()).mr_key_size }
    }

    /// The GRANTED threading model of this record's domains
    /// (`domain_attr.threading`). fi_getinfo(3) can raise a hint: on
    /// 1.22.0 `tcp;ofi_rxm` grants [`Threading::Safe`] for every
    /// threading hint, `Domain` and `Completion` included (`probes/progress_probes.md`
    /// S3). Read as a raw value, so an unexpected one is
    /// [`Threading::Other`], not undefined behaviour.
    pub fn threading(&self) -> Threading {
        // SAFETY: the threading field of the node's live domain_attr,
        // a #[repr(u32)] enum read as raw u32.
        Threading::from_raw(unsafe {
            Info::raw_u32(std::ptr::addr_of!((*self.domain_attr_ptr()).threading))
        })
    }

    /// The GRANTED data progress model (`domain_attr.data_progress`).
    /// 1.22.0 `tcp;ofi_rxm`: [`Progress::Manual`] by default,
    /// [`Progress::Auto`] when hinted. A granted `Auto` is a claim, not
    /// a measurement (plain `tcp` grants it and does not progress a
    /// passive target, `probes/progress_probes.md` S1).
    pub fn data_progress(&self) -> Progress {
        // SAFETY: as threading(): raw u32 read of a live enum field.
        Progress::from_raw(unsafe {
            Info::raw_u32(std::ptr::addr_of!((*self.domain_attr_ptr()).data_progress))
        })
    }

    /// The GRANTED control progress model
    /// (`domain_attr.control_progress`; 1.22.0 `tcp;ofi_rxm`:
    /// [`Progress::Auto`]).
    pub fn control_progress(&self) -> Progress {
        // SAFETY: as threading(): raw u32 read of a live enum field.
        Progress::from_raw(unsafe {
            Info::raw_u32(std::ptr::addr_of!(
                (*self.domain_attr_ptr()).control_progress
            ))
        })
    }

    /// The GRANTED default transmit operation flags
    /// (`tx_attr.op_flags`). When it contains
    /// [`OpFlags::DELIVERY_COMPLETE`], transmit completions on endpoints
    /// built from this record report target visibility, not local
    /// completion (`probes/progress_probes.md` Q1b).
    pub fn tx_op_flags(&self) -> OpFlags {
        OpFlags::from_bits(self.tx_attr().op_flags)
    }

    /// The GRANTED transmit message ordering (`tx_attr.msg_order`).
    pub fn tx_msg_order(&self) -> MsgOrder {
        MsgOrder::from_bits(self.tx_attr().msg_order)
    }

    /// The GRANTED receive message ordering (`rx_attr.msg_order`).
    pub fn rx_msg_order(&self) -> MsgOrder {
        MsgOrder::from_bits(self.rx_attr().msg_order)
    }

    /// The GRANTED transmit completion ordering (`tx_attr.comp_order`;
    /// 1.22.0 `tcp;ofi_rxm`: [`MsgOrder::NONE`]).
    pub fn tx_comp_order(&self) -> MsgOrder {
        MsgOrder::from_bits(self.tx_attr().comp_order)
    }

    /// The largest buffer an inject operation accepts
    /// (`tx_attr.inject_size`, bytes; 64 on 1.22.0 `tcp;ofi_rxm`).
    pub fn inject_size(&self) -> usize {
        self.tx_attr().inject_size
    }

    /// The raw `fi_info` pointer, for the crate-internal bootstrap calls
    /// (`fi_fabric`, `fi_domain`) that take attributes out of it.
    pub(crate) fn as_ptr(&self) -> *const fi_sys::bindings::fi_info {
        self.ptr
    }

    /// Raw `fi_fabric_attr` pointer for `Fabric::new` (`fi_fabric`).
    pub(crate) fn fabric_attr_ptr(&self) -> *mut fi_sys::bindings::fi_fabric_attr {
        let p = self.info().fabric_attr;
        assert!(!p.is_null(), "fi_info.fabric_attr is NULL");
        p
    }

    fn info(&self) -> &fi_sys::bindings::fi_info {
        // SAFETY: `ptr` was obtained from the owning list in
        // FabricInfo::iter, is never freed while the borrow lives, and is
        // only read here.
        unsafe { &*self.ptr }
    }

    /// SAFETY: libfabric fills every `fabric_attr`/`domain_attr` of a
    /// `fi_getinfo` result; the assert keeps a corrupt list honest
    /// instead of dereferencing NULL.
    fn fabric_attr(&self) -> &fi_sys::bindings::fi_fabric_attr {
        let p = self.info().fabric_attr;
        assert!(!p.is_null(), "fi_info.fabric_attr is NULL");
        unsafe { &*p }
    }

    /// The node's `fi_domain_attr`, as a RAW pointer on purpose: the
    /// struct holds three bindgen Rust enums (`threading`,
    /// `control_progress`, `data_progress`, plus `resource_mgmt` and
    /// `av_type`) whose values come from C. A value outside the 1.22
    /// set would make a `&fi_domain_attr` (or a copy of the struct)
    /// refer to an invalid Rust enum, so callers read single fields
    /// through this pointer, and the enum fields as raw `u32`
    /// ([`Info::raw_u32`]).
    fn domain_attr_ptr(&self) -> *const fi_sys::bindings::fi_domain_attr {
        let p = self.info().domain_attr;
        assert!(!p.is_null(), "fi_info.domain_attr is NULL");
        p
    }

    /// Read a `#[repr(u32)]` enum field as its raw value, never as the
    /// Rust enum (see [`Info::domain_attr_ptr`]).
    ///
    /// SAFETY contract: `field` points at a live, aligned 4-byte enum
    /// field of a struct owned by this record.
    unsafe fn raw_u32<T>(field: *const T) -> u32 {
        debug_assert_eq!(std::mem::size_of::<T>(), 4);
        field.cast::<u32>().read()
    }

    fn tx_attr(&self) -> &fi_sys::bindings::fi_tx_attr {
        // SAFETY: as info(): tx_attr is a sub-struct the list filled in
        // and owns for as long as the node lives; it holds only integer
        // fields, so a shared reference is valid for any C value.
        let p = self.info().tx_attr;
        assert!(!p.is_null(), "fi_info.tx_attr is NULL");
        unsafe { &*p }
    }

    fn rx_attr(&self) -> &fi_sys::bindings::fi_rx_attr {
        // SAFETY: as tx_attr (integer fields only).
        let p = self.info().rx_attr;
        assert!(!p.is_null(), "fi_info.rx_attr is NULL");
        unsafe { &*p }
    }

    /// SAFETY contract: libfabric fills C strings in fi_info with
    /// either NULL or NUL-terminated bytes; names are ASCII
    /// device/interface names in practice, and the conversion keeps the
    /// accessor honest if one ever is not UTF-8.
    fn cstr(&self, ptr: *const std::os::raw::c_char) -> &str {
        if ptr.is_null() {
            ""
        } else {
            // SAFETY: non-NULL points at a NUL-terminated string owned by
            // the fi_info node (alive for the borrow, per above).
            unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The typed MrMode bits are the fi-sys constants verbatim — a
    /// rename or renumber in the bindings must break this test, not
    /// silently pass through.
    #[test]
    fn mrmode_bit_values_match_fi_sys() {
        assert_eq!(
            MrMode::BASIC.bits(),
            fi_sys::bindings::fi_mr_mode::FI_MR_BASIC as u32
        );
        assert_eq!(
            MrMode::SCALABLE.bits(),
            fi_sys::bindings::fi_mr_mode::FI_MR_SCALABLE as u32
        );
        assert_eq!(MrMode::LOCAL.bits(), fi_sys::bindings::FI_MR_LOCAL);
        assert_eq!(MrMode::RAW.bits(), fi_sys::bindings::FI_MR_RAW);
        assert_eq!(MrMode::VIRT_ADDR.bits(), fi_sys::bindings::FI_MR_VIRT_ADDR);
        assert_eq!(MrMode::ALLOCATED.bits(), fi_sys::bindings::FI_MR_ALLOCATED);
        assert_eq!(MrMode::PROV_KEY.bits(), fi_sys::bindings::FI_MR_PROV_KEY);
        assert_eq!(
            MrMode::MMU_NOTIFY.bits(),
            fi_sys::bindings::FI_MR_MMU_NOTIFY
        );
        assert_eq!(MrMode::RMA_EVENT.bits(), fi_sys::bindings::FI_MR_RMA_EVENT);
        assert_eq!(MrMode::ENDPOINT.bits(), fi_sys::bindings::FI_MR_ENDPOINT);
        assert_eq!(MrMode::HMEM.bits(), fi_sys::bindings::FI_MR_HMEM);
        assert_eq!(
            MrMode::COLLECTIVE.bits(),
            fi_sys::bindings::FI_MR_COLLECTIVE
        );
        assert_eq!(MrMode::UNSPEC.bits(), 0);
        assert!(MrMode::BASIC.is_basic());
        assert!(MrMode::SCALABLE.is_scalable());
        assert!(!MrMode::ENDPOINT.is_basic());
    }

    /// Display decodes exactly like the committed probe
    /// (probes/cxi_mode_probe.c) prints mr_mode, so a CXI host's
    /// probe output and a wrapper log can be diffed by eye. The
    /// fabricated values here include bits no installed provider
    /// returns — the decode is what is under test, not any provider.
    #[test]
    fn mrmode_display_decodes_like_the_probe() {
        assert_eq!(MrMode::UNSPEC.to_string(), "FI_MR_UNSPEC");
        assert_eq!(MrMode::BASIC.to_string(), "FI_MR_BASIC");
        assert_eq!(MrMode::SCALABLE.to_string(), "FI_MR_SCALABLE");
        // The CXI shape fi_cxi(7) describes (measured on target by
        // the probe; fabricated here for the decode only). Bits print
        // in ascending numeric order — the same canonical order
        // probes/cxi_mode_probe.c decodes with.
        let cxi_like = MrMode::ENDPOINT | MrMode::ALLOCATED;
        assert_eq!(cxi_like.to_string(), "FI_MR_ALLOCATED|FI_MR_ENDPOINT");
        // A mode value with a bit this 1.22 surface does not name:
        // printed hex, never dropped (mr_mode values from a newer
        // libfabric must not decode to a lie).
        let unknown = MrMode::ENDPOINT | MrMode::from_bits(1 << 20);
        assert_eq!(unknown.to_string(), "FI_MR_ENDPOINT|0x100000");
    }

    /// The subset logic the negotiation contract rests on, exercised
    /// on fabricated mode values (the CXI-shaped check the wrapper
    /// docs prescribe): a returned requirement set is acceptable iff
    /// every bit was acked; a bit the app did not ack makes the
    /// provider unusable, whatever else matches.
    #[test]
    fn mrmode_subset_logic_accepts_only_acked_bits() {
        let supported = MrMode::LOCAL
            | MrMode::VIRT_ADDR
            | MrMode::ALLOCATED
            | MrMode::PROV_KEY
            | MrMode::MMU_NOTIFY
            | MrMode::ENDPOINT;
        // CXI-shaped return (fi_cxi(7): ENDPOINT required,
        // ALLOCATED unless ODP, client keys): accepted.
        let cxi_return = MrMode::ENDPOINT | MrMode::ALLOCATED;
        assert!(supported.contains(cxi_return));
        assert!(!cxi_return.contains(MrMode::ENDPOINT | MrMode::HMEM));
        // A provider demanding FI_MR_HMEM the app did not ack: out.
        let demanding = cxi_return | MrMode::HMEM;
        assert!(!supported.contains(demanding));
        assert!(supported.intersects(demanding));
        // Everything acked is fine, nothing acked accepts the empty
        // requirement set (FI_MR_UNSPEC).
        assert!(supported.contains(MrMode::UNSPEC));
        assert!(!MrMode::UNSPEC.intersects(cxi_return));
    }

    /// The real ACK negotiation: hint every bit this crate names and
    /// the returned records' mr_mode must be a SUBSET of the acked
    /// set (fi_mr(3): "A provider will clear an mr_mode bit if it is
    /// not needed"). On the 1.22.0 Beast install every enumerated
    /// provider comes back with mr_mode 0 (shm and sm2 included) —
    /// inside the ack set; the assertion is the contract, so it
    /// holds on any install.
    #[test]
    fn getinfo_negotiated_returns_subset_of_acked_bits() {
        let acked = MrMode::LOCAL
            | MrMode::RAW
            | MrMode::VIRT_ADDR
            | MrMode::ALLOCATED
            | MrMode::PROV_KEY
            | MrMode::MMU_NOTIFY
            | MrMode::RMA_EVENT
            | MrMode::ENDPOINT
            | MrMode::HMEM
            | MrMode::COLLECTIVE;
        let list = FabricInfo::get_negotiated(0, acked).expect("negotiated fi_getinfo failed");
        assert!(!list.is_empty());
        for info in list.iter() {
            assert!(
                acked.contains(info.mr_mode()),
                "provider {} returned mr_mode {} outside the acked set {}",
                info.provider(),
                info.mr_mode(),
                acked
            );
            assert!(
                (1..=8).contains(&info.mr_key_size()),
                "provider {} mr_key_size {} outside 1..=8",
                info.provider(),
                info.mr_key_size()
            );
        }
    }

    /// A minimal CXI-shaped ACK (endpoint-scoped MRs, allocated
    /// buffers, no provider keys) still lists the scalable-default
    /// providers: they clear the bits they do not need (probed
    /// 1.22.0 tcp;ofi_rxm: full-ack and ENDPOINT|ALLOCATED-only hints
    /// both return mr_mode 0 records). This is the exact hint shape
    /// an openshmem-style client-key transport would use on Slingshot.
    #[test]
    fn getinfo_negotiated_endpoint_ack_still_lists_scalable_providers() {
        let cxi_shaped = MrMode::ENDPOINT | MrMode::ALLOCATED;
        let list = FabricInfo::get_negotiated(0, cxi_shaped)
            .expect("CXI-shaped negotiated fi_getinfo failed");
        assert!(
            !list.is_empty(),
            "no provider accepted the ENDPOINT|ALLOCATED ack — the \
             scalable-default providers should clear the bits"
        );
        for info in list.iter() {
            assert!(
                cxi_shaped.contains(info.mr_mode()),
                "provider {} returned mr_mode {} outside ENDPOINT|ALLOCATED",
                info.provider(),
                info.mr_mode()
            );
        }
    }

    /// FI_MR_BASIC forcing: the deprecated compat value is NOT
    /// cleared by the provider (fi_mr(3): "if FI_MR_BASIC is set on
    /// input to fi_getinfo(), it will not be cleared by the
    /// provider"). Probed 1.22.0: tcp and tcp;ofi_rxm both accept a
    /// BASIC hint and return BASIC records.
    #[test]
    fn getinfo_negotiated_basic_mode_round_trips_uncleared() {
        let list = FabricInfo::get_negotiated(0, MrMode::BASIC)
            .expect("BASIC-negotiated fi_getinfo failed");
        assert!(!list.is_empty());
        for info in list.iter() {
            assert!(
                info.mr_mode().is_basic(),
                "provider {} cleared or altered the FI_MR_BASIC hint (got {})",
                info.provider(),
                info.mr_mode()
            );
        }
    }

    /// The backend caps openshmem-rs hints with (and the probe used).
    fn rma_caps() -> u64 {
        (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64
            | (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64
    }

    /// Every Hints knob set at once, read back as GRANTED values on
    /// `tcp;ofi_rxm` (the values asserted were measured on 1.22.0
    /// first: threading SAFE, AUTO data progress granted when hinted,
    /// DELIVERY_COMPLETE echoed, the RMA ordering classes granted).
    #[test]
    fn hints_round_trip_every_knob_on_rxm() {
        let acked = MrMode::ENDPOINT | MrMode::ALLOCATED;
        let order = MsgOrder::RMA_RAW | MsgOrder::RMA_WAW;
        let hints = Hints::new()
            .caps(rma_caps())
            .mr_mode(acked)
            .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
            .provider("tcp;ofi_rxm")
            .threading(Threading::Safe)
            .data_progress(Progress::Auto)
            .control_progress(Progress::Auto)
            .tx_op_flags(OpFlags::DELIVERY_COMPLETE)
            .msg_order(order);
        let list = FabricInfo::get_with_hints(&hints).expect("rxm with every knob");
        assert!(!list.is_empty());
        for info in list.iter() {
            assert_eq!(info.provider(), "tcp;ofi_rxm");
            assert_eq!(info.caps() & rma_caps(), rma_caps());
            assert!(acked.contains(info.mr_mode()), "mr_mode {}", info.mr_mode());
            assert_eq!(
                info.ep_type() as u32,
                fi_sys::bindings::fi_ep_type::FI_EP_RDM as u32
            );
            assert_eq!(info.threading(), Threading::Safe);
            assert_eq!(info.data_progress(), Progress::Auto);
            assert_eq!(info.control_progress(), Progress::Auto);
            assert!(
                info.tx_op_flags().contains(OpFlags::DELIVERY_COMPLETE),
                "tx_op_flags {}",
                info.tx_op_flags()
            );
            assert!(
                info.tx_msg_order().contains(order),
                "tx {}",
                info.tx_msg_order()
            );
            assert!(
                info.rx_msg_order().contains(order),
                "rx {}",
                info.rx_msg_order()
            );
            // rxm grants no completion ordering (measured: FI_ORDER_NONE).
            assert_eq!(info.tx_comp_order(), MsgOrder::NONE);
            assert!(info.inject_size() > 0);
        }
    }

    /// Without progress/op-flag hints, rxm's grant is MANUAL data
    /// progress, no default completion level (local completion), and
    /// still FI_THREAD_SAFE: the baseline the passive-progress tests
    /// (tests/progress_handle.rs) start from. A weaker threading hint
    /// is raised to SAFE (`probes/progress_probes.md` S3).
    #[test]
    fn hints_rxm_defaults_are_manual_local_and_thread_safe() {
        for threading in [Threading::Unspec, Threading::Domain, Threading::Completion] {
            let hints = Hints::new()
                .caps(rma_caps())
                .provider("tcp;ofi_rxm")
                .threading(threading);
            let list = FabricInfo::get_with_hints(&hints).expect("rxm default");
            for info in list.iter() {
                assert_eq!(info.threading(), Threading::Safe, "hint {threading:?}");
                assert_eq!(info.data_progress(), Progress::Manual);
                assert!(!info.tx_op_flags().contains(OpFlags::DELIVERY_COMPLETE));
            }
        }
    }

    /// `provider` restricts the list, for every provider this host
    /// enumerates: each record is that provider, or a stack layered on
    /// it (a core name also returns the layered stacks: "tcp" lists
    /// "tcp" and "tcp;ofi_rxm" records, measured), and the named one is
    /// among them. A layered name returns only that stack.
    #[test]
    fn hints_provider_selects_the_provider() {
        let caps = (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64;
        let all: std::collections::BTreeSet<String> = FabricInfo::get_with_caps(caps)
            .expect("caps fi_getinfo")
            .iter()
            .map(|i| i.provider().to_string())
            .collect();
        assert!(
            all.contains("tcp") && all.contains("tcp;ofi_rxm"),
            "{all:?}"
        );
        for name in &all {
            let list = FabricInfo::get_with_hints(&Hints::new().caps(caps).provider(name))
                .unwrap_or_else(|e| panic!("provider {name}: {e}"));
            let got: std::collections::BTreeSet<String> =
                list.iter().map(|i| i.provider().to_string()).collect();
            assert!(got.contains(name), "hint {name} returned {got:?}");
            for g in &got {
                assert!(
                    g == name || g.starts_with(&format!("{name};")),
                    "hint {name} returned provider {g}"
                );
                if name.contains(';') {
                    assert_eq!(g, name, "a layered hint returns only that stack");
                }
            }
        }
        let tcp: std::collections::BTreeSet<String> =
            FabricInfo::get_with_hints(&Hints::new().caps(caps).provider("tcp"))
                .expect("tcp")
                .iter()
                .map(|i| i.provider().to_string())
                .collect();
        assert!(
            tcp.contains("tcp;ofi_rxm"),
            "core hint lists the layered stack: {tcp:?}"
        );
    }

    /// Hints no provider can meet return the existing no-data error,
    /// not a panic: a provider name that does not exist, and generic
    /// RAW|WAW ordering with FI_ATOMICS on rxm (fi_rxm(7) cannot
    /// support it; measured -FI_ENODATA).
    #[test]
    fn hints_impossible_return_enodata() {
        let enodata = -(fi_sys::bindings::FI_ENODATA as i32);
        match FabricInfo::get_with_hints(&Hints::new().provider("no-such-provider")) {
            Err(e) => assert_eq!(e.0, enodata),
            Ok(l) => panic!("bogus provider matched {} records", l.len()),
        }
        let hints = Hints::new()
            .caps(rma_caps())
            .provider("tcp;ofi_rxm")
            .msg_order(MsgOrder::RAW | MsgOrder::WAW);
        match FabricInfo::get_with_hints(&hints) {
            Err(e) => assert_eq!(e.0, enodata),
            Ok(l) => panic!(
                "rxm + FI_ATOMICS granted generic RAW|WAW ({} records)",
                l.len()
            ),
        }
    }

    /// The real `fi_getinfo` enumeration: must list at least one provider
    /// on any machine with a working libfabric (Beast: tcp over enp6s0;
    /// CI: the tcp/shm/util providers built from source). No skip path:
    /// a machine that cannot enumerate providers cannot run this crate's
    /// tests at all.
    #[test]
    fn getinfo_enumerates_providers() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let providers: Vec<String> = list.iter().map(|i| i.provider().to_string()).collect();
        assert!(
            !providers.is_empty(),
            "fi_getinfo returned an empty provider list"
        );
        for p in &providers {
            assert!(!p.is_empty(), "provider with empty name in {providers:?}");
        }
        eprintln!("providers: {providers:?}");
        // tcp is the v1 baseline provider (charter: sockets/tcp paths).
        assert!(
            providers.iter().any(|p| *p == "tcp"),
            "tcp provider missing; found {providers:?}"
        );
    }

    /// Dropping the list frees it; a second query right after exercises
    /// the full get/free cycle for leaks and reuse.
    #[test]
    fn getinfo_drop_and_requery() {
        let names = FabricInfo::get()
            .expect("first fi_getinfo failed")
            .iter()
            .map(|i| i.provider().to_string())
            .collect::<Vec<_>>();
        drop(names);
        let again = FabricInfo::get().expect("second fi_getinfo failed");
        assert!(!again.is_empty());
    }
}
