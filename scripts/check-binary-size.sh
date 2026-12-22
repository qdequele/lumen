#!/usr/bin/env bash
# Fail when a stripped release binary is over the size budget.
#
#   scripts/check-binary-size.sh PATH
#
# One budget for release.yml (both targets) and ci.yml (x86_64, the larger
# one), so a change that goes over it fails on its pull request and not after
# its release is tagged. Raising it is a decision: say why in the CHANGELOG.
set -euo pipefail

MAX_MIB=35

bin="${1:?usage: scripts/check-binary-size.sh PATH}"
[ -f "$bin" ] || { echo "check-binary-size: no file at $bin" >&2; exit 1; }

size=$(wc -c < "$bin" | tr -d '[:space:]')
max=$((MAX_MIB * 1024 * 1024))
echo "binary size: $size bytes (limit $max)"
if [ "$size" -ge "$max" ]; then
  echo "::error::$bin is $size bytes, over the $MAX_MIB MB budget" >&2
  exit 1
fi
