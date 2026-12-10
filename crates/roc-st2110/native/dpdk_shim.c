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
#include <rte_mbuf_dyn.h>
#include <rte_mempool.h>

// Send scheduling (mlx5 tx_pp): mbuf timestamp field + flag, registered once.
static int tx_ts_offset = -1;
static uint64_t tx_ts_flag = 0;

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
// nb_rxq RX queues sharing one mempool, nb_txq TX queues (queue 0 unused,
// 1.. for senders), start. With tx_sched, TX queues send each packet at its
// mbuf timestamp (needs the mlx5 tx_pp devarg).
int roc_dpdk_port_start(uint16_t port, uint16_t nb_rxq, uint16_t nb_desc, uint32_t nb_mbufs,
                        uint16_t nb_txq, uint16_t tx_desc, int tx_sched, char *err, size_t errlen)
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
    if (nb_txq < 1)
        nb_txq = 1;
    if (tx_sched) {
        struct rte_eth_dev_info info;
        rc = rte_eth_dev_info_get(port, &info);
        if (rc != 0) {
            set_err(err, errlen, "rte_eth_dev_info_get", NULL, rc);
            return rc;
        }
        if (!(info.tx_offload_capa & RTE_ETH_TX_OFFLOAD_SEND_ON_TIMESTAMP)) {
            set_err(err, errlen, "send on timestamp not supported (tx_pp devarg missing or firmware without ACCURATE_TX_SCHEDULER)", NULL, -ENOTSUP);
            return -ENOTSUP;
        }
        if (tx_ts_offset < 0) {
            rc = rte_mbuf_dyn_tx_timestamp_register(&tx_ts_offset, &tx_ts_flag);
            if (rc != 0) {
                set_err(err, errlen, "rte_mbuf_dyn_tx_timestamp_register", NULL, rte_errno);
                return -rte_errno;
            }
        }
        conf.txmode.offloads |= RTE_ETH_TX_OFFLOAD_SEND_ON_TIMESTAMP;
    }
    rc = rte_eth_dev_configure(port, nb_rxq, nb_txq, &conf);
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
    for (uint16_t q = 0; q < nb_txq; q++) {
        rc = rte_eth_tx_queue_setup(port, q, q == 0 ? 512 : tx_desc, socket, NULL);
        if (rc != 0) {
            set_err(err, errlen, "rte_eth_tx_queue_setup", NULL, rc);
            return rc;
        }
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

// Byte/packet totals of both directions plus link state, for the NIC view.
int roc_dpdk_port_info(uint16_t port, uint64_t *ibytes, uint64_t *obytes, uint64_t *opackets,
                       uint64_t *oerrors, int *link_up, uint32_t *speed_mbps)
{
    struct rte_eth_stats st;
    struct rte_eth_link link;
    int rc = rte_eth_stats_get(port, &st);
    if (rc != 0)
        return rc;
    *ibytes = st.ibytes;
    *obytes = st.obytes;
    *opackets = st.opackets;
    *oerrors = st.oerrors;
    memset(&link, 0, sizeof(link));
    if (rte_eth_link_get_nowait(port, &link) == 0) {
        *link_up = link.link_status == RTE_ETH_LINK_UP;
        *speed_mbps = link.link_speed == RTE_ETH_SPEED_NUM_UNKNOWN ? 0 : link.link_speed;
    }
    return 0;
}

// ---- transmit ----

// LIFO ("stack"): an allocation gets a buffer freed moments ago, still in
// cache. The default ring hands out the one freed longest ago: with a pool
// of hundreds of MB that is a DRAM miss on every header and payload write
// (a quarter of a transmit core at 32 senders).
struct rte_mempool *roc_dpdk_tx_pool(uint32_t n, uint16_t port, char *err, size_t errlen)
{
    int socket = rte_eth_dev_socket_id(port);
    struct rte_mempool *mp = rte_pktmbuf_pool_create_by_ops("roc_tx", n, RTE_MEMPOOL_CACHE_MAX_SIZE, 0,
                                                            RTE_MBUF_DEFAULT_BUF_SIZE, socket, "stack");
    if (!mp)
        mp = rte_pktmbuf_pool_create("roc_tx", n, RTE_MEMPOOL_CACHE_MAX_SIZE, 0, RTE_MBUF_DEFAULT_BUF_SIZE, socket);
    if (!mp)
        set_err(err, errlen, "rte_pktmbuf_pool_create (tx)", NULL, rte_errno);
    return mp;
}

// Hardware rate limit of a TX queue, Mbps (0 = none). mlx5 supports it
// from DPDK 26.07; older builds return -ENOTSUP.
int roc_dpdk_set_rate(uint16_t port, uint16_t queue, uint32_t mbps)
{
    return rte_eth_set_queue_rate_limit(port, queue, mbps);
}

// The pool's handler ("stack", "ring_mp_mc", ...), for the log.
const char *roc_dpdk_pool_ops(struct rte_mempool *mp)
{
    struct rte_mempool_ops *ops = rte_mempool_get_ops(mp->ops_index);
    return ops ? ops->name : "?";
}

// A packet of `len` bytes to fill at *data; sent at `ts` (NIC clock, ns) when
// scheduling is on and ts != 0, else as soon as possible.
struct rte_mbuf *roc_dpdk_tx_mbuf(struct rte_mempool *mp, uint16_t len, uint64_t ts, uint8_t **data)
{
    struct rte_mbuf *m = rte_pktmbuf_alloc(mp);
    if (!m)
        return NULL;
    char *p = rte_pktmbuf_append(m, len);
    if (!p) {
        rte_pktmbuf_free(m);
        return NULL;
    }
    if (ts && tx_ts_offset >= 0) {
        *RTE_MBUF_DYNFIELD(m, tx_ts_offset, uint64_t *) = ts;
        m->ol_flags |= tx_ts_flag;
    }
    *data = (uint8_t *)p;
    return m;
}

uint16_t roc_dpdk_tx(uint16_t port, uint16_t queue, struct rte_mbuf **bufs, uint16_t n)
{
    return rte_eth_tx_burst(port, queue, bufs, n);
}

int roc_dpdk_read_clock(uint16_t port, uint64_t *clock)
{
    return rte_eth_read_clock(port, clock);
}

int roc_dpdk_mac(uint16_t port, uint8_t *mac)
{
    struct rte_ether_addr a;
    int rc = rte_eth_macaddr_get(port, &a);
    if (rc == 0)
        memcpy(mac, a.addr_bytes, 6);
    return rc;
}

int roc_dpdk_tx_stats(uint16_t port, uint64_t *opackets, uint64_t *oerrors)
{
    struct rte_eth_stats st;
    int rc = rte_eth_stats_get(port, &st);
    if (rc != 0)
        return rc;
    *opackets = st.opackets;
    *oerrors = st.oerrors;
    return 0;
}

// Extended statistic by name (e.g. mlx5 "tx_pp_jitter"); -ENOENT if absent.
int roc_dpdk_xstat(uint16_t port, const char *name, uint64_t *value)
{
    uint64_t id;
    if (rte_eth_xstats_get_id_by_name(port, name, &id) != 0)
        return -ENOENT;
    return rte_eth_xstats_get_by_id(port, &id, value, 1) == 1 ? 0 : -EIO;
}
