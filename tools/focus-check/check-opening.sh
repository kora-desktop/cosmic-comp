#!/usr/bin/env bash
# What is typed right after a shortcut that opens a shell surface which takes the keyboard, a
# launcher say, reaches that surface once and in order, though it needs a while to come, and never
# the window under it. The window gets it when the surface does not come within two seconds, or the
# shortcut is pressed again and closes it. Other shortcuts, and the press that closes an open
# surface, hold nothing back. A window that comes meanwhile hears only what was typed in it. Runs
# CC_BIN in tools/headless.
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

# The shortcut's command: opens the surface after `delay`, or not at all, and closes it when run
# again, before it has come too.
delay=$CC_STATE/delay pid=$CC_STATE/surface.pid
cat >"$CC_STATE/surface.sh" <<-EOF
	if [ -s "$pid" ]; then kill "\$(cat "$pid")"; : >"$pid"; exit; fi
	d=\$(cat "$delay")
	[ "\$d" != never ] || exit
	echo \$\$ >"$pid"
	sleep "\$d"
	exec "$bin" overlay >"\$(cat "$CC_STATE/surface.name")" 2>&1
EOF
keys=$CC_STATE/home/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1
mkdir -p "$keys"
printf '{ AppLibrary: "sh %s/surface.sh", Spotlight: "sh %s/surface.sh", WebBrowser: "true" }' "$CC_STATE" "$CC_STATE" >"$keys/system_actions"
sleep 1

# saw LOG LINE: the client printed LINE within ten seconds.
saw() {
	for _ in $(seq 100); do grep -qx "$2" "$1" 2>/dev/null && return 0; sleep 0.1; done
	return 1
}
typed() { DISPLAY=$xdisplay xdotool key "$@"; }
latest() { ls "$CC_STATE"/client-focus-check-*.log | sort | tail -n1; }
# heard LOG [FROM]: the keys a client got, after its first FROM lines, without the shortcut's Super.
heard() { tail -n "+$((${2:-0} + 1))" "$1" | sed -n '/^key 125$/d; s/^key //p' | paste -sd' '; }
lines() { wc -l <"$1"; }
# is WHAT GOT WANTED
is() {
	if [ "$2" = "$3" ]; then echo "ok: $1"; else echo "FAIL: $1: heard '$2', not '$3'" >&2; fail=1; fi
}
# opens NAME DELAY: the next surface writes to NAME.log and needs DELAY seconds.
opens() {
	surface=$CC_STATE/$1.log
	: >"$surface"
	echo "$surface" >"$CC_STATE/surface.name"
	echo "$2" >"$delay"
	at=$(lines "$window")
}
# closes: the surface goes, and the window has the keyboard again.
closes() {
	kill "$(cat "$pid")" 2>/dev/null || true
	: >"$pid"
	sleep 0.6
}

"$hl" run "$bin" window >/dev/null
sleep 0.2
window=$(latest)
saw "$window" "keyboard enter" || { echo "focus-check: the window never got the keyboard" >&2; exit 1; }
sleep 1

for shortcut in super super+space; do
	opens "slow-$shortcut" 0.8
	typed "$shortcut"
	typed a b
	saw "$surface" "key $B" || true
	typed c
	saw "$surface" "key $C" || true
	is "$shortcut: a surface that is slow to come gets what was typed" "$(heard "$surface")" "$A $B $C"
	is "$shortcut: the window under it gets none of it" "$(heard "$window" "$at")" ""
	closes
done

opens open 0
typed super
saw "$surface" "keyboard enter" || { echo "focus-check: the surface never got the keyboard" >&2; exit 1; }
typed super
for _ in $(seq 50); do [ -s "$pid" ] || break; sleep 0.02; done
sleep 0.4
typed d
sleep 0.4
is "the press that closes it holds nothing back" "$(heard "$window" "$at")" "$D"
closes

opens never never
typed super
typed a b
sleep 0.5
is "nothing yet while it may still come" "$(heard "$window" "$at")" ""
saw "$window" "key $B" || true
sleep 0.5
is "a surface that never comes: the window gets it, once and in order" "$(heard "$window" "$at")" "$A $B"

opens again 1.5
typed super
typed a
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

opens meanwhile never
typed super
typed a
"$hl" run "$bin" window late >/dev/null
sleep 0.2
second=$(latest)
saw "$second" "keyboard enter" || { echo "focus-check: the second window never got the keyboard" >&2; exit 1; }
typed b
saw "$second" "key $B" || true
sleep 0.5
is "a window that came meanwhile hears what was typed in it alone" "$(heard "$second")" "$B"

[ "$fail" = 0 ] || exit 1
echo "typing while a surface opens: ok"
