/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Implementations for the externs declared in shim.h: each wrapper calls
 * the real static-inline libfabric function, compiled against the
 * discovered headers (see build.rs), so the dispatch semantics are
 * libfabric's own rather than a Rust re-implementation.
 */
#include "shim.h"

int fi_shim_close(struct fid *fid)
{
    return fi_close(fid);
}

int fi_shim_domain(struct fid_fabric *fabric, struct fi_info *info,
                   struct fid_domain **domain, void *context)
{
    return fi_domain(fabric, info, domain, context);
}
