//! LTC input: decodes SMPTE LTC from captured audio and ties every frame to
//! the sample counter of that stream.
//!
//! Decoding, lock/jump/loss tracking and the sample→timecode regression come
//! from `timecode-tools`. On top of that this module measures the real frame
//! rate from frame spacing, because the LTC bits alone cannot tell 23.976
//! from 24 or 29.97 non-drop from 30.
//!
//! Runs on a normal thread fed from the capture ring buffer, never inside the
//! audio callback (decoding allocates).

use timecode_tools::label::Label;
use timecode_tools::ltc::{PcmChunk, Samples};
use timecode_tools::receiver::{LtcReceiver, ReceiverEvent, ReceiverOptions, TimecodeReceiver};
use timecode_tools::timecode::{FrameRate as DecodedRate, Timecode as Decoded};

pub use timecode_tools::ltc::LtcError;

use crate::timecode::{FrameRate, Timecode};

/// The real rate is measured over segments of this length, and is the
/// median of the last few. Samples lost before the decoder (an xrun) make
/// one segment read fast; a median over several is not moved by that.
const RATE_SEGMENT_SECS: f64 = 0.5;
const RATE_SEGMENTS_NEEDED: usize = 3;
const RATE_SEGMENTS_KEPT: usize = 5;
/// Two jumps within this time mean the decoder is on the wrong rate.
const JUMP_CHAIN_SECS: u64 = 2;

/// One decoded LTC frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LtcFrame {
    pub timecode: Timecode,
    pub drop_frame: bool,
    /// Frame rate; refined from frame spacing once `rate_confirmed`.
    pub rate: FrameRate,
    pub rate_confirmed: bool,
    /// `rate` is a guess: LTC looks the same at 24 and 23.976 (and at 30 and
    /// 29.97), and this input has not been measured long enough yet.
    pub rate_assumed: bool,
    /// `rate` was measured before the last loss or jump and not again since.
    pub rate_remembered: bool,
    /// Zero-based per-channel sample index of the frame's final edge, i.e.
    /// where the next frame begins.
    pub end_sample: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LtcEvent {
    /// The signal became stable; the first frame follows as `Frame`.
    Locked,
    Frame(LtcFrame),
    /// The timecode jumped (e.g. the generator was re-jammed).
    Jump(LtcFrame),
    /// No usable LTC for the loss timeout.
    Lost,
}

pub struct LtcInput {
    rx: LtcReceiver,
    channel: u8,
    sample_rate: u32,
    channels: u16,
    samples_in: u64,
    /// `samples_in` when `rx` was built; its sample counter starts there.
    base: u64,
    meter: RateMeter,
    /// Last measured rate, kept across losses and jumps: the meter restarts
    /// there, but the generator's rate rarely changes.
    measured: Option<(DecodedRate, FrameRate)>,
    /// The last frame: (index, sample where the next one begins, rate).
    last: Option<(i64, u64, FrameRate)>,
    last_jump_at: Option<u64>,
}

impl LtcInput {
    /// `channel` is one-based within the interleaved stream.
    pub fn new(sample_rate: u32, channels: u16, channel: u8) -> Self {
        Self {
            rx: receiver(channel),
            channel,
            sample_rate,
            channels,
            samples_in: 0,
            base: 0,
            meter: RateMeter::default(),
            measured: None,
            last: None,
            last_jump_at: None,
        }
    }

    /// Carries the measured rate over from the input this one replaces
    /// (the stream was reopened; the generator is still the same).
    pub fn keep_rate_from(&mut self, old: &LtcInput) {
        self.measured = old.measured;
    }

    /// Starts over with a fresh decoder. The decoder only ever raises its
    /// frame rate, so after 25 fps it would read 24 fps as 25 with a jump
    /// every second.
    fn rebuild(&mut self) {
        self.rx = receiver(self.channel);
        self.base = self.samples_in;
        self.meter.reset();
        self.last = None;
        self.last_jump_at = None;
    }

    /// Feeds the next block of interleaved samples (-1..1).
    pub fn push(&mut self, interleaved: &[f32]) -> Result<Vec<LtcEvent>, LtcError> {
        let chunk = PcmChunk {
            samples: Samples::F32(interleaved),
            sample_rate: self.sample_rate,
            channels: self.channels,
            // Sample-derived time: the regression then maps samples directly.
            timestamp_ns: Some(self.sample_ns(self.samples_in)),
        };
        let events = self.rx.push(chunk)?;
        self.samples_in += (interleaved.len() / self.channels as usize) as u64;

        let mut out = Vec::with_capacity(events.len());
        let mut rebuild = false;
        for e in events {
            match e {
                ReceiverEvent::Lock(_) => out.push(LtcEvent::Locked),
                ReceiverEvent::Frame { timecode, previous } => {
                    if previous.is_none() {
                        self.meter.reset();
                    }
                    if let Some(f) = self.frame(&timecode) {
                        out.push(LtcEvent::Frame(f));
                    }
                }
                ReceiverEvent::Jump(timecode) => {
                    self.meter.reset();
                    if let Some(f) = self.frame(&timecode) {
                        out.push(LtcEvent::Jump(f));
                    }
                    let chain = u64::from(self.sample_rate) * JUMP_CHAIN_SECS;
                    if self.last_jump_at.is_some_and(|at| self.samples_in - at < chain) {
                        out.push(LtcEvent::Lost);
                        rebuild = true;
                    }
                    self.last_jump_at = Some(self.samples_in);
                }
                ReceiverEvent::Lost => {
                    out.push(LtcEvent::Lost);
                    rebuild = true;
                }
            }
        }
        if rebuild {
            self.rebuild();
        }
        Ok(out)
    }

    /// Feeds silence for samples that were lost before they got here, so
    /// the positions of everything after it stay right.
    pub fn skip(&mut self, samples: u64) -> Result<Vec<LtcEvent>, LtcError> {
        let ch = usize::from(self.channels);
        let zeros = [0.0f32; 4096];
        let piece = zeros.len() / ch * ch;
        let mut left = samples as usize / ch * ch;
        let mut out = Vec::new();
        while left > 0 && piece > 0 {
            let n = left.min(piece);
            out.extend(self.push(&zeros[..n])?);
            left -= n;
        }
        Ok(out)
    }

    pub fn locked(&self) -> bool {
        self.rx.locked()
    }

    /// Samples per channel fed so far: the current position of the stream.
    #[cfg(test)]
    pub fn samples_decoded(&self) -> u64 {
        self.samples_in
    }

    /// Recent peak level of the LTC channel in dBFS.
    #[allow(dead_code)] // for the live TUI (D6)
    pub fn level_dbfs(&self) -> f32 {
        let peak = self.rx.level().max(1e-6);
        (20.0 * peak.log10()) as f32
    }

    /// The position now, after the last sample fed, as fractional frames
    /// since midnight. Normally from the fit over the last seconds. Right
    /// after a lock or a jump the fit is missing or still mixes old and new
    /// frames; then the last frame itself gives the position.
    pub fn position(&self) -> Option<f64> {
        let fit = self.frames_at_sample(self.samples_in);
        let direct = self.last.and_then(|(index, next_frame_at, rate)| {
            let since = self.samples_in.saturating_sub(next_frame_at) as f64 / f64::from(self.sample_rate);
            // Only while frames keep coming.
            (since * rate.fps() < 2.0).then(|| (index + 1) as f64 + since * rate.fps())
        });
        match (fit, direct) {
            (Some(fit), Some(direct)) if (fit - direct).abs() <= 0.5 => Some(fit),
            (_, Some(direct)) => Some(direct),
            (fit, None) => fit,
        }
    }

    /// Timecode position at a sample of this stream, as fractional frames
    /// since midnight.
    pub fn frames_at_sample(&self, sample: u64) -> Option<f64> {
        self.rx.frames_at(self.sample_ns(sample))
    }

    fn sample_ns(&self, sample: u64) -> u64 {
        (u128::from(sample) * 1_000_000_000 / u128::from(self.sample_rate)) as u64
    }

    fn frame(&mut self, tc: &Decoded) -> Option<LtcFrame> {
        let decoded = tc.frame_rate?;
        let end_sample = (self.base + tc.sample_index?).saturating_sub(1);
        let index = tc.frame_index()?;
        self.meter.observe(end_sample, index, self.sample_rate);
        let real = self.meter.fps();
        if real.is_some() {
            self.measured = Some((decoded, refine(decoded, real)));
        }
        let known = self.measured.filter(|(d, _)| *d == decoded).map(|(_, rate)| rate);
        let ambiguous = matches!(decoded, DecodedRate::Fps24 | DecodedRate::Fps30);
        let rate = known.unwrap_or_else(|| refine(decoded, None));
        self.last = Some((index, end_sample, rate));
        Some(LtcFrame {
            timecode: to_timecode(tc.label),
            drop_frame: tc.label.drop_frame,
            rate,
            rate_confirmed: real.is_some(),
            rate_assumed: ambiguous && known.is_none(),
            rate_remembered: ambiguous && known.is_some() && real.is_none(),
            end_sample,
        })
    }
}

fn receiver(channel: u8) -> LtcReceiver {
    LtcReceiver::new(ReceiverOptions { channel: Some(channel), ..Default::default() })
}

/// Brings a freewheeled position past midnight back into the day.
pub fn wrap_day(frames: f64, rate: FrameRate, drop_frame: bool) -> f64 {
    frames.rem_euclid(timecode_tools::label::frames_per_day(rate.nominal(), drop_frame) as f64)
}

/// Label for a position in frames since midnight (fractional part dropped),
/// honouring drop-frame numbering.
pub fn timecode_at(frames: f64, rate: FrameRate, drop_frame: bool) -> Timecode {
    let fps = rate.nominal();
    let day = timecode_tools::label::frames_per_day(fps, drop_frame);
    let index = (frames.floor() as i64).rem_euclid(day);
    to_timecode(Label::from_index(index, fps, drop_frame))
}

fn to_timecode(l: Label) -> Timecode {
    Timecode { h: l.hours, m: l.minutes, s: l.seconds, f: l.frames }
}

/// Picks the real rate behind a decoded nominal rate using measured fps.
fn refine(decoded: DecodedRate, real: Option<f64>) -> FrameRate {
    const NTSC_24: FrameRate = FrameRate { num: 24_000, den: 1001 };
    const NTSC_30: FrameRate = FrameRate { num: 30_000, den: 1001 };
    match (decoded, real) {
        (DecodedRate::Fps25, _) => FrameRate::FPS_25,
        (DecodedRate::Fps2997Drop, _) => NTSC_30,
        (DecodedRate::Fps24, Some(fps)) if fps < 23.988 => NTSC_24,
        (DecodedRate::Fps24, _) => FrameRate { num: 24, den: 1 },
        (DecodedRate::Fps30, Some(fps)) if fps < 29.985 => NTSC_30,
        (DecodedRate::Fps30, _) => FrameRate { num: 30, den: 1 },
    }
}

/// Measures the real frame rate of a continuous run, segment by segment.
#[derive(Default)]
struct RateMeter {
    /// Start of the current segment: (sample, frame index).
    start: Option<(u64, i64)>,
    last: Option<(u64, i64)>,
    /// Rates of the last finished segments.
    recent: std::collections::VecDeque<f64>,
}

impl RateMeter {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn observe(&mut self, sample: u64, index: i64, sample_rate: u32) {
        // Midnight wrap or reordering restarts the measurement.
        if self.last.is_some_and(|(s, i)| sample <= s || index <= i) {
            self.reset();
        }
        self.last = Some((sample, index));
        let (s0, i0) = *self.start.get_or_insert((sample, index));
        let span = sample - s0;
        if span as f64 >= RATE_SEGMENT_SECS * f64::from(sample_rate) {
            self.recent.push_back((index - i0) as f64 * f64::from(sample_rate) / span as f64);
            if self.recent.len() > RATE_SEGMENTS_KEPT {
                self.recent.pop_front();
            }
            self.start = Some((sample, index));
        }
    }

    /// The median of the recent segments, once there are enough.
    fn fps(&self) -> Option<f64> {
        if self.recent.len() < RATE_SEGMENTS_NEEDED {
            return None;
        }
        let mut sorted: Vec<f64> = self.recent.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let mid = sorted.len() / 2;
        Some(if sorted.len() % 2 == 1 { sorted[mid] } else { (sorted[mid - 1] + sorted[mid]) / 2.0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timecode_tools::synth::{SynthConfig, generate};

    const SR: u32 = 48_000;

    fn synth(rate: f64, nominal: u32, drop: bool, frames: usize) -> SynthConfig {
        SynthConfig {
            sample_rate: SR,
            rate,
            nominal_fps: nominal,
            drop_frame: drop,
            // 10:07:12:00 at the nominal rate.
            start_index: (10 * 3600 + 7 * 60 + 12) * i64::from(nominal),
            frame_count: frames,
            ..Default::default()
        }
    }

    fn to_f32(pcm: &[i16]) -> Vec<f32> {
        pcm.iter().map(|&s| s as f32 / 32768.0).collect()
    }

    /// Feeds mono audio in capture-sized blocks; returns all events.
    fn decode(pcm: &[f32], block: usize) -> (LtcInput, Vec<LtcEvent>) {
        let mut input = LtcInput::new(SR, 1, 1);
        let mut events = Vec::new();
        for chunk in pcm.chunks(block) {
            events.extend(input.push(chunk).unwrap());
        }
        (input, events)
    }

    fn frames(events: &[LtcEvent]) -> Vec<LtcFrame> {
        events
            .iter()
            .filter_map(|e| match e {
                LtcEvent::Frame(f) => Some(*f),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn measured_rate_survives_a_relock() {
        let pcm = to_f32(&generate(synth(24_000.0 / 1001.0, 24, false, 96)).pcm);
        let mut input = LtcInput::new(SR, 1, 1);
        let mut run = |pcm: &[f32]| pcm.chunks(256).flat_map(|c| input.push(c).unwrap()).collect::<Vec<_>>();
        let first = frames(&run(&pcm));
        assert!(first[0].rate_assumed, "24 or 23.976 is unknown at first");
        run(&vec![0.0; SR as usize * 2]);
        let again = frames(&run(&pcm));
        assert!(!again[0].rate_confirmed && !again[0].rate_assumed);
        assert_eq!(again[0].rate, FrameRate { num: 24_000, den: 1001 });
    }

    #[test]
    fn lost_samples_do_not_flip_the_rate() {
        // 23.976 with 20 ms of audio missing after 1 s and again after 5 s,
        // as after an xrun: less than half a frame, so no jump is seen.
        let mut pcm = to_f32(&generate(synth(24_000.0 / 1001.0, 24, false, 240)).pcm);
        pcm.drain(SR as usize * 5..SR as usize * 5 + 960);
        pcm.drain(SR as usize..SR as usize + 960);
        let (_, events) = decode(&pcm, 256);
        let confirmed: Vec<_> = frames(&events).into_iter().filter(|f| f.rate_confirmed).collect();
        assert!(confirmed.len() > 150, "{} confirmed frames", confirmed.len());
        assert!(confirmed.iter().all(|f| f.rate.label() == "23.976"));
        assert!(!events.iter().any(|e| matches!(e, LtcEvent::Jump(_) | LtcEvent::Lost)));
    }

    #[test]
    fn follows_a_generator_that_lowers_its_rate() {
        // 25 fps, a pause, then 24 fps: the decoder alone would stay on 25.
        let mut pcm = to_f32(&generate(synth(25.0, 25, false, 100)).pcm);
        pcm.extend(vec![0.0; SR as usize]);
        pcm.extend(to_f32(&generate(synth(24.0, 24, false, 120)).pcm));
        let (input, events) = decode(&pcm, 256);
        let f = *frames(&events).last().unwrap();
        assert_eq!(f.rate.label(), "24");
        assert!(f.rate_confirmed && input.locked());
        let jumps = events.iter().filter(|e| matches!(e, LtcEvent::Jump(_))).count();
        assert_eq!(jumps, 0, "no jump every second");
    }

    #[test]
    fn position_is_right_straight_after_a_small_jump() {
        // A +3 frame jump leaves the fit without an answer for seconds.
        let at = (10 * 3600 + 7 * 60 + 12) * 25 + 53;
        let cfg = SynthConfig { relocates: vec![(50, at)], ..synth(25.0, 25, false, 62) };
        let (input, events) = decode(&to_f32(&generate(cfg).pcm), 256);
        let f = *frames(&events).last().unwrap();
        let expected = (f.timecode.to_frames(25) + 1) as f64
            + (input.samples_decoded() - f.end_sample) as f64 * 25.0 / f64::from(SR);
        let position = input.position().expect("no position");
        assert!((position - expected).abs() < 0.05, "{position} vs {expected}");
    }

    fn last_rate(rate: f64, nominal: u32, drop: bool) -> LtcFrame {
        // 4 s of signal: enough to confirm the rate.
        let n = (rate * 4.0) as usize;
        let pcm = to_f32(&generate(synth(rate, nominal, drop, n)).pcm);
        let (_, events) = decode(&pcm, 256);
        *frames(&events).last().expect("no frames decoded")
    }

    #[test]
    fn decodes_25fps_with_sample_positions() {
        let pcm = to_f32(&generate(synth(25.0, 25, false, 100)).pcm);
        let (input, events) = decode(&pcm, 256);
        assert_eq!(events.first(), Some(&LtcEvent::Locked));
        let f = frames(&events);
        assert!(f.len() > 90, "only {} frames", f.len());
        assert!(input.locked());
        // Consecutive labels, one frame (1920 samples) apart.
        for w in f.windows(2) {
            assert_eq!(w[1].timecode.to_frames(25), w[0].timecode.to_frames(25) + 1);
            let gap = w[1].end_sample - w[0].end_sample;
            assert!((1919..=1921).contains(&gap), "gap {gap}");
        }
        assert_eq!(f[0].timecode.to_string()[..8], *"10:07:12");
        assert_eq!(f.last().unwrap().rate, FrameRate::FPS_25);
    }

    #[test]
    fn tells_23976_from_24() {
        let f = last_rate(24_000.0 / 1001.0, 24, false);
        assert!(f.rate_confirmed);
        assert_eq!(f.rate.label(), "23.976");
        let f = last_rate(24.0, 24, false);
        assert_eq!(f.rate.label(), "24");
    }

    #[test]
    fn tells_2997_from_30() {
        let f = last_rate(30_000.0 / 1001.0, 30, true);
        assert!(f.drop_frame);
        assert_eq!(f.rate.label(), "29.97");
        let f = last_rate(30_000.0 / 1001.0, 30, false);
        assert!(!f.drop_frame);
        assert_eq!(f.rate.label(), "29.97");
        let f = last_rate(30.0, 30, false);
        assert_eq!(f.rate.label(), "30");
    }

    #[test]
    fn rate_is_unconfirmed_at_first() {
        let pcm = to_f32(&generate(synth(25.0, 25, false, 20)).pcm);
        let (_, events) = decode(&pcm, 256);
        assert!(frames(&events).iter().all(|f| !f.rate_confirmed));
    }

    #[test]
    fn decodes_mic_level_with_noise() {
        // About -30 dBFS with 20 dB SNR, like the TC-1 A-OUT on a mic input.
        let cfg = SynthConfig { amplitude: 1000.0, snr_db: Some(20.0), ..synth(25.0, 25, false, 100) };
        let (input, events) = decode(&to_f32(&generate(cfg).pcm), 512);
        assert!(frames(&events).len() > 90);
        let level = input.level_dbfs();
        assert!((-34.0..-26.0).contains(&level), "level {level}");
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)] // a list of dropout ranges
    fn reports_loss_and_relock() {
        // 2 s LTC, 1 s silence, 2 s LTC.
        let cfg = SynthConfig { dropouts: vec![50..75], ..synth(25.0, 25, false, 125) };
        let (_, events) = decode(&to_f32(&generate(cfg).pcm), 480);
        let kinds: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                LtcEvent::Locked => Some("lock"),
                LtcEvent::Lost => Some("lost"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["lock", "lost", "lock"]);
    }

    #[test]
    fn reports_jump() {
        let cfg = SynthConfig { relocates: vec![(60, 20 * 3600 * 25)], ..synth(25.0, 25, false, 120) };
        let (_, events) = decode(&to_f32(&generate(cfg).pcm), 480);
        let jump = events.iter().find_map(|e| match e {
            LtcEvent::Jump(f) => Some(*f),
            _ => None,
        });
        assert_eq!(jump.expect("no jump").timecode.h, 20);
    }

    #[test]
    fn decodes_ltc_on_second_channel() {
        let mono = to_f32(&generate(synth(25.0, 25, false, 60)).pcm);
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [0.0, s]).collect();
        let mut input = LtcInput::new(SR, 2, 2);
        let mut events = Vec::new();
        for chunk in stereo.chunks(512) {
            events.extend(input.push(chunk).unwrap());
        }
        assert!(frames(&events).len() > 50);
    }

    #[test]
    fn stamps_a_sample_with_its_timecode() {
        let pcm = to_f32(&generate(synth(25.0, 25, false, 100)).pcm);
        let (input, events) = decode(&pcm, 256);
        let f = *frames(&events).last().unwrap();
        // The frame's final edge is where the next frame begins.
        let at = input.frames_at_sample(f.end_sample).expect("no fit");
        let expected = (f.timecode.to_frames(25) + 1) as f64;
        assert!((at - expected).abs() < 0.01, "{at} vs {expected}");
        // bext time_reference: samples since midnight. Edges are found on
        // whole samples, so allow a couple of samples (~40 us).
        let samples_since_midnight = (at * f64::from(SR) / 25.0).round() as i64;
        let exact = ((f.timecode.to_frames(25) + 1) * 1920) as i64;
        assert!((samples_since_midnight - exact).abs() <= 2, "{samples_since_midnight} vs {exact}");
    }
}
