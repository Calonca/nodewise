#!/usr/bin/env bash
# Written by nodewise: builds the app's program (its window, with GTK) for `nodewise picture --window`, with the
# build folders and flags of nodewise.toml's [build]. Prints `nodewise: program <path>`.
#   .nodewise/harness/window.sh <package>
set -euo pipefail
. "$(dirname "$0")/gtk.sh"
cargo build -p "$1" --bins --keep-going --features desktop --profile "${NODEWISE_PROFILE:-dev}" \
  --message-format=json-render-diagnostics |
  python3 -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") and "bin" in m["target"]["kind"]:
        print("nodewise: program " + m["executable"])
'
