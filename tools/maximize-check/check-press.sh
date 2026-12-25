#!/usr/bin/env bash
# What a press lands on is held until it is over. The press that closes a menu drags the window it
# lands on by its title bar. A press that is over before its move or resize begins, as a flick on a
# busy computer is, leaves the window where it is: on its title bar, at its edge, with Super, and
# on a window that asks to be moved. It would hang on the pointer until the next click. Runs CC_BIN
# in tools/headless; needs foot.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/press-check.XXXXXX")}
export CC_SIZE=1280x800
bin=${MAXIMIZE_CHECK:-$here/target/debug/maximize-check}
menu=${FOCUS_CHECK:-$here/../focus-check/target/debug/focus-check}
[ -n "${MAXIMIZE_CHECK:-}" ] || cargo build --quiet --manifest-path "$here/Cargo.toml"
[ -n "${FOCUS_CHECK:-}" ] || cargo build --quiet --manifest-path "$here/../focus-check/Cargo.toml"
# shellcheck source=tools/headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
trap '"$hl" down' EXIT
fail=0

xdo() { DISPLAY=$(cat "$CC_STATE/display") xdotool "$@"; }
# where: `X Y W H` of the blue window, on screen.
where() { "$hl" shot "$CC_STATE/shot.ppm"; "$bin" rect "$CC_STATE/shot.ppm"; }
FAIL() { echo "FAIL $1: $2"; fail=1; cp "$CC_STATE/shot.ppm" "$CC_STATE/fail-${1// /-}.ppm"; }

# stays NAME X Y X2 Y2 [asks]: a press that goes from one place to the other is over before the
# compositor moves the window, and leaves it as it was, wherever the pointer goes then. For a
# window that `asks` to be moved, the compositor hears of the press first.
stays() {
	local before after comp
	comp=$(tail -n1 "$CC_STATE/comp.pid")
	"$hl" move "$2" "$3"
	sleep 0.5
	before=$(where)
	[ -z "${6:-}" ] || { xdo mousedown 1; sleep 0.5; }
	kill -STOP "$comp"
	[ -n "${6:-}" ] || xdo mousedown 1
	xdo mousemove "$4" "$5" mouseup 1
	sleep 0.1
	kill -CONT "$comp"
	sleep 0.4
	"$hl" move 640 700
	sleep 0.2
	"$hl" move 1100 650
	sleep 1
	after=$(where)
	if [ "$before" = "$after" ]; then echo "ok   $1"; else FAIL "$1" "it was at $before and is at $after"; fi
	# Ends what hangs.
	"$hl" click 1200 700
	sleep 0.3
}

"$hl" up >/dev/null
"$hl" move 640 400
window=$("$hl" run foot -o colors-dark.background=2050e0 -o initial-window-size-pixels=600x400 sleep 1000 | tail -n1)
sleep 2
"$hl" run "$menu" popup >/dev/null
sleep 1
read -r x y w h < <(where)
# The title bar is half over the window's top edge, in the middle.
bar=$((x + w / 2 - 50)) top=$((y - 6))
"$hl" click 640 780
sleep 0.8
"$hl" drag $bar $top $((bar + 120)) $((top + 60))
sleep 1
now=$(where)
if [ "$now" = "$((x + 120)) $((y + 60)) $w $h" ]; then echo "ok   the press that closes a menu"; else FAIL "the press that closes a menu" "the window goes from $x $y $w $h to $now"; fi

read -r x y w h < <(where)
stays "a title bar" $((x + w / 2 - 50)) $((y - 6)) $((x + w / 2)) $((y + 20))
read -r x y w h < <(where)
stays "an edge" $((x + w + 3)) $((y + h / 2)) $((x + w + 30)) $((y + h / 2))
read -r x y w h < <(where)
xdo keydown super
stays "Super" $((x + 200)) $((y + 200)) $((x + 240)) $((y + 230))
xdo keyup super
kill -- "-$window"
sleep 1
"$hl" run "$bin" show bottom --plain --drags >/dev/null
sleep 2
read -r x y w h < <(where)
"$hl" drag $((x + 200)) $((y + 200)) $((x + 260)) $((y + 230))
sleep 1
now=$(where)
if [ "$now" = "$((x + 60)) $((y + 30)) $w $h" ]; then echo "ok   a window that asks to be moved is"; else FAIL "a window that asks to be moved is not" "it goes from $x $y $w $h to $now"; fi
read -r x y w h < <(where)
stays "a window that asks" $((x + 200)) $((y + 200)) $((x + 240)) $((y + 230)) asks
exit $fail
