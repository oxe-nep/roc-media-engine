# ST 2110 host setup

How to prepare a Linux host for the ST 2110 backend (DPDK receive and paced
transmit on an NVIDIA/Mellanox ConnectX-6 Dx). Build with
`--features gst,st2110`.

The reference host is a 2-socket machine with 32 cores per socket,
hyperthreading off (64 CPUs), and the ConnectX card on NUMA node 1. Adjust the CPU and node numbers below to your own topology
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
10 s), and `perf record -C <tx cpu> -g` shows `task_numa_work` in those passes.

## 2. Disable periodic machine-check polling (required)

```bash
echo 0 | sudo tee /sys/devices/system/machinecheck/machinecheck0/check_interval
printf '%s\n' \
  '# ROC Media Engine: stop the 5-minute machine-check poll; it stalls the ST 2110 transmit core.' \
  '# Corrected errors are still reported through CMCI; see docs/ST2110_HOST.md.' \
  'w /sys/devices/system/machinecheck/machinecheck0/check_interval - - - - 0' \
  | sudo tee /etc/tmpfiles.d/90-roc-media-engine-mce.conf
```

Every 300 s the kernel polls the machine-check registers of every CPU
(`mce_timer_fn`), from the timer interrupt, so the pinned transmit thread is
interrupted too. The timer wheel rounds the interval up to 327.68 s. On the
reference host one poll reads about 20 error banks and holds the CPU for
0.4–1 ms, which makes the transmit thread send late, as described above for
NUMA balancing. The engine then logs a `slow pass` exactly every 327.68 s, or
a multiple of it.

Writing `check_interval` on one CPU sets it for all of them. Setting it to `0`
only stops the backup poll:
- uncorrected errors still raise a machine-check exception;
- corrected errors, such as single-bit ECC, are still reported through the
  CMCI interrupt (`cmci_disabled` stays `0`);
- the BMC (iDRAC) logs memory errors on its own.

To undo it, write `300` and delete the tmpfiles.d file.

**Check:** `cat /sys/devices/system/machinecheck/machinecheck42/check_interval`
(use the transmit CPU) must print `0`.

## 3. BIOS power profile

On the reference host (Dell) the System Profile is set to **Performance**, with
C-states and C1E disabled, CPU Power Management at Maximum Performance and
Uncore at Maximum. The Workload Profile is **Low Latency Optimized**, which also
turns hyperthreading off. On its own, the old *Performance Per Watt* profile did
not cause the stalls above, but deep C-states add wake-up latency to every
worker that is not busy-polling.

**Check:** `cat /sys/devices/system/cpu/cpu42/cpuidle/state*/name` lists only
`POLL` and `C1`.

## 4. Hugepages on the card's NUMA node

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

## 5. PTP: one ptp4l per ConnectX port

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

## 6. CPUs for the DPDK workers

The `st2110:` section of `config.yaml` pins the workers:

```yaml
st2110:
  rx_cpus: [34, 35, 36, 37, 38, 39, 40, 41]   # one receive worker per CPU
  tx_cpus: [42, 43, 44, 45]                   # paced transmit threads (or tx_cpu: 42 for one)
  tx_pp_ns: 500                               # mlx5 send-scheduler granularity / lead
  socket_mem_mb: 6144
```

- Pick CPUs on the card's NUMA node.
- Sender streams are spread over the transmit threads by packet rate. Each
  sender takes two TX queues (video and audio) and 2 × 2048 mbufs per queue
  and port from one shared pool: 32 senders on two ports is about 1.2 GB of
  `socket_mem_mb`, on top of the receive pools.
- The System page shows how busy each transmit core is. Add cores when one
  stays above about 70 %.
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
| Machine-check polling | `/sys/devices/system/machinecheck/machinecheck0/check_interval` | `0` |
| Slow passes | `journalctl -u roc-media-engine \| grep 'slow pass'` | none; a regular 327.68 s rhythm points at machine-check polling |
