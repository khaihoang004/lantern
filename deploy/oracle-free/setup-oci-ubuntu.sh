#!/usr/bin/env bash
set -euo pipefail

# Oracle Cloud Always Free (ARM64 Ampere A1 / Ubuntu) setup for lantern-coord + Zero-Trust UDP Relay :4181
if [[ $EUID -ne 0 ]]; then
  echo "Run as root: sudo bash $0 [/path/to/lantern-coord]"
  exit 1
fi

BIN_PATH="${1:-/usr/local/bin/lantern-coord}"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Binary lantern-coord not found at $BIN_PATH"
  echo "Copy release binary first: sudo install -m 0755 ./lantern-coord /usr/local/bin/lantern-coord"
  exit 1
fi

id -u lantern >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin lantern

# Tune Linux UDP socket buffers for high-throughput P2P relay
cat >/etc/sysctl.d/99-lantern-relay.conf <<'EOF'
net.core.rmem_max=8388608
net.core.wmem_max=8388608
net.core.netdev_max_backlog=16384
EOF
sysctl --system >/dev/null

# Open OCI Ubuntu iptables / ufw for HTTP Signaling (:4180) and Zero-Trust UDP Relay (:4181)
if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
  ufw allow 4180/tcp
  ufw allow 4181/udp
elif command -v iptables >/dev/null 2>&1; then
  iptables -C INPUT -p tcp --dport 4180 -j ACCEPT 2>/dev/null || iptables -I INPUT 5 -p tcp --dport 4180 -j ACCEPT
  iptables -C INPUT -p udp --dport 4181 -j ACCEPT 2>/dev/null || iptables -I INPUT 5 -p udp --dport 4181 -j ACCEPT
fi

install -m 0644 "$(dirname "$0")/lantern-coord.service" /etc/systemd/system/lantern-coord.service
systemctl daemon-reload
systemctl enable --now lantern-coord
systemctl status lantern-coord --no-pager
