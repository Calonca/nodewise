#!/usr/bin/env bash
# Builds the calculator's GTK 4 window (target/fast/calc). It needs GTK 4's development files
# (pkg-config finds `gtk4`): libgtk-4-dev on Debian and Ubuntu, gtk4-devel on Fedora.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --profile fast -p calc-app --bin calc "$@"
ls -l "$CARGO_TARGET_DIR/fast/calc"
