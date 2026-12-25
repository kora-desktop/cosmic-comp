# Headless compositor harness

`headless.sh` runs this compositor nested and headless, opens real clients in
it, drives the pointer and keyboard, and takes screenshots. Use it to check
window chrome, layer shells and placement without a device and without
touching your own desktop.

## How it is isolated

- cosmic-comp runs its winit backend inside a private `Xvfb` on a random free
  display number (`:100`-`:999`), kept only if its X lock names our server, so
  harnesses started at the same moment never share one. Nothing is drawn on
  your screen.
- Every process gets a fresh `HOME` and XDG directories under `CC_STATE`, a
  short runtime directory under `$TMPDIR`, and its own D-Bus session bus.
- The system bus points at a socket that does not exist, so the compositor
  cannot take logind inhibitors or talk to power daemons on the real machine.
- `--no-xwayland`; no systemd notification (the winit backend never sends it).
- With bubblewrap installed, the compositor and its clients run with
  `/run/systemd/journal` and `/run/user` hidden, so cosmic-comp's journald
  logging stays out of your journal and nothing finds your runtime dir.
- `down` kills only the pids `up` and `run` recorded, and removes the runtime
  directory.

## Nothing personal in the shots

Screenshots end up in public pull requests, so nothing on screen may name you,
your machine or where you are:

- The compositor and every client run as user `kora` on host `kora`: `USER`,
  `LOGNAME` and `HOSTNAME` are set, and with bubblewrap `getpwuid`,
  `gethostname` and `/etc/hostname` say so too (a private `/etc/passwd`,
  `/etc/group` and UTS namespace; nscd is hidden so it cannot answer for the
  real files). Without bubblewrap only the environment changes, and the
  harness says so.
- Clients start in the private `HOME` with an empty environment plus the
  session's and toolkit or renderer variables (`RUST_*`, `ICED_*`, `WGPU_*`,
  `LIBGL_*`, `COSMIC_*`, `KORA_*`, `AGENTOS_*` and the like). Name any other
  variable a client needs in `CC_CLIENT_ENV="NAME ..."`. The caller's prompt,
  `PROMPT_COMMAND`, history and working directory never reach them.
- `TZ=UTC`, and clients have no network (`CC_CLIENT_NET=1` gives it back), so
  the dock's clock and weather cannot place you.
- `PS1` is `kora@kora:~$ `; `halo-shots.sh` and `selftest` start foot with a
  fixed title and `bash --norc --noprofile`.
- Keep `CC_STATE` itself on a neutral path if a client might show it.

## Requirements

`Xvfb`, `xdotool`, `grim`, `wlr-randr`, `dbus-daemon`, plus the libraries winit
opens at run time (`libX11`, `libXcursor`, `libXi`, `libxkbcommon`, EGL). When
the tools are missing and `nix` exists, the script re-runs itself under
`nix shell` with them; outside the repo's `nix develop` shell it fetches the
libraries the same way. Rendering is software (`LIBGL_ALWAYS_SOFTWARE=1`), so
screenshots are deterministic across machines.

## Quick start

```bash
cargo build
# CC_THEMES: target/themes of an icetron-theme-playtron build (cargo build there)
export CC_THEMES=/path/to/icetron-theme-playtron/target/themes CC_STATE=/tmp/cc-shots
tools/headless/headless.sh up
tools/headless/headless.sh run foot --window-size-pixels=900x560
tools/headless/headless.sh shot /tmp/cc-shots/foot.png
tools/headless/headless.sh scale 1.5
tools/headless/headless.sh drag 960 300 700 500        # drag a window by its Halo
tools/headless/headless.sh mode light
tools/headless/headless.sh shot /tmp/cc-shots/foot-light.png
tools/headless/headless.sh down
```

Without `CC_THEMES` the compositor uses its built-in fallback theme, which has
bar headers rather than the Halo.

## Driving it

- Coordinates are output pixels, as they appear in a screenshot: logical
  coordinates times the scale.
- `press`, `release`, `click` and `drag` leave a frame between events, because
  iced ignores a press and release that land in the same frame. `dclick` is
  fast enough to count as a double click.
- `key super+m` sends keys and `type TEXT` types text; the compositor sees
  them first, the focused client gets the rest. `up` gives the nested window
  X keyboard focus and installs the repo's `data/keybindings.ron`.
- `selftest` checks the path end to end: it types into foot and presses Super+M,
  and fails unless both show up in a shot.
- Clients run with the nested environment; `eval "$(headless.sh env)"` gives a
  shell the same environment, e.g. to run `wlr-randr` or `grim` by hand.
- First-party iced apps run as they do on a device: pass their binary to
  `run`. Apps that ask for the Halo overlay mode get it from this compositor.
- Logs: `CC_STATE/comp.log` (stderr) and the runtime dir's `cosmic-comp.log`;
  `RUST_LOG` is passed through.

## Several outputs

`CC_OUTPUTS=2` (with, say, `CC_SIZE=3840x1080`) splits the nested window into
that many outputs side by side, `WINIT-0` on the left. Each is drawn on its own
and copied into its slice, so output placement, per-output desktops and moving
between outputs can be checked headless. Pointer coordinates span the whole
window, and `scale` sets every output. The pointer starts in the middle of the window,
on the edge between two outputs; `CC_POINTER` starts it elsewhere without moving it.

## Comparing builds

Point `CC_BIN` at another build and use another `CC_STATE` to run two
compositors side by side, e.g. a `master` worktree for the "before" shots and
the branch for "after".

## Halo state shots

`halo-shots.sh OUTDIR` records the Halo in every window state the design
specifies (normal, the four overflow tiers, overlapping windows with the
background one hovered, Fill, snapped halves, fullscreen hidden and revealed, a
drag clamped at the top, an overlay-mode app) at scales 1 and 1.5, dark and
light, and runs `halo-measure.py` on each shot. `PANEL_BIN` adds the dock and
`HIVE_BIN` the overlay-mode app. The measurements land in
`OUTDIR/measure.jsonl`: pill height, the gap between pill and window, and the
window's distance from the usable area's top, against 32, 4 and 40 x scale.
The overlapping states are measured in dark mode only: light glass over another
window cannot be told from its shadow by pixels.

## Capture exclusion

`tools/capture-check/check.sh` runs a client with a panel-like layer bar, a window
and a drawer on the overlay layer at the right edge, like GameFrame's quick
settings, each one flat colour, and counts them in a full-screen grim capture
and in the X screen under the compositor. It fails unless the bar and the window
are captured, a drawer marked with `kora_capture_exclusion_v1` is on screen but
not captured, and a drawer marked then unmarked, never marked, or from a client
that never binds the global, is captured. It needs `xwd`. Inside a Kora workspace it starts a
stand-in registry, as the focus check does.

## Focus under an overlay

`tools/focus-check/check.sh` opens a window on the first of two outputs, then a
clear overlay-layer surface on every output that takes the keyboard, as a capture
overlay does. It fails unless the window stays activated and looks the same
(focus border included) while the overlay holds the keyboard, the overlay gets
Esc, and a key typed within milliseconds of the overlay going reaches the window,
with the pointer left on the second output. It types the same way after an
overlay unmaps (a null buffer), after one hides as the launcher does, after a
surface that took it on demand stays up without it, and after a
popup of a panel-like bar closes. After an overlay that copies a picture and
stays up without the keyboard, as a screenshot's flash does, the key is a paste
and must find that picture, not the text copied before.

`tools/focus-check/check-opening.sh` does the same for typing right after a shortcut that
opens a surface which takes the keyboard. It fails unless a surface that is slow to come gets
every key once and in order, and the window gets them when the surface never comes or the
shortcut is pressed again. A second window, another tab or a prompt that has the keyboard
first must hear its own keys at once, and neither it nor the surface the other's.

Inside a Kora workspace every client lands in that workspace's realm, which
shows only while a registry calls it active: the check starts a stand-in one
(`tools/headless/in-workspace.sh`).

## Input while locked

`tools/lock-check/check.sh` locks the session with a header menu, the command palette, the window
menu, a window move or resize, the overview, an app's popup, a drag or an input method active, one
session each, then types, clicks and types again. It fails unless the lock screen gets every key
and nothing else gets any, and the window that had the keyboard has it again after unlocking. It
also opens the overview, an input method and a new window once locked. It then ends the lock
screen without unlocking, starts one that never draws, and plugs in an output (`wlr-randr`): each
must show one plain colour and pass nothing on. The lock shortcut must then raise a lock screen,
and only then. Last, a lock screen must get the new size when its output is scaled or turned. Touch and pen are not
covered: Xvfb has neither. Inside a Kora workspace it starts a stand-in registry, as the focus check does.

## Display grants

`tools/grants-check/check.sh` checks what the session, another sandbox (Flatpak's engine) and an
app the workspace registry boxed see of the guarded globals, and whether a clipboard copy from
each goes through. It runs once without `COSMIC_WORKSPACES`, then with it while a stand-in
registry is absent, comes, leaves, returns, predates display grants and adds a field to them.
The boxed app has rows only inside a workspace slice; outside one, everything guarded is off.

## Modal dialogs

`tools/modal-check/check.sh` opens a window that exports itself with xdg-foreign, a dialog
from another client that imports it and asks to be modal (xdg-dialog), as Explorer's file
picker does over an app, and a third window that takes the keyboard. It fails unless a click on
the parent focuses the dialog, keeps it in front and never reaches the parent, a scroll over the
parent never reaches it either, both reach the parent again once the dialog is gone, and a
dialog whose parent app exits is told its parent was destroyed. Touch is not covered: Xvfb has
no touch device. Inside a Kora workspace it starts a stand-in registry, as the focus check does.

## Space around maximized windows

`tools/maximize-check/check.sh` puts a panel-like bar on the bottom, then the left edge, and a
flat-colour window that asks to be maximized, and measures where the window shows while it
writes the compositor's `maximized_padding` key: 0, 24 px, off, the theme's default, then 16 and
40 px with the bar on the left. It fails unless the window is configured and drawn inside the
bar's work area less the padding on every side, follows each write without being remapped, and a
fullscreen window ignores the key. Then it puts an auto-hiding bar on each edge in turn: hidden,
the bar reserves nothing, so the maximized window fills the output less the padding; the pointer
at that edge shows the bar, and leaving it hides the bar again. Last, a bar on the bottom, then the
left edge, starts and stops hiding while the window is open, at rest and half way through its slide:
a maximized window, and a tiled one, must take the bar's room and give it back each time. Inside a
Kora workspace it serves a stand-in registry from `tools/grants-check` (`GRANTS_CHECK` names a
prebuilt one) so the window's realm is on screen.

`tools/maximize-check/check-press.sh` presses, drags and flicks a window on its title bar, at its
edge, with Super and where it asks to be moved itself. The press that closes a menu must drag the
window it lands on; a flick that is over before the compositor acts, which the check stops for a
moment, must leave the window where it was.

## The command palette

`tools/palette-check/check.sh` opens a window that lists 60 commands of its own through
`kora_app_commands_v1` (`COMMANDS` sets how many, `MAXIMIZED=1` fills the output) and asks for
the palette when P is pressed, as an app's Ctrl+K does. It shots the card as it opens, after five
wheel notches over it, after Page Down twice and after Down three times (`OUT` names the
directory), and fails unless Enter then runs a command. Run it with `CC_SIZE=1280x720
CC_SCALE=1.5` to see the card on a short output. Inside a Kora workspace it serves a stand-in
registry from `tools/grants-check`, as the maximize check does.

## A window on a game's desktop

`tools/game-desktop-check/check.sh` puts a fullscreen game (X11, then Wayland) with a dialog in
game mode and a window its launcher started behind it, unseen. It asks for the window as a taskbar
does, with an activation token, and from a window switcher that holds the keyboard. It fails unless
the window shows with the keyboard each time, and the game, brought back, still fills its desktop
with its dialog. An ordinary window sent to the game's desktop must stay where it is, and a game
that starts with no empty desktop left must make one. It sets `CC_XWAYLAND=1`, so the
compositor's own `Xwayland` must be in `PATH`. Name cases to run only those:
`check.sh x11-taskbar fullscreen`.
