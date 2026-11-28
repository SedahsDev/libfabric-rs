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

/* Epic 2 — AV/CQ/EP/tagged messaging: each wrapper calls the real
 * static-inline libfabric dispatcher, so ops-table lookup and flag
 * handling stay libfabric's own. */

int fi_shim_av_open(struct fid_domain *domain, struct fi_av_attr *attr,
                    struct fid_av **av, void *context)
{
    return fi_av_open(domain, attr, av, context);
}

int fi_shim_av_insert(struct fid_av *av, const void *addr, size_t count,
                      fi_addr_t *fi_addr, uint64_t flags, void *context)
{
    return fi_av_insert(av, addr, count, fi_addr, flags, context);
}

int fi_shim_av_lookup(struct fid_av *av, fi_addr_t fi_addr, void *addr,
                      size_t *addrlen)
{
    return fi_av_lookup(av, fi_addr, addr, addrlen);
}

const char *fi_shim_av_straddr(struct fid_av *av, const void *addr, char *buf,
                               size_t *len)
{
    return fi_av_straddr(av, addr, buf, len);
}

int fi_shim_cq_open(struct fid_domain *domain, struct fi_cq_attr *attr,
                    struct fid_cq **cq, void *context)
{
    return fi_cq_open(domain, attr, cq, context);
}

ssize_t fi_shim_cq_read(struct fid_cq *cq, void *buf, size_t count)
{
    return fi_cq_read(cq, buf, count);
}

ssize_t fi_shim_cq_readerr(struct fid_cq *cq, struct fi_cq_err_entry *buf,
                           uint64_t flags)
{
    return fi_cq_readerr(cq, buf, flags);
}

int fi_shim_endpoint(struct fid_domain *domain, struct fi_info *info,
                     struct fid_ep **ep, void *context)
{
    return fi_endpoint(domain, info, ep, context);
}

int fi_shim_ep_bind(struct fid_ep *ep, struct fid *bfid, uint64_t flags)
{
    return fi_ep_bind(ep, bfid, flags);
}

int fi_shim_enable(struct fid_ep *ep)
{
    return fi_enable(ep);
}

int fi_shim_getname(fid_t fid, void *addr, size_t *addrlen)
{
    return fi_getname(fid, addr, addrlen);
}

ssize_t fi_shim_tsend(struct fid_ep *ep, const void *buf, size_t len,
                      void *desc, fi_addr_t dest_addr, uint64_t tag,
                      void *context)
{
    return fi_tsend(ep, buf, len, desc, dest_addr, tag, context);
}

ssize_t fi_shim_trecv(struct fid_ep *ep, void *buf, size_t len, void *desc,
                      fi_addr_t src_addr, uint64_t tag, uint64_t ignore,
                      void *context)
{
    return fi_trecv(ep, buf, len, desc, src_addr, tag, ignore, context);
}

ssize_t fi_shim_tinject(struct fid_ep *ep, const void *buf, size_t len,
                        fi_addr_t dest_addr, uint64_t tag)
{
    return fi_tinject(ep, buf, len, dest_addr, tag);
}

/* Epic 3 — MR / RMA / atomics: as for Epic 2, each wrapper calls the
 * real static-inline libfabric dispatcher (domain->mr for the MR
 * family, ep->rma for RMA, ep->atomic for atomics and their validity
 * probes), so ops-table lookup and flag handling stay libfabric's
 * own. */

int fi_shim_mr_reg(struct fid_domain *domain, const void *buf, size_t len,
                   uint64_t acs, uint64_t offset, uint64_t requested_key,
                   uint64_t flags, struct fid_mr **mr, void *context)
{
    return fi_mr_reg(domain, buf, len, acs, offset, requested_key, flags,
                     mr, context);
}

struct fi_info *fi_shim_allocinfo(void)
{
    return fi_allocinfo();
}

int fi_shim_mr_regattr(struct fid_domain *domain,
                       const struct fi_mr_attr *attr, uint64_t flags,
                       struct fid_mr **mr)
{
    return fi_mr_regattr(domain, attr, flags, mr);
}

void *fi_shim_mr_desc(struct fid_mr *mr)
{
    return fi_mr_desc(mr);
}

uint64_t fi_shim_mr_key(struct fid_mr *mr)
{
    return fi_mr_key(mr);
}

ssize_t fi_shim_write(struct fid_ep *ep, const void *buf, size_t len,
                      void *desc, fi_addr_t dest_addr, uint64_t addr,
                      uint64_t key, void *context)
{
    return fi_write(ep, buf, len, desc, dest_addr, addr, key, context);
}

ssize_t fi_shim_read(struct fid_ep *ep, void *buf, size_t len, void *desc,
                     fi_addr_t src_addr, uint64_t addr, uint64_t key,
                     void *context)
{
    return fi_read(ep, buf, len, desc, src_addr, addr, key, context);
}

ssize_t fi_shim_inject_write(struct fid_ep *ep, const void *buf, size_t len,
                             fi_addr_t dest_addr, uint64_t addr,
                             uint64_t key)
{
    return fi_inject_write(ep, buf, len, dest_addr, addr, key);
}

ssize_t fi_shim_atomic(struct fid_ep *ep, const void *buf, size_t count,
                       void *desc, fi_addr_t dest_addr, uint64_t addr,
                       uint64_t key, enum fi_datatype datatype,
                       enum fi_op op, void *context)
{
    return fi_atomic(ep, buf, count, desc, dest_addr, addr, key, datatype,
                    op, context);
}

ssize_t fi_shim_fetch_atomic(struct fid_ep *ep, const void *buf, size_t count,
                             void *desc, void *result, void *result_desc,
                             fi_addr_t dest_addr, uint64_t addr, uint64_t key,
                             enum fi_datatype datatype, enum fi_op op,
                             void *context)
{
    return fi_fetch_atomic(ep, buf, count, desc, result, result_desc,
                           dest_addr, addr, key, datatype, op, context);
}

ssize_t fi_shim_compare_atomic(struct fid_ep *ep, const void *buf,
                               size_t count, void *desc, const void *compare,
                               void *compare_desc, void *result,
                               void *result_desc, fi_addr_t dest_addr,
                               uint64_t addr, uint64_t key,
                               enum fi_datatype datatype, enum fi_op op,
                               void *context)
{
    return fi_compare_atomic(ep, buf, count, desc, compare, compare_desc,
                            result, result_desc, dest_addr, addr, key,
                            datatype, op, context);
}

int fi_shim_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                        enum fi_op op, size_t *count)
{
    return fi_atomicvalid(ep, datatype, op, count);
}

int fi_shim_fetch_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                              enum fi_op op, size_t *count)
{
    return fi_fetch_atomicvalid(ep, datatype, op, count);
}

int fi_shim_compare_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                                enum fi_op op, size_t *count)
{
    return fi_compare_atomicvalid(ep, datatype, op, count);
}

/* Epic 4 — counters / shared receive context / scalable endpoints: as
 * before, each wrapper calls the real static-inline libfabric dispatcher
 * so ops-table lookup and flag handling stay libfabric's own. */

int fi_shim_cntr_open(struct fid_domain *domain, struct fi_cntr_attr *attr,
                      struct fid_cntr **cntr, void *context)
{
    return fi_cntr_open(domain, attr, cntr, context);
}

uint64_t fi_shim_cntr_read(struct fid_cntr *cntr)
{
    return fi_cntr_read(cntr);
}

uint64_t fi_shim_cntr_readerr(struct fid_cntr *cntr)
{
    return fi_cntr_readerr(cntr);
}

int fi_shim_cntr_add(struct fid_cntr *cntr, uint64_t value)
{
    return fi_cntr_add(cntr, value);
}

int fi_shim_cntr_set(struct fid_cntr *cntr, uint64_t value)
{
    return fi_cntr_set(cntr, value);
}

int fi_shim_cntr_wait(struct fid_cntr *cntr, uint64_t threshold, int timeout)
{
    return fi_cntr_wait(cntr, threshold, timeout);
}

int fi_shim_srx_context(struct fid_domain *domain, struct fi_rx_attr *attr,
                        struct fid_ep **rx_ep, void *context)
{
    return fi_srx_context(domain, attr, rx_ep, context);
}

int fi_shim_scalable_ep(struct fid_domain *domain, struct fi_info *info,
                        struct fid_ep **sep, void *context)
{
    return fi_scalable_ep(domain, info, sep, context);
}

int fi_shim_tx_context(struct fid_ep *ep, int index, struct fi_tx_attr *attr,
                       struct fid_ep **tx_ep, void *context)
{
    return fi_tx_context(ep, index, attr, tx_ep, context);
}

int fi_shim_rx_context(struct fid_ep *ep, int index, struct fi_rx_attr *attr,
                       struct fid_ep **rx_ep, void *context)
{
    return fi_rx_context(ep, index, attr, rx_ep, context);
}

fi_addr_t fi_shim_rx_addr(fi_addr_t fi_addr, int rx_index, int rx_ctx_bits)
{
    return fi_rx_addr(fi_addr, rx_index, rx_ctx_bits);
}
