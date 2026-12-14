#!/usr/bin/env bash
# Build the fixture, boot it on QNX 8.0 in QEMU, and compare what runs with golden.json:
# the paths in the namespace are the hubs of get_qnx_ipc_map, and with the insert-flags
# scenario the client diff_contracts calls Verified is the one that breaks.
# Needs `source qnxsdp-env.sh`, qemu-system-x86_64 and python3.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: run.sh <output directory> [insert-flags]}
scenario=${2:-}
"$here/../build.sh" "$out" $scenario >&2
t=$QNX_TARGET/x86_64
MKIFS_PATH="$out:$t/bin:$t/usr/bin:$t/sbin:$t/usr/sbin:$t/lib:$t/usr/lib:$t/boot/sys" \
  mkifs "$here/image.build" "$out/fixture.ifs" >&2
accel=(); [ -w /dev/kvm ] && accel=(-enable-kvm -cpu host)
log="$out/console.txt"; : > "$log"
qemu-system-x86_64 "${accel[@]}" -m 512 -nographic -no-reboot -nic none \
  -monitor none -serial "file:$log" -kernel "$out/fixture.ifs" &
vm=$!
trap 'kill "$vm" 2>/dev/null || true' EXIT
for _ in $(seq 60); do
  grep -q '=== done' "$log" && break
  kill -0 "$vm" 2>/dev/null || break
  sleep 1
done
sed -i 's|[\x11\r]||g' "$log"
sed -n '/^=== before/,$p' "$log"
python3 - "$here/../golden.json" "$log" "$scenario" <<'PY'
import json, re, sys

golden = json.load(open(sys.argv[1]))
console = open(sys.argv[2]).read()
sections = dict(re.findall(r"^=== (\w+)\n(.*?)(?=^=== )", console, re.M | re.S))
runtime = sorted(line for line in sections["namespace"].split() if line.startswith("/dev/"))
static = sorted(hub["name"] for hub in golden["get_qnx_ipc_map"]["hubs"])
# What each client sends, and what the server read on that path.
sent = {"/dev/sensor": 42, "/dev/name/local/brake": 7}
read = {
    "/dev/sensor": re.search(r"sensor: .*value=(\d+)", sections["clients"]),
    "/dev/name/local/brake": re.search(r"brake: .*value=(\d+)", sections["clients"]),
}
broken = sorted(p for p, m in read.items() if m is None or int(m[1]) != sent[p])
verified = sorted(
    {
        change["endpoint"]["key"].removeprefix("topic:qnx/")
        for change in golden["diff_contracts"]
        if sys.argv[3] and change["class"] == "Verified"
    }
)
print("runtime paths:", runtime)
print("Lain's hubs:  ", static)
print("paths that read a wrong value:", broken)
print("paths Lain calls Verified:    ", verified)
if runtime != static or broken != verified:
    sys.exit("MISMATCH")
print("MATCH")
PY
