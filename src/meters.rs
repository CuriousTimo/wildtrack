//! Peak/RMS meters with peak hold and a latched clip indicator.
//!
//! Fed on the reader side (never in the audio callback). Call `add` for
//! every sample of a channel, then `finish` once per UI tick.

use std::time::Duration;

pub const FLOOR_DB: f32 = -90.0;
const HOLD: Duration = Duration::from_millis(1500);
const FALL_DB_PER_SEC: f32 = 20.0;
const CLIP_LATCH: Duration = Duration::from_secs(2);
/// |sample| at or above this counts as a clip (-0.01 dBFS).
const CLIP_LEVEL: f32 = 0.999;

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub rms_db: f32,
    pub peak_db: f32,
    pub peak_hold_db: f32,
    pub clipped: bool,
}

#[derive(Debug)]
pub struct Meter {
    sum_sq: f64,
    count: u64,
    peak: f32,
    hold_db: f32,
    hold_left: Duration,
    clip_left: Duration,
    /// A clip since the last `finish`.
    clip_new: bool,
    /// The last reading that had samples, and how long ago that was.
    last: Option<Reading>,
    empty_for: Duration,
}

/// Ticks can come faster than audio blocks. Without samples the last
/// reading stands for this long before the meter reads silence.
const KEEP_READING: Duration = Duration::from_millis(250);

impl Default for Meter {
    fn default() -> Self {
        Self {
            sum_sq: 0.0,
            count: 0,
            peak: 0.0,
            hold_db: FLOOR_DB,
            hold_left: Duration::ZERO,
            clip_left: Duration::ZERO,
            clip_new: false,
            last: None,
            empty_for: Duration::ZERO,
        }
    }
}

fn to_db(x: f32) -> f32 {
    if x <= 0.0 { FLOOR_DB } else { (20.0 * x.log10()).max(FLOOR_DB) }
}

impl Meter {
    pub fn add(&mut self, s: f32) {
        let a = s.abs();
        self.sum_sq += f64::from(s) * f64::from(s);
        self.count += 1;
        self.peak = self.peak.max(a);
        if a >= CLIP_LEVEL {
            self.clip_new = true;
        }
    }

    /// Closes the window of `dt` and returns the reading for it.
    pub fn finish(&mut self, dt: Duration) -> Reading {
        // The latch starts when the clip is first shown, however long the
        // window was in which it happened.
        if std::mem::take(&mut self.clip_new) {
            self.clip_left = CLIP_LATCH;
        } else {
            self.clip_left = self.clip_left.saturating_sub(dt);
        }
        if self.count == 0 {
            self.empty_for += dt;
            if let Some(last) = self.last.as_ref().filter(|_| self.empty_for < KEEP_READING) {
                return Reading { clipped: self.clip_left > Duration::ZERO, ..last.clone() };
            }
        } else {
            self.empty_for = Duration::ZERO;
        }
        let had_samples = self.count > 0;
        let rms = if self.count == 0 { 0.0 } else { (self.sum_sq / self.count as f64).sqrt() as f32 };
        let peak_db = to_db(self.peak);
        if peak_db >= self.hold_db {
            self.hold_db = peak_db;
            self.hold_left = HOLD;
        } else if self.hold_left > Duration::ZERO {
            self.hold_left = self.hold_left.saturating_sub(dt);
        } else {
            self.hold_db = (self.hold_db - FALL_DB_PER_SEC * dt.as_secs_f32()).max(peak_db);
        }
        let reading = Reading {
            rms_db: to_db(rms),
            peak_db,
            peak_hold_db: self.hold_db,
            clipped: self.clip_left > Duration::ZERO,
        };
        self.sum_sq = 0.0;
        self.count = 0;
        self.peak = 0.0;
        self.last = had_samples.then(|| reading.clone());
        reading
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(40);

    #[test]
    fn sine_levels() {
        let mut m = Meter::default();
        for i in 0..1920 {
            m.add(0.5 * (i as f32 * 0.1).sin());
        }
        let r = m.finish(TICK);
        assert!((r.peak_db + 6.02).abs() < 0.1, "{}", r.peak_db);
        assert!((r.rms_db + 9.03).abs() < 0.2, "{}", r.rms_db);
        assert!(!r.clipped);
    }

    #[test]
    fn silence_reads_floor() {
        let mut m = Meter::default();
        let r = m.finish(TICK);
        assert_eq!((r.rms_db, r.peak_db), (FLOOR_DB, FLOOR_DB));
    }

    #[test]
    fn hold_then_fall() {
        let mut m = Meter::default();
        m.add(1.0 / 2.0);
        m.finish(TICK);
        // Quiet afterwards: hold stays for 1.5 s, then falls 20 dB/s.
        m.add(0.0);
        let mut r = m.finish(TICK);
        assert!((r.peak_hold_db + 6.02).abs() < 0.1);
        for _ in 0..40 {
            m.add(0.0);
            r = m.finish(TICK); // 1.6 s
        }
        assert!(r.peak_hold_db < -6.5 && r.peak_hold_db > -10.0, "{}", r.peak_hold_db);
    }

    #[test]
    fn a_tick_without_samples_keeps_the_reading_briefly() {
        let mut m = Meter::default();
        m.add(0.5);
        let first = m.finish(TICK);
        assert_eq!(m.finish(TICK), first, "no block arrived in this tick");
        for _ in 0..10 {
            m.finish(TICK);
        }
        assert_eq!(m.finish(TICK).peak_db, FLOOR_DB, "the stream has stopped");
    }

    #[test]
    fn a_clip_in_a_long_tick_is_still_shown_for_two_seconds() {
        let mut m = Meter::default();
        m.add(1.0);
        assert!(m.finish(Duration::from_secs(5)).clipped);
        assert!(m.finish(TICK).clipped);
    }

    #[test]
    fn clip_latches_for_two_seconds() {
        let mut m = Meter::default();
        m.add(1.0);
        assert!(m.finish(TICK).clipped);
        let mut still = 0;
        for _ in 0..60 {
            if m.finish(TICK).clipped {
                still += 1;
            }
        }
        assert!((48..=50).contains(&still), "{still}");
    }
}
