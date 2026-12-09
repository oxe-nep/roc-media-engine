"""Generate deploy/grafana/roc-2110-overview.json (Grafana dashboard).

Run from the repo root: python3 deploy/grafana/gen_dashboard.py .
"""
import json, sys, os

VM = {"type": "prometheus", "uid": "vm"}
VL = {"type": "victoriametrics-logs-datasource", "uid": "vl"}

panels = []
pid = [0]
y = [0]


def nid():
    pid[0] += 1
    return pid[0]


def row(title):
    panels.append({"type": "row", "title": title, "id": nid(), "collapsed": False,
                   "gridPos": {"h": 1, "w": 24, "x": 0, "y": y[0]}, "panels": []})
    y[0] += 1


def ts(title, targets, x, w, h=8, unit="short", desc="", stack=False, minv=None, bars=False):
    fc = {"unit": unit, "custom": {"lineWidth": 1, "fillOpacity": 10, "showPoints": "never",
                                   "spanNulls": False}}
    if stack:
        fc["custom"]["stacking"] = {"mode": "normal"}
    if bars:
        fc["custom"]["drawStyle"] = "bars"
        fc["custom"]["fillOpacity"] = 80
    if minv is not None:
        fc["min"] = minv
    panels.append({
        "type": "timeseries", "title": title, "id": nid(), "description": desc, "datasource": VM,
        "gridPos": {"h": h, "w": w, "x": x, "y": y[0]},
        "fieldConfig": {"defaults": fc, "overrides": []},
        "options": {"legend": {"displayMode": "table", "placement": "right", "calcs": ["lastNotNull", "max"]},
                    "tooltip": {"mode": "multi", "sort": "desc"}},
        "targets": [{"datasource": VM, "expr": e, "legendFormat": l, "refId": chr(65 + i)}
                    for i, (e, l) in enumerate(targets)],
    })


def stat(title, expr, x, w, unit="short", thresholds=None, desc="", text=None):
    steps = thresholds or [{"color": "green", "value": None}]
    p = {
        "type": "stat", "title": title, "id": nid(), "description": desc, "datasource": VM,
        "gridPos": {"h": 4, "w": w, "x": x, "y": y[0]},
        "fieldConfig": {"defaults": {"unit": unit, "thresholds": {"mode": "absolute", "steps": steps},
                                     "color": {"mode": "thresholds"}}, "overrides": []},
        "options": {"reduceOptions": {"calcs": ["lastNotNull"]}, "colorMode": "background", "graphMode": "none",
                    "textMode": "value_and_name" if text else "value"},
        "targets": [{"datasource": VM, "expr": expr, "legendFormat": text or "", "refId": "A", "instant": True}],
    }
    panels.append(p)


def red_above(v):
    return [{"color": "green", "value": None}, {"color": "red", "value": v}]


SEL = 'name=~"$input"'

# ---- overview
row("Overview")
stat("Inputs complete", f'count(roc_st2110_rx_ok{{kind="video"}} == 1) or vector(0)', 0, 4,
     desc="Video inputs with no recent loss")
stat("Inputs with problems", f'count(roc_st2110_rx_ok == 0) or vector(0)', 4, 4, thresholds=red_above(1))
stat("Recording", 'sum(roc_channel_recording) or vector(0)', 8, 4,
     thresholds=[{"color": "text", "value": None}, {"color": "red", "value": 1}])
stat("NIC drops (5 min)",
     'sum(increase(roc_st2110_port_imissed[5m]) + increase(roc_st2110_port_ierrors[5m]) + increase(roc_st2110_port_rx_nombuf[5m]))',
     12, 4, thresholds=red_above(1))
stat("Links up", 'sum(roc_st2110_port_link_up)', 16, 4,
     thresholds=[{"color": "red", "value": None}, {"color": "green", "value": 2}])
stat("Host CPU", 'roc_host_cpu_percent', 20, 4, unit="percent",
     thresholds=[{"color": "green", "value": None}, {"color": "orange", "value": 70}, {"color": "red", "value": 90}])
y[0] += 4

# ---- network
row("ST 2110 network")
ts("Port rate", [('rate(roc_st2110_port_ibytes[1m]) * 8', 'RX {{leg}}'),
                 ('rate(roc_st2110_port_obytes[1m]) * 8', 'TX {{leg}}')], 0, 12, unit="bps")
ts("Port drops / errors (per min)",
   [('increase(roc_st2110_port_imissed[1m])', 'missed {{leg}}'),
    ('increase(roc_st2110_port_ierrors[1m])', 'rx errors {{leg}}'),
    ('increase(roc_st2110_port_rx_nombuf[1m])', 'no mbuf {{leg}}'),
    ('increase(roc_st2110_port_oerrors[1m])', 'tx errors {{leg}}')], 12, 12, bars=True, minv=0,
   desc="missed = NIC queue full (receive cores too slow)")
y[0] += 8
ts("Receive cores busy", [('roc_st2110_rx_worker_busy_pct', 'CPU {{cpu}}')], 0, 12, unit="percent", minv=0)
ts("Send pacing (mlx5 tx_pp)",
   [('increase(roc_st2110_tx_pp_timestamp_past_errors[1m])', 'late {{leg}}'),
    ('increase(roc_st2110_tx_pp_timestamp_future_errors[1m])', 'too early {{leg}}'),
    ('roc_st2110_tx_pp_jitter', 'jitter ns {{leg}}'),
    ('roc_st2110_tx_pp_wander', 'wander ns {{leg}}')], 12, 12, minv=0)
y[0] += 8

# ---- inputs
row("Inputs")
ts("Packets lost per leg (per min)", [(f'increase(roc_st2110_rx_leg_lost{{{SEL}}}[1m]) > 0', '{{name}} {{kind}} {{leg}}')],
   0, 12, bars=True, minv=0, desc="Lost on one leg; recovered from the other if the other had it (ST 2022-7)")
ts("Unrecovered (per min)",
   [(f'increase(roc_st2110_rx_packets_unrecovered{{{SEL}}}[1m]) > 0', 'packets {{name}}'),
    (f'increase(roc_st2110_rx_frames_incomplete{{{SEL}}}[1m]) + increase(roc_st2110_rx_frames_missing{{{SEL}}}[1m]) > 0', 'frames {{name}}'),
    (f'increase(roc_st2110_rx_frames_lost{{{SEL},kind="audio"}}[1m]) > 0', 'audio frames {{name}}')],
   12, 12, bars=True, minv=0, desc="Lost on both legs: visible/audible")
y[0] += 8
ts("Leg rate", [(f'sum by (name, leg) (rate(roc_st2110_rx_leg_bytes{{{SEL}}}[1m])) * 8', '{{name}} {{leg}}')], 0, 12, unit="bps")
ts("Video frame rate", [(f'roc_st2110_rx_units_per_sec{{{SEL},kind="video"}}', '{{name}}')], 12, 12, unit="fps")
y[0] += 8
ts("Latency (PTP capture to assembled)", [(f'roc_st2110_rx_latency_ms_avg{{{SEL}}}', '{{name}} {{kind}}')], 0, 12, unit="ms")
ts("Audio late packets (per min)", [(f'increase(roc_st2110_rx_packets_late{{{SEL},kind="audio"}}[1m]) > 0', '{{name}}')],
   12, 12, bars=True, minv=0)
y[0] += 8

# ---- outputs
row("Outputs")
ts("Output rate", [('roc_st2110_tx_mbps * 1e6', 'TX {{output}} {{kind}} ({{source}})')], 0, 12, unit="bps")
ts("Output frames repeated / dropped (per min)",
   [('increase(roc_st2110_tx_repeated[1m])', 'repeated {{output}}'),
    ('increase(roc_st2110_tx_source_dropped[1m])', 'source dropped {{output}}'),
    ('increase(roc_st2110_tx_skipped[1m])', 'skipped {{output}}'),
    ('increase(roc_st2110_tx_tx_dropped[1m])', 'NIC dropped {{output}}')], 12, 12, bars=True, minv=0,
   desc="repeated = the source had no new frame in time")
y[0] += 8

# ---- channels / host
row("Channels and host")
ts("Recording", [('roc_channel_hq_recording', 'HQ {{name}}'), ('roc_channel_proxy_recording', 'Proxy {{name}}')],
   0, 12, stack=True, minv=0)
ts("Host", [('roc_host_cpu_percent', 'CPU'), ('roc_host_mem_percent', 'memory'), ('roc_host_disk_percent', 'disk'),
            ('roc_host_gpu_percent', 'GPU'), ('roc_host_nvenc_percent', 'NVENC')], 12, 12, unit="percent", minv=0)
y[0] += 8
ts("NVENC sessions", [('roc_nvenc_used', 'used'), ('roc_nvenc_limit', 'limit'), ('roc_host_gpu_encoder_sessions', 'driver sessions')],
   0, 12, minv=0)
ts("Host interfaces", [('rate(roc_netif_rx_bytes{iface!~"ens6.*"}[1m]) * 8', 'RX {{iface}}'),
                       ('rate(roc_netif_tx_bytes{iface!~"ens6.*"}[1m]) * 8', 'TX {{iface}}')], 12, 12, unit="bps")
y[0] += 8

# ---- logs
row("Logs")
for i, (title, q) in enumerate([
    ("Engine warnings and errors", '_stream:{_SYSTEMD_UNIT="roc-media-engine.service"} PRIORITY:<=4'),
    ("Engine log", '_stream:{_SYSTEMD_UNIT="roc-media-engine.service"}'),
]):
    panels.append({
        "type": "logs", "title": title, "id": nid(), "datasource": VL,
        "gridPos": {"h": 10 if i == 0 else 14, "w": 24, "x": 0, "y": y[0]},
        "options": {"showTime": True, "wrapLogMessage": True, "sortOrder": "Descending", "enableLogDetails": True},
        "targets": [{"datasource": VL, "expr": q, "queryType": "instant", "refId": "A"}],
    })
    y[0] += 10 if i == 0 else 14

dash = {
    "uid": "roc-2110", "title": "ROC media engine (ST 2110)", "tags": ["roc", "st2110"],
    "timezone": "browser", "schemaVersion": 41, "version": 1, "refresh": "10s",
    "time": {"from": "now-3h", "to": "now"},
    "templating": {"list": [{
        "name": "input", "label": "Input", "type": "query", "datasource": VM,
        "query": {"query": "label_values(roc_st2110_rx_frames, name)", "refId": "A"},
        "definition": "label_values(roc_st2110_rx_frames, name)",
        "multi": True, "includeAll": True, "allValue": ".*", "refresh": 2, "sort": 3,
        "current": {"text": "All", "value": "$__all"},
    }]},
    "panels": panels,
}
out = os.path.join(sys.argv[1], "deploy", "grafana", "roc-2110-overview.json")
os.makedirs(os.path.dirname(out), exist_ok=True)
with open(out, "w", encoding="utf-8", newline="\n") as f:
    json.dump(dash, f, indent=1)
print(out, len(panels), "panels")
