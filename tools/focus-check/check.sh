#!/usr/bin/env bash
# A window on the first of two outputs stays activated, and looks the same, while a clear
# overlay on every output holds the keyboard, as a capture overlay does. The overlay gets
# Esc, and the keys typed the moment it is gone reach the window, though the pointer was
# left on the second output. The same once an overlay unmaps or hides instead, and once a
# popup of a bar that never takes the keyboard closes, as a panel popover does. A paste typed
# the moment a screenshot's flash lets go of the keyboard finds the picture just copied, and so
# does a read of the copy's own offer once the compositor keeps the picture itself. An app that
# asks for the clipboard after it has the keyboard is told what is on it. A window that opens while
# an overlay keeps the keys for the one under it gets those typed from then on. Runs CC_BIN in
# tools/headless.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/focus-check.XXXXXX")}
export CC_OUTPUTS=2 CC_SIZE=${CC_SIZE:-2560x800}
bin=${FOCUS_CHECK:-$here/target/debug/focus-check}
[ -n "${FOCUS_CHECK:-}" ] || cargo build --quiet --manifest-path "$here/Cargo.toml"
# shellcheck source=tools/headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
"$hl" up >/dev/null
trap '"$hl" down' EXIT
half=$((${CC_SIZE%x*} / 2)) height=${CC_SIZE#*x}
xdisplay=$(cat "$CC_STATE/display")
[ -n "$xdisplay" ] && [ "$xdisplay" != "${DISPLAY:-}" ] || { echo "focus-check: no private X display" >&2; exit 1; }
fail=0

# saw LOG LINE [N]: the client printed LINE, N times, within ten seconds.
saw() {
	for _ in $(seq 100); do [ "$(grep -cx "$2" "$1")" -ge "${3:-1}" ] && return 0; sleep 0.1; done
	return 1
}
# gone LOG LINE: as saw, without sleeping, so that keys typed next land within milliseconds,
# well before the compositor's next focus refresh (up to 150 ms away).
gone() {
	local end=$((SECONDS + 10))
	until grep -qx "$2" "$1"; do [ "$SECONDS" -lt "$end" ] || return 1; done
}
# Straight to the nested X server: headless.sh would add its own start-up time.
typed() { DISPLAY=$xdisplay xdotool key "$@"; }
now() { date +%s%3N; }
# Logs are named by start time; the window keeps writing to its own, so not by mtime.
latest() { ls "$CC_STATE"/client-focus-check-*.log | sort | tail -n1; }
# arrived KEY WHAT MS: the window got KEY, typed within MS ms of WHAT.
arrived() {
	saw "$window" "key $1" ||
		{ echo "FAIL: the window lost a key typed within $3 ms of $2" >&2; fail=1; }
}

# A window opens on the output under the pointer.
"$hl" move $((half / 4)) $((height - 40))
"$hl" run "$bin" window >/dev/null
window=$(latest)
saw "$window" "activated true" || { echo "focus-check: the window never activated" >&2; exit 1; }
# Past the open animation: the picture has stayed the same for a second.
same=0
for _ in $(seq 60); do
	"$hl" shot "$CC_STATE/before.ppm"
	if cmp -s "$CC_STATE/before.ppm" "$CC_STATE/last.ppm"; then same=$((same + 1)); else same=0; fi
	[ "$same" -lt 5 ] || break
	cp "$CC_STATE/before.ppm" "$CC_STATE/last.ppm"
	sleep 0.2
done
[ "$same" -ge 5 ] || { echo "focus-check: the window never came to rest" >&2; exit 1; }

"$hl" run "$bin" overlay >/dev/null
sleep 0.2
overlay=$(latest)
saw "$overlay" "keyboard enter" || { echo "focus-check: the overlay never got the keyboard" >&2; exit 1; }
sleep 1
"$hl" shot "$CC_STATE/overlay.ppm"
if sed -n '/^activated true$/,$p' "$window" | grep -qx "activated false"; then
	echo "FAIL: the window was deactivated under the overlay" >&2
	fail=1
fi
changed=$("$bin" diff "$CC_STATE/before.ppm" "$CC_STATE/overlay.ppm" "$half")
if [ "$changed" != 0 ]; then
	echo "FAIL: $changed pixels of the first output changed under the clear overlay" >&2
	fail=1
fi

# The overlay over the window takes the keyboard, so it closes first, while the one on the
# second output is still up. Then the pointer rests there, as after picking an area.
"$hl" click $((half / 2)) $((height / 2))
"$hl" move $((half + half / 2)) $((height / 2))
typed Escape
gone "$overlay" exit || { echo "focus-check: the overlay did not leave" >&2; exit 1; }
t0=$(now)
typed a
t1=$(now)
saw "$overlay" "key 1" || { echo "FAIL: the overlay did not get Esc" >&2; fail=1; }
arrived 30 "the overlay left" $((t1 - t0))

# An overlay that unmaps, attaching no buffer, rather than going away.
"$hl" run "$bin" overlay unmap >/dev/null
sleep 0.2
unmapped=$(latest)
saw "$unmapped" "keyboard enter" || { echo "focus-check: the second overlay never got the keyboard" >&2; exit 1; }
typed Escape
gone "$unmapped" unmapped || { echo "focus-check: the second overlay did not unmap" >&2; exit 1; }
t0=$(now)
typed b
t1=$(now)
arrived 48 "the overlay unmapped" $((t1 - t0))

# An overlay that hides and lets go of the keyboard, as the launcher does on Esc; it stays on
# screen for its close animation.
"$hl" run "$bin" overlay hide >/dev/null
sleep 0.2
hidden=$(latest)
saw "$hidden" "keyboard enter" || { echo "focus-check: the third overlay never got the keyboard" >&2; exit 1; }
typed Escape
gone "$hidden" hidden || { echo "focus-check: the third overlay did not hide" >&2; exit 1; }
t0=$(now)
typed d
t1=$(now)
arrived 32 "the overlay hid" $((t1 - t0))

# An overlay that copies a picture and stays up without the keyboard, as a screenshot's flash.
"$hl" run "$bin" overlay flash >/dev/null
sleep 0.2
flash=$(latest)
saw "$flash" "keyboard enter" || { echo "focus-check: the flash never got the keyboard" >&2; exit 1; }
sleep 0.5
typed Escape
gone "$flash" flashing || { echo "focus-check: the flash kept the keyboard" >&2; exit 1; }
t0=$(now)
typed v
t1=$(now)
arrived 47 "the flash let go" $((t1 - t0))
offered=$(grep '^offered' "$window" | tail -n1)
if [ "$offered" != "offered image/png" ] || ! grep -qx "paste image/png" "$window"; then
	echo "FAIL: the keyboard came back with '$offered', and a paste found '$(grep '^paste' "$window")'" >&2
	fail=1
fi
sleep 1
# The compositor's own copy has replaced the overlay's by now, but an app that is slow to hear
# of it still reads the first offer.
typed r
saw "$window" "read 6" ||
	{ echo "FAIL: a read of the replaced copy's offer gave '$(grep '^read' "$window")'" >&2; fail=1; }

# A surface that took the keyboard on demand and stays up without it, as a panel does when it
# folds to a pill. It covers the screen, so it goes before the next step.
"$hl" run "$bin" overlay fold >"$CC_STATE/fold.pid"
sleep 0.2
fold=$(latest)
saw "$fold" "keyboard enter" || { echo "focus-check: the folding surface never got the keyboard" >&2; exit 1; }
typed Escape
gone "$fold" folded || { echo "focus-check: the surface did not fold" >&2; exit 1; }
t0=$(now)
typed f
t1=$(now)
arrived 33 "the surface folded" $((t1 - t0))
# Its group: the harness may run it inside bwrap.
kill -TERM -- "-$(tail -n1 "$CC_STATE/fold.pid")"
sleep 0.5

# A bar on the first output; a click on it opens a popup with the keyboard.
"$hl" move $((half / 4)) $((height / 2))
"$hl" run "$bin" popup >/dev/null
sleep 0.2
bar=$(latest)
saw "$bar" "bar up" || { echo "focus-check: the bar never showed" >&2; exit 1; }
sleep 0.5
"$hl" click $((half / 2)) $((height - 20))
saw "$bar" "keyboard enter" || { echo "focus-check: the popup never got the keyboard" >&2; exit 1; }
typed Escape
gone "$bar" closed || { echo "focus-check: the popup did not close" >&2; exit 1; }
t0=$(now)
typed c
t1=$(now)
arrived 46 "the popup closed" $((t1 - t0))
if grep -qx "key 46" "$bar"; then
	echo "FAIL: the bar got a key typed after its popup closed" >&2
	fail=1
fi

# A second window that asks for the clipboard only once it has the keyboard.
"$hl" run "$bin" window late >/dev/null
sleep 0.2
late=$(latest)
saw "$late" "keyboard enter" || { echo "focus-check: the late window never got the keyboard" >&2; exit 1; }
# Past the compositor's next focus refresh, which would offer them on its own.
sleep 0.5
typed l
for offered in "late clipboard image/png" "late primary text/plain"; do
	saw "$late" "$offered" ||
		{ echo "FAIL: no '$offered' for devices bound after the keyboard came" >&2; fail=1; }
done

# An overlay that keeps the keys until its picture is copied, and a window that opens meanwhile, on
# the second output: its desktop is empty, so the window comes to the front by itself.
"$hl" move $((half + half / 2)) $((height / 2))
"$hl" run "$bin" overlay keep >/dev/null
sleep 0.2
keep=$(latest)
saw "$keep" "keyboard enter" || { echo "focus-check: the last overlay never got the keyboard" >&2; exit 1; }
sleep 0.5
typed Escape
gone "$keep" keeping || { echo "focus-check: the overlay does not keep the keys" >&2; exit 1; }
"$hl" run "$bin" window late >/dev/null
sleep 0.2
meanwhile=$(latest)
saw "$meanwhile" "activated true" || { echo "FAIL: the window that opened is not the active one" >&2; fail=1; }
typed c
saw "$meanwhile" "keyboard enter" || { echo "FAIL: the window that opened never got the keyboard" >&2; fail=1; }
saw "$meanwhile" "key 46" ||
	{ echo "FAIL: what was typed for a window that opened under a capture overlay is lost" >&2; fail=1; }

[ "$fail" = 0 ] || exit 1
echo "focus under an overlay: ok"
