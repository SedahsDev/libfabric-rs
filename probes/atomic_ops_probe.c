/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Atomic ops probe — the validity matrix behind the AtomicOp /
 * FetchAtomicOp surface growth (bitwise + Min/Max members, fetch
 * FI_ATOMIC_WRITE, and the 32-bit datatypes the openshmem-rs
 * transport backend needs for 32-bit AMOs).
 *
 * Standalone (not part of the build): compile and run against the
 * libfabric this crate builds against, e.g.
 *
 *   gcc -w probes/atomic_ops_probe.c -I$FI_PREFIX/include \
 *       -L$FI_PREFIX/lib -lfabric -o /tmp/atomic_ops_probe
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/atomic_ops_probe            # all providers
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/atomic_ops_probe tcp;ofi_rxm # one provider
 *
 * Usage: probe [provider spec or "default"]
 *   The provider spec (e.g. "tcp", "tcp;ofi_rxm") is passed as the
 *   fi_getinfo fabric_attr->prov_name hint, the same selection
 *   FI_PROVIDER= performs. The endpoint is built from a
 *   FI_RMA|FI_ATOMICS caps-hinted record (the same caps-hinted
 *   route tests/rma_amo_ping.rs bootstraps with — the hintless
 *   rxm record does not advertise FI_ATOMICS).
 *
 * Cells printed per provider (one line per datatype/op pair, all
 * three validity families):
 *   atomic family (fi_atomicvalid) — every fi_op value a non-fetch
 *     atomic could take: WRITE/SUM/MIN/MAX/LOR/LAND/LXOR/BOR/BAND/
 *     BXOR plus ATOMIC_READ and the compare-only CSWAP (both
 *     expected REJECTED in this family — the cross-family pairs).
 *   fetch family (fi_fetch_atomicvalid) — the same op set: the
 *     fetching forms of WRITE/SUM/MIN/MAX/bitwise plus ATOMIC_READ;
 *     CSWAP again expected REJECTED (it belongs to compare).
 *   compare family (fi_compare_atomicvalid) — the swaps that are
 *     that family's own ops (CSWAP/CSWAP_NE/MSWAP) plus a couple of
 *     data ops (expected REJECTED there): the AtomicElem growth to
 *     32-bit types is shared by all three families, so all three are
 *     probed on all four datatypes.
 * Datatypes probed on BOTH widths: FI_INT64/FI_UINT64 (the 8-byte
 * surface this crate already wraps) AND FI_INT32/FI_UINT32 (the
 * 32-bit answer openshmem-rs needs — if 32-bit is invalid there,
 * the wrapper must NOT wrap it).
 *
 * rc is the raw return; count the max_count out-param on success
 * (only meaningful when rc == 0).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_tagged.h>
#include <rdma/fi_rma.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_errno.h>

static const char *dt_name(enum fi_datatype dt)
{
	switch (dt) {
	case FI_INT32:		return "FI_INT32 (i32)";
	case FI_UINT32:		return "FI_UINT32 (u32)";
	case FI_INT64:		return "FI_INT64 (i64)";
	case FI_UINT64:		return "FI_UINT64 (u64)";
	case FI_FLOAT:		return "FI_FLOAT";
	case FI_DOUBLE:		return "FI_DOUBLE";
	case FI_FLOAT_COMPLEX:	return "FI_FLOAT_COMPLEX";
	case FI_DOUBLE_COMPLEX:	return "FI_DOUBLE_COMPLEX";
	case FI_LONG_DOUBLE:	return "FI_LONG_DOUBLE";
	case FI_LONG_DOUBLE_COMPLEX:	return "FI_LONG_DOUBLE_COMPLEX";
	default:		return "?";
	}
}

static const char *op_name(int op)
{
	switch (op) {
	case FI_MIN:		return "FI_MIN";
	case FI_MAX:		return "FI_MAX";
	case FI_SUM:		return "FI_SUM";
	case FI_PROD:		return "FI_PROD";
	case FI_LOR:		return "FI_LOR";
	case FI_LAND:		return "FI_LAND";
	case FI_LXOR:		return "FI_LXOR";
	case FI_BOR:		return "FI_BOR";
	case FI_BAND:		return "FI_BAND";
	case FI_BXOR:		return "FI_BXOR";
	case FI_ATOMIC_READ:	return "FI_ATOMIC_READ";
	case FI_ATOMIC_WRITE:	return "FI_ATOMIC_WRITE";
	case FI_CSWAP:		return "FI_CSWAP";
	case FI_CSWAP_NE:	return "FI_CSWAP_NE";
	case FI_MSWAP:		return "FI_MSWAP";
	default:		return "?";
	}
}

static const char *rc_name(ssize_t rc)
{
	static char buf[32];
	if (rc == 0)
		return "0";
	if (rc < 0) {
		int err = (int)-rc;
		if (err > 0 && fi_strerror(err)) {
			snprintf(buf, sizeof buf, "%zd (%s)", rc, fi_strerror(err));
			return buf;
		}
	}
	snprintf(buf, sizeof buf, "%zd", rc);
	return buf;
}

static const int ops[] = {
	FI_MIN, FI_MAX, FI_SUM, FI_PROD,
	FI_LOR, FI_LAND, FI_LXOR,
	FI_BOR, FI_BAND, FI_BXOR,
	FI_ATOMIC_READ, FI_ATOMIC_WRITE,
	FI_CSWAP,
};
#define NOPS (sizeof ops / sizeof ops[0])

/* compare-family ops: the swaps (the family's own ops) plus a couple
 * of data ops (expected REJECTED there — cross-family pairs). */
static const int cops[] = {
	FI_CSWAP, FI_CSWAP_NE, FI_MSWAP,
	FI_MIN, FI_BOR,
};
#define NCOPS (sizeof cops / sizeof cops[0])

static const enum fi_datatype dts[] = {
	FI_INT32, FI_UINT32, FI_INT64, FI_UINT64,
};
#define NDTS (sizeof dts / sizeof dts[0])

static int probe_one(const char *spec)
{
	uint64_t caps = FI_RMA | FI_ATOMICS;
	struct fi_info *info = NULL, *p;
	struct fi_info *hints = fi_allocinfo();
	struct fid_fabric *fabric = NULL;
	struct fid_domain *domain = NULL;
	struct fid_av *av = NULL;
	struct fid_cq *tx = NULL, *rx = NULL;
	struct fid_ep *ep = NULL;
	int ret = 1;

	if (!hints) {
		fprintf(stderr, "fi_allocinfo failed\n");
		return 1;
	}
	hints->caps = caps;
	hints->mode = 0;
	hints->ep_attr->type = FI_EP_RDM;
	if (spec) {
		free(hints->fabric_attr->prov_name);
		hints->fabric_attr->prov_name = strdup(spec);
	}

	ssize_t rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &info);
	if (rc < 0) {
		fprintf(stderr, "fi_getinfo(%s): %s\n", spec ? spec : "default",
			fi_strerror((int)-rc));
		goto out;
	}
	if (!info) {
		fprintf(stderr, "fi_getinfo(%s): no records\n", spec ? spec : "default");
		goto out;
	}

	printf("=== provider %s (caps %#lx) ===\n",
	       info->fabric_attr->prov_name, (unsigned long)info->caps);

	if (fi_fabric(info->fabric_attr, &fabric, NULL) ||
	    fi_domain(fabric, info, &domain, NULL)) {
		fprintf(stderr, "fabric/domain open failed\n");
		goto out;
	}

	struct fi_av_attr av_attr = { .type = FI_AV_MAP };
	if (fi_av_open(domain, &av_attr, &av, NULL)) {
		fprintf(stderr, "fi_av_open failed\n");
		goto out;
	}

	struct fi_cq_attr cq_attr = { .format = FI_CQ_FORMAT_TAGGED };
	if (fi_cq_open(domain, &cq_attr, &tx, NULL) ||
	    fi_cq_open(domain, &cq_attr, &rx, NULL)) {
		fprintf(stderr, "fi_cq_open failed\n");
		goto out;
	}

	if (fi_endpoint(domain, info, &ep, NULL) ||
	    fi_ep_bind(ep, &av->fid, 0) ||
	    fi_ep_bind(ep, &tx->fid, FI_TRANSMIT) ||
	    fi_ep_bind(ep, &rx->fid, FI_RECV) ||
	    fi_enable(ep)) {
		fprintf(stderr, "endpoint lifecycle failed\n");
		goto out;
	}

	for (size_t d = 0; d < NDTS; d++) {
		printf("--- datatype %s ---\n", dt_name(dts[d]));
		for (size_t o = 0; o < NOPS; o++) {
			size_t count = 0;
			rc = fi_atomicvalid(ep, dts[d], ops[o], &count);
			printf("  atomic %-15s rc=%-14s count=%zu\n",
			       op_name(ops[o]), rc_name(rc), count);
		}
		for (size_t o = 0; o < NOPS; o++) {
			size_t count = 0;
			rc = fi_fetch_atomicvalid(ep, dts[d], ops[o], &count);
			printf("  fetch %-15s rc=%-14s count=%zu\n",
			       op_name(ops[o]), rc_name(rc), count);
		}
		for (size_t o = 0; o < NCOPS; o++) {
			size_t count = 0;
			rc = fi_compare_atomicvalid(ep, dts[d], cops[o], &count);
			printf("  cmp   %-15s rc=%-14s count=%zu\n",
			       op_name(cops[o]), rc_name(rc), count);
		}
	}
	ret = 0;
	(void)p;
out:
	if (ep)
		fi_close(&ep->fid);
	if (rx)
		fi_close(&rx->fid);
	if (tx)
		fi_close(&tx->fid);
	if (av)
		fi_close(&av->fid);
	if (domain)
		fi_close(&domain->fid);
	if (fabric)
		fi_close(&fabric->fid);
	fi_freeinfo(hints);
	if (info)
		fi_freeinfo(info);
	return ret;
}

int main(int argc, char **argv)
{
	printf("libfabric %s\n", fi_version() == FI_VERSION(1, 22)
	       ? "1.22 (FI_VERSION match)" : "UNEXPECTED VERSION");
	if (argc > 1) {
		if (strcmp(argv[1], "default") == 0)
			return probe_one(NULL);
		return probe_one(argv[1]);
	}
	/* default: the provider this crate's tests force */
	return probe_one("tcp;ofi_rxm");
}
