#!/usr/bin/env bash
# What is typed while the session is locked reaches the lock screen and nothing else, whatever
# was open or held when it locked, and the window that had the keyboard has it again after.
# Runs CC_BIN in tools/headless, one session per case: check.sh [CASE...]
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
# shellcheck source=tools/headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
root=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/lock-check.XXXXXX")}
export CC_SIZE=1280x800 CC_POINTER=640,780
cargo build --quiet --manifest-path "$here/Cargo.toml" || exit 1
bin=$here/target/debug/lock-check
A=30 B=48 C=46 Z=44
fail=0

# saw LOG LINE: the client printed LINE within five seconds.
saw() {
	for _ in $(seq 50); do grep -qx "$2" "$1" && return 0; sleep 0.1; done
	return 1
}
bad() { echo "FAIL $name: $*" >&2; ok=0 fail=1; }
xdo() { DISPLAY=$(cat "$CC_STATE/display") xdotool "$@"; }
# start NAME ARGS...: a client, its log in $NAME.
start() {
	local into=$1 before; shift
	before=$(ls "$CC_STATE"/client-lock-check-*.log 2>/dev/null)
	"$hl" run "$bin" "$@" >/dev/null
	printf -v "$into" %s "$(comm -13 <(echo "$before") <(ls "$CC_STATE"/client-lock-check-*.log) | tail -n1)"
}
overview() {
	DBUS_SESSION_BUS_ADDRESS=unix:path=$(cat "$CC_STATE/runtime")/bus dbus-send --session \
		--print-reply --dest=inc.kora.Overview1 /inc/kora/Overview1 inc.kora.Overview1.Toggle >/dev/null
}
# The window's header between its title and its buttons.
header="620 ${HEADER_Y:-124}"

setup_plain() { :; }
setup_header() { "$hl" key super+F10; }
setup_commands() { "$hl" key super+k; sleep 0.6; }
setup_window_menu() { "$hl" click $header 3; sleep 0.4; }
setup_move() { "$hl" drag $header 700 300 8 --hold; }
# A window still opening takes no resize, and a busy machine draws the opening slowly.
setup_resize() { sleep 2; "$hl" drag 964 400 1040 400 8 --hold; saw "$window" resizing || bad "no resize"; }
setup_overview() { overview; sleep 0.6; }
setup_popup() { "$hl" click 640 400; saw "$window" "popup up" || bad "no popup"; }
setup_drag() { "$hl" drag 640 400 700 450 8 --hold; saw "$window" "drag up" || bad "no drag"; }
setup_input_method() { start ime ime; saw "$ime" "ime up"; }
# The same, once the lock screen is up.
locked_overview() { overview; sleep 0.4; }
locked_input_method() { start ime ime; saw "$ime" "ime up"; }
locked_new_window() { start other window; saw "$other" "focus true" && bad "a new window took the keyboard"; }

# plain WHAT POINT...: one colour where the window, its header and the desktop would show.
plain() {
	local what=$1 at seen=; shift
	for at in "$@"; do
		"$hl" shot "$CC_STATE/at.ppm" -g "$at 1x1"
		seen+=" $(tail -c 3 "$CC_STATE/at.ppm" | od -An -tx1 | tr -d ' ')"
	done
	[ "$(tr ' ' '\n' <<<"$seen" | grep . | sort -u | wc -l)" = 1 ] || bad "$what shows the desktop:$seen"
}
outputs() {
	XDG_RUNTIME_DIR=$(cat "$CC_STATE/runtime") WAYLAND_DISPLAY=$(cat "$CC_STATE/socket") wlr-randr "$@"
}
# raises N: the lock shortcut has started N lock screens.
raises() {
	local n
	for _ in $(seq 20); do
		n=$(grep -c raised "$CC_STATE/comp.log")
		[ "$n" = "$1" ] && return 0; sleep 0.1
	done
	bad "the lock shortcut started $n lock screens, not $1"
}
# One session whose lock screen dies or never draws, or where an output without one is plugged in.
run_uncovered() {
	local name=$1 ok=1 window= lock= mark heard
	local at=(640,400 "620,${header#* }" 20,20 1260,700)
	export CC_STATE=$root/$name CC_OUTPUTS=1
	[ "$name" != plugged ] || { CC_OUTPUTS=2; at=(900,300 "1000,${header#* }" 660,20 1260,700); }
	"$hl" up >/dev/null || { bad "no session"; return; }
	start window window
	saw "$window" "focus true" || bad "the window never had the keyboard"
	local actions=$CC_STATE/home/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1
	mkdir -p "$actions"
	echo "{ LockScreen: \"echo raised; exec $bin lock\" }" >"$actions/system_actions"
	sleep 0.8
	mark=$(wc -l <"$window")
	case $name in
	resized) start lock lock; saw "$lock" "size 1280x800" || bad "the lock screen got no size"
		outputs --output WINIT-0 --scale 2; saw "$lock" "size 640x400" || bad "no new size for a scale"
		outputs --output WINIT-0 --transform 90; saw "$lock" "size 400x640" || bad "no new size for a rotation"
		sleep 0.4; "$hl" shot "$CC_STATE/resized.png"
		xdo key super+Escape; sleep 0.5; raises 0
		"$hl" down >/dev/null 2>&1
		[ "$ok" = 0 ] || echo "ok   $name"
		return ;;
	killed) start lock lock; saw "$lock" locked || bad "the session never locked"
		sleep 0.6; xdo key Delete; saw "$lock" died || bad "the lock screen never died" ;;
	silent) start lock lock silent; sleep 1.5 ;;
	plugged) outputs --output WINIT-1 --off; sleep 0.4
		start lock lock; saw "$lock" locked || bad "the session never locked"
		sleep 0.6; outputs --output WINIT-1 --on; sleep 0.6; mark=$(wc -l <"$window") ;;
	esac
	sleep 0.2
	plain "an output with no lock screen" "${at[@]}"
	xdo key a; "$hl" click ${at[0]/,/ }; xdo key b
	sleep 0.3
	heard=$(tail -n +$((mark + 1)) "$window" | grep -E "key|button|focus true" | xargs)
	[ -z "$heard" ] || bad "the window got: $heard"
	if [ "$name" != plugged ]; then
		xdo key super+t super+shift+Escape super+Escape
		# One that never draws is given five seconds.
		if [ "$name" = silent ]; then
			sleep 0.5; raises 0
			sleep 4; xdo key super+Escape
		fi
		raises 1
		sleep 1.5
		plain "the new lock screen" "${at[@]}"
		"$hl" shot "$CC_STATE/raised.png"
		xdo key super+Escape; sleep 0.5; raises 1
		heard=$(tail -n +$((mark + 1)) "$window" | grep -E "key|button|focus true" | xargs)
		[ -z "$heard" ] || bad "the window got: $heard"
		xdo key Escape; sleep 0.8; xdo key z
		saw "$window" "key $Z" || bad "the window did not get the keyboard back"
	fi
	"$hl" down >/dev/null 2>&1
	[ "$ok" = 0 ] || echo "ok   $name"
}

# A lock screen that is slow to draw hears no key before it has drawn, so a lock screen that
# never draws can be replaced with nothing typed into it, and one that has drawn is kept.
run_late() {
	local name=$1 ok=1 window= lock= mark heard
	export CC_STATE=$root/$name
	"$hl" up >/dev/null || { bad "no session"; return; }
	start window window
	saw "$window" "focus true" || bad "the window never had the keyboard"
	local actions=$CC_STATE/home/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1
	mkdir -p "$actions"
	echo "{ LockScreen: \"echo raised; exec $bin lock\" }" >"$actions/system_actions"
	sleep 0.8
	mark=$(wc -l <"$window")
	start lock lock late
	saw "$lock" locked || bad "the session never locked"
	sleep 0.3; xdo key a
	saw "$lock" drew || bad "the lock screen never drew"
	! grep -qx "key $A" "$lock" || bad "the lock screen heard a key before it drew"
	sleep 0.3; xdo key b
	saw "$lock" "key $B" || bad "the lock screen got no key after it drew"
	sleep 3.5; xdo key super+Escape; sleep 0.5; raises 0
	xdo key c
	saw "$lock" "key $C" || bad "the lock screen lost the keyboard"
	heard=$(tail -n +$((mark + 1)) "$window" | grep -E "key|button|focus true" | xargs)
	[ -z "$heard" ] || bad "the window got: $heard"
	xdo key Escape
	saw "$lock" unlocked || bad "the session never unlocked"
	sleep 0.3; xdo key z
	saw "$window" "key $Z" || bad "the window did not get the keyboard back"
	"$hl" down >/dev/null 2>&1
	[ "$ok" = 0 ] || echo "ok   $name"
}

run() {
	local name=$1 ok=1 window= lock= ime= other= mark
	export CC_STATE=$root/$name
	"$hl" up >/dev/null || { bad "no session"; return; }
	case $name in popup | drag) start window window "$name" ;; *) start window window ;; esac
	saw "$window" "focus true" || bad "the window never had the keyboard"
	sleep 0.8
	if declare -F "setup_$name" >/dev/null; then "setup_$name"; fi
	"$hl" shot "$CC_STATE/before.png"
	mark=$(wc -l <"$window")
	start lock lock
	saw "$lock" locked || bad "the session never locked"
	sleep 0.4
	if declare -F "locked_${name#locked_}" >/dev/null && [[ $name == locked_* ]]; then "$name"; fi
	xdo key a b
	saw "$lock" "key $B" || bad "the lock screen never got what was typed"
	xdo mouseup 1 mouseup 3
	"$hl" click 640 400
	xdo key c
	saw "$lock" "key $C" || bad "the lock screen lost the keys after a click"
	[ "$(grep -c "^key" "$lock")" = 3 ] || bad "the lock screen got: $(grep "^key" "$lock" | xargs)"
	local heard
	heard=$(tail -n +$((mark + 1)) "$window" | grep -E "key|button" | xargs)
	[ -z "$heard" ] || bad "the window got: $heard"
	[ -z "$ime" ] || ! grep -q "^key" "$ime" || bad "the input method got: $(grep "^key" "$ime" | xargs)"
	[ -z "$other" ] || ! grep -q "^key" "$other" || bad "the new window got: $(grep "^key" "$other" | xargs)"
	case $name in drag) grep -qx "drag cancelled" "$window" || bad "the drag went on" ;; esac
	case $name in popup) grep -qx "popup done" "$window" || bad "the popup stayed" ;; esac
	if [ "$ok" = 1 ]; then
		xdo key Escape
		saw "$lock" unlocked || bad "the session never unlocked"
		sleep 0.3
		# An input method may take the keyboard on the desktop.
		if [ -z "$ime" ]; then
			xdo key z
			saw "$window" "key $Z" || bad "the window did not get the keyboard back"
		fi
	fi
	"$hl" down >/dev/null 2>&1
	[ "$ok" = 0 ] || echo "ok   $name"
}

cases=("$@")
[ $# -gt 0 ] || cases=(plain header commands window_menu move resize overview popup drag
	input_method locked_overview locked_input_method locked_new_window killed silent plugged resized
	late)
for one in "${cases[@]}"; do
	case $one in
	killed | silent | plugged | resized) run_uncovered "$one" ;;
	late) run_late "$one" ;;
	*) run "$one" ;;
	esac
done
exit $fail
