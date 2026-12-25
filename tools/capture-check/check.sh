#!/usr/bin/env bash
# A panel-like layer bar and a window stay in a full-screen capture, and a drawer on the overlay
# layer that marked itself, as GameFrame's quick settings do for their own screenshot, is left
# out of it while it stays on screen. Once unmarked, without the mark, or from a client that
# never binds the global, the drawer is captured. The picture of one window has all its pixels on
# a scaled display, whether an app takes it, the window's own command does, or it stands for a
# recording. Runs CC_BIN in tools/headless.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
# shellcheck source=tools/headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
xwd=${XWD:-$(command -v xwd || true)}
[ -n "$xwd" ] || { echo "check: needs xwd (set XWD) to read the nested screen" >&2; exit 1; }
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/capture-check.XXXXXX")}
cargo build --quiet --manifest-path "$here/Cargo.toml"
bin=$here/target/debug/capture-check
"$hl" up >/dev/null
trap '"$hl" down' EXIT
drawer=$((240 * 64))

# check NAME DRAWER_PIXELS_IN_CAPTURE [show args]
check() {
	local name=$1 want=$2 log shot screen
	shift 2
	"$hl" run "$bin" show "$@" >/dev/null
	log=$(ls -t "$CC_STATE"/client-capture-check-*.log | head -n1)
	for _ in $(seq 100); do grep -q ready "$log" && break; sleep 0.1; done
	grep -q ready "$log" || { echo "$name: the client never drew" >&2; cat "$log" >&2; exit 1; }
	# Past the open animations: a capture taken during one holds blended colours.
	sleep 1
	"$hl" shot "$CC_STATE/$name.ppm"
	DISPLAY=$(cat "$CC_STATE/display") "$xwd" -root -silent >"$CC_STATE/$name.xwd"
	pkill -f "$bin show" || true
	sleep 0.3
	shot=$("$bin" count "$CC_STATE/$name.ppm")
	screen=$("$bin" count "$CC_STATE/$name.xwd")
	echo "$name: capture $shot; screen $screen"
	[[ $shot =~ ^bar=[1-9][0-9]*\ window=[1-9][0-9]*\ drawer=$want$ ]] || { echo "$name: FAILED (capture)" >&2; exit 1; }
	[[ $screen == *" drawer=$drawer" ]] || { echo "$name: FAILED (screen)" >&2; exit 1; }
}

check excluded 0 --exclude
check unmarked "$drawer" --exclude --unmark
check flagless "$drawer"
check no-global "$drawer" --exclude --no-global
echo "capture exclusion: ok"

# picture SCALE [--cursor]: the picture a window takes of itself has every pixel it drew, and the
# pointer where it is on the window.
picture() {
	local scale=$1 log said left top x y
	shift
	"$hl" scale "$scale"
	sleep 1
	"$hl" run "$bin" picture "$@" >/dev/null
	log=$(ls -t "$CC_STATE"/client-capture-check-*.log | head -n1)
	for i in $(seq 100); do
		grep -q "^picture" "$log" && break
		# Down the middle of the screen, until the pointer is on the window.
		[ $# = 0 ] || [ $((i % 10)) != 5 ] || "$hl" move 960 $((50 + i * 10))
		sleep 0.1
	done
	sleep 0.2
	said=$(cat "$log")
	echo "at $scale: $said"
	[[ $said =~ ^picture\ ([0-9x]+),\ window\ ([0-9x]+),\ ([0-9]+) ]] || { echo "at $scale: FAILED (no picture)" >&2; exit 1; }
	[ "${BASH_REMATCH[1]}" = "${BASH_REMATCH[2]}" ] || { echo "at $scale: FAILED (size)" >&2; exit 1; }
	if [ $# = 0 ]; then
		[ "${BASH_REMATCH[3]}" = 0 ] || { echo "at $scale: FAILED (not sharp)" >&2; exit 1; }
		return
	fi
	[[ $said =~ drawn\ ([0-9]+),([0-9]+),\ pointer\ ([0-9]+),([0-9]+) ]]
	left=${BASH_REMATCH[1]} top=${BASH_REMATCH[2]} x=${BASH_REMATCH[3]} y=${BASH_REMATCH[4]}
	# The image begins up to its hotspot before the pointer.
	[ $((x - left)) -ge -4 ] && [ $((x - left)) -le 24 ] && [ $((y - top)) -ge -4 ] && [ $((y - top)) -le 24 ] ||
		{ echo "at $scale: FAILED (pointer)" >&2; exit 1; }
}

for scale in 1 1.5 2; do
	picture "$scale"
	picture "$scale" --cursor
done
echo "window pictures: ok"

# from_command WORDS FOLDER: runs the window's command WORDS finds, and checks the picture it leaves in
# FOLDER against the pixels the window drew.
from_command() {
	local png="" size
	"$hl" key super+k
	sleep 1
	"$hl" type "$1"
	sleep 0.5
	"$hl" key Return
	for _ in $(seq 100); do
		png=$(find "$2" -name '*.png' -newer "$log" -size +0 2>/dev/null | head -n1)
		[ -z "$png" ] || break
		sleep 0.1
	done
	[ -n "$png" ] || { echo "at $scale: FAILED ($1 left no picture)" >&2; exit 1; }
	# A PNG's width and height are the two big-endian numbers from byte 16 on.
	size=$(od -An -tu1 -j16 -N8 "$png" | awk '{ print $3 * 256 + $4 "x" $7 * 256 + $8 }')
	echo "at $scale: $1 $size, window $want"
	[ "$size" = "$want" ] || { echo "at $scale: FAILED ($1)" >&2; exit 1; }
}

for scale in 1 1.5 2; do
	"$hl" scale "$scale"
	sleep 1
	"$hl" run "$bin" picture --stay >/dev/null
	log=$(ls -t "$CC_STATE"/client-capture-check-*.log | head -n1)
	for _ in $(seq 100); do grep -q "^window" "$log" && break; sleep 0.1; done
	want=$(sed -n 's/^window //p' "$log")
	[ -n "$want" ] || { echo "at $scale: the window never drew" >&2; exit 1; }
	sleep 1
	from_command "screenshot window" "$CC_STATE/home"
	from_command "record window" "$(cat "$CC_STATE/runtime")/cosmic-comp-posters"
	pkill -f "$bin picture --stay" || true
	sleep 0.3
done
echo "window commands: ok"
