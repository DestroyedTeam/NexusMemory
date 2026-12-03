#!/usr/bin/env bash
set -euo pipefail

if [[ -n "${NEXUS_BIN:-}" && -x "${NEXUS_BIN}" ]]; then
  exec "${NEXUS_BIN}" "$@"
fi

if [[ -x "/Applications/Nexus Memory.app/Contents/Resources/bin/nexus" ]]; then
  exec "/Applications/Nexus Memory.app/Contents/Resources/bin/nexus" "$@"
fi

if command -v nexus >/dev/null 2>&1; then
  exec nexus "$@"
fi

echo "nexus CLI binary not found (install Nexus Memory.app or put nexus on PATH, or set NEXUS_BIN)" >&2
exit 127
