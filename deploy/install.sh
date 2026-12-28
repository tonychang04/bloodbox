#!/usr/bin/env bash
# Installs bloodbox with the Firecracker backend on Debian or Ubuntu. Safe to run again to upgrade.
#
#   cd rust && cargo build --release -p bloodbox
#   rustup target add "$(uname -m)-unknown-linux-musl"
#   cargo build --release -p bloodbox-agent --target "$(uname -m)-unknown-linux-musl"
#   sudo ../deploy/install.sh
set -euo pipefail

firecracker_version=v1.19.0
kernel_base=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/20261223-b7cee793f541-0
kernel=vmlinux-6.18.65
arch=$(uname -m)
case $arch in
  x86_64)
    firecracker_sha=400ed33374acad0ab938d0462bfcc4b86a972ea0ae36c8caaab2cf9dc9df5d4a
    kernel_sha=bb7efee17a28f5b360fc7e60f25e5cc74b0cf12106e6aee05e9b6193b9028569 ;;
  aarch64)
    firecracker_sha=73ff6d342a3a318c8c233325dbcbc422ee40713ea174d53c190bf76cd2f6d19d
    kernel_sha=9eb3a710ba2a82a51049c0fd0493b0178fb4073c3d8996fb01cbf1efc193a6dc ;;
  *) echo "bloodbox needs an x86_64 or aarch64 machine, not $arch" >&2; exit 1 ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
if [ -x "$root/bin/bloodbox" ]; then
  # A download with ready-made programs.
  server=$root/bin/bloodbox agent=$root/bin/bloodbox-agent
else
  server=$root/rust/target/release/bloodbox
  agent=$root/rust/target/$arch-unknown-linux-musl/release/bloodbox-agent
fi
# Set these to install the Blood version instead.
server=${BLOODBOX_SERVER:-$server}
agent=${BLOODBOX_AGENT_BINARY:-$agent}
data=/var/lib/bloodbox

fail() { echo "install: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || fail "run this with sudo"
[ -e /dev/kvm ] || fail "/dev/kvm is missing. This machine doesn't support KVM, or it's turned off."
for binary in "$server" "$agent"; do
  [ -x "$binary" ] || fail "$binary is missing. Build bloodbox first (see the top of this file)."
done
# Before anything is replaced: a download for another kind of processor doesn't start here.
"$server" help >/dev/null 2>&1 || fail "$server doesn't run on this machine ($arch)"
for tool in curl docker nft mkfs.ext4 openssl setpriv; do
  command -v "$tool" >/dev/null || fail "$tool is missing. Try: apt install curl docker.io e2fsprogs nftables openssl util-linux"
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
download() { # url, sha256, file
  curl -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum --check --quiet || fail "$1 has the wrong checksum"
}

echo "Installing Firecracker $firecracker_version"
name=firecracker-$firecracker_version-$arch
download "https://github.com/firecracker-microvm/firecracker/releases/download/$firecracker_version/$name.tgz" "$firecracker_sha" "$work/firecracker.tgz"
tar -xzf "$work/firecracker.tgz" -C "$work"
install -m 755 "$work/release-$firecracker_version-$arch/$name" /usr/local/bin/firecracker

echo "Installing bloodbox"
getent group kvm >/dev/null || groupadd --system kvm
id bloodbox >/dev/null 2>&1 || useradd --system --home-dir "$data" --shell /usr/sbin/nologin bloodbox
install -d -m 755 /usr/local/lib/bloodbox
install -d -m 750 -o bloodbox -g bloodbox "$data"
install -d -m 755 "$data/images"
install -m 755 "$server" /usr/local/bin/bloodbox
install -m 755 "$root/deploy/network.sh" /usr/local/lib/bloodbox/network.sh
download "$kernel_base/$arch/$kernel" "$kernel_sha" "$work/vmlinux"
install -m 644 "$work/vmlinux" "$data/vmlinux"

echo "Building the default image"
"$root/deploy/build-image.sh" default "$root/images/default" "$agent" "$data/images"

if [ ! -e /etc/bloodbox/bloodbox.env ]; then
  install -d -m 755 /etc/bloodbox
  install -m 600 /dev/null /etc/bloodbox/bloodbox.env
  cat >/etc/bloodbox/bloodbox.env <<CONFIG
BLOODBOX_API_KEY=$(openssl rand -hex 32)
BLOODBOX_BACKEND=firecracker
BLOODBOX_DATA=$data
BLOODBOX_DB=$data/bloodbox.db
BLOODBOX_MAX_SANDBOXES=5
CONFIG
fi

# Some systems only let root use KVM.
echo 'KERNEL=="kvm", GROUP="kvm", MODE="0660"' >/etc/udev/rules.d/99-bloodbox-kvm.rules
udevadm control --reload && udevadm trigger --name-match=kvm && udevadm settle

install -m 644 "$root/deploy/bloodbox.service" "$root/deploy/bloodbox-network.service" /etc/systemd/system/
systemctl daemon-reload
systemctl enable --quiet bloodbox-network bloodbox
systemctl restart bloodbox-network bloodbox

port=$(sed -n 's/^BLOODBOX_PORT=//p' /etc/bloodbox/bloodbox.env | tail -1)
url=http://127.0.0.1:${port:-8080}
for _ in $(seq 50); do
  if systemctl is-active --quiet bloodbox && curl -fs -m 2 -o /dev/null "$url/healthz"; then
    echo "bloodbox is running on $url"
    echo "Your API key is in /etc/bloodbox/bloodbox.env"
    exit 0
  fi
  sleep 0.2
done
journalctl -u bloodbox -u bloodbox-network -n 30 --no-pager >&2
fail "bloodbox did not start"
