//! GPX loading and constant-speed route sampling.

use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::geo::Coord;

/// Fastest playback we accept (roughly airliner cruising speed).
pub const MAX_SPEED_MPS: f64 = 300.0;

/// How often a moving run sends the phone a new position. 1 s matches the
/// cadence of a real iPhone's GPS.
pub const DEFAULT_INTERVAL_S: f64 = 1.0;
pub const MIN_INTERVAL_S: f64 = 0.1;
pub const MAX_INTERVAL_S: f64 = 60.0;

/// Validates an update interval in seconds.
pub fn update_interval(secs: f64) -> Result<Duration> {
    if !(secs.is_finite() && (MIN_INTERVAL_S..=MAX_INTERVAL_S).contains(&secs)) {
        bail!("update interval must be between {MIN_INTERVAL_S} and {MAX_INTERVAL_S} seconds");
    }
    Ok(Duration::from_secs_f64(secs))
}

/// Refuse absurdly large GPX files rather than parsing them into memory.
const MAX_GPX_BYTES: u64 = 64 * 1024 * 1024;

/// Loads every point from a GPX file, in order: track points first, then
/// route points, then (if neither exist) waypoints.
pub fn load_gpx(path: &Path) -> Result<Vec<Coord>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file.metadata()?.len();
    if len > MAX_GPX_BYTES {
        bail!("{} is {len} bytes; refusing files over {MAX_GPX_BYTES} bytes", path.display());
    }
    parse_gpx(BufReader::new(file)).with_context(|| format!("loading {}", path.display()))
}

/// Parses GPX from any reader (used for uploads from the web UI).
pub fn parse_gpx(reader: impl std::io::Read) -> Result<Vec<Coord>> {
    let gpx = gpx::read(reader).context("invalid GPX")?;

    let to_coord = |w: &gpx::Waypoint| {
        let p = w.point();
        Coord::new(p.y(), p.x())
    };

    let mut points: Vec<Coord> = gpx
        .tracks
        .iter()
        .flat_map(|t| t.segments.iter())
        .flat_map(|s| s.points.iter())
        .map(to_coord)
        .collect::<Result<_>>()?;
    if points.is_empty() {
        points = gpx.routes.iter().flat_map(|r| r.points.iter()).map(to_coord).collect::<Result<_>>()?;
    }
    if points.is_empty() {
        points = gpx.waypoints.iter().map(to_coord).collect::<Result<_>>()?;
    }
    if points.is_empty() {
        bail!("GPX contains no track, route or waypoints");
    }
    Ok(points)
}

/// Serialises points as a single-track GPX 1.1 document.
pub fn to_gpx(name: &str, points: &[Coord]) -> Result<Vec<u8>> {
    let mut seg = gpx::TrackSegment::new();
    seg.points = points.iter().map(|c| gpx::Waypoint::new(geo_types::Point::new(c.lon, c.lat))).collect();
    let mut track = gpx::Track::new();
    track.name = Some(name.to_owned());
    track.segments.push(seg);
    let doc = gpx::Gpx {
        version: gpx::GpxVersion::Gpx11,
        creator: Some(concat!("imhp ", env!("CARGO_PKG_VERSION")).to_owned()),
        tracks: vec![track],
        ..Default::default()
    };
    let mut out = Vec::new();
    gpx::write(&doc, &mut out).context("writing GPX")?;
    Ok(out)
}

/// Walks a polyline at a fixed speed, yielding one position per `tick`.
///
/// Positions are interpolated along each segment so the device sees smooth,
/// realistic movement regardless of how dense the GPX file is.
#[derive(Debug, Clone)]
pub struct RoutePlayer {
    points: Vec<Coord>,
    /// `cum[i]` = distance from the start to `points[i]`.
    cum: Vec<f64>,
    step_m: f64,
    /// Distance along the route of the next position to emit.
    next_m: f64,
    /// Distance along the route of the last emitted position.
    emitted_m: f64,
    /// Segment containing `next_m` (monotonic, so lookups are O(1) amortised).
    seg: usize,
    done: bool,
}

impl RoutePlayer {
    /// `speed_mps` is in metres per second.
    pub fn new(points: Vec<Coord>, speed_mps: f64, tick: Duration) -> Result<Self> {
        if points.is_empty() {
            bail!("route has no points");
        }
        if !(speed_mps.is_finite() && speed_mps > 0.0 && speed_mps <= MAX_SPEED_MPS) {
            bail!("speed must be between 0 and {MAX_SPEED_MPS} m/s");
        }
        let mut cum = Vec::with_capacity(points.len());
        let mut d = 0.0;
        cum.push(0.0);
        for w in points.windows(2) {
            d += w[0].distance_m(&w[1]);
            cum.push(d);
        }
        let step_m = speed_mps * tick.as_secs_f64();
        Ok(Self { points, cum, step_m, next_m: 0.0, emitted_m: 0.0, seg: 0, done: false })
    }

    pub fn total_distance_m(&self) -> f64 {
        self.cum.last().copied().unwrap_or(0.0)
    }

    /// Distance along the route of the most recently emitted position.
    pub fn travelled_m(&self) -> f64 {
        self.emitted_m
    }

    /// Direction of travel at the most recently emitted position, in degrees.
    pub fn heading_deg(&self) -> f64 {
        let i = self.segment_at(self.emitted_m);
        match (self.points.get(i), self.points.get(i + 1)) {
            (Some(a), Some(b)) => a.bearing_deg(b),
            _ => 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.next_m = 0.0;
        self.emitted_m = 0.0;
        self.seg = 0;
        self.done = false;
    }

    /// Index of the (non-degenerate where possible) segment containing distance `d`.
    fn segment_at(&self, d: f64) -> usize {
        let last_seg = self.points.len().saturating_sub(2);
        self.cum.partition_point(|&c| c <= d).saturating_sub(1).min(last_seg)
    }
}

impl Iterator for RoutePlayer {
    type Item = Coord;

    fn next(&mut self) -> Option<Coord> {
        if self.done {
            return None;
        }
        let total = self.total_distance_m();
        if self.next_m >= total {
            self.done = true;
            self.emitted_m = total;
            return self.points.last().copied();
        }
        // Skip past segments that end at or before the target distance.
        while self.cum[self.seg + 1] <= self.next_m {
            self.seg += 1;
        }
        let (a, b) = (self.points[self.seg], self.points[self.seg + 1]);
        let len = self.cum[self.seg + 1] - self.cum[self.seg];
        let here = a.lerp(&b, (self.next_m - self.cum[self.seg]) / len);
        self.emitted_m = self.next_m;
        self.next_m += self.step_m;
        Some(here)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(lat: f64, lon: f64) -> Coord {
        Coord::new(lat, lon).unwrap()
    }

    #[test]
    fn walks_at_requested_speed() {
        // ~1.11 km due north.
        let pts = vec![c(0.0, 0.0), c(0.01, 0.0)];
        let total = pts[0].distance_m(&pts[1]);
        // 10 m/s, 1 s ticks.
        let player = RoutePlayer::new(pts, 10.0, Duration::from_secs(1)).unwrap();
        let samples: Vec<_> = player.collect();
        let expected = (total / 10.0).ceil() as usize + 1;
        assert!((samples.len() as isize - expected as isize).abs() <= 1, "{} vs {expected}", samples.len());
        for w in samples.windows(2) {
            assert!(w[0].distance_m(&w[1]) <= 10.0 + 1e-6);
        }
        assert_eq!(*samples.last().unwrap(), c(0.01, 0.0));
    }

    #[test]
    fn there_and_back_quarter_time_is_halfway_out() {
        // A two-point closed route is A -> B -> A.
        let (a, b) = (c(51.5, -0.12), c(51.5, -0.10));
        let len = a.distance_m(&b);
        let mut p = RoutePlayer::new(vec![a, b, a], len / 100.0, Duration::from_secs(1)).unwrap();
        // 200 ticks for the full 2×len trip; tick 50 is 25% of the time.
        let pos = p.by_ref().nth(50).unwrap();
        assert!((p.travelled_m() / p.total_distance_m() - 0.25).abs() < 1e-6);
        assert!(pos.distance_m(&a.lerp(&b, 0.5)) < 0.5, "{pos:?}");
        assert!((p.heading_deg() - a.bearing_deg(&b)).abs() < 1e-6);
        // Three-quarters through: halfway back, heading home.
        let pos = p.by_ref().nth(99).unwrap(); // tick 150 = 75%
        assert!(pos.distance_m(&a.lerp(&b, 0.5)) < 0.5, "{pos:?}");
        assert!((p.heading_deg() - b.bearing_deg(&a)).abs() < 1e-6);
    }

    #[test]
    fn skips_dense_and_duplicate_points() {
        let pts = vec![c(0.0, 0.0), c(0.0, 0.0), c(0.00001, 0.0), c(0.00002, 0.0), c(0.001, 0.0)];
        let samples: Vec<_> = RoutePlayer::new(pts, 100.0, Duration::from_secs(1)).unwrap().collect();
        // 100 m/s over ~111 m: start, one interior point, end.
        assert_eq!(samples.len(), 3);
    }

    #[test]
    fn single_point_route() {
        let samples: Vec<_> = RoutePlayer::new(vec![c(1.0, 2.0)], 1.4, Duration::from_secs(1)).unwrap().collect();
        assert_eq!(samples, vec![c(1.0, 2.0)]);
    }

    #[test]
    fn update_interval_bounds() {
        assert_eq!(update_interval(DEFAULT_INTERVAL_S).unwrap(), Duration::from_secs(1));
        assert!(update_interval(MIN_INTERVAL_S).is_ok());
        assert!(update_interval(MAX_INTERVAL_S).is_ok());
        assert!(update_interval(0.05).is_err());
        assert!(update_interval(61.0).is_err());
        assert!(update_interval(f64::NAN).is_err());
    }

    #[test]
    fn rejects_bad_speed() {
        assert!(RoutePlayer::new(vec![c(0.0, 0.0)], 0.0, Duration::from_secs(1)).is_err());
        assert!(RoutePlayer::new(vec![c(0.0, 0.0)], f64::NAN, Duration::from_secs(1)).is_err());
        assert!(RoutePlayer::new(vec![c(0.0, 0.0)], MAX_SPEED_MPS + 1.0, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn gpx_export_roundtrips() {
        let pts = vec![c(51.5, -0.12), c(51.51, -0.13), c(-33.8688, 151.2093)];
        let bytes = to_gpx("a <weird> & \"name\"", &pts).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("&lt;weird&gt;"), "name must be XML-escaped: {text}");
        assert_eq!(parse_gpx(&bytes[..]).unwrap(), pts);
    }

    #[test]
    fn parses_gpx_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.gpx");
        std::fs::write(
            &path,
            r#"<?xml version="1.0"?>
<gpx version="1.1" creator="test" xmlns="http://www.topografix.com/GPX/1/1">
  <trk><trkseg>
    <trkpt lat="51.5" lon="-0.12"></trkpt>
    <trkpt lat="51.51" lon="-0.13"></trkpt>
  </trkseg></trk>
</gpx>"#,
        )
        .unwrap();
        let pts = load_gpx(&path).unwrap();
        assert_eq!(pts, vec![c(51.5, -0.12), c(51.51, -0.13)]);
    }
}
