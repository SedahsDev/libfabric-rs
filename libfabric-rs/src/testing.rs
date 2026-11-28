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
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_>),
{
    let list = FabricInfo::get().expect("fi_getinfo failed");
    let mut last: Option<String> = None;
    for info in list.iter() {
        match try_stack(&info, av_attr, &mut f) {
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
         fabric/domain/av/tx-rx-cq/endpoint stack: {}",
        last.expect("empty provider list")
    );
}

fn try_stack<F>(info: &Info<'_>, av_attr: &AvAttr, f: &mut F) -> Result<(), Error>
where
    F: FnMut(&Domain<'_>, &Av<'_>, &Cq<'_>, &Cq<'_>, &Ep<'_, '_, '_, '_>),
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
