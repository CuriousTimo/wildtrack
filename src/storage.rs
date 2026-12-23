//! Recording destinations: is the drive there, writable, and how full is it?
//!
//! Every destination has its own watcher thread. File system calls on a hung
//! or pulled card can block for a long time, and the thread that drains the
//! audio must never wait for them; it only reads the latest report.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate};

use crate::recorder;

const POLL_EVERY: Duration = Duration::from_secs(2);
/// A destination that has not answered for this long is not used.
const SILENT_AFTER: Duration = Duration::from_secs(10);

/// Where Linux mounts removable drives.
#[cfg(unix)]
const MOUNT_ROOTS: [&str; 3] = ["/run/media", "/media", "/mnt"];

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub free_bytes: u64,
    /// Next free take number in the folder of this day.
    pub next_take: (NaiveDate, u32),
}

/// One destination, as last reported by its watcher.
pub struct Dest {
    pub dir: PathBuf,
    rx: mpsc::Receiver<Result<Report, String>>,
    /// The last answer; `Err` says why the destination cannot be used.
    last: Option<Result<Report, String>>,
    last_at: Instant,
}

impl Dest {
    pub fn watch(dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let watched = dir.clone();
        // If this fails, the destination counts as silent and is not used.
        let _ = std::thread::Builder::new().name("storage".into()).spawn(move || {
            while tx.send(check(&watched, Local::now())).is_ok() {
                std::thread::sleep(POLL_EVERY);
            }
        });
        Self::new(dir, rx)
    }

    fn new(dir: PathBuf, rx: mpsc::Receiver<Result<Report, String>>) -> Self {
        Self { dir, rx, last: None, last_at: Instant::now() }
    }

    /// Takes in new reports.
    pub fn poll(&mut self, now: Instant) {
        while let Ok(report) = self.rx.try_recv() {
            self.last = Some(report);
            self.last_at = now;
        }
    }

    /// Waits for the first report, so a take right after the start already
    /// knows the take numbers on the drive.
    pub fn wait_first(&mut self, deadline: Instant) {
        if let Ok(report) = self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            self.last = Some(report);
            self.last_at = Instant::now();
        }
    }

    /// The latest report, or why the destination cannot be used now.
    pub fn status(&self, now: Instant) -> Result<&Report, &str> {
        if now.saturating_duration_since(self.last_at) >= SILENT_AFTER {
            return Err("not responding");
        }
        match &self.last {
            None => Err("checking"),
            Some(Err(e)) => Err(e),
            Some(Ok(r)) => Ok(r),
        }
    }
}

/// The next take number: past everything on the drives and past the last
/// take of this run. Numbering restarts each day.
pub fn next_take(dests: &[Dest], last: Option<(NaiveDate, u32)>, today: NaiveDate, now: Instant) -> u32 {
    let on_drives = dests.iter().filter_map(|d| d.status(now).ok()).map(|r| r.next_take);
    let after_last = last.map(|(day, n)| (day, n + 1));
    on_drives.chain(after_last).filter(|(day, _)| *day == today).map(|(_, n)| n).max().unwrap_or(1)
}

/// Checks a destination and creates its folder when the drive is there.
fn check(dir: &Path, at: DateTime<Local>) -> Result<Report, String> {
    ensure_mounted(dir)?;
    std::fs::create_dir_all(dir).map_err(|e| reason(&e))?;
    writable(dir)?;
    let free_bytes = fs4::available_space(dir).map_err(|e| reason(&e))?;
    Ok(Report { free_bytes, next_take: (at.date_naive(), recorder::next_take(dir, at)) })
}

fn reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "no permission".into(),
        std::io::ErrorKind::ReadOnlyFilesystem => "read-only".into(),
        _ => e.to_string(),
    }
}

/// Also catches a card the kernel switched to read-only after an error.
#[cfg(unix)]
fn writable(dir: &Path) -> Result<(), String> {
    use rustix::fs::{Access, access};
    access(dir, Access::WRITE_OK | Access::EXEC_OK).map_err(|e| reason(&e.into()))
}

#[cfg(not(unix))]
fn writable(_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// An error when `dir` is meant for a removable drive (`/media/…`, `/mnt/…`)
/// that is not mounted. Its mount point is then an ordinary folder on the
/// system disk, and recording there would go unnoticed.
pub fn ensure_mounted(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    for root in MOUNT_ROOTS.map(Path::new) {
        if dir.starts_with(root) {
            return if mounted_below(dir, root) { Ok(()) } else { Err("not mounted".into()) };
        }
    }
    let _ = dir;
    Ok(())
}

/// Whether a file system is mounted at `root` or between `root` and `dir`.
#[cfg(unix)]
fn mounted_below(dir: &Path, root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    let outside = root.parent().and_then(device);
    let nearest = dir.ancestors().take_while(|p| p.starts_with(root)).find_map(device);
    nearest.is_some() && nearest != outside
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wildtrack-storage-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn report(day: NaiveDate, next: u32) -> Result<Report, String> {
        Ok(Report { free_bytes: 1_000, next_take: (day, next) })
    }

    #[test]
    fn silent_or_failed_destinations_are_not_usable() {
        let (tx, rx) = mpsc::channel();
        let mut d = Dest::new("x".into(), rx);
        let (t0, day) = (d.last_at, Local::now().date_naive());
        assert_eq!(d.status(t0), Err("checking"));
        assert_eq!(d.status(t0 + SILENT_AFTER), Err("not responding"), "hung from the start");
        tx.send(report(day, 1)).unwrap();
        d.poll(t0);
        assert!(d.status(t0).is_ok());
        assert_eq!(d.status(t0 + SILENT_AFTER), Err("not responding"));
        tx.send(Err("not mounted".into())).unwrap();
        d.poll(t0);
        assert_eq!(d.status(t0), Err("not mounted"));
    }

    #[test]
    fn take_numbers_agree_across_destinations() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let yesterday = today.pred_opt().unwrap();
        let dest = |r| {
            let (tx, rx) = mpsc::channel();
            tx.send(r).unwrap();
            let mut d = Dest::new("x".into(), rx);
            d.poll(Instant::now());
            d
        };
        let now = Instant::now();
        let dests = [dest(report(today, 1)), dest(report(today, 10)), dest(Err("not mounted".into()))];
        assert_eq!(next_take(&dests, None, today, now), 10);
        assert_eq!(next_take(&dests, Some((today, 12)), today, now), 13, "report not updated yet");
        assert_eq!(next_take(&dests, Some((yesterday, 40)), today, now), 10);
        assert_eq!(next_take(&[dest(report(yesterday, 8))], Some((yesterday, 7)), today, now), 1);
    }

    #[test]
    fn check_creates_the_folder_and_counts() {
        let dir = temp_dir("check");
        let at = Local::now();
        let r = check(&dir, at).unwrap();
        assert!(r.free_bytes > 0);
        assert_eq!(r.next_take, (at.date_naive(), 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_only_folders_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("readonly");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root may write anywhere, so only check when running as a user.
        if std::fs::write(dir.join("probe"), b"").is_err() {
            assert_eq!(check(&dir, Local::now()), Err("no permission".into()));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unmounted_drive_is_noticed() {
        // An ordinary folder is on the same device as its parent.
        let root = temp_dir("mnt");
        std::fs::create_dir_all(root.join("sd")).unwrap();
        assert!(!mounted_below(&root.join("sd"), &root));
        assert!(!mounted_below(&root.join("sd/not/there"), &root));
        assert!(!mounted_below(&root.join("sd"), Path::new("/no/such/root")));
        std::fs::remove_dir_all(&root).unwrap();
        // /dev is a file system of its own on Linux and macOS.
        assert!(mounted_below(Path::new("/dev"), Path::new("/dev")));
        assert_eq!(ensure_mounted(Path::new("/recordings")), Ok(()));
    }
}
