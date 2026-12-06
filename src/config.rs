//! Settings file, kept next to the executable (ds3sm is portable: one folder,
//! no installer). Plain `key = value` lines; `#` starts a comment.
//!
//! ```text
//! # ds3sm.toml
//! home_lat = 48.86
//! home_lon = 2.35
//! ```
//!
//! `home_lat`/`home_lon` give your exact location for the distance, fiber
//! bound and inflation columns. Without them ds3sm estimates your location
//! from your public IP once at start (`baseline.rs`), which is coarser. The
//! file is local and never logged or exported; the GUI's settings page will
//! write it later.

use crate::geo::LatLon;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "ds3sm.toml";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub home: Option<LatLon>,
}

/// `ds3sm.toml` next to the running executable.
pub fn path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default()
        .join(FILE_NAME)
}

/// Read the settings file (missing file = defaults).
pub fn load() -> Config {
    std::fs::read_to_string(path())
        .map(|s| parse(&s))
        .unwrap_or_default()
}

pub fn parse(text: &str) -> Config {
    let mut lat = None;
    let mut lon = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"').parse::<f64>().ok();
        match k.trim() {
            "home_lat" => lat = v.filter(|x| (-90.0..=90.0).contains(x)),
            "home_lon" => lon = v.filter(|x| (-180.0..=180.0).contains(x)),
            _ => {}
        }
    }
    Config {
        home: lat.zip(lon).map(|(lat, lon)| LatLon { lat, lon }),
    }
}

/// `ds3sm config`: where the file is and what it says.
pub fn show() {
    let p = path();
    let c = load();
    println!("settings file: {}", p.display());
    println!(
        "  {}",
        if p.exists() {
            "found"
        } else {
            "not created yet"
        }
    );
    match c.home {
        Some(_) => println!("  home location: set (exact distances)"),
        None => println!(
            "  home location: not set; estimated from your IP at each start. For exact distances add\n    home_lat = <latitude>\n    home_lon = <longitude>"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_home_and_ignores_the_rest() {
        let c =
            parse("# my settings\nhome_lat = 48.5\nhome_lon = \"-1.25\" # comment\nother = 1\n");
        assert_eq!(
            c.home,
            Some(LatLon {
                lat: 48.5,
                lon: -1.25
            })
        );
    }

    #[test]
    fn needs_both_values_in_range() {
        assert_eq!(parse("home_lat = 48.5").home, None);
        assert_eq!(parse("home_lat = 95\nhome_lon = 10").home, None);
        assert_eq!(parse("").home, None);
    }
}
