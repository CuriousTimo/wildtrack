//! The boot screen: what the touch screen shows from the moment its driver
//! is there until the recorder draws on it. A program of its own (`wildtrack
//! splash`), as the recorder starts late in the boot.

use super::gfx::{Canvas, Rect};
use super::{BG, H, INK, LINE, MID, W};

/// How far it is, 0 to 1, `secs` after the start, when the last start took
/// `expected`. If this one takes longer it slows down and never gets there.
fn progress(secs: f32, expected: f32) -> f32 {
    const DUE: f32 = 0.95;
    match secs / expected {
        t if t < 1.0 => DUE * t.max(0.0),
        t => DUE + (1.0 - DUE) * (1.0 - (1.0 - t).exp()),
    }
}

/// The name over a waveform that lights up from the left.
pub fn draw(c: &mut Canvas, done: f32) {
    const BARS: i32 = 60;
    const LEFT: i32 = 60;
    const MIDDLE: i32 = 200;
    c.clear(BG);
    c.text_mid(Rect::new(0, 70, W, 60), 46, true, INK, "Wildtrack");
    let lit = LEFT + ((W - 2 * LEFT) as f32 * done.clamp(0.0, 1.0)) as i32;
    for i in 0..BARS {
        let x = i as f32;
        // Words with pauses: any smooth shape that looks like speech.
        let level = (x * 0.31).sin().abs() * (0.55 + 0.45 * (x * 1.9).sin());
        let half = 3 + (level * 34.0) as i32;
        let at = LEFT + i * 6;
        c.fill(Rect::new(at, MIDDLE - half, 4, half * 2), if at < lit { INK } else { LINE });
    }
    c.fill(Rect::new(lit, MIDDLE - 42, 2, 84), INK);
    c.text_mid(Rect::new(0, H - 58, W, 26), 15, false, MID, "Starting");
}

#[cfg(target_os = "linux")]
pub fn run() -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    use super::device::{Owner, Screen};

    /// Without a recorder by then, something is wrong.
    const GIVE_UP: Duration = Duration::from_secs(90);
    const FRAME: Duration = Duration::from_millis(50);

    let began = Instant::now();
    let screen = loop {
        match Screen::open(Owner::BootScreen) {
            Ok(s) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            // The driver, or the right to use it, comes a moment later.
            Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => return Err(e),
            Err(e) if began.elapsed() >= GIVE_UP => return Err(e),
            Err(_) => std::thread::sleep(FRAME),
        }
    };
    let mut screen = screen;
    if (screen.w, screen.h) != (W, H) {
        return Err(std::io::Error::other(format!("{}x{} is not {W}x{H}", screen.w, screen.h)));
    }
    // How long this took the last time, next to the settings.
    let path = crate::settings::default_path().map(|p| p.with_file_name("boot-seconds"));
    let last = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| t.trim().parse::<f32>().ok());
    let expected = last.filter(|s| (1.0..=90.0).contains(s)).unwrap_or(6.0);
    let mut canvas = Canvas::new(W, H);
    let shown = Instant::now();
    loop {
        let secs = shown.elapsed().as_secs_f32();
        draw(&mut canvas, progress(secs, expected));
        let late = began.elapsed() >= GIVE_UP;
        if late {
            canvas.clear(BG);
            canvas.text_mid(Rect::new(0, 118, W, 40), 24, true, INK, "Wildtrack does not start");
            canvas.text_mid(Rect::new(0, 164, W, 30), 15, false, MID, "Switch the power off and on once.");
        }
        screen.show(&canvas.px, 0..0);
        if late {
            return Ok(());
        }
        screen.release();
        std::thread::sleep(FRAME);
        if !screen.regain() {
            // The recorder has taken over. Written only when it matters.
            if let Some(path) = path.filter(|_| last.is_none_or(|l| (l - secs).abs() > 0.5)) {
                let _ = std::fs::write(path, format!("{secs:.1}\n"));
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_only_goes_forward_and_never_arrives_early() {
        let mut before = -1.0;
        for tenth in 0..600 {
            let p = progress(tenth as f32 / 10.0, 5.0);
            assert!((0.0..=1.0).contains(&p) && p >= before, "{p} after {before}");
            before = p;
        }
        assert_eq!(progress(0.0, 5.0), 0.0);
        assert!((progress(5.0, 5.0) - 0.95).abs() < 1e-6);
        assert!(progress(10.0, 5.0) < 1.0);
    }
}
