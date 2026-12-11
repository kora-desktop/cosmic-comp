// SPDX-License-Identifier: GPL-3.0-only

//! Which stream output a process's windows open on. A stream client names the
//! systemd unit a game runs in (a launcher starts each game in a scope of its own
//! before it runs anything), so every process the game starts, however it forks or
//! re-parents, is found by its cgroup when it maps a window.

use smithay::utils::{Logical, Rectangle};

/// Placements by unit, as (unit, stream output name).
#[derive(Debug, Default)]
pub struct StreamPlaces {
    units: Vec<(String, String)>,
}

impl StreamPlaces {
    /// Windows of `unit` open on `output` from now on; a unit has one output.
    pub fn place(&mut self, unit: &str, output: &str) {
        self.units.retain(|(u, _)| u != unit);
        self.units.push((unit.to_owned(), output.to_owned()));
    }

    /// Forget every placement on `output`, gone or stopped.
    pub fn clear_output(&mut self, output: &str) {
        self.units.retain(|(_, o)| o != output);
    }

    pub fn clear_unit(&mut self, unit: &str) {
        self.units.retain(|(u, _)| u != unit);
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    pub fn has_output(&self, output: &str) -> bool {
        self.units.iter().any(|(_, o)| o == output)
    }

    /// The output of the unit placed last: the stream a new game is starting on.
    pub fn latest_output(&self) -> Option<&str> {
        self.units.last().map(|(_, output)| output.as_str())
    }

    /// The placement of a process in the cgroup file `cgroup`, as (unit, output).
    pub fn for_cgroup(&self, cgroup: &str) -> Option<(&str, &str)> {
        self.units
            .iter()
            .find(|(unit, _)| in_unit(cgroup, unit))
            .map(|(unit, output)| (unit.as_str(), output.as_str()))
    }

    /// The placement of process `pid`, as (unit, output).
    pub fn for_pid(&self, pid: u32) -> Option<(&str, &str)> {
        if self.is_empty() {
            return None;
        }
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        self.for_cgroup(&cgroup)
    }
}

/// Whether a `/proc/<pid>/cgroup` file puts the process in `unit` or a group below it.
fn in_unit(cgroup: &str, unit: &str) -> bool {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .is_some_and(|path| path.split('/').any(|part| part == unit))
}

/// Where a placed game's override-redirect window `rect` (a splash, a menu) is drawn, always
/// whole on its stream output: centred there already, it is only pushed inside; else moved
/// there at the same relative spot it had on `screen` (the output it would have shown on).
pub fn onto_stream(
    rect: Rectangle<i32, Logical>,
    screen: Option<Rectangle<i32, Logical>>,
    stream: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let centre = rect.loc + rect.size.downscale(2).to_point();
    let screen = if stream.contains(centre) {
        stream
    } else {
        screen.unwrap_or(stream)
    };
    if screen == stream {
        let inside =
            |at: i32, len: i32, to: i32, to_len: i32| at.clamp(to, (to + to_len - len).max(to));
        let x = inside(rect.loc.x, rect.size.w, stream.loc.x, stream.size.w);
        let y = inside(rect.loc.y, rect.size.h, stream.loc.y, stream.size.h);
        return Rectangle::new((x, y).into(), rect.size);
    }
    let along = |at: i32, len: i32, from: i32, from_len: i32, to: i32, to_len: i32| {
        let room = f64::from((from_len - len).max(1));
        let fraction = (f64::from(at - from) / room).clamp(0.0, 1.0);
        to + (fraction * f64::from((to_len - len).max(0))).round() as i32
    };
    let x = along(
        rect.loc.x,
        rect.size.w,
        screen.loc.x,
        screen.size.w,
        stream.loc.x,
        stream.size.w,
    );
    let y = along(
        rect.loc.y,
        rect.size.h,
        screen.loc.y,
        screen.size.h,
        stream.loc.y,
        stream.size.h,
    );
    Rectangle::new((x, y).into(), rect.size)
}

/// A window of a placed unit, as the shell finds it when the unit is placed.
#[derive(Debug, Clone, PartialEq)]
pub struct Found<K> {
    pub window: K,
    /// The output it is on.
    pub output: String,
    pub fullscreen: bool,
    /// A dialog or child window: it moves along, but is never made fullscreen.
    pub dialog: bool,
}

/// What brings a window onto its stream output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A window on a desktop: it goes fullscreen on the stream output.
    Fullscreen,
    /// A fullscreen window or a dialog: it moves there as it is.
    Move,
}

/// The windows of a unit just placed on `stream` that must move there, windows first and
/// dialogs after them, so a dialog lands over its window. A window already fullscreen on
/// `stream`, and a dialog already on it, stay.
pub fn relocations<K>(found: Vec<Found<K>>, stream: &str) -> Vec<(K, Step)> {
    let (dialogs, windows): (Vec<_>, Vec<_>) = found.into_iter().partition(|f| f.dialog);
    let windows = windows.into_iter().filter_map(|f| {
        let step = match (f.fullscreen, f.output == stream) {
            (true, true) => return None,
            (true, false) => Step::Move,
            (false, _) => Step::Fullscreen,
        };
        Some((f.window, step))
    });
    let dialogs = dialogs
        .into_iter()
        .filter(|f| f.output != stream)
        .map(|f| (f.window, Step::Move));
    windows.chain(dialogs).collect()
}

/// A unit a game can run in: a scope or a service, by its bare name.
pub fn valid_unit(unit: &str) -> Result<(), String> {
    let stem = unit
        .strip_suffix(".scope")
        .or_else(|| unit.strip_suffix(".service"))
        .ok_or_else(|| format!("{unit:?} is not a .scope or .service unit"))?;
    if stem.is_empty() || unit.contains('/') || stem.starts_with("user@") {
        return Err(format!("{unit:?} is not a unit a game runs in"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: &str = "0::/user.slice/user-1000.slice/user@1000.service/workspace.slice/workspace-atlas.slice/play-game-7.scope\n";

    #[test]
    fn a_game_and_its_sub_groups_are_in_its_scope() {
        let mut places = StreamPlaces::default();
        places.place("play-game-7.scope", "VIRTUAL-1");
        assert_eq!(
            places.for_cgroup(GAME),
            Some(("play-game-7.scope", "VIRTUAL-1"))
        );
        let nested = GAME.replace(".scope\n", ".scope/wine\n");
        assert_eq!(
            places.for_cgroup(&nested).map(|(_, o)| o),
            Some("VIRTUAL-1")
        );
    }

    #[test]
    fn other_units_and_lookalikes_are_not() {
        let mut places = StreamPlaces::default();
        places.place("play-game-7.scope", "VIRTUAL-1");
        for cgroup in [
            GAME.replace("play-game-7", "play-game-70"),
            GAME.replace("play-game-7.scope", "app-term.scope"),
            "0::/\n".into(),
            "1:name=systemd:/play-game-7.scope\n".into(),
        ] {
            assert_eq!(places.for_cgroup(&cgroup), None, "{cgroup}");
        }
    }

    #[test]
    fn placing_again_moves_a_unit_and_clearing_forgets_it() {
        let mut places = StreamPlaces::default();
        places.place("play-game-7.scope", "VIRTUAL-1");
        places.place("play-game-8.scope", "VIRTUAL-1");
        places.place("play-game-7.scope", "VIRTUAL-2");
        assert_eq!(places.for_cgroup(GAME).map(|(_, o)| o), Some("VIRTUAL-2"));
        places.clear_output("VIRTUAL-2");
        assert_eq!(places.for_cgroup(GAME), None);
        places.clear_unit("play-game-8.scope");
        assert!(places.is_empty());
    }

    #[test]
    fn the_latest_placement_names_the_output() {
        let mut places = StreamPlaces::default();
        assert_eq!(places.latest_output(), None);
        places.place("play-game-7.scope", "VIRTUAL-1");
        places.place("play-game-8.scope", "VIRTUAL-2");
        assert_eq!(places.latest_output(), Some("VIRTUAL-2"));
        places.clear_output("VIRTUAL-2");
        assert_eq!(places.latest_output(), Some("VIRTUAL-1"));
        places.clear_unit("play-game-7.scope");
        assert_eq!(places.latest_output(), None);
    }

    fn found(window: u32, output: &str, fullscreen: bool, dialog: bool) -> Found<u32> {
        Found {
            window,
            output: output.to_owned(),
            fullscreen,
            dialog,
        }
    }

    #[test]
    fn a_fullscreen_window_on_another_output_moves_to_the_stream() {
        let found = vec![found(1, "VIRTUAL-1", true, false)];
        assert_eq!(relocations(found, "VIRTUAL-2"), [(1, Step::Move)]);
    }

    #[test]
    fn a_window_on_a_desktop_goes_fullscreen_on_the_stream() {
        let found = vec![
            found(1, "eDP-1", false, false),
            found(2, "VIRTUAL-2", false, false),
        ];
        assert_eq!(
            relocations(found, "VIRTUAL-2"),
            [(1, Step::Fullscreen), (2, Step::Fullscreen)]
        );
    }

    #[test]
    fn a_window_already_fullscreen_on_the_stream_stays() {
        let found = vec![
            found(1, "VIRTUAL-2", true, false),
            found(2, "VIRTUAL-2", false, true),
        ];
        assert!(relocations(found, "VIRTUAL-2").is_empty());
    }

    #[test]
    fn dialogs_move_after_their_windows_and_never_go_fullscreen() {
        let found = vec![
            found(1, "eDP-1", false, true),
            found(2, "eDP-1", true, false),
            found(3, "eDP-1", false, true),
        ];
        assert_eq!(
            relocations(found, "VIRTUAL-2"),
            [(2, Step::Move), (1, Step::Move), (3, Step::Move)]
        );
    }

    #[test]
    fn only_bare_scope_and_service_names_are_units() {
        assert!(valid_unit("play-game-7.scope").is_ok());
        assert!(valid_unit("app-steam@1.service").is_ok());
        for bad in [
            "",
            ".scope",
            "workspace-atlas.slice",
            "a/b.scope",
            "user@1000.service",
            "play-game-7",
        ] {
            assert!(valid_unit(bad).is_err(), "{bad:?}");
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    const SCREEN: (i32, i32, i32, i32) = (0, 0, 1920, 1080);
    const STREAM: (i32, i32, i32, i32) = (1920, 0, 2400, 1080);

    fn onto(r: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
        let (s, v) = (SCREEN, STREAM);
        onto_stream(r, Some(rect(s.0, s.1, s.2, s.3)), rect(v.0, v.1, v.2, v.3))
    }

    /// A splash centred on the screen is drawn centred on the stream output.
    #[test]
    fn a_splash_on_the_screen_moves_to_the_stream_centre() {
        assert_eq!(onto(rect(760, 340, 400, 400)), rect(2920, 340, 400, 400));
    }

    /// A menu of the game's window stays where the game put it, pushed inside the stream output.
    #[test]
    fn a_window_on_the_stream_output_stays_on_it() {
        assert_eq!(onto(rect(2000, 50, 200, 300)), rect(2000, 50, 200, 300));
        assert_eq!(onto(rect(1900, 900, 200, 300)), rect(1920, 780, 200, 300));
    }

    /// Corners stay in their corner, and nothing hangs off the stream output's edges.
    #[test]
    fn it_keeps_its_corner_and_stays_inside() {
        assert_eq!(onto(rect(0, 0, 100, 50)), rect(1920, 0, 100, 50));
        assert_eq!(onto(rect(1820, 1030, 100, 50)), rect(4220, 1030, 100, 50));
        assert_eq!(onto(rect(-500, 0, 3000, 2000)), rect(1920, 0, 3000, 2000));
    }

    /// One outside every output is drawn on the stream output by its own measure.
    #[test]
    fn one_on_no_output_lands_inside() {
        let v = STREAM;
        let moved = onto_stream(rect(-900, 5000, 300, 200), None, rect(v.0, v.1, v.2, v.3));
        assert_eq!(moved, rect(1920, 880, 300, 200));
    }
}
