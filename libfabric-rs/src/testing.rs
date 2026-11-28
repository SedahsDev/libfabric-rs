// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Test-only helpers (unit tests in this crate): the fabtests pattern
//! — walk the `fi_getinfo` list in priority order and run the test on
//! the first provider whose full tagged stack (fabric → domain → AV →
//! TX/RX CQs → endpoint) actually opens. Not every enumerated provider
//! accepts every combination under the current environment, and the
//! tests assert semantics, not a specific provider.

use crate::av::{Av, AvAttr};
use crate::cq::{Cq, CqAttr, CqFormat};
use crate::domain::Domain;
use crate::ep::Ep;
use crate::error::Error;
use crate::fabric::Fabric;
use crate::info::{FabricInfo, Info};

/// Run `f` on a live fabric/domain/AV/TX-CQ/RX-CQ/endpoint stack,
/// `av_attr` selecting the AV layout, on the first provider that can
/// build it. Panics when no provider can (a machine that cannot build
/// the stack at all cannot exercise these tests).
pub(crate) fn with_ep_stack<F>(av_attr: &AvAttr, mut f: F)
where
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_, '_, '_, '_>),
{
    walk(av_attr, 0, &mut f);
}

/// Like [`with_ep_stack`], but the provider list is queried WITH an
/// `FI_RMA | FI_ATOMICS` capability hint (hintless tcp;ofi_rxm records
/// do not advertise FI_ATOMICS — the caps-hinted query does), so the
/// endpoints the RMA/atomic unit tests probe advertise the ops. Panics
/// when no provider can build the stack with those capabilities.
pub(crate) fn with_rma_stack<F>(mut f: F)
where
    F: FnMut(&Ep<'_, '_, '_, '_, '_, '_, '_>),
{
    let need = (fi_sys::bindings::FI_RMA | fi_sys::bindings::FI_ATOMICS) as u64;
    let list = FabricInfo::get_with_caps(
        (fi_sys::bindings::FI_MSG | fi_sys::bindings::FI_TAGGED) as u64 | need,
    )
    .expect("caps-hinted fi_getinfo failed");
    walk_list(
        &list,
        &AvAttr::new(),
        need,
        &mut |_dom, _av, _tx, _rx, ep| f(ep),
    );
}

fn walk<F>(av_attr: &AvAttr, need_caps: u64, f: &mut F)
where
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_, '_, '_, '_>),
{
    let list = FabricInfo::get().expect("fi_getinfo failed");
    walk_list(&list, av_attr, need_caps, f);
}

fn walk_list<F>(list: &FabricInfo, av_attr: &AvAttr, need_caps: u64, f: &mut F)
where
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_, '_, '_, '_>),
{
    let mut last: Option<String> = None;
    let mut matched = 0usize;
    for info in list.iter() {
        if info.caps() & need_caps != need_caps {
            continue;
        }
        matched += 1;
        match try_stack(&info, av_attr, f) {
            Ok(()) => return,
            Err(e) => {
                eprintln!(
                    "provider {} ({}) unusable for the tagged stack: {e}",
                    info.provider(),
                    info.domain_name()
                );
                last = Some(format!("{}: {e}", info.provider()));
            }
        }
    }
    panic!(
        "no enumerated provider could build the \
         fabric/domain/av/tx-rx-cq/endpoint stack{}: {}",
        if need_caps != 0 {
            " with FI_RMA|FI_ATOMICS caps"
        } else {
            ""
        },
        match (matched, last) {
            (0, _) => "no provider advertised the required caps".to_string(),
            (_, Some(l)) => l,
            (_, None) => "empty provider list".to_string(),
        }
    );
}

fn try_stack<F>(info: &Info<'_>, av_attr: &AvAttr, f: &mut F) -> Result<(), Error>
where
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_, '_, '_, '_>),
{
    let fabric = Fabric::new(info)?;
    let domain = Domain::new(&fabric, info)?;
    let av = Av::new(&domain, av_attr)?;
    let tx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let rx = Cq::new(&domain, &CqAttr::new(CqFormat::Tagged))?;
    let ep = domain.endpoint(info, &av, &tx, &rx)?;
    eprintln!(
        "tagged stack on provider {} domain {}",
        info.provider(),
        info.domain_name()
    );
    f(&domain, &av, &tx, &rx, &ep);
    Ok(())
}
