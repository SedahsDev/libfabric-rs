// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! `fi_getinfo` hints: the [`Hints`] builder and the typed attribute
//! values it sets and [`Info`](crate::info::Info) reads back
//! ([`Threading`], [`Progress`], [`OpFlags`], [`MsgOrder`]).
//!
//! fi_getinfo(3) is a negotiation: the hints say what the application
//! asks for, and each returned `fi_info` record says what the provider
//! GRANTED. The two can differ. A hint can be raised (rxm grants
//! `FI_THREAD_SAFE` for every threading hint, probed on 1.22.0), echoed
//! (`tx_attr.op_flags = FI_DELIVERY_COMPLETE` comes back set), or
//! filtered (a hint a provider cannot meet removes that provider from
//! the list; when no provider is left the call fails with
//! `-FI_ENODATA`). Read the granted value from the
//! [`Info`](crate::info::Info) accessors before relying on it, never the
//! hint.
//!
//! Enum-typed attributes (`threading`, `*_progress`) are read and
//! written as their raw `u32` here, never through the bindgen Rust
//! enums: a value outside the 1.22 set (a newer libfabric, a provider
//! bug) would be undefined behaviour as a Rust enum, and decodes to
//! the `Other` arm instead.

use crate::info::MrMode;
use std::ffi::CString;
use std::fmt;

/// The domain threading model (`enum fi_threading`, fi_domain(3)).
///
/// As a hint ([`Hints::threading`]) it is the model the application
/// asks for. As a granted value ([`Info::threading`](crate::info::Info::threading),
/// [`Domain::threading`](crate::domain::Domain::threading)) it is the
/// model the provider runs the domain under, which can be stronger than
/// the hint. Raw values outside the 1.22 set decode to
/// [`Threading::Other`] (never undefined behaviour).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Threading {
    /// `FI_THREAD_UNSPEC` (0): no model requested. On a hint, fi_domain(3):
    /// "providers will return a threading model that allows for the
    /// greatest level of parallelism".
    Unspec,
    /// `FI_THREAD_SAFE` (1), fi_domain(3): "A thread safe serialization
    /// model allows a multi-threaded application to access any allocated
    /// resources through any interface without restriction. All
    /// providers are required to support FI_THREAD_SAFE."
    Safe,
    /// `FI_THREAD_FID` (2): serialized per fabric object (fid).
    Fid,
    /// `FI_THREAD_DOMAIN` (3): the application serializes all access to
    /// the domain and every object opened on it.
    Domain,
    /// `FI_THREAD_COMPLETION` (4): one thread per completion context
    /// (CQ/counter and the endpoints bound to it).
    Completion,
    /// `FI_THREAD_ENDPOINT` (5): serialized per endpoint.
    Endpoint,
    /// A raw value this 1.22 surface does not name, preserved verbatim.
    Other(u32),
}

impl Threading {
    /// Decode a raw `fi_domain_attr.threading` value. Total: every
    /// `u32` maps to a variant.
    pub const fn from_raw(raw: u32) -> Threading {
        use fi_sys::bindings::fi_threading as t;
        match raw {
            x if x == t::FI_THREAD_UNSPEC as u32 => Threading::Unspec,
            x if x == t::FI_THREAD_SAFE as u32 => Threading::Safe,
            x if x == t::FI_THREAD_FID as u32 => Threading::Fid,
            x if x == t::FI_THREAD_DOMAIN as u32 => Threading::Domain,
            x if x == t::FI_THREAD_COMPLETION as u32 => Threading::Completion,
            x if x == t::FI_THREAD_ENDPOINT as u32 => Threading::Endpoint,
            other => Threading::Other(other),
        }
    }

    /// The raw `enum fi_threading` value (`Other(v)` gives `v`).
    pub const fn as_raw(self) -> u32 {
        use fi_sys::bindings::fi_threading as t;
        match self {
            Threading::Unspec => t::FI_THREAD_UNSPEC as u32,
            Threading::Safe => t::FI_THREAD_SAFE as u32,
            Threading::Fid => t::FI_THREAD_FID as u32,
            Threading::Domain => t::FI_THREAD_DOMAIN as u32,
            Threading::Completion => t::FI_THREAD_COMPLETION as u32,
            Threading::Endpoint => t::FI_THREAD_ENDPOINT as u32,
            Threading::Other(v) => v,
        }
    }
}

/// A progress model (`enum fi_progress`, fi_domain(3)), used for both
/// `control_progress` and `data_progress`.
///
/// `Auto`: the provider makes progress without application calls.
/// `Manual`: progress happens only inside libfabric calls the
/// application makes (CQ/counter reads, posts, waits). A granted
/// `Auto` is the provider's claim, not a measurement: on 1.22.0 plain
/// `tcp` grants `FI_PROGRESS_AUTO` for data and still completes nothing
/// while the target makes no calls (`probes/progress_probes.md` S1). Raw values
/// outside the 1.22 set decode to [`Progress::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Progress {
    /// `FI_PROGRESS_UNSPEC` (0): no model requested (hint) or reported.
    Unspec,
    /// `FI_PROGRESS_AUTO` (1).
    Auto,
    /// `FI_PROGRESS_MANUAL` (2).
    Manual,
    /// `FI_PROGRESS_CONTROL_UNIFIED` (3): control progress is driven by
    /// the data progress calls (valid for `control_progress` only).
    ControlUnified,
    /// A raw value this 1.22 surface does not name, preserved verbatim.
    Other(u32),
}

impl Progress {
    /// Decode a raw `fi_progress` value. Total: every `u32` maps to a
    /// variant.
    pub const fn from_raw(raw: u32) -> Progress {
        use fi_sys::bindings::fi_progress as p;
        match raw {
            x if x == p::FI_PROGRESS_UNSPEC as u32 => Progress::Unspec,
            x if x == p::FI_PROGRESS_AUTO as u32 => Progress::Auto,
            x if x == p::FI_PROGRESS_MANUAL as u32 => Progress::Manual,
            x if x == p::FI_PROGRESS_CONTROL_UNIFIED as u32 => Progress::ControlUnified,
            other => Progress::Other(other),
        }
    }

    /// The raw `enum fi_progress` value (`Other(v)` gives `v`).
    pub const fn as_raw(self) -> u32 {
        use fi_sys::bindings::fi_progress as p;
        match self {
            Progress::Unspec => p::FI_PROGRESS_UNSPEC as u32,
            Progress::Auto => p::FI_PROGRESS_AUTO as u32,
            Progress::Manual => p::FI_PROGRESS_MANUAL as u32,
            Progress::ControlUnified => p::FI_PROGRESS_CONTROL_UNIFIED as u32,
            Progress::Other(v) => v,
        }
    }
}

/// Generates the shared surface of the `u64` flag newtypes: raw
/// access, set tests, `|` and `|=`.
macro_rules! u64_flags {
    ($ty:ident) => {
        impl $ty {
            /// The raw bit value.
            pub const fn bits(self) -> u64 {
                self.0
            }

            /// The set from a raw value. Bits this 1.22 surface does not
            /// name are preserved verbatim (never silently dropped).
            pub const fn from_bits(bits: u64) -> $ty {
                $ty(bits)
            }

            /// True when every bit set in `other` is also set here.
            pub const fn contains(self, other: $ty) -> bool {
                self.0 & other.0 == other.0
            }

            /// True when any bit of `other` is set here.
            pub const fn intersects(self, other: $ty) -> bool {
                self.0 & other.0 != 0
            }

            /// True when no bit is set.
            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }
        }

        impl std::ops::BitOr for $ty {
            type Output = $ty;
            fn bitor(self, rhs: $ty) -> $ty {
                $ty(self.0 | rhs.0)
            }
        }

        impl std::ops::BitOrAssign for $ty {
            fn bitor_assign(&mut self, rhs: $ty) {
                self.0 |= rhs.0;
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut rest = self.0;
                let mut first = true;
                for (name, bit) in $ty::NAMED {
                    if bit.0 != 0 && self.0 & bit.0 == bit.0 {
                        if !first {
                            write!(f, "|")?;
                        }
                        first = false;
                        write!(f, "{name}")?;
                        rest &= !bit.0;
                    }
                }
                if rest != 0 {
                    if !first {
                        write!(f, "|")?;
                    }
                    first = false;
                    write!(f, "{rest:#x}")?;
                }
                if first {
                    write!(f, "0")?;
                }
                Ok(())
            }
        }
    };
}

/// Default operation flags of a transmit context
/// (`fi_tx_attr.op_flags`, the completion-level `FI_*` bits of
/// fi_endpoint(3) / fi_cq(3)).
///
/// The completion level decides WHEN a transmit completion is
/// reported. On 1.22.0 `tcp;ofi_rxm` (`probes/progress_probes.md` Q1):
/// - no flag (the provider default): the completion is LOCAL. It
///   arrived in 13–356 µs while the target memory did not yet hold the
///   data (0/5 runs, every size from 8 B to 1 MiB).
/// - [`OpFlags::DELIVERY_COMPLETE`]: the completion means the data is
///   in the target memory (5/5 in every cell). It is also what a
///   passive target delays: the acknowledgement needs target progress.
///
/// A `tx_op_flags` hint is echoed in the granted
/// [`Info::tx_op_flags`](crate::info::Info::tx_op_flags) when the
/// provider accepts it; check it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpFlags(u64);

impl OpFlags {
    /// No flag set.
    pub const NONE: OpFlags = OpFlags(0);
    /// `FI_COMPLETION`: generate a completion for every operation
    /// (relevant with `FI_SELECTIVE_COMPLETION` CQ binds).
    pub const COMPLETION: OpFlags = OpFlags(fi_sys::bindings::FI_COMPLETION as u64);
    /// `FI_INJECT_COMPLETE`: complete once the source buffer may be
    /// reused.
    pub const INJECT_COMPLETE: OpFlags = OpFlags(fi_sys::bindings::FI_INJECT_COMPLETE as u64);
    /// `FI_TRANSMIT_COMPLETE`: complete once the operation has left the
    /// initiator (provider-defined; on 1.22.0 `tcp` it waited for the
    /// target like delivery complete, `probes/progress_probes.md` S4: do not rely on
    /// either meaning).
    pub const TRANSMIT_COMPLETE: OpFlags = OpFlags(fi_sys::bindings::FI_TRANSMIT_COMPLETE as u64);
    /// `FI_DELIVERY_COMPLETE`: complete once the operation is visible at
    /// the target (the data is in target memory for RMA writes).
    pub const DELIVERY_COMPLETE: OpFlags = OpFlags(fi_sys::bindings::FI_DELIVERY_COMPLETE as u64);

    const NAMED: [(&'static str, OpFlags); 4] = [
        ("FI_COMPLETION", OpFlags::COMPLETION),
        ("FI_INJECT_COMPLETE", OpFlags::INJECT_COMPLETE),
        ("FI_TRANSMIT_COMPLETE", OpFlags::TRANSMIT_COMPLETE),
        ("FI_DELIVERY_COMPLETE", OpFlags::DELIVERY_COMPLETE),
    ];
}

u64_flags!(OpFlags);

/// Message and completion ordering bits (`FI_ORDER_*`,
/// `fi_tx_attr.msg_order` / `comp_order`, `fi_rx_attr.msg_order`).
///
/// The generic bits (`RAR`, `RAW`, `WAW`, ...) order any two
/// operations of the named kinds. The `RMA_*` and `ATOMIC_*` bits
/// order within one class only. On 1.22.0 `tcp;ofi_rxm` with
/// `FI_ATOMIC` in the caps, a generic `RAW|WAW` hint returns
/// `-FI_ENODATA` (fi_rxm(7)), while `RMA_RAW|RMA_WAW` is granted
/// (`probes/progress_probes.md` Q1a). Check the granted
/// [`Info::tx_msg_order`](crate::info::Info::tx_msg_order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MsgOrder(u64);

impl MsgOrder {
    /// `FI_ORDER_NONE`: no ordering.
    pub const NONE: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_NONE as u64);
    /// `FI_ORDER_RAR`: read after read.
    pub const RAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RAR as u64);
    /// `FI_ORDER_RAW`: read after write.
    pub const RAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RAW as u64);
    /// `FI_ORDER_RAS`: read after send.
    pub const RAS: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RAS as u64);
    /// `FI_ORDER_WAR`: write after read.
    pub const WAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_WAR as u64);
    /// `FI_ORDER_WAW`: write after write.
    pub const WAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_WAW as u64);
    /// `FI_ORDER_WAS`: write after send.
    pub const WAS: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_WAS as u64);
    /// `FI_ORDER_SAR`: send after read.
    pub const SAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_SAR as u64);
    /// `FI_ORDER_SAW`: send after write.
    pub const SAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_SAW as u64);
    /// `FI_ORDER_SAS`: send after send.
    pub const SAS: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_SAS as u64);
    /// `FI_ORDER_RMA_RAR`: RMA read after RMA read.
    pub const RMA_RAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RMA_RAR);
    /// `FI_ORDER_RMA_RAW`: RMA read after RMA write.
    pub const RMA_RAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RMA_RAW);
    /// `FI_ORDER_RMA_WAR`: RMA write after RMA read.
    pub const RMA_WAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RMA_WAR);
    /// `FI_ORDER_RMA_WAW`: RMA write after RMA write.
    pub const RMA_WAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_RMA_WAW);
    /// `FI_ORDER_ATOMIC_RAR`: atomic read after atomic read.
    pub const ATOMIC_RAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_ATOMIC_RAR);
    /// `FI_ORDER_ATOMIC_RAW`: atomic read after atomic write.
    pub const ATOMIC_RAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_ATOMIC_RAW);
    /// `FI_ORDER_ATOMIC_WAR`: atomic write after atomic read.
    pub const ATOMIC_WAR: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_ATOMIC_WAR);
    /// `FI_ORDER_ATOMIC_WAW`: atomic write after atomic write.
    pub const ATOMIC_WAW: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_ATOMIC_WAW);
    /// `FI_ORDER_DATA`: data placement order (a `comp_order`-side bit in
    /// fi_endpoint(3)).
    pub const DATA: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_DATA as u64);
    /// `FI_ORDER_STRICT`: completions in posting order (`comp_order`).
    /// Numerically the union of the nine generic bits in 1.22 headers.
    pub const STRICT: MsgOrder = MsgOrder(fi_sys::bindings::FI_ORDER_STRICT as u64);

    const NAMED: [(&'static str, MsgOrder); 18] = [
        ("RAR", MsgOrder::RAR),
        ("RAW", MsgOrder::RAW),
        ("RAS", MsgOrder::RAS),
        ("WAR", MsgOrder::WAR),
        ("WAW", MsgOrder::WAW),
        ("WAS", MsgOrder::WAS),
        ("SAR", MsgOrder::SAR),
        ("SAW", MsgOrder::SAW),
        ("SAS", MsgOrder::SAS),
        ("RMA_RAR", MsgOrder::RMA_RAR),
        ("RMA_RAW", MsgOrder::RMA_RAW),
        ("RMA_WAR", MsgOrder::RMA_WAR),
        ("RMA_WAW", MsgOrder::RMA_WAW),
        ("ATOMIC_RAR", MsgOrder::ATOMIC_RAR),
        ("ATOMIC_RAW", MsgOrder::ATOMIC_RAW),
        ("ATOMIC_WAR", MsgOrder::ATOMIC_WAR),
        ("ATOMIC_WAW", MsgOrder::ATOMIC_WAW),
        ("DATA", MsgOrder::DATA),
    ];
}

u64_flags!(MsgOrder);

/// `fi_getinfo` hints: an owned `fi_info` allocated with
/// `fi_allocinfo`, freed with `fi_freeinfo` on drop, and filled by the
/// builder methods. Pass it to
/// [`FabricInfo::get_with_hints`](crate::info::FabricInfo::get_with_hints).
///
/// [`Hints::new`] is the zeroed `fi_allocinfo` struct, which is the hint
/// [`FabricInfo::get_with_caps`](crate::info::FabricInfo::get_with_caps)
/// always used: caps 0, mode 0, `ep_attr.type` `FI_EP_UNSPEC` (records
/// of every endpoint type may come back; filter with
/// [`Info::ep_type`](crate::info::Info::ep_type) or set
/// [`Hints::ep_type`]), `mr_mode` 0 (`FI_MR_UNSPEC`), threading and
/// progress `UNSPEC`. Every field a builder method does not touch keeps
/// that value.
///
/// ```
/// use libfabric_rs::{FabricInfo, Hints, OpFlags, Progress, Threading};
/// use fi_sys::bindings as fi;
///
/// let caps = (fi::FI_MSG | fi::FI_TAGGED) as u64 | (fi::FI_RMA | fi::FI_ATOMICS) as u64;
/// let hints = Hints::new()
///     .caps(caps)
///     .threading(Threading::Safe)
///     .data_progress(Progress::Manual)
///     .tx_op_flags(OpFlags::DELIVERY_COMPLETE);
/// match FabricInfo::get_with_hints(&hints) {
///     Ok(list) => {
///         let info = list.first();
///         // The GRANTED values are on the record, not in the hints.
///         println!("{} {:?} {}", info.provider(), info.threading(), info.tx_op_flags());
///     }
///     // -FI_ENODATA: no provider on this host accepts the hints.
///     Err(e) => println!("no provider: {e}"),
/// }
/// ```
///
/// SAFETY: this type KEEPS sole ownership of the `fi_info` returned by
/// `fi_allocinfo` and of every heap string it stores into it (the
/// `prov_name` set by [`Hints::provider`], allocated with `strdup` so
/// that `fi_freeinfo`'s `free()` releases it). It is freed exactly once,
/// in `Drop`. The CONTRACT of every setter: it writes one plain field of
/// the allocinfo struct (enum-typed fields as their raw `u32`, never as
/// a Rust enum value). Pinned `!Send + !Sync` like every handle here (a
/// raw pointer field; `src/threading_assert.rs` and a compile_fail
/// doctest in the crate docs).
pub struct Hints {
    ptr: *mut fi_sys::bindings::fi_info,
}

impl Hints {
    /// The zeroed `fi_allocinfo` hint (see the type docs for every
    /// default).
    ///
    /// # Panics
    ///
    /// If `fi_allocinfo` returns NULL (allocation failure) or a struct
    /// without its attribute sub-structs.
    pub fn new() -> Hints {
        // SAFETY: fi_shim_allocinfo (fi_allocinfo) either returns a
        // fully-zeroed fi_info with allocated sub-structs, owned by the
        // returned Hints and freed exactly once in Drop, or NULL, which
        // the assert rejects.
        let ptr = unsafe { fi_sys::bindings::fi_shim_allocinfo() };
        assert!(!ptr.is_null(), "fi_allocinfo failed");
        let hints = Hints { ptr };
        // SAFETY: `ptr` is the fresh allocinfo struct (non-NULL, above).
        let info = unsafe { &*hints.ptr };
        assert!(
            !info.domain_attr.is_null()
                && !info.fabric_attr.is_null()
                && !info.tx_attr.is_null()
                && !info.rx_attr.is_null()
                && !info.ep_attr.is_null(),
            "fi_allocinfo returned a struct with a NULL attribute sub-struct"
        );
        hints
    }

    /// Required capability bits (`fi_info.caps`, the `FI_*` capability
    /// constants of fi-sys: `FI_MSG`, `FI_TAGGED`, `FI_RMA`,
    /// `FI_ATOMICS`, ...). Replaces any earlier value.
    pub fn caps(self, caps: u64) -> Hints {
        // SAFETY: `ptr` is the live owned allocinfo struct; `caps` is a
        // plain u64 field.
        unsafe { (*self.ptr).caps = caps };
        self
    }

    /// The memory-registration bits the application ACKs
    /// (`domain_attr.mr_mode`). The fi_mr(3) negotiation is documented
    /// on [`FabricInfo::get_negotiated`](crate::info::FabricInfo::get_negotiated).
    pub fn mr_mode(self, supported_mr_modes: MrMode) -> Hints {
        // SAFETY: `domain_attr` is the non-NULL allocinfo sub-struct
        // (checked in new); mr_mode is a plain c_int field.
        unsafe {
            (*(*self.ptr).domain_attr).mr_mode = supported_mr_modes.bits() as std::os::raw::c_int
        };
        self
    }

    /// The endpoint type (`ep_attr.type`, e.g.
    /// `fi_sys::bindings::fi_ep_type::FI_EP_RDM`). Unset, the hint is
    /// `FI_EP_UNSPEC`.
    pub fn ep_type(self, ep_type: fi_sys::bindings::fi_ep_type) -> Hints {
        // SAFETY: `ep_attr` is the non-NULL allocinfo sub-struct; the
        // value written is a valid fi_ep_type (it is one).
        unsafe { (*(*self.ptr).ep_attr).type_ = ep_type };
        self
    }

    /// Restrict the query to one provider (`fabric_attr.prov_name`),
    /// e.g. `"tcp;ofi_rxm"`, `"tcp"`, `"sockets"`. A layered provider
    /// is named with its core, as `Info::provider` prints it. A core
    /// name alone also matches the stacks layered on it (measured on
    /// 1.22.0: a `"tcp"` hint returns `tcp` AND `tcp;ofi_rxm` records,
    /// and only `tcp;ofi_rxm` ones once the caps include `FI_ATOMICS`).
    /// The `FI_PROVIDER` environment variable filters on top of this.
    ///
    /// The name is copied with libc `strdup` because `fi_freeinfo`
    /// releases `prov_name` with `free()`; a second call frees the
    /// previous copy first.
    ///
    /// # Panics
    ///
    /// If `prov_name` contains a NUL byte (a C string cannot carry it),
    /// or `strdup` fails to allocate.
    pub fn provider(self, prov_name: &str) -> Hints {
        let name = CString::new(prov_name).expect("provider name contains a NUL byte");
        // SAFETY: `name` is a valid NUL-terminated string for the call;
        // strdup returns a malloc'd copy or NULL (rejected below).
        let dup = unsafe { libc::strdup(name.as_ptr()) };
        assert!(!dup.is_null(), "strdup failed");
        // SAFETY: `fabric_attr` is the non-NULL allocinfo sub-struct.
        // Its prov_name is NULL (allocinfo zeroed it) or a strdup copy
        // this type stored earlier, so free() is the matching release
        // (free(NULL) is a no-op). The new copy is then owned by the
        // struct and released by fi_freeinfo in Drop.
        unsafe {
            let fab = (*self.ptr).fabric_attr;
            libc::free((*fab).prov_name as *mut libc::c_void);
            (*fab).prov_name = dup;
        }
        self
    }

    /// The threading model to request (`domain_attr.threading`). The
    /// provider may grant a stronger one: read
    /// [`Info::threading`](crate::info::Info::threading). A
    /// [`Threading::Other`] value is passed through verbatim (1.22.0
    /// rxm answers an unknown value with `-FI_ENODATA`).
    pub fn threading(self, threading: Threading) -> Hints {
        // SAFETY: `domain_attr` is the non-NULL allocinfo sub-struct;
        // the threading field is a #[repr(u32)] enum, written as its raw
        // u32 through a raw pointer (no Rust enum value is created, so
        // an `Other` value is not undefined behaviour; libfabric reads
        // the field as a C int).
        unsafe {
            let dom = (*self.ptr).domain_attr;
            std::ptr::addr_of_mut!((*dom).threading)
                .cast::<u32>()
                .write(threading.as_raw());
        }
        self
    }

    /// The data progress model to request (`domain_attr.data_progress`).
    /// On 1.22.0 `tcp;ofi_rxm` the default grant is `Manual` and an
    /// `Auto` hint is granted (with one provider thread started at
    /// `fi_enable`, `probes/progress_probes.md` Q2a).
    pub fn data_progress(self, progress: Progress) -> Hints {
        // SAFETY: as `threading`: a raw u32 write into the non-NULL
        // domain_attr's #[repr(u32)] enum field.
        unsafe {
            let dom = (*self.ptr).domain_attr;
            std::ptr::addr_of_mut!((*dom).data_progress)
                .cast::<u32>()
                .write(progress.as_raw());
        }
        self
    }

    /// The control progress model to request
    /// (`domain_attr.control_progress`).
    pub fn control_progress(self, progress: Progress) -> Hints {
        // SAFETY: as `threading`: a raw u32 write into the non-NULL
        // domain_attr's #[repr(u32)] enum field.
        unsafe {
            let dom = (*self.ptr).domain_attr;
            std::ptr::addr_of_mut!((*dom).control_progress)
                .cast::<u32>()
                .write(progress.as_raw());
        }
        self
    }

    /// The default transmit operation flags (`tx_attr.op_flags`), e.g.
    /// [`OpFlags::DELIVERY_COMPLETE`] so that every transmit completion
    /// on endpoints built from the granted record means the operation
    /// is visible at the target. Check the grant with
    /// [`Info::tx_op_flags`](crate::info::Info::tx_op_flags).
    pub fn tx_op_flags(self, flags: OpFlags) -> Hints {
        // SAFETY: `tx_attr` is the non-NULL allocinfo sub-struct;
        // op_flags is a plain u64 field.
        unsafe { (*(*self.ptr).tx_attr).op_flags = flags.bits() };
        self
    }

    /// The message ordering to request, set on BOTH `tx_attr.msg_order`
    /// and `rx_attr.msg_order` (fi_endpoint(3): ordering needs both
    /// sides). See [`MsgOrder`] for the rxm + `FI_ATOMIC` restriction.
    pub fn msg_order(self, order: MsgOrder) -> Hints {
        // SAFETY: `tx_attr` and `rx_attr` are the non-NULL allocinfo
        // sub-structs; msg_order is a plain u64 field in each.
        unsafe {
            (*(*self.ptr).tx_attr).msg_order = order.bits();
            (*(*self.ptr).rx_attr).msg_order = order.bits();
        }
        self
    }

    /// The raw hints pointer for `fi_getinfo` (which only reads it).
    pub(crate) fn as_ptr(&self) -> *const fi_sys::bindings::fi_info {
        self.ptr
    }
}

impl Default for Hints {
    fn default() -> Hints {
        Hints::new()
    }
}

impl Drop for Hints {
    fn drop(&mut self) {
        // SAFETY: `ptr` is the allocinfo struct this type owns; it is
        // freed exactly once, here. fi_freeinfo also frees the strdup'd
        // prov_name (and every other attribute string, all NULL unless
        // set here), see src/fabric.c fi_freeinfo in 1.22.0.
        unsafe { fi_sys::bindings::fi_freeinfo(self.ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threading_and_progress_decode_every_value() {
        for t in [
            Threading::Unspec,
            Threading::Safe,
            Threading::Fid,
            Threading::Domain,
            Threading::Completion,
            Threading::Endpoint,
        ] {
            assert_eq!(Threading::from_raw(t.as_raw()), t);
        }
        assert_eq!(Threading::Safe.as_raw(), 1);
        assert_eq!(Threading::from_raw(77), Threading::Other(77));
        assert_eq!(Threading::Other(77).as_raw(), 77);
        for p in [
            Progress::Unspec,
            Progress::Auto,
            Progress::Manual,
            Progress::ControlUnified,
        ] {
            assert_eq!(Progress::from_raw(p.as_raw()), p);
        }
        assert_eq!(Progress::Manual.as_raw(), 2);
        assert_eq!(Progress::from_raw(9), Progress::Other(9));
    }

    #[test]
    fn flag_newtypes_compose_and_print() {
        let f = OpFlags::DELIVERY_COMPLETE | OpFlags::COMPLETION;
        assert!(f.contains(OpFlags::DELIVERY_COMPLETE));
        assert!(!f.contains(OpFlags::TRANSMIT_COMPLETE));
        assert_eq!(f.to_string(), "FI_COMPLETION|FI_DELIVERY_COMPLETE");
        assert_eq!(OpFlags::NONE.to_string(), "0");
        assert_eq!(
            OpFlags::from_bits(1 << 63).to_string(),
            "0x8000000000000000"
        );
        let o = MsgOrder::RMA_RAW | MsgOrder::RMA_WAW;
        assert!(o.contains(MsgOrder::RMA_RAW));
        assert!(!o.intersects(MsgOrder::RAW | MsgOrder::WAW));
        assert_eq!(o.to_string(), "RMA_RAW|RMA_WAW");
        assert_eq!(MsgOrder::STRICT.bits(), 0x1ff);
        let mut acc = MsgOrder::NONE;
        acc |= MsgOrder::SAS;
        assert_eq!(acc, MsgOrder::SAS);
    }

    /// Every setter lands in the field it names, raw values included,
    /// and a second `provider` call replaces (and frees) the first
    /// copy. Read back through the raw struct the hints own.
    #[test]
    fn hints_setters_write_their_fields() {
        let h = Hints::new()
            .caps(0x18)
            .mr_mode(MrMode::ENDPOINT)
            .ep_type(fi_sys::bindings::fi_ep_type::FI_EP_RDM)
            .provider("sockets")
            .provider("tcp;ofi_rxm")
            .threading(Threading::Safe)
            .data_progress(Progress::Auto)
            .control_progress(Progress::Manual)
            .tx_op_flags(OpFlags::DELIVERY_COMPLETE)
            .msg_order(MsgOrder::RMA_RAW);
        // SAFETY: test-only reads of the struct `h` owns; enum fields
        // read as raw u32 like the setters wrote them.
        unsafe {
            let i = &*h.as_ptr();
            assert_eq!(i.caps, 0x18);
            let dom = i.domain_attr;
            assert_eq!((*dom).mr_mode as u32, MrMode::ENDPOINT.bits());
            assert_eq!(std::ptr::addr_of!((*dom).threading).cast::<u32>().read(), 1);
            assert_eq!(
                std::ptr::addr_of!((*dom).data_progress)
                    .cast::<u32>()
                    .read(),
                1
            );
            assert_eq!(
                std::ptr::addr_of!((*dom).control_progress)
                    .cast::<u32>()
                    .read(),
                2
            );
            assert_eq!(
                (*i.ep_attr).type_ as u32,
                fi_sys::bindings::fi_ep_type::FI_EP_RDM as u32
            );
            let prov = std::ffi::CStr::from_ptr((*i.fabric_attr).prov_name);
            assert_eq!(prov.to_str().unwrap(), "tcp;ofi_rxm");
            assert_eq!((*i.tx_attr).op_flags, OpFlags::DELIVERY_COMPLETE.bits());
            assert_eq!((*i.tx_attr).msg_order, MsgOrder::RMA_RAW.bits());
            assert_eq!((*i.rx_attr).msg_order, MsgOrder::RMA_RAW.bits());
        }
    }
}
