#!/usr/bin/env bash
# Prepares the network for Firecracker sandboxes. Runs as root when the machine boots.
#
# Each slot gets one network device and four addresses from 172.30.0.0/16, which must match
# rust/server/src/firecracker.rs. Sandboxes can reach the internet, but not this machine, other
# sandboxes, private networks or cloud metadata.
set -euo pipefail

user=${BLOODBOX_USER:-bloodbox}
slots=${BLOODBOX_MAX_SANDBOXES:-5}
if ! [[ $slots =~ ^[0-9]{1,5}$ ]] || ((10#$slots < 1 || 10#$slots > 16384)); then
  echo "BLOODBOX_MAX_SANDBOXES must be from 1 to 16384" >&2
  exit 1
fi
slots=$((10#$slots)) # Otherwise, a leading zero would mean octal.

for ((slot = 0; slot < slots; slot++)); do
  device=bloodbox$slot
  first=$((slot * 4))
  if [ ! -e "/sys/class/net/$device" ]; then ip tuntap add dev "$device" mode tap user "$user"; fi
  sysctl -q -w "net.ipv6.conf.$device.disable_ipv6=1"
  ip addr replace "172.30.$((first / 256)).$((first % 256 + 1))/30" dev "$device"
  ip link set "$device" up
done
sysctl -q -w net.ipv4.ip_forward=1

nft -f - <<'RULES'
table inet bloodbox
delete table inet bloodbox
table inet bloodbox {
  chain input {
    type filter hook input priority filter - 10;
    iifname "bloodbox*" drop
  }
  chain forward {
    type filter hook forward priority filter - 10;
    iifname "bloodbox*" jump from_sandbox
    oifname "bloodbox*" ct state != { established, related } drop
  }
  set connections {
    type ipv4_addr
    flags dynamic, timeout
    timeout 1m
  }
  chain from_sandbox {
    # A sandbox can't pretend to have another address.
    fib saddr . iif oif missing drop
    oifname "bloodbox*" drop
    ip daddr {
      0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12,
      192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/4, 240.0.0.0/4
    } drop
    meta nfproto ipv6 drop
    tcp dport { 25, 465, 587 } drop
    ct state new update @connections { ip saddr limit rate over 200/second burst 400 packets } drop
  }
  chain postrouting {
    type nat hook postrouting priority srcnat;
    ip saddr 172.30.0.0/16 oifname != "bloodbox*" masquerade
  }
}
RULES

# Docker drops forwarded traffic by default, so let sandboxes through its chain. The rules above
# still decide what they can reach.
if iptables -n -L DOCKER-USER >/dev/null 2>&1; then
  for direction in "-i" "-o"; do
    iptables -C DOCKER-USER "$direction" bloodbox+ -j ACCEPT 2>/dev/null || iptables -I DOCKER-USER "$direction" bloodbox+ -j ACCEPT
  done
fi
