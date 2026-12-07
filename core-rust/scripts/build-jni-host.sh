#!/usr/bin/env bash
# Build the host (macOS/Linux) JNI shared library (libdc_core.dylib / libdc_core.so)
# using the exact same cargo invocation as core-rust/scripts/host-smoke.sh.
# Prints the built library path on stdout; callers can point JVM's java.library.path
# at its parent directory (core-rust/target/debug).
# The repository path may contain spaces: every path below is quoted on purpose.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cargo build --manifest-path "$ROOT/Cargo.toml" -p native-bindings

case "$(uname -s)" in
  Darwin) LIB="$ROOT/target/debug/libdc_core.dylib" ;;
  *)      LIB="$ROOT/target/debug/libdc_core.so" ;;
esac

if [[ ! -f "$LIB" ]]; then
  echo "ERROR: expected native library not found at $LIB" >&2
  exit 1
fi

echo "$LIB"
