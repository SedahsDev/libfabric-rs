/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 * Committed for libfabric-rs #11 (findings: probes/progress_probes.md). */
/* pp.c — passive-progress / remote-completion probe (two processes, one host)
 *
 * Written for the osh-lf probe campaign (openshmem-rs #59, libfabric-rs #11).
 * Parent = INITIATOR, forked child = TARGET. Addresses + MR key/base are
 * exchanged over a socketpair. FI_EP_RDM, FI_AV_MAP, tagged-format CQs
 * (TX + RX) plus TX/RX counters, the shape openshmem-rs's backend builds.
 *
 * Flow (mode=op):
 *   setup -> [warm-up fi_read while target progresses] -> target sends GO(t0)
 *   and enters its compute window (NO libfabric calls in tmode=passive/sleep;
 *   a progress pthread in tmode=thread; a CQ-polling loop in tmode=active),
 *   watching its own heap words with __atomic_load_n.
 *   Initiator posts ONE op (write / atomic SUM / fetch SUM), waits for its
 *   TX completion, optionally does a read-back fi_read, then DONE.
 *   After the window the target progresses until DONE, then reports.
 * mode=bench: N 8-byte writes + one quiet (Q4).
 * mode=stress: N mixed write/atomic ops with a concurrent progress pthread
 *   reading the counter on BOTH sides (Q3c).
 *
 * All times are CLOCK_MONOTONIC microseconds relative to t0 (= the target's
 * window start), comparable across the two processes on one host.
 *
 * Options are key=value (see parse()). Output: one "RESULT k=v ..." line.
 *
 * Build: cc -O1 -g -I$HOME/opt/libfabric/include pp.c \
 *        -L$HOME/opt/libfabric/lib -Wl,-rpath,$HOME/opt/libfabric/lib -lfabric -lpthread
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <inttypes.h>
#include <unistd.h>
#include <errno.h>
#include <time.h>
#include <sched.h>
#include <poll.h>
#include <dirent.h>
#include <pthread.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/prctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_rma.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_errno.h>

#define MAGIC ((uint64_t)0x1122334455667788ULL)
#define ADDV ((uint64_t)7)
#define OFF_W 0      /* write target word */
#define OFF_A 64     /* AMO counter word */
#define OFF_RB2 128  /* "other address" for read-back / warm-up */
#define OFF_BENCH 1024
#define OFF_BIG 65536
#define HEAPSZ (65536 + (1 << 20))
#define SCRSZ ((1 << 20) + 8192)

/* ---------------- config ---------------- */
enum { OP_WRITE, OP_ATOMIC, OP_FATOMIC };
enum { T_PASSIVE, T_SLEEP, T_THREAD, T_ACTIVE };
enum { PF_CNTR, PF_CQ, PF_RXCNTR };
static struct {
	char prov[64];
	uint64_t caps;
	enum fi_progress dprog;
	enum fi_threading thr;
	uint64_t txflags;   /* hints tx_attr->op_flags */
	uint64_t opflags;   /* per-op flags (msg API) */
	int api_msg;        /* 1 = fi_writemsg/fi_atomicmsg, 0 = fi_write/fi_atomic */
	int op;
	int rb;             /* 0 none, 1 same addr, 2 other addr */
	int win_ms;
	int tmode;
	int pint_us;
	int pfn;
	int cntr_rma;       /* bind tx cntr with FI_WRITE|FI_READ too */
	int warm;
	char mode[16];      /* op | bench | stress */
	long n;             /* bench/stress op count */
	int qmode;          /* bench quiet: 0 drain, 1 drain+read */
	int lat;            /* bench: 1 = wait each op */
	int ipthread;       /* stress: initiator progress thread */
	int early;          /* target window ends on DONE */
	int ack;
	int cqwait;         /* 1 = CQ/cntr wait_obj FI_WAIT_UNSPEC */
	int bop;            /* bench op: 0 write, 1 atomic */
	long sz;            /* op-mode write size (bytes) */
} C;
static uint64_t g_woff = OFF_W; /* watched word of the write */

/* the TARGET's heap lives in a MAP_SHARED mapping created before fork, so the
 * initiator can peek at the target's memory with a plain load at the exact
 * instant its own TX completion arrives (vis_at_txc). */
static char *g_theap;

static uint64_t now_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}
static uint64_t tcpu_ns(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + ts.tv_nsec;
}
static int ntasks(void)
{
	DIR *d = opendir("/proc/self/task");
	struct dirent *e;
	int n = 0;
	if (!d) return -1;
	while ((e = readdir(d)))
		if (e->d_name[0] != '.') n++;
	closedir(d);
	return n;
}

static const char *thr_s(enum fi_threading t)
{
	switch (t) {
	case FI_THREAD_SAFE: return "SAFE";
	case FI_THREAD_DOMAIN: return "DOMAIN";
	case FI_THREAD_COMPLETION: return "COMPLETION";
	case FI_THREAD_ENDPOINT: return "ENDPOINT";
	case FI_THREAD_FID: return "FID";
	default: return "UNSPEC";
	}
}
static const char *prog_s(enum fi_progress p)
{
	return p == FI_PROGRESS_AUTO ? "AUTO" : p == FI_PROGRESS_MANUAL ? "MANUAL" : "UNSPEC";
}
static const char *cf_s(uint64_t f)
{
	if (f & FI_DELIVERY_COMPLETE) return "DC";
	if (f & FI_TRANSMIT_COMPLETE) return "TC";
	if (f & FI_INJECT_COMPLETE) return "IC";
	return "none";
}

static void die(const char *who, const char *what, int rc)
{
	fprintf(stderr, "[%s] FATAL %s rc=%d (%s)\n", who, what, rc, fi_strerror(rc < 0 ? -rc : rc));
	_exit(3);
}

static void parse(int argc, char **argv)
{
	strcpy(C.prov, "tcp;ofi_rxm");
	C.caps = FI_MSG | FI_TAGGED | FI_RMA | FI_ATOMIC;
	C.win_ms = 3000;
	C.warm = 1;
	C.pint_us = 100;
	strcpy(C.mode, "op");
	C.n = 10000;
	C.sz = 8;
	for (int i = 1; i < argc; i++) {
		char *k = argv[i], *v = strchr(k, '=');
		if (!v) { fprintf(stderr, "bad arg %s\n", k); exit(2); }
		*v++ = 0;
		if (!strcmp(k, "prov")) snprintf(C.prov, sizeof C.prov, "%s", v);
		else if (!strcmp(k, "caps")) C.caps = !strcmp(v, "noatomic") ? (FI_MSG | FI_TAGGED | FI_RMA) : C.caps;
		else if (!strcmp(k, "prog")) C.dprog = !strcmp(v, "auto") ? FI_PROGRESS_AUTO : !strcmp(v, "manual") ? FI_PROGRESS_MANUAL : FI_PROGRESS_UNSPEC;
		else if (!strcmp(k, "thr")) C.thr = !strcmp(v, "safe") ? FI_THREAD_SAFE : !strcmp(v, "domain") ? FI_THREAD_DOMAIN : !strcmp(v, "completion") ? FI_THREAD_COMPLETION : FI_THREAD_UNSPEC;
		else if (!strcmp(k, "txflags")) C.txflags = !strcmp(v, "dc") ? FI_DELIVERY_COMPLETE : !strcmp(v, "tc") ? FI_TRANSMIT_COMPLETE : 0;
		else if (!strcmp(k, "opflags")) { C.api_msg = 1; C.opflags = !strcmp(v, "dc") ? FI_DELIVERY_COMPLETE : !strcmp(v, "tc") ? FI_TRANSMIT_COMPLETE : 0; }
		else if (!strcmp(k, "op")) C.op = !strcmp(v, "atomic") ? OP_ATOMIC : !strcmp(v, "fatomic") ? OP_FATOMIC : OP_WRITE;
		else if (!strcmp(k, "rb")) C.rb = !strcmp(v, "same") ? 1 : !strcmp(v, "other") ? 2 : 0;
		else if (!strcmp(k, "win")) C.win_ms = atoi(v);
		else if (!strcmp(k, "tmode")) C.tmode = !strcmp(v, "sleep") ? T_SLEEP : !strcmp(v, "thread") ? T_THREAD : !strcmp(v, "active") ? T_ACTIVE : T_PASSIVE;
		else if (!strcmp(k, "pint")) C.pint_us = atoi(v);
		else if (!strcmp(k, "pfn")) C.pfn = !strcmp(v, "cq") ? PF_CQ : !strcmp(v, "rxcntr") ? PF_RXCNTR : PF_CNTR;
		else if (!strcmp(k, "cntr")) C.cntr_rma = !strcmp(v, "rma");
		else if (!strcmp(k, "warm")) C.warm = atoi(v);
		else if (!strcmp(k, "mode")) snprintf(C.mode, sizeof C.mode, "%s", v);
		else if (!strcmp(k, "n")) C.n = atol(v);
		else if (!strcmp(k, "quiet")) C.qmode = !strcmp(v, "raw");
		else if (!strcmp(k, "lat")) C.lat = atoi(v);
		else if (!strcmp(k, "ipthread")) C.ipthread = atoi(v);
		else if (!strcmp(k, "early")) C.early = atoi(v);
		else if (!strcmp(k, "ack")) C.ack = atoi(v);
		else if (!strcmp(k, "cqwait")) C.cqwait = !strcmp(v, "unspec");
		else if (!strcmp(k, "bop")) C.bop = !strcmp(v, "atomic");
		else if (!strcmp(k, "sz")) C.sz = atol(v);
		else { fprintf(stderr, "unknown key %s\n", k); exit(2); }
	}
}

/* ---------------- fabric ---------------- */
struct opctx {
	struct fi_context2 fc; /* first: what the provider sees */
	volatile int done;
	int err;
	int prov_errno;
	uint64_t t_done;
	uint64_t peek_w, peek_a; /* target memory (plain load) when the completion was read */
};

struct fab {
	const char *who;
	struct fi_info *info;
	struct fid_fabric *fabric;
	struct fid_domain *dom;
	struct fid_av *av;
	struct fid_cq *txcq, *rxcq;
	struct fid_cntr *txcntr, *rxcntr;
	struct fid_ep *ep;
	struct fid_mr *hmr, *smr;
	char *heap;
	uint64_t *scratch; /* 4096 bytes local */
	void *hdesc, *sdesc;
	uint64_t key, base;   /* own */
	uint64_t pkey, pbase; /* peer */
	fi_addr_t peer;
	int t_before, t_dom, t_ep, t_conn;
	long ncomp, nerr;
	char lasterr[160];
	pthread_mutex_t *errlock;
};

struct xchg {
	uint8_t name[256];
	size_t namelen;
	uint64_t key, base;
};

static void setup(struct fab *f)
{
	struct fi_info *h = fi_allocinfo();
	int rc;
	h->caps = C.caps;
	h->mode = C.ack ? (FI_CONTEXT | FI_CONTEXT2) : 0;
	h->ep_attr->type = FI_EP_RDM;
	h->domain_attr->mr_mode = C.ack ? (FI_MR_LOCAL | FI_MR_VIRT_ADDR | FI_MR_ALLOCATED | FI_MR_PROV_KEY | FI_MR_ENDPOINT) : 0;
	h->domain_attr->threading = C.thr;
	h->domain_attr->data_progress = C.dprog;
	h->tx_attr->op_flags = C.txflags;
	free(h->fabric_attr->prov_name);
	h->fabric_attr->prov_name = strdup(C.prov);
	rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, h, &f->info);
	if (rc) die(f->who, "fi_getinfo", rc);
	fi_freeinfo(h);
	f->t_before = ntasks();
	if ((rc = fi_fabric(f->info->fabric_attr, &f->fabric, NULL))) die(f->who, "fi_fabric", rc);
	if ((rc = fi_domain(f->fabric, f->info, &f->dom, NULL))) die(f->who, "fi_domain", rc);
	f->t_dom = ntasks();
	struct fi_av_attr aa = {.type = FI_AV_MAP};
	if ((rc = fi_av_open(f->dom, &aa, &f->av, NULL))) die(f->who, "fi_av_open", rc);
	struct fi_cq_attr ca = {.format = FI_CQ_FORMAT_TAGGED, .wait_obj = C.cqwait ? FI_WAIT_UNSPEC : FI_WAIT_NONE};
	if ((rc = fi_cq_open(f->dom, &ca, &f->txcq, NULL))) die(f->who, "cq tx", rc);
	if ((rc = fi_cq_open(f->dom, &ca, &f->rxcq, NULL))) die(f->who, "cq rx", rc);
	struct fi_cntr_attr na = {.events = FI_CNTR_EVENTS_COMP, .wait_obj = C.cqwait ? FI_WAIT_UNSPEC : FI_WAIT_NONE};
	if ((rc = fi_cntr_open(f->dom, &na, &f->txcntr, NULL))) die(f->who, "cntr tx", rc);
	if ((rc = fi_cntr_open(f->dom, &na, &f->rxcntr, NULL))) die(f->who, "cntr rx", rc);
	if ((rc = fi_endpoint(f->dom, f->info, &f->ep, NULL))) die(f->who, "fi_endpoint", rc);
	if ((rc = fi_ep_bind(f->ep, &f->av->fid, 0))) die(f->who, "bind av", rc);
	if ((rc = fi_ep_bind(f->ep, &f->txcq->fid, FI_TRANSMIT))) die(f->who, "bind txcq", rc);
	if ((rc = fi_ep_bind(f->ep, &f->rxcq->fid, FI_RECV))) die(f->who, "bind rxcq", rc);
	if ((rc = fi_ep_bind(f->ep, &f->txcntr->fid, C.cntr_rma ? (FI_SEND | FI_WRITE | FI_READ) : FI_SEND))) die(f->who, "bind txcntr", rc);
	if ((rc = fi_ep_bind(f->ep, &f->rxcntr->fid, FI_RECV))) die(f->who, "bind rxcntr", rc);
	if ((rc = fi_enable(f->ep))) die(f->who, "fi_enable", rc);
	f->t_ep = ntasks();

	int mrm = f->info->domain_attr->mr_mode;
	f->heap = (strcmp(f->who, "target") == 0) ? g_theap : aligned_alloc(4096, HEAPSZ);
	memset(f->heap, 0, HEAPSZ);
	f->scratch = aligned_alloc(4096, SCRSZ);
	memset(f->scratch, 0, SCRSZ);
	if ((rc = fi_mr_reg(f->dom, f->heap, HEAPSZ, FI_REMOTE_WRITE | FI_REMOTE_READ | FI_WRITE | FI_READ, 0,
			    0xC0FFEE, 0, &f->hmr, NULL))) die(f->who, "fi_mr_reg heap", rc);
	if (mrm & FI_MR_ENDPOINT) {
		if ((rc = fi_mr_bind(f->hmr, &f->ep->fid, 0))) die(f->who, "mr_bind", rc);
		if ((rc = fi_mr_enable(f->hmr))) die(f->who, "mr_enable", rc);
	}
	f->hdesc = fi_mr_desc(f->hmr);
	f->key = fi_mr_key(f->hmr);
	f->base = (mrm & FI_MR_VIRT_ADDR) ? (uint64_t)(uintptr_t)f->heap : 0;
	if (mrm & FI_MR_LOCAL) {
		if ((rc = fi_mr_reg(f->dom, f->scratch, SCRSZ, FI_WRITE | FI_READ | FI_SEND | FI_RECV, 0, 0xBEEF, 0, &f->smr, NULL)))
			die(f->who, "fi_mr_reg scratch", rc);
		if (mrm & FI_MR_ENDPOINT) {
			fi_mr_bind(f->smr, &f->ep->fid, 0);
			fi_mr_enable(f->smr);
		}
		f->sdesc = fi_mr_desc(f->smr);
	}
}

static void xchg(struct fab *f, int sock)
{
	struct xchg me = {0}, peer;
	me.namelen = sizeof me.name;
	int rc = fi_getname(&f->ep->fid, me.name, &me.namelen);
	if (rc) die(f->who, "fi_getname", rc);
	me.key = f->key;
	me.base = f->base;
	if (write(sock, &me, sizeof me) != sizeof me) die(f->who, "xchg write", -EIO);
	if (read(sock, &peer, sizeof peer) != sizeof peer) die(f->who, "xchg read", -EIO);
	f->pkey = peer.key;
	f->pbase = peer.base;
	rc = fi_av_insert(f->av, peer.name, 1, &f->peer, 0, NULL);
	if (rc != 1) die(f->who, "fi_av_insert", rc);
}

/* drain both CQs; mark contexts; returns entries consumed */
static long drain(struct fab *f)
{
	struct fi_cq_tagged_entry e[32];
	long n = 0;
	struct fid_cq *cqs[2] = {f->txcq, f->rxcq};
	for (int c = 0; c < 2; c++) {
		for (;;) {
			ssize_t r = fi_cq_read(cqs[c], e, 32);
			if (r > 0) {
				uint64_t t = now_ns();
				for (ssize_t i = 0; i < r; i++) {
					struct opctx *x = e[i].op_context;
					if (x) { x->peek_w = __atomic_load_n((uint64_t *)(g_theap + g_woff), __ATOMIC_ACQUIRE);
						 x->peek_a = __atomic_load_n((uint64_t *)(g_theap + OFF_A), __ATOMIC_ACQUIRE);
						 x->t_done = t; x->done = 1; }
				}
				n += r;
				continue;
			}
			if (r == -FI_EAGAIN) break;
			if (r == -FI_EAVAIL) {
				struct fi_cq_err_entry ee = {0};
				ssize_t q = fi_cq_readerr(cqs[c], &ee, 0);
				if (q < 0) break;
				struct opctx *x = ee.op_context;
				if (f->errlock) pthread_mutex_lock(f->errlock);
				f->nerr++;
				snprintf(f->lasterr, sizeof f->lasterr, "err=%d(%s) prov_errno=%d %s", ee.err,
					 fi_strerror(ee.err), ee.prov_errno,
					 fi_cq_strerror(cqs[c], ee.prov_errno, ee.err_data, NULL, 0));
				if (f->errlock) pthread_mutex_unlock(f->errlock);
				if (x) { x->err = ee.err; x->prov_errno = ee.prov_errno; x->t_done = now_ns(); x->done = 1; }
				n++;
				continue;
			}
			snprintf(f->lasterr, sizeof f->lasterr, "cq_read rc=%zd(%s)", r, fi_strerror(-r));
			f->nerr++;
			break;
		}
	}
	f->ncomp += n;
	return n;
}

static ssize_t post_write(struct fab *f, uint64_t off, uint64_t *src, struct opctx *x)
{
	if (C.api_msg) {
		struct iovec iov = {src, 8};
		void *d = f->sdesc;
		struct fi_rma_iov r = {f->pbase + off, 8, f->pkey};
		struct fi_msg_rma m = {&iov, &d, 1, f->peer, &r, 1, x, 0};
		return fi_writemsg(f->ep, &m, FI_COMPLETION | C.opflags);
	}
	return fi_write(f->ep, src, 8, f->sdesc, f->peer, f->pbase + off, f->pkey, x);
}
static ssize_t post_write_sz(struct fab *f, uint64_t off, void *src, size_t len, struct opctx *x)
{
	if (C.api_msg) {
		struct iovec iov = {src, len};
		void *d = f->sdesc;
		struct fi_rma_iov r = {f->pbase + off, len, f->pkey};
		struct fi_msg_rma m = {&iov, &d, 1, f->peer, &r, 1, x, 0};
		return fi_writemsg(f->ep, &m, FI_COMPLETION | C.opflags);
	}
	return fi_write(f->ep, src, len, f->sdesc, f->peer, f->pbase + off, f->pkey, x);
}
static ssize_t post_atomic(struct fab *f, uint64_t off, uint64_t *src, struct opctx *x)
{
	if (C.api_msg) {
		struct fi_ioc ioc = {src, 1};
		void *d = f->sdesc;
		struct fi_rma_ioc r = {f->pbase + off, 1, f->pkey};
		struct fi_msg_atomic m = {&ioc, &d, 1, f->peer, &r, 1, FI_UINT64, FI_SUM, x, 0};
		return fi_atomicmsg(f->ep, &m, FI_COMPLETION | C.opflags);
	}
	return fi_atomic(f->ep, src, 1, f->sdesc, f->peer, f->pbase + off, f->pkey, FI_UINT64, FI_SUM, x);
}
static ssize_t post_fatomic(struct fab *f, uint64_t off, uint64_t *src, uint64_t *res, struct opctx *x)
{
	if (C.api_msg) {
		struct fi_ioc ioc = {src, 1}, rioc = {res, 1};
		void *d = f->sdesc, *rd = f->sdesc;
		struct fi_rma_ioc r = {f->pbase + off, 1, f->pkey};
		struct fi_msg_atomic m = {&ioc, &d, 1, f->peer, &r, 1, FI_UINT64, FI_SUM, x, 0};
		return fi_fetch_atomicmsg(f->ep, &m, &rioc, &rd, 1, FI_COMPLETION | C.opflags);
	}
	return fi_fetch_atomic(f->ep, src, 1, f->sdesc, res, f->sdesc, f->peer, f->pbase + off, f->pkey, FI_UINT64, FI_SUM, x);
}
static ssize_t post_read(struct fab *f, uint64_t off, uint64_t *dst, struct opctx *x)
{
	return fi_read(f->ep, dst, 8, f->sdesc, f->peer, f->pbase + off, f->pkey, x);
}

#define POST(f, expr, rcv) do { for (;;) { rcv = (expr); if (rcv != -FI_EAGAIN) break; drain(f); } } while (0)

/* wait for ctx with deadline (abs ns); returns 1 if done */
static int waitctx(struct fab *f, struct opctx *x, uint64_t deadline)
{
	while (!x->done) {
		drain(f);
		if (now_ns() > deadline) return 0;
	}
	return 1;
}

/* ---------------- progress thread ---------------- */
struct pthr {
	struct fab *f;
	volatile int stop;
	long iters;
	uint64_t cpu_ns, wall_ns;
	int pfn, pint;
};
static void *pthr_main(void *a)
{
	struct pthr *p = a;
	uint64_t c0 = tcpu_ns(), w0 = now_ns();
	struct timespec ts = {0, (long)p->pint * 1000};
	while (!__atomic_load_n(&p->stop, __ATOMIC_ACQUIRE)) {
		if (p->pfn == PF_CNTR) {
			(void)fi_cntr_read(p->f->txcntr);
		} else if (p->pfn == PF_RXCNTR) {
			(void)fi_cntr_read(p->f->rxcntr);
		} else {
			struct fi_cq_tagged_entry e;
			ssize_t r = fi_cq_read(p->f->txcq, &e, 1);
			if (r == -FI_EAVAIL) { struct fi_cq_err_entry ee = {0}; fi_cq_readerr(p->f->txcq, &ee, 0); }
			r = fi_cq_read(p->f->rxcq, &e, 1);
			if (r == -FI_EAVAIL) { struct fi_cq_err_entry ee = {0}; fi_cq_readerr(p->f->rxcq, &ee, 0); }
		}
		p->iters++;
		if (p->pint == 0) sched_yield();
		else nanosleep(&ts, NULL);
	}
	p->cpu_ns = tcpu_ns() - c0;
	p->wall_ns = now_ns() - w0;
	return NULL;
}

/* ---------------- target ---------------- */
struct tres {
	int64_t t_seen_w, t_seen_a;   /* us rel t0, -1 = never */
	int seen_w_in_win, seen_a_in_win;
	uint64_t v_w_start, v_a_start, v_w_end_win, v_a_end_win, v_w_final, v_a_final;
	int t_before, t_dom, t_ep, t_win_start, t_after;
	long piters;
	double pcpu_ms, pwall_ms;
	long ncomp, nerr;
	uint64_t bench_last;
	double other_cpu_ms, win_wall_ms; /* process CPU minus main-thread CPU over the window */
	char lasterr[160];
};
static uint64_t proc_cpu_ns(void)
{
	struct rusage ru;
	getrusage(RUSAGE_SELF, &ru);
	return (uint64_t)(ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) * 1000000000ull +
	       (uint64_t)(ru.ru_utime.tv_usec + ru.ru_stime.tv_usec) * 1000ull;
}

static int sock_ready(int s)
{
	struct pollfd p = {s, POLLIN, 0};
	return poll(&p, 1, 0) > 0;
}

static void target(int sock)
{
	struct fab F = {.who = "target"};
	struct tres R;
	memset(&R, 0, sizeof R);
	R.t_seen_w = R.t_seen_a = -1;
	setup(&F);
	xchg(&F, sock);
	char b;
	/* warm-up: progress until the initiator says its warm-up read completed */
	if (C.warm) {
		while (!sock_ready(sock)) { drain(&F); (void)fi_cntr_read(F.txcntr); }
		if (read(sock, &b, 1) != 1) die("target", "warm read", -EIO);
	}
	volatile uint64_t *w = (volatile uint64_t *)(F.heap + g_woff);
	volatile uint64_t *a = (volatile uint64_t *)(F.heap + OFF_A);
	uint64_t aexp = (strcmp(C.mode, "stress") == 0) ? (uint64_t)(C.n / 2) * ADDV : ADDV;

	struct pthr P = {.f = &F, .pfn = C.pfn, .pint = C.pint_us};
	pthread_t th;
	if (C.tmode == T_THREAD) pthread_create(&th, NULL, pthr_main, &P);
	R.t_win_start = ntasks();
	R.v_w_start = __atomic_load_n(w, __ATOMIC_ACQUIRE);
	R.v_a_start = __atomic_load_n(a, __ATOMIC_ACQUIRE);
	uint64_t pc0 = proc_cpu_ns(), mc0 = tcpu_ns();
	uint64_t t0 = now_ns();
	if (write(sock, &t0, sizeof t0) != sizeof t0) die("target", "GO", -EIO);
	uint64_t tend = t0 + (uint64_t)C.win_ms * 1000000ull;
	struct timespec ts10 = {0, 10 * 1000000};
	long spin = 0;
	for (;;) {
		uint64_t t = now_ns();
		if (t >= tend) break;
		if (C.early && (++spin & 1023) == 0 && sock_ready(sock)) break;
		uint64_t vw = __atomic_load_n(w, __ATOMIC_ACQUIRE);
		uint64_t va = __atomic_load_n(a, __ATOMIC_ACQUIRE);
		if (R.t_seen_w < 0 && vw == MAGIC) { R.t_seen_w = (int64_t)(t - t0) / 1000; R.seen_w_in_win = 1; }
		if (R.t_seen_a < 0 && va == aexp) { R.t_seen_a = (int64_t)(t - t0) / 1000; R.seen_a_in_win = 1; }
		if (C.tmode == T_ACTIVE) { drain(&F); (void)fi_cntr_read(F.txcntr); }
		else if (C.tmode == T_SLEEP) nanosleep(&ts10, NULL);
		/* T_PASSIVE / T_THREAD: plain-load busy loop, no libfabric call */
	}
	{
		uint64_t pc1 = proc_cpu_ns(), mc1 = tcpu_ns();
		R.other_cpu_ms = ((double)(pc1 - pc0) - (double)(mc1 - mc0)) / 1e6;
		R.win_wall_ms = (now_ns() - t0) / 1e6;
	}
	R.v_w_end_win = __atomic_load_n(w, __ATOMIC_ACQUIRE);
	R.v_a_end_win = __atomic_load_n(a, __ATOMIC_ACQUIRE);
	if (C.tmode == T_THREAD) {
		__atomic_store_n(&P.stop, 1, __ATOMIC_RELEASE);
		pthread_join(th, NULL);
		R.piters = P.iters;
		R.pcpu_ms = P.cpu_ns / 1e6;
		R.pwall_ms = P.wall_ns / 1e6;
	}
	/* post-window: progress until DONE and for at least 300 ms */
	uint64_t tgrace = now_ns() + 300000000ull;
	while (!sock_ready(sock) || now_ns() < tgrace) {
		drain(&F);
		(void)fi_cntr_read(F.txcntr);
		uint64_t t = now_ns();
		if (R.t_seen_w < 0 && __atomic_load_n(w, __ATOMIC_ACQUIRE) == MAGIC) R.t_seen_w = (int64_t)(t - t0) / 1000;
		if (R.t_seen_a < 0 && __atomic_load_n(a, __ATOMIC_ACQUIRE) == aexp) R.t_seen_a = (int64_t)(t - t0) / 1000;
	}
	if (read(sock, &b, 1) != 1) die("target", "DONE read", -EIO);
	R.v_w_final = *w;
	R.v_a_final = *a;
	R.t_before = F.t_before; R.t_dom = F.t_dom; R.t_ep = F.t_ep; R.t_after = ntasks();
	R.ncomp = F.ncomp; R.nerr = F.nerr;
	snprintf(R.lasterr, sizeof R.lasterr, "%s", F.lasterr);
	if (strcmp(C.mode, "bench") == 0) R.bench_last = *(volatile uint64_t *)(F.heap + OFF_BENCH + ((C.n - 1) % 4096) * 8);
	if (write(sock, &R, sizeof R) != sizeof R) die("target", "result write", -EIO);
	/* keep progressing until the initiator closes (teardown barrier) */
	while (!sock_ready(sock)) drain(&F);
	(void)read(sock, &b, 1);
	fi_close(&F.ep->fid);
	_exit(0);
}

/* ---------------- initiator ---------------- */
static int64_t rel_us(uint64_t t, uint64_t t0) { return t ? ((int64_t)t - (int64_t)t0) / 1000 : -1; }

static void print_common(struct fab *f, struct tres *R)
{
	struct fi_info *i = f->info;
	printf("warm=%d cqwait=%d prov=%s thr=%s dprog=%s cprog=%s info_op_flags=%s api=%s opflags=%s tmode=%s pint=%d pfn=%s win_ms=%d "
	       "i_tasks=%d/%d/%d t_tasks=%d/%d/%d/%d/%d ",
	       C.warm, C.cqwait, i->fabric_attr->prov_name, thr_s(i->domain_attr->threading), prog_s(i->domain_attr->data_progress),
	       prog_s(i->domain_attr->control_progress), cf_s(i->tx_attr->op_flags), C.api_msg ? "msg" : "plain",
	       C.api_msg ? cf_s(C.opflags) : "-",
	       C.tmode == T_PASSIVE ? "passive" : C.tmode == T_SLEEP ? "sleep" : C.tmode == T_THREAD ? "thread" : "active",
	       C.pint_us, C.pfn == PF_CQ ? "cq" : C.pfn == PF_RXCNTR ? "rxcntr" : "cntr", C.win_ms, f->t_before, f->t_dom, f->t_ep,
	       R->t_before, R->t_dom, R->t_ep, R->t_win_start, R->t_after);
	printf("t_other_cpu_ms=%.1f t_win_wall_ms=%.1f t_other_cpu_pct=%.1f ", R->other_cpu_ms, R->win_wall_ms,
	       R->win_wall_ms > 0 ? 100.0 * R->other_cpu_ms / R->win_wall_ms : 0);
	if (C.tmode == T_THREAD)
		printf("p_iters=%ld p_cpu_ms=%.1f p_wall_ms=%.1f p_cpu_pct=%.1f ", R->piters, R->pcpu_ms, R->pwall_ms,
		       R->pwall_ms > 0 ? 100.0 * R->pcpu_ms / R->pwall_ms : 0);
}

static void initiator(int sock, pid_t child)
{
	struct fab F = {.who = "initiator"};
	setup(&F);
	xchg(&F, sock);
	char b = 'x';
	uint64_t deadline_extra = 10ull * 1000000000ull;
	if (C.warm) {
		struct opctx wx = {0};
		ssize_t rc;
		POST(&F, post_read(&F, OFF_RB2, &F.scratch[10], &wx), rc);
		if (rc) die("initiator", "warm read post", rc);
		if (!waitctx(&F, &wx, now_ns() + deadline_extra)) die("initiator", "warm read timeout", -ETIMEDOUT);
		if (C.warm >= 2) { /* also warm the AMO path (OFF_RB2+8, never inspected) */
			struct opctx ax = {0};
			F.scratch[11] = 1;
			POST(&F, post_atomic(&F, OFF_RB2 + 8, &F.scratch[11], &ax), rc);
			if (rc) die("initiator", "warm atomic post", rc);
			if (!waitctx(&F, &ax, now_ns() + deadline_extra)) die("initiator", "warm atomic timeout", -ETIMEDOUT);
		}
		if (write(sock, &b, 1) != 1) die("initiator", "warm notify", -EIO);
	}
	F.t_conn = ntasks();
	uint64_t t0;
	if (read(sock, &t0, sizeof t0) != sizeof t0) die("initiator", "GO", -EIO);
	uint64_t deadline = t0 + (uint64_t)C.win_ms * 1000000ull + deadline_extra;
	struct tres R;

	if (!strcmp(C.mode, "op")) {
		struct opctx ox = {0}, rx = {0};
		ssize_t prc, rrc = 0;
		F.scratch[0] = MAGIC;
		F.scratch[1] = ADDV;
		F.scratch[2] = 0;
		uint64_t tpost = now_ns();
		char *big = (char *)F.scratch + 8192;
		if (C.sz > 8) { memset(big, 0xAB, C.sz - 8); memcpy(big + C.sz - 8, &F.scratch[0], 8); }
		if (C.op == OP_WRITE && C.sz > 8) POST(&F, post_write_sz(&F, OFF_BIG, big, C.sz, &ox), prc);
		else if (C.op == OP_WRITE) POST(&F, post_write(&F, OFF_W, &F.scratch[0], &ox), prc);
		else if (C.op == OP_ATOMIC) POST(&F, post_atomic(&F, OFF_A, &F.scratch[1], &ox), prc);
		else POST(&F, post_fatomic(&F, OFF_A, &F.scratch[1], &F.scratch[2], &ox), prc);
		int txok = prc == 0 ? waitctx(&F, &ox, deadline) : 0;
		uint64_t trbpost = 0;
		if (C.rb && prc == 0) {
			uint64_t off = C.rb == 2 ? OFF_RB2 : (C.op == OP_WRITE ? g_woff : OFF_A);
			F.scratch[3] = 0xdeadull;
			trbpost = now_ns();
			POST(&F, post_read(&F, off, &F.scratch[3], &rx), rrc);
			if (rrc == 0) waitctx(&F, &rx, deadline);
		}
		/* order-only variant: read posted right after the op, without waiting */
		if (write(sock, &b, 1) != 1) die("initiator", "DONE", -EIO);
		if (read(sock, &R, sizeof R) != sizeof R) die("initiator", "result", -EIO);
		uint64_t tcntr = fi_cntr_read(F.txcntr);
 		printf("RESULT mode=op sz=%ld op=%s rb=%s ", C.sz, C.op == OP_WRITE ? "write" : C.op == OP_ATOMIC ? "atomic" : "fatomic",
		       C.rb == 0 ? "none" : C.rb == 1 ? "same" : "other");
		print_common(&F, &R);
		int64_t ttx = ox.done ? rel_us(ox.t_done, t0) : -1;
		int64_t tseen = C.op == OP_WRITE ? R.t_seen_w : R.t_seen_a;
		int vis = ox.done ? (C.op == OP_WRITE ? ox.peek_w == MAGIC : ox.peek_a == ADDV) : -1;
		printf("post_rc=%zd t_post_us=%" PRId64 " t_txc_us=%" PRId64 " txc_in_win=%d txc_err=%d t_seen_us=%" PRId64
		       " seen_in_win=%d vis_at_txc=%d ",
		       prc, rel_us(tpost, t0), ttx, ttx >= 0 && ttx < (int64_t)C.win_ms * 1000, ox.err, tseen,
		       C.op == OP_WRITE ? R.seen_w_in_win : R.seen_a_in_win, vis);
		if (C.rb)
			printf("rb_rc=%zd t_rbpost_us=%" PRId64 " t_rb_us=%" PRId64 " rb_in_win=%d rb_err=%d rb_vis_at_rbc=%d rb_val=%#" PRIx64 " rb_sees_op=%d ",
			       rrc, rel_us(trbpost, t0), rx.done ? rel_us(rx.t_done, t0) : -1,
			       rx.done && rel_us(rx.t_done, t0) < (int64_t)C.win_ms * 1000, rx.err,
			       rx.done ? (C.op == OP_WRITE ? rx.peek_w == MAGIC : rx.peek_a == ADDV) : -1, F.scratch[3],
			       C.rb == 1 ? (F.scratch[3] == (C.op == OP_WRITE ? MAGIC : ADDV)) : -1);
		if (C.op == OP_FATOMIC) printf("fetched=%#" PRIx64 " ", F.scratch[2]);
		printf("final_w=%#" PRIx64 " final_a=%" PRIu64 " i_txcntr=%" PRIu64 " i_ncomp=%ld i_nerr=%ld t_nerr=%ld txok=%d",
		       R.v_w_final, R.v_a_final, tcntr, F.ncomp, F.nerr, R.nerr, txok);
		if (F.nerr) printf(" i_lasterr=\"%s\"", F.lasterr);
		if (R.nerr) printf(" t_lasterr=\"%s\"", R.lasterr);
		printf("\n");
	} else if (!strcmp(C.mode, "bench")) {
		long N = C.n;
		struct opctx *xs = calloc(N + 1, sizeof *xs);
		for (int i = 0; i < 512; i++) F.scratch[i] = MAGIC;
		F.scratch[513] = 1;
		ssize_t rc;
		long posted = 0;
		long base_comp = F.ncomp;
		uint64_t ta = now_ns(), tq = 0;
		for (long i = 0; i < N; i++) {
			if (C.bop) POST(&F, post_atomic(&F, OFF_A, &F.scratch[513], &xs[i]), rc);
			else POST(&F, post_write(&F, OFF_BENCH + (i % 4096) * 8, &F.scratch[i % 512], &xs[i]), rc);
			if (rc) die("initiator", "bench post", rc);
			posted++;
			if (C.lat) { if (!waitctx(&F, &xs[i], deadline)) break; }
		}
		tq = now_ns();
		while (F.ncomp - base_comp < posted && now_ns() < deadline) drain(&F);
		int qok = F.ncomp - base_comp >= posted;
		if (C.qmode == 1) {
			struct opctx rx = {0};
			POST(&F, post_read(&F, OFF_RB2, &F.scratch[600], &rx), rc);
			waitctx(&F, &rx, deadline);
		}
		uint64_t tb = now_ns();
		if (write(sock, &b, 1) != 1) die("initiator", "DONE", -EIO);
		if (read(sock, &R, sizeof R) != sizeof R) die("initiator", "result", -EIO);
		printf("RESULT mode=bench bop=%s n=%ld lat=%d quiet=%s ", C.bop ? "atomic" : "write", N, C.lat, C.qmode ? "drain+read" : "drain");
		print_common(&F, &R);
		printf("t_start_us=%" PRId64 " post_loop_us=%.1f quiet_us=%.1f total_us=%.1f ns_per_op=%.1f qok=%d i_nerr=%ld last_landed=%d",
		       rel_us(ta, t0), (tq - ta) / 1e3, (tb - tq) / 1e3, (tb - ta) / 1e3, (double)(tb - ta) / N, qok, F.nerr,
		       R.bench_last == MAGIC);
		if (F.nerr) printf(" i_lasterr=\"%s\"", F.lasterr);
		printf("\n");
	} else if (!strcmp(C.mode, "stress")) {
		long N = C.n;
		pthread_mutex_t lk = PTHREAD_MUTEX_INITIALIZER;
		F.errlock = &lk;
		struct opctx *xs = calloc(N, sizeof *xs);
		struct pthr P = {.f = &F, .pfn = PF_CNTR, .pint = C.pint_us};
		pthread_t th;
		if (C.ipthread) pthread_create(&th, NULL, pthr_main, &P);
		F.scratch[1] = ADDV;
		for (int i = 0; i < 64; i++) F.scratch[8 + i] = MAGIC;
		long posted = 0, eagain = 0, perr = 0;
		long base = F.ncomp;
		ssize_t rc;
		uint64_t ta = now_ns();
		for (long i = 0; i < N; i++) {
			while (posted - (F.ncomp - base) >= 256) drain(&F);
			for (;;) {
				if (i & 1) rc = post_atomic(&F, OFF_A, &F.scratch[1], &xs[i]);
				else rc = post_write(&F, OFF_BENCH + (i % 4096) * 8, &F.scratch[8 + (i % 64)], &xs[i]);
				if (rc != -FI_EAGAIN) break;
				eagain++;
				drain(&F);
			}
			if (rc) { perr++; snprintf(F.lasterr, sizeof F.lasterr, "post rc=%zd(%s)", rc, fi_strerror(-rc)); continue; }
			posted++;
		}
		while (F.ncomp - base < posted && now_ns() < deadline) drain(&F);
		uint64_t tb = now_ns();
		if (C.ipthread) { __atomic_store_n(&P.stop, 1, __ATOMIC_RELEASE); pthread_join(th, NULL); }
		long notdone = 0;
		for (long i = 0; i < N; i++) if (!xs[i].done) notdone++;
		if (write(sock, &b, 1) != 1) die("initiator", "DONE", -EIO);
		if (read(sock, &R, sizeof R) != sizeof R) die("initiator", "result", -EIO);
		uint64_t tcntr = fi_cntr_read(F.txcntr), tcerr = fi_cntr_readerr(F.txcntr);
		printf("RESULT mode=stress n=%ld ipthread=%d ", N, C.ipthread);
		print_common(&F, &R);
		printf("posted=%ld completed=%ld notdone=%ld post_err=%ld eagain=%ld i_nerr=%ld i_cntr=%" PRIu64 " i_cntr_err=%" PRIu64
		       " amo_final=%" PRIu64 " amo_expect=%" PRIu64 " amo_ok=%d t_seen_a_us=%" PRId64 " elapsed_ms=%.1f i_p_iters=%ld i_p_cpu_ms=%.1f t_nerr=%ld",
		       posted, F.ncomp - base, notdone, perr, eagain, F.nerr, tcntr, tcerr, R.v_a_final, (uint64_t)(N / 2) * ADDV,
		       R.v_a_final == (uint64_t)(N / 2) * ADDV, R.t_seen_a, (tb - ta) / 1e6, P.iters, P.cpu_ns / 1e6, R.nerr);
		if (F.nerr || perr) printf(" i_lasterr=\"%s\"", F.lasterr);
		printf("\n");
	}
	fflush(stdout);
	/* teardown barrier */
	(void)write(sock, &b, 1);
	int st;
	waitpid(child, &st, 0);
	fi_close(&F.ep->fid);
}

int main(int argc, char **argv)
{
	unsetenv("FI_PROVIDER");
	parse(argc, argv);
	if (C.sz > 8) {
		if (C.sz > (1 << 20) || (C.sz & 7)) { fprintf(stderr, "sz must be a multiple of 8, <= 1 MiB\n"); return 2; }
		g_woff = OFF_BIG + C.sz - 8;
	}
	int sv[2];
	if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) { perror("socketpair"); return 1; }
	setvbuf(stdout, NULL, _IOLBF, 0);
	g_theap = mmap(NULL, HEAPSZ, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	if (g_theap == MAP_FAILED) { perror("mmap"); return 1; }
	pid_t pid = fork();
	if (pid == 0) {
		close(sv[0]);
		prctl(PR_SET_PDEATHSIG, SIGKILL); /* no orphan if timeout(1) kills the parent */
		target(sv[1]);
		_exit(0);
	}
	close(sv[1]);
	initiator(sv[0], pid);
	return 0;
}
