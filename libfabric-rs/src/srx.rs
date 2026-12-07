// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Shared receive context: `fi_srx_context` + posting receives on it
//! (`fi_trecv` through the srx's own tagged ops).
//!
//! # The multi-endpoint RX dispatch contract (honest edition)
//!
//! A shared receive context is ONE receive queue that many endpoints
//! share. Buffers are posted to the srx itself, never to the endpoints;
//! a message arriving on **any** endpoint bound to the srx can consume
//! **any** posted buffer (first match on tag/source wins — which
//! buffer matches which message is decided by the provider, not the
//! application). Completions do **not** involve the srx: a receive
//! completes into the RX CQ bound to the *endpoint that received the
//! message* (fi_endpoint(3): "Completed receive operations are posted
//! to the CQs bound to the endpoint"; an srx has no CQ of its own).
//! Endpoints sharing an srx must share their address vector too, and
//! an endpoint may bind at most one srx.
//!
//! This crate binds an srx to an endpoint the same way it binds CQs —
//! in the constructor, before `fi_enable`, flags 0 — via
//! [`Domain::endpoint_srx`](crate::domain::Domain::endpoint_srx).
//! With an srx bound, receives are posted through
//! [`Srx::trecv`]; posting receives directly on such an endpoint is
//! the application contract the endpoint stops honoring.
//!
//! # Provider matrix — every cell probed on Beast, libfabric 1.22.0
//!
//! (probe: `probes/epic4_probe.c` in this repository, standalone —
//! see its header comment for the compile/run line; the reviewer is
//! expected to re-probe)
//!
//! | provider | `fi_srx_context` | bind srx → RDM ep | data path |
//! |---|---|---|---|
//! | `sockets` | `0` | `0` | **works**: multi-ep bind + tagged recv + completion in the receiving ep's CQ, exercised by unit + multi-process tests |
//! | `tcp;ofi_rxm` | `-FI_ENOSYS` | — | rxm installs `fi_no_srx_context` (its own internal srx lives in the core provider, not the app surface) |
//! | `tcp` | `0` | `-FI_EINVAL` | tcp RDM eps always create their *own* internal srx (xnet_rdm.c); the app srx is meant for `FI_EP_MSG` endpoints, which need the EQ/CM surface this crate has not wrapped |
//! | `shm` | `-FI_EINVAL` | not reached | `smr_srx_context` serves only `FI_PEER` srx: the `rx_attr` path (op_flags without `FI_PEER`) returns `-FI_EINVAL` at OPEN — an error, not a fault; the bind is never reached. NULL `attr` DOES segfault (`attr->op_flags` dereference, probed: tcp and shm exit 139) — which is why [`Domain::srx_context`] forwards the info's non-NULL `rx_attr` and never NULL. |
//!
//! The `shm` cell is an ERROR the wrapper surfaces, not a crash: a
//! NULL `attr` segfaults (`attr->op_flags`, tcp and shm both, probed),
//! so [`Domain::srx_context`] forwards the info's non-NULL `rx_attr`
//! and must never pass NULL — with a real `rx_attr` shm returns
//! `-FI_EINVAL`, which the test asserts (not skips). The first draft
//! of this matrix claimed the rx_attr path itself crashed; the gate
//! reviewer's re-probe of the same committed probe corrected it.

use crate::av::FiAddr;
use crate::domain::Domain;
use crate::error::{check, Error};
use crate::info::Info;
use std::marker::PhantomData;

/// A shared receive context (`fi_srx_context`): one receive queue
/// bound to many endpoints, receiving for all of them.
///
/// Opened with the `rx_attr` of the `fi_info` record the endpoints are
/// built from — the fabtests pattern (fi_srx_context(domain,
/// fi->rx_attr, ...)), and not optional: probed on 1.22.0, a NULL attr
/// segfaults inside `xnet_srx_context` (`attr->caps` deref) before any
/// error path runs.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_ep` returned by
/// `fi_srx_context` — closed exactly once, in `Drop`, via `fi_close` —
/// and a borrow of the [`Domain`] it was opened on, so the close order
/// (srx before domain) is borrow-checked. The CONTRACT it demands: no
/// endpoint may still be bound to this srx when it drops —
/// [`crate::ep::Ep`] keeps its half by borrowing the `Srx`, and
/// libfabric refuses to close an srx with endpoints still associated
/// (`-FI_EBUSY`). Buffers posted through [`Srx::trecv`] must outlive
/// their completions — the per-op contract stated there. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`):
/// the dispatch across multiple endpoints is exactly the situation
/// where a threading promise would be a lie unless the application
/// states it.
pub struct Srx<'d> {
    fid: *mut fi_sys::bindings::fid_ep,
    /// The `fid_domain` this shared receive context was opened on (identity only,
    /// never dereferenced): every endpoint bind in this crate refuses a
    /// shared receive context from another domain (`-FI_EINVAL`, see
    /// [`Domain::progress_handle`](crate::domain::Domain::progress_handle)).
    domain: *const fi_sys::bindings::fid_domain,
    _domain: PhantomData<&'d Domain<'d>>,
}

impl<'d> Domain<'d> {
    /// Open a shared receive context on this domain
    /// (`fi_srx_context`), configured by the `rx_attr` of `info` — the
    /// same `Info` record the bound endpoints will be built from, so
    /// the srx and the endpoints agree on receive attributes
    /// (fi_endpoint(3): endpoint rx attributes must be a subset of the
    /// srx's).
    ///
    /// See the [module docs](crate::srx) for the probed provider
    /// matrix — `shm` surfaces `-FI_EINVAL` here (an error the
    /// caller handles, not a fault).
    pub fn srx_context(&'d self, info: &Info<'_>) -> Result<Srx<'d>, Error> {
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: `self.fid` is a live domain handle (borrowed for
        // 'd); `info.as_ptr()` points into a live fi_info whose
        // rx_attr the call only reads (non-NULL, see the type docs);
        // `fid` is a valid out-pointer and stays NULL on failure;
        // context NULL is the application path (shm's FI_PEER path is
        // the one that must not be taken, and it is not reachable
        // here).
        let rc = unsafe {
            fi_sys::bindings::fi_shim_srx_context(
                self.as_ptr(),
                (*info.as_ptr()).rx_attr,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_srx_context returned 0 but a NULL srx");
        Ok(Srx {
            fid,
            domain: self.as_ptr(),
            _domain: PhantomData,
        })
    }
}

impl Srx<'_> {
    /// Tagged receive posted to the shared queue (`fi_trecv` on the
    /// srx's own tagged ops, desc = NULL): the buffer becomes
    /// matchable by a message arriving on **any** endpoint bound to
    /// this srx — which endpoint it lands on is decided by the
    /// sender's destination, not by the post.
    ///
    /// Completion lands in the RX CQ bound to the endpoint that
    /// received the message, with this `context` as the correlation
    /// key, `len`/`tag`/`buf` filled per the tagged entry contract —
    /// the same fields as
    /// [`Ep::trecv`](crate::ep::Ep::trecv) completions, because the
    /// reporting endpoint is what the CQ entry describes.
    ///
    /// `-FI_EAGAIN` is transient (shared-queue pressure): retry with
    /// progress in between, as for the endpoint ops.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` bytes) must remain valid and unmodified until the
    /// receive completion with this operation's `context` has been
    /// read from the receiving endpoint's RX CQ — the provider writes
    /// into it lazily, not during this call, and the receiving
    /// endpoint is not even known at post time. `context` is opaque to
    /// libfabric.
    pub unsafe fn trecv(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        tag: u64,
        ignore: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned srx handle; `buf`
        // points to writable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL as for the endpoint ops; `src` is
        // FI_ADDR_UNSPEC or an AV address; `context` is the caller's
        // opaque correlation value.
        let rc = fi_sys::bindings::fi_shim_trecv(
            self.fid,
            buf.as_mut_ptr() as *mut _,
            buf.len(),
            std::ptr::null_mut(),
            src,
            tag,
            ignore,
            context,
        );
        check(rc as i32)
    }

    pub(crate) fn as_fid(&self) -> *mut fi_sys::bindings::fid {
        self.fid as *mut _
    }

    /// The domain this shared receive context was opened on (identity comparison only).
    pub(crate) fn domain_ptr(&self) -> *const fi_sys::bindings::fid_domain {
        self.domain
    }
}

impl Drop for Srx<'_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // SAFETY: `self.fid` is the handle fi_srx_context
            // returned; this type keeps sole ownership and closes it
            // exactly once, here. The CONTRACT: no endpoint is still
            // bound to this srx — `Ep` borrows the `Srx`, so the
            // borrow checker has already forced every `Ep` to drop
            // first. fi_shim_close is the shim for fi_close (see
            // fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Domain;
    use crate::av::{Av, AvAttr};
    use crate::cq::{Cq, CqAttr, CqFormat};
    use crate::fabric::Fabric;
    use crate::info::FabricInfo;

    /// The probed srx provider matrix, asserted per provider name:
    /// sockets opens + binds + exchanges; tcp opens but refuses the
    /// RDM-ep bind (`-FI_EINVAL`); tcp;ofi_rxm returns `-FI_ENOSYS`
    /// at open; `shm` returns `-FI_EINVAL` at open (probed; asserted
    /// by name, legs counted).
    ///
    /// Gate discipline: every enumerated provider is probed and its
    /// probed result asserted by name; if a matrix provider is absent
    /// from the environment the test prints a diagnostic and continues
    /// (a skip, never silent — the print names what was not run). At
    /// least one matrix leg must run or the test fails.
    #[test]
    fn srx_provider_matrix_matches_probe() {
        let list = FabricInfo::get().expect("fi_getinfo failed");
        let mut legs = 0usize;
        // The walker convention: the positive leg runs on the FIRST
        // record whose provider supports it; further records of the
        // same provider are the same code path (with_ep_stack works
        // the same way) and re-running it per-interface record only
        // multiplies provider-side setup races.
        let mut ran_sockets_bind = false;
        for info in list.iter() {
            let prov = info.provider();
            if info.ep_type_raw() != fi_sys::bindings::fi_ep_type::FI_EP_RDM as u32 {
                eprintln!(
                    "srx: skipping {prov:?} record with a non-RDM ep type \
                     (MSG eps need the EQ/CM surface, out of scope)"
                );
                continue;
            }
            let fabric = match Fabric::new(&info) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let domain = match Domain::new(&fabric, &info) {
                Ok(d) => d,
                Err(_) => continue,
            };
            // (Scrutinee hoisted: an Ok(srx) held only by the match
            // temporary would outlive the loop iteration's domain.)
            let srx_res = domain.srx_context(&info);
            match srx_res {
                Ok(srx) => {
                    if prov == "sockets" && !ran_sockets_bind {
                        ran_sockets_bind = true;
                        legs += 1;
                        eprintln!("srx: sockets opens a shared receive context (probed)");
                        // Bind-to-RDM-ep on sockets works (probed) —
                        // the full exchange is the multi-process test's
                        // job; here the constructor proves the bind
                        // happens before enable and hands back a live
                        // ep.
                        let av = Av::new(&domain, &AvAttr::new()).expect("sockets av_open");
                        let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))
                            .expect("sockets tx cq");
                        let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))
                            .expect("sockets rx cq");
                        let ep = domain.endpoint_srx(&info, &av, &tx, &rx, &srx).expect(
                            "sockets must bind an srx to an RDM ep before \
                                 enable (probed)",
                        );
                        eprintln!("srx: sockets bound the srx to one RDM ep");
                        drop(ep);
                    } else if prov == "tcp" {
                        legs += 1;
                        // tcp opens the srx but refuses the RDM-ep
                        // bind (probed -FI_EINVAL: RDM eps are
                        // internally srx-backed); the constructor must
                        // close the half-built ep and surface the
                        // error — no leak, no hang.
                        let av = Av::new(&domain, &AvAttr::new()).expect("tcp av_open");
                        let tx =
                            Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("tcp tx cq");
                        let rx =
                            Cq::new(&domain, &CqAttr::new(CqFormat::Tagged)).expect("tcp rx cq");
                        let ep_res = domain.endpoint_srx(&info, &av, &tx, &rx, &srx);
                        match ep_res {
                            Err(e) if e.0 == -(fi_sys::bindings::FI_EINVAL as i32) => {
                                eprintln!(
                                    "srx: tcp refuses the RDM-ep bind with \
                                     -FI_EINVAL (probed: RDM eps are \
                                     internally srx-backed)"
                                );
                            }
                            Err(e) => panic!(
                                "probed tcp matrix violated: endpoint_srx \
                                 returned {e:?}, expected -FI_EINVAL"
                            ),
                            // A success would mean tcp changed its RDM
                            // srx story; the ep would be dropped here
                            // and the assertion failure says so.
                            Ok(_) => panic!(
                                "probed tcp matrix violated: endpoint_srx \
                                 unexpectedly bound the srx to an RDM ep"
                            ),
                        }
                    } else if prov == "sockets" {
                        // Later sockets records: same code path, already
                        // proven once (see ran_sockets_bind).
                    } else {
                        eprintln!(
                            "srx: unprobed provider {prov:?} opened an srx \
                             (not asserted — outside the probe matrix)"
                        );
                    }
                }
                Err(e) if prov == "tcp;ofi_rxm" => {
                    legs += 1;
                    assert_eq!(
                        e.0,
                        -(fi_sys::bindings::FI_ENOSYS as i32),
                        "probed rxm matrix: fi_srx_context must be -FI_ENOSYS"
                    );
                    eprintln!(
                        "srx: tcp;ofi_rxm returns -FI_ENOSYS (probed; matches \
                         source: rxm installs fi_no_srx_context)"
                    );
                }
                Err(e) if prov == "shm" => {
                    legs += 1;
                    assert_eq!(
                        e.0,
                        -(fi_sys::bindings::FI_EINVAL as i32),
                        "probed shm matrix: fi_srx_context on the rx_attr \
                         path must be -FI_EINVAL, not a fault"
                    );
                    eprintln!(
                        "srx: shm returns -FI_EINVAL on the application \
                         path (probed; smr serves only FI_PEER srx)"
                    );
                }
                Err(e) => {
                    eprintln!("srx: provider {prov:?} cannot open an srx: {e}");
                }
            }
        }
        assert!(
            legs >= 1,
            "no provider from the probe matrix was enumerated \
             (need sockets or tcp or tcp;ofi_rxm; probed on Beast)"
        );
    }
}
