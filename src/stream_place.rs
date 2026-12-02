// SPDX-License-Identifier: GPL-3.0-only

//! Which stream output a process's windows open on. A stream client names the
//! systemd unit a game runs in (a launcher starts each game in a scope of its own
//! before it runs anything), so every process the game starts, however it forks or
//! re-parents, is found by its cgroup when it maps a window.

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
}
