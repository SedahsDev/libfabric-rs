// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Endpoint: `fi_endpoint` + `fi_ep_bind` + `fi_enable`, and the tagged
//! messaging operations (`fi_tsend`/`fi_trecv`/`fi_tinject`).

use crate::av::{Av, FiAddr};
use crate::cntr::{Cntr, CntrBind};
use crate::coll::CollEp;
use crate::cq::Cq;
use crate::domain::Domain;
use crate::eq::Eq;
use crate::error::{check, Error};
use crate::gate::{CloseGate, GateSet};
use crate::info::Info;
use crate::srx::Srx;
use std::marker::PhantomData;

/// An active endpoint (`fi_endpoint`): the object that transmits and
/// receives, bound to its address vector and completion queues
/// (`fi_ep_bind`) and enabled (`fi_enable`) by the constructor.
///
/// The constructor performs the full, mandatory lifecycle from
/// fi_endpoint(3): create from an `fi_info` hint → bind the AV → bind
/// the TX CQ with `FI_TRANSMIT` → bind the RX CQ with `FI_RECV` →
/// `fi_enable`. There is no way to obtain an unbound or unenabled
/// `Ep` through safe code, so no data operation can be posted to a
/// half-built endpoint.
///
/// Two optional resources ride the same bind-before-enable lifecycle
/// through dedicated constructors: completion counters
/// ([`Domain::endpoint_cntr`], TX with `FI_SEND` + RX with
/// `FI_RECV`; [`Domain::endpoint_cntr_with`] for explicit
/// [`CntrBind`] flags), a shared receive context
/// ([`Domain::endpoint_srx`], flags 0), or both
/// ([`Domain::endpoint_cntr_srx`]); Epic 5 adds the event queue of
/// the collective join lifecycle ([`Domain::endpoint_coll`], flags 0
/// — the EQ every `fi_join_collective` completes into; that
/// constructor's return type, [`CollEp`], is
/// the only one carrying the join). Their
/// borrows are lifetime parameters `'c`/`'sr`/`'eq` of this type, so
/// the close order (endpoint before counters/srx/EQ, like before
/// every bound resource) is borrow-checked, not hoped for.
///
/// SAFETY: this type KEEPS sole ownership of the `fid_ep` returned
/// by `fi_endpoint` — closed exactly once, in `Drop`, via `fi_close` —
/// and borrows of the [`Domain`], [`Av`], both [`Cq`]s and the
/// optional [`Cntr`]s/[`Srx`] it was built from, so the close order
/// (endpoint **before** every bound resource) is borrow-checked, not
/// hoped for: an `Ep` cannot outlive the AV, CQs, counters or srx it
/// dispatches through. The CONTRACT it demands for the unsafe
/// tagged operations is per-operation and stated on each. Pinned
/// `!Send + !Sync` (charter discipline, `src/threading_assert.rs`): the
/// domain's FI_THREAD_* model is unknown to this wrapper, so safe code
/// may not move or share an `Ep` across threads.
pub struct Ep<'d, 'av, 'tx, 'rx, 'c, 'sr, 'eq> {
    fid: *mut fi_sys::bindings::fid_ep,
    /// The close gates of the AV, CQs and counters this endpoint binds
    /// ([`crate::gate`]), held exclusive across its `fi_close` (Drop).
    /// The gates live inside the objects the `PhantomData` fields below
    /// borrow, so they outlive this endpoint.
    gates: GateSet,
    /// Whether the `fi_info` this endpoint was created from had
    /// `FI_COLLECTIVE` in its caps — the constructor's own reading of
    /// its input, kept as the DEFENSE-IN-DEPTH input of the join
    /// gate (the primary gate is the type: only
    /// [`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll)
    /// produces a `CollEp`, and it refuses cap-less info). On
    /// 1.22.0, ANY join on an rxm ep built WITHOUT the cap
    /// derefs a NULL `util_coll_ep` inside `rxm_join_coll`
    /// (`probes/epic5_fix_probe.c` cell N2; prov/rxm/src/rxm_ep.c).
    from_coll_info: bool,
    /// The domain this endpoint was created on (identity comparison
    /// only, never dereferenced): what [`Mr::bind_ep`](crate::mr::Mr::bind_ep)
    /// compares against the MR's own domain before `fi_mr_bind`.
    domain: *const fi_sys::bindings::fid_domain,
    _domain: PhantomData<&'d Domain<'d>>,
    _av: PhantomData<&'av Av<'d>>,
    _tx_cq: PhantomData<&'tx Cq<'d>>,
    _rx_cq: PhantomData<&'rx Cq<'d>>,
    _tx_cntr: PhantomData<&'c Cntr<'d>>,
    _rx_cntr: PhantomData<&'c Cntr<'d>>,
    _srx: PhantomData<&'sr Srx<'d>>,
    _eq: PhantomData<&'eq Eq<'eq>>,
}

impl<'d> Domain<'d> {
    /// Create an endpoint from the `fi_info` hint `info` and bring it
    /// to the enabled state (`fi_endpoint` → `fi_ep_bind` AV →
    /// `fi_ep_bind` TX CQ with `FI_TRANSMIT` → `fi_ep_bind` RX CQ with
    /// `FI_RECV` → `fi_enable`).
    ///
    /// `tx` receives completions for transmit operations
    /// ([`Ep::tsend`]), `rx` for receives ([`Ep::trecv`]); both must be
    /// on this domain (the `'d` borrow states it). On any step's
    /// failure the partially-built endpoint is closed and the error
    /// returned — no handle leaks.
    pub fn endpoint<'av, 'tx, 'rx>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx, 'd, 'd, 'd>, Error> {
        // SAFETY: `fid` is the live owned endpoint handle; the bound
        // fids are live (borrowed for the endpoint's whole lifetime);
        // flags are the fi_ep_bind(3) completion-route bits; fi_enable
        // takes no arguments. All calls only touch libfabric state
        // through valid handles. On failure bring_up closes the ep.
        let (fid, gates) = self.ep_bring_up(
            info,
            &[BindStep::av(av), BindStep::cq_tx(tx), BindStep::cq_rx(rx)],
        )?;
        Ok(Ep {
            fid,
            gates,
            from_coll_info: info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64) != 0,
            domain: self.as_ptr(),
            _domain: PhantomData,
            _av: PhantomData,
            _tx_cq: PhantomData,
            _rx_cq: PhantomData,
            _tx_cntr: PhantomData,
            _rx_cntr: PhantomData,
            _srx: PhantomData,
            _eq: PhantomData,
        })
    }

    /// Like [`Domain::endpoint`], additionally binding `tx_cntr`
    /// with `FI_SEND` and `rx_cntr` with `FI_RECV` before
    /// `fi_enable`: every successful send (tagged message) on this
    /// endpoint increments `tx_cntr`, every successful receive
    /// `rx_cntr` (fi_endpoint(3), the counter bind flags).
    ///
    /// **The TX counter is bound `FI_SEND` only, so it never counts RMA
    /// or atomic completions** (`write`/`read`/`atomic`/... complete as
    /// `FI_WRITE`/`FI_READ` events; measured on 1.22.0 `tcp;ofi_rxm`,
    /// `probes/progress_probes.md` S7: the counter stays 0). To count those, use
    /// [`Domain::endpoint_cntr_with`] with e.g.
    /// `CntrBind::SEND | CntrBind::WRITE | CntrBind::READ`. This
    /// function is exactly `endpoint_cntr_with(.., tx_cntr,
    /// CntrBind::SEND, rx_cntr, CntrBind::RECV)`.
    ///
    /// The same counter may be bound to several endpoints (the
    /// credit/responder pattern); each endpoint may bind only one
    /// counter per operation type. A shared RX counter counting
    /// receives on BOTH of two srx-bound endpoints is probed in the
    /// committed C probe (`probes/epic4_probe.c`, default srx path —
    /// reads 1 after the ping-side completion, 2 after the pong-side;
    /// SOCKET ONLY, the other providers do not reach that path);
    /// the Rust multi-process test uses per-endpoint counter pairs
    /// (to observe dispatch) and is not the witness for the sharing.
    pub fn endpoint_cntr<'av, 'tx, 'rx, 'c>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
        tx_cntr: &'c Cntr<'d>,
        rx_cntr: &'c Cntr<'d>,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx, 'c, 'd, 'd>, Error> {
        self.endpoint_cntr_with(
            info,
            av,
            tx,
            rx,
            tx_cntr,
            CntrBind::SEND,
            rx_cntr,
            CntrBind::RECV,
        )
    }

    /// Like [`Domain::endpoint_cntr`], with the counter bind flags
    /// chosen by the caller: `tx_cntr` is bound with `tx_bind` and
    /// `rx_cntr` with `rx_bind` (`fi_ep_bind(3)` counter flags,
    /// [`CntrBind`]), before `fi_enable`.
    ///
    /// The flags decide what each counter counts. For a counter that
    /// moves with every one-sided operation this endpoint initiates,
    /// bind `CntrBind::WRITE | CntrBind::READ` (plus `SEND` to keep
    /// counting tagged sends). Measured on 1.22.0 `tcp;ofi_rxm`:
    /// `SEND | WRITE | READ` counted 100 002 completions for 10⁵
    /// operations plus two warm-ups, exactly (`probes/progress_probes.md` Q3c, C5);
    /// `tests/progress_handle.rs` asserts the exact count.
    /// `REMOTE_WRITE`/`REMOTE_READ` need `FI_RMA_EVENT` in `info`'s caps
    /// (see [`CntrBind`]). A flag set the provider rejects fails the
    /// bind; the half-built endpoint is closed and the error returned.
    ///
    /// The two counters may be the same `Cntr` (one counter, two
    /// binds), as fi_ep_bind(3) allows.
    ///
    /// Every resource must come from THIS domain: an AV, CQ, counter
    /// (or, on [`Domain::endpoint_cntr_srx`], srx) opened on another
    /// domain of the same fabric is refused with `-FI_EINVAL` before
    /// any `fi_ep_bind` (libfabric 1.22 itself accepts it on `tcp` and
    /// `shm`). This is what keeps [`Domain::progress_handle`]'s
    /// `FI_THREAD_SAFE` check meaningful: the endpoints a counter's
    /// `fi_cntr_read` progresses are all endpoints of the counter's own
    /// domain. All endpoint constructors share this check.
    #[allow(clippy::too_many_arguments)]
    pub fn endpoint_cntr_with<'av, 'tx, 'rx, 'c>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
        tx_cntr: &'c Cntr<'d>,
        tx_bind: CntrBind,
        rx_cntr: &'c Cntr<'d>,
        rx_bind: CntrBind,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx, 'c, 'd, 'd>, Error> {
        // SAFETY: as endpoint(), plus two live counter handles bound
        // with the caller's fi_ep_bind(3) counter flags (CntrBind can
        // only carry the named FI_* bind bits).
        let (fid, gates) = self.ep_bring_up(
            info,
            &[
                BindStep::av(av),
                BindStep::cq_tx(tx),
                BindStep::cq_rx(rx),
                BindStep::cntr(tx_cntr, tx_bind),
                BindStep::cntr(rx_cntr, rx_bind),
            ],
        )?;
        Ok(Ep {
            fid,
            gates,
            from_coll_info: info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64) != 0,
            domain: self.as_ptr(),
            _domain: PhantomData,
            _av: PhantomData,
            _tx_cq: PhantomData,
            _rx_cq: PhantomData,
            _tx_cntr: PhantomData,
            _rx_cntr: PhantomData,
            _srx: PhantomData,
            _eq: PhantomData,
        })
    }

    /// Like [`Domain::endpoint`], additionally binding the shared
    /// receive context `srx` (flags 0) before `fi_enable`: this
    /// endpoint receives through the shared queue — receives are
    /// posted on the [`Srx`], and a posted buffer may be consumed by
    /// a message arriving on **any** endpoint bound to the same srx
    /// (the multi-endpoint dispatch contract, see [`crate::srx`]).
    ///
    /// Probed on 1.22.0: works on `sockets`; `tcp` refuses the bind
    /// with `-FI_EINVAL` (its RDM endpoints are internally
    /// srx-backed); `tcp;ofi_rxm` fails at `fi_srx_context` with
    /// `-FI_ENOSYS` already.
    pub fn endpoint_srx<'av, 'tx, 'rx, 'sr>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
        srx: &'sr Srx<'d>,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx, 'd, 'sr, 'd>, Error> {
        // SAFETY: as endpoint(), plus the live srx handle bound with
        // flags 0 (the only bind the shared-context model defines).
        let (fid, gates) = self.ep_bring_up(
            info,
            &[
                BindStep::av(av),
                BindStep::cq_tx(tx),
                BindStep::cq_rx(rx),
                BindStep::srx(srx),
            ],
        )?;
        Ok(Ep {
            fid,
            gates,
            from_coll_info: info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64) != 0,
            domain: self.as_ptr(),
            _domain: PhantomData,
            _av: PhantomData,
            _tx_cq: PhantomData,
            _rx_cq: PhantomData,
            _tx_cntr: PhantomData,
            _rx_cntr: PhantomData,
            _srx: PhantomData,
            _eq: PhantomData,
        })
    }

    /// The full optional-resource lifecycle: counters AND shared
    /// receive context on one endpoint — [`Domain::endpoint_cntr`] and
    /// [`Domain::endpoint_srx`] combined, for the receive pattern that
    /// counts through shared queues (the multi-process test's PE0:
    /// two srx-bound endpoints, each with its own counter pair).
    /// Two srx-bound endpoints sharing ONE RX counter is the
    /// committed C probe's default srx path (`probes/epic4_probe.c`),
    /// not `tests/cntr_srx_ping.rs`.
    ///
    /// Eight parameters, each one a bound resource (or the hint that
    /// builds the endpoint) with its own borrow — this is
    /// `fi_endpoint` + the `fi_ep_bind` list, stated explicitly rather
    /// than hidden behind an options struct that would obscure which
    /// binds happen before `fi_enable`.
    #[allow(clippy::too_many_arguments)]
    pub fn endpoint_cntr_srx<'av, 'tx, 'rx, 'c, 'sr>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
        tx_cntr: &'c Cntr<'d>,
        rx_cntr: &'c Cntr<'d>,
        srx: &'sr Srx<'d>,
    ) -> Result<Ep<'d, 'av, 'tx, 'rx, 'c, 'sr, 'd>, Error> {
        // SAFETY: as endpoint_cntr(), plus the live srx handle bound
        // with flags 0.
        let (fid, gates) = self.ep_bring_up(
            info,
            &[
                BindStep::av(av),
                BindStep::cq_tx(tx),
                BindStep::cq_rx(rx),
                BindStep::cntr_tx(tx_cntr),
                BindStep::cntr_rx(rx_cntr),
                BindStep::srx(srx),
            ],
        )?;
        Ok(Ep {
            fid,
            gates,
            from_coll_info: info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64) != 0,
            domain: self.as_ptr(),
            _domain: PhantomData,
            _av: PhantomData,
            _tx_cq: PhantomData,
            _rx_cq: PhantomData,
            _tx_cntr: PhantomData,
            _rx_cntr: PhantomData,
            _srx: PhantomData,
            _eq: PhantomData,
        })
    }

    /// The collective-join endpoint: [`Domain::endpoint`], plus the
    /// event queue `eq` bound with flags 0 before `fi_enable` — the
    /// bind fi_collective(3) demands ("an endpoint must be bound to
    /// an event queue prior to calling fi_join_collective"; the
    /// completion arrives as an `FI_JOIN_COMPLETE` EQ event, probed
    /// in `probes/epic5_probe.c` pass D).
    ///
    /// Returns a [`CollEp`] — the ONLY type
    /// with a `join_collective` method. That is the fix for the
    /// crash the caps bit alone could not close: on 1.22.0 a join
    /// on a caps ep with NO bound EQ is **accepted** (`rc` 0,
    /// non-NULL mc) and the first progress pump afterwards
    /// segfaults (`coll_join_comp` container_ofs `ep->util_ep.eq`,
    /// prov/coll/src/coll_coll.c; probed, `probes/epic5_fix_probe.c`
    /// cell N1) — and no `bool` copied from the info or dummy `'eq`
    /// lifetime can tell a bound EQ from an unbound one. The
    /// constructor binds the EQ here, by construction, so the type
    /// it hands out carries that fact.
    ///
    /// `info` must be an `FI_COLLECTIVE`-caps record: this
    /// constructor refuses cap-less `info` with `-FI_ENOSYS` before
    /// creating the endpoint, because ANY join on a cap-less rxm ep
    /// segfaults 1.22.0 — the non-NULL-set form included
    /// (`rxm_join_coll` derefs the NULL `util_coll_ep`,
    /// prov/rxm/src/rxm_ep.c; probed, fix-probe cell N2) — and a
    /// `CollEp` built from cap-less info would be a joinable crash.
    /// On 1.22.0 only `tcp;ofi_rxm` answers the `FI_COLLECTIVE`
    /// caps hint (probe pass B).
    pub fn endpoint_coll<'av, 'tx, 'rx, 'eq>(
        &'d self,
        info: &Info<'_>,
        av: &'av Av<'d>,
        eq: &'eq Eq<'_>,
        tx: &'tx Cq<'d>,
        rx: &'rx Cq<'d>,
    ) -> Result<CollEp<'d, 'av, 'tx, 'rx, 'eq>, Error> {
        if info.caps() & (fi_sys::bindings::FI_COLLECTIVE as u64) == 0 {
            // Not a bug in the caller's protocol: the honest errno
            // for "no collective surface on this stack" (what the
            // probed ENOSYS providers answer) — minus the provider
            // segfault any join on a cap-less rxm ep would add
            // (fix-probe N2).
            return Err(Error(-(fi_sys::bindings::FI_ENOSYS as i32)));
        }
        // SAFETY: as endpoint(), plus the live EQ handle bound with
        // flags 0 (fi_ep_bind(3) reserves no EQ bind flags; the probe
        // binds its EQ exactly this way before enabling).
        let (fid, gates) = self.ep_bring_up(
            info,
            &[
                BindStep::av(av),
                BindStep::eq(eq),
                BindStep::cq_tx(tx),
                BindStep::cq_rx(rx),
            ],
        )?;
        Ok(CollEp {
            ep: Ep {
                fid,
                gates,
                // The constructor already verified the caps above,
                // so this is always true here; the join re-checks
                // it as defense-in-depth (coll.rs).
                from_coll_info: true,
                domain: self.as_ptr(),
                _domain: PhantomData,
                _av: PhantomData,
                _tx_cq: PhantomData,
                _rx_cq: PhantomData,
                _tx_cntr: PhantomData,
                _rx_cntr: PhantomData,
                _srx: PhantomData,
                // SAFETY note on the 'eq variance: `eq: &'eq Eq<'feq>`
                // for some fabric lifetime 'feq outlives 'eq; Eq<'_>
                // is covariant in its parameter (PhantomData<&Fabric>
                // borrow), so shortening to &'eq Eq<'eq> is the same
                // borrow, not a new promise.
                _eq: PhantomData,
            },
        })
    }

    /// `fi_endpoint(info)` and the no-handle-leaks contract shared by
    /// every public constructor.
    fn ep_create(&self, info: &Info<'_>) -> Result<*mut fi_sys::bindings::fid_ep, Error> {
        let mut fid: *mut fi_sys::bindings::fid_ep = std::ptr::null_mut();
        // SAFETY: `self.fid` is a live domain handle (borrowed for
        // 'd); `info` points into a live fi_info the call only reads;
        // `fid` is a valid out-pointer and stays NULL on failure;
        // context NULL is documented as permitted.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_endpoint(
                self.as_ptr(),
                info.as_ptr() as *mut _,
                &mut fid,
                std::ptr::null_mut(),
            )
        };
        check(rc)?;
        assert!(!fid.is_null(), "fi_endpoint returned 0 but a NULL ep");
        Ok(fid)
    }

    /// The full bring-up shared by every public constructor: refuse a
    /// resource of another domain, create the endpoint (`fi_endpoint`),
    /// bind each resource with its fi_ep_bind(3) flags, then
    /// `fi_enable`. On any step's failure the partially-built endpoint
    /// is closed and the error returned — no handle leaks.
    ///
    /// The gates of the bound AV, CQs and counters ([`crate::gate`])
    /// are held exclusive from the first `fi_ep_bind` until `fi_enable`
    /// (or the failure-path `fi_close`) returns: `fi_ep_bind` links the
    /// endpoint into each CQ / counter list (prov/util/src/util_ep.c:
    /// 40-67, 102-160) before rxm's `fi_enable` opens the endpoint's
    /// `msg_cq` (prov/rxm/src/rxm_ep.c:1571), and a gated read walking
    /// that list in between would progress a NULL `msg_cq`
    /// (rxm_cq.c:1813). The returned [`GateSet`] is the endpoint's, for
    /// its close.
    fn ep_bring_up(
        &self,
        info: &Info<'_>,
        binds: &[BindStep],
    ) -> Result<(*mut fi_sys::bindings::fid_ep, GateSet), Error> {
        // Refuse a resource from another domain BEFORE anything is
        // created or bound (libfabric 1.22 would accept the bind: see
        // Domain::check_same_domain). The endpoint is created on
        // `self`, so `self` is the endpoint's domain. A refused call
        // makes no libfabric call at all.
        if let Some(e) = binds
            .iter()
            .filter_map(|step| step.domain)
            .find_map(|d| self.check_same_domain(d).err())
        {
            return Err(e);
        }
        let fid = self.ep_create(info)?;
        let gates = GateSet::new(binds.iter().filter_map(|step| step.gate.clone()));
        let held = gates.close_all();
        // SAFETY: `fid` is the live endpoint handle just created; the
        // bound fids are live (borrowed for the endpoint's whole
        // lifetime in the callers' signatures); flags are the
        // fi_ep_bind(3) completion-route bits each Bind carries;
        // fi_enable takes no arguments. All calls only touch
        // libfabric state through valid handles.
        // The bind/enable sequence must run inside a value-carrying
        // block (NOT `?`): a `?` here returns from `ep_bring_up`
        // directly and skips the failure-path close below — the fid
        // leaks on every bind failure. Keep the Result in `bring_up`
        // so the `if let Err` arm sees it.
        let bring_up = unsafe {
            let mut result = Ok(());
            for step in binds {
                match check(fi_sys::bindings::fi_shim_ep_bind(fid, step.fid, step.flags)) {
                    Ok(()) => {}
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if result.is_ok() {
                result = check(fi_sys::bindings::fi_shim_enable(fid));
            }
            result
        };
        if let Err(e) = bring_up {
            // SAFETY: `fid` is the live, owned endpoint handle; the
            // bind/enable sequence failed, so closing it here is the
            // no-leak path. It has not been closed before (sole
            // ownership, created in ep_create) and the failure return
            // drops the only reference to it.
            unsafe {
                fi_sys::bindings::fi_shim_close(fid as *mut fi_sys::bindings::fid);
            }
            drop(held);
            return Err(e);
        }
        drop(held);
        Ok((fid, gates))
    }
}

/// One bind step of an endpoint bring-up: the resource handle and its
/// `fi_ep_bind` flags. Private to the constructor machinery; the
/// borrow that keeps each resource alive is held by the *constructor's*
/// signature (it becomes a `PhantomData` lifetime of the returned
/// `Ep`), so this step only carries the raw pair through one call.
struct BindStep {
    fid: *mut fi_sys::bindings::fid,
    flags: u64,
    /// The domain a domain-scoped resource (AV, CQ, counter, srx) was
    /// opened on; `None` for the fabric-scoped EQ. `ep_bring_up`
    /// refuses a step whose domain is not the endpoint's
    /// ([`Domain::check_same_domain`]) before any `fi_ep_bind`.
    domain: Option<*const fi_sys::bindings::fid_domain>,
    /// The close gate of a gated resource (AV, CQ, counter;
    /// [`crate::gate`]): an [`Arc`](crate::gate::CloseGate) clone, so a
    /// later move of the resource does not dangle it. `ep_bring_up`
    /// holds it exclusive from the first `fi_ep_bind` to the end of
    /// `fi_enable`, and the endpoint holds it exclusive across its
    /// `fi_close`. `None` for the srx and the EQ (no cross-thread caller
    /// reaches them).
    gate: Option<CloseGate>,
}

impl BindStep {
    /// The AV bind: flags 0 (fi_endpoint(3) reserves no AV bind flags).
    fn av(res: &Av<'_>) -> BindStep {
        BindStep {
            fid: res.as_fid(),
            flags: 0,
            domain: Some(res.domain_ptr()),
            gate: Some(res.gate().clone()),
        }
    }

    /// The TX CQ bind: `FI_TRANSMIT` routes send completions there.
    fn cq_tx(cq: &Cq<'_>) -> BindStep {
        BindStep {
            fid: cq.as_fid(),
            flags: fi_sys::bindings::FI_TRANSMIT as u64,
            domain: Some(cq.domain_ptr()),
            gate: Some(cq.gate().clone()),
        }
    }

    /// The RX CQ bind: `FI_RECV` routes receive completions there.
    fn cq_rx(cq: &Cq<'_>) -> BindStep {
        BindStep {
            fid: cq.as_fid(),
            flags: fi_sys::bindings::FI_RECV as u64,
            domain: Some(cq.domain_ptr()),
            gate: Some(cq.gate().clone()),
        }
    }

    /// A counter bind with explicit fi_ep_bind(3) counter flags.
    fn cntr(cntr: &Cntr<'_>, bind: CntrBind) -> BindStep {
        BindStep {
            fid: cntr.as_fid(),
            flags: bind.bits(),
            domain: Some(cntr.domain_ptr()),
            gate: Some(cntr.gate().clone()),
        }
    }

    /// The TX counter bind: `FI_SEND` counts successful sends.
    fn cntr_tx(cntr: &Cntr<'_>) -> BindStep {
        BindStep::cntr(cntr, CntrBind::SEND)
    }

    /// The RX counter bind: `FI_RECV` counts successful receives.
    fn cntr_rx(cntr: &Cntr<'_>) -> BindStep {
        BindStep::cntr(cntr, CntrBind::RECV)
    }

    /// The shared receive context bind: flags 0 (the only bind the
    /// shared-context model defines, fabtests shared_ctx.c).
    fn srx(res: &Srx<'_>) -> BindStep {
        BindStep {
            fid: res.as_fid(),
            flags: 0,
            domain: Some(res.domain_ptr()),
            gate: None,
        }
    }

    /// The event-queue bind: flags 0 (fi_ep_bind(3) reserves no EQ
    /// bind flags; this is the bind the collective-join contract
    /// requires, fi_collective(3)).
    fn eq(res: &Eq<'_>) -> BindStep {
        // Fabric-scoped (fi_eq_open takes the fabric), so there is no
        // domain to compare; util EQs lock with a real mutex
        // unconditionally (prov/util/src/util_eq.c).
        BindStep {
            fid: res.as_fid(),
            flags: 0,
            domain: None,
            gate: None,
        }
    }
}

impl Ep<'_, '_, '_, '_, '_, '_, '_> {
    pub(crate) fn as_fid_ep(&self) -> *mut fi_sys::bindings::fid_ep {
        self.fid
    }

    /// The domain this endpoint was created on (identity comparison only).
    pub(crate) fn domain_ptr(&self) -> *const fi_sys::bindings::fid_domain {
        self.domain
    }

    /// Whether this ep was built from an `FI_COLLECTIVE`-caps info
    /// record — the defense-in-depth input of
    /// [`CollEp::join_collective`](crate::coll::CollEp::join_collective).
    /// The TYPE is the primary gate (only
    /// [`Domain::endpoint_coll`](crate::domain::Domain::endpoint_coll)
    /// produces a [`CollEp`](crate::coll::CollEp), and it refuses
    /// cap-less info); this bit exists because the crash it mirrors
    /// (ANY join on a cap-less rxm ep is signal 11,
    /// `probes/epic5_fix_probe.c` cell N2; `rxm_join_coll` derefs the
    /// NULL `util_coll_ep`, prov/rxm/src/rxm_ep.c) deserves two
    /// independent gates.
    pub(crate) fn coll_caps(&self) -> bool {
        self.from_coll_info
    }

    /// This endpoint's raw provider address (`fi_getname`), the byte
    /// blob a peer inserts into its [`Av`] to obtain the `fi_addr_t`
    /// it sends to.
    ///
    /// Size-query pattern (verified against 1.22 tcp and tcp;ofi_rxm):
    /// the first call with a NULL buffer returns `-FI_ETOOSMALL` and
    /// writes the needed size through `len`; the second call with a
    /// buffer of that size copies the address out.
    ///
    /// Honest docs: the address is stable for the lifetime of the
    /// endpoint on 1.22's tcp-family providers; nothing here relies on
    /// cross-provider address stability, and no such promise is made.
    pub fn getname(&self) -> Result<Vec<u8>, Error> {
        let mut len: usize = 0;
        // SAFETY: `self.fid` is the live owned endpoint handle; a NULL
        // buffer with a valid length out-pointer is the size query.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_getname(
                self.fid as *mut fi_sys::bindings::fid,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc < 0 && rc != -(fi_sys::bindings::FI_ETOOSMALL as i32) {
            return Err(Error(rc));
        }
        assert!(len > 0, "fi_getname size query returned length 0");
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is exactly the `len` bytes getname itself asked
        // for; getname writes at most `len` bytes into it.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_getname(
                self.fid as *mut fi_sys::bindings::fid,
                buf.as_mut_ptr() as *mut _,
                &mut len,
            )
        };
        check(rc)?;
        if len <= buf.len() {
            buf.truncate(len);
        }
        Ok(buf)
    }

    /// Tagged send (`fi_tsend`, desc = NULL): queue `buf` to `dest`
    /// with tag `tag`. Returns when the operation is *queued* —
    /// completion is asynchronous, reported as a `fi_cq_tagged_entry`
    /// in the TX CQ with `op_context` == `context`.
    ///
    /// **`-FI_EAGAIN` is transient, not failure**: like every fi data
    /// operation, this call can refuse to queue (connection
    /// establishment in progress, transient queue pressure). Verified
    /// against 1.22.0 `tcp;ofi_rxm`: the *first* send to a new peer
    /// always returns `-FI_EAGAIN` while rxm's eager connection
    /// handshake runs. The caller retries, driving
    /// `FI_PROGRESS_MANUAL` progress with CQ reads
    /// ([`Cq::read_tagged`]) between attempts. This wrapper does NOT
    /// hide the retry behind a loop — that would paper over the
    /// request-based semantics the charter forbids hiding.
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep (this is why the
    /// operation is `unsafe`): `buf` (all `buf.len()` bytes) must
    /// remain valid and unmodified until the send completion with this
    /// operation's `context` has been read from the TX CQ — libfabric
    /// reads the buffer lazily during transfer, not during this call.
    /// `context` is opaque to libfabric (never dereferenced by it);
    /// keep it valid until the completion is read and use it to
    /// correlate.
    ///
    /// `desc` is NULL: providers requiring a memory-region descriptor
    /// with every send (mr_mode `FI_MR_LOCAL`) are not supported until
    /// the MR epic; the tcp-family providers 1.22 exercises do not.
    pub unsafe fn tsend(
        &self,
        buf: &[u8],
        dest: FiAddr,
        tag: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle (bound
        // to the AV and CQs, enabled — the constructor's invariant);
        // `buf` points to readable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL is the no-MR case documented
        // above; `dest` came from this ep's bound AV; `context` is the
        // caller's opaque correlation value.
        let rc = fi_sys::bindings::fi_shim_tsend(
            self.fid,
            buf.as_ptr() as *const _,
            buf.len(),
            std::ptr::null_mut(),
            dest,
            tag,
            context,
        );
        check(rc as i32)
    }

    /// Tagged receive (`fi_trecv`, desc = NULL): post `buf` to receive
    /// a message with tag `tag` from `src`
    /// ([`FI_ADDR_UNSPEC`](crate::av::FI_ADDR_UNSPEC) accepts any
    /// source), ignoring the `ignore` low-order tag bits when
    /// matching. Returns when the receive is *posted* — completion is
    /// asynchronous, reported as a `fi_cq_tagged_entry` in the RX CQ
    /// with `op_context` == `context`, `len` = received bytes, `tag` =
    /// matched tag, `buf` = this buffer.
    ///
    /// `-FI_EAGAIN` is transient (receive-entry pool pressure): retry
    /// with progress in between, as for [`Ep::tsend`].
    ///
    /// # Safety
    ///
    /// The CONTRACT, which the caller must keep: `buf` (all
    /// `buf.len()` bytes) must remain valid and unmodified until the
    /// receive completion with this operation's `context` has been
    /// read from the RX CQ — the provider writes into it lazily, not
    /// during this call. `context` is opaque to libfabric.
    ///
    /// `desc` is NULL: as for [`Ep::tsend`], until the MR epic.
    pub unsafe fn trecv(
        &self,
        buf: &mut [u8],
        src: FiAddr,
        tag: u64,
        ignore: u64,
        context: *mut std::os::raw::c_void,
    ) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // points to writable bytes for the duration of the call
        // (keeping them valid until completion is the caller's
        // CONTRACT above); desc NULL as documented; `src` is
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

    /// Eager tagged send (`fi_tinject`): the provider copies `buf`
    /// synchronously into its own eager buffer, so the buffer may die
    /// the moment this returns — this operation is **safe** for that
    /// exact reason. **No send completion is generated** for an
    /// inject **that completes successfully** — a FAILED inject can
    /// still queue an error completion into the error CQ (fi_msg.3's
    /// wording), so drain errors the same way as other ops; the
    /// peer's receive completion is the only evidence a successful
    /// operation happened, and `context` correlation does not apply.
    ///
    /// Returns `-FI_EMSGSIZE` (as `Err`) when `buf` exceeds the
    /// endpoint's `inject_size` (from the `fi_info` hint it was built
    /// from); poll that error case in code instead of trying large
    /// buffers blind.
    pub fn tinject(&self, buf: &[u8], dest: FiAddr, tag: u64) -> Result<(), Error> {
        // SAFETY: `self.fid` is the live owned endpoint handle; `buf`
        // is readable for the duration of the call and the provider
        // copies it synchronously (that is fi_inject's contract — it
        // is why this wrapper is safe); `dest` came from the bound AV.
        let rc = unsafe {
            fi_sys::bindings::fi_shim_tinject(
                self.fid,
                buf.as_ptr() as *const _,
                buf.len(),
                dest,
                tag,
            )
        };
        check(rc as i32)
    }
}

impl Drop for Ep<'_, '_, '_, '_, '_, '_, '_> {
    fn drop(&mut self) {
        if !self.fid.is_null() {
            // The gates are Arc clones taken from the AV/CQs/counters
            // this Ep borrows (its PhantomData lifetimes). Holding them
            // exclusive means no gated cross-thread call (a `Sync`
            // handle's method, a `ProgressHandle::progress`) is inside
            // libfabric on any of them during the close, and none starts
            // until it returns and the endpoint is off every list
            // (crate::gate). The Arc, not a pointer into the borrowed
            // value, is what stays valid if that value is moved after a
            // lifetime transmute.
            let held = self.gates.close_all();
            // SAFETY: `self.fid` is the handle fi_endpoint returned;
            // this type keeps sole ownership and closes it exactly
            // once, here. The CONTRACT: nothing was still in flight
            // that required the endpoint — posted-but-unread
            // completions in the bound CQs are dropped with it (their
            // buffers' validity contracts end here). The borrow
            // checker has already ordered every close after this one:
            // AV, CQs and domain outlive this Ep by construction.
            // fi_shim_close is the shim for fi_close (see
            // fi-sys/shim.h).
            unsafe {
                fi_sys::bindings::fi_shim_close(self.fid as *mut fi_sys::bindings::fid);
            }
            self.fid = std::ptr::null_mut();
            drop(held);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::with_ep_stack;

    /// fi_getname is stable across calls and returns the exact bytes
    /// the AV accepts (insert+lookup agreement is asserted in the AV
    /// tests; here it is the ep's own API under test).
    #[test]
    fn ep_getname_is_stable() {
        with_ep_stack(&crate::av::AvAttr::new(), |_dom, _av, _tx, _rx, ep| {
            let a = ep.getname().expect("fi_getname failed");
            let b = ep.getname().expect("second fi_getname failed");
            assert!(!a.is_empty(), "fi_getname returned an empty address");
            assert_eq!(a, b, "fi_getname must be stable while the ep lives");
        });
    }
}
