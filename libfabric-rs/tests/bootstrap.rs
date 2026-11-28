// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bootstrap smoke test: fi_getinfo → fi_fabric → fi_domain → drop.
//!
//! Runs against the real libfabric (rpath points at the install the
//! build found). There is deliberately no "skip if no libfabric" path:
//! linking already requires libfabric, so a machine without it fails at
//! build time with the build script's discovery message instead of
//! silently skipping.

use libfabric_rs::{Domain, Fabric, FabricInfo};

#[test]
fn fabric_and_domain_open_and_close() {
    let list = FabricInfo::get().expect("fi_getinfo failed");
    assert!(!list.is_empty(), "no providers enumerated");

    // Walk the providers in priority order and open the first one whose
    // fabric+domain actually opens (fabtests' standard pattern: not every
    // enumerated provider is guaranteed openable under the current
    // environment).
    let mut opened: Option<(String, String)> = None;
    for info in list.iter() {
        eprintln!(
            "trying provider={} fabric={} domain={}",
            info.provider(),
            info.fabric_name(),
            info.domain_name()
        );
        match Fabric::new(&info).and_then(|fabric| {
            let domain = Domain::new(&fabric, &info)?;
            let who = (info.provider().to_string(), info.domain_name().to_string());
            drop(domain);
            drop(fabric);
            Ok(who)
        }) {
            Ok(who) => {
                opened = Some(who);
                break;
            }
            Err(e) => eprintln!("  ... rejected: {e}"),
        }
    }
    let (provider, domain_name) =
        opened.expect("no provider in the fi_getinfo list would open a fabric+domain");
    eprintln!("opened provider={provider} domain={domain_name}");
}
