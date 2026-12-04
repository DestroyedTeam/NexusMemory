#!/usr/bin/env bash
set -euo pipefail

if [[ -n "${NMS_BIN:-}" && -x "${NMS_BIN}" ]]; then
  exec "${NMS_BIN}" "$@"
fi

if [[ -n "${NEXUS_MEMORY_SYSTEM_BIN:-}" && -x "${NEXUS_MEMORY_SYSTEM_BIN}" ]]; then
  exec "${NEXUS_MEMORY_SYSTEM_BIN}" "$@"
fi

if [[ -x "/Applications/Nexus Memory System.app/Contents/Resources/bin/nexus-memory-system" ]]; then
  exec "/Applications/Nexus Memory System.app/Contents/Resources/bin/nexus-memory-system" "$@"
fi

if command -v nexus-memory-system >/dev/null 2>&1; then
  exec nexus-memory-system "$@"
fi

if command -v nms >/dev/null 2>&1; then
  exec nms "$@"
fi

echo "nexus-memory-system (nms) CLI binary not found (install Nexus Memory System.app or put nexus-memory-system / nms on PATH, or set NMS_BIN)" >&2
exit 127
