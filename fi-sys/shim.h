/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Extern wrappers for libfabric's static-inline API.
 *
 * libfabric declares most of its object API (fi_close, fi_domain,
 * fi_endpoint, fi_tsend, ...) as `static inline` functions that dispatch
 * through per-object ops tables. bindgen does not translate those
 * (verified: bindgen 0.72's generate_inline_functions emits none of
 * them), and a hand-written Rust re-implementation of the dispatch would
 * be a second source of truth for libfabric's semantics. Instead this
 * header declares plain extern wrappers (fi_shim_*) whose bodies in
 * shim.c call the real inline functions, compiled against the same
 * headers bindgen reads — so the Rust side gets extern declarations
 * with libfabric's own dispatch behavior behind them.
 *
 * The set starts with exactly what the scaffold's wrappers call
 * (fi_close, fi_domain) and grows PR by PR as more surface is wrapped;
 * nothing here is speculative.
 */
#ifndef FI_SYS_SHIM_H
#define FI_SYS_SHIM_H

#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_tagged.h>
#include <rdma/fi_rma.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_collective.h>
#include <rdma/fi_trigger.h>
#include <rdma/fi_errno.h>

/* Close a libfabric object handle (fid): fi_close(). */
int fi_shim_close(struct fid *fid);

/* Open a domain on a fabric: fi_domain(). */
int fi_shim_domain(struct fid_fabric *fabric, struct fi_info *info,
                   struct fid_domain **domain, void *context);

#endif /* FI_SYS_SHIM_H */
