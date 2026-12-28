#!/usr/bin/env bash
# Writes assets.blood from the files that both versions of the website share, because Blood can't include files
# yet. Run it after changing one of them. With --check, it only tells whether assets.blood is up to date.
set -euo pipefail
cd "$(dirname "$0")"
from=../rust/server/src
new=$(mktemp)
trap 'rm -f "$new"' EXIT
{
  echo '/// Made by make-assets.sh from the files of the Rust version. Change those instead.'
  echo 'namespace bloodbox'
  for asset in STYLE=style.css TERMINAL_SCRIPT=assets/terminal.js XTERM_SCRIPT=assets/xterm.js XTERM_FIT_SCRIPT=assets/addon-fit.js XTERM_STYLE=assets/xterm.css; do
    printf '\nconst %s: str = r####"' "${asset%%=*}"
    cat "$from/${asset#*=}"
    printf '"####\n'
  done
} >"$new"
if [ "${1:-}" = --check ]; then cmp "$new" assets.blood && echo "assets.blood is up to date"; else cp "$new" assets.blood; fi
