#!/usr/bin/env bash
set -euo pipefail

log=$(mktemp)
trap 'rm -f "$log"' EXIT

# Cargo emits packaging and registry warnings even when verification succeeds.
cargo package --color never "$@" 2>&1 | tee "$log"
if grep -E '^[[:space:]]*warning(\[[^]]+\])?:' "$log"; then
  echo "::error::Cargo emitted warnings while packaging. See the diagnostics above."
  exit 1
fi
