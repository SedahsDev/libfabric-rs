/* (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * CXI mode probe — the FI_MR_ENDPOINT / mr_mode negotiation surface
 * the wrapper grew for Slingshot portability, MEASURED on whatever
 * libfabric/host this runs against instead of assumed.
 *
 * TARGET-VERIFIED DISCLOSURE (read first): the development machine
 * (Beast) has NO Cassini NIC and NO Slingshot fabric, so it CANNOT
 * run the CXI provider at all — everything this probe prints for
 * CXI must be captured on a CXI host (cxi0 present, libfabric built
 * with --enable-cxi). The probe IS runnable on Beast against any
 * installed provider and that is how the Beast-side facts in the
 * wrapper docs were measured (tcp;ofi_rxm 1.22.0: mr_mode 0
 * hintless and under every bit-ack hint; fi_mr_bind/fi_mr_enable
 * answer -FI_ENOSYS; fi_close(mr) with the ep open returns 0).
 *
 * Standalone (not part of the build): compile and run against the
 * libfabric this crate builds against, e.g.
 *
 *   gcc -w probes/cxi_mode_probe.c -I$FI_PREFIX/include \
 *       -L$FI_PREFIX/lib -lfabric -o /tmp/cxi_mode_probe
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/cxi_mode_probe            # default: cxi
 *   LD_LIBRARY_PATH=$FI_PREFIX/lib /tmp/cxi_mode_probe 'tcp;ofi_rxm'
 *
 * What it prints per provider record (the first record the provider
 * spec matches), in order:
 *   1. libfabric runtime version (fi_version) vs the 1.22 API this
 *      crate compiles against.
 *   2. The record's identity: provider, domain, ep type, caps,
 *      threading and progress models (the negotiation inputs the
 *      wrapper surfaces), and the FULL decoded mr_mode bit set plus
 *      mr_key_size / mr_cnt — the fields the MrMode surface and the
 *      32-bit client-key portability claim rest on. mr_mode decodes
 *      in ascending bit order, the same canonical order the wrapper's
 *      MrMode Display uses, so probe output and wrapper logs diff
 *      cleanly.
 *   3. The AMO validity matrix: fi_atomicvalid / fi_fetch_atomicvalid
 *      / fi_compare_atomicvalid for FI_INT64 / FI_UINT64 /
 *      FI_INT32 / FI_UINT32 — the two widths the openshmem-rs
 *      transport backend needs — across the arithmetic and bitwise
 *      op set, per family with the family's own extras
 *      (fetch: FI_ATOMIC_READ; compare: FI_CSWAP/FI_MSWAP).
 *      On CXI hardware this is the ground truth for which AMO
 *      pairs the data-path ops may post; NOTHING here is assumed
 *      from fi_cxi(7).
 *   4. The FI_MR_ENDPOINT data path, executed live: register an MR
 *      (client key 0x5EED0001 — openshmem-rs's heap key, chosen to
 *      fit CXI's 32-bit client keys), fi_mr_bind(mr, ep, 0),
 *      fi_mr_enable(mr), fi_mr_key readback, then fi_close(mr) with
 *      the endpoint still open. Raw rcs printed for every step:
 *      on CXI the bind and enable must succeed (fi_mr(3)
 *      FI_MR_ENDPOINT: the MR is born disabled, must be bound to an
 *      endpoint prior to being enabled) and the key readback must
 *      equal the requested key (fi_cxi(7): client-specified 32-bit
 *      keys are the DEFAULT); on non-ENDPOINT providers the bind
 *      fails (measured tcp/rxm: -FI_ENOSYS) and the probe says so
 *      without treating it as an error.
 *
 * rc is the raw return; count the max_count out-param on success
 * (only meaningful when rc == 0). Exit code 0 unless the stack
 * could not be built at all.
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

/* Decode mr_mode in ascending bit order — the canonical order the
 * wrapper's MrMode Display prints (libfabric-rs/src/info.rs), so
 * output from any host diffs against wrapper logs without a table. */
static void decode_mr_mode(int m, char *buf, size_t sz)
{
    if (m == FI_MR_BASIC) {
        snprintf(buf, sz, "FI_MR_BASIC");
        return;
    }
    if (m == FI_MR_SCALABLE) {
        snprintf(buf, sz, "FI_MR_SCALABLE");
        return;
    }
    if (m == 0) {
        snprintf(buf, sz, "FI_MR_UNSPEC");
        return;
    }
    char *p = buf;
    if (m & FI_MR_LOCAL)      p += snprintf(p, sz - (p - buf), "FI_MR_LOCAL|");
    if (m & FI_MR_RAW)        p += snprintf(p, sz - (p - buf), "FI_MR_RAW|");
    if (m & FI_MR_VIRT_ADDR)  p += snprintf(p, sz - (p - buf), "FI_MR_VIRT_ADDR|");
    if (m & FI_MR_ALLOCATED)  p += snprintf(p, sz - (p - buf), "FI_MR_ALLOCATED|");
    if (m & FI_MR_PROV_KEY)   p += snprintf(p, sz - (p - buf), "FI_MR_PROV_KEY|");
    if (m & FI_MR_MMU_NOTIFY) p += snprintf(p, sz - (p - buf), "FI_MR_MMU_NOTIFY|");
    if (m & FI_MR_RMA_EVENT)  p += snprintf(p, sz - (p - buf), "FI_MR_RMA_EVENT|");
    if (m & FI_MR_ENDPOINT)   p += snprintf(p, sz - (p - buf), "FI_MR_ENDPOINT|");
    if (m & FI_MR_HMEM)       p += snprintf(p, sz - (p - buf), "FI_MR_HMEM|");
    if (m & FI_MR_COLLECTIVE) p += snprintf(p, sz - (p - buf), "FI_MR_COLLECTIVE|");
    if (p > buf && *(p - 1) == '|')
        *(p - 1) = '\0', p--;
    else
        snprintf(p, sz - (p - buf), "0x%x", m); /* all-unknown value */
    /* residual unknown bits are appended after the named ones, never
     * dropped: a value with named AND unknown bits prints both. */
    unsigned known = FI_MR_LOCAL | FI_MR_RAW | FI_MR_VIRT_ADDR |
        FI_MR_ALLOCATED | FI_MR_PROV_KEY | FI_MR_MMU_NOTIFY |
        FI_MR_RMA_EVENT | FI_MR_ENDPOINT | FI_MR_HMEM | FI_MR_COLLECTIVE;
    unsigned unk = m & ~known;
    if (unk && p > buf)
        snprintf(p, sz - (p - buf), "|0x%x", unk);
}

static const char *ep_type_name(enum fi_ep_type t)
{
    switch (t) {
    case FI_EP_UNSPEC: return "FI_EP_UNSPEC";
    case FI_EP_MSG:    return "FI_EP_MSG";
    case FI_EP_DGRAM:  return "FI_EP_DGRAM";
    case FI_EP_RDM:    return "FI_EP_RDM";
    default:           return "?";
    }
}

static const char *rc_name(ssize_t rc)
{
    static char b[32];
    if (rc == 0)
        return "OK";
    snprintf(b, sizeof b, "%zd (%s)", rc, fi_strerror((int)-rc));
    return b;
}

struct op_probe {
    enum fi_op op;
    const char *name;
};

static void amo_matrix(struct fid_ep *ep)
{
    static const enum fi_datatype dts[] = {
        FI_INT64, FI_UINT64, FI_INT32, FI_UINT32,
    };
    static const char *dt_names[] = { "i64", "u64", "i32", "u32" };
    static const enum fi_op base_ops[] = {
        FI_ATOMIC_WRITE, FI_SUM, FI_MIN, FI_MAX,
        FI_LOR, FI_LAND, FI_LXOR, FI_BOR, FI_BAND, FI_BXOR,
    };
    static const char *base_names[] = {
        "WRITE", "SUM", "MIN", "MAX",
        "LOR", "LAND", "LXOR", "BOR", "BAND", "BXOR",
    };
    static const enum fi_op fetch_extra[] = { FI_ATOMIC_READ };
    static const char *fetch_extra_names[] = { "ATOMIC_READ" };
    static const enum fi_op cmp_ops[] = { FI_CSWAP, FI_MSWAP };
    static const char *cmp_names[] = { "CSWAP", "MSWAP" };

    for (size_t d = 0; d < sizeof dts / sizeof dts[0]; d++) {
        printf("  datatype %s\n", dt_names[d]);
        for (size_t o = 0; o < sizeof base_ops / sizeof base_ops[0]; o++) {
            size_t count = 0;
            ssize_t rc = fi_atomicvalid(ep, dts[d], base_ops[o], &count);
            printf("    atomic %-11s %-24s count=%zu\n",
                   base_names[o], rc_name(rc), count);
        }
        for (size_t o = 0; o < sizeof base_ops / sizeof base_ops[0]; o++) {
            size_t count = 0;
            ssize_t rc = fi_fetch_atomicvalid(ep, dts[d], base_ops[o], &count);
            printf("    fetch  %-11s %-24s count=%zu\n",
                   base_names[o], rc_name(rc), count);
        }
        for (size_t o = 0; o < sizeof fetch_extra / sizeof fetch_extra[0]; o++) {
            size_t count = 0;
            ssize_t rc = fi_fetch_atomicvalid(ep, dts[d], fetch_extra[o], &count);
            printf("    fetch  %-11s %-24s count=%zu\n",
                   fetch_extra_names[o], rc_name(rc), count);
        }
        for (size_t o = 0; o < sizeof cmp_ops / sizeof cmp_ops[0]; o++) {
            size_t count = 0;
            ssize_t rc = fi_compare_atomicvalid(ep, dts[d], cmp_ops[o], &count);
            printf("    cmp    %-11s %-24s count=%zu\n",
                   cmp_names[o], rc_name(rc), count);
        }
    }
}

static int probe_one(const char *prov)
{
    struct fi_info *hints = fi_allocinfo(), *info = NULL;
    struct fid_fabric *fabric = NULL;
    struct fid_domain *domain = NULL;
    struct fid_av *av = NULL;
    struct fid_cq *tx = NULL, *rx = NULL;
    struct fid_ep *ep = NULL;
    struct fid_mr *mr = NULL;
    char mrmode[256];
    char buf[64];
    int ret = 1;

    if (!hints) {
        fprintf(stderr, "fi_allocinfo failed\n");
        return 1;
    }
    hints->caps = FI_MSG | FI_TAGGED | FI_RMA | FI_ATOMICS;
    if (prov)
        hints->fabric_attr->prov_name = strdup(prov);

    int rc = fi_getinfo(FI_VERSION(1, 22), NULL, NULL, 0, hints, &info);
    if (rc < 0) {
        printf("fi_getinfo(prov=%s) rc=%d (%s)\n",
               prov ? prov : "(any)", rc, fi_strerror(-rc));
        goto out;
    }

    decode_mr_mode(info->domain_attr->mr_mode, mrmode, sizeof mrmode);
    printf("provider       : %s\n", info->fabric_attr->prov_name);
    printf("domain         : %s\n", info->domain_attr->name);
    printf("ep type        : %s\n", ep_type_name(info->ep_attr->type));
    printf("caps           : 0x%llx\n", (unsigned long long)info->caps);
    printf("threading      : %d\n", (int)info->domain_attr->threading);
    printf("progress       : data=%d control=%d\n",
           (int)info->domain_attr->data_progress,
           (int)info->domain_attr->control_progress);
    printf("mr_mode        : 0x%x [%s]\n",
           info->domain_attr->mr_mode, mrmode);
    printf("mr_key_size    : %zu\n", info->domain_attr->mr_key_size);
    printf("mr_cnt         : %zu\n", info->domain_attr->mr_cnt);
    printf("FI_MR_ENDPOINT : %s\n",
           info->domain_attr->mr_mode & FI_MR_ENDPOINT
               ? "REQUIRED (bind MR to ep, then fi_mr_enable)"
               : "not required");

    /* Build the stack the endpoint-MR data path needs. */
    if (fi_fabric(info->fabric_attr, &fabric, NULL)) {
        printf("fi_fabric failed\n");
        goto out;
    }
    if (fi_domain(fabric, info, &domain, NULL)) {
        printf("fi_domain failed\n");
        goto out;
    }
    struct fi_av_attr av_attr = { 0 };
    if (fi_av_open(domain, &av_attr, &av, NULL)) {
        printf("fi_av_open failed\n");
        goto out;
    }
    struct fi_cq_attr cq_attr = { .format = FI_CQ_FORMAT_TAGGED };
    if (fi_cq_open(domain, &cq_attr, &tx, NULL) ||
        fi_cq_open(domain, &cq_attr, &rx, NULL)) {
        printf("fi_cq_open failed\n");
        goto out;
    }
    if (fi_endpoint(domain, info, &ep, NULL)) {
        printf("fi_endpoint failed\n");
        goto out;
    }
    fi_ep_bind(ep, &av->fid, 0);
    fi_ep_bind(ep, &tx->fid, FI_TRANSMIT);
    fi_ep_bind(ep, &rx->fid, FI_RECV);
    rc = fi_enable(ep);
    printf("endpoint enable: %s\n", rc_name(rc));

    printf("AMO validity matrix (fi_atomicvalid / fi_fetch_atomicvalid / fi_compare_atomicvalid):\n");
    amo_matrix(ep);

    /* The FI_MR_ENDPOINT data path, executed live (fi_mr(3):
     * bind to an endpoint, then enable). The requested key is
     * openshmem-rs's heap key — inside 32 bits on purpose (fi_cxi(7):
     * client-specified 32-bit MR keys are the default). */
    rc = fi_mr_reg(domain, buf, sizeof buf,
                   FI_REMOTE_READ | FI_REMOTE_WRITE | FI_READ, 0,
                   0x5EED0001ULL, 0, &mr, NULL);
    printf("fi_mr_reg      : %s\n", rc_name(rc));
    if (mr) {
        rc = fi_mr_bind(mr, &ep->fid, 0);
        printf("fi_mr_bind(ep) : %s\n", rc_name(rc));
        if (rc == 0) {
            rc = fi_mr_enable(mr);
            printf("fi_mr_enable   : %s\n", rc_name(rc));
        }
        printf("fi_mr_key      : 0x%lx (requested 0x5eed0001)\n",
               (unsigned long)fi_mr_key(mr));
        rc = fi_close(&mr->fid);
        mr = NULL;
        printf("fi_close(mr)   : %s (endpoint still open — the "
               "wrapper's borrow-checked drop order)\n", rc_name(rc));
    }

    ret = 0;
out:
    if (mr)
        fi_close(&mr->fid);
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
    fi_freeinfo(info);
    fi_freeinfo(hints);
    return ret;
}

int main(int argc, char **argv)
{
    printf("libfabric      : %s\n",
           fi_version() == FI_VERSION(1, 22)
               ? "1.22 (FI_VERSION match)"
               : "UNEXPECTED VERSION");
    /* Default: cxi — this probe's reason to exist is a CXI host.
     * On a machine without Cassini pass the provider explicitly
     * (Beast: `tcp;ofi_rxm`). */
    const char *prov = argc > 1 ? argv[1] : "cxi";
    printf("probing        : %s\n\n", prov);
    return probe_one(prov);
}
