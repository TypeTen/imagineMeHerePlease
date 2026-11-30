//! Coordinate type, parsing/validation and great-circle maths.

use std::fmt;
use std::str::FromStr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Mean Earth radius in metres (IUGG).
const EARTH_RADIUS_M: f64 = 6_371_008.8;

/// A validated WGS-84 coordinate. Construct via [`Coord::new`] so that
/// out-of-range or non-finite values can never reach the device.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawCoord")]
pub struct Coord {
    pub lat: f64,
    pub lon: f64,
}

#[derive(Deserialize)]
struct RawCoord {
    lat: f64,
    lon: f64,
}

impl TryFrom<RawCoord> for Coord {
    type Error = anyhow::Error;
    fn try_from(r: RawCoord) -> Result<Self> {
        Coord::new(r.lat, r.lon)
    }
}

impl Coord {
    pub fn new(lat: f64, lon: f64) -> Result<Self> {
        if !lat.is_finite() || !lon.is_finite() {
            bail!("coordinates must be finite numbers");
        }
        if !(-90.0..=90.0).contains(&lat) {
            bail!("latitude {lat} out of range [-90, 90]");
        }
        if !(-180.0..=180.0).contains(&lon) {
            bail!("longitude {lon} out of range [-180, 180]");
        }
        Ok(Self { lat, lon })
    }

    /// Haversine distance in metres.
    pub fn distance_m(&self, other: &Coord) -> f64 {
        let (p1, p2) = (self.lat.to_radians(), other.lat.to_radians());
        let dp = p2 - p1;
        let dl = (other.lon - self.lon).to_radians();
        let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
        2.0 * EARTH_RADIUS_M * a.sqrt().asin()
    }

    /// Initial great-circle bearing from `self` to `other`, in degrees `[0, 360)`.
    pub fn bearing_deg(&self, other: &Coord) -> f64 {
        let (p1, p2) = (self.lat.to_radians(), other.lat.to_radians());
        let dl = (other.lon - self.lon).to_radians();
        let y = dl.sin() * p2.cos();
        let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
        y.atan2(x).to_degrees().rem_euclid(360.0)
    }

    /// The point `distance_m` metres away along great-circle `bearing_deg`.
    pub fn destination(&self, bearing_deg: f64, distance_m: f64) -> Coord {
        let d = distance_m / EARTH_RADIUS_M;
        let b = bearing_deg.to_radians();
        let p1 = self.lat.to_radians();
        let l1 = self.lon.to_radians();
        let p2 = (p1.sin() * d.cos() + p1.cos() * d.sin() * b.cos()).asin();
        let l2 = l1 + (b.sin() * d.sin() * p1.cos()).atan2(d.cos() - p1.sin() * p2.sin());
        Coord { lat: p2.to_degrees().clamp(-90.0, 90.0), lon: (l2.to_degrees() + 540.0).rem_euclid(360.0) - 180.0 }
    }

    /// Linear interpolation between two nearby points (`t` in `[0, 1]`).
    /// Good enough for the short segments in a GPX track; handles the
    /// antimeridian by taking the short way round.
    pub fn lerp(&self, other: &Coord, t: f64) -> Coord {
        let t = t.clamp(0.0, 1.0);
        let mut dlon = other.lon - self.lon;
        if dlon > 180.0 {
            dlon -= 360.0;
        } else if dlon < -180.0 {
            dlon += 360.0;
        }
        let mut lon = self.lon + dlon * t;
        if lon > 180.0 {
            lon -= 360.0;
        } else if lon < -180.0 {
            lon += 360.0;
        }
        Coord { lat: self.lat + (other.lat - self.lat) * t, lon }
    }
}

impl fmt::Display for Coord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.6}, {:.6}", self.lat, self.lon)
    }
}

/// Parses `"lat,lon"` or `"lat lon"`.
impl FromStr for Coord {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split(|c: char| c == ',' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
        match parts.as_slice() {
            [lat, lon] => Coord::new(lat.parse()?, lon.parse()?),
            _ => bail!("expected \"LAT,LON\", got {s:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_ranges() {
        assert!(Coord::new(91.0, 0.0).is_err());
        assert!(Coord::new(0.0, -180.1).is_err());
        assert!(Coord::new(f64::NAN, 0.0).is_err());
        assert!(Coord::new(f64::INFINITY, 0.0).is_err());
        assert!(Coord::new(-90.0, 180.0).is_ok());
    }

    #[test]
    fn parses_strings() {
        let c: Coord = "51.5074, -0.1278".parse().unwrap();
        assert_eq!(c, Coord::new(51.5074, -0.1278).unwrap());
        let c: Coord = "51.5 -0.12".parse().unwrap();
        assert_eq!(c.lon, -0.12);
        assert!("51.5".parse::<Coord>().is_err());
        assert!("a,b".parse::<Coord>().is_err());
    }

    #[test]
    fn serde_validates() {
        assert!(serde_json::from_str::<Coord>(r#"{"lat":100,"lon":0}"#).is_err());
        assert!(serde_json::from_str::<Coord>(r#"{"lat":10,"lon":0}"#).is_ok());
    }

    #[test]
    fn haversine_london_paris() {
        let london = Coord::new(51.5074, -0.1278).unwrap();
        let paris = Coord::new(48.8566, 2.3522).unwrap();
        let d = london.distance_m(&paris);
        assert!((d - 343_500.0).abs() < 1_500.0, "{d}");
    }

    #[test]
    fn bearing_and_destination_agree() {
        let a = Coord::new(51.5, -0.12).unwrap();
        for bearing in [0.0, 45.0, 90.0, 180.0, 271.5] {
            let b = a.destination(bearing, 1_000.0);
            assert!((a.distance_m(&b) - 1_000.0).abs() < 0.01, "{bearing}");
            let back = a.bearing_deg(&b);
            let diff = ((back - bearing + 540.0) % 360.0 - 180.0).abs();
            assert!(diff < 0.01, "{bearing} vs {back}");
        }
        // Wraps across the antimeridian.
        let c = Coord::new(0.0, 179.9999).unwrap().destination(90.0, 1_000.0);
        assert!(c.lon < -179.0, "{c:?}");
    }

    #[test]
    fn lerp_crosses_antimeridian_short_way() {
        let a = Coord::new(0.0, 179.0).unwrap();
        let b = Coord::new(0.0, -179.0).unwrap();
        let mid = a.lerp(&b, 0.5);
        assert!((mid.lon.abs() - 180.0).abs() < 1e-9, "{mid:?}");
    }
}
