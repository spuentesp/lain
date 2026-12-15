#!/usr/bin/env bash
# Compile the QNX fixture with the real toolchain. Needs `source qnxsdp-env.sh`.
# A scenario name replaces msg-contracts with the header in scenarios/<name>.
set -euo pipefail
: "${QNX_HOST:?source qnxsdp-env.sh first}" "${QNX_TARGET:?source qnxsdp-env.sh first}"
here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: build.sh <output directory> [scenario]}
contracts=$here/${2:+scenarios/$2/}msg-contracts
mkdir -p "$out"
for repo in sensor-resmgr brake-client telemetry-client negative-cases; do
  qcc -Vgcc_ntox86_64 -Wall -Wextra -Werror \
    -I "$contracts/include" \
    "$here/$repo/src/main.c" -o "$out/$repo"
done
file "$out"/* 2>/dev/null || ls -l "$out"
