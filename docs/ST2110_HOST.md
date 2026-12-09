# ST 2110 host setup

How to prepare a Linux host for the ST 2110 backend (DPDK receive and paced
transmit on an NVIDIA/Mellanox ConnectX-6 Dx). Build with
`--features gst,st2110`.

The reference host is a 2-socket, 128-CPU machine with the ConnectX card on
NUMA node 1. Adjust the CPU and node numbers below to your own topology
(`lscpu`, and `/sys/class/net/<port>/device/numa_node` for the card).

## 1. Disable automatic NUMA balancing (required)

```bash
sudo sysctl -w kernel.numa_balancing=0
printf '%s\n' \
  '# ROC Media Engine: NUMA balancing walks every mapping of the engine process on its own' \
  '# threads (~1.3 ms per scan), stalling the ST 2110 transmit and receive workers.' \
  'kernel.numa_balancing = 0' | sudo tee /etc/sysctl.d/90-roc-media-engine-numa.conf
```

With NUMA balancing on, the kernel makes the engine's threads scan the whole
process address space every 1–2 s (`task_numa_work`). On this process, with
hundreds of threads and GStreamer, CUDA and DPDK mappings, one scan takes about
1.3 ms, and it runs on whichever thread is due, including the pinned DPDK
workers:

- **Transmit:** packets are queued 500 µs (`tx_pp_ns`) ahead of their send
  time, so a 1.3 ms stall makes the NIC receive packets whose time has passed.
  They go out off their slot, and the counter rises in bursts. It shows on
  the System page as *Pacing: N errors* and in the metric
  `roc_st2110_tx_pp_timestamp_past_errors`.
- **Receive:** packets are lost on one leg at a time (recovered from the other
  leg by ST 2022-7), as shown by `roc_st2110_rx_leg_lost`.

On the reference host this setting took both counters from hundreds per
10 minutes to zero.

**Check:** `cat /proc/sys/kernel/numa_balancing` must print `0`. When it is on,
the engine logs `ST 2110 transmit: slow pass` warnings (at most once every
10 s), and `perf record -C <tx_cpu> -g` shows `task_numa_work` in those passes.

## 2. Hugepages on the card's NUMA node

DPDK needs 2 MB hugepages on the node the card sits on. `st2110.socket_mem_mb`
(6144 on the reference host) must fit inside them. This oneshot unit reserves
8192 × 2 MB (16 GB) on node 1 before the engine starts:

```ini
# /etc/systemd/system/hugepages-st2110.service
[Unit]
Description=Reserve 2MB hugepages on NUMA node 1 for DPDK ST 2110
DefaultDependencies=no
After=local-fs.target
Before=roc-media-engine.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/sh -c 'echo 8192 > /sys/devices/system/node/node1/hugepages/hugepages-2048kB/nr_hugepages'

[Install]
WantedBy=multi-user.target
```

`sudo systemctl enable --now hugepages-st2110.service`

## 3. PTP: one ptp4l per ConnectX port

Each port (red and blue) runs its own `ptp4l` and disciplines its own hardware
clock. The transmit thread timestamps packets from the red port's clock, and
the NIC paces them against it.

`/etc/linuxptp/ptp4l-st2110.conf`:

```ini
[global]
domainNumber            <your PTP domain>
clientOnly              1
network_transport       UDPv4
time_stamping           hardware
delay_mechanism         E2E
logAnnounceInterval     -2
logSyncInterval         -3
logMinDelayReqInterval  -3
announceReceiptTimeout  3
tx_timestamp_timeout    20
summary_interval        6
```

The drop-in `/etc/systemd/system/ptp4l@.service.d/st2110.conf` does two things:
- gives each instance its own management socket, because two ptp4l on one host
  must not share `/run/ptp4l`;
- relaxes the unit's mount sandboxing. Ubuntu's AppArmor profile for ptp4l
  lacks `attach_disconnected`, which breaks `pmc` replies and journal logging
  inside a private mount namespace.

```ini
[Unit]
Wants=network-online.target
[Service]
ExecStart=
ExecStart=/usr/sbin/ptp4l -f /etc/linuxptp/ptp4l-st2110.conf -i %I --uds_address=/run/ptp4l-%I --uds_ro_address=/run/ptp4lro-%I
Restart=always
RestartSec=2
PrivateTmp=no
ProtectSystem=no
ProtectHome=no
ProtectKernelTunables=no
ProtectKernelModules=no
ProtectKernelLogs=no
ProtectControlGroups=no
ProtectProc=default
ProtectHostname=no
ReadWritePaths=
```

`sudo systemctl enable --now ptp4l@<red-port> ptp4l@<blue-port>`

**Check:** `journalctl -u ptp4l@<port>` should show an `rms` offset in the tens of ns.

## 4. CPUs for the DPDK workers

The `st2110:` section of `config.yaml` pins the workers:

```yaml
st2110:
  rx_cpus: [34, 35, 36, 37, 38, 39, 40, 41]   # one receive worker per CPU
  tx_cpu: 42                                  # the paced transmit thread
  tx_pp_ns: 500                               # mlx5 send-scheduler granularity / lead
  socket_mem_mb: 6144
```

- Pick CPUs on the card's NUMA node.
- The engine keeps recordings, the delay module and other helper threads off
  these CPUs and their hyperthread siblings. Leave them out of any other
  CPU-heavy service you pin by hand.

## Health checks

| What | Where | Healthy |
|---|---|---|
| Transmit pacing | System page, *Pacing* column; `roc_st2110_tx_pp_timestamp_past_errors` | stays at 0, also across engine restarts |
| Late sends, per leg | `GET /api/st2110` → `senders[].status.leg_late` / `leg_late_max_us` | not increasing |
| Receive loss, per leg | System page, *Red* / *Blue* cell tooltips; `roc_st2110_rx_leg_lost` | not increasing |
| PTP | `journalctl -u ptp4l@<port>` | `rms` in tens of ns |
| NUMA balancing | `/proc/sys/kernel/numa_balancing` | `0` |
