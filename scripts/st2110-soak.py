#!/usr/bin/env python3
"""ST 2110 soak test: samples the engine's /api/st2110 every few seconds and
records every counter that should stay flat.

  st2110-soak.py run    [--hours 24] [--interval 10] [--dir ~/soak/<time>]
  st2110-soak.py report DIR

What it watches (deltas between samples; totals in summary.json):
  inputs   video: lost/unrecovered packets per leg, missing/incomplete frames,
           bad/late packets, resets; audio: lost packets, lost frames, resets
  outputs  late packets and queue-full sends per leg, NIC drops, skipped
           frames (transport); repeated / dropped source frames (source side)
  NIC      RX imissed / ierrors / rx_nombuf, TX oerrors, send-scheduler
           (tx_pp_*) errors per port; from the kernel (ethtool -S) the port's
           own drops (rx_discards_phy: the NIC had no room, before DPDK sees
           the packet) and the PAUSE frames it sent (tx_pause_ctrl_phy)
  host     RX worker and TX thread busy %, PTP offset per port (pmc),
           engine restarts, load average

Files in DIR: samples.jsonl (one line per sample), events.log (what grew,
when, where), summary.json (rewritten each sample). Runs as a normal user;
needs passwordless sudo for the API key and pmc. Stop with kill (SIGTERM):
the summary is written on every sample, so nothing is lost.
"""
import argparse
import json
import os
import re
import signal
import subprocess
import sys
import time
import urllib.request
from datetime import datetime, timezone

ENV = "/etc/roc-media-engine/env"
CONFIG = "/opt/applications/roc-media-engine/config.yaml"
API = "http://127.0.0.1:8080/api/st2110"


def now_iso():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def api_key():
    out = subprocess.run(["sudo", "-n", "grep", "-oP", r"^API_KEY=\K.*", ENV], capture_output=True, text=True)
    k = out.stdout.strip()
    if not k:
        sys.exit("no API key (sudo -n grep on %s failed)" % ENV)
    return k


def ptp_sockets():
    """(domain, [uds paths]) from the engine's nmos config."""
    try:
        import yaml

        c = yaml.safe_load(open(CONFIG))["nmos"]
        return int(c.get("ptp_domain", 127)), list(c.get("ptp_uds") or [])
    except Exception:
        return 127, []


def ptp_offset(domain, uds):
    out = subprocess.run(
        ["sudo", "-n", "pmc", "-u", "-b", "0", "-d", str(domain), "-s", uds, "GET CURRENT_DATA_SET"],
        capture_output=True, text=True, timeout=5,
    ).stdout
    m = re.search(r"offsetFromMaster\s+(-?[\d.e+]+)", out)
    return float(m.group(1)) if m else None


def netdevs():
    try:
        import yaml

        return [i["netdev"] for i in yaml.safe_load(open(CONFIG))["nmos"]["interfaces"] if i.get("netdev")]
    except Exception:
        return []


ETHTOOL = ("rx_discards_phy", "tx_pause_ctrl_phy", "rx_crc_errors_phy", "rx_symbol_err_phy", "link_down_events_phy")


def ethtool_counters(devs):
    out = {}
    for d in devs:
        r = subprocess.run(["ethtool", "-S", d], capture_output=True, text=True, timeout=5).stdout
        for line in r.splitlines():
            k, _, v = line.strip().partition(":")
            if k in ETHTOOL:
                try:
                    out[(d, k)] = int(v)
                except ValueError:
                    pass
    return out


def engine_pid():
    out = subprocess.run(["systemctl", "show", "-p", "MainPID", "--value", "roc-media-engine"], capture_output=True, text=True)
    return out.stdout.strip()


def counters(d, eth=None):
    """Flatten the status into {(entity, counter): value} for counters that
    must not grow, split into 'fault' and 'source' classes."""
    c = {}
    for (dev, k), v in (eth or {}).items():
        c[("nic." + dev, k, "fault")] = v

    def put(ent, name, v, cls="fault"):
        if isinstance(v, (int, float)):
            c[(ent, name, cls)] = v

    for s in d.get("streams") or []:
        ent = "in%d.%s" % (s["device"], s["kind"])
        st = (s.get("status") or {}).get("stats") or {}
        for i, leg in enumerate(st.get("legs") or []):
            put(ent, "leg%d_lost" % i, leg.get("lost"), "leg")
        for k in ("packets_unrecovered", "frames_missing", "frames_incomplete", "frames_lost", "packets_bad", "packets_late", "resets"):
            put(ent, k, st.get(k))
    for s in d.get("senders") or []:
        ent = "out%d.%s" % (s["device"], s["kind"])
        st = s.get("status") or {}
        for i, v in enumerate(st.get("leg_late") or []):
            put(ent, "leg%d_late" % i, v)
        for i, v in enumerate(st.get("leg_queue_full") or []):
            put(ent, "leg%d_queue_full" % i, v)
        put(ent, "tx_dropped", st.get("tx_dropped"))
        put(ent, "skipped", st.get("skipped"))
        put(ent, "repeated", st.get("repeated"), "source")
        put(ent, "source_dropped", st.get("source_dropped"), "source")
    rx = d.get("rx") or {}
    for p in rx.get("ports") or []:
        ent = "nic." + p["pci"]
        for k in ("imissed", "ierrors", "rx_nombuf"):
            put(ent, k, p.get(k))
    for p in (rx.get("tx") or {}).get("ports") or []:
        ent = "nic." + p["pci"]
        put(ent, "oerrors", p.get("oerrors"))
        for k, v in (p.get("scheduler") or {}).items():
            if k.endswith("errors") or k == "sync_lost":
                put(ent, "tx_pp_" + k, v)
    return c


def gauges(d):
    rx = d.get("rx") or {}
    tx = rx.get("tx") or {}
    g = {
        "inputs": len({s["device"] for s in d.get("streams") or []}),
        "input_streams_running": sum(1 for s in d.get("streams") or [] if (s.get("status") or {}).get("running")),
        "input_streams": len(d.get("streams") or []),
        "outputs": len({s["device"] for s in d.get("senders") or []}),
        "output_streams_running": sum(1 for s in d.get("senders") or [] if (s.get("status") or {}).get("running")),
        "output_streams": len(d.get("senders") or []),
        "rx_busy_max": max([w.get("busy_pct", 0) for w in rx.get("workers") or []] or [0]),
        "tx_busy_max": max([t.get("busy_pct", 0) for t in tx.get("threads") or []] or [0]),
        "tx_mbps": round(sum((s.get("status") or {}).get("mbps", 0) for s in d.get("senders") or [])),
        "failed": len(d.get("failed") or []) + len(d.get("senders_failed") or []),
        "errors": sorted(
            {"%s%d.%s: %s" % (p, s["device"], s["kind"], (s.get("status") or {}).get("error"))
             for p, lst in (("in", d.get("streams") or []), ("out", d.get("senders") or []))
             for s in lst if (s.get("status") or {}).get("error")}
        ),
    }
    return g


class Soak:
    def __init__(self, out_dir, interval, hours):
        self.dir = out_dir
        os.makedirs(out_dir, exist_ok=True)
        self.interval = interval
        self.end = time.time() + hours * 3600
        self.key = api_key()
        self.domain, self.uds = ptp_sockets()
        self.devs = netdevs()
        self.prev = None
        self.pid = None
        self.summary = {
            "started": now_iso(), "planned_hours": hours, "interval_s": interval,
            "samples": 0, "api_failures": 0, "engine_restarts": 0,
            "totals": {}, "first_seen": {}, "last_seen": {},
            "max": {"rx_busy": 0, "tx_busy": 0, "ptp_abs_ns": {}},
            "min": {"input_streams_running": None, "output_streams_running": None},
            "intervals_with_faults": 0,
        }
        self.events = open(os.path.join(out_dir, "events.log"), "a", buffering=1)
        self.samples = open(os.path.join(out_dir, "samples.jsonl"), "a", buffering=1)

    def event(self, msg):
        self.events.write("%s %s\n" % (now_iso(), msg))

    def fetch(self):
        r = urllib.request.Request(API, headers={"x-api-key": self.key})
        return json.load(urllib.request.urlopen(r, timeout=10))

    def sample(self):
        t = now_iso()
        pid = engine_pid()
        if self.pid is not None and pid != self.pid:
            self.summary["engine_restarts"] += 1
            self.event("ENGINE RESTART pid %s -> %s" % (self.pid, pid))
            self.prev = None
        self.pid = pid
        try:
            d = self.fetch()
        except Exception as e:
            self.summary["api_failures"] += 1
            self.event("API FAILURE %s" % e)
            return
        try:
            eth = ethtool_counters(self.devs)
        except Exception:
            eth = {}
        cur = counters(d, eth)
        g = gauges(d)
        ptp = {}
        for u in self.uds:
            try:
                ptp[os.path.basename(u)] = ptp_offset(self.domain, u)
            except Exception:
                ptp[os.path.basename(u)] = None
        grew = {}
        if self.prev is not None:
            for k, v in cur.items():
                old = self.prev.get(k)
                if old is None:
                    continue  # new stream: baseline only
                dv = v - old if v >= old else v  # counter reset: count from 0
                if dv > 0:
                    grew[k] = dv
        self.prev = cur

        s = self.summary
        s["samples"] += 1
        s["last_sample"] = t
        s["max"]["rx_busy"] = max(s["max"]["rx_busy"], g["rx_busy_max"])
        s["max"]["tx_busy"] = max(s["max"]["tx_busy"], g["tx_busy_max"])
        for p, v in ptp.items():
            if v is not None:
                s["max"]["ptp_abs_ns"][p] = max(s["max"]["ptp_abs_ns"].get(p, 0), abs(v))
        for k in ("input_streams_running", "output_streams_running"):
            s["min"][k] = g[k] if s["min"][k] is None else min(s["min"][k], g[k])
        faults = {k: v for k, v in grew.items() if k[2] != "source"}
        # A lost packet on one leg recovered from the other is 2022-7 doing
        # its job: logged, but not a fault.
        hard = {k: v for k, v in faults.items() if k[2] != "leg"}
        if hard:
            s["intervals_with_faults"] += 1
        for (ent, name, cls), dv in grew.items():
            key = "%s %s" % (ent, name)
            s["totals"][key] = s["totals"].get(key, 0) + dv
            s["first_seen"].setdefault(key, t)
            s["last_seen"][key] = t
        if grew:
            by = {}
            for (ent, name, cls), dv in sorted(grew.items()):
                by.setdefault(cls, []).append("%s %s +%d" % (ent, name, dv))
            for cls in ("fault", "leg", "source"):
                if cls in by:
                    tag = {"fault": "FAULT", "leg": "LEG (2022-7)", "source": "SOURCE"}[cls]
                    items = by[cls]
                    more = " … (+%d more)" % (len(items) - 12) if len(items) > 12 else ""
                    self.event("%s %d: %s%s" % (tag, len(items), ", ".join(items[:12]), more))
        if g["errors"]:
            self.event("ERRORS " + "; ".join(g["errors"][:8]))
        line = {"t": t, "pid": pid, "ptp_ns": ptp, "load": os.getloadavg()[0], "faults": len(hard),
                "leg_losses": sum(v for k, v in faults.items() if k[2] == "leg"),
                "source": sum(v for k, v in grew.items() if k[2] == "source"), **{k: v for k, v in g.items() if k != "errors"}}
        self.samples.write(json.dumps(line) + "\n")
        self.write_summary()

    def write_summary(self):
        p = os.path.join(self.dir, "summary.json")
        with open(p + ".tmp", "w") as f:
            json.dump(self.summary, f, indent=1, sort_keys=True)
        os.replace(p + ".tmp", p)

    def run(self):
        self.event("START interval %ss until %s; ptp %s" % (
            self.interval, datetime.fromtimestamp(self.end, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"), self.uds))
        stop = {"now": False}
        signal.signal(signal.SIGTERM, lambda *_: stop.update(now=True))
        signal.signal(signal.SIGINT, lambda *_: stop.update(now=True))
        nxt = time.time()
        while not stop["now"] and time.time() < self.end:
            self.sample()
            nxt += self.interval
            while not stop["now"] and time.time() < nxt:
                time.sleep(min(1.0, max(0.0, nxt - time.time())))
        self.summary["finished"] = now_iso()
        self.write_summary()
        self.event("STOP after %d samples" % self.summary["samples"])


def report(d):
    s = json.load(open(os.path.join(d, "summary.json")))
    print("started %s, last sample %s (%d samples, every %ss)%s" % (
        s["started"], s.get("last_sample"), s["samples"], s["interval_s"],
        ", finished " + s["finished"] if s.get("finished") else ", running"))
    print("engine restarts %d, API failures %d, intervals with faults %d" % (
        s["engine_restarts"], s["api_failures"], s["intervals_with_faults"]))
    print("max busy: rx %.0f %%, tx %.0f %%; max |PTP offset| ns: %s" % (
        s["max"]["rx_busy"], s["max"]["tx_busy"], s["max"]["ptp_abs_ns"]))
    print("min running streams: inputs %s, outputs %s" % (
        s["min"]["input_streams_running"], s["min"]["output_streams_running"]))
    if not s["totals"]:
        print("no counter grew")
    for k in sorted(s["totals"], key=lambda k: -s["totals"][k]):
        print("  %-40s %12d   first %s  last %s" % (k, s["totals"][k], s["first_seen"][k], s["last_seen"][k]))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--hours", type=float, default=24)
    r.add_argument("--interval", type=float, default=10)
    r.add_argument("--dir", default=None)
    p = sub.add_parser("report")
    p.add_argument("dir")
    a = ap.parse_args()
    if a.cmd == "report":
        report(a.dir)
        return
    d = a.dir or os.path.expanduser("~/soak/" + datetime.now().strftime("%Y%m%d-%H%M%S"))
    Soak(d, a.interval, a.hours).run()


if __name__ == "__main__":
    main()
