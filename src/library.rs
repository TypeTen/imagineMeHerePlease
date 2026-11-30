//! Saved presets (single locations) and routes, stored in one TOML file.
//!
//! ```toml
//! [presets.office]
//! lat = 51.5074
//! lon = -0.1278
//!
//! [routes.commute]
//! closed = false
//! points = [{ lat = 51.5, lon = -0.12 }, { lat = 51.51, lon = -0.13 }]
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::geo::Coord;

/// Upper bound on points in a saved/played route (keeps files and requests sane).
pub const MAX_ROUTE_POINTS: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRoute {
    pub points: Vec<Coord>,
    /// Closed routes return to their first point (a loop/circuit).
    #[serde(default)]
    pub closed: bool,
}

impl SavedRoute {
    pub fn new(points: Vec<Coord>, closed: bool) -> Result<Self> {
        if points.len() < 2 {
            bail!("a route needs at least 2 points");
        }
        if points.len() > MAX_ROUTE_POINTS {
            bail!("routes are limited to {MAX_ROUTE_POINTS} points");
        }
        Ok(Self { points, closed })
    }

    /// The path to travel, including the leg back to the start if closed.
    pub fn path(&self) -> Vec<Coord> {
        let mut p = self.points.clone();
        if self.closed
            && let (Some(first), Some(last)) = (p.first().copied(), p.last())
            && first != *last
        {
            p.push(first);
        }
        p
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub presets: BTreeMap<String, Coord>,
    #[serde(default)]
    pub routes: BTreeMap<String, SavedRoute>,
}

pub fn default_path() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "imhp").context("could not determine a config directory")?;
    Ok(dirs.config_dir().join("library.toml"))
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok =
        !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("names must be 1-64 chars of [A-Za-z0-9_-]");
    }
    Ok(())
}

impl Library {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Earlier versions stored presets in presets.toml next to it.
                let legacy = path.with_file_name("presets.toml");
                if legacy != path && legacy.is_file() {
                    return Self::load(&legacy);
                }
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Atomic save: write to a sibling temp file then rename over the target.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn preset(&self, name: &str) -> Option<Coord> {
        self.presets.get(name).copied()
    }

    pub fn add_preset(&mut self, name: &str, coord: Coord) -> Result<()> {
        validate_name(name)?;
        self.presets.insert(name.to_owned(), coord);
        Ok(())
    }

    pub fn remove_preset(&mut self, name: &str) -> bool {
        self.presets.remove(name).is_some()
    }

    pub fn add_route(&mut self, name: &str, route: SavedRoute) -> Result<()> {
        validate_name(name)?;
        self.routes.insert(name.to_owned(), route);
        Ok(())
    }

    pub fn remove_route(&mut self, name: &str) -> bool {
        self.routes.remove(name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(lat: f64, lon: f64) -> Coord {
        Coord::new(lat, lon).unwrap()
    }

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/library.toml");
        assert!(Library::load(&path).unwrap().presets.is_empty());

        let mut lib = Library::default();
        lib.add_preset("office", c(51.5, -0.12)).unwrap();
        lib.add_route("loop", SavedRoute::new(vec![c(0.0, 0.0), c(0.0, 1.0)], true).unwrap()).unwrap();
        lib.save(&path).unwrap();

        let lib = Library::load(&path).unwrap();
        assert_eq!(lib.preset("office"), Some(c(51.5, -0.12)));
        assert!(lib.routes["loop"].closed);
    }

    #[test]
    fn reads_legacy_presets_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("presets.toml"), "[presets.home]\nlat = 1.0\nlon = 2.0\n").unwrap();
        let lib = Library::load(&dir.path().join("library.toml")).unwrap();
        assert_eq!(lib.preset("home"), Some(c(1.0, 2.0)));
    }

    #[test]
    fn rejects_bad_names_and_coords() {
        let mut lib = Library::default();
        assert!(lib.add_preset("../etc", c(0.0, 0.0)).is_err());
        assert!(lib.add_preset("", c(0.0, 0.0)).is_err());
        assert!(toml::from_str::<Library>("[presets.x]\nlat = 95.0\nlon = 0.0\n").is_err());
    }

    #[test]
    fn closed_route_path_returns_to_start() {
        let r = SavedRoute::new(vec![c(0.0, 0.0), c(0.0, 1.0), c(1.0, 1.0)], true).unwrap();
        assert_eq!(r.path().len(), 4);
        assert_eq!(r.path().last(), Some(&c(0.0, 0.0)));
        let open = SavedRoute { closed: false, ..r };
        assert_eq!(open.path().len(), 3);
        assert!(SavedRoute::new(vec![c(0.0, 0.0)], false).is_err());
    }
}
