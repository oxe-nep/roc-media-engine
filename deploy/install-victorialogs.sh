#!/usr/bin/env bash
# VictoriaLogs on the engine host, fed by systemd-journal-upload: every
# journald entry (engine, ptp4l, kernel/mlx5, ...) goes to VictoriaLogs.
# Grafana (k3s, deploy/k8s-monitoring-2110.yaml) queries it on :9428; the
# port is limited to the k3s nodes by roc-engine-firewall.service.
#
#   sudo deploy/install-victorialogs.sh            # install / upgrade
#   VL_VERSION=v1.55.0 VL_RETENTION=30d VL_MAX_DISK=50GiB sudo -E deploy/install-victorialogs.sh
set -euo pipefail

VER="${VL_VERSION:-v1.55.0}"
RETENTION="${VL_RETENTION:-30d}"
MAX_DISK="${VL_MAX_DISK:-50GiB}"
DATA=/var/lib/victoria-logs
BASE="https://github.com/VictoriaMetrics/VictoriaLogs/releases/download/${VER}"
TAR="victoria-logs-linux-amd64-${VER}.tar.gz"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
curl -fsSLO "${BASE}/${TAR}"
curl -fsSLO "${BASE}/victoria-logs-linux-amd64-${VER}_checksums.txt"
grep " ${TAR}\$" "victoria-logs-linux-amd64-${VER}_checksums.txt" | sha256sum -c -
tar xzf "$TAR"
install -m 0755 victoria-logs-prod /usr/local/bin/victoria-logs

id victorialogs >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin victorialogs
install -d -o victorialogs -g victorialogs -m 0750 "$DATA"

cat >/etc/systemd/system/victoria-logs.service <<EOF
[Unit]
Description=VictoriaLogs (journald from this host)
After=network-online.target
Wants=network-online.target

[Service]
User=victorialogs
Group=victorialogs
ExecStart=/usr/local/bin/victoria-logs -storageDataPath=${DATA} -retentionPeriod=${RETENTION} -retention.maxDiskSpaceUsageBytes=${MAX_DISK} -httpListenAddr=:9428
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF

# journald -> VictoriaLogs. The uploader keeps its cursor, so a restart
# resumes where it stopped.
DEBIAN_FRONTEND=noninteractive apt-get install -y -q systemd-journal-remote >/dev/null
install -d /etc/systemd/journal-upload.conf.d
cat >/etc/systemd/journal-upload.conf.d/victorialogs.conf <<EOF
[Upload]
URL=http://localhost:9428/insert/journald
EOF

systemctl daemon-reload
systemctl enable --now victoria-logs
systemctl restart victoria-logs
for i in $(seq 1 20); do
  curl -fs http://localhost:9428/health >/dev/null && break
  sleep 0.5
done
systemctl enable systemd-journal-upload
systemctl restart systemd-journal-upload
systemctl --no-pager --lines=0 status victoria-logs systemd-journal-upload | grep -E "Active|Loaded"
