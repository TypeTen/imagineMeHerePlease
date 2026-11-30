//! "Potter about": an aimless but believable walk.
//!
//! Moves at a constant speed. Every `turn_every_s` seconds it picks a random
//! turn in `[-max_turn_deg, +max_turn_deg]` and spreads it evenly over the next
//! interval, so the path curves smoothly instead of zig-zagging. A run of
//! near-zero turns walks a straight line; a run of maximum turns walks a
//! circle; most of the time it's somewhere in between.

use anyhow::{Result, bail};

use crate::geo::Coord;
use crate::route::MAX_SPEED_MPS;

pub const DEFAULT_TURN_EVERY_S: f64 = 5.0;
pub const DEFAULT_MAX_TURN_DEG: f64 = 40.0;

#[derive(Debug, Clone)]
pub struct Potter {
    pos: Coord,
    heading: f64,
    speed_mps: f64,
    turn_every_s: f64,
    max_turn_deg: f64,
    /// Current turn rate (degrees per second) for this interval.
    rate: f64,
    /// Seconds until the next turn is chosen.
    until_turn: f64,
    rng: SplitMix64,
}

impl Potter {
    pub fn new(start: Coord, speed_mps: f64, turn_every_s: f64, max_turn_deg: f64, seed: u64) -> Result<Self> {
        if !(speed_mps.is_finite() && speed_mps > 0.0 && speed_mps <= MAX_SPEED_MPS) {
            bail!("speed must be between 0 and {MAX_SPEED_MPS} m/s");
        }
        if !(turn_every_s.is_finite() && (1.0..=600.0).contains(&turn_every_s)) {
            bail!("turn interval must be between 1 and 600 seconds");
        }
        if !(max_turn_deg.is_finite() && (0.0..=180.0).contains(&max_turn_deg)) {
            bail!("maximum turn must be between 0 and 180 degrees");
        }
        let mut rng = SplitMix64(seed);
        let heading = rng.next_f64() * 360.0;
        let mut p =
            Self { pos: start, heading, speed_mps, turn_every_s, max_turn_deg, rate: 0.0, until_turn: 0.0, rng };
        p.pick_turn();
        Ok(p)
    }

    /// Seeds from the OS RNG.
    pub fn new_random(start: Coord, speed_mps: f64, turn_every_s: f64, max_turn_deg: f64) -> Result<Self> {
        let mut seed = [0u8; 8];
        getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
        Self::new(start, speed_mps, turn_every_s, max_turn_deg, u64::from_le_bytes(seed))
    }

    fn pick_turn(&mut self) {
        let turn = (self.rng.next_f64() * 2.0 - 1.0) * self.max_turn_deg;
        self.rate = turn / self.turn_every_s;
        self.until_turn = self.turn_every_s;
    }

    pub fn position(&self) -> Coord {
        self.pos
    }

    pub fn heading_deg(&self) -> f64 {
        self.heading
    }

    pub fn turn_rate_deg_s(&self) -> f64 {
        self.rate
    }

    pub fn speed_mps(&self) -> f64 {
        self.speed_mps
    }

    /// Advances `dt` seconds and returns the new position.
    pub fn step(&mut self, dt: f64) -> Coord {
        let mut left = dt;
        // Split the step at turn boundaries so each interval turns exactly its share.
        while left > 1e-9 {
            let chunk = left.min(self.until_turn);
            // Move along the mid-chunk heading for a smooth arc.
            let mid = self.heading + self.rate * chunk / 2.0;
            self.pos = self.pos.destination(mid, self.speed_mps * chunk);
            self.heading = (self.heading + self.rate * chunk).rem_euclid(360.0);
            self.until_turn -= chunk;
            left -= chunk;
            if self.until_turn <= 1e-9 {
                self.pick_turn();
            }
        }
        self.pos
    }
}

/// Tiny, dependency-free PRNG (SplitMix64). Not for security - just wandering.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start() -> Coord {
        Coord::new(51.5, -0.12).unwrap()
    }

    fn angle_diff(a: f64, b: f64) -> f64 {
        ((b - a + 540.0) % 360.0) - 180.0
    }

    #[test]
    fn moves_at_requested_speed() {
        let mut p = Potter::new(start(), 1.4, 5.0, 40.0, 1).unwrap();
        for _ in 0..100 {
            let before = p.position();
            let after = p.step(1.0);
            // Chord of a gentle arc is a hair shorter than the arc itself.
            let d = before.distance_m(&after);
            assert!((1.39..=1.4001).contains(&d), "{d}");
        }
    }

    #[test]
    fn each_interval_turns_at_most_max() {
        for seed in 0..50 {
            let mut p = Potter::new(start(), 1.4, 5.0, 40.0, seed).unwrap();
            for _ in 0..20 {
                let h0 = p.heading_deg();
                for _ in 0..5 {
                    p.step(1.0);
                }
                let turned = angle_diff(h0, p.heading_deg()).abs();
                assert!(turned <= 40.0 + 1e-6, "seed {seed}: turned {turned}");
            }
        }
    }

    #[test]
    fn zero_max_turn_walks_straight() {
        let mut p = Potter::new(start(), 5.0, 5.0, 0.0, 7).unwrap();
        let h = p.heading_deg();
        for _ in 0..200 {
            p.step(1.0);
        }
        assert!(angle_diff(h, p.heading_deg()).abs() < 1e-9);
    }

    #[test]
    fn turns_vary_between_intervals() {
        let mut p = Potter::new(start(), 1.4, 5.0, 40.0, 3).unwrap();
        let mut rates = Vec::new();
        for _ in 0..10 {
            rates.push(p.turn_rate_deg_s());
            p.step(5.0);
        }
        rates.dedup_by(|a, b| (*a - *b).abs() < 1e-12);
        assert!(rates.len() > 5, "{rates:?}");
        assert!(rates.iter().all(|r| r.abs() <= 8.0 + 1e-9)); // 40° / 5 s
    }

    #[test]
    fn validates_settings() {
        assert!(Potter::new(start(), 0.0, 5.0, 40.0, 0).is_err());
        assert!(Potter::new(start(), 1.4, 0.5, 40.0, 0).is_err());
        assert!(Potter::new(start(), 1.4, 5.0, 200.0, 0).is_err());
        assert!(Potter::new(start(), 1.4, 5.0, f64::NAN, 0).is_err());
    }
}
