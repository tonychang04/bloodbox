#!/usr/bin/env bash
# Builds a sandbox image from a folder with a Dockerfile. Needs Docker.
#
#   deploy/build-image.sh NAME FOLDER                 for the Docker backend
#   sudo deploy/build-image.sh NAME FOLDER AGENT OUT  for Firecracker; writes OUT/NAME.ext4
#
# DISK_MB sets the disk size of each Firecracker sandbox (default 4096).
set -euo pipefail

name=${1:?usage: build-image.sh NAME FOLDER [AGENT OUT]}
folder=${2:?usage: build-image.sh NAME FOLDER [AGENT OUT]}
here=$(cd "$(dirname "$0")" && pwd)
[[ $name =~ ^[a-z0-9][a-z0-9-]{0,39}$ ]] || { echo "NAME must be lowercase letters, digits and hyphens" >&2; exit 1; }

docker build --tag "bloodbox:$name" "$folder"
[ $# -gt 2 ] || exit 0

agent=$3
out=$4
work=$(mktemp -d)
container=
trap '[ -z "$container" ] || docker rm --force "$container" >/dev/null; rm -rf "$work"' EXIT

mkdir "$work/root"
container=$(docker create "bloodbox:$name")
docker export "$container" | tar -x --numeric-owner -C "$work/root"
install -D -m 755 "$agent" "$work/root/usr/local/bin/bloodbox-agent"
install -D -m 755 "$here/bloodbox-init" "$work/root/usr/local/sbin/bloodbox-init"
# Docker manages these files itself, so an exported image has empty ones.
printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' >"$work/root/etc/resolv.conf"
printf '127.0.0.1 localhost sandbox\n' >"$work/root/etc/hosts"
echo sandbox >"$work/root/etc/hostname"

truncate -s "${DISK_MB:-4096}M" "$work/disk.ext4"
mkfs.ext4 -q -F -m 0 -d "$work/root" "$work/disk.ext4"
mkdir -p "$out"
# Renaming is atomic, so a sandbox never starts from half an image.
cp --sparse=always "$work/disk.ext4" "$out/.$name.tmp"
chmod 644 "$out/.$name.tmp"
mv "$out/.$name.tmp" "$out/$name.ext4"
echo "built $out/$name.ext4"
