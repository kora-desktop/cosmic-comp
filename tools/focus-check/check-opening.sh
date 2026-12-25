#!/usr/bin/env bash
# What is typed right after a shortcut that opens a shell surface which takes the keyboard, a
# launcher say, reaches that surface once and in order, though it needs a while to come, and never
# the window under it. The window gets it when the surface does not come within two seconds, or the
# shortcut is pressed again and closes it. Other shortcuts, and the press that closes an open
# surface, hold nothing back. A window, a tab of a stack or a prompt that gets the keyboard
# meanwhile hears its own keys at once, and none of the others; nor does the opened surface hear
# those. Runs CC_BIN in tools/headless.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/focus-check.XXXXXX")}
bin=${FOCUS_CHECK:-$here/target/debug/focus-check}
[ -n "${FOCUS_CHECK:-}" ] || cargo build --quiet --manifest-path "$here/Cargo.toml"
# shellcheck source=tools/headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
"$hl" up >/dev/null
trap '"$hl" down' EXIT
CC_STATE=$(realpath "$CC_STATE")
xdisplay=$(cat "$CC_STATE/display")
[ -n "$xdisplay" ] && [ "$xdisplay" != "${DISPLAY:-}" ] || { echo "focus-check: no private X display" >&2; exit 1; }
fail=0
A=30 B=48 C=46 D=32

# The shortcut's command: opens the surface after a while, once a file is there, or not at all, and
# closes it when run again, before it has come too. The compositor knows the surface by the name of
# this program, which becomes the client; the same client under another name is a prompt.
menu=$CC_STATE/menu/$(basename "$bin") prompt=$CC_STATE/prompt
when=$CC_STATE/when go=$CC_STATE/go pid=$CC_STATE/surface.pid
mkdir -p "$CC_STATE/menu"
rm -f "$go" "$pid"
cp "$bin" "$prompt"
cat >"$menu" <<-EOF
	#!/bin/sh
	if [ -s "$pid" ]; then kill "\$(cat "$pid")"; : >"$pid"; exit; fi
	when=\$(cat "$when")
	[ "\$when" != never ] || exit
	echo \$\$ >"$pid"
	if [ "\$when" = go ]; then
		until [ -e "$go" ]; do sleep 0.02; done
	else
		sleep "\$when"
	fi
	exec "$bin" overlay >"\$(cat "$CC_STATE/surface.name")" 2>&1
EOF
chmod +x "$menu"
keys=$CC_STATE/home/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1
mkdir -p "$keys"
printf '{ AppLibrary: "%s", Spotlight: "%s", WebBrowser: "true" }' "$menu" "$menu" >"$keys/system_actions"
sleep 1

# saw LOG LINE: the client printed LINE within ten seconds.
saw() {
	for _ in $(seq 100); do grep -qx "$2" "$1" 2>/dev/null && return 0; sleep 0.1; done
	return 1
}
typed() { DISPLAY=$xdisplay xdotool key "$@"; }
now() { date +%s%3N; }
# latest [CLIENT]: the log of the client that `run` started last.
latest() { ls "$CC_STATE/client-${1:-$(basename "$bin")}"-*.log | sort | tail -n1; }
# heard LOG [FROM]: the keys a client got, after its first FROM lines, without the shortcut's Super.
heard() {
	local got down up
	got=$(tail -n "+$((${2:-0} + 1))" "$1" | grep -v ' 125$' || true)
	down=$(sed -n 's/^press //p' <<<"$got" | paste -sd' ')
	up=$(sed -n 's/^key //p' <<<"$got" | paste -sd' ')
	if [ "$down" = "$up" ]; then echo "$down"; else echo "$down down, $up up"; fi
}
lines() { wc -l <"$1"; }
# is WHAT GOT WANTED
is() {
	if [ "$2" = "$3" ]; then echo "ok: $1"; else echo "FAIL: $1: heard '$2', not '$3'" >&2; fail=1; fi
}
# opens NAME WHEN: the next surface writes to NAME.log and comes after WHEN seconds, or on `comes`.
opens() {
	surface=$CC_STATE/$1.log
	: >"$surface"
	rm -f "$go"
	echo "$surface" >"$CC_STATE/surface.name"
	echo "$2" >"$when"
	at=$(lines "$window")
}
# presses SHORTCUT: and keeps the time.
presses() {
	since=$(now)
	typed "$1"
}
# in_time WHO: they had the keyboard within the two seconds, or this computer is too busy to tell.
in_time() {
	local took=$(($(now) - since))
	[ "$took" -lt 1900 ] ||
		{ echo "focus-check: $1 took $took ms, longer than keys wait: this computer is too busy" >&2; exit 1; }
}
# comes: the surface that waited for it.
comes() {
	touch "$go"
	saw "$surface" "keyboard enter" || { echo "focus-check: the surface never got the keyboard" >&2; exit 1; }
	in_time "the surface"
}
# runs PROGRAM [ARGS]: a client that takes the keyboard; its log is $other.
runs() {
	"$hl" run "$@" >"$CC_STATE/other.pid"
	sleep 0.1
	other=$(latest "$(basename "$1")")
	saw "$other" "keyboard enter" || { echo "focus-check: $* never got the keyboard" >&2; exit 1; }
}
# closes: the surface goes, and the window has the keyboard again.
closes() {
	kill "$(cat "$pid")" 2>/dev/null || true
	: >"$pid"
	sleep 0.6
}

runs "$bin" window
window=$other
sleep 1

for shortcut in super super+space; do
	opens "slow-$shortcut" 0.8
	presses "$shortcut"
	typed a b
	saw "$surface" "keyboard enter" || true
	in_time "the surface"
	saw "$surface" "key $B" || true
	typed c
	saw "$surface" "key $C" || true
	is "$shortcut: a surface that is slow to come gets what was typed" "$(heard "$surface")" "$A $B $C"
	is "$shortcut: the window under it gets none of it" "$(heard "$window" "$at")" ""
	closes
done

opens open 0
presses super
saw "$surface" "keyboard enter" || { echo "focus-check: the surface never got the keyboard" >&2; exit 1; }
typed super
for _ in $(seq 50); do [ -s "$pid" ] || break; sleep 0.02; done
sleep 0.4
typed d
sleep 0.4
is "the press that closes it holds nothing back" "$(heard "$window" "$at")" "$D"
closes

opens never never
presses super
typed a b
sleep 0.5
is "nothing yet while it may still come" "$(heard "$window" "$at")" ""
saw "$window" "key $B" || true
sleep 0.5
is "a surface that never comes: the window gets it, once and in order" "$(heard "$window" "$at")" "$A $B"

opens again 1.5
presses super
typed a
for _ in $(seq 50); do [ ! -s "$pid" ] || break; sleep 0.02; done
typed super
sleep 0.4
is "pressed again before it came: the window gets it at once" "$(heard "$window" "$at")" "$A"
sleep 2
is "and only once" "$(heard "$window" "$at")" "$A"
closes

opens other never
typed super+b
typed c
sleep 0.4
is "another shortcut holds nothing back" "$(heard "$window" "$at")" "$C"

opens prompt go
presses super
typed a
runs "$prompt" overlay
in_time "the prompt"
typed b
saw "$other" "key $B" || true
is "a prompt that comes first hears its own keys at once" "$(heard "$other")" "$B"
comes
sleep 0.5
is "and the surface after it only the ones before" "$(heard "$surface")" "$A"
closes
kill -TERM -- "-$(tail -n1 "$CC_STATE/other.pid")"
sleep 0.6
is "the window under both gets none" "$(heard "$window" "$at")" ""

opens window go
presses super
typed a
runs "$bin" window late
in_time "the second window"
typed b
saw "$other" "key $B" || true
is "a window that comes first hears its own keys at once" "$(heard "$other")" "$B"
comes
sleep 0.5
is "and the surface after it only the ones before" "$(heard "$surface")" "$A"
is "the first window gets none" "$(heard "$window" "$at")" ""
closes
is "nor does the second get more" "$(heard "$other")" "$B"
window=$other

opens gone never
presses super
typed a
runs "$bin" window late
in_time "the third window"
typed b
sleep 2.5
is "with no surface at all it hears the same" "$(heard "$other")" "$B"
is "and the window before it still nothing" "$(heard "$window" "$at")" ""
window=$other

# The next window becomes a tab beside this one; Super+Ctrl+Left goes back to it.
typed super+s
sleep 0.5
first=$window
runs "$bin" window late
window=$other
sleep 0.5
opens tab never
before=$(lines "$first")
presses super
typed a
typed super+ctrl+Left
typed b
saw "$first" "key $B" || true
in_time "the other tab"
sleep 2.5
is "another tab of a stack hears its own keys at once" "$(heard "$first" "$before" | sed 's/^29 //')" "$B"
is "and the tab before it none" "$(heard "$window" "$at")" ""

[ "$fail" = 0 ] || exit 1
echo "typing while a surface opens: ok"
