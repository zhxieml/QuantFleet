#!/usr/bin/env bash
# One-shot bootstrap for a persistent QuantFleet control-plane host (Ubuntu 24.04 x86_64).
# Installs official Docker CE with containerd-snapshotter, verifies cgroup limits, prepares
# /opt/quantfleet/.pumpkin/bin, and prints gateway.private + gateway_dial addresses.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get remove -y -qq docker.io docker-buildx containerd runc 2>/dev/null || true
if ! docker version --format '{{.Server.Version}}' >/dev/null 2>&1; then
  curl -fsSL https://get.docker.com | sh >/tmp/docker_ce_install.log 2>&1
fi

mkdir -p /etc/docker /opt/quantfleet/.pumpkin/bin
cat > /etc/docker/daemon.json <<'EOF'
{
  "features": {
    "containerd-snapshotter": true
  }
}
EOF
systemctl daemon-reload
systemctl reset-failed docker.service docker.socket 2>/dev/null || true
systemctl enable --now containerd.service docker.socket docker.service
sleep 2

echo "=== Docker CE Verification ==="
docker version --format 'Server={{.Server.Version}}'
docker info --format 'Driver={{.Driver}} Mem={{.MemoryLimit}} Swap={{.SwapLimit}} Cfs={{.CPUCfsQuota}} Cpuset={{.CPUSet}} Pids={{.PidsLimit}}'

VPC_IP=$(ip -4 -o addr show dev eth0 | awk '{print $4}' | cut -d/ -f1 | head -n 1)
PUB_IP=$(curl -fsS --max-time 3 http://100.100.100.200/latest/meta-data/eipv4 2>/dev/null || echo "<CONTROL_PLANE_EIP>")
echo ""
echo "Ready! Copy pumpkin, sandboxd, and buildifier into /opt/quantfleet/.pumpkin/bin/ and set:"
echo "  [gateway] private = \"${VPC_IP}:7433\""
echo "  [providers.remote_compute.aliyun] gateway_dial = \"${PUB_IP}:7433\""
