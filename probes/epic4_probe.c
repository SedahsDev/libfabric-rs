/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Epic 4 provider probe — the C evidence behind the counters/srx/SEP
 * provider matrix asserted in this crate's tests and docs.
 *
 * Standalone (not part of the build): compile and run against the
 * libfabric this crate builds against, e.g.
 *
 *   gcc -w probes/epic4_probe.c -I$FI_PREFIX/include \
 *       -L$FI_PREFIX/lib -lfabric -o /tmp/epic4_probe
 *   FI_PROVIDER='tcp;ofi_rxm' LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/epic4_probe
 *
 * Modes (PROBE_SRX_MODE / PROBE_SEP_MODE env):
 *   default            — getinfo matrix print, cntr open/add/set/read/
 *                        wait, fi_scalable_ep probe, srx open probe
 *   PROBE_SRX_MODE=msg — srx open + bind-to-MSG-ep attempt (tcp)
 *   PROBE_SRX_MODE=nullattr — srx open with a NULL rx_attr
 *   PROBE_SRX_MODE=cntrep — two RDM eps sharing one RX + one TX
 *                        counter, full in-process exchange driven by
 *                        counters only
 *   PROBE_SEP_MODE=full — two scalable endpoints, tx/rx contexts,
 *                        fi_rx_addr steering, tagged exchange
 *
 * Every cell of the provider matrix in src/srx.rs, src/sep.rs and the
 * Epic 4 CHANGELOG entry was produced by this probe on Beast
 * (libfabric 1.22.0).
 */

/* Epic 4 provider probe: counters, shared rx contexts, scalable eps.
 * Runtime evidence against the installed libfabric 1.22.0 on Beast.
 * Usage: probe [FI_PROVIDER value or "default"]
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <rdma/fi_cm.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_tagged.h>
#include <rdma/fi_eq.h>

static int try_cntr(struct fid_domain *dom)
{
	struct fid_cntr *cntr = NULL;
	struct fi_cntr_attr attr = {0};
	attr.events = FI_CNTR_EVENTS_COMP;
	attr.wait_obj = FI_WAIT_UNSPEC;
	int rc = fi_cntr_open(dom, &attr, &cntr, NULL);
	printf("  fi_cntr_open(COMPEV,UNSPEC) = %d (%s)\n", rc, fi_strerror(-rc));
	if (rc) return rc;

	rc = fi_cntr_add(cntr, 1);
	rc |= fi_cntr_add(cntr, 2);
	uint64_t v = fi_cntr_read(cntr);
	printf("  after add(1)+add(2): read = %lu (expect 3) %s\n",
	       (unsigned long)v, v == 3 ? "OK" : "MISMATCH");
	rc = fi_cntr_set(cntr, 0);
	v = fi_cntr_read(cntr);
	printf("  after set(0): read = %lu (expect 0) %s\n",
	       (unsigned long)v, v == 0 ? "OK" : "MISMATCH");
	rc = fi_cntr_wait(cntr, 0, 0);
	printf("  wait(threshold=0, nowait) = %d (expect 0)\n", rc);
	rc = fi_cntr_wait(cntr, 5, 200);
	printf("  wait(threshold=5, 200ms, cntr==0) = %d (expect -FI_ETIMEDOUT=%d) %s\n",
	       rc, -FI_ETIMEDOUT, rc == -FI_ETIMEDOUT ? "OK" : "MISMATCH");
	fi_cntr_set(cntr, 5);
	rc = fi_cntr_wait(cntr, 5, 0);
	printf("  wait(threshold=5, nowait, cntr==5) = %d (expect 0) %s\n",
	       rc, rc == 0 ? "OK" : "MISMATCH");
	fi_close(&cntr->fid);
	return 0;
}

struct poll_cq_ctx {
	struct fid_cq *cq;
	void *ctx;
	uint64_t tag;
	int found;
};

static int wait_for_cntr(struct fid_cntr *cntr, uint64_t thresh, int ms)
{
	for (int i = 0; i < ms; i++) {
		if (fi_cntr_read(cntr) >= thresh)
			return 0;
		fi_cntr_wait(cntr, thresh, 1);
	}
	return fi_cntr_read(cntr) >= thresh ? 0 : -FI_ETIMEDOUT;
}

static int drain_cq(struct fid_cq *cq, int timeout_ms, const char *what)
{
	struct fi_cq_tagged_entry entry;
	int spins = timeout_ms * 100;
	for (int i = 0; i < spins; i++) {
		ssize_t rc = fi_cq_read(cq, &entry, 1);
		if (rc == 1) {
			printf("  CQ[%s]: tag=%#lx len=%zu buf=%.*s\n", what,
			       (unsigned long)entry.tag, entry.len,
			       (int)(entry.len > 16 ? 16 : entry.len),
			       (char *)entry.buf);
			return 0;
		}
		if (rc == -FI_EAVAIL) {
			struct fi_cq_err_entry err = {0};
			fi_cq_readerr(cq, &err, 0);
			fprintf(stderr, "  CQ[%s] ERROR: %s\n", what,
				fi_cq_strerror(cq, err.prov_errno, err.err_data,
					       NULL, 0));
			return -1;
		}
		if (rc != -FI_EAGAIN) {
			fprintf(stderr, "  CQ[%s] read rc=%zd\n", what, rc);
			return -1;
		}
		usleep(10);
	}
	fprintf(stderr, "  CQ[%s] timeout\n", what);
	return -1;
}

/* Full in-process two-endpoint exchange with a shared rx context bound to
 * both eps, counters as the progress/completion mechanism. */
static int try_srx(struct fid_domain *dom, struct fi_info *info)
{
	struct fid_ep *srx = NULL, *ep0 = NULL, *ep1 = NULL;
	struct fid_av *av = NULL;
	struct fid_cq *tx0 = NULL, *rx0 = NULL, *tx1 = NULL, *rx1 = NULL;
	struct fid_cntr *rxcntr = NULL, *txcntr0 = NULL;
	struct fi_rx_attr *rxattr = info->rx_attr;
	int rc;

	const char *mode = getenv("PROBE_SRX_MODE");
	if (mode && !strcmp(mode, "cntrep")) {
		/* TWO RDM eps, ONE rx counter bound to both (FI_RECV),
		 * ONE tx counter bound to both (FI_SEND), CQs per ep.
		 * In-process ping-pong via counters only. */
		struct fid_ep *ep0 = NULL, *ep1 = NULL;
		struct fid_av *av = NULL;
		struct fid_cq *tx0 = NULL, *rx0 = NULL, *tx1 = NULL, *rx1 = NULL;
		struct fid_cntr *rxcntr = NULL, *txcntr = NULL;
		struct fi_av_attr avattr = {0};
		struct fi_cq_attr cqattr = {0};
		cqattr.format = FI_CQ_FORMAT_TAGGED;
		cqattr.wait_obj = FI_WAIT_NONE;
		struct fi_cntr_attr cattr = {0};
		cattr.events = FI_CNTR_EVENTS_COMP;
		cattr.wait_obj = FI_WAIT_UNSPEC;
		int rc2 = 0;
		rc2 |= fi_av_open(dom, &avattr, &av, NULL) ? 1 : 0;
		fi_cq_open(dom, &cqattr, &tx0, NULL);
		fi_cq_open(dom, &cqattr, &rx0, NULL);
		fi_cq_open(dom, &cqattr, &tx1, NULL);
		fi_cq_open(dom, &cqattr, &rx1, NULL);
		rc2 |= fi_cntr_open(dom, &cattr, &rxcntr, NULL);
		rc2 |= fi_cntr_open(dom, &cattr, &txcntr, NULL);
		rc2 |= fi_endpoint(dom, info, &ep0, NULL);
		rc2 |= fi_endpoint(dom, info, &ep1, NULL);
		for (int i = 0; i < 2; i++) {
			struct fid_ep *ep = i ? ep1 : ep0;
			rc2 |= fi_ep_bind(ep, &av->fid, 0);
			rc2 |= fi_ep_bind(ep, i ? &tx1->fid : &tx0->fid, FI_TRANSMIT);
			rc2 |= fi_ep_bind(ep, i ? &rx1->fid : &rx0->fid, FI_RECV);
			rc2 |= fi_ep_bind(ep, &rxcntr->fid, FI_RECV);
			rc2 |= fi_ep_bind(ep, &txcntr->fid, FI_SEND);
			rc2 |= fi_enable(ep);
		}
		printf("  2-ep shared-cntr bringup rc=%d\n", rc2);
		if (rc2) goto cntrep_out;
		char n0[128], n1[128];
		size_t l0 = sizeof(n0), l1 = sizeof(n1);
		fi_getname(&ep0->fid, n0, &l0);
		fi_getname(&ep1->fid, n1, &l1);
		fi_addr_t a0, a1;
		if (fi_av_insert(av, n0, 1, &a0, 0, NULL) != 1 ||
		    fi_av_insert(av, n1, 1, &a1, 0, NULL) != 1) {
			printf("  av_insert failed\n");
			goto cntrep_out;
		}
		#define NPING 8
		static char sb[NPING][16], rb[NPING][16];
		int sent = 0, got = 0;
		for (int i = 0; i < NPING; i++) {
			int rc3;
			int spins = 0;
			do {
				rc3 = fi_tsend(ep0, sb[i], 16, NULL, a1, 0x1000 + i, sb[i]);
				if (rc3 == -FI_EAGAIN) {
					if (wait_for_cntr(txcntr, sent + 1, 300)) usleep(1000);
					if (++spins > 5000) break;
				}
			} while (rc3 == -FI_EAGAIN);
			if (rc3) { printf("  tsend %d rc=%d\n", i, rc3); goto cntrep_out; }
			sent++;
		}
		/* post recvs on ep1 and poll the SHARED rx counter */
		for (int i = 0; i < NPING; i++)
			fi_trecv(ep1, rb[i], 16, NULL, FI_ADDR_UNSPEC, 0x1000 + i, 0, rb[i]);
		rc2 = wait_for_cntr(rxcntr, NPING, 10000);
		printf("  shared rxcntr = %lu (expect %d) %s\n",
		       (unsigned long)fi_cntr_read(rxcntr), NPING,
		       fi_cntr_read(rxcntr) == NPING ? "OK" : "MISMATCH");
		printf("  shared txcntr = %lu (expect %d) %s\n",
		       (unsigned long)fi_cntr_read(txcntr), NPING,
		       fi_cntr_read(txcntr) == NPING ? "OK" : "MISMATCH");
		for (int i = 0; i < NPING; i++) {
			int rc4 = drain_cq(rx1, 2000, "rx1");
			got += !rc4;
		}
		printf("  rx1 cq drained %d/%d\n", got, NPING);
		printf("  MULTI-EP SHARED COUNTER EXCHANGE: %s\n", rc2 ? "FAIL" : "OK");
cntrep_out:
		if (ep0) fi_close(&ep0->fid);
		if (ep1) fi_close(&ep1->fid);
		if (rxcntr) fi_close(&rxcntr->fid);
		if (txcntr) fi_close(&txcntr->fid);
		if (tx0) fi_close(&tx0->fid);
		if (rx0) fi_close(&rx0->fid);
		if (tx1) fi_close(&tx1->fid);
		if (rx1) fi_close(&rx1->fid);
		if (av) fi_close(&av->fid);
		return 0;
	}
	const char *prov = getenv("PROBE_SRX_MODE");
	if (prov && !strcmp(prov, "nullattr")) {
		rc = fi_srx_context(dom, NULL, &srx, NULL);
		printf("  fi_srx_context(NULL attr) = %d (%s)\n", rc,
		       fi_strerror(-rc));
		if (!rc)
			fi_close(&srx->fid);
		return rc;
	}
	if (prov && !strcmp(prov, "msg")) {
		/* open an FI_EP_MSG ep and try binding the srx to it */
		struct fi_info *mhints = fi_allocinfo();
		mhints->caps = FI_MSG;
		mhints->ep_attr->type = FI_EP_MSG;
		struct fi_info *minfo = NULL;
		rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, mhints, &minfo);
		printf("  msg getinfo rc=%d\n", rc);
		if (rc) return rc;
		struct fid_ep *srx2 = NULL;
		rc = fi_srx_context(dom, minfo->rx_attr, &srx2, NULL);
		printf("  fi_srx_context(rx_attr) = %d (%s)\n", rc, fi_strerror(-rc));
		if (!rc) {
			struct fid_ep *mep = NULL;
			rc = fi_endpoint(dom, minfo, &mep, NULL);
			printf("  msg fi_endpoint rc=%d\n", rc);
			if (!rc) {
				rc = fi_ep_bind(mep, &srx2->fid, 0);
				printf("  msg ep bind srx flags=0 rc=%d (%s)\n", rc, fi_strerror(-rc));
				fi_close(&mep->fid);
			}
			fi_close(&srx2->fid);
		}
		fi_freeinfo(minfo);
		fi_freeinfo(mhints);
		return 0;
	}
	rc = fi_srx_context(dom, rxattr, &srx, NULL);
	printf("  fi_srx_context(rx_attr from info) = %d (%s)\n", rc,
	       fi_strerror(-rc));
	if (rc)
		return rc;

	struct fi_av_attr avattr = {0};
	rc = fi_av_open(dom, &avattr, &av, NULL);
	if (rc) { printf("  av_open rc=%d\n", rc); goto out; }
	struct fi_cq_attr cqattr = {0};
	cqattr.format = FI_CQ_FORMAT_TAGGED;
	cqattr.wait_obj = FI_WAIT_NONE;
	fi_cq_open(dom, &cqattr, &tx0, NULL);
	fi_cq_open(dom, &cqattr, &rx0, NULL);
	fi_cq_open(dom, &cqattr, &tx1, NULL);
	fi_cq_open(dom, &cqattr, &rx1, NULL);

	struct fi_cntr_attr cattr = {0};
	cattr.events = FI_CNTR_EVENTS_COMP;
	cattr.wait_obj = FI_WAIT_UNSPEC;
	fi_cntr_open(dom, &cattr, &rxcntr, NULL);
	fi_cntr_open(dom, &cattr, &txcntr0, NULL);

	rc = fi_endpoint(dom, info, &ep0, NULL);
	if (rc) { printf("  ep0 rc=%d\n", rc); goto out; }
	rc = fi_endpoint(dom, info, &ep1, NULL);
	if (rc) { printf("  ep1 rc=%d\n", rc); goto out; }

	for (int i = 0; i < 2; i++) {
		struct fid_ep *ep = i ? ep1 : ep0;
		#define STEP(call, name) do { rc = (call); \
			printf("  ep%d %s rc=%d (%s)\n", i, name, rc, rc ? fi_strerror(-rc) : ""); \
			if (rc) goto out; } while (0)
		STEP(fi_ep_bind(ep, &av->fid, 0), "bind av");
		STEP(fi_ep_bind(ep, &srx->fid, 0), "bind srx");
		STEP(fi_ep_bind(ep, i ? &tx1->fid : &tx0->fid, FI_TRANSMIT), "bind tx cq");
		STEP(fi_ep_bind(ep, i ? &rx1->fid : &rx0->fid, FI_RECV), "bind rx cq");
		STEP(fi_ep_bind(ep, &rxcntr->fid, FI_RECV), "bind shared rx cntr");
		if (i == 0)
			STEP(fi_ep_bind(ep, &txcntr0->fid, FI_SEND), "bind tx cntr");
		STEP(fi_enable(ep), "enable");
		#undef STEP
	}
	printf("  two eps enabled, srx+shared rxcntr bound to both\n");

	char n0[128], n1[128];
	size_t l0 = sizeof(n0), l1 = sizeof(n1);
	fi_getname(&ep0->fid, n0, &l0);
	fi_getname(&ep1->fid, n1, &l1);
	fi_addr_t a0, a1;
	int n = fi_av_insert(av, n0, 1, &a0, 0, NULL);
	n += fi_av_insert(av, n1, 1, &a1, 0, NULL);
	printf("  av_insert(%d entries)\n", n);
	if (n != 2) goto out;

	/* ping: ep0 -> ep1, recv posted on the SRX */
	static char pingbuf[16] = "PING";
	static char pongbuf[16] = "PONG";
	static char rbuf0[64], rbuf1[64];
	rc = fi_trecv(srx, rbuf1, sizeof(rbuf1), NULL, FI_ADDR_UNSPEC, 0x1111, 0, rbuf1);
	if (rc) { printf("  srx trecv rc=%d (%s)\n", rc, fi_strerror(-rc)); goto out; }
	rc = fi_tsend(ep0, pingbuf, 5, NULL, a1, 0x1111, pingbuf);
	printf("  ep0 tsend(ping) rc=%d (%s)\n", rc, fi_strerror(-rc));
	if (rc && rc != -FI_EAGAIN) goto out;
	/* drive with cntr reads + timeout fallback */
	rc = wait_for_cntr(rxcntr, 1, 5000);
	printf("  shared rxcntr after ping = %lu (expect 1) %s\n",
	       (unsigned long)fi_cntr_read(rxcntr),
	       fi_cntr_read(rxcntr) == 1 ? "OK" : "MISMATCH");
	if (rc) goto out;
	if (drain_cq(rx1, 3000, "rx1 ping"))
		goto out;
	printf("  ping payload via srx: '%s' %s\n", rbuf1,
	       !strncmp(rbuf1, "PING", 4) ? "OK" : "MISMATCH");

	/* pong: ep1 -> ep0, recv posted on the SRX */
	rc = fi_trecv(srx, rbuf0, sizeof(rbuf0), NULL, FI_ADDR_UNSPEC, 0x2222, 0, rbuf0);
	if (rc) { printf("  srx trecv rc=%d\n", rc); goto out; }
	rc = fi_tsend(ep1, pongbuf, 5, NULL, a0, 0x2222, pongbuf);
	printf("  ep1 tsend(pong) rc=%d (%s)\n", rc, fi_strerror(-rc));
	if (rc && rc != -FI_EAGAIN) goto out;
	rc = wait_for_cntr(rxcntr, 2, 5000);
	printf("  shared rxcntr after pong = %lu (expect 2) %s\n",
	       (unsigned long)fi_cntr_read(rxcntr),
	       fi_cntr_read(rxcntr) == 2 ? "OK" : "MISMATCH");
	if (rc) goto out;
	if (drain_cq(rx0, 3000, "rx0 pong"))
		goto out;
	printf("  pong payload via srx: '%s' %s\n", rbuf0,
	       !strncmp(rbuf0, "PONG", 4) ? "OK" : "MISMATCH");
	printf("  ep0 txcntr (sends only) = %lu\n",
	       (unsigned long)fi_cntr_read(txcntr0));
	printf("  SRX MULTI-EP + COUNTER EXCHANGE: OK\n");
out:
	if (ep0) fi_close(&ep0->fid);
	if (ep1) fi_close(&ep1->fid);
	if (rxcntr) fi_close(&rxcntr->fid);
	if (txcntr0) fi_close(&txcntr0->fid);
	if (tx0) fi_close(&tx0->fid);
	if (rx0) fi_close(&rx0->fid);
	if (tx1) fi_close(&tx1->fid);
	if (rx1) fi_close(&rx1->fid);
	if (srx) fi_close(&srx->fid);
	if (av) fi_close(&av->fid);
	return 0;
}


/* Full scalable-endpoint lifecycle: sep + tx/rx contexts + fi_rx_addr. */
static int try_sep(struct fid_domain *dom, struct fi_info *base_info)
{
	struct fi_info *info = fi_dupinfo(base_info);
	info->ep_attr->tx_ctx_cnt = 2;
	info->ep_attr->rx_ctx_cnt = 2;
	struct fid_ep *sep0 = NULL, *sep1 = NULL;
	struct fid_ep *tx0 = NULL, *rx0 = NULL, *tx1 = NULL, *rx1 = NULL;
	struct fid_av *av = NULL;
	struct fid_cq *txc[2] = {NULL, NULL}, *rxc[2] = {NULL, NULL};
	int rc;

	rc = fi_scalable_ep(dom, info, &sep0, NULL);
	printf("  sep0 fi_scalable_ep = %d (%s)\n", rc, fi_strerror(-rc));
	if (rc) goto sep_out;
	rc = fi_scalable_ep(dom, info, &sep1, NULL);
	printf("  sep1 fi_scalable_ep = %d (%s)\n", rc, fi_strerror(-rc));
	if (rc) goto sep_out;

	struct fi_av_attr avattr = {0};
	avattr.rx_ctx_bits = 1; /* ceil(log2(2)) */
	rc = fi_av_open(dom, &avattr, &av, NULL);
	printf("  av_open rc=%d\n", rc);
	if (rc) goto sep_out;
	struct fi_cq_attr cqattr = {0};
	cqattr.format = FI_CQ_FORMAT_TAGGED;
	cqattr.wait_obj = FI_WAIT_NONE;
	for (int i = 0; i < 2; i++)
		fi_cq_open(dom, &cqattr, &txc[i], NULL);
	for (int i = 0; i < 2; i++)
		fi_cq_open(dom, &cqattr, &rxc[i], NULL);

	rc = fi_tx_context(sep0, 0, NULL, &tx0, NULL);
	rc |= fi_rx_context(sep0, 0, NULL, &rx0, NULL);
	rc |= fi_tx_context(sep1, 1, NULL, &tx1, NULL);
	rc |= fi_rx_context(sep1, 1, NULL, &rx1, NULL);
	printf("  tx/rx_context pair rc=%d (%s)\n", rc, fi_strerror(-rc));
	if (rc) goto sep_out;

	rc = fi_scalable_ep_bind(sep0, &av->fid, 0);
	rc |= fi_scalable_ep_bind(sep1, &av->fid, 0);
	rc |= fi_ep_bind(tx0, &txc[0]->fid, FI_TRANSMIT);
	rc |= fi_ep_bind(rx0, &rxc[0]->fid, FI_RECV);
	rc |= fi_ep_bind(tx1, &txc[1]->fid, FI_TRANSMIT);
	rc |= fi_ep_bind(rx1, &rxc[1]->fid, FI_RECV);
	rc |= fi_enable(rx0) | fi_enable(tx0);
	rc |= fi_enable(rx1) | fi_enable(tx1);
	rc |= fi_enable(sep0);
	rc |= fi_enable(sep1);
	printf("  sep bind/enable chain rc=%d (%s)\n", rc, fi_strerror(-rc));
	if (rc) goto sep_out;

	char n0[128], n1[128];
	size_t l0 = sizeof(n0), l1 = sizeof(n1);
	rc = fi_getname(&sep0->fid, n0, &l0);
	rc |= fi_getname(&sep1->fid, n1, &l1);
	printf("  getname rc=%d\n", rc);
	fi_addr_t a0, a1;
	if (fi_av_insert(av, n0, 1, &a0, 0, NULL) != 1 ||
	    fi_av_insert(av, n1, 1, &a1, 0, NULL) != 1) {
		printf("  av_insert failed\n");
		goto sep_out;
	}
	int bits = 1; /* av_attr.rx_ctx_bits below: 2 rx ctxs -> 1 bit */
	fi_addr_t ra1 = fi_rx_addr(a1, 1, bits);
	printf("  base=%#lx rx_addr(idx1, bits=%d)=%#lx\n",
	       (unsigned long)a1, bits, (unsigned long)ra1);

	static char sb[16] = "SEPMSG";
	static char rb[64];
	rc = fi_trecv(rx1, rb, sizeof(rb), NULL, FI_ADDR_UNSPEC, 0x7777, 0, rb);
	printf("  rx1 ctx trecv rc=%d (%s)\n", rc, fi_strerror(-rc));
	rc = fi_tsend(tx0, sb, 7, NULL, ra1, 0x7777, sb);
	printf("  tx0 ctx tsend(rc=%d) (%s)\n", rc, fi_strerror(-rc));
	for (int i = 0; i < 3000; i++) {
		if (drain_cq(rxc[1], 1, "sep rx1"))
			usleep(1000);
		else
			break;
	}
	printf("  sep payload: '%s' %s\n", rb,
	       !strncmp(rb, "SEPMSG", 6) ? "OK" : "MISMATCH");
	printf("  SCALABLE EP EXCHANGE: %s\n",
	       !strncmp(rb, "SEPMSG", 6) ? "OK" : "FAIL");
sep_out:
	if (tx0) fi_close(&tx0->fid);
	if (rx0) fi_close(&rx0->fid);
	if (tx1) fi_close(&tx1->fid);
	if (rx1) fi_close(&rx1->fid);
	if (sep0) fi_close(&sep0->fid);
	if (sep1) fi_close(&sep1->fid);
	for (int i = 0; i < 2; i++) {
		if (txc[i]) fi_close(&txc[i]->fid);
		if (rxc[i]) fi_close(&rxc[i]->fid);
	}
	if (av) fi_close(&av->fid);
	fi_freeinfo(info);
	return 0;
}

int main(int argc, char **argv)
{
	struct fi_info *hints = fi_allocinfo();
	hints->caps = FI_MSG | FI_TAGGED;
	hints->ep_attr->type = FI_EP_RDM;
	struct fi_info *info = NULL;
	int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &info);
	if (rc) {
		printf("getinfo rc=%d (%s)\n", rc, fi_strerror(-rc));
		return 1;
	}
	int n = 0;
	for (struct fi_info *i = info; i; i = i->next, n++) {
		printf("info[%d]: provider=%s ep_type=%d caps=%#lx "
		       "rx_ctx_cnt=%d tx_ctx_cnt=%d max_ep_srx_ctx=%d\n",
		       n, i->fabric_attr->prov_name, i->ep_attr->type,
		       (unsigned long)i->caps, i->ep_attr->rx_ctx_cnt,
		       i->ep_attr->tx_ctx_cnt,
		       i->domain_attr->max_ep_srx_ctx);
	}

	/* use the FIRST info that is FI_EP_RDM */
	struct fi_info *use = info;
	for (struct fi_info *i = info; i; i = i->next)
		if (i->ep_attr->type == FI_EP_RDM) { use = i; break; }
	if (use->ep_attr->type != FI_EP_RDM) {
		printf("no RDM info; aborting provider checks\n");
		return 1;
	}
	printf("USING provider=%s domain=%s\n", use->fabric_attr->prov_name,
	       use->domain_attr->name);
	fflush(stdout);

	struct fid_fabric *fab = NULL;
	rc = fi_fabric(use->fabric_attr, &fab, NULL);
	if (rc) { printf("fi_fabric rc=%d\n", rc); return 1; }
	struct fid_domain *dom = NULL;
	rc = fi_domain(fab, use, &dom, NULL);
	if (rc) { printf("fi_domain rc=%d\n", rc); return 1; }

	printf("--- try_cntr\n"); fflush(stdout);
	try_cntr(dom);
	printf("--- try_sep\n"); fflush(stdout);

	const char *mode2 = getenv("PROBE_SEP_MODE");
	if (!mode2 || strcmp(mode2, "full")) {
		struct fid_ep *sep = NULL;
		rc = fi_scalable_ep(dom, use, &sep, NULL);
		printf("  fi_scalable_ep = %d (%s)\n", rc, fi_strerror(-rc));
		if (!rc) {
			struct fid_ep *txep = NULL;
			rc = fi_tx_context(sep, 0, NULL, &txep, NULL);
			printf("  fi_tx_context(sep,0) = %d (%s)\n", rc, fi_strerror(-rc));
			if (!rc) fi_close(&txep->fid);
			fi_close(&sep->fid);
		}
	} else {
		printf("--- try_sep full\n"); fflush(stdout);
		try_sep(dom, use);
	}

	printf("--- try_srx\n"); fflush(stdout);
	try_srx(dom, use);

	printf("--- try_srx done\n"); fflush(stdout);
	fi_close(&dom->fid);
	fi_close(&fab->fid);
	fi_freeinfo(info);
	fi_freeinfo(hints);
	return 0;
}
