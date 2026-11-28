/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Epic 5 fix-round probe — the C evidence for the cells the gate
 * review of PR #5 added or overturned (verdict on e5b4707). The
 * committed probes/epic5_probe.c remains the source of the original
 * pass A-D matrix; this probe measures only what that program
 * skipped, printed wrong, or never printed:
 *
 *   Q*  fi_query_collective with the INPUT contract of
 *       fi_collective(3) (op + datatype in, datatype_attr/max_members
 *       out; barrier = FI_NOOP/FI_VOID) — the old probe zeroed the
 *       attr, which is secretly "FI_MIN on FI_INT8" (both enum 0).
 *   E1  the join EQ event's fid vs the returned fid_mc — the identity
 *       claim in the eq module docs.
 *   N1  the no-EQ caps endpoint: join accepted, then the first CQ pump
 *       segfaults (forked; the crash is a recorded signal, not a dead
 *       probe).
 *   N2  a cap-less EP on the CAPS domain (default-view record,
 *       caps-domain AV): ANY join (non-NULL set) segfaults
 *       (forked) — the shape pass C's rxm_no_coll skip
 *       sidestepped, not measured.
 *   H*  per-name prov_name hints with FI_COLLECTIVE caps: "tcp"
 *       resolves to the tcp;ofi_rxm stack and answers rc=0 with
 *       FI_COLLECTIVE-caps records; named udp;ofi_rxd / shm /
 *       sockets / sm2 answer -FI_ENODATA (61).
 *
 * Standalone (not part of the build):
 *   gcc -w probes/epic5_fix_probe.c -I$FI_PREFIX/include \
 *       -L$FI_PREFIX/lib -Wl,-rpath,"$FI_PREFIX/lib" -o /tmp/epic5_fix_probe
 *   /tmp/epic5_fix_probe
 */

#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_cm.h>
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
	case FI_GATHER:		return "FI_GATHER";
	}
	return "?";
}

/* One typed query cell: op + datatype are INPUTS (fi_collective(3));
 * prints the outputs (datatype_attr.count/size, max_members). */
static void qcell(struct fid_domain *dom, enum fi_collective_op coll,
		  enum fi_op op, enum fi_datatype dt)
{
	struct fi_collective_attr attr;
	memset(&attr, 0, sizeof(attr));
	attr.op = op;
	attr.datatype = dt;
	attr.mode = 0;
	int rc = fi_query_collective(dom, coll, &attr, 0);
	if (rc)
		printf("Q: %s op=%d dt=%d = %d (%s)\n", collop_name(coll),
		       (int)op, (int)dt, rc, fi_strerror(-rc));
	else
		printf("Q: %s op=%d dt=%d = 0: size=%zu count=%zu max_members=%zu mode=%lu\n",
		       collop_name(coll), (int)op, (int)dt,
		       attr.datatype_attr.size, attr.datatype_attr.count,
		       attr.max_members, (unsigned long)attr.mode);
}

/* getinfo for one provider name with FI_COLLECTIVE in the caps hint. */
static void hint_cell(const char *prov)
{
	struct fi_info *hints = fi_allocinfo();
	hints->caps = FI_MSG | FI_TAGGED | FI_COLLECTIVE;
	hints->ep_attr->type = FI_EP_RDM;
	hints->fabric_attr->prov_name = strdup(prov);
	struct fi_info *info = NULL;
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &info);
	fi_freeinfo(hints);
	if (rc) {
		printf("H: prov_name=%-14s = %d (%s)\n", prov, rc, fi_strerror(-rc));
		return;
	}
	for (struct fi_info *i = info; i; i = i->next)
		printf("H: prov_name=%-14s = 0: provider=%s caps=%#lx coll=%d\n",
		       prov, i->fabric_attr->prov_name, (unsigned long)i->caps,
		       !!(i->caps & FI_COLLECTIVE));
	fi_freeinfo(info);
}

/* Build the full caps (or default-view) stack; every out-handle is
 * returned so callers can close in the right order. */
struct stack {
	struct fi_info *info;
	struct fid_fabric *fab;
	struct fid_domain *dom;
	struct fid_eq *eq;
	struct fid_cq *tx, *rx;
	struct fid_av *av;
	struct fid_ep *ep;
};

static int build(struct stack *s, int caps, int bind_eq)
{
	memset(s, 0, sizeof(*s));
	struct fi_info *hints = fi_allocinfo();
	hints->caps = FI_MSG | FI_TAGGED;
	if (caps)
		hints->caps |= FI_COLLECTIVE;
	hints->ep_attr->type = FI_EP_RDM;
	hints->fabric_attr->prov_name = strdup("tcp;ofi_rxm");
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &s->info);
	fi_freeinfo(hints);
	if (rc) { printf("getinfo failed: %d\n", rc); return rc; }
	rc = fi_fabric(s->info->fabric_attr, &s->fab, NULL);
	if (rc) return rc;
	rc = fi_domain(s->fab, s->info, &s->dom, NULL);
	if (rc) return rc;
	if (bind_eq) {
		struct fi_eq_attr eqattr = {0};
		eqattr.wait_obj = FI_WAIT_UNSPEC;
		rc = fi_eq_open(s->fab, &eqattr, &s->eq, NULL);
		if (rc) return rc;
	}
	struct fi_cq_attr cqattr = {0};
	cqattr.format = FI_CQ_FORMAT_TAGGED;
	cqattr.wait_obj = FI_WAIT_NONE;
	rc = fi_cq_open(s->dom, &cqattr, &s->tx, NULL);
	if (rc) return rc;
	rc = fi_cq_open(s->dom, &cqattr, &s->rx, NULL);
	if (rc) return rc;
	struct fi_av_attr avattr = {0};
	rc = fi_av_open(s->dom, &avattr, &s->av, NULL);
	if (rc) return rc;
	rc = fi_endpoint(s->dom, s->info, &s->ep, NULL);
	if (rc) return rc;
	int b = fi_ep_bind(s->ep, &s->av->fid, 0);
	b |= fi_ep_bind(s->ep, &s->tx->fid, FI_TRANSMIT);
	b |= fi_ep_bind(s->ep, &s->rx->fid, FI_RECV);
	if (bind_eq)
		b |= fi_ep_bind(s->ep, &s->eq->fid, 0);
	b |= fi_enable(s->ep);
	return b;
}

static void teardown(struct stack *s)
{
	if (s->ep) fi_close(&s->ep->fid);
	if (s->av) fi_close(&s->av->fid);
	if (s->rx) fi_close(&s->rx->fid);
	if (s->tx) fi_close(&s->tx->fid);
	if (s->eq) fi_close(&s->eq->fid);
	if (s->dom) fi_close(&s->dom->fid);
	if (s->fab) fi_close(&s->fab->fid);
	if (s->info) fi_freeinfo(s->info);
}

/* Self-address + one-member AV set on a built stack. */
static int self_set(struct stack *s, struct fid_av_set **set, fi_addr_t *coll)
{
	char name[128];
	size_t namelen = sizeof(name);
	if (fi_getname(&s->ep->fid, name, &namelen))
		return -1;
	fi_addr_t self = FI_ADDR_NOTAVAIL;
	if (fi_av_insert(s->av, name, 1, &self, 0, NULL) != 1)
		return -1;
	struct fi_av_set_attr sattr = {0};
	sattr.count = 1;
	sattr.start_addr = self;
	sattr.end_addr = self;
	sattr.stride = 1;
	int rc = fi_av_set(s->av, &sattr, set, NULL);
	if (rc)
		return rc;
	return fi_av_set_addr(*set, coll);
}

static void report(const char *what, pid_t pid)
{
	int st = 0;
	waitpid(pid, &st, 0);
	if (WIFSIGNALED(st))
		printf("%s: SIGNAL %d\n", what, WTERMSIG(st));
	else
		printf("%s: exit %d\n", what, WEXITSTATUS(st));
}

/* N1: caps stack, NO EQ bound. Control: CQ read before join. Then
 * join (expected rc=0), then the first CQ read after the join. */
static void noeq_cell(void)
{
	struct stack s;
	int rc = build(&s, 1, 0);
	printf("N1: caps stack no-EQ enable rc=%d\n", rc);
	fflush(stdout);
	if (rc) { teardown(&s); return; }

	pid_t pid = fork();
	if (pid == 0) {
		struct fi_cq_tagged_entry junk;
		ssize_t r = fi_cq_read(s.tx, &junk, 1);
		printf("N1: cq_read BEFORE join = %zd (%s)\n", r,
		       r < 0 ? fi_strerror((int)-r) : "ok");
		fflush(stdout);
		struct fid_av_set *set = NULL;
		fi_addr_t coll = FI_ADDR_UNSPEC;
		int ar = self_set(&s, &set, &coll);
		struct fid_mc *mc = NULL;
		int jr = ar ? ar : fi_join_collective(s.ep, coll, set, 0, &mc, NULL);
		printf("N1: join on no-EQ ep = %d (%s) mc=%s\n", jr,
		       fi_strerror(-jr), mc ? "non-NULL" : "NULL");
		fflush(stdout);
		if (!jr) {
			r = fi_cq_read(s.tx, &junk, 1);
			printf("N1: cq_read AFTER join = %zd\n", r);
		}
		fflush(stdout);
		_exit(0);
	}
	report("N1 (child)", pid);
	teardown(&s);
}

/* N2: a cap-less EP on the CAPS domain, with a set created on that
 * domain's AV — the exact scenario reachable from the wrapper (the
 * gate test's shape: everything for a join exists EXCEPT the ep's
 * own collective wiring). Pass C's rxm_no_coll skip sidestepped
 * this shape (it built the cap-less stack instead); the crash is
 * not an ENOSYS. */
static void capless_join_cell(void)
{
	struct stack s;
	if (build(&s, 1, 1)) { teardown(&s); return; }

	/* The cap-less record of the same provider (default view). */
	struct fi_info *hints = fi_allocinfo();
	hints->caps = FI_MSG | FI_TAGGED;
	hints->ep_attr->type = FI_EP_RDM;
	hints->fabric_attr->prov_name = strdup("tcp;ofi_rxm");
	struct fi_info *plain = NULL;
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &plain);
	fi_freeinfo(hints);
	if (rc) { printf("N2: default-view getinfo = %d\n", rc); teardown(&s); return; }
	struct fid_ep *plain_ep = NULL;
	rc = fi_endpoint(s.dom, plain, &plain_ep, NULL);
	int b = fi_ep_bind(plain_ep, &s.eq->fid, 0);
	b |= fi_ep_bind(plain_ep, &s.av->fid, 0);
	b |= fi_ep_bind(plain_ep, &s.tx->fid, FI_TRANSMIT);
	b |= fi_ep_bind(plain_ep, &s.rx->fid, FI_RECV);
	b |= fi_enable(plain_ep);
	printf("N2: cap-less ep on caps domain enable rc=%d coll_cap=%d\n",
	       b, !!(plain->caps & FI_COLLECTIVE));
	fflush(stdout);
	if (b) goto out;

	{
		pid_t pid = fork();
		if (pid == 0) {
			struct fid_av_set *set = NULL;
			fi_addr_t coll = FI_ADDR_UNSPEC;
			int ar = self_set(&s, &set, &coll);
			struct fid_mc *mc = NULL;
			int jr = ar ? ar : fi_join_collective(plain_ep, coll, set, 0, &mc, NULL);
			printf("N2: join (NON-NULL set) on cap-less ep = %d (%s)\n", jr,
			       fi_strerror(-jr));
			fflush(stdout);
			_exit(0);
		}
		report("N2 (child)", pid);
	}
out:
	if (plain_ep) fi_close(&plain_ep->fid);
	fi_freeinfo(plain);
	teardown(&s);
}

/* E1: caps stack join — the EQ event's fid vs the returned mc. */
static void eq_fid_cell(void)
{
	struct stack s;
	if (build(&s, 1, 1)) { teardown(&s); return; }
	struct fid_av_set *set = NULL;
	fi_addr_t coll = FI_ADDR_UNSPEC;
	if (self_set(&s, &set, &coll)) { teardown(&s); return; }
	struct fid_mc *mc = NULL;
	int rc = fi_join_collective(s.ep, coll, set, 0, &mc, NULL);
	printf("E1: join rc=%d mc=%p\n", rc, (void *)mc);
	if (rc) { teardown(&s); return; }
	uint32_t event = 0;
	struct fi_eq_cm_entry cm = {0};
	for (int ms = 0; ms < 5000; ms++) {
		struct fi_cq_tagged_entry junk;
		fi_cq_read(s.tx, &junk, 1);
		fi_cq_read(s.rx, &junk, 1);
		ssize_t erc = fi_eq_read(s.eq, &event, &cm, sizeof(cm), 0);
		if (erc >= 0) {
			printf("E1: event=%u (FI_JOIN_COMPLETE=%d) entry_fid=%p "
			       "returned_mc_fid=%p SAME=%d\n",
			       event, FI_JOIN_COMPLETE, cm.fid, (void *)&mc->fid,
			       cm.fid == &mc->fid);
			break;
		}
		usleep(1000);
	}
	fi_close(&mc->fid);
	fi_close(&set->fid);
	teardown(&s);
}

int main(void)
{
	/* H: per-name hints. */
	hint_cell("tcp");
	hint_cell("udp;ofi_rxd");
	hint_cell("shm");
	hint_cell("sockets");
	hint_cell("sm2");

	/* Q: the typed query matrix on the caps stack. */
	struct stack s;
	if (build(&s, 1, 1)) { teardown(&s); return 1; }
	qcell(s.dom, FI_BARRIER, FI_NOOP, FI_VOID);
	qcell(s.dom, FI_BROADCAST, FI_SUM, FI_INT64);
	qcell(s.dom, FI_ALLTOALL, FI_SUM, FI_INT64);
	qcell(s.dom, FI_ALLREDUCE, FI_SUM, FI_INT64);
	qcell(s.dom, FI_ALLGATHER, FI_SUM, FI_INT64);
	qcell(s.dom, FI_REDUCE_SCATTER, FI_SUM, FI_INT64);
	qcell(s.dom, FI_REDUCE, FI_SUM, FI_INT64);
	qcell(s.dom, FI_SCATTER, FI_SUM, FI_INT64);
	qcell(s.dom, FI_GATHER, FI_SUM, FI_INT64);
	qcell(s.dom, FI_ALLREDUCE, FI_SUM, FI_UINT64);
	qcell(s.dom, FI_ALLREDUCE, FI_MIN, FI_INT64);
	qcell(s.dom, FI_ALLREDUCE, FI_MAX, FI_INT64);
	qcell(s.dom, FI_ALLREDUCE, FI_BOR, FI_DOUBLE);
	teardown(&s);

	/* Q on the cap-less default-view stack: typed inputs still
	 * -FI_ENOSYS (the domain answers ENOSYS before the attr is
	 * consulted). */
	struct stack p;
	if (build(&p, 0, 0)) { teardown(&p); return 1; }
	qcell(p.dom, FI_BARRIER, FI_NOOP, FI_VOID);
	qcell(p.dom, FI_ALLREDUCE, FI_SUM, FI_INT64);
	teardown(&p);

	/* E1/N1/N2. */
	eq_fid_cell();
	noeq_cell();
	capless_join_cell();
	return 0;
}
