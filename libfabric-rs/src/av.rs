// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Address vector: `fi_av_open` / `fi_av_insert` / `fi_av_lookup` /
//! `fi_av_straddr`.
//!
//! An [`Av`] maps provider-native addresses (raw byte blobs, e.g. a
//! tcp socket address as returned by `fi_getname`) to
//! [`FiAddr`] handles that endpoints use as send destinations and
//! receive source filters.

use crate::domain::Domain;
use crate::error::{check, Error};
use crate::gate::CloseGate;
use std::ffi::c_char;
use std::marker::PhantomData;

/// A libfabric address handle: the `fi_addr_t` AV entries produce. For
/// `FI_AV_MAP` this is the provider's own address representation; for
/// `FI_AV_TABLE` it is the insertion index into the table.
pub type FiAddr = fi_sys::bindings::fi_addr_t;

/// "Any source" for `trecv`, and the address fi_getname never returns:
/// `((uint64_t) -1)` from `rdma/fabric.h` (bindgen does not translate
/// cast-style macros, so the equivalent value is restated here).
pub const FI_ADDR_UNSPEC: FiAddr = u64::MAX;

/// "Address not available", e.g. `fi_cq_readerr` entries for operations
/// that carry no source address: `((uint64_t) -1)`, as above.
pub const FI_ADDR_NOTAVAIL: FiAddr = u64::MAX;

/// The AV address-space layout: `fi_av_type`.
///
/// `FI_AV_MAP` (the default) maps each inserted address to a
/// provider-chosen `fi_addr_t`; `FI_AV_TABLE` maps them to their
/// insertion index (`0, 1, 2, ...`). With `FI_AV_TABLE`, every endpoint
/// that inserts the same addresses in the same order agrees on the
/// `fi_addr_t` values — the multi-process test relies on that only for
/// identity, so both are exercised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvType {
    /// `FI_AV_MAP`: provider-assigned `fi_addr_t` values.
    Map,
    /// `FI_AV_TABLE`: `fi_addr_t` = insertion index.
    Table,
}

impl AvType {
    fn as_raw(self) -> fi_sys::bindings::fi_av_type {
        match self {
            AvType::Map => fi_sys::bindings::fi_av_type::FI_AV_MAP,
            AvType::Table => fi_sys::bindings::fi_av_type::FI_AV_TABLE,
        }
    }
}

/// Attributes for [`Av::new`]: `fi_av_attr` for the surface this crate
/// exposes (type, rx_ctx_bits, count). The fields libfabric only
/// consults for shared AVs (`name`, `map_addr`, `ep_per_node`) are left
/// zeroed: shared AVs are a later epic, and this type carries no
/// speculative surface.
#[derive(Debug, Clone)]
pub struct AvAttr {
    type_: AvType,
    rx_ctx_bits: u32,
    count: usize,
}

impl AvAttr {
    /// Default attributes: `FI_AV_MAP`, no rx context bits, no table
    /// size hint (the provider sizes the AV).
    pub fn new() -> AvAttr {
        AvAttr {
            type_: AvType::Map,
            rx_ctx_bits: 0,
            count: 0,
        }
    }

    /// Select the address-space layout (`fi_av_attr.type`).
    pub fn av_type(mut self, ty: AvType) -> AvAttr {
        self.type_ = ty;
        self
    }

    /// Number of bits in `fi_addr_t` reserved for receiver context
    /// identifiers (`fi_av_attr.rx_ctx_bits`); 0 unless the endpoint
    /// is a scalable endpoint whose receive contexts are addressed by
    /// composing their index into the high bits (see
    /// [`crate::sep::rx_addr`] — the Epic 4 surface).
    pub fn rx_ctx_bits(mut self, bits: u32) -> AvAttr {
        self.rx_ctx_bits = bits;
        self
    }

    /// Hint for `FI_AV_TABLE` of how many addresses will be inserted
    /// (`fi_av_attr.count`); ignored by `FI_AV_MAP`.
    pub fn count(mut self, count: usize) -> AvAttr {
        self.count = count;
        self
    }

    fn as_raw(&self) -> fi_sys::bindings::fi_av_attr {
        let mut attr: fi_sys::bindings::fi_av_attr = unsafe { std::mem::zeroed() };
        attr.type_ = self.type_.as_raw();
        attr.rx_ctx_bits = self.rx_ctx_bits as i32;
        attr.count = self.count;
        attr
    }
}

impl Default for AvAttr {
    fn default() -> Self {
        AvAttr::new()
    }
}

/// An address vector (`fi_av_open`): maps raw provider addresses to
/// [`FiAddr`] handles.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_av` returned by
/// `fi_av_open` — closed exactly once, in `Drop`, via `fi_close` — and a
/// borrow of the [`Domain`] it was opened on, so the close order (AV
/// before domain) is borrow-checked, not hoped for. The CONTRACT it
/// demands: no endpoint may still be bound to this AV when it drops —
/// [`crate::ep::Ep`] keeps its half by borrowing the `Av`. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`): the
/// domain's FI_THREAD_* model is unknown to this wrapper, so no safe
/// code may move or share an `Av` across threads.
pub struct Av<'d> {
    fid: *mut fi_sys::bindings::fid_av,
    /// The `fid_domain` this AV was opened on (identity only,
    /// never dereferenced): every endpoint bind in this crate refuses a
    /// AV from another domain (`-FI_EINVAL`, see
    /// [`Domain::progress_handle`](crate::domain::Domain::progress_handle)).
    domain: *const fi_sys::bindings::fid_domain,
    /// The close gate ([`crate::gate`]): shared by every cross-thread
    /// call on this AV, exclusive across the bring-up and close of
    /// each endpoint bound to it.
    gate: CloseGate,
    _domain: PhantomData<&'d Domain<'d>>,
}

impl<'d> Av<'d> {
    /// Open an address vector on `domain` (`fi_av_open`).
    pub fn new(domain: &'d Domain<'d>, attr: &AvAttr) -> Result<Av<'d>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_av = std::ptr::null_mut();
        // SAFETY: `domain.fid` is a live domain handle (borrowed for
        // 'd, so it cannot drop while this Av lives); `attr.raw` is a
        // fully-initialized fi_av_attr that libfabric only reads during
        // the call; `fid` is a valid out-pointer and stays NULL on
        // failure; context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_av_open(
                domain.as_ptr(),
                &mut attr.as_raw(),
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_av_open returned 0 but a NULL AV");
        Ok(Av {
            fid,
            domain: domain.as_ptr(),
            gate: CloseGate::new(),
            _domain: PhantomData,
        })
    }

    /// Insert one raw provider address (as produced by
    /// [`crate::ep::Ep::getname`]) into the AV (`fi_av_insert`,
    /// count = 1) and return its `fi_addr_t`. With `FI_AV_TABLE` the
    /// returned address is the insertion index.
    ///
    /// Errors carry `-FI_EIO` in the pathological "inserted 0 of 1"
    /// case (`fi_av_insert` returns the number of addresses inserted,
    /// not a status).
    pub fn insert(&self, addr: &[u8]) -> Result<FiAddr, Error> {
        let mut fi_addr: FiAddr = 0;
        // SAFETY: `self.fid` is the live AV handle (owned, not closed
        // while borrowed); `addr` points to `addr.len()` readable bytes
        // and is only read during the call; count is 1; `fi_addr` is a
        // valid out-pointer; flags 0 and context NULL are documented as
        // permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_av_insert(
                self.fid,
                addr.as_ptr() as *const std::os::raw::c_void,
                1,
                &mut fi_addr,
                0,
                std::ptr::null_mut(),
            )
        };
        if rc < 0 {
            return Err(Error(rc));
        }
        if rc == 0 {
            // FI_EIO: "I/O error" — the honest errno for a failed
            // insertion that libfabric refused without an errno.
            return Err(Error(-(fi_sys::bindings::FI_EIO as i32)));
        }
        Ok(fi_addr)
    }

    /// Look up the raw provider address behind `fi_addr`
    /// (`fi_av_lookup`).
    ///
    /// CONTRACT: `addr` must be a value this AV (or, for `FI_AV_TABLE`,
    /// the same table on a peer endpoint) returned from `insert` —
    /// a fabricated `fi_addr_t` is undefined behavior *inside the
    /// provider* (observed: tcp's table lookup dereferences the index
    /// unchecked and SIGSEGVs), which no wrapper can defend against.
    pub fn lookup(&self, addr: FiAddr) -> Result<Vec<u8>, Error> {
        let mut len: usize = 0;
        // SAFETY: live owned AV handle; a NULL buffer with a valid
        // length out-pointer is the size query — and av_lookup's size
        // query is the SUCCESS-WITH-SIZE pattern, unlike fi_getname's
        // -FI_ETOOSMALL: util_av.c's ofi_ip_av_lookup memcpy's (into the
        // NULL buffer it skips) and returns 0, then sets *addrlen =
        // av->addrlen (verified by live probe against 1.22 tcp;ofi_rxm:
        // rc=0, len=16, second call matches the inserted bytes — this is
        // also why the roundtrip test accepts rc==0). `addr` is an
        // opaque value the CONTRACT above requires to come from
        // `insert`.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_av_lookup(self.fid, addr, std::ptr::null_mut(), &mut len)
        };
        // Accept rc==0 (success-with-size) and, defensively, the
        // -FI_ETOOSMALL form a provider could legitimately use.
        if rc < 0 && rc != -(fi_sys::bindings::FI_ETOOSMALL as i32) {
            return Err(Error(rc));
        }
        assert!(len > 0, "fi_av_lookup size query returned length 0");
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is exactly the `len` bytes the AV itself asked
        // for; the AV writes at most `len` bytes into it.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_av_lookup(
                self.fid,
                addr,
                buf.as_mut_ptr() as *mut std::os::raw::c_void,
                &mut len,
            )
        };
        check(rc)?;
        if len <= buf.len() {
            buf.truncate(len);
        }
        Ok(buf)
    }

    /// Render a raw provider address as a printable, provider-specific
    /// string (`fi_av_straddr`), e.g. `"fi_sockaddr_in://127.0.0.1:..."` —
    /// 1.22's `ofi_straddr` emits the `fi_sockaddr_in://` form, not
    /// `fi_addr_tcp://`.
    ///
    /// Honest docs: the string is for **display and logging only**.
    /// libfabric has no str→addr inverse on the AV — `fi_av_insertsvc`
    /// takes node/service names, a different format — so the returned
    /// string cannot be fed back into [`Av::insert`].
    pub fn straddr(&self, addr: &[u8]) -> Result<String, Error> {
        // 256 bytes: enough for every 1.22 core provider's address
        // strings (tcp/shm/sockets/verbs); a longer string would be
        // truncated by the provider, never overrun — straddr never
        // writes past *len bytes.
        let mut buf = [0 as c_char; 256];
        let mut len = buf.len();
        // SAFETY: live owned AV handle; `addr` points to readable
        // bytes for the duration of the call; `buf` is `len` writable
        // bytes; straddr writes at most `len` bytes and updates `len`
        // to the actual string length.
        let ret = unsafe {
            fi_sys::bindings::fi_shim_av_straddr(
                self.fid,
                addr.as_ptr() as *const std::os::raw::c_void,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if ret.is_null() {
            // FI_ENOSYS: "function not implemented" — the honest errno
            // for a provider whose straddr returned NULL instead of a
            // string.
            return Err(Error(-(fi_sys::bindings::FI_ENOSYS as i32)));
        }
        // SAFETY: `ret` is a NUL-terminated string (the provider's own
        // buffer or ours, both alive and unmodified here); only read.
        let s = unsafe { std::ffi::CStr::from_ptr(ret) };
        Ok(s.to_string_lossy().into_owned())
    }

    pub(crate) fn as_fid(&self) -> *mut fi_sys::bindings::fid {
        self.fid as *mut _
    }

    /// The domain this AV was opened on (identity comparison only).
    pub(crate) fn domain_ptr(&self) -> *const fi_sys::bindings::fid_domain {
        self.domain
    }

    /// This AV's close gate ([`crate::gate`]).
    pub(crate) fn gate(&self) -> &CloseGate {
        &self.gate
    }
}

impl Drop for Av<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_av_open returned; this
            // type keeps sole ownership and closes it exactly once,
            // here. The CONTRACT: no endpoint is still bound to this AV
            // — `Ep` borrows the `Av`, so the borrow checker has already
            // forced every `Ep` to drop first. fi_shim_close is the
            // shim for fi_close (see fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::with_ep_stack;

    /// AV insert → lookup roundtrip on FI_AV_MAP: the address this
    /// test's own endpoint got from fi_getname goes into the AV, and
    /// fi_av_lookup must hand back the exact same bytes. Self-insert
    /// is the standard single-process pattern — it needs no peer.
    #[test]
    fn av_insert_lookup_roundtrip_map() {
        with_ep_stack(
            &AvAttr::new().av_type(AvType::Map),
            |_dom, av, _tx, _rx, ep| {
                let name = ep.getname().expect("fi_getname(ep) failed");
                assert!(!name.is_empty(), "fi_getname returned an empty address");
                let addr = av.insert(&name).expect("fi_av_insert failed");
                assert_ne!(addr, FI_ADDR_UNSPEC);
                let looked_up = av.lookup(addr).expect("fi_av_lookup failed");
                assert_eq!(looked_up, name, "lookup must return the inserted bytes");
                assert_eq!(
                    av.straddr(&name).expect("fi_av_straddr failed"),
                    av.straddr(&looked_up).expect("fi_av_straddr failed"),
                    "straddr of an address and its lookup must agree"
                );
                let printable = av.straddr(&name).expect("fi_av_straddr failed");
                assert!(!printable.is_empty());
                eprintln!("FI_AV_MAP fi_addr={addr:#x} straddr={printable}");
            },
        );
    }

    /// The same roundtrip on FI_AV_TABLE: there the fi_addr_t is the
    /// insertion index, so the first inserted address must be 0.
    #[test]
    fn av_insert_lookup_roundtrip_table() {
        with_ep_stack(
            &AvAttr::new().av_type(AvType::Table),
            |_dom, av, _tx, _rx, ep| {
                let name = ep.getname().expect("fi_getname(ep) failed");
                let addr = av.insert(&name).expect("fi_av_insert failed");
                assert_eq!(addr, 0, "FI_AV_TABLE: first inserted address is index 0");
                let looked_up = av.lookup(addr).expect("fi_av_lookup failed");
                assert_eq!(looked_up, name);
                eprintln!(
                    "FI_AV_TABLE fi_addr={addr} straddr={}",
                    av.straddr(&name).expect("fi_av_straddr failed")
                );
            },
        );
    }

    // fi_av_lookup with a fabricated fi_addr_t is provider-level UB
    // (tcp's table lookup dereferences the index unchecked —
    // observed SIGSEGV), documented as a CONTRACT on `lookup`, and
    // deliberately NOT exercised by a test: no wrapper can defend
    // against it, and an honest test suite does not poke UB to see
    // it crash.
}
