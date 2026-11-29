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

/* CXI portability (Epic 7) — the FI_MR_ENDPOINT data path (fi_mr.3):
 * providers that associate memory regions with endpoints rather than
 * domains (CXI requires it, fi_cxi.7) create MRs in a disabled state;
 * the application must bind the MR to an endpoint (fi_mr_bind, flags 0
 * — fi_mr.3: "When binding the memory region to an endpoint, flags
 * should be 0") and then enable it (fi_mr_enable) before the region is
 * usable. Both dispatch through mr->fid.ops like the raw inlines. */
int fi_shim_mr_bind(struct fid_mr *mr, struct fid *bfid, uint64_t flags);

/* Enable a memory region created in the disabled state: fi_mr_enable()
 * (fi_control(mr, FI_ENABLE)). Probed on 1.22.0 tcp;ofi_rxm: rxm wires
 * no MR bind/enable ops, so both calls answer -FI_ENOSYS there — the
 * endpoint path only exists on providers that require FI_MR_ENDPOINT. */
int fi_shim_mr_enable(struct fid_mr *mr);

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

/* Epic 5 — fabric collectives (fi_collective.h, fi_av_set(3),
 * fi_join_collective(3)). All static inlines in the 1.22 headers. */

/* Ask the domain which collective ops it implements and with what
 * limits: fi_query_collective(). The inline is FI_CHECK_OP-guarded —
 * safe to call on any domain (returns -FI_ENOSYS when the provider
 * wires no query_collective). Probed (probes/epic5_probe.c, pass C):
 * -FI_ENOSYS for every op on tcp, tcp;ofi_rxm (default-view stack),
 * udp;ofi_rxd, shm, sockets and sm2; on an FI_COLLECTIVE-caps
 * tcp;ofi_rxm stack (pass D) 0 for FI_BARRIER/FI_BROADCAST/
 * FI_ALLREDUCE/FI_ALLGATHER/FI_SCATTER, -FI_ENOSYS for the rest. */
int fi_shim_query_collective(struct fid_domain *domain,
                             enum fi_collective_op coll,
                             struct fi_collective_attr *attr,
                             uint64_t flags);

/* Create an address-vector set (the collective membership object):
 * fi_av_set(). FI_CHECK_OP-guarded inline — safe on any AV. Probed:
 * -FI_ENOSYS on every default-view provider; 0 on the
 * FI_COLLECTIVE-caps tcp;ofi_rxm stack. */
int fi_shim_av_set(struct fid_av *av, struct fi_av_set_attr *attr,
                   struct fid_av_set **set, void *context);

/* Membership editing on an AV set: fi_av_set_insert() / _remove() /
 * _union() / _intersect() / _diff(), and the collective group address
 * fi_av_set_addr(). The 1.22 inlines deref set->ops UNCHECKED; the
 * CONTRACT (kept by the Rust wrapper, which only hands out AvSet
 * values produced by a successful fi_av_set) is that `set` came from
 * fi_av_set on the same AV. Probed (pass D): all six return 0 on the
 * FI_COLLECTIVE-caps tcp;ofi_rxm stack. */
int fi_shim_av_set_insert(struct fid_av_set *set, fi_addr_t addr);
int fi_shim_av_set_remove(struct fid_av_set *set, fi_addr_t addr);
int fi_shim_av_set_union(struct fid_av_set *dst,
                         const struct fid_av_set *src);
int fi_shim_av_set_intersect(struct fid_av_set *dst,
                             const struct fid_av_set *src);
int fi_shim_av_set_diff(struct fid_av_set *dst,
                        const struct fid_av_set *src);
int fi_shim_av_set_addr(struct fid_av_set *set, fi_addr_t *coll_addr);

/* Join a collective group: fi_join_collective() (ep->cm->join dispatch
 * with FI_COLLECTIVE added to flags; the inline fi_join is
 * FI_CHECK_OP-guarded, so the call itself is safe on any ep).
 * CONTRACT on `set`: 1.22.0 has NO application-managed join — the
 * only implementation (util-coll under rxm) derefs a NULL set
 * (prov/coll/src/coll_coll.c coll_join_collective), and rxm's
 * rxm_join_coll derefs util_coll_ep on non-FI_COLLECTIVE eps
 * (prov/rxm/src/rxm_ep.c) — both segfault. The Rust wrapper keeps
 * this contract by construction (join only on eps built from
 * FI_COLLECTIVE-caps info, with a non-NULL AvSet); a C caller of this
 * shim must keep it too. Probed (pass C/D): -FI_ENOSYS everywhere
 * except the FI_COLLECTIVE-caps tcp;ofi_rxm stack, where the join
 * completes with FI_JOIN_COMPLETE on the ep's bound EQ. */
int fi_shim_join_collective(struct fid_ep *ep, fi_addr_t coll_addr,
                            const struct fid_av_set *set, uint64_t flags,
                            struct fid_mc **mc, void *context);

/* The collective group address of a joined group: fi_mc_addr(). */
fi_addr_t fi_shim_mc_addr(struct fid_mc *mc);

/* Epic 5 — event queues (fi_eq.h): the join contract requires an EQ
 * bound to the endpoint before fi_join_collective (fi_collective(3)),
 * so the collective surface needs the EQ lifecycle too. Inlines
 * dispatching through eq->ops / fabric->ops; CONTRACT: valid handles
 * (the Rust wrapper's borrows keep them). */
int fi_shim_eq_open(struct fid_fabric *fabric, struct fi_eq_attr *attr,
                    struct fid_eq **eq, void *context);
ssize_t fi_shim_eq_read(struct fid_eq *eq, uint32_t *event, void *buf,
                        size_t len, uint64_t flags);
ssize_t fi_shim_eq_readerr(struct fid_eq *eq, struct fi_eq_err_entry *buf,
                           uint64_t flags);

/* Epic 5 — collective data operations on the joined ep
 * (ep->collective->X dispatch). DEVIATION FROM THE RAW 1.22 INLINES,
 * deliberate and documented: fi_barrier/fi_broadcast/fi_alltoall/
 * fi_allreduce/fi_allgather/fi_reduce_scatter/fi_reduce/fi_scatter/
 * fi_gather deref ep->collective with NO NULL check (only fi_barrier2
 * and the msg op are FI_CHECK_OP-guarded, and fi_barrier2 with
 * flags==0 falls through to the unguarded fi_barrier). Every
 * installed provider without collective support leaves ep->collective
 * NULL (probed, pass C: tcp, udp;ofi_rxd, shm, sockets, sm2) or wires
 * the fi_coll_no_* stub table (rxm's default-view eps) — so the raw
 * inline on this machine is a NULL-deref crash, not an error. These
 * shims add the guard the header omits and return -FI_ENOSYS, the
 * same errno the checked 1.22 ops already return for absent
 * functionality. Probed (pass D): all of barrier/barrier2/broadcast/
 * allreduce/allgather complete with their completion in the bound TX
 * CQ on the FI_COLLECTIVE-caps tcp;ofi_rxm stack; alltoall/reduce_
 * scatter/reduce/gather return -FI_ENOSYS (rxm wires fi_coll_no_*). */
ssize_t fi_shim_barrier(struct fid_ep *ep, fi_addr_t coll_addr, void *context);
ssize_t fi_shim_barrier2(struct fid_ep *ep, fi_addr_t coll_addr,
                         uint64_t flags, void *context);
ssize_t fi_shim_broadcast(struct fid_ep *ep, void *buf, size_t count,
                          void *desc, fi_addr_t coll_addr, fi_addr_t root_addr,
                          enum fi_datatype datatype, uint64_t flags,
                          void *context);
ssize_t fi_shim_alltoall(struct fid_ep *ep, const void *buf, size_t count,
                         void *desc, void *result, void *result_desc,
                         fi_addr_t coll_addr, enum fi_datatype datatype,
                         uint64_t flags, void *context);
ssize_t fi_shim_allreduce(struct fid_ep *ep, const void *buf, size_t count,
                           void *desc, void *result, void *result_desc,
                           fi_addr_t coll_addr, enum fi_datatype datatype,
                           enum fi_op op, uint64_t flags, void *context);
ssize_t fi_shim_allgather(struct fid_ep *ep, const void *buf, size_t count,
                          void *desc, void *result, void *result_desc,
                          fi_addr_t coll_addr, enum fi_datatype datatype,
                          uint64_t flags, void *context);
ssize_t fi_shim_reduce_scatter(struct fid_ep *ep, const void *buf,
                               size_t count, void *desc, void *result,
                               void *result_desc, fi_addr_t coll_addr,
                               enum fi_datatype datatype, enum fi_op op,
                               uint64_t flags, void *context);
ssize_t fi_shim_reduce(struct fid_ep *ep, const void *buf, size_t count,
                       void *desc, void *result, void *result_desc,
                       fi_addr_t coll_addr, fi_addr_t root_addr,
                       enum fi_datatype datatype, enum fi_op op,
                       uint64_t flags, void *context);
ssize_t fi_shim_scatter(struct fid_ep *ep, const void *buf, size_t count,
                       void *desc, void *result, void *result_desc,
                       fi_addr_t coll_addr, fi_addr_t root_addr,
                       enum fi_datatype datatype, uint64_t flags,
                       void *context);
ssize_t fi_shim_gather(struct fid_ep *ep, const void *buf, size_t count,
                       void *desc, void *result, void *result_desc,
                       fi_addr_t coll_addr, fi_addr_t root_addr,
                       enum fi_datatype datatype, uint64_t flags,
                       void *context);

#endif /* FI_SYS_SHIM_H */
