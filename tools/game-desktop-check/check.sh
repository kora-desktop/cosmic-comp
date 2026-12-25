#!/usr/bin/env bash
# A window that is asked for is seen and has the keyboard, also when it sits on the desktop of a
# fullscreen game: asked for as a taskbar does, with an activation token, and from a window
# switcher, with an X11 and a Wayland game. The game keeps its desktop, its dialog and its size.
# An ordinary window does not come to a game's desktop at all: not when the game takes a desktop,
# and not when it is sent there. A game sent off the screen stays off when the launcher's window
# closes, until it is asked for. The taskbar comes up at the edge over the launcher, not over the
# game. A game's launcher is asked before the game's window closes. Runs CC_BIN in tools/headless; needs Xwayland.
#   check.sh [CASE...]   only these cases, named as in the output (default: all)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hl=$here/../headless/headless.sh
export CC_STATE=${CC_STATE:-$(mktemp -d "${TMPDIR:-/tmp}/game-desktop-check.XXXXXX")}
export CC_SIZE=${CC_SIZE:-1280x720} CC_XWAYLAND=1 COSMIC_GAME_MODE_ALLOW='*'
bin=${GAME_DESKTOP_CHECK:-$here/target/debug/game-desktop-check}
[ -n "${GAME_DESKTOP_CHECK:-}" ] || cargo build --quiet --manifest-path "$here/Cargo.toml"
# shellcheck source=../headless/in-workspace.sh
. "$here/../headless/in-workspace.sh"
trap '"$hl" down' EXIT
app=check.app
fail=0 ran=0 process=()
only=("$@")

wanted() { [ ${#only[@]} = 0 ] || [[ " ${only[*]} " == *" $1 "* ]]; }
latest() { ls "$CC_STATE"/client-game-desktop-check-*.log | sort | tail -n1; }
# saw LOG LINE: the client printed LINE within fifteen seconds.
saw() {
	for _ in $(seq 150); do grep -qx "$2" "$1" && return 0; sleep 0.1; done
	return 1
}
# start LINE ARGS...: start a client, wait until it prints LINE; its log is $log.
start() {
	local line=$1
	shift
	"$hl" run "$bin" "$@" >/dev/null
	sleep 0.2
	log=$(latest)
	saw "$log" "$line" || { echo "$name: '$*' never printed '$line'" >&2; tail -n5 "$log" >&2; exit 1; }
}
pixels() { "$hl" shot "$CC_STATE/shot.ppm"; "$bin" count "$CC_STATE/shot.ppm" "$1"; }
# shows RRGGBB MIN: at least MIN pixels of the colour within five seconds.
shows() {
	for _ in $(seq 25); do [ "$(pixels "$1")" -ge "$2" ] && return 0; sleep 0.2; done
	return 1
}
hidden() { sleep 1.5; [ "$(pixels "$1")" -lt 100 ]; }
# FAIL MESSAGE: says so and keeps the last picture as fail-N.ppm.
FAIL() {
	echo "FAIL $name: $*"
	fail=$((fail + 1)) ok=0
	[ ! -e "$CC_STATE/shot.ppm" ] || cp "$CC_STATE/shot.ppm" "$CC_STATE/fail-$fail.ppm"
}
blue=2050e0 red=e02020 green=20c040 violet=9030d0 grey=808080

# apart: the window and the game are on two desktops.
apart() {
	"$hl" run "$bin" together "$app" game >/dev/null
	sleep 1.5
	[ "$(tail -n1 "$(latest)")" = no ] || FAIL "the window is on the game's desktop"
}

begin() {
	name=$1 ok=1 ran=$((ran + 1))
	shift
	env "$@" "$hl" up >/dev/null
}
end() { "$hl" down; [ "$ok" = 0 ] || echo "ok   $name"; }

ask() {
	case $1 in
	taskbar) start activated activate "$app" ;;
	switcher) start activated switcher "$app" ;;
	token) touch "$(cat "$CC_STATE/runtime")/ask-$app"; saw "$applog" asked || FAIL "the window never asked" ;;
	esac
}
# asked_for: the window shows whole, with the keyboard.
asked_for() {
	shows $blue 200000 || FAIL "the window that was asked for does not show"
	[ "$(grep keyboard "$applog" | tail -n1)" = "keyboard enter" ] ||
		FAIL "the window that was asked for does not have the keyboard"
}
# stays: with the game off screen its launcher does not bring it back, not on its own and not when
# the game opens a window: game mode still says it shows the game.
stays() {
	touch "$(cat "$CC_STATE/runtime")/game-window"
	saw "$gamelog" "game window" || FAIL "the game never opened its window"
	sleep 2
	shows $blue 200000 || FAIL "the game came back over the window that was asked for"
	[ "$(grep keyboard "$applog" | tail -n1)" = "keyboard enter" ] ||
		FAIL "the window that was asked for lost the keyboard"
	! grep -q "^state false" "$gamelog" || FAIL "game mode said it had ended"
}
# back_to_game: the game is still fullscreen on its desktop, with its dialog and without the app.
back_to_game() {
	start activated activate game
	shows $red 700000 || FAIL "the game no longer fills the screen"
	# The window the game opened since covers most of the dialog.
	shows $green 10000 || FAIL "the game's dialog did not stay with it"
	hidden $blue || FAIL "the window shows over the game"
}

# quit APP_ID LOG: closes the window with that log.
quit() {
	touch "$(cat "$CC_STATE/runtime")/quit-$1"
	saw "$2" quit || FAIL "$1 never closed"
}
# game_off: the game is off the screen without its launcher bringing it back, and then comes back
# at once when it is asked for.
game_off() {
	hidden $red || FAIL "the game came back by itself"
	start activated activate game
	shows $red 700000 || FAIL "the game does not come back when it is asked for"
}

# edge: the pointer comes to the last pixel row, from away.
edge() {
	"$hl" move 640 300
	sleep 1
	"$hl" move 640 "$1"
	sleep 0.3
	"$hl" move 642 "$1"
}

game_process() { sed -n 's/^game process //p' "$log"; }
# last_is PROCESS: that of the game that last had the keyboard, in the log $last.
last_is() {
	for _ in $(seq 50); do
		[ "$(tail -n1 "$last")" != "last game $1" ] || return 0
		sleep 0.1
	done
	return 1
}

# on_screen PROCESS...: the running games that are on screen are these, in the log $running.
on_screen() {
	local shown
	shown=$(printf '%s\n' "$@" | sort -n | paste -sd ' ')
	for _ in $(seq 50); do
		[ "$(tail -n1 "$running")" != "on screen: $shown" ] || return 0
		sleep 0.1
	done
	return 1
}

# mode_is ACTIVE ON_SCREEN: what game mode says, in the log $mode.
mode_is() {
	for _ in $(seq 50); do
		[ "$(tail -n1 "$mode")" != "mode $1 $2" ] || return 0
		sleep 0.1
	done
	return 1
}
# has_keyboard LOG: whether the client with that log has the keyboard, as it last said.
has_keyboard() { [ "$(grep keyboard "$1" | tail -n1)" = "keyboard enter" ]; }
# overview: opens it, or closes it.
overview() {
	DBUS_SESSION_BUS_ADDRESS=unix:path=$(cat "$CC_STATE/runtime")/bus dbus-send --session \
		--print-reply --dest=inc.kora.Overview1 /inc/kora/Overview1 inc.kora.Overview1.Toggle >/dev/null
	sleep 1
}
# leave_in_overview: "Leave Fullscreen" in the menu of the game, which has the left place in the
# overview: the windows on either side of it are there since its case began.
leave_in_overview() {
	overview
	"$hl" click 320 450 3
	sleep 0.5
	"$hl" click 400 470
	sleep 0.5
	overview
}
# deferred: how often game mode began to wait for a game's window.
deferred() { grep -c "game mode deferred" "$CC_STATE/comp.log" || true; }

# typed NAME: a panel opens and the person types in it.
typed() {
	start "keyboard enter" prompt "$1" panel
	"$hl" key a
}

asker_log() { grep -lx "asker up" "$CC_STATE"/client-game-desktop-check-*.log | sort | tail -n1; }
# leave: the launcher's connection goes.
leave() {
	touch "$(cat "$CC_STATE/runtime")/asker-leave"
	saw "$(asker_log)" "asker gone" || FAIL "the asker never left"
}
# volume_key: presses it until its command ran. The desktop's menu then writes a file `volume-menu`.
volume_key() {
	local config=$CC_STATE/home/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1 ran
	ran=$(cat "$CC_STATE/runtime")/volume
	mkdir -p "$config"
	echo "{VolumeRaise: \"touch $ran\", AppLibrary: \"touch $ran-menu\"}" >"$config/system_actions"
	for _ in $(seq 50); do
		"$hl" key XF86AudioRaiseVolume
		[ ! -e "$ran" ] || return 0
	done
	FAIL "the volume key does nothing"
}
# asked TIMES: the launcher was asked that often.
asked() {
	for _ in $(seq 50); do
		[ "$(grep -c "asked about process" "$(asker_log)")" -lt "$1" ] || return 0
		sleep 0.1
	done
	return 1
}
window_open() {
	"$hl" run "$bin" open "$1" >/dev/null
	sleep 0.6
	[ "$(tail -n1 "$(latest)")" = yes ]
}

for kind in x11 wayland; do
	# The taskbar comes up at the bottom edge over the fullscreen launcher, with the game off
	# screen behind it, and not over the game itself.
	if wanted "$kind-taskbar-edge"; then
		begin "$kind-taskbar-edge"
		start "keyboard enter" window start.app grey
		start "bar up" bar
		shows $violet 10000 || FAIL "the bar does not show on a desktop"
		last=$(($(head -c 64 "$CC_STATE/shot.ppm" | LC_ALL=C sed -n '2s/.* //p') - 1))
		start "keyboard enter" window inc.kora.grid fullscreen
		edge "$last"
		shows $violet 10000 || FAIL "the bar does not come up without a game"
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		edge "$last"
		hidden $violet || FAIL "the bar comes up over the game"
		start "asked for the launcher" launcher
		edge "$last"
		shows $violet 10000 || FAIL "the bar does not come up over the launcher with a game behind"
		start activated activate game
		shows $red 700000 || FAIL "the game does not come back when it is asked for"
		edge "$last"
		hidden $violet || FAIL "the bar comes up over the game that came back"
		end
	fi

	# A launcher that registered is asked before the game's window closes, and comes forward to ask
	# the person when the game is off screen. Without its answer the window closes.
	if wanted "$kind-close-asks"; then
		begin "$kind-close-asks"
		start "keyboard enter" window start.app
		start "keyboard enter" window inc.kora.grid fullscreen
		launcher=$log
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $green 10000 || FAIL "the game does not fill the screen"
		start "asker up" asker taken
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		sleep 3
		window_open game || FAIL "the game closed though the launcher asks"
		shows $green 10000 || FAIL "the game left the screen"
		start activated activate start.app
		shows $blue 200000 || FAIL "the other window does not show"
		start "asked to close" close game
		shows $red 700000 || FAIL "the launcher did not come forward to ask"
		hidden $green || FAIL "the game came on screen instead of the launcher"
		[ "$(grep keyboard "$launcher" | tail -n1)" = "keyboard enter" ] ||
			FAIL "the launcher does not have the keyboard"
		window_open game || FAIL "the game closed though the launcher asks"
		if [ "$kind" = x11 ]; then
			start "asked to close" close dialog
			sleep 0.5
			! window_open dialog || FAIL "the game's dialog does not close directly"
		fi
		leave
		start "asker up" asker silent
		start "asked to close" close game
		sleep 3
		window_open game || FAIL "the game closed without waiting for the launcher"
		sleep 2
		! window_open game || FAIL "the game stays though the launcher never answered"
		end
	fi

	# A launcher that says no, or left while it was asked, does not hold the game's window.
	for how in refused gone; do
		wanted "$kind-close-$how" || continue
		begin "$kind-close-$how"
		start "keyboard enter" window start.app grey
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker "${how/gone/silent}"
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		[ "$how" = refused ] || leave
		sleep 0.5
		! window_open game || FAIL "the game does not close"
		end
	done

	# A launcher without a window opens it to ask, after its answer: it comes forward over the window
	# in front, also when the person changes the volume meanwhile. One that only names itself the
	# launcher does not.
	if wanted "$kind-close-window-comes"; then
		begin "$kind-close-window-comes"
		start "keyboard enter" window start.app
		front=$log
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker taken
		start activated activate start.app
		shows $blue 200000 || FAIL "the other window does not show"
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		sleep 1
		"$hl" run "$bin" window inc.kora.grid grey >/dev/null
		sleep 1
		[ "$(grep keyboard "$front" | tail -n1)" = "keyboard enter" ] ||
			FAIL "a window that names itself the launcher came forward"
		volume_key
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		saw "$(asker_log)" "keyboard enter" || FAIL "the launcher's window does not have the keyboard"
		shows $red 200000 || FAIL "the launcher's window does not show"
		window_open game || FAIL "the game closed though the launcher asks"
		end
	fi

	# The person went to another window before the launcher's opened: that one keeps the keyboard.
	if wanted "$kind-close-window-late"; then
		begin "$kind-close-window-late"
		start "keyboard enter" window start.app grey
		start "keyboard enter" window other.app
		other=$log
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker taken
		start activated activate start.app
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		start activated activate other.app
		sleep 0.5
		[ "$(grep keyboard "$other" | tail -n1)" = "keyboard enter" ] ||
			FAIL "the other window does not have the keyboard"
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		sleep 2
		window_open inc.kora.grid || FAIL "the launcher never opened its window"
		! grep -qx "keyboard enter" "$(asker_log)" || FAIL "the launcher took the keyboard"
		[ "$(grep keyboard "$other" | tail -n1)" = "keyboard enter" ] ||
			FAIL "the window the person went to lost the keyboard"
		end
	fi

	# A click in the window beside while the desktop with the question slides in: the person stays
	# in that window. A click that comes too late to reach it is tried again.
	if wanted "$kind-close-click-beside"; then
		for _ in $(seq 8); do
			begin "$kind-close-click-beside"
			start "keyboard enter" window start.app grey wide
			beside=$log
			start "keyboard enter" window other.app
			start "game mode" play "$kind" 4242
			saw "$log" "game mapped" || FAIL "the game never started"
			start "asker up" asker taken
			start activated activate other.app
			shows $blue 200000 || FAIL "the other window does not show"
			start "asked to close" close game
			asker=$(asker_log)
			saw "$asker" answered || FAIL "the launcher never answered"
			"$hl" move 300 400
			enters=$(grep -c "keyboard enter" "$beside" || true)
			touch "$(cat "$CC_STATE/runtime")/asker-window"
			for _ in $(seq 1000); do ! grep -qx "keyboard enter" "$asker" || break; sleep 0.002; done
			"$hl" press; "$hl" release
			sleep 1
			[ "$(grep -c "keyboard enter" "$beside" || true)" = "$enters" ] || break
			"$hl" down
		done
		grep -qx "keyboard enter" "$asker" || FAIL "the launcher's window does not have the keyboard"
		has_keyboard "$beside" || FAIL "the window that was clicked does not have the keyboard"
		! has_keyboard "$asker" || FAIL "the launcher took the keyboard back"
		hidden $red || FAIL "the question is over the window that was clicked"
		end
	fi

	# Close is pressed in a menu that stays open: the launcher comes up behind it, and has the
	# keyboard once it closes. A question that opened since is not disturbed, also over that menu,
	# nor is a panel that is typed in.
	for how in menu question both field; do
		wanted "$kind-close-under-$how" || continue
		begin "$kind-close-under-$how"
		start "keyboard enter" window start.app
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker taken
		start activated activate start.app
		shows $blue 200000 || FAIL "the other window does not show"
		case $how in menu | both) start "keyboard enter" prompt menu ;; esac
		top=$log
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		case $how in
		question | both) start "keyboard enter" prompt question ;;
		field) typed question ;;
		esac
		[ "$how" = menu ] || top=$log
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		for _ in $(seq 20); do window_open inc.kora.grid && break; done
		sleep 1
		window_open inc.kora.grid || FAIL "the launcher never opened its window"
		! grep -qx "keyboard leave" "$top" || FAIL "what holds the keyboard lost it"
		! grep -qx "keyboard enter" "$(asker_log)" || FAIL "the launcher took the keyboard"
		if [ "$how" = menu ]; then
			shows $red 200000 || FAIL "the launcher does not come up behind the menu"
			quit menu "$top"
			saw "$(asker_log)" "keyboard enter" || FAIL "the launcher does not get the keyboard from the menu"
		else
			hidden $red || FAIL "the launcher came up behind the question"
		fi
		end
	done

	# A panel that nothing was typed in gives way.
	if wanted "$kind-close-under-panel"; then
		begin "$kind-close-under-panel"
		start "keyboard enter" window start.app
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker taken
		start activated activate start.app
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		start "keyboard enter" prompt taskbar panel
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		saw "$(asker_log)" "keyboard enter" || FAIL "the launcher's window does not have the keyboard"
		shows $red 200000 || FAIL "the launcher's window does not show"
		end
	fi

	# With no window but the game's, the launcher's opens on the empty desktop on screen, where a
	# new window has the keyboard at once: not from a question, and not from what is typed in.
	for how in question field; do
		wanted "$kind-close-empty-$how" || continue
		begin "$kind-close-empty-$how"
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start "asker up" asker taken
		start "asked for the launcher" launcher
		hidden $red || FAIL "the game does not leave the screen"
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		if [ "$how" = field ]; then
			typed question
		else
			start "keyboard enter" prompt question
		fi
		top=$log
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		shows $red 200000 || FAIL "the launcher's window does not show"
		sleep 1
		! grep -qx "keyboard leave" "$top" || FAIL "what the person types in lost the keyboard"
		! grep -qx "keyboard enter" "$(asker_log)" || FAIL "the launcher took the keyboard"
		quit question "$top"
		saw "$(asker_log)" "keyboard enter" || FAIL "the launcher does not get the keyboard afterwards"
		end
	done

	# The launcher's window is among those that Show desktop set aside: it comes back behind the menu.
	if wanted "$kind-close-aside"; then
		begin "$kind-close-aside"
		start "keyboard enter" window start.app
		start "asker up" asker taken
		touch "$(cat "$CC_STATE/runtime")/asker-window"
		shows $red 200000 || FAIL "the launcher's window does not show"
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		start activated activate start.app
		start desktop show-desktop
		hidden $red || FAIL "the windows are not set aside"
		start "keyboard enter" prompt menu
		menu=$log
		start "asked to close" close game
		saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
		shows $red 200000 || FAIL "the launcher stays set aside"
		! grep -qx "keyboard leave" "$menu" || FAIL "the menu lost the keyboard"
		end
	fi

	# Two games with one id: each is asked about with its own process, also the one game mode is
	# not on.
	if wanted "$kind-close-two-games"; then
		begin "$kind-close-two-games"
		start "keyboard enter" window start.app grey
		start "asker up" asker taken
		for game in first second; do
			start "game mode" play "$kind" "2:$game"
			saw "$log" "game mapped" || FAIL "the $game game never started"
			process+=("$(sed -n 's/^game process //p' "$log")")
		done
		for game in first second; do
			start "asked to close" close "$game"
			saw "$(asker_log)" "asked about process ${process[0]}" || FAIL "the launcher is not asked about the $game game"
			process=("${process[@]:1}")
			window_open "$game" || FAIL "the $game game closed though the launcher asks"
		done
		end
	fi

	# Three games, two with one id: game mode says which of them the person came from.
	if wanted "$kind-last-game"; then
		begin "$kind-last-game"
		start "keyboard enter" window start.app grey
		start "last game 0" last-game
		last=$log
		for game in 2:first 2:second 480:third; do
			start "game mode" play "$kind" "$game"
			game=${game#*:}
			saw "$log" "game mapped" || FAIL "the $game game never started"
			declare "$game=$(game_process)"
			last_is "${!game}" || FAIL "the $game game is not the last one once it started"
		done
		for how in activate:first switcher:second activate:third switcher:first; do
			game=${how#*:}
			"$hl" run "$bin" "${how%:*}" "$game" >/dev/null
			last_is "${!game}" || FAIL "the $game game is not the last one after ${how%:*}"
		done
		start activated activate start.app
		sleep 1
		last_is "$first" || FAIL "the game is forgotten once another window is in front"
		start "asked to close" close first
		for _ in $(seq 50); do window_open first || break; sleep 0.1; done
		# The X11 game goes on without its window.
		kill "$first" 2>/dev/null || true
		sleep 1
		! last_is "$first" || FAIL "a game that ended is still the last one"
		end
	fi

	# Two games with one id that both fill the screen: the one started last comes in front, and each
	# comes back when it is asked for.
	if wanted "$kind-second-game"; then
		begin "$kind-second-game"
		start "keyboard enter" window start.app grey
		start "last game 0" last-game
		last=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		first=$(game_process)
		shows $red 700000 || FAIL "the first game does not fill the screen"
		start "game mode" play "$([ "$kind" = x11 ] && echo wayland || echo x11)" 2:violet
		saw "$log" "game mapped" || FAIL "the second game never started"
		second=$(game_process)
		shows $violet 700000 || FAIL "the second game stays behind the first"
		last_is "$second" || FAIL "the second game does not have the keyboard"
		for how in activate:first activate:violet switcher:first switcher:violet; do
			"$hl" run "$bin" "${how%:*}" "${how#*:}" >/dev/null
			case $how in
			*:first) colour=$red game=$first ;;
			*) colour=$violet game=$second ;;
			esac
			shows "$colour" 700000 || FAIL "the ${how#*:} game does not come with ${how%:*}"
			last_is "$game" || FAIL "the ${how#*:} game does not have the keyboard after ${how%:*}"
		done
		start activated activate start.app
		hidden $violet || FAIL "the game stays over the window that was asked for"
		start "asked to show" show-game "$first"
		shows $red 700000 || FAIL "the first game does not come by its process"
		kill "$first" 2>/dev/null || true
		sleep 1
		! last_is "$first" || FAIL "a game that ended is still the last one"
		start activated activate violet
		shows $violet 700000 || FAIL "the second game does not come back after the first one ended"
		end
	fi

	# One that opens an ordinary window gets the screen as well, and gives it back.
	if wanted "$kind-second-window"; then
		begin "$kind-second-window"
		start "keyboard enter" window start.app grey
		start "last game 0" last-game
		last=$log
		start "game mode" play "$kind" 77:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		first=$(game_process)
		shows $red 700000 || FAIL "the first game does not fill the screen"
		start "keyboard enter" window second.app game
		shows $blue 200000 || FAIL "the second game does not show"
		hidden $red || FAIL "the first game shows beside the second"
		last_is "$(game_process)" || FAIL "the second game is not the last one"
		start activated activate first
		shows $red 700000 || FAIL "the first game does not come back"
		hidden $blue || FAIL "the second game stays over the first"
		last_is "$first" || FAIL "the first game is not the last one"
		end
	fi

	# Two games with one id: each is shown by its own process, from the desktop too.
	if wanted "$kind-show-game"; then
		begin "$kind-show-game"
		start "keyboard enter" window start.app grey
		start "on screen: " running-games
		running=$log
		for game in first second; do
			start "game mode" play "$kind" "2:$game"
			saw "$log" "game mapped" || FAIL "the $game game never started"
			declare "$game=$(game_process)"
			on_screen "${!game}" || FAIL "the $game game is not the one on screen once it started"
		done
		for game in first second first; do
			start "asked to show" show-game "${!game}"
			on_screen "${!game}" || FAIL "the $game game does not come when it is asked for"
		done
		start activated activate start.app
		on_screen "" || FAIL "a game counts as on screen behind the desktop"
		start "asked to show" show-game "$second"
		on_screen "$second" || FAIL "the second game does not come back to the screen"
		end
	fi

	# Of two games that each fill a desktop the one in front ends: the other does not come by itself,
	# and gets game mode back when it is asked for, with the same id and with another. Also when the
	# first one fills the screen before game mode knows it, and from an empty desktop.
	for second in 2 3 2-late 3-late 2-empty; do
		wanted "$kind-other-game-$second" || continue
		begin "$kind-other-game-$second"
		[ "$second" = "${second%-late}" ] || touch "$(cat "$CC_STATE/runtime")/register-late"
		[ "$second" != "${second%-empty}" ] || start "keyboard enter" window start.app grey
		second=${second%-*}
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		first=$(game_process)
		shows $red 700000 || FAIL "the first game does not fill the screen"
		rm -f "$(cat "$CC_STATE/runtime")/register-late"
		start "game mode" play "$kind" "$second:violet"
		saw "$log" "game mapped" || FAIL "the second game never started"
		ended=$(game_process)
		shows $violet 700000 || FAIL "the second game does not fill the screen"
		kill "$ended"
		mode_is false false || FAIL "game mode goes on without the game it showed"
		hidden $red || FAIL "the first game comes though nobody asked for it"
		start "asked to show" show-game "$first"
		shows $red 700000 || FAIL "the first game does not come when it is asked for"
		mode_is true true || FAIL "the first game comes without game mode"
		saw "$log" "shown true" || FAIL "the answer is not that the first game is shown"
		start "asked to show" show-game "$ended"
		saw "$log" "shown false" || FAIL "a game that ended counts as shown"
		end
	done

	# A game that leaves full screen by itself once another one has game mode fills the screen again,
	# in game mode, when it is asked for.
	if wanted "$kind-leaves-by-itself"; then
		begin "$kind-leaves-by-itself"
		start "keyboard enter" window start.app grey
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		first=$(game_process)
		start "game mode" play "$kind" 2:violet
		saw "$log" "game mapped" || FAIL "the second game never started"
		shows $violet 700000 || FAIL "the second game does not fill the screen"
		touch "$(cat "$CC_STATE/runtime")/leave-first"
		sleep 1
		mode_is true true || FAIL "the second game loses game mode"
		# As Maximize on its title bar does: the person took nothing out of full screen.
		start "asked to leave full screen" unfullscreen first
		start "asked to show" show-game "$first"
		saw "$log" "shown true" || FAIL "the answer is not that the first game is shown"
		shows $red 700000 || FAIL "the first game does not fill the screen again"
		mode_is true true || FAIL "the first game comes without game mode"
		end
	fi

	# A person's own way out of full screen ends game mode, and the game stays a window when it is
	# asked for, or when its launcher asks for game mode as the game opens a window. Full screen
	# again, it has game mode again. One that leaves full screen by itself is put back.
	for way in keys overview taskbar itself; do
		wanted "$kind-out-by-$way" || continue
		begin "$kind-out-by-$way"
		start "keyboard enter" window start.app grey
		start "mode false false" mode
		mode=$log
		start "on screen: " running-games
		running=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the game never started"
		game=$(game_process)
		gamelog=$log
		mode_is true true || FAIL "the game does not get game mode"
		shows $red 700000 || FAIL "the game does not fill the screen"
		case $way in
		# Its dialog has the keyboard by now.
		keys)
			"$hl" click 200 200
			sleep 0.3
			"$hl" key super+F11
			;;
		overview) leave_in_overview ;;
		taskbar) start "asked to leave full screen" unfullscreen first ;;
		itself) touch "$(cat "$CC_STATE/runtime")/leave-first" ;;
		esac
		sleep 2
		if [ "$way" = itself ]; then
			shows $red 700000 || FAIL "the game is not put back"
			mode_is true true || FAIL "the game loses game mode"
			end
			continue
		fi
		mode_is false false || FAIL "game mode goes on"
		on_screen "$game" || FAIL "the game is no longer on screen"
		start activated activate start.app
		start "asked to show" show-game "$game"
		sleep 1
		mode_is false false || FAIL "the game is in game mode again when it is asked for"
		on_screen "$game" || FAIL "the game does not come when it is asked for"
		touch "$(cat "$CC_STATE/runtime")/game-window"
		saw "$gamelog" "asked for the game" || FAIL "the launcher never asked for game mode"
		sleep 1
		mode_is false false || FAIL "the game is in game mode again when it opens a window"
		start activated activate first
		sleep 0.5
		"$hl" key super+F11
		mode_is true true || FAIL "the game does not get game mode back with the screen"
		shows $red 700000 || FAIL "the game does not fill the screen again"
		end
	done

	# The game is made a window, smaller than another one it has: that one does not take its place.
	if wanted "$kind-out-with-larger"; then
		begin "$kind-out-with-larger"
		start "keyboard enter" window start.app grey
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:small
		saw "$log" "game mapped" || FAIL "the game never started"
		gamelog=$log
		mode_is true true || FAIL "the game does not get game mode"
		shows $red 700000 || FAIL "the game does not fill the screen"
		touch "$(cat "$CC_STATE/runtime")/game-window"
		saw "$gamelog" "game window" || FAIL "the game never opened its window"
		sleep 1
		"$hl" click 100 100
		sleep 0.3
		"$hl" key super+F11
		sleep 2
		mode_is false false || FAIL "game mode goes on with the other window"
		[ "$(pixels $violet)" -lt 700000 ] || FAIL "the other window fills the screen"
		# Put back into full screen, it is the one game mode shows.
		start activated activate small
		sleep 0.5
		"$hl" key super+F11
		mode_is true true || FAIL "the game does not get game mode back with the screen"
		sleep 1
		shows $red 700000 || FAIL "the window that was chosen does not fill the screen"
		end
	fi

	# The person made the game a window, and the second time put it back into full screen. The
	# next window that the game opens fills the screen: it is on screen, with game mode.
	for back in once twice; do
		wanted "$kind-out-$back-then-fills" || continue
		begin "$kind-out-$back-then-fills"
		start "keyboard enter" window start.app grey
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:small
		saw "$log" "game mapped" || FAIL "the game never started"
		gamelog=$log
		mode_is true true || FAIL "the game does not get game mode"
		"$hl" click 200 200
		sleep 0.3
		"$hl" key super+F11
		sleep 2
		mode_is false false || FAIL "game mode goes on"
		if [ "$back" = twice ]; then
			"$hl" key super+F11
			mode_is true true || FAIL "the game does not get game mode back with the screen"
			sleep 1
		fi
		runtime=$(cat "$CC_STATE/runtime")
		touch "$runtime/game-window-fills" "$runtime/game-window"
		saw "$gamelog" "game window" || FAIL "the game never opened its window"
		sleep 1
		shows $violet 700000 || FAIL "the game's next window is not on screen"
		mode_is true true || FAIL "the game's next window has no game mode"
		end
	done

	# With a game behind and none in game mode, one that ends before it has a window brings the other
	# neither in front nor to game mode.
	if wanted "$kind-game-fails"; then
		begin "$kind-game-fails"
		start "keyboard enter" window start.app grey
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		start "game mode" play "$kind" 2:violet
		saw "$log" "game mapped" || FAIL "the second game never started"
		kill "$(game_process)"
		mode_is false false || FAIL "game mode goes on without the game it showed"
		touch "$(cat "$CC_STATE/runtime")/hold-third"
		start "game process [0-9]*" play "$kind" 2:third
		sleep 1.5
		kill "$(game_process)"
		# Its launcher only then looks after the process, which is there until it does.
		saw "$log" "no game mode" || FAIL "game mode starts for a game without a window"
		sleep 0.5
		start "keyboard enter" window other.app
		sleep 1
		mode_is false false || FAIL "game mode starts with the other game"
		hidden $red || FAIL "the other game comes in front"
		end
	fi

	# The person goes back to a game while another one loads: that one's window waits on a desktop of
	# its own, and gets game mode when it is asked for.
	if wanted "$kind-second-game-late"; then
		begin "$kind-second-game-late"
		start "keyboard enter" window start.app grey
		start "on screen: " running-games
		running=$log
		start "mode false false" mode
		mode=$log
		start "game mode" play "$kind" 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		first=$(game_process) played=$log
		touch "$(cat "$CC_STATE/runtime")/hold-violet"
		start "game mode" play "$kind" 2:violet
		late=$log second=$(game_process)
		start "asked for the launcher" launcher
		start "asked to show" show-game "$first"
		on_screen "$first" || FAIL "the first game does not come back while the second loads"
		sleep 1
		left=$(grep -c "keyboard leave" "$played" || true)
		rm "$(cat "$CC_STATE/runtime")/hold-violet"
		saw "$late" "game mapped" || FAIL "the second game never opened its window"
		sleep 1
		shows $red 700000 || FAIL "the second game takes the screen from the first"
		# Only a Wayland game says where the keyboard is.
		[ "$(grep -c "keyboard leave" "$played" || true)" = "$left" ] || FAIL "the second game takes the keyboard from the first"
		[ "$kind" = x11 ] || has_keyboard "$played" || FAIL "the first game does not have the keyboard"
		on_screen "$first" || FAIL "a game that nobody sees counts as on screen"
		"$hl" run "$bin" together first violet >/dev/null
		sleep 1.5
		[ "$(tail -n1 "$(latest)")" = no ] || FAIL "the second game's window is on the first one's desktop"
		start "asked to show" show-game "$second"
		shows $violet 700000 || FAIL "the second game does not come when it is asked for"
		on_screen "$second" || FAIL "the second game does not count as on screen"
		mode_is true true || FAIL "the second game comes without game mode"
		end
	fi

	# The window of the game in front closes and its process goes on: another game with that id does
	# not come instead, and the wait for its next window begins once.
	if [ "$kind" = x11 ] && wanted x11-window-gone; then
		begin x11-window-gone RUST_LOG=info
		start "keyboard enter" window start.app grey
		start "game mode" play x11 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		start "asked to close" close dialog
		start "game mode" play x11 2:violet
		saw "$log" "game mapped" || FAIL "the second game never started"
		start "asked to close" close dialog
		shows $violet 700000 || FAIL "the second game does not fill the screen"
		before=$(deferred)
		start "asked to close" close violet
		for _ in $(seq 20); do "$hl" move $((600 + RANDOM % 80)) 300; done
		hidden $red || FAIL "the first game comes instead of the second"
		[ $(($(deferred) - before)) -le 1 ] || FAIL "the wait began $(($(deferred) - before)) times"
		end
	fi

	# Its process ends too, while another window draws: the other game does not come even then.
	if [ "$kind" = x11 ] && wanted x11-window-then-game-gone; then
		begin x11-window-then-game-gone
		start "keyboard enter" window start.app grey busy
		start "mode false false" mode
		mode=$log
		start "game mode" play x11 2:first
		saw "$log" "game mapped" || FAIL "the first game never started"
		start "asked to close" close dialog
		start "game mode" play x11 2:violet
		saw "$log" "game mapped" || FAIL "the second game never started"
		ended=$(game_process)
		start "asked to close" close dialog
		shows $violet 700000 || FAIL "the second game does not fill the screen"
		start "asked to close" close violet
		sleep 1
		kill "$ended"
		mode_is false false || FAIL "game mode goes on without the game it showed"
		hidden $red || FAIL "the first game comes instead of the second"
		end
	fi

	# A small window the game opened later closes directly, the game itself still asks.
	if wanted "$kind-close-two-windows"; then
		begin "$kind-close-two-windows"
		start "keyboard enter" window start.app grey
		start "asker up" asker taken
		start "game mode" play "$kind" 2
		saw "$log" "game mapped" || FAIL "the game never started"
		touch "$(cat "$CC_STATE/runtime")/game-window"
		saw "$log" "game window" || FAIL "the game never opened its window"
		sleep 1
		window_open game-tool || FAIL "the game's window is not listed"
		start "asked to close" close game
		saw "$(asker_log)" "asked about 2" || FAIL "the launcher is not asked about the game"
		window_open game || FAIL "the game closed though the launcher asks"
		start "asked to close" close game-tool
		sleep 0.5
		! window_open game-tool || FAIL "the game's small window does not close directly"
		[ "$(grep -c "asked about 2" "$(asker_log)")" = 1 ] || FAIL "the launcher is asked about the small window"
		end
	fi

	# The launcher fills the screen over a window that closes, the game starts, the person goes
	# back to the launcher, and it closes.
	if wanted "$kind-launcher-closes"; then
		begin "$kind-launcher-closes"
		start "keyboard enter" window start.app grey
		under=$log
		start "keyboard enter" window inc.kora.grid fullscreen
		launcher=$log
		sleep 1
		quit start.app "$under"
		sleep 1
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $green 10000 || FAIL "the game does not fill the screen"
		start "asked for the launcher" launcher
		sleep 1
		[ "$(pixels $green)" -lt 100 ] || FAIL "the launcher did not come forward"
		quit inc.kora.grid "$launcher"
		sleep 1
		game_off
		end
	fi

	# The same without a launcher window: its desktop comes on screen.
	if wanted "$kind-no-launcher"; then
		begin "$kind-no-launcher"
		start "keyboard enter" window start.app grey
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		start "asked for the launcher" launcher
		game_off
		end
	fi

	# With one, two or three games that fill the screen, the launcher whose window is gone is asked
	# for: each time a desktop without a game comes, whether the one the first game was started from
	# holds a window or is another game's by now. Also with two displays.
	for return in 1 2 3 1-empty 2-empty 3-empty 2-empty-displays; do
		wanted "$kind-return-$return" || continue
		case $return in
		*-displays) begin "$kind-return-$return" CC_OUTPUTS=2 CC_SIZE=2560x720 ;;
		*) begin "$kind-return-$return" ;;
		esac
		[ "$return" != "${return%-empty*}" ] || start "keyboard enter" window start.app grey
		start "on screen: " running-games
		running=$log
		start "keyboard enter" window inc.kora.grid fullscreen
		launcher=$log games=()
		returned() {
			start "asked for the launcher" launcher
			hidden $red || FAIL "a red game is on screen $1"
			[ "$(pixels $violet)" -lt 100 ] || FAIL "the violet game is on screen $1"
			on_screen || FAIL "a game counts as on screen $1"
			[ "$return" != "${return%-empty*}" ] || shows $grey 100000 || FAIL "the first desktop does not show $1"
		}
		for game in $(printf '%s\n' first violet third | head -n "${return%%-*}"); do
			[ ${#games[@]} = 0 ] || returned "before $game"
			start "game mode" play "$kind" "2:$game"
			saw "$log" "game mapped" || FAIL "the $game game never started"
			games+=("$(game_process)")
			[ ${#games[@]} -gt 1 ] || quit inc.kora.grid "$launcher"
			on_screen "${games[-1]}" || FAIL "the $game game is not on screen"
		done
		returned "after the last one"
		for game in "${games[@]}"; do
			start "asked to show" show-game "$game"
			on_screen "$game" || FAIL "a game does not come when it is asked for"
			returned "after it was asked for"
		done
		end
	done

	# An app opened while the game is on screen comes up on a desktop of its own.
	if wanted "$kind-opened"; then
		begin "$kind-opened"
		start "keyboard enter" window start.app grey
		start "game mode" play "$kind" 4242
		gamelog=$log
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		start mapped window "$app"
		applog=$log
		asked_for
		apart
		stays
		back_to_game
		ask taskbar
		asked_for
		end
	fi

	# A window the launcher starts lands with the game, unseen, until it is asked for.
	for way in taskbar token switcher elsewhere; do
		wanted "$kind-$way" || continue
		begin "$kind-$way"
		start "keyboard enter" window start.app grey
		start mapped play "$kind" 4242 "$bin" window "$app"
		applog=$log gamelog=$log
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		hidden $blue || FAIL "the window already shows over the game"
		if [ "$way" = elsewhere ]; then
			# Asked for from another desktop, the game never comes on screen on the way.
			start activated activate start.app
			sleep 1
			ask taskbar
		else
			ask "$way"
		fi
		asked_for
		stays
		back_to_game
		end
	done

	# Super over the game is its launcher's; with none there it opens the desktop's menu.
	if wanted "$kind-super-alone"; then
		begin "$kind-super-alone"
		start "game mode" play "$kind" 4242
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		volume_key
		menu=$(cat "$CC_STATE/runtime")/volume-menu
		start "hears the key" key
		"$hl" key super
		saw "$log" "launcher key" || FAIL "the launcher does not hear the key"
		sleep 1
		[ ! -e "$menu" ] || FAIL "the desktop's menu opens though the launcher heard the key"
		start "hears the key" key nobody
		"$hl" key super
		saw "$log" "launcher key" || FAIL "nobody hears the key"
		sleep 1
		[ -e "$menu" ] || FAIL "Super leads nowhere over a game without its launcher"
		end
	fi

	# Sent to the game's desktop, a window stays where it is.
	if wanted "$kind-sent"; then
		begin "$kind-sent"
		start "keyboard enter" window "$app"
		applog=$log
		start "game mode" play "$kind" 4242
		gamelog=$log
		saw "$log" "game mapped" || FAIL "the game never started"
		ask taskbar
		asked_for
		"$hl" key super+alt+2
		sleep 1
		apart
		asked_for
		end
	fi

	# With no empty desktop to take, the game makes one instead of covering the windows.
	if wanted "$kind-no-empty-desktop"; then
		begin "$kind-no-empty-desktop" COSMIC_STATIC_WORKSPACES=1
		start "keyboard enter" window "$app"
		applog=$log
		start "game mode" play "$kind" 4242
		gamelog=$log
		saw "$log" "game mapped" || FAIL "the game never started"
		shows $red 700000 || FAIL "the game does not fill the screen"
		apart
		ask taskbar
		asked_for
		back_to_game
		end
	fi
done

# A game closed with the keyboard, in game mode and in an ordinary window kept on every desktop,
# where the launcher cannot draw over it and comes forward.
if wanted close-windowed; then
	begin close-windowed
	start "asker up" asker taken
	touch "$(cat "$CC_STATE/runtime")/asker-window"
	saw "$(asker_log)" "keyboard enter" || FAIL "the launcher's window never opens"
	start "keyboard enter" window windowed.app game
	"$hl" key super+q
	asked 1 || FAIL "the launcher is not asked"
	start windowed windowed
	start activated activate windowed.app
	start sticky sticky windowed.app
	sleep 0.5
	"$hl" key super+q
	asked 2 || FAIL "the launcher is not asked about a game kept on every desktop"
	window_open windowed.app || FAIL "the game closed though the launcher asks"
	sleep 1
	[ "$(grep -x "keyboard .*" "$(asker_log)" | tail -n1)" = "keyboard enter" ] ||
		FAIL "the launcher does not come forward over a game it cannot draw over"
	end
fi

# With its window on another desktop the launcher comes forward too, or nobody sees the question.
if wanted close-elsewhere; then
	begin close-elsewhere
	start "asker up" asker taken
	touch "$(cat "$CC_STATE/runtime")/asker-window"
	saw "$(asker_log)" "keyboard enter" || FAIL "the launcher's window never opens"
	start "keyboard enter" window windowed.app game
	start windowed windowed
	start activated activate windowed.app
	hidden $red || FAIL "the launcher shows on the game's desktop"
	"$hl" key super+q
	asked 1 || FAIL "the launcher is not asked"
	shows $red 200000 || FAIL "nobody sees the question"
	window_open windowed.app || FAIL "the game closed though the launcher asks"
	end
fi

# A game kept on every desktop hides the launcher, but not while that asks about it.
if wanted close-kept; then
	begin close-kept
	start "keyboard enter" window start.app grey
	start "asker up" asker taken
	touch "$(cat "$CC_STATE/runtime")/asker-window"
	saw "$(asker_log)" "keyboard enter" || FAIL "the launcher's window never opens"
	start "keyboard enter" window windowed.app game
	start windowed windowed
	start activated activate windowed.app
	start sticky sticky windowed.app
	start activated activate inc.kora.grid
	shows $blue 330000 || FAIL "the launcher covers a kept window without a question"
	for over in answered left; do
		start activated activate windowed.app
		sleep 0.5
		"$hl" key super+q
		shows $red 330000 || FAIL "the game hides the question ($over)"
		window_open windowed.app || FAIL "the game closed though the launcher asks"
		if [ "$over" = answered ]; then
			touch "$(cat "$CC_STATE/runtime")/asker-over"
		else
			start activated activate start.app
			start activated activate inc.kora.grid
		fi
		shows $blue 330000 || FAIL "the launcher still covers the game ($over)"
	done
	end
fi

# Two games in ordinary windows: with a click too. One that ends behind the other changes nothing.
if wanted last-game-windows; then
	begin last-game-windows
	start "last game 0" last-game
	last=$log
	start "keyboard enter" window first.app game wide
	first=$(game_process)
	last_is "$first" || FAIL "the first game is not the last one once it started"
	start windowed windowed
	# Back on its desktop, where the second opens beside it.
	start activated activate first.app
	start "keyboard enter" window second.app game beside
	second=$(game_process)
	last_is "$second" || FAIL "the second game is not the last one once it started"
	# Beside the second window, which covers the rest of the first.
	"$hl" click 240 330
	last_is "$first" || FAIL "the first game is not the last one after a click on it"
	start activated activate second.app
	last_is "$second" || FAIL "the second game is not the last one again"
	touch "$(cat "$CC_STATE/runtime")/quit-first.app"
	sleep 1
	last_is "$second" || FAIL "the end of the first game changed the last one"
	touch "$(cat "$CC_STATE/runtime")/quit-second.app"
	last_is 0 || FAIL "a game that ended is still the last one"
	end
fi

# Two games in ordinary windows of one desktop are both on screen, though game mode is on neither.
# The first, which was made one, stays one when it is asked for. The second, which game mode never
# showed, then fills the screen.
if wanted show-game-windows; then
	begin show-game-windows
	start "on screen: " running-games
	running=$log
	start "last game 0" last-game
	last=$log
	start "keyboard enter" window first.app game
	first=$(game_process)
	start windowed windowed
	start activated activate first.app
	start "keyboard enter" window second.app game beside
	second=$(game_process)
	on_screen "$first" "$second" || FAIL "both games are on screen"
	start "asked to show" show-game "$first"
	last_is "$first" || FAIL "the first game does not get the keyboard when it is asked for"
	start "keyboard enter" window other.app fullscreen
	on_screen "" || FAIL "a game counts as on screen on a desktop nobody sees"
	start "asked to show" show-game "$first"
	on_screen "$first" "$second" || FAIL "the desktop of the first game does not come back"
	last_is "$first" || FAIL "the first game does not get the keyboard when it is asked for"
	start "asked to show" show-game "$second"
	on_screen "$second" || FAIL "the second game does not fill the screen when it is asked for"
	last_is "$second" || FAIL "the second game does not get the keyboard when it is asked for"
	end
fi

# The launcher answers late, and the person is in another window by then: that keeps the keyboard.
if wanted close-answer-late; then
	begin close-answer-late
	start "keyboard enter" window inc.kora.grid fullscreen
	launcher=$log
	start "keyboard enter" window other.app
	other=$log
	start "keyboard enter" window start.app game
	start windowed windowed
	start activated activate start.app
	start "asker up" asker late
	start "asked to close" close start.app
	saw "$(asker_log)" "asked about 77" || FAIL "the launcher is not asked"
	start activated activate other.app
	sleep 0.3
	has_keyboard "$other" || FAIL "the other window does not have the keyboard"
	touch "$(cat "$CC_STATE/runtime")/asker-answers"
	saw "$(asker_log)" answered || FAIL "the launcher never answered"
	sleep 1
	has_keyboard "$other" || FAIL "the window the person went to lost the keyboard"
	! has_keyboard "$launcher" || FAIL "the launcher took the keyboard"
	window_open start.app || FAIL "the game closed though the launcher asks"
	end
fi

# A click beside an overlay takes the keyboard from it, as one that quits then has to hear.
if wanted click-beside-overlay; then
	begin click-beside-overlay
	start "keyboard enter" window start.app
	window=$log
	start "keyboard enter" prompt overlay leaves
	"$hl" click 640 520
	saw "$log" quit || FAIL "the overlay does not hear that the person went to the window"
	has_keyboard "$window" || FAIL "the window does not have the keyboard after the click"
	end
fi

# The arrows of the first resize with the keyboard have their glyphs.
if wanted first-resize; then
	data=$CC_STATE/glyphs
	theme=$data/icons/hicolor
	mkdir -p "$theme/scalable/actions"
	for glyph in go-previous go-next go-up go-down; do
		echo '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"><path fill="#ff00ff" d="M0 0h9v9H0z"/></svg>' \
			>"$theme/scalable/actions/$glyph-symbolic.svg"
	done
	printf '%s\n' '[Icon Theme]' Name=Hicolor Directories=scalable/actions '[scalable/actions]' \
		Size=48 MinSize=8 MaxSize=512 Type=Scalable >"$theme/index.theme"
	begin first-resize CC_DATA_DIRS="$data"
	start "keyboard enter" window start.app
	sleep 2
	DISPLAY=$(cat "$CC_STATE/display") xdotool keydown Super_L keydown r
	# The glyphs are drawn in the badge's own white, which the badge between them has too.
	shows ffffff 1500 || FAIL "the arrows are empty"
	DISPLAY=$(cat "$CC_STATE/display") xdotool keyup r keyup Super_L
	end
fi

# Close is pressed in a menu on the other screen, which closes: the launcher still comes forward.
if wanted close-two-screens; then
	begin close-two-screens CC_OUTPUTS=2
	"$hl" move 300 360
	start "keyboard enter" window start.app
	start "game mode" play wayland 4242
	saw "$log" "game mapped" || FAIL "the game never started"
	start "asker up" asker taken
	start activated activate start.app
	shows $blue 100000 || FAIL "the other window does not show"
	"$hl" move 960 360
	start "keyboard enter" prompt menu
	menu=$log
	start "asked to close" close game
	saw "$(asker_log)" "asked about 4242" || FAIL "the launcher is not asked"
	sleep 0.5
	quit menu "$menu"
	touch "$(cat "$CC_STATE/runtime")/asker-window"
	saw "$(asker_log)" "keyboard enter" || FAIL "the launcher did not come forward"
	end
fi

# A disk that does not answer holds up no window: a file of the icon theme, or a desktop entry, is a
# pipe that nobody writes to. A window that is there takes another app id and icon meanwhile. Once
# the disk answers, the icon comes to the window's header.
for slow in icons applications; do
	if wanted "slow-$slow"; then
		data=$CC_STATE/slow-$slow
		theme=$data/icons/hicolor
		mkdir -p "$theme/scalable/apps" "$data/applications"
		echo '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"><path fill="#ff00ff" d="M0 0h9v9H0z"/></svg>' \
			>"$theme/scalable/apps/$app.svg"
		printf '%s\n' '[Icon Theme]' Name=Hicolor Directories=scalable/apps '[scalable/apps]' \
			Size=48 MinSize=8 MaxSize=512 Type=Scalable >"$theme/index.theme"
		echo '[Desktop Entry]' >"$data/applications/slow.desktop"
		file=$theme/index.theme
		[ "$slow" = icons ] || file=$data/applications/slow.desktop
		mv "$file" "$data/file"
		mkfifo "$file"
		begin "slow-$slow" CC_DATA_DIRS="$data"
		start "keyboard enter" window start.app header
		touch "$(cat "$CC_STATE/runtime")/rename-start.app"
		saw "$log" renamed || FAIL "the window never took its other name"
		start "keyboard enter" window "$app" header
		shows $blue 200000 || FAIL "the next window does not show"
		[ "$(pixels ff00ff)" = 0 ] || FAIL "the icon is there although the disk does not answer"
		mv "$file" "$data/pipe"
		mv "$data/file" "$file"
		timeout 5 sh -c ': >"$1"' sh "$data/pipe" || FAIL "nothing waits for the disk"
		shows ff00ff 100 || FAIL "the icon never comes"
		end
	fi
done

# Without game mode, a plain fullscreen window.
if wanted fullscreen; then
	begin fullscreen
	start "keyboard enter" window "$app"
	applog=$log
	start "keyboard enter" window full.app fullscreen
	shows $red 700000 || FAIL "the fullscreen window does not fill the screen"
	ask taskbar
	asked_for
	end
fi

[ "$ran" -gt 0 ] || { echo "no such case: ${only[*]}" >&2; exit 2; }
[ "$fail" = 0 ]
