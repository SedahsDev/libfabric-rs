// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Close gates: the per-object barrier that keeps an endpoint's
//! bring-up and close from overlapping a cross-thread call on an AV,
//! CQ or counter it is bound to.
//!
//! # The window it closes
//!
//! On 1.22.0 a CQ or counter read progresses every endpoint on that
//! object's `ep_list` (`ofi_cq_progress`, prov/util/src/util_cq.c:516-529;
//! `ofi_cntr_progress`, util_cntr.c:281-294). The walk holds the
//! object's `ep_list_lock`, but that lock does NOT keep an endpoint's
//! state alive:
//!
//! - **Close.** `rxm_ep_close` (prov/rxm/src/rxm_ep.c:1209-1267) frees
//!   the connections, closes the endpoint's `msg_cq` (1236-1243) and
//!   only then calls `ofi_endpoint_close` (1267), which unlinks the
//!   endpoint from each CQ, counter and AV list (util_ep.c:270-301).
//!   A walk in between runs `rxm_ep_do_progress` on the freed `msg_cq`
//!   (rxm_cq.c:1813). shm has the same shape: `smr_ep_close` frees
//!   its srx (prov/shm/src/smr_ep.c:847-853) before
//!   `ofi_endpoint_close` (855), and `smr_av_insert` walks the AV's
//!   `ep_list` into each endpoint's region and srx (smr_av.c:130-137)
//!   with no lock held (the AV `lock` is dropped at smr_av.c:94), while
//!   bind and unlink change that list under the AV's `ep_list_lock`
//!   (util_ep.c:95-97, 297-300).
//! - **Bring-up.** `fi_ep_bind` links the endpoint into the CQ /
//!   counter list (util_ep.c:67, 160) before `fi_enable` opens
//!   rxm's `msg_cq` (rxm_ep.c:1571), so a walk between the two runs
//!   `rxm_ep_do_progress` on a NULL `msg_cq`.
//!
//! Both were reproduced as SIGSEGVs on 1.22.0 `tcp;ofi_rxm`
//! (`safe::tests::safe_ep_*`, `progress::tests::progress_handle_*`).
//!
//! # The rule
//!
//! Every [`Av`](crate::av::Av), [`Cq`](crate::cq::Cq) and
//! [`Cntr`](crate::cntr::Cntr) carries a [`CloseGate`]. Every call
//! that can reach that object from another thread (the `Sync` safe
//! handles' methods, [`ProgressHandle::progress`](crate::progress::ProgressHandle::progress))
//! holds the gate SHARED for the duration of its libfabric call. An
//! endpoint holds the gates of every AV, CQ and counter it binds
//! EXCLUSIVE across its whole bring-up (`fi_ep_bind`..`fi_enable`,
//! and the failure-path `fi_close`) and across its `fi_close`
//! ([`GateSet::close_all`]). So no gated call is inside libfabric while
//! an endpoint on that object's list is half-built or being torn
//! down, and none starts until the bring-up or close has returned.
//!
//! Calls on the same object stay concurrent with each other (shared
//! holds). There is no domain-wide state: the data operations on an
//! endpoint take no gate (the endpoint itself cannot close while a
//! `&` borrow of it is live), and two threads on two different CQs
//! never touch the same gate.
//!
//! Endpoint closes take several gates; they are taken in address
//! order, so two closes on overlapping sets cannot deadlock, and a
//! shared holder never takes a second gate.
//!
//! # The other close paths
//!
//! - **AV, CQ, counter, domain.** Each one drops only after every
//!   endpoint bound to it and every handle borrowing it (the borrow
//!   checker), so no call on it can be in flight and no list still
//!   names it. No gate needed.
//! - **Memory regions** are not gated. 1.22.0 removes an MR from the
//!   domain's key map under the same lock the incoming-RMA key check
//!   takes, before freeing it: util `ofi_mr_close` / `ofi_mr_verify`
//!   (prov/util/src/util_mr_map.c:222-238, 387-399), rxm
//!   (prov/rxm/src/rxm_domain.c:354-360, 441-462), tcp under its
//!   progress lock (prov/tcp/src/xnet_domain.c:39-52), the lock its key
//!   checks run under (xnet_progress.c:912, 972).
//! - **Domain-wide progress engines.** Plain tcp, and the tcp msg
//!   domain under rxm, run one progress engine per domain, so a read
//!   on one CQ can reach an endpoint bound to a different one, which
//!   no gate orders. 1.22.0 orders that under the engine's own lock.
//!   Progress dispatches epoll events only while holding `active_lock`
//!   (xnet_progress.c:1494-1505). On an RDM domain that lock is
//!   `rdm_lock` (xnet_progress.c:1792-1795) and `xnet_rdm_close` frees
//!   the endpoint's connections (`xnet_conn`, xnet.h:284-286) under it
//!   (xnet_rdm.c:777-787; the free itself asserts the lock,
//!   xnet_rdm_cm.c:274). On a MSG domain (rxm's tcp msg domain is one)
//!   `active_lock` is `ep_lock` (xnet_progress.c:1796-1799) and
//!   `xnet_ep_close` takes the endpoint off the engine under that lock
//!   (xnet_ep.c:592-600). `xnet_srx_close` drains under `active_lock`
//!   (xnet_srx.c:863-868).
//!   That is the provider's `FI_THREAD_SAFE` promise, read for these
//!   paths; providers not audited here rest on fi_domain(3) for it.

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The most gates one endpoint can hold: AV, TX CQ, RX CQ, TX counter,
/// RX counter.
const MAX_GATES: usize = 5;

/// A shared/exclusive barrier between cross-thread calls on one
/// libfabric object and the bring-up / close of the endpoints bound to
/// it (module docs).
///
/// The lock lives in an [`Arc`], not in the `Av`/`Cq`/`Cntr` value.
/// Those values move: an endpoint stores clones of the gates it binds,
/// and a later move of the object (including after a lifetime transmute,
/// the openshmem-rs `Box::leak` pattern) must not dangle that clone.
/// Two clones are one lock; identity for the lock order is the
/// allocation address ([`CloseGate::addr`]).
#[derive(Clone)]
pub(crate) struct CloseGate(Arc<RwLock<()>>);

impl CloseGate {
    pub(crate) fn new() -> CloseGate {
        CloseGate(Arc::new(RwLock::new(())))
    }

    /// The lock's allocation address: the order key, and the identity
    /// two clones of one gate share.
    fn addr(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// Hold the gate shared for one libfabric call on the object.
    /// Poisoning carries no meaning here (the guarded value is `()`, and
    /// an exclusive holder only ever runs `fi_ep_bind` / `fi_enable` /
    /// `fi_close`), so a poisoned gate is entered all the same.
    pub(crate) fn enter(&self) -> RwLockReadGuard<'_, ()> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The gates of the objects one endpoint binds, deduplicated (the TX
/// and RX CQ, or counter, may be one object) and sorted by the lock's
/// allocation address (the lock order).
///
/// Each entry is an [`Arc`] clone of the bound object's gate, taken
/// while the object was borrowed. Moving the object afterwards moves
/// its clone of the same `Arc`; this set keeps its own, so `close_all`
/// never follows a pointer into the moved value.
pub(crate) struct GateSet {
    gates: Vec<CloseGate>,
}

impl GateSet {
    /// Collect `gates` (at most [`MAX_GATES`] distinct ones).
    pub(crate) fn new(gates: impl IntoIterator<Item = CloseGate>) -> GateSet {
        let mut gates: Vec<CloseGate> = gates.into_iter().collect();
        gates.sort_by_key(CloseGate::addr);
        gates.dedup_by(|a, b| a.addr() == b.addr());
        assert!(
            gates.len() <= MAX_GATES,
            "an endpoint binds at most {MAX_GATES} gated objects"
        );
        GateSet { gates }
    }

    /// Hold every gate in the set exclusive, in address order, until
    /// the returned guards drop.
    pub(crate) fn close_all(&self) -> Vec<RwLockWriteGuard<'_, ()>> {
        self.gates.iter().map(CloseGate::exclusive).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_is_deduplicated_and_address_ordered() {
        let gates = [CloseGate::new(), CloseGate::new(), CloseGate::new()];
        let set = GateSet::new([
            gates[2].clone(),
            gates[0].clone(),
            gates[2].clone(),
            gates[1].clone(),
            gates[0].clone(),
        ]);
        assert_eq!(set.gates.len(), 3);
        assert!(set.gates.windows(2).all(|w| w[0].addr() < w[1].addr()));
        let held = set.close_all();
        assert_eq!(held.len(), 3);
        // Exclusive means no shared entry while held.
        assert!(gates.iter().all(|g| g.0.try_read().is_err()));
        drop(held);
        assert!(gates.iter().all(|g| g.0.try_read().is_ok()));
    }

    #[test]
    fn a_set_survives_moving_the_object_that_opened_the_gate() {
        // The openshmem-rs leak pattern moves the Av/Cq/Cntr after the
        // endpoint has cloned their gates. The set must lock the same
        // allocation the moved value still holds.
        let gate = CloseGate::new();
        let set = GateSet::new([gate.clone()]);
        let moved = gate;
        let held = set.close_all();
        assert!(moved.0.try_read().is_err());
        drop(held);
        assert!(moved.0.try_read().is_ok());
    }

    #[test]
    fn an_exclusive_hold_waits_for_a_shared_one() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let gate = CloseGate::new();
        let closed = AtomicBool::new(false);
        std::thread::scope(|s| {
            let shared = gate.enter();
            s.spawn(|| {
                let set = GateSet::new([gate.clone()]);
                let held = set.close_all();
                closed.store(true, Ordering::SeqCst);
                drop(held);
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(
                !closed.load(Ordering::SeqCst),
                "exclusive got in under a shared hold"
            );
            drop(shared);
        });
        assert!(closed.load(Ordering::SeqCst));
    }
}
