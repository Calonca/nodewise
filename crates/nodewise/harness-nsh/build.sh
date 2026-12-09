#!/usr/bin/env bash
# Written by nodewise: builds the UI harness and its painter (the GTK 4 stage that draws pictures) and
# copies them to .nodewise/bin/. nodewise runs it from the project's root with the build folders and flags of
# nodewise.toml's [build]. GTK 4's development files are the system's, or (on Fedora, without them)
# unpacked once per machine (gtk.sh; nothing is installed), so the painter links on a machine that has
# only the GTK runtime.
set -euo pipefail
. "$(dirname "$0")/gtk.sh"
mkdir -p .nodewise/bin
cargo build --manifest-path .nodewise/harness/Cargo.toml --profile "${NODEWISE_PROFILE:-dev}" --features paint --bins --keep-going \
  --message-format=json-render-diagnostics "$@" |
  python3 -c '
import json, shutil, sys
deps = 0
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") != "compiler-artifact": continue
    if not m.get("fresh") and not m["package_id"].startswith("path+"): deps += 1
    exe = m.get("executable")
    if exe and m["target"]["name"] in ("nodewise-harness", "nodewise-painter"):
        shutil.copy2(exe, ".nodewise/bin/" + m["target"]["name"] + ".new")
print(f"nodewise: built {deps} dependencies")
'
for b in nodewise-harness nodewise-painter; do mv -f ".nodewise/bin/$b.new" ".nodewise/bin/$b"; done
