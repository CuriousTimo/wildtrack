//! The takes on the recording drives, for the web GUI: listed, read and
//! deleted. Only `<rec_dir>/<YYYY-MM-DD>/<name>.wav` is ever touched, so a
//! request cannot reach anything else on the drive or the system.

use std::fs;
use std::path::{Path, PathBuf};

use bwavfile::WaveReader;
use chrono::NaiveDate;
use serde::Serialize;

use crate::recorder;

/// One take file.
#[derive(Debug, Serialize, PartialEq)]
pub struct TakeFile {
    /// Its folder: "2026-12-23".
    pub day: String,
    pub name: String,
    pub bytes: u64,
    /// Length in seconds; `None` while it is being written or unreadable.
    pub secs: Option<f64>,
    /// Time of day of the first sample, "10:07:12", from its stamp.
    pub start: Option<String>,
    pub scene: Option<String>,
    pub take: Option<u32>,
    /// The channel, for a mono file of a take with several.
    pub track: Option<u16>,
}

/// The takes on one destination, newest first, or why they cannot be read.
#[derive(Debug, Serialize)]
pub struct DestFiles {
    pub dir: String,
    pub files: Vec<TakeFile>,
    pub error: Option<String>,
}

/// The takes on each destination.
pub fn list(dirs: &[PathBuf]) -> Vec<DestFiles> {
    dirs.iter()
        .map(|dir| match takes(dir) {
            Ok(files) => DestFiles { dir: dir.display().to_string(), files, error: None },
            Err(e) => DestFiles { dir: dir.display().to_string(), files: Vec::new(), error: Some(e) },
        })
        .collect()
}

fn takes(dir: &Path) -> Result<Vec<TakeFile>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot be read ({})", e.kind()))?;
    let mut days: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| is_day(name) && dir.join(name).is_dir())
        .collect();
    days.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = Vec::new();
    for day in days {
        let Ok(entries) = fs::read_dir(dir.join(&day)) else { continue };
        let mut names: Vec<String> =
            entries.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|name| is_take_name(name)).collect();
        // Newest first, by the time in the name: scenes mixed as they were shot.
        // The files of one take stay in the order of their tracks.
        let key = |n: &String| recorder::parse_take_name(n).map(|t| (t.at, t.id)).unwrap_or_default();
        names.sort_unstable_by(|a, b| key(b).cmp(&key(a)).then_with(|| a.len().cmp(&b.len())).then_with(|| a.cmp(b)));
        for name in names {
            let path = dir.join(&day).join(&name);
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if !meta.is_file() {
                continue;
            }
            let (secs, start) = header(&path);
            let (scene, take, track) = match recorder::parse_take_name(&name) {
                Some(n) => (n.id.0, Some(n.id.1), n.track),
                None => (None, None, None),
            };
            out.push(TakeFile { day: day.clone(), name, bytes: meta.len(), secs, start, scene, take, track });
        }
    }
    Ok(out)
}

/// Length and start time, from the file's header.
fn header(path: &Path) -> (Option<f64>, Option<String>) {
    let Ok(mut r) = WaveReader::open(path) else { return (None, None) };
    let Ok(fmt) = r.format() else { return (None, None) };
    let rate = f64::from(fmt.sample_rate);
    if rate == 0.0 {
        return (None, None);
    }
    let secs = r.frame_length().ok().map(|n| n as f64 / rate);
    let start = r.broadcast_extension().ok().flatten().map(|b| {
        let s = (b.time_reference as f64 / rate) as u64 % 86_400;
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    });
    (secs, start)
}

fn is_day(name: &str) -> bool {
    name.len() == 10 && NaiveDate::parse_from_str(name, "%Y-%m-%d").is_ok()
}

/// A plain `.wav` name: no separators, nothing hidden.
fn is_take_name(name: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    name.len() <= 128 && name.ends_with(".wav") && !name.starts_with('.') && name.chars().all(ok)
}

/// The file `day/name` under `dir`, when it is a take that exists.
pub fn resolve(dir: &Path, day: &str, name: &str) -> Result<PathBuf, String> {
    if !is_day(day) || !is_take_name(name) {
        return Err("not a take".into());
    }
    let path = dir.join(day).join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(path),
        Ok(_) => Err("not a take".into()),
        Err(e) => Err(format!("{name}: {}", e.kind())),
    }
}

/// The takes of one day, oldest first, for a zip archive: named
/// `<day>/<name>` in it.
pub fn day_entries(dir: &Path, day: &str) -> Result<Vec<crate::zip::Entry>, String> {
    if !is_day(day) {
        return Err("not a day".into());
    }
    let mut entries: Vec<crate::zip::Entry> = takes(dir)?
        .into_iter()
        .filter(|f| f.day == day)
        .filter_map(|f| {
            let path = dir.join(day).join(&f.name);
            let meta = fs::symlink_metadata(&path).ok()?;
            Some(crate::zip::Entry {
                name: format!("{day}/{}", f.name),
                path,
                size: meta.len(),
                modified: meta.modified().ok(),
            })
        })
        .collect();
    if entries.is_empty() {
        return Err(format!("no takes on {day}"));
    }
    entries.reverse();
    Ok(entries)
}

/// Deletes a take; its day's folder too when that is left empty.
pub fn delete(dir: &Path, day: &str, name: &str) -> Result<(), String> {
    let path = resolve(dir, day, name)?;
    fs::remove_file(&path).map_err(|e| format!("{name}: {}", e.kind()))?;
    // Fails while other files are in it, which is what is wanted.
    let _ = fs::remove_dir(dir.join(day));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_reads_and_deletes_only_takes() {
        let dir = std::env::temp_dir().join(format!("wildtrack-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("2026-12-23")).unwrap();
        fs::create_dir_all(dir.join("2026-12-24")).unwrap();
        fs::create_dir_all(dir.join("other")).unwrap();
        fs::write(dir.join("2026-12-23/T001_20261223_100000.wav"), b"not a wav").unwrap();
        fs::write(dir.join("2026-12-24/12A_T002_20261224_100000.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-24/T003_20261224_090000.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-23/T002_20261223_110000_1.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-23/T002_20261223_110000_2.wav"), b"").unwrap();
        fs::write(dir.join("2026-12-24/notes.txt"), b"").unwrap();
        fs::write(dir.join("other/x.wav"), b"").unwrap();

        let listed = list(std::slice::from_ref(&dir));
        let names: Vec<&str> = listed[0].files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "12A_T002_20261224_100000.wav",
                "T003_20261224_090000.wav",
                "T002_20261223_110000_1.wav",
                "T002_20261223_110000_2.wav",
                "T001_20261223_100000.wav"
            ],
            "newest first, by the time it was shot"
        );
        assert_eq!((listed[0].files[0].scene.as_deref(), listed[0].files[0].take), (Some("12A"), Some(2)));
        assert_eq!((listed[0].files[3].take, listed[0].files[3].track), (Some(2), Some(2)));
        assert_eq!((listed[0].files[4].bytes, listed[0].files[4].secs), (9, None));

        let zipped = day_entries(&dir, "2026-12-24").unwrap();
        let names: Vec<&str> = zipped.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["2026-12-24/T003_20261224_090000.wav", "2026-12-24/12A_T002_20261224_100000.wav"],
            "oldest first"
        );
        assert!(day_entries(&dir, "2026-12-25").is_err() && day_entries(&dir, "..").is_err());

        for (day, name) in
            [("..", "x.wav"), ("other", "x.wav"), ("2026-12-24", "notes.txt"), ("2026-12-24", "../x.wav")]
        {
            assert!(resolve(&dir, day, name).is_err(), "{day}/{name}");
        }
        assert!(list(&[dir.join("missing")])[0].error.is_some());

        for name in ["T001_20261223_100000.wav", "T002_20261223_110000_1.wav", "T002_20261223_110000_2.wav"] {
            delete(&dir, "2026-12-23", name).unwrap();
        }
        assert!(!dir.join("2026-12-23").exists(), "an empty day goes too");
        delete(&dir, "2026-12-24", "12A_T002_20261224_100000.wav").unwrap();
        delete(&dir, "2026-12-24", "T003_20261224_090000.wav").unwrap();
        assert!(dir.join("2026-12-24/notes.txt").exists(), "other files stay");
        fs::remove_dir_all(&dir).unwrap();
    }
}
