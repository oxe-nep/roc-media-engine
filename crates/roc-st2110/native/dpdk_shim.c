// Thin C layer over DPDK for roc-st2110. Rust treats mbufs and flows as
// opaque pointers. Every function that can fail writes a message to `err`.

#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <rte_eal.h>
#include <rte_errno.h>
#include <rte_ethdev.h>
#include <rte_flow.h>
#include <rte_lcore.h>
#include <rte_mbuf.h>
#include <rte_mempool.h>

static void set_err(char *err, size_t errlen, const char *what, const struct rte_flow_error *fe, int rc)
{
    if (!err || !errlen)
        return;
    if (fe && fe->message)
        snprintf(err, errlen, "%s: %s (flow error type %d)", what, fe->message, (int)fe->type);
    else
        snprintf(err, errlen, "%s: %s (%d)", what, rte_strerror(rc < 0 ? -rc : rc), rc);
}

int roc_dpdk_eal_init(int argc, char **argv)
{
    int r = rte_eal_init(argc, argv);
    return r < 0 ? -rte_errno : r;
}

// Resolve a PCI address ("0000:8b:00.0") to an ethdev port id.
int roc_dpdk_port_by_pci(const char *pci, uint16_t *port_out)
{
    uint16_t pid;
    if (rte_eth_dev_get_port_by_name(pci, &pid) == 0) {
        *port_out = pid;
        return 0;
    }
    RTE_ETH_FOREACH_DEV(pid)
    {
        struct rte_eth_dev_info info;
        if (rte_eth_dev_info_get(pid, &info) != 0 || !info.device)
            continue;
        const char *name = rte_dev_name(info.device);
        if (name && strcmp(name, pci) == 0) {
            *port_out = pid;
            return 0;
        }
    }
    return -ENODEV;
}

// Isolated mode (only our flow rules reach DPDK; the kernel keeps the rest),
// nb_rxq RX queues sharing one mempool, one TX queue, start.
int roc_dpdk_port_start(uint16_t port, uint16_t nb_rxq, uint16_t nb_desc, uint32_t nb_mbufs,
                        char *err, size_t errlen)
{
    struct rte_flow_error fe;
    memset(&fe, 0, sizeof fe);
    int rc = rte_flow_isolate(port, 1, &fe);
    if (rc != 0) {
        set_err(err, errlen, "rte_flow_isolate", &fe, rc);
        return rc < 0 ? rc : -rc;
    }

    struct rte_eth_conf conf;
    memset(&conf, 0, sizeof conf);
    rc = rte_eth_dev_configure(port, nb_rxq, 1, &conf);
    if (rc != 0) {
        set_err(err, errlen, "rte_eth_dev_configure", NULL, rc);
        return rc;
    }

    int socket = rte_eth_dev_socket_id(port);
    char name[RTE_MEMPOOL_NAMESIZE];
    snprintf(name, sizeof name, "roc_rx_p%u", port);
    struct rte_mempool *mp = rte_pktmbuf_pool_create(name, nb_mbufs, 512, 0,
                                                     RTE_MBUF_DEFAULT_BUF_SIZE, socket);
    if (!mp) {
        set_err(err, errlen, "rte_pktmbuf_pool_create", NULL, rte_errno);
        return -rte_errno;
    }

    for (uint16_t q = 0; q < nb_rxq; q++) {
        rc = rte_eth_rx_queue_setup(port, q, nb_desc, socket, NULL, mp);
        if (rc != 0) {
            set_err(err, errlen, "rte_eth_rx_queue_setup", NULL, rc);
            return rc;
        }
    }
    rc = rte_eth_tx_queue_setup(port, 0, 512, socket, NULL);
    if (rc != 0) {
        set_err(err, errlen, "rte_eth_tx_queue_setup", NULL, rc);
        return rc;
    }
    rc = rte_eth_dev_start(port);
    if (rc != 0) {
        set_err(err, errlen, "rte_eth_dev_start", NULL, rc);
        return rc;
    }
    return 0;
}

// Steer IPv4/UDP to `queue`: dst group + UDP dst port, and the source when
// given (SSM). Addresses are network byte order, port host order.
struct rte_flow *roc_dpdk_flow_add(uint16_t port, uint16_t queue, uint32_t dst_be, uint32_t src_be,
                                   uint16_t dport, char *err, size_t errlen)
{
    struct rte_flow_attr attr;
    memset(&attr, 0, sizeof attr);
    attr.ingress = 1;

    struct rte_flow_item_ipv4 ip_spec, ip_mask;
    memset(&ip_spec, 0, sizeof ip_spec);
    memset(&ip_mask, 0, sizeof ip_mask);
    ip_spec.hdr.dst_addr = dst_be;
    ip_mask.hdr.dst_addr = 0xffffffff;
    if (src_be) {
        ip_spec.hdr.src_addr = src_be;
        ip_mask.hdr.src_addr = 0xffffffff;
    }

    struct rte_flow_item_udp udp_spec, udp_mask;
    memset(&udp_spec, 0, sizeof udp_spec);
    memset(&udp_mask, 0, sizeof udp_mask);
    udp_spec.hdr.dst_port = rte_cpu_to_be_16(dport);
    udp_mask.hdr.dst_port = 0xffff;

    struct rte_flow_item pattern[4];
    memset(pattern, 0, sizeof pattern);
    pattern[0].type = RTE_FLOW_ITEM_TYPE_ETH;
    pattern[1].type = RTE_FLOW_ITEM_TYPE_IPV4;
    pattern[1].spec = &ip_spec;
    pattern[1].mask = &ip_mask;
    pattern[2].type = RTE_FLOW_ITEM_TYPE_UDP;
    pattern[2].spec = &udp_spec;
    pattern[2].mask = &udp_mask;
    pattern[3].type = RTE_FLOW_ITEM_TYPE_END;

    struct rte_flow_action_queue q;
    memset(&q, 0, sizeof q);
    q.index = queue;
    struct rte_flow_action actions[2];
    memset(actions, 0, sizeof actions);
    actions[0].type = RTE_FLOW_ACTION_TYPE_QUEUE;
    actions[0].conf = &q;
    actions[1].type = RTE_FLOW_ACTION_TYPE_END;

    struct rte_flow_error fe;
    memset(&fe, 0, sizeof fe);
    struct rte_flow *f = rte_flow_create(port, &attr, pattern, actions, &fe);
    if (!f)
        set_err(err, errlen, "rte_flow_create", &fe, rte_errno);
    return f;
}

int roc_dpdk_flow_del(uint16_t port, struct rte_flow *flow, char *err, size_t errlen)
{
    struct rte_flow_error fe;
    memset(&fe, 0, sizeof fe);
    int rc = rte_flow_destroy(port, flow, &fe);
    if (rc != 0)
        set_err(err, errlen, "rte_flow_destroy", &fe, rc);
    return rc;
}

uint16_t roc_dpdk_rx(uint16_t port, uint16_t queue, struct rte_mbuf **bufs, uint16_t n)
{
    return rte_eth_rx_burst(port, queue, bufs, n);
}

// First segment's data (the whole frame unless jumbo/multi-seg).
const uint8_t *roc_dpdk_pkt(const struct rte_mbuf *m, uint32_t *len, uint32_t *nb_segs)
{
    *len = rte_pktmbuf_data_len(m);
    *nb_segs = m->nb_segs;
    return rte_pktmbuf_mtod(m, const uint8_t *);
}

void roc_dpdk_free_bulk(struct rte_mbuf **bufs, unsigned int n)
{
    rte_pktmbuf_free_bulk(bufs, n);
}

int roc_dpdk_thread_register(void)
{
    return rte_thread_register();
}

int roc_dpdk_port_stats(uint16_t port, uint64_t *ipackets, uint64_t *imissed, uint64_t *ierrors,
                        uint64_t *rx_nombuf)
{
    struct rte_eth_stats st;
    int rc = rte_eth_stats_get(port, &st);
    if (rc != 0)
        return rc;
    *ipackets = st.ipackets;
    *imissed = st.imissed;
    *ierrors = st.ierrors;
    *rx_nombuf = st.rx_nombuf;
    return 0;
}
