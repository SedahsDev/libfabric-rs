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

/* Epic 2 — AV/CQ/EP/tagged messaging surface. */

/* Open an address vector on a domain: fi_av_open(). */
int fi_shim_av_open(struct fid_domain *domain, struct fi_av_attr *attr,
                    struct fid_av **av, void *context);

/* Insert count addresses starting at addr into an AV: fi_av_insert().
 * Returns the number of addresses actually inserted (>= 0). */
int fi_shim_av_insert(struct fid_av *av, const void *addr, size_t count,
                      fi_addr_t *fi_addr, uint64_t flags, void *context);

/* Look up the address behind an fi_addr: fi_av_lookup(). */
int fi_shim_av_lookup(struct fid_av *av, fi_addr_t fi_addr, void *addr,
                      size_t *addrlen);

/* Render a raw address as a printable provider-specific string:
 * fi_av_straddr(). (libfabric has no inverse op on the AV: strings from
 * fi_av_straddr are for display, not for fi_av_insert — insertsvc takes
 * node/service names, a different format.) */
const char *fi_shim_av_straddr(struct fid_av *av, const void *addr, char *buf,
                               size_t *len);

/* Open a completion queue on a domain: fi_cq_open(). */
int fi_shim_cq_open(struct fid_domain *domain, struct fi_cq_attr *attr,
                    struct fid_cq **cq, void *context);

/* Read up to count completion entries into buf: fi_cq_read().
 * Returns the number of entries read, -FI_EAGAIN if none, -FI_EAVAIL if
 * an error completion is queued (drain it with fi_shim_cq_readerr). */
ssize_t fi_shim_cq_read(struct fid_cq *cq, void *buf, size_t count);

/* Read the pending error completion: fi_cq_readerr(). */
ssize_t fi_shim_cq_readerr(struct fid_cq *cq, struct fi_cq_err_entry *buf,
                           uint64_t flags);

/* Allocate an endpoint on a domain from a fi_info hint: fi_endpoint(). */
int fi_shim_endpoint(struct fid_domain *domain, struct fi_info *info,
                     struct fid_ep **ep, void *context);

/* Bind a resource (AV, CQ, ...) to an endpoint: fi_ep_bind(). */
int fi_shim_ep_bind(struct fid_ep *ep, struct fid *bfid, uint64_t flags);

/* Enable an endpoint for data transfers: fi_enable(). */
int fi_shim_enable(struct fid_ep *ep);

/* Query the raw provider address assigned to a fid (an endpoint):
 * fi_getname(). addr/addrlen follow the length-query pattern: a NULL
 * addr returns the required length through addrlen. */
int fi_shim_getname(fid_t fid, void *addr, size_t *addrlen);

/* Tagged send: fi_tsend(). Async: buf must stay valid until the send
 * completion is read from the bound transmit CQ. */
ssize_t fi_shim_tsend(struct fid_ep *ep, const void *buf, size_t len,
                      void *desc, fi_addr_t dest_addr, uint64_t tag,
                      void *context);

/* Tagged receive: fi_trecv(). Async: buf must stay valid until the recv
 * completion is read from the bound receive CQ. */
ssize_t fi_shim_trecv(struct fid_ep *ep, void *buf, size_t len, void *desc,
                      fi_addr_t src_addr, uint64_t tag, uint64_t ignore,
                      void *context);

/* Eager tagged send (provider copies buf synchronously, no send
 * completion): fi_tinject(). */
ssize_t fi_shim_tinject(struct fid_ep *ep, const void *buf, size_t len,
                        fi_addr_t dest_addr, uint64_t tag);

/* Epic 3 — MR / RMA / atomics surface. */

/* Allocate a zeroed fi_info with all attribute sub-structs allocated,
 * for use as fi_getinfo hints: fi_allocinfo(). */
struct fi_info *fi_shim_allocinfo(void);

/* Register exactly len bytes at buf on a domain: fi_mr_reg(). acs are
 * the FI_READ/FI_WRITE/FI_RECV/FI_SEND/FI_REMOTE_READ/FI_REMOTE_WRITE
 * access bits; requested_key is honored only by providers without
 * FI_MR_PROV_KEY (fi_mr.3). */
int fi_shim_mr_reg(struct fid_domain *domain, const void *buf, size_t len,
                   uint64_t acs, uint64_t offset, uint64_t requested_key,
                   uint64_t flags, struct fid_mr **mr, void *context);

/* Register a memory region from an attribute struct: fi_mr_regattr().
 * attr->mr_iov/iov_count fix the covered range (single iov for the
 * one-buffer surface this crate wraps). */
int fi_shim_mr_regattr(struct fid_domain *domain,
                       const struct fi_mr_attr *attr, uint64_t flags,
                       struct fid_mr **mr);

/* Provider-local descriptor for a registered region: fi_mr_desc().
 * Meaningful only to operations in the registering domain; the remote
 * peer of an RMA op never uses it (it addresses the region by
 * addr + key). */
void *fi_shim_mr_desc(struct fid_mr *mr);

/* The key a remote peer addresses this region with: fi_mr_key(). */
uint64_t fi_shim_mr_key(struct fid_mr *mr);

/* Remote write: fi_write(). Async: buf must stay valid until the send
 * completion is read from the bound transmit CQ. addr + key address the
 * peer's region (offset-based or virtual per the peer provider's
 * mr_mode, see fi_mr.3 FI_MR_VIRT_ADDR). */
ssize_t fi_shim_write(struct fid_ep *ep, const void *buf, size_t len,
                      void *desc, fi_addr_t dest_addr, uint64_t addr,
                      uint64_t key, void *context);

/* Remote read: fi_read(). Async: the provider writes the fetched data
 * into buf; buf must stay valid until the send completion is read from
 * the bound transmit CQ. */
ssize_t fi_shim_read(struct fid_ep *ep, void *buf, size_t len, void *desc,
                     fi_addr_t src_addr, uint64_t addr, uint64_t key,
                     void *context);

/* Eager remote write (provider copies buf synchronously, no send
 * completion): fi_inject_write(). */
ssize_t fi_shim_inject_write(struct fid_ep *ep, const void *buf, size_t len,
                             fi_addr_t dest_addr, uint64_t addr,
                             uint64_t key);

/* Non-fetching remote atomic: fi_atomic(). count elements of datatype
 * are read from buf. Async. */
ssize_t fi_shim_atomic(struct fid_ep *ep, const void *buf, size_t count,
                       void *desc, fi_addr_t dest_addr, uint64_t addr,
                       uint64_t key, enum fi_datatype datatype,
                       enum fi_op op, void *context);

/* Fetching remote atomic: fi_fetch_atomic(). The pre-operation value
 * lands in result. Async. */
ssize_t fi_shim_fetch_atomic(struct fid_ep *ep, const void *buf, size_t count,
                             void *desc, void *result, void *result_desc,
                             fi_addr_t dest_addr, uint64_t addr, uint64_t key,
                             enum fi_datatype datatype, enum fi_op op,
                             void *context);

/* Comparing remote atomic: fi_compare_atomic(). The pre-operation
 * value lands in result. Async. */
ssize_t fi_shim_compare_atomic(struct fid_ep *ep, const void *buf,
                               size_t count, void *desc, const void *compare,
                               void *compare_desc, void *result,
                               void *result_desc, fi_addr_t dest_addr,
                               uint64_t addr, uint64_t key,
                               enum fi_datatype datatype, enum fi_op op,
                               void *context);

/* Capability probes: fi_atomicvalid() / fi_fetch_atomicvalid() /
 * fi_compare_atomicvalid(). Return 0 and set *count to the maximum
 * supported element count when the datatype/op pair is supported, or a
 * negative errno (e.g. -FI_EOPNOTSUPP) when the provider rejects the
 * pair — a rejection here is also what the data op would return. */
int fi_shim_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                        enum fi_op op, size_t *count);
int fi_shim_fetch_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                              enum fi_op op, size_t *count);
int fi_shim_compare_atomicvalid(struct fid_ep *ep, enum fi_datatype datatype,
                                enum fi_op op, size_t *count);

/* Epic 4 — counters / shared receive context / scalable endpoints. */

/* Open a completion counter on a domain: fi_cntr_open()
 * (domain->ops->cntr_open dispatch). */
int fi_shim_cntr_open(struct fid_domain *domain, struct fi_cntr_attr *attr,
                      struct fid_cntr **cntr, void *context);

/* Counter value ops (all static-inline ops dispatches in 1.22, see
 * fi_eq.h: read/readerr/add/set/wait go through cntr->ops). */
uint64_t fi_shim_cntr_read(struct fid_cntr *cntr);
uint64_t fi_shim_cntr_readerr(struct fid_cntr *cntr);
int fi_shim_cntr_add(struct fid_cntr *cntr, uint64_t value);
int fi_shim_cntr_set(struct fid_cntr *cntr, uint64_t value);
int fi_shim_cntr_wait(struct fid_cntr *cntr, uint64_t threshold, int timeout);

/* Open a shared receive context on a domain: fi_srx_context()
 * (domain->ops->srx_ctx dispatch). attr MUST be non-NULL (the app-facing
 * providers dereference it; verified 1.22.0: tcp's xnet_srx_context reads
 * attr->caps, shm's smr_srx_context reads attr->op_flags — a NULL attr
 * segfaults rather than returning -FI_EINVAL). */
int fi_shim_srx_context(struct fid_domain *domain, struct fi_rx_attr *attr,
                       struct fid_ep **rx_ep, void *context);

/* Allocate a scalable endpoint on a domain: fi_scalable_ep()
 * (domain->ops->scalable_ep dispatch). */
int fi_shim_scalable_ep(struct fid_domain *domain, struct fi_info *info,
                        struct fid_ep **sep, void *context);

/* Retrieve transmit/receive context index idx of a scalable endpoint:
 * fi_tx_context() / fi_rx_context() (ep->ops->tx_ctx / ->rx_ctx dispatch). */
int fi_shim_tx_context(struct fid_ep *ep, int index, struct fi_tx_attr *attr,
                       struct fid_ep **tx_ep, void *context);
int fi_shim_rx_context(struct fid_ep *ep, int index, struct fi_rx_attr *attr,
                       struct fid_ep **rx_ep, void *context);

/* Receive-context addressing for scalable endpoints: fi_rx_addr(). Pure
 * arithmetic (rx_index in the HIGH rx_ctx_bits of fi_addr_t); wrapped
 * because it is a static inline in fi_domain.h. 1.22 headers have no
 * fi_tx_addr counterpart — transmit contexts share the scalable
 * endpoint's base address. */
fi_addr_t fi_shim_rx_addr(fi_addr_t fi_addr, int rx_index, int rx_ctx_bits);

#endif /* FI_SYS_SHIM_H */
