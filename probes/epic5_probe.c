/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Epic 5 provider probe — the C evidence behind the collectives
 * provider matrix asserted in this crate's tests and docs.
 *
 * Standalone (not part of the build): compile and run against the
 * libfabric this crate builds against, e.g.
 *
 *   gcc -w probes/epic5_probe.c -I$FI_PREFIX/include \
 *       -L$FI_PREFIX/lib -lfabric -o /tmp/epic5_probe
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/epic5_probe            # all providers
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/epic5_probe tcp;ofi_rxm # one provider
 *
 * Usage: probe [provider spec or "default"]
 *   The provider spec (e.g. "sockets", "tcp", "tcp;ofi_rxm", "shm",
 *   "off_coll") is passed as the fi_getinfo fabric_attr->prov_name
 *   hint, the same selection FI_PROVIDER= performs.
 *
 * Env modes:
 *   PROBE_PEER_TRANSFER=1 — add FI_PEER_TRANSFER to the hints->mode.
 *     The only getinfo-visible collective provider, "off_coll", is an
 *     OFFLOAD provider: coll_getinfo (prov/coll/src/coll_init.c)
 *     hard-rejects every query without FI_PEER_TRANSFER in
 *     hints->mode. Applications never open it directly — rxm opens it
 *     internally exactly this way (rxm_fabric_init_coll,
 *     prov/rxm/src/rxm_fabric.c) — but this mode documents what it is.
 *
 * Passes printed per run (the matrix cells):
 *   A — getinfo, default application view (FI_MSG|FI_TAGGED caps,
 *       FI_EP_RDM): per record caps + FI_COLLECTIVE bit.
 *   B — same getinfo with FI_COLLECTIVE added to the caps hint: which
 *       providers still answer, and with what caps.
 *   C — per distinct pass-A provider: the full collective surface
 *       probe on a default-view stack (fabric/domain/EQ/CQs/AV/ep):
 *       query_collective presence + rc per fi_collective_op, ep->cm
 *       join slot, ep->collective ops table, fi_av_set chain,
 *       fi_join_collective attempts.
 *   D — same as C, but on the FI_COLLECTIVE-caps records of pass B:
 *       the stack libfabric itself says an application must build to
 *       use collectives. When a provider actually implements the
 *       surface, this pass drives join -> FI_JOIN_COMPLETE -> mc_addr
 *       -> live barrier / barrier2 / allreduce / broadcast /
 *       allgather with CQ completion reads.
 *
 * Safety note encoded in pass C: the 1.22.0 inline fi_barrier et al.
 * deref ep->collective UNCHECKED — the probe never calls them when
 * the table is NULL. And rxm_join_coll (prov/rxm/src/rxm_ep.c) checks
 * the FI_COLLECTIVE flag (always set by the fi_join_collective
 * inline) but NOT whether the ep was built from FI_COLLECTIVE-caps
 * info — fi_join(NULL->util_coll_ep, ...) then segfaults. Pass C
 * refuses that call on rxm records lacking the cap and prints the
 * skip; pass D is the supported route.
 *
 * Every cell of the provider matrix in src/coll.rs and the Epic 5
 * CHANGELOG entry was produced by this probe on Beast
 * (libfabric 1.22.0).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_tagged.h>
#include <rdma/fi_collective.h>
#include <rdma/fi_errno.h>

static const char *collop_name(enum fi_collective_op op)
{
	switch (op) {
	case FI_BARRIER:		return "FI_BARRIER";
	case FI_BROADCAST:		return "FI_BROADCAST";
	case FI_ALLTOALL:		return "FI_ALLTOALL";
	case FI_ALLREDUCE:		return "FI_ALLREDUCE";
	case FI_ALLGATHER:		return "FI_ALLGATHER";
	case FI_REDUCE_SCATTER:		return "FI_REDUCE_SCATTER";
	case FI_REDUCE:			return "FI_REDUCE";
	case FI_SCATTER:		return "FI_SCATTER";
	case FI_GATHER:			return "FI_GATHER";
	}
	return "?";
}

/* Poll BOTH bound CQs for the completion carrying `want_ctx` and
 * report which side delivered it — collective completions do not
 * follow the obvious TX/RX split (probed: barrier/barrier2 land in
 * the TX CQ; allreduce/broadcast/allgather did not surface in the RX
 * CQ on 1.22.0 rxm even though the operation completed). */
static int drain_cq_for(struct fid_cq *tx, struct fid_cq *rx, void *want_ctx,
			int timeout_ms, const char *what)
{
	struct fi_cq_tagged_entry entry;
	int spins = timeout_ms * 10;
	for (int i = 0; i < spins; i++) {
		for (int side = 0; side < 2; side++) {
			struct fid_cq *cq = side ? rx : tx;
			const char *tag = side ? "rx" : "tx";
			ssize_t rc = fi_cq_read(cq, &entry, 1);
			if (rc == 1) {
				printf("  CQ[%s,%s]: completion ctx=%p%s\n",
				       what, tag, entry.op_context,
				       entry.op_context == want_ctx
				       ? " (match)" : "");
				if (entry.op_context == want_ctx)
					return 0;
				continue;
			}
			if (rc == -FI_EAVAIL) {
				struct fi_cq_err_entry err = {0};
				fi_cq_readerr(cq, &err, 0);
				fprintf(stderr,
					"  CQ[%s,%s] ERROR: %s\n", what, tag,
					fi_cq_strerror(cq, err.prov_errno,
						       err.err_data, NULL, 0));
				return -1;
			}
			if (rc != -FI_EAGAIN) {
				fprintf(stderr, "  CQ[%s,%s] read rc=%zd\n",
					what, tag, rc);
				return -1;
			}
		}
		usleep(100);
	}
	fprintf(stderr, "  CQ[%s] timeout waiting for ctx=%p\n", what, want_ctx);
	return -1;
}

/* Full collective surface probe on ONE fi_info record. `pass` names
 * the getinfo pass the record came from (for the log only). */
static int probe_record(struct fi_info *info, const char *pass)
{
	struct fid_fabric *fab = NULL;
	struct fid_domain *dom = NULL;
	struct fid_eq *eq = NULL;
	struct fid_cq *tx = NULL, *rx = NULL;
	struct fid_av *av = NULL;
	struct fid_ep *ep = NULL;
	struct fid_av_set *set = NULL;
	struct fid_mc *mc = NULL;
	int rc;

	printf("== [%s] record: provider=%s domain=%s ep_type=%d caps=%#lx\n",
	       pass, info->fabric_attr->prov_name, info->domain_attr->name,
	       info->ep_attr->type, (unsigned long)info->caps);
	printf("  caps & FI_COLLECTIVE: %s\n",
	       (info->caps & FI_COLLECTIVE) ? "YES" : "no");

	rc = fi_fabric(info->fabric_attr, &fab, NULL);
	if (rc) { printf("  fi_fabric = %d (%s)\n", rc, fi_strerror(-rc)); return rc; }
	rc = fi_domain(fab, info, &dom, NULL);
	if (rc) { printf("  fi_domain = %d (%s)\n", rc, fi_strerror(-rc)); goto out; }

	/* domain-side capability: fi_query_collective (FI_CHECK_OP-guarded
	 * in the 1.22 inline — safe to call on ANY provider). */
	printf("  domain->ops->query_collective: %s\n",
	       FI_CHECK_OP(dom->ops, struct fi_ops_domain, query_collective)
		       ? "present" : "absent (FI_CHECK_OP -> -FI_ENOSYS)");
	for (enum fi_collective_op op = FI_BARRIER; op <= FI_GATHER; op++) {
		struct fi_collective_attr attr = {0};
		rc = fi_query_collective(dom, op, &attr, 0);
		if (rc)
			printf("  fi_query_collective(%s) = %d (%s)\n",
			       collop_name(op), rc, fi_strerror(-rc));
		else
			printf("  fi_query_collective(%s) = 0: op=%d dt=%d "
			       "dt_size=%zu count=%zu max_members=%zu mode=%#lx\n",
			       collop_name(op), attr.op, attr.datatype,
			       attr.datatype_attr.size, attr.datatype_attr.count,
			       attr.max_members, (unsigned long)attr.mode);
	}

	/* ep side: eq (the join contract requires it), tx/rx CQs
	 * (collective completions land there), av, ep. */
	struct fi_eq_attr eqattr = {0};
	eqattr.wait_obj = FI_WAIT_UNSPEC;
	rc = fi_eq_open(fab, &eqattr, &eq, NULL);
	if (rc) { printf("  fi_eq_open = %d (%s)\n", rc, fi_strerror(-rc)); goto out; }

	struct fi_cq_attr cqattr = {0};
	cqattr.format = FI_CQ_FORMAT_TAGGED;
	cqattr.wait_obj = FI_WAIT_NONE;
	rc = fi_cq_open(dom, &cqattr, &tx, NULL);
	if (rc) { printf("  fi_cq_open(tx) = %d\n", rc); goto out; }
	rc = fi_cq_open(dom, &cqattr, &rx, NULL);
	if (rc) { printf("  fi_cq_open(rx) = %d\n", rc); goto out; }

	struct fi_av_attr avattr = {0};
	rc = fi_av_open(dom, &avattr, &av, NULL);
	if (rc) { printf("  fi_av_open = %d (%s)\n", rc, fi_strerror(-rc)); goto out; }

	rc = fi_endpoint(dom, info, &ep, NULL);
	if (rc) { printf("  fi_endpoint = %d (%s)\n", rc, fi_strerror(-rc)); goto out; }
	rc = fi_ep_bind(ep, &eq->fid, 0);
	rc |= fi_ep_bind(ep, &av->fid, 0);
	rc |= fi_ep_bind(ep, &tx->fid, FI_TRANSMIT);
	rc |= fi_ep_bind(ep, &rx->fid, FI_RECV);
	rc |= fi_enable(ep);
	if (rc) { printf("  ep bind/enable chain rc=%d (%s)\n", rc, fi_strerror(-rc)); goto out; }

	/* The dispatch tables the 1.22 inlines deref: ep->cm (join) is
	 * FI_CHECK_OP-guarded by fi_join(); ep->collective is NOT
	 * guarded by fi_barrier/fi_broadcast/... — calling those on a
	 * NULL collective table is a NULL deref, so this probe (and the
	 * crate's shims) refuse when the table is absent. */
	printf("  ep->cm: %s; join op: %s\n",
	       ep->cm ? "present" : "NULL",
	       FI_CHECK_OP(ep->cm, struct fi_ops_cm, join)
		       ? "present" : "absent (fi_join -> -FI_ENOSYS)");
	printf("  ep->collective: %s\n",
	       ep->collective ? "present" :
	       "NULL (raw inline fi_barrier would deref NULL; skipped)");
	if (ep->collective) {
		static const struct { const char *n;
			int off; } ops[] = {
			{ "barrier",		offsetof(struct fi_ops_collective, barrier) },
			{ "barrier2",		offsetof(struct fi_ops_collective, barrier2) },
			{ "broadcast",		offsetof(struct fi_ops_collective, broadcast) },
			{ "alltoall",		offsetof(struct fi_ops_collective, alltoall) },
			{ "allreduce",		offsetof(struct fi_ops_collective, allreduce) },
			{ "allgather",		offsetof(struct fi_ops_collective, allgather) },
			{ "reduce_scatter",	offsetof(struct fi_ops_collective, reduce_scatter) },
			{ "reduce",		offsetof(struct fi_ops_collective, reduce) },
			{ "scatter",		offsetof(struct fi_ops_collective, scatter) },
			{ "gather",		offsetof(struct fi_ops_collective, gather) },
			{ "msg",		offsetof(struct fi_ops_collective, msg) },
		};
		for (size_t i = 0; i < sizeof(ops) / sizeof(ops[0]); i++) {
			void **slot = (void **)((char *)ep->collective + ops[i].off);
			printf("  ep->collective->%s: %s\n", ops[i].n,
			       (ep->collective->size > ops[i].off && *slot)
				       ? "present" : "absent");
		}
	}

	/* Direct op dispatch on the ep's collective table — the cell the
	 * Rust wrapper's shim guard exists for. On a default-view rxm ep
	 * the table is rxm_ops_collective_none (all fi_coll_no_*), so
	 * fi_barrier is a safe -FI_ENOSYS; on tcp-family eps the table
	 * is NULL and the raw 1.22 inline would deref it — skipped, and
	 * the crate's shim turns exactly this case into -FI_ENOSYS. */
	if (ep->collective && !(info->caps & FI_COLLECTIVE)) {
		static uint64_t nocoll_ctx = 0xDEAD;
		ssize_t brc = fi_barrier(ep, FI_ADDR_UNSPEC, &nocoll_ctx);
		printf("  fi_barrier on non-collective ep = %zd (%s)\n", brc,
		       brc ? fi_strerror((int)-brc) : "0 (unexpected)");
	}

	/* own address into the AV: single-member membership */
	char name[128];
	size_t namelen = sizeof(name);
	rc = fi_getname(&ep->fid, name, &namelen);
	if (rc) { printf("  fi_getname = %d (%s)\n", rc, fi_strerror(-rc)); goto out; }
	fi_addr_t self = FI_ADDR_NOTAVAIL;
	if (fi_av_insert(av, name, 1, &self, 0, NULL) != 1) {
		printf("  fi_av_insert(self) failed\n");
		goto out;
	}

	/* AV set: the membership object of a provider-managed collective.
	 * FI_AV_MAP sets must be built empty (start/end NOTAVAIL) and
	 * grown with fi_av_set_insert (fi_av_set(3)); the range form is
	 * probed first as the FI_AV_TABLE shape. */
	struct fi_av_set_attr sattr = {0};
	sattr.count = 1;
	sattr.start_addr = self;
	sattr.end_addr = self;
	sattr.stride = 1;
	rc = fi_av_set(av, &sattr, &set, NULL);
	printf("  fi_av_set(range form, count=1 self) = %d (%s)\n", rc,
	       fi_strerror(-rc));
	if (rc) {
		struct fi_av_set_attr eattr = {0};
		eattr.start_addr = FI_ADDR_NOTAVAIL;
		eattr.end_addr = FI_ADDR_NOTAVAIL;
		rc = fi_av_set(av, &eattr, &set, NULL);
		printf("  fi_av_set(empty form) = %d (%s)\n", rc, fi_strerror(-rc));
		if (!rc) {
			rc = fi_av_set_insert(set, self);
			printf("  fi_av_set_insert(self) = %d (%s)\n", rc,
			       fi_strerror(-rc));
			if (rc)
				fi_close(&set->fid), set = NULL;
		}
	}
	fi_addr_t coll_addr = FI_ADDR_UNSPEC;
	if (set) {
		rc = fi_av_set_addr(set, &coll_addr);
		printf("  fi_av_set_addr = %d (%s) coll_addr=%#lx\n", rc,
		       fi_strerror(-rc), (unsigned long)coll_addr);
	}

	/* membership-edit ops of the AV set (fi_av_set(3)): a second set
	 * exercises remove/insert/union/intersect/diff — each rc is a
	 * matrix cell for the Rust wrapper. */
	if (set) {
		struct fid_av_set *set2 = NULL;
		struct fi_av_set_attr s2 = {0};
		s2.count = 1;
		s2.start_addr = self;
		s2.end_addr = self;
		s2.stride = 1;
		rc = fi_av_set(av, &s2, &set2, NULL);
		printf("  fi_av_set(#2) = %d (%s)\n", rc, fi_strerror(-rc));
		if (!rc) {
			rc = fi_av_set_remove(set2, self);
			printf("  fi_av_set_remove(self) = %d (%s)\n", rc,
			       fi_strerror(-rc));
			if (!rc) {
				rc = fi_av_set_insert(set2, self);
				printf("  fi_av_set_insert(self) = %d (%s)\n",
				       rc, fi_strerror(-rc));
			}
			rc = fi_av_set_union(set2, set);
			printf("  fi_av_set_union = %d (%s)\n", rc,
			       fi_strerror(-rc));
			rc = fi_av_set_intersect(set2, set);
			printf("  fi_av_set_intersect = %d (%s)\n", rc,
			       fi_strerror(-rc));
			rc = fi_av_set_diff(set2, set);
			printf("  fi_av_set_diff = %d (%s)\n", rc,
			       fi_strerror(-rc));
			fi_close(&set2->fid);
		}
	}

	/* join attempts. The application-managed form (NULL set) and the
	 * provider-managed form (av set) both go through
	 * fi_join_collective, whose inline always adds FI_COLLECTIVE to
	 * the flags. On libfabric 1.22.0, rxm_join_coll dispatches on
	 * that flag WITHOUT checking that the ep was built from
	 * FI_COLLECTIVE-caps info (rxm_ep->util_coll_ep == NULL then) and
	 * derefs it — a provider-side NULL deref. Refuse that call on
	 * non-collective rxm records instead of crashing. */
	const char *prov = info->fabric_attr->prov_name;
	int rxm_no_coll = !!(strstr(prov, "rxm") && !(info->caps & FI_COLLECTIVE));
	if (rxm_no_coll)
		printf("  fi_join_collective: SKIPPED — 1.22.0 rxm_join_coll "
		       "derefs util_coll_ep==NULL for non-FI_COLLECTIVE eps "
		       "(prov/rxm/src/rxm_ep.c); the supported path is pass D\n");

	if (!rxm_no_coll) {
		rc = fi_join_collective(ep, coll_addr, set, 0, &mc, NULL);
		printf("  fi_join_collective(set=%s) = %d (%s)\n",
		       set ? "yes" : "no", rc, fi_strerror(-rc));
		if (!rc) {
			uint32_t event = 0;
			struct fi_eq_cm_entry cm = {0};
			/* Poll loop, not a bare fi_eq_sread: the join is a
			 * real collective (a membership exchange over the
			 * data path), and the tcp core is manual-progress
			 * — nothing moves unless something pumps the
			 * engine. fi_cq_read on a util CQ drives progress
			 * (ofi_cq_readfrom calls cq->progress), so each
			 * spin reads the CQs, then the EQ. */
			ssize_t erc = -FI_EAGAIN;
			int waited_ms = 0;
			while (waited_ms < 30000) {
				struct fi_cq_tagged_entry junk;
				fi_cq_read(tx, &junk, 1);
				fi_cq_read(rx, &junk, 1);
				erc = fi_eq_read(eq, &event, &cm, sizeof(cm), 0);
				if (erc >= 0)
					break;
				usleep(1000);
				waited_ms++;
			}
			if (erc < 0) {
				printf("  EQ wait for join: rc=%zd (%s) after %dms "
				       "of progress pumping\n", erc,
				       fi_strerror((int)-erc), waited_ms);
			} else {
				printf("  EQ event %u (FI_JOIN_COMPLETE=%d) "
				       "fid=%p after %dms\n", event,
				       FI_JOIN_COMPLETE, cm.fid, waited_ms);
			}
			if (erc >= 0 && event == FI_JOIN_COMPLETE && mc) {
				fi_addr_t mc_addr = fi_mc_addr(mc);
				printf("  fi_mc_addr(mc) = %#lx\n",
				       (unsigned long)mc_addr);
				if (ep->collective) {
					static uint64_t barrier_ctx = 0xB0B;
					ssize_t brc = fi_barrier(ep, mc_addr,
								 &barrier_ctx);
					printf("  fi_barrier = %zd (%s)\n", brc,
					       brc ? fi_strerror((int)-brc) : "0");
					if (!brc)
						drain_cq_for(tx, rx, &barrier_ctx,
							     10000, "barrier");
					static uint64_t barrier2_ctx = 0xB1B1;
					ssize_t b2rc = fi_barrier2(ep, mc_addr,
								   0,
								   &barrier2_ctx);
					printf("  fi_barrier2(flags=0) = %zd (%s)\n",
					       b2rc,
					       b2rc ? fi_strerror((int)-b2rc)
						    : "0");
					if (!b2rc)
						drain_cq_for(tx, rx, &barrier2_ctx,
							     10000, "barrier2");
					static uint64_t ar_buf = 7, ar_res = 0;
					static uint64_t ar_ctx = 0xA11;
					ssize_t arrc = fi_allreduce(ep, &ar_buf,
								    1, NULL,
								    &ar_res, NULL,
								    mc_addr,
								    FI_UINT64,
								    FI_SUM, 0,
								    &ar_ctx);
					printf("  fi_allreduce(u64 sum) = %zd (%s)\n",
					       arrc,
					       arrc ? fi_strerror((int)-arrc)
						    : "0");
					if (!arrc) {
						drain_cq_for(tx, rx, &ar_ctx,
							     10000, "allreduce");
						printf("  allreduce result = %lu "
						       "(expect 7) %s\n",
						       (unsigned long)ar_res,
						       ar_res == 7 ? "OK"
								   : "MISMATCH");
					}
					static uint64_t bc_buf = 0x42, bc_ctx = 0xBCC;
					ssize_t brc2 = fi_broadcast(ep, &bc_buf, 1,
								    NULL, mc_addr,
								    self,
								    FI_UINT64, 0,
								    &bc_ctx);
					printf("  fi_broadcast(u64, root=self) = %zd (%s)\n",
					       brc2,
					       brc2 ? fi_strerror((int)-brc2)
						    : "0");
					if (!brc2) {
						drain_cq_for(tx, rx, &bc_ctx, 10000,
							     "broadcast");
						printf("  broadcast buf = %#lx "
						       "(expect 0x42) %s\n",
						       (unsigned long)bc_buf,
						       bc_buf == 0x42 ? "OK"
								      : "MISMATCH");
					}
					/* reduce-op validity: which fi_op values
					 * the 1.22.0 util-coll allreduce
					 * actually implements (probed with
					 * single-member groups). */
					static uint64_t mn_buf = 9, mn_res = 0;
					ssize_t mnrc = fi_allreduce(ep, &mn_buf, 1,
								    NULL, &mn_res,
								    NULL, mc_addr,
								    FI_UINT64,
								    FI_MIN, 0, NULL);
					printf("  fi_allreduce(FI_MIN) = %zd (%s)\n",
					       mnrc,
					       mnrc ? fi_strerror((int)-mnrc) : "0");
					static uint64_t mx_buf = 9, mx_res = 0;
					ssize_t mxrc = fi_allreduce(ep, &mx_buf, 1,
								    NULL, &mx_res,
								    NULL, mc_addr,
								    FI_UINT64,
								    FI_MAX, 0, NULL);
					printf("  fi_allreduce(FI_MAX) = %zd (%s)\n",
					       mxrc,
					       mxrc ? fi_strerror((int)-mxrc) : "0");
					static int64_t i_buf = 7, i_res = 0;
					ssize_t irc = fi_allreduce(ep, &i_buf, 1, NULL,
								   &i_res, NULL,
								   mc_addr, FI_INT64,
								   FI_SUM, 0, NULL);
					printf("  fi_allreduce(FI_INT64 sum) = %zd (%s)\n",
					       irc,
					       irc ? fi_strerror((int)-irc) : "0");
					/* unimplemented ops: the probe asserts the
					 * negative matrix too — rxm wires these
					 * slots to fi_coll_no_* */
					static uint64_t a2_buf = 1, a2_res = 0;
					ssize_t a2rc = fi_alltoall(ep, &a2_buf, 1,
								   NULL, &a2_res,
								   NULL, mc_addr,
								   FI_UINT64, 0,
								   NULL);
					printf("  fi_alltoall = %zd (%s)\n", a2rc,
					       a2rc ? fi_strerror((int)-a2rc)
						    : "0 (unexpected)");
					ssize_t gtrc = fi_gather(ep, &a2_buf, 1, NULL,
								&a2_res, NULL,
								mc_addr, self,
								FI_UINT64, 0, NULL);
					printf("  fi_gather = %zd (%s)\n", gtrc,
					       gtrc ? fi_strerror((int)-gtrc)
						    : "0 (unexpected)");
					static uint64_t ag_buf = 0x99;
					static uint64_t ag_res[2] = {0, 0};
					static uint64_t ag_ctx = 0xA66;
					ssize_t agc = fi_allgather(ep, &ag_buf, 1,
								   NULL, ag_res,
								   NULL, mc_addr,
								   FI_UINT64, 0,
								   &ag_ctx);
					printf("  fi_allgather(u64) = %zd (%s)\n",
					       agc,
					       agc ? fi_strerror((int)-agc)
						   : "0");
					if (!agc) {
						drain_cq_for(tx, rx, &ag_ctx, 10000,
							     "allgather");
						printf("  allgather result[0] = %lu "
						       "(expect 0x99) %s\n",
						       (unsigned long)ag_res[0],
						       ag_res[0] == 0x99 ? "OK"
								 : "MISMATCH");
					}
				}
			}
		}
		if (mc) {
			fi_close(&mc->fid);
			mc = NULL;
		}
		/* application-managed form: NULL set. ONLY attempted on
		 * stacks the provider did not wire for collectives — on
		 * those, the join slot is fi_no_join and returns
		 * -FI_ENOSYS. On a coll-wired stack (FI_COLLECTIVE caps),
		 * coll_join_collective derefs the NULL set unconditionally
		 * (prov/coll/src/coll_coll.c: `container_of(set, ...)`
		 * then av_set->av->lock) — the 1.22.0 util-coll
		 * implementation has no application-managed path at all,
		 * so calling the documented NULL-set form segfaults. */
		if (!(info->caps & FI_COLLECTIVE)) {
			struct fid_mc *mc2 = NULL;
			rc = fi_join_collective(ep, FI_ADDR_UNSPEC, NULL, 0,
						&mc2, NULL);
			printf("  fi_join_collective(set=NULL) = %d (%s)\n", rc,
			       fi_strerror(-rc));
			if (mc2)
				fi_close(&mc2->fid);
		} else {
			printf("  fi_join_collective(set=NULL): SKIPPED — "
			       "1.22.0 coll_join_collective derefs the NULL "
			       "set (prov/coll/src/coll_coll.c); no "
			       "application-managed form exists\n");
		}
	}

out:
	if (set) fi_close(&set->fid);
	if (ep) fi_close(&ep->fid);
	if (av) fi_close(&av->fid);
	if (rx) fi_close(&rx->fid);
	if (tx) fi_close(&tx->fid);
	if (eq) fi_close(&eq->fid);
	if (dom) fi_close(&dom->fid);
	if (fab) fi_close(&fab->fid);
	return 0;
}

int main(int argc, char **argv)
{
	struct fi_info *hints = fi_allocinfo();
	hints->caps = FI_MSG | FI_TAGGED;
	hints->ep_attr->type = FI_EP_RDM;
	if (argc > 1 && strcmp(argv[1], "default")) {
		free(hints->fabric_attr->prov_name);
		hints->fabric_attr->prov_name = strdup(argv[1]);
		printf("PROVIDER HINT: %s\n", argv[1]);
	}
	if (getenv("PROBE_PEER_TRANSFER") &&
	    !strcmp(getenv("PROBE_PEER_TRANSFER"), "1")) {
		hints->mode |= FI_PEER_TRANSFER;
		printf("HINTS mode |= FI_PEER_TRANSFER (offload-provider gate)\n");
	}
	/* offload providers are excluded from normal fi_getinfo
	 * enumeration; rxm queries them with the internal
	 * OFI_OFFLOAD_PROV_ONLY flag (1ULL << 61, include/ofi.h).
	 * PROBE_OFFLOAD_ONLY=1 passes it, so "off_coll" can be
	 * inspected directly — documenting what rxm layers internally. */
	uint64_t getinfo_flags = 0;
	if (getenv("PROBE_OFFLOAD_ONLY") &&
	    !strcmp(getenv("PROBE_OFFLOAD_ONLY"), "1")) {
		getinfo_flags = 1ULL << 61;
		printf("getinfo flags |= OFI_OFFLOAD_PROV_ONLY "
		       "(internal offload enumeration gate)\n");
	}

	printf("--- pass A: default application view (no FI_COLLECTIVE cap hint)\n");
	struct fi_info *info = NULL;
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, getinfo_flags, hints,
			    &info);
	printf("fi_getinfo = %d (%s)\n", rc, fi_strerror(-rc));
	if (rc) {
		fi_freeinfo(hints);
		return 0;
	}
	int n = 0;
	for (struct fi_info *i = info; i; i = i->next, n++)
		printf("info[%d]: provider=%s ep_type=%d caps=%#lx coll_cap=%s\n",
		       n, i->fabric_attr->prov_name, i->ep_attr->type,
		       (unsigned long)i->caps,
		       (i->caps & FI_COLLECTIVE) ? "YES" : "no");

	printf("--- pass B: FI_COLLECTIVE cap hint added\n");
	struct fi_info *cinfo = NULL;
	hints->caps |= FI_COLLECTIVE;
	rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, getinfo_flags, hints, &cinfo);
	printf("fi_getinfo(+FI_COLLECTIVE) = %d (%s)\n", rc, fi_strerror(-rc));
	if (!rc) {
		int m = 0;
		for (struct fi_info *i = cinfo; i; i = i->next, m++)
			printf("coll_info[%d]: provider=%s ep_type=%d caps=%#lx\n",
			       m, i->fabric_attr->prov_name, i->ep_attr->type,
			       (unsigned long)i->caps);
	}
	hints->caps &= ~FI_COLLECTIVE;

	/* one full probe per distinct provider name per pass (re-probing
	 * per-interface records exercises only the same provider's error
	 * path twice) */
	const char *seen[32] = {0};
	printf("--- pass C: per-record collective surface probe (pass A records)\n");
	for (struct fi_info *i = info; i; i = i->next) {
		const char *p = i->fabric_attr->prov_name;
		int dup = 0;
		for (int k = 0; k < 32 && seen[k]; k++)
			if (!strcmp(seen[k], p))
				dup = 1;
		if (dup)
			continue;
		for (int k = 0; k < 32; k++)
			if (!seen[k]) { seen[k] = p; break; }
		probe_record(i, "C");
	}

	for (int k = 0; k < 32; k++)
		seen[k] = NULL;
	printf("--- pass D: collective-caps stack probe (pass B records)\n");
	if (!rc) {
		for (struct fi_info *i = cinfo; i; i = i->next) {
			const char *p = i->fabric_attr->prov_name;
			int dup = 0;
			for (int k = 0; k < 32 && seen[k]; k++)
				if (!strcmp(seen[k], p))
					dup = 1;
			if (dup)
				continue;
			for (int k = 0; k < 32; k++)
				if (!seen[k]) { seen[k] = p; break; }
			probe_record(i, "D");
		}
		fi_freeinfo(cinfo);
	}

	fi_freeinfo(info);
	fi_freeinfo(hints);
	return 0;
}
