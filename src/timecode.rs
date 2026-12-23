//! SMPTE timecode primitives (non-drop-frame for now).

use std::fmt;

/// Frame rate as a rational, e.g. 25/1 or 24000/1001.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameRate {
    pub num: u32,
    pub den: u32,
}

impl FrameRate {
    pub const FPS_25: Self = Self { num: 25, den: 1 };

    /// Real frames per second.
    pub fn fps(&self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }

    /// Integer frames per timecode second (24000/1001 -> 24).
    pub fn nominal(&self) -> u32 {
        self.num.div_ceil(self.den)
    }

    /// Short human label: "25", "23.976", "29.97".
    pub fn label(&self) -> String {
        if self.num.is_multiple_of(self.den) {
            return (self.num / self.den).to_string();
        }
        let s = format!("{:.3}", self.num as f64 / self.den as f64);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// A time-of-day SMPTE timecode `HH:MM:SS:FF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timecode {
    pub h: u8,
    pub m: u8,
    pub s: u8,
    pub f: u8,
}

impl Timecode {
    /// Build from a frame count since midnight; wraps at 24h.
    pub fn from_frames(total: u64, fps: u32) -> Self {
        let fps = fps as u64;
        let total = total % (24 * 3600 * fps);
        let secs = total / fps;
        Self { h: (secs / 3600) as u8, m: (secs / 60 % 60) as u8, s: (secs % 60) as u8, f: (total % fps) as u8 }
    }

    /// Frames since midnight.
    pub fn to_frames(self, fps: u32) -> u64 {
        let secs = self.h as u64 * 3600 + self.m as u64 * 60 + self.s as u64;
        secs * fps as u64 + self.f as u64
    }
}

impl fmt::Display for Timecode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}:{:02}", self.h, self.m, self.s, self.f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip() {
        let tc = Timecode::from_frames(910_814, 25);
        assert_eq!(tc.to_string(), "10:07:12:14");
        assert_eq!(tc.to_frames(25), 910_814);
    }

    #[test]
    fn wraps_at_midnight() {
        let day = 24 * 3600 * 25;
        assert_eq!(Timecode::from_frames(day + 3, 25).to_string(), "00:00:00:03");
    }

    #[test]
    fn rate_labels() {
        assert_eq!(FrameRate::FPS_25.label(), "25");
        assert_eq!(FrameRate { num: 24000, den: 1001 }.label(), "23.976");
        assert_eq!(FrameRate { num: 30000, den: 1001 }.label(), "29.97");
        assert_eq!(FrameRate { num: 24000, den: 1001 }.nominal(), 24);
    }
}
