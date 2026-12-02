#!/usr/bin/env bash
# A window with more commands than the screen can list opens the palette, as an app's Ctrl+K
# does. The shots show the card within the output with its search row on top, then after a
# wheel, Page Down and Down. Fails unless every row the keys reach runs. Runs CC_BIN in
# tools/headless; shots land in OUT (default CC_STATE).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/palette-check.XXXXXX")}
out=${OUT:-$CC_STATE}
mkdir -p "$out"
cargo build --quiet --manifest-path "$here/Cargo.toml"
bin=$here/target/debug/palette-check
# A client lands in its workspace slice's realm, shown only while a registry calls it active.
ws=$(grep -o 'workspace-[A-Za-z0-9_-]*\.slice' /proc/self/cgroup | tail -n1 | sed 's/^workspace-//; s/\.slice$//' || true)
if [ -n "$ws" ]; then
	reg=${GRANTS_CHECK:-}
	if [ -z "$reg" ]; then
		cargo build --quiet --manifest-path "$here/../grants-check/Cargo.toml"
		reg=$here/../grants-check/target/debug/grants-check
	fi
	export CC_BUS_SERVICE="exec '$reg' registry allow '$ws' none ''" COSMIC_WORKSPACES=1
fi
"$hl" up >/dev/null
trap '"$hl" down' EXIT

saw() { for _ in $(seq 100); do grep -qx "$2" "$1" && return 0; sleep 0.1; done; return 1; }
"$hl" run "$bin" "${COMMANDS:-60}" ${MAXIMIZED:+--maximized} >/dev/null
sleep 0.3
log=$(ls -t "$CC_STATE"/client-palette-check-*.log | head -n1)
saw "$log" mapped || { echo "palette-check: the window never mapped" >&2; exit 1; }
saw "$log" "keyboard enter" || { echo "palette-check: the window never got the keyboard" >&2; exit 1; }
size=${CC_SIZE:-1920x1080}
width=${size%x*} height=${size#*x}
# Keep the pointer off the card until the wheel step.
"$hl" move 20 $((height - 20))
"$hl" key p
saw "$log" palette || { echo "palette-check: P never reached the window" >&2; exit 1; }
sleep 1
"$hl" shot "$out/open.png"
# Button 5 is a notch of the wheel down, over the card under the window's top.
for _ in 1 2 3 4 5; do "$hl" click $((width / 2)) $((height / 3)) 5; done
sleep 0.6
"$hl" shot "$out/wheel.png"
"$hl" move 20 $((height - 20))
"$hl" key Next Next
sleep 0.6
"$hl" shot "$out/page-down.png"
"$hl" key Down Down Down
sleep 0.6
"$hl" shot "$out/down.png"
"$hl" key Return
saw "$log" "invoke check\.command-[0-9]*" || true
grep '^invoke ' "$log" || { echo "palette-check: Enter ran nothing" >&2; exit 1; }
echo "palette check: ok ($out)"
