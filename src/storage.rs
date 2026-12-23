//! Recording destinations: is the drive there, writable, and how full is it?
//!
//! Every destination has its own watcher thread. File system calls on a hung
//! or pulled card can block for a long time, and the thread that drains the
//! audio must never wait for them; it only reads the latest report.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate};

use crate::recorder::{self, TakeId};

const POLL_EVERY: Duration = Duration::from_secs(2);
/// A destination that has not answered for this long is not used.
const SILENT_AFTER: Duration = Duration::from_secs(10);

/// Below this much free space a destination counts as full: about a minute
/// of stereo audio, so a take does not start only to fail at once.
const MIN_FREE_BYTES: u64 = 16 * 1024 * 1024;
/// The largest file FAT32 can hold.
pub const FAT32_MAX_FILE: u64 = u32::MAX as u64;

/// Where Linux mounts removable drives.
#[cfg(unix)]
pub const MOUNT_ROOTS: [&str; 3] = ["/run/media", "/media", "/mnt"];

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub free_bytes: u64,
    /// The takes in the folder of this day.
    pub takes: (NaiveDate, Vec<TakeId>),
    /// The largest file the drive can hold, when that is a limit in
    /// practice (FAT32: 4 GiB).
    pub max_file_bytes: Option<u64>,
}

/// One destination, as last reported by its watcher.
pub struct Dest {
    pub dir: PathBuf,
    rx: mpsc::Receiver<Result<Report, String>>,
    /// The last answer; `Err` says why the destination cannot be used.
    last: Option<Result<Report, String>>,
    last_at: Instant,
    /// A take failed here. Until the watcher has written a test file, the
    /// destination is not offered again: a pulled or dead card can still
    /// look fine to every other check.
    suspect: Arc<AtomicBool>,
}

impl Dest {
    pub fn watch(dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let watched = dir.clone();
        let dest = Self::new(dir, rx);
        let suspect = dest.suspect.clone();
        // If this fails, the destination counts as silent and is not used.
        let _ = std::thread::Builder::new().name("storage".into()).spawn(move || {
            loop {
                let mut report = check(&watched, Local::now());
                if report.is_ok() && suspect.load(Ordering::Relaxed) {
                    match probe(&watched) {
                        Ok(()) => suspect.store(false, Ordering::Relaxed),
                        Err(e) => report = Err(format!("failed: {}", reason(&e))),
                    }
                }
                if tx.send(report).is_err() {
                    break;
                }
                std::thread::sleep(POLL_EVERY);
            }
        });
        dest
    }

    fn new(dir: PathBuf, rx: mpsc::Receiver<Result<Report, String>>) -> Self {
        Self { dir, rx, last: None, last_at: Instant::now(), suspect: Arc::default() }
    }

    /// A take failed on this destination: do not trust it until a test
    /// write has succeeded.
    pub fn distrust(&self) {
        self.suspect.store(true, Ordering::Relaxed);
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
            Some(Ok(_)) if self.suspect.load(Ordering::Relaxed) => Err("failed, testing"),
            Some(Ok(r)) => Ok(r),
        }
    }
}

/// Today's takes of `scene` on the drives and of this run.
fn numbers<'a>(
    dests: &'a [Dest],
    last: Option<&'a (NaiveDate, TakeId)>,
    today: NaiveDate,
    now: Instant,
    scene: Option<&'a str>,
) -> impl Iterator<Item = u32> + 'a {
    let on_drives = dests
        .iter()
        .filter_map(move |d| d.status(now).ok())
        .filter(move |r| r.takes.0 == today)
        .flat_map(|r| r.takes.1.iter());
    let this_run = last.filter(move |(day, _)| *day == today).map(|(_, id)| id);
    on_drives.chain(this_run).filter(move |(s, _)| s.as_deref() == scene).map(|&(_, n)| n)
}

/// The next take number of `scene`: past its takes on the drives and past
/// the last take of this run. Numbering restarts each day.
pub fn next_take(
    dests: &[Dest],
    last: Option<&(NaiveDate, TakeId)>,
    today: NaiveDate,
    now: Instant,
    scene: Option<&str>,
) -> u32 {
    numbers(dests, last, today, now, scene).max().map_or(1, |n| n + 1)
}

/// Whether take `take` of `scene` was recorded today, on a drive or in this run.
pub fn taken(
    dests: &[Dest],
    last: Option<&(NaiveDate, TakeId)>,
    today: NaiveDate,
    now: Instant,
    scene: Option<&str>,
    take: u32,
) -> bool {
    numbers(dests, last, today, now, scene).any(|n| n == take)
}

/// Checks a destination and creates its folder when the drive is there.
fn check(dir: &Path, at: DateTime<Local>) -> Result<Report, String> {
    ensure_mounted(dir)?;
    std::fs::create_dir_all(dir).map_err(|e| reason(&e))?;
    writable(dir)?;
    let free_bytes = fs4::available_space(dir).map_err(|e| reason(&e))?;
    if free_bytes < MIN_FREE_BYTES {
        return Err("full".into());
    }
    let fat32 = std::fs::read_to_string("/proc/self/mountinfo")
        .ok()
        .and_then(|mounts| fs_type(&mounts, &resolved(dir)))
        .is_some_and(|fs| fs == "vfat" || fs == "msdos");
    Ok(Report {
        free_bytes,
        takes: (at.date_naive(), recorder::takes_today(dir, at)),
        max_file_bytes: fat32.then_some(FAT32_MAX_FILE),
    })
}

/// Writes, syncs and removes a small file: the proof that the drive takes data.
fn probe(dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let path = dir.join(".wildtrack-test");
    let result = std::fs::File::create(&path).and_then(|mut f| {
        f.write_all(&[0u8; 4096])?;
        f.sync_all()
    });
    let _ = std::fs::remove_file(&path);
    result
}

/// `dir` with symlinks resolved, as far as it exists.
fn resolved(dir: &Path) -> PathBuf {
    let existing = dir.ancestors().find_map(|a| a.canonicalize().ok().map(|real| (a, real)));
    match existing {
        Some((a, real)) => real.join(dir.strip_prefix(a).unwrap_or(Path::new(""))),
        None => dir.to_path_buf(),
    }
}

/// The type of the file system `path` is on ("ext4", "vfat", "exfat", …),
/// from the text of Linux's `/proc/self/mountinfo`.
fn fs_type(mountinfo: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        // "36 35 98:0 /root /mount/point options … - type source options"
        let Some((before, after)) = line.split_once(" - ") else { continue };
        let (Some(point), Some(fs)) = (before.split(' ').nth(4), after.split(' ').next()) else { continue };
        // Spaces in mount points are written as \040.
        let point = point.replace("\\040", " ");
        let depth = Path::new(&point).components().count();
        // The deepest mount point wins; of equals, the later one covers the earlier.
        if path.starts_with(&point) && best.is_none_or(|(d, _)| depth >= d) {
            best = Some((depth, fs));
        }
    }
    best.map(|(_, fs)| fs.to_string())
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
///
/// Symlinks are followed first, so a link to `/media/…` from elsewhere is
/// checked as well.
pub fn ensure_mounted(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let dir = resolved(dir);
        for root in MOUNT_ROOTS.map(Path::new) {
            if dir.starts_with(root) {
                return if mounted_below(&dir, root) { Ok(()) } else { Err("not mounted".into()) };
            }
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

    fn report(day: NaiveDate, last: u32) -> Result<Report, String> {
        let takes = (1..=last).map(|n| (None, n)).chain([(Some("12A".to_string()), 3)]).collect();
        Ok(Report { free_bytes: 1_000, takes: (day, takes), max_file_bytes: None })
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
    fn a_destination_that_failed_must_prove_itself() {
        let (tx, rx) = mpsc::channel();
        let mut d = Dest::new("x".into(), rx);
        tx.send(report(Local::now().date_naive(), 1)).unwrap();
        d.poll(d.last_at);
        d.distrust();
        assert_eq!(d.status(d.last_at), Err("failed, testing"));
        // The watcher clears the flag after a test write.
        d.suspect.store(false, Ordering::Relaxed);
        assert!(d.status(d.last_at).is_ok());
    }

    #[test]
    fn test_write_leaves_nothing_behind() {
        let dir = temp_dir("probe");
        assert!(probe(&dir).is_err(), "no such folder");
        std::fs::create_dir_all(&dir).unwrap();
        probe(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_system_type_comes_from_the_deepest_mount() {
        let mounts = "\
22 1 179:2 / / rw,noatime - ext4 /dev/mmcblk0p2 rw
40 22 8:1 / /media/pi/SD\\040CARD rw,nosuid - vfat /dev/sda1 rw,fmask=0022
41 22 259:1 / /mnt/nvme rw - ext4 /dev/nvme0n1p1 rw
42 22 8:17 / /media/pi/big rw - exfat /dev/sdb1 rw
garbage line
";
        let fs = |p: &str| fs_type(mounts, Path::new(p));
        assert_eq!(fs("/media/pi/SD CARD/2026-12-23").as_deref(), Some("vfat"));
        assert_eq!(fs("/media/pi/big").as_deref(), Some("exfat"));
        assert_eq!(fs("/mnt/nvme/takes").as_deref(), Some("ext4"));
        assert_eq!(fs("/recordings").as_deref(), Some("ext4"));
        assert_eq!(fs_type("", Path::new("/recordings")), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_an_unmounted_drive_is_noticed_too() {
        let root = temp_dir("link");
        std::fs::create_dir_all(root.join("real/takes")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let real = root.join("real").canonicalize().unwrap();
        assert_eq!(resolved(&root.join("link/takes/new/folder")), real.join("takes/new/folder"));
        std::fs::remove_dir_all(&root).unwrap();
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
        let dests = [dest(report(today, 0)), dest(report(today, 9)), dest(Err("not mounted".into()))];
        assert_eq!(next_take(&dests, None, today, now, None), 10);
        assert_eq!(next_take(&dests, Some(&(today, (None, 12))), today, now, None), 13, "report not updated yet");
        assert_eq!(next_take(&dests, Some(&(yesterday, (None, 40))), today, now, None), 10);
        assert_eq!(next_take(&[dest(report(yesterday, 7))], Some(&(yesterday, (None, 7))), today, now, None), 1);
        // Each scene counts on its own.
        assert_eq!(next_take(&dests, None, today, now, Some("12A")), 4);
        assert_eq!(next_take(&dests, None, today, now, Some("12B")), 1);
        assert!(taken(&dests, None, today, now, Some("12A"), 3));
        assert!(!taken(&dests, None, today, now, Some("12A"), 2));
        assert!(taken(&dests, None, today, now, None, 9));
    }

    #[test]
    fn check_creates_the_folder_and_counts() {
        let dir = temp_dir("check");
        let at = Local::now();
        let r = check(&dir, at).unwrap();
        assert!(r.free_bytes > 0);
        assert_eq!(r.takes, (at.date_naive(), Vec::new()));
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
