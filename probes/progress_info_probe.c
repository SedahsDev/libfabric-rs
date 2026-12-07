/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 * Committed for libfabric-rs #11 (findings: probes/progress_probes.md). */
/* info_probe.c — Q1a / Q2a / Q2c / Q3a / Q2b(thread spawn at open)
 *
 * Written for the osh-lf probe campaign (openshmem-rs #59, libfabric-rs #11).
 * Single process. For each provider spec and each hint variant, run
 * fi_getinfo and print what is GRANTED (threading, control/data progress,
 * tx op_flags, msg_order, comp_order, mr_mode, mode, caps bits).
 * Then (mode "open") open fabric/domain/av/cq/cntr/ep for a given hint set,
 * counting /proc/self/task at every step, and run the AMO validity matrix of
 * the ops openshmem-rs's libfabric backend maps SHMEM AMOs onto.
 *
 * Build: cc -O1 -g -I$HOME/opt/libfabric/include info_probe.c \
 *        -L$HOME/opt/libfabric/lib -Wl,-rpath,$HOME/opt/libfabric/lib -lfabric -lpthread
 * Usage: info_probe query <prov>        (all hint variants)
 *        info_probe open  <prov> <manual|auto|unspec> <unspec|safe|domain|completion> [noatomic]
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <dirent.h>
#include <unistd.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_rma.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_errno.h>

static int ntasks(void)
{
	DIR *d = opendir("/proc/self/task");
	struct dirent *e;
	int n = 0;
	if (!d)
		return -1;
	while ((e = readdir(d)))
		if (e->d_name[0] != '.')
			n++;
	closedir(d);
	return n;
}

static const char *thr_s(enum fi_threading t)
{
	switch (t) {
	case FI_THREAD_UNSPEC: return "UNSPEC";
	case FI_THREAD_SAFE: return "SAFE";
	case FI_THREAD_FID: return "FID";
	case FI_THREAD_DOMAIN: return "DOMAIN";
	case FI_THREAD_COMPLETION: return "COMPLETION";
	case FI_THREAD_ENDPOINT: return "ENDPOINT";
	default: return "?";
	}
}

static const char *prog_s(enum fi_progress p)
{
	switch (p) {
	case FI_PROGRESS_UNSPEC: return "UNSPEC";
	case FI_PROGRESS_AUTO: return "AUTO";
	case FI_PROGRESS_MANUAL: return "MANUAL";
	case FI_PROGRESS_CONTROL_UNIFIED: return "CTRL_UNIFIED";
	default: return "?";
	}
}

static void flags_s(uint64_t f, char *b, size_t n)
{
	b[0] = 0;
	if (f & FI_INJECT_COMPLETE) strncat(b, "INJECT_COMPLETE|", n - strlen(b) - 1);
	if (f & FI_TRANSMIT_COMPLETE) strncat(b, "TRANSMIT_COMPLETE|", n - strlen(b) - 1);
	if (f & FI_DELIVERY_COMPLETE) strncat(b, "DELIVERY_COMPLETE|", n - strlen(b) - 1);
	if (f & FI_COMMIT_COMPLETE) strncat(b, "COMMIT_COMPLETE|", n - strlen(b) - 1);
	if (f & FI_COMPLETION) strncat(b, "COMPLETION|", n - strlen(b) - 1);
	if (f & FI_INJECT) strncat(b, "INJECT|", n - strlen(b) - 1);
	if (!b[0])
		snprintf(b, n, "0");
	else
		b[strlen(b) - 1] = 0;
}

static void order_s(uint64_t o, char *b, size_t n)
{
	static const struct { uint64_t v; const char *s; } t[] = {
		{FI_ORDER_RAR, "RAR"}, {FI_ORDER_RAW, "RAW"}, {FI_ORDER_RAS, "RAS"},
		{FI_ORDER_WAR, "WAR"}, {FI_ORDER_WAW, "WAW"}, {FI_ORDER_WAS, "WAS"},
		{FI_ORDER_SAR, "SAR"}, {FI_ORDER_SAW, "SAW"}, {FI_ORDER_SAS, "SAS"},
		{FI_ORDER_RMA_RAR, "RMA_RAR"}, {FI_ORDER_RMA_RAW, "RMA_RAW"},
		{FI_ORDER_RMA_WAR, "RMA_WAR"}, {FI_ORDER_RMA_WAW, "RMA_WAW"},
		{FI_ORDER_ATOMIC_RAR, "AMO_RAR"}, {FI_ORDER_ATOMIC_RAW, "AMO_RAW"},
		{FI_ORDER_ATOMIC_WAR, "AMO_WAR"}, {FI_ORDER_ATOMIC_WAW, "AMO_WAW"},
		{FI_ORDER_DATA, "DATA"},
	};
	b[0] = 0;
	for (size_t i = 0; i < sizeof t / sizeof t[0]; i++)
		if (o & t[i].v) {
			strncat(b, t[i].s, n - strlen(b) - 1);
			strncat(b, "|", n - strlen(b) - 1);
		}
	if (!b[0])
		snprintf(b, n, "NONE");
	else
		b[strlen(b) - 1] = 0;
}

static void mr_s(int m, char *b, size_t n)
{
	snprintf(b, n, "%#x%s%s%s%s%s", m,
		 (m & FI_MR_LOCAL) ? " LOCAL" : "",
		 (m & FI_MR_VIRT_ADDR) ? " VIRT_ADDR" : "",
		 (m & FI_MR_ALLOCATED) ? " ALLOCATED" : "",
		 (m & FI_MR_PROV_KEY) ? " PROV_KEY" : "",
		 (m & FI_MR_ENDPOINT) ? " ENDPOINT" : "");
}

struct variant {
	const char *name;
	uint64_t caps;
	uint64_t txflags;
	enum fi_progress dprog, cprog;
	enum fi_threading thr;
	uint64_t order;
	int ack; /* 1 = ack FI_CONTEXT + broad mr_mode set */
};

#define BASECAPS (FI_MSG | FI_TAGGED | FI_RMA | FI_ATOMIC)
#define ACKMR (FI_MR_LOCAL | FI_MR_VIRT_ADDR | FI_MR_ALLOCATED | FI_MR_PROV_KEY | FI_MR_ENDPOINT)

static struct fi_info *mkhints(const char *prov, const struct variant *v)
{
	struct fi_info *h = fi_allocinfo();
	h->caps = v->caps;
	h->mode = v->ack ? (FI_CONTEXT | FI_CONTEXT2) : 0;
	h->ep_attr->type = FI_EP_RDM;
	h->domain_attr->mr_mode = v->ack ? ACKMR : 0;
	h->domain_attr->threading = v->thr;
	h->domain_attr->data_progress = v->dprog;
	h->domain_attr->control_progress = v->cprog;
	h->tx_attr->op_flags = v->txflags;
	h->tx_attr->msg_order = v->order;
	h->rx_attr->msg_order = v->order;
	if (prov) {
		free(h->fabric_attr->prov_name);
		h->fabric_attr->prov_name = strdup(prov);
	}
	return h;
}

static void print_entry(const char *tag, struct fi_info *p)
{
	char of[128], mo[256], co[256], rmo[256], mr[96];
	flags_s(p->tx_attr->op_flags, of, sizeof of);
	order_s(p->tx_attr->msg_order, mo, sizeof mo);
	order_s(p->tx_attr->comp_order, co, sizeof co);
	order_s(p->rx_attr->msg_order, rmo, sizeof rmo);
	mr_s(p->domain_attr->mr_mode, mr, sizeof mr);
	printf("  %s prov=%s dom=%s thr=%s cprog=%s dprog=%s tx_op_flags=%s tx_msg_order=%s "
	       "tx_comp_order=%s rx_msg_order=%s mr_mode=%s mode=%#llx rma=%d atomic=%d "
	       "inject=%zu\n",
	       tag, p->fabric_attr->prov_name, p->domain_attr->name,
	       thr_s(p->domain_attr->threading), prog_s(p->domain_attr->control_progress),
	       prog_s(p->domain_attr->data_progress), of, mo, co, rmo, mr,
	       (unsigned long long)p->mode, !!(p->caps & FI_RMA), !!(p->caps & FI_ATOMIC),
	       p->tx_attr->inject_size);
}

static int query(const char *prov)
{
	const uint64_t ORD_GEN = FI_ORDER_RAW | FI_ORDER_WAW;
	const uint64_t ORD_RMA = FI_ORDER_RMA_RAW | FI_ORDER_RMA_WAW;
	const uint64_t ORD_AMO = FI_ORDER_ATOMIC_RAW | FI_ORDER_ATOMIC_WAW;
	struct variant vs[] = {
		{"base(caps only, = backend)", BASECAPS, 0, 0, 0, 0, 0, 0},
		{"txflags=DELIVERY_COMPLETE", BASECAPS, FI_DELIVERY_COMPLETE, 0, 0, 0, 0, 0},
		{"txflags=TRANSMIT_COMPLETE", BASECAPS, FI_TRANSMIT_COMPLETE, 0, 0, 0, 0, 0},
		{"txflags=INJECT_COMPLETE", BASECAPS, FI_INJECT_COMPLETE, 0, 0, 0, 0, 0},
		{"dprog=AUTO", BASECAPS, 0, FI_PROGRESS_AUTO, 0, 0, 0, 0},
		{"dprog=AUTO cprog=AUTO", BASECAPS, 0, FI_PROGRESS_AUTO, FI_PROGRESS_AUTO, 0, 0, 0},
		{"dprog=MANUAL", BASECAPS, 0, FI_PROGRESS_MANUAL, 0, 0, 0, 0},
		{"thr=SAFE", BASECAPS, 0, 0, 0, FI_THREAD_SAFE, 0, 0},
		{"thr=DOMAIN", BASECAPS, 0, 0, 0, FI_THREAD_DOMAIN, 0, 0},
		{"thr=COMPLETION", BASECAPS, 0, 0, 0, FI_THREAD_COMPLETION, 0, 0},
		{"order=RAW|WAW", BASECAPS, 0, 0, 0, 0, ORD_GEN, 0},
		{"order=RMA_RAW|RMA_WAW", BASECAPS, 0, 0, 0, 0, ORD_RMA, 0},
		{"order=ATOMIC_RAW|ATOMIC_WAW", BASECAPS, 0, 0, 0, 0, ORD_AMO, 0},
		{"noATOMIC order=RAW|WAW", FI_MSG | FI_TAGGED | FI_RMA, 0, 0, 0, 0, ORD_GEN, 0},
		{"noATOMIC order=RMA_RAW|RMA_WAW", FI_MSG | FI_TAGGED | FI_RMA, 0, 0, 0, 0, ORD_RMA, 0},
		{"AUTO+SAFE+DC", BASECAPS, FI_DELIVERY_COMPLETE, FI_PROGRESS_AUTO, 0, FI_THREAD_SAFE, 0, 0},
		{"MANUAL+SAFE+DC", BASECAPS, FI_DELIVERY_COMPLETE, FI_PROGRESS_MANUAL, 0, FI_THREAD_SAFE, 0, 0},
		{"noATOMIC base", FI_MSG | FI_TAGGED | FI_RMA, 0, 0, 0, 0, 0, 0},
		{"noATOMIC dprog=AUTO", FI_MSG | FI_TAGGED | FI_RMA, 0, FI_PROGRESS_AUTO, 0, 0, 0, 0},
		{"ack base", BASECAPS, 0, 0, 0, 0, 0, 1},
		{"ack dprog=AUTO", BASECAPS, 0, FI_PROGRESS_AUTO, 0, 0, 0, 1},
		{"ack txflags=DC", BASECAPS, FI_DELIVERY_COMPLETE, 0, 0, 0, 0, 1},
		{"ack thr=SAFE", BASECAPS, 0, 0, 0, FI_THREAD_SAFE, 0, 1},
	};
	printf("=== query prov=%s ===\n", prov);
	for (size_t i = 0; i < sizeof vs / sizeof vs[0]; i++) {
		struct fi_info *h = mkhints(prov, &vs[i]), *info = NULL, *p;
		int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, h, &info);
		int n = 0, nauto = 0, ndc = 0;
		for (p = info; p; p = p->next) {
			n++;
			if (p->domain_attr->data_progress == FI_PROGRESS_AUTO)
				nauto++;
			if (p->tx_attr->op_flags & FI_DELIVERY_COMPLETE)
				ndc++;
		}
		printf("[%s] rc=%d (%s) entries=%d dprog_auto_entries=%d dc_entries=%d\n",
		       vs[i].name, rc, rc ? fi_strerror(-rc) : "ok", n, nauto, ndc);
		/* print distinct tuples, prefer the first lo/enp entry */
		int printed = 0;
		for (p = info; p && printed < 3; p = p->next) {
			print_entry(printed ? "alt" : "first", p);
			printed++;
		}
		fi_freeinfo(h);
		if (info)
			fi_freeinfo(info);
	}
	return 0;
}

#define CHK(x) do { int _r = (x); if (_r) { printf("  FAIL %s = %d (%s)\n", #x, _r, fi_strerror(-_r)); goto out; } } while (0)

static int open_probe(const char *prov, const char *prog, const char *thr, int noatomic)
{
	struct variant v = {"open", noatomic ? (FI_MSG | FI_TAGGED | FI_RMA) : BASECAPS, 0, 0, 0, 0, 0, 0};
	if (!strcmp(prog, "auto"))
		v.dprog = FI_PROGRESS_AUTO;
	else if (!strcmp(prog, "manual"))
		v.dprog = FI_PROGRESS_MANUAL;
	if (!strcmp(thr, "safe"))
		v.thr = FI_THREAD_SAFE;
	else if (!strcmp(thr, "domain"))
		v.thr = FI_THREAD_DOMAIN;
	else if (!strcmp(thr, "completion"))
		v.thr = FI_THREAD_COMPLETION;
	if (getenv("ACK"))
		v.ack = 1;
	struct fi_info *h = mkhints(prov, &v), *info = NULL;
	struct fid_fabric *fab = NULL;
	struct fid_domain *dom = NULL;
	struct fid_av *av = NULL;
	struct fid_cq *tx = NULL, *rx = NULL;
	struct fid_cntr *tc = NULL, *rc_ = NULL;
	struct fid_ep *ep = NULL;
	int t0 = ntasks(), t1 = -1, t2 = -1, t3 = -1, t4 = -1;
	printf("=== open prov=%s prog=%s thr=%s%s ===\n", prov, prog, thr, noatomic ? " noatomic" : "");
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, h, &info);
	if (rc) {
		printf("  getinfo rc=%d (%s)\n", rc, fi_strerror(-rc));
		goto out;
	}
	print_entry("granted", info);
	CHK(fi_fabric(info->fabric_attr, &fab, NULL));
	t1 = ntasks();
	CHK(fi_domain(fab, info, &dom, NULL));
	t2 = ntasks();
	struct fi_av_attr aa = {.type = FI_AV_MAP};
	CHK(fi_av_open(dom, &aa, &av, NULL));
	struct fi_cq_attr ca = {.format = FI_CQ_FORMAT_TAGGED};
	CHK(fi_cq_open(dom, &ca, &tx, NULL));
	CHK(fi_cq_open(dom, &ca, &rx, NULL));
	struct fi_cntr_attr na = {.events = FI_CNTR_EVENTS_COMP};
	CHK(fi_cntr_open(dom, &na, &tc, NULL));
	CHK(fi_cntr_open(dom, &na, &rc_, NULL));
	t3 = ntasks();
	CHK(fi_endpoint(dom, info, &ep, NULL));
	CHK(fi_ep_bind(ep, &av->fid, 0));
	CHK(fi_ep_bind(ep, &tx->fid, FI_TRANSMIT));
	CHK(fi_ep_bind(ep, &rx->fid, FI_RECV));
	CHK(fi_ep_bind(ep, &tc->fid, FI_SEND | FI_WRITE | FI_READ));
	CHK(fi_ep_bind(ep, &rc_->fid, FI_RECV));
	CHK(fi_enable(ep));
	t4 = ntasks();
	/* a few progress calls in case a thread is spawned lazily */
	for (int i = 0; i < 100; i++) {
		struct fi_cq_tagged_entry e;
		(void)fi_cq_read(tx, &e, 1);
		(void)fi_cntr_read(tc);
	}
	printf("  tasks: before=%d after_fabric=%d after_domain=%d after_cq_cntr=%d after_ep_enable=%d after_100_progress=%d\n",
	       t0, t1, t2, t3, t4, ntasks());
	if (!noatomic) {
		static const struct { int op; const char *n; } aops[] = {
			{FI_SUM, "SUM"}, {FI_BOR, "BOR"}, {FI_BAND, "BAND"}, {FI_BXOR, "BXOR"},
			{FI_ATOMIC_WRITE, "ATOMIC_WRITE"},
		};
		static const struct { int op; const char *n; } fops[] = {
			{FI_SUM, "SUM"}, {FI_BOR, "BOR"}, {FI_BAND, "BAND"}, {FI_BXOR, "BXOR"},
			{FI_ATOMIC_WRITE, "ATOMIC_WRITE"}, {FI_ATOMIC_READ, "ATOMIC_READ"},
		};
		static const struct { int dt; const char *n; } dts[] = {
			{FI_UINT32, "u32"}, {FI_UINT64, "u64"}, {FI_INT32, "i32"}, {FI_INT64, "i64"},
		};
		for (size_t d = 0; d < 4; d++) {
			printf("  valid %s:", dts[d].n);
			for (size_t o = 0; o < sizeof aops / sizeof aops[0]; o++) {
				size_t c = 0;
				int r = fi_atomicvalid(ep, dts[d].dt, aops[o].op, &c);
				printf(" amo.%s=%s", aops[o].n, r == 0 && c >= 1 ? "Y" : "N");
			}
			for (size_t o = 0; o < sizeof fops / sizeof fops[0]; o++) {
				size_t c = 0;
				int r = fi_fetch_atomicvalid(ep, dts[d].dt, fops[o].op, &c);
				printf(" fetch.%s=%s", fops[o].n, r == 0 && c >= 1 ? "Y" : "N");
			}
			size_t c = 0;
			int r = fi_compare_atomicvalid(ep, dts[d].dt, FI_CSWAP, &c);
			printf(" cmp.CSWAP=%s\n", r == 0 && c >= 1 ? "Y" : "N");
		}
	}
out:
	if (ep) fi_close(&ep->fid);
	if (rc_) fi_close(&rc_->fid);
	if (tc) fi_close(&tc->fid);
	if (rx) fi_close(&rx->fid);
	if (tx) fi_close(&tx->fid);
	if (av) fi_close(&av->fid);
	if (dom) fi_close(&dom->fid);
	if (fab) fi_close(&fab->fid);
	if (info) fi_freeinfo(info);
	fi_freeinfo(h);
	return 0;
}

int main(int argc, char **argv)
{
	unsetenv("FI_PROVIDER");
	if (argc >= 3 && !strcmp(argv[1], "query"))
		return query(argv[2]);
	if (argc >= 5 && !strcmp(argv[1], "open"))
		return open_probe(argv[2], argv[3], argv[4], argc > 5 && !strcmp(argv[5], "noatomic"));
	fprintf(stderr, "usage: see header\n");
	return 2;
}
