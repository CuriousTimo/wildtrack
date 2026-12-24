//! The hardware side of the touch screen on Linux: the framebuffer of the
//! `fb_ili9486` driver and the `ADS7846` touch controller's input device.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::Raw;
use super::gfx::Color;

const FB_DRIVER: &str = "fb_ili9486";
const TOUCH_NAME: &str = "ADS7846";

/// The `name` of every device in a sysfs class folder, to find ours by: the
/// numbers change when HDMI or a USB device is there too.
fn find(class: &str, prefix: &str, name_file: &str, wanted: &str) -> Option<String> {
    fs::read_dir(class).ok()?.flatten().find_map(|e| {
        let dev = e.file_name().into_string().ok().filter(|n| n.starts_with(prefix))?;
        fs::read_to_string(e.path().join(name_file)).ok()?.contains(wanted).then_some(dev)
    })
}

pub struct Screen {
    pub w: i32,
    pub h: i32,
    /// Bytes per row in the framebuffer.
    stride: usize,
    map: *mut u8,
    len: usize,
    /// Kept open: it holds the lock that says whose the screen is.
    file: File,
    /// What the framebuffer holds, so only changed rows are written: the
    /// driver sends those over SPI, and a whole screen takes 0.15 s.
    shown: Vec<u16>,
}

/// Who draws. The boot screen makes way for the recorder: it has the lock
/// only while it draws, the recorder for as long as it runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Recorder,
    BootScreen,
}

/// The recorder waits this long for the boot screen's last picture, and then
/// draws anyway.
const LOCK_WITHIN: Duration = Duration::from_millis(500);

fn lock(file: &File) -> bool {
    // SAFETY: a plain call on a descriptor that is open.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

impl Screen {
    /// Opens and clears the screen. For the boot screen `WouldBlock` means
    /// that the recorder has it.
    pub fn open(owner: Owner) -> io::Result<Self> {
        let class = "/sys/class/graphics";
        let dev = find(class, "fb", "name", FB_DRIVER).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no 3.5\" SPI screen (see scripts/pi-display.sh)")
        })?;
        let read = |what: &str| fs::read_to_string(format!("{class}/{dev}/{what}"));
        let bad = |what: &str| io::Error::other(format!("{dev}: unexpected {what}"));
        let size = read("virtual_size")?;
        let (w, h) = size.trim().split_once(',').ok_or_else(|| bad("size"))?;
        let (w, h): (i32, i32) = (w.parse().map_err(|_| bad("size"))?, h.parse().map_err(|_| bad("size"))?);
        let stride: usize = read("stride")?.trim().parse().map_err(|_| bad("stride"))?;
        if read("bits_per_pixel")?.trim() != "16" || w <= 0 || h <= 0 || stride < w as usize * 2 {
            return Err(bad("format"));
        }
        let file = OpenOptions::new().read(true).write(true).open(format!("/dev/{dev}"))?;
        let since = Instant::now();
        while !lock(&file) {
            if owner == Owner::BootScreen {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if since.elapsed() >= LOCK_WITHIN {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let len = stride * h as usize;
        // SAFETY: a fresh shared mapping of the framebuffer; the result is
        // checked, and unmapped once, in `drop`.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mut screen = Self { w, h, stride, map: map.cast(), len, file, shown: vec![0; (w * h) as usize] };
        // Start from a known picture.
        for y in 0..h as usize {
            screen.write_row(y);
        }
        Ok(screen)
    }

    /// Between two pictures of the boot screen: lets the recorder take over.
    pub fn release(&self) {
        // SAFETY: a plain call on a descriptor that is open.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }

    /// Takes the screen again; `false` when the recorder has it now.
    pub fn regain(&self) -> bool {
        lock(&self.file)
    }

    fn write_row(&mut self, y: usize) {
        let w = self.w as usize;
        let row = &self.shown[y * w..(y + 1) * w];
        // SAFETY: row `y` < h of the mapping, which is `stride * h` long,
        // and `stride` holds at least `w` pixels of two bytes.
        unsafe { std::ptr::copy_nonoverlapping(row.as_ptr().cast::<u8>(), self.map.add(y * self.stride), w * 2) };
    }

    /// Shows the picture: `w * h` pixels. Rows in `later` stay as they are
    /// until a picture that does not hold them back.
    pub fn show(&mut self, px: &[Color], later: Range<usize>) {
        let w = self.w as usize;
        for (y, row) in px.chunks_exact(w).enumerate().take(self.h as usize) {
            if later.contains(&y) {
                continue;
            }
            let mut changed = false;
            for (old, &c) in self.shown[y * w..].iter_mut().zip(row) {
                let new = (c >> 8 & 0xf800 | c >> 5 & 0x07e0 | c >> 3 & 0x001f) as u16;
                changed |= *old != new;
                *old = new;
            }
            if changed {
                self.write_row(y);
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `open`, not used after this.
        unsafe { libc::munmap(self.map.cast(), self.len) };
    }
}

pub struct Touch {
    file: File,
    now: Raw,
}

impl Touch {
    pub fn open() -> io::Result<Self> {
        let dev = find("/sys/class/input", "event", "device/name", TOUCH_NAME)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no touch controller"))?;
        let path = PathBuf::from("/dev/input").join(dev);
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
        Ok(Self { file, now: Raw::default() })
    }

    /// Waits up to `wait` and returns every state reported meanwhile.
    pub fn read(&mut self, wait: Duration) -> io::Result<Vec<Raw>> {
        const SIZE: usize = std::mem::size_of::<libc::input_event>();
        const FIELDS: usize = std::mem::offset_of!(libc::input_event, type_);
        let mut poll = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd, for the length of the call.
        unsafe { libc::poll(&mut poll, 1, wait.as_millis() as i32) };
        let mut out = Vec::new();
        let mut buf = [0u8; SIZE * 64];
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) => return Ok(out),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(out),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for event in buf[..n].as_chunks::<SIZE>().0 {
                let f = &event[FIELDS..];
                let kind = u16::from_ne_bytes([f[0], f[1]]);
                let code = u16::from_ne_bytes([f[2], f[3]]);
                let value = i32::from_ne_bytes([f[4], f[5], f[6], f[7]]);
                match (kind, code) {
                    (3, 0) => self.now.x = value,             // EV_ABS, ABS_X
                    (3, 1) => self.now.y = value,             // EV_ABS, ABS_Y
                    (1, 0x14a) => self.now.down = value != 0, // EV_KEY, BTN_TOUCH
                    (0, 0) => out.push(self.now),             // EV_SYN
                    _ => {}
                }
            }
        }
    }
}
