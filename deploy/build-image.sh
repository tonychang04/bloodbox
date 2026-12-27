#!/usr/bin/env bash
# Builds a sandbox image from a folder with a Dockerfile. Needs Docker.
#
#   deploy/build-image.sh NAME FOLDER                 for the Docker backend
#   sudo deploy/build-image.sh NAME FOLDER AGENT OUT  for Firecracker; writes OUT/NAME.ext4
#
# DISK_MB sets the disk size of each Firecracker sandbox (default 4096).
set -euo pipefail

[ $# = 2 ] || [ $# = 4 ] || { echo "usage: build-image.sh NAME FOLDER [AGENT OUT]" >&2; exit 1; }
name=$1
folder=$2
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
docker run --rm --network none --user 0 --entrypoint /bin/sh "bloodbox:$name" -c '
  PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
  for tool in cat hostname install ip ln mkdir mount mountpoint setpriv tini; do
    command -v "$tool" >/dev/null || { echo "the image needs $tool. Start from bloodbox:default to get everything." >&2; exit 1; }
  done'
install -D -m 755 "$agent" "$work/root/usr/local/bin/bloodbox-agent"
install -D -m 755 "$here/bloodbox-init" "$work/root/usr/local/sbin/bloodbox-init"
# Docker manages these files itself, so an exported image has empty ones.
printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' >"$work/root/etc/resolv.conf"
printf '127.0.0.1 localhost sandbox\n' >"$work/root/etc/hosts"
echo sandbox >"$work/root/etc/hostname"

quote() { # for sh. The dot keeps line breaks at the end, which $() would remove.
  local escaped
  escaped=$(printf '%s.' "$1" | sed "s/'/'\\\\''/g")
  printf "'%s'" "${escaped%.}"
}
# Keep the Dockerfile's ENV and WORKDIR. The init script reads these files.
{
  while IFS= read -r -d '' variable; do
    [[ ${variable%%=*} =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
    printf 'export %s=%s\n' "${variable%%=*}" "$(quote "${variable#*=}")"
  done < <(docker image inspect --format '{{range .Config.Env}}{{print . "\x00"}}{{end}}' "bloodbox:$name")
} >"$work/root/etc/bloodbox-env"
{
  workdir=$(docker image inspect --format '{{.Config.WorkingDir}}' "bloodbox:$name")
  workdir=$(quote "${workdir:-/}")
  # Folders in /tmp and /run are hidden by the ones the init script mounts.
  printf '[ -d %s ] || install -d -o 1000 -g 1000 %s\ncd %s\n' "$workdir" "$workdir" "$workdir"
} >"$work/root/etc/bloodbox-workdir"

truncate -s "${DISK_MB:-4096}M" "$work/disk.ext4"
mkfs.ext4 -q -F -m 0 -d "$work/root" "$work/disk.ext4"
mkdir -p "$out"
# Renaming is atomic, so a sandbox never starts from half an image.
cp --sparse=always "$work/disk.ext4" "$out/.$name.tmp"
chmod 644 "$out/.$name.tmp"
mv "$out/.$name.tmp" "$out/$name.ext4"
echo "built $out/$name.ext4"
