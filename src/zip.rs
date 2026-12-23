//! A zip archive of whole files, written as it goes out: the files are
//! stored, not compressed (audio hardly shrinks, and the recorder's CPU is
//! for recording), so the archive's length is known before the first byte.
//! ZIP64 only where a file or the archive passes 4 GiB.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local, Timelike};

/// One file in the archive.
pub struct Entry {
    /// Its name in the archive, e.g. `2026-12-23/T001_….wav`; ASCII.
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Sizes and offsets from here on need ZIP64.
const LIMIT: u64 = 0xFFFF_FFFF;
const LOCAL: usize = 30;
const CENTRAL: usize = 46;
const END: usize = 22;
const END64: usize = 56 + 20;
/// Local header's ZIP64 field: sizes, both zero (they follow the data).
const LOCAL_EXTRA64: usize = 20;
/// Central header's ZIP64 field: both sizes and the offset.
const CENTRAL_EXTRA64: usize = 28;

struct Layout {
    zip64: Vec<bool>,
    offsets: Vec<u64>,
    central_at: u64,
    central_len: u64,
    end64: bool,
    total: u64,
}

fn layout(entries: &[Entry], limit: u64) -> Layout {
    let (mut zip64, mut offsets, mut at) = (Vec::new(), Vec::new(), 0u64);
    for e in entries {
        let big = e.size >= limit || at >= limit;
        offsets.push(at);
        zip64.push(big);
        let extra = if big { LOCAL_EXTRA64 } else { 0 };
        let descriptor = if big { 24 } else { 16 };
        at += (LOCAL + e.name.len() + extra) as u64 + e.size + descriptor;
    }
    let central_at = at;
    let central_len: u64 = entries
        .iter()
        .zip(&zip64)
        .map(|(e, &big)| (CENTRAL + e.name.len() + if big { CENTRAL_EXTRA64 } else { 0 }) as u64)
        .sum();
    let end64 = zip64.iter().any(|&b| b) || entries.len() >= 0xFFFF || central_at + central_len >= limit;
    let total = central_at + central_len + if end64 { END64 as u64 } else { 0 } + END as u64;
    Layout { zip64, offsets, central_at, central_len, end64, total }
}

/// The archive's length in bytes.
pub fn length(entries: &[Entry]) -> u64 {
    layout(entries, LIMIT).total
}

/// Writes the archive. A file that changed size since `entries` was made
/// fails it: the length promised would be wrong.
pub fn write(entries: &[Entry], out: &mut impl Write) -> io::Result<()> {
    write_with(entries, out, LIMIT)
}

fn write_with(entries: &[Entry], out: &mut impl Write, limit: u64) -> io::Result<()> {
    let l = layout(entries, limit);
    let mut crcs = Vec::with_capacity(entries.len());
    let mut buf = vec![0u8; 256 * 1024];
    for (e, &big) in entries.iter().zip(&l.zip64) {
        let (time, date) = dos_time(e.modified);
        let mut h = Vec::with_capacity(LOCAL + e.name.len() + LOCAL_EXTRA64);
        h.extend(0x0403_4b50u32.to_le_bytes());
        h.extend((if big { 45u16 } else { 20 }).to_le_bytes());
        h.extend(8u16.to_le_bytes()); // sizes and CRC follow the data
        h.extend(0u16.to_le_bytes()); // stored
        h.extend(time.to_le_bytes());
        h.extend(date.to_le_bytes());
        h.extend(0u32.to_le_bytes());
        let size_field = if big { u32::MAX } else { 0 };
        h.extend(size_field.to_le_bytes());
        h.extend(size_field.to_le_bytes());
        h.extend((e.name.len() as u16).to_le_bytes());
        h.extend((if big { LOCAL_EXTRA64 as u16 } else { 0 }).to_le_bytes());
        h.extend(e.name.as_bytes());
        if big {
            h.extend(1u16.to_le_bytes());
            h.extend(16u16.to_le_bytes());
            h.extend([0u8; 16]);
        }
        out.write_all(&h)?;

        let mut file = File::open(&e.path)?;
        let (mut crc, mut left) = (!0u32, e.size);
        while left > 0 {
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} got shorter", e.name)));
            }
            crc = crc32_update(crc, &buf[..n]);
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        let crc = !crc;
        crcs.push(crc);
        let mut d = Vec::with_capacity(24);
        d.extend(0x0807_4b50u32.to_le_bytes());
        d.extend(crc.to_le_bytes());
        if big {
            d.extend(e.size.to_le_bytes());
            d.extend(e.size.to_le_bytes());
        } else {
            d.extend((e.size as u32).to_le_bytes());
            d.extend((e.size as u32).to_le_bytes());
        }
        out.write_all(&d)?;
    }

    for (i, e) in entries.iter().enumerate() {
        let big = l.zip64[i];
        let (time, date) = dos_time(e.modified);
        let mut c = Vec::with_capacity(CENTRAL + e.name.len() + CENTRAL_EXTRA64);
        c.extend(0x0201_4b50u32.to_le_bytes());
        c.extend((if big { 45u16 } else { 20 }).to_le_bytes()); // made by
        c.extend((if big { 45u16 } else { 20 }).to_le_bytes()); // needed
        c.extend(8u16.to_le_bytes());
        c.extend(0u16.to_le_bytes());
        c.extend(time.to_le_bytes());
        c.extend(date.to_le_bytes());
        c.extend(crcs[i].to_le_bytes());
        let (size, offset) = if big { (u32::MAX, u32::MAX) } else { (e.size as u32, l.offsets[i] as u32) };
        c.extend(size.to_le_bytes());
        c.extend(size.to_le_bytes());
        c.extend((e.name.len() as u16).to_le_bytes());
        c.extend((if big { CENTRAL_EXTRA64 as u16 } else { 0 }).to_le_bytes());
        c.extend(0u16.to_le_bytes()); // comment
        c.extend(0u16.to_le_bytes()); // disk
        c.extend(0u16.to_le_bytes()); // internal attributes
        c.extend(0u32.to_le_bytes()); // external attributes
        c.extend(offset.to_le_bytes());
        c.extend(e.name.as_bytes());
        if big {
            c.extend(1u16.to_le_bytes());
            c.extend(24u16.to_le_bytes());
            c.extend(e.size.to_le_bytes());
            c.extend(e.size.to_le_bytes());
            c.extend(l.offsets[i].to_le_bytes());
        }
        out.write_all(&c)?;
    }

    let count = entries.len() as u64;
    if l.end64 {
        let end64_at = l.central_at + l.central_len;
        let mut z = Vec::with_capacity(END64);
        z.extend(0x0606_4b50u32.to_le_bytes());
        z.extend(44u64.to_le_bytes());
        z.extend(45u16.to_le_bytes());
        z.extend(45u16.to_le_bytes());
        z.extend(0u32.to_le_bytes());
        z.extend(0u32.to_le_bytes());
        z.extend(count.to_le_bytes());
        z.extend(count.to_le_bytes());
        z.extend(l.central_len.to_le_bytes());
        z.extend(l.central_at.to_le_bytes());
        z.extend(0x0706_4b50u32.to_le_bytes());
        z.extend(0u32.to_le_bytes());
        z.extend(end64_at.to_le_bytes());
        z.extend(1u32.to_le_bytes());
        out.write_all(&z)?;
    }
    let clip16 = |n: u64| if l.end64 { u16::MAX } else { n as u16 };
    let clip32 = |n: u64| if l.end64 { u32::MAX } else { n as u32 };
    let mut end = Vec::with_capacity(END);
    end.extend(0x0605_4b50u32.to_le_bytes());
    end.extend(0u16.to_le_bytes());
    end.extend(0u16.to_le_bytes());
    end.extend(clip16(count).to_le_bytes());
    end.extend(clip16(count).to_le_bytes());
    end.extend(clip32(l.central_len).to_le_bytes());
    end.extend(clip32(l.central_at).to_le_bytes());
    end.extend(0u16.to_le_bytes());
    out.write_all(&end)?;
    out.flush()
}

/// MS-DOS time and date, local; 1980-01-01 when unknown.
fn dos_time(t: Option<SystemTime>) -> (u16, u16) {
    let Some(t) = t else { return (0, 0x21) };
    let t: DateTime<Local> = t.into();
    if t.year() < 1980 {
        return (0, 0x21);
    }
    let time = (t.hour() << 11 | t.minute() << 5 | (t.second() / 2)) as u16;
    let date = (((t.year() - 1980) as u32) << 9 | t.month() << 5 | t.day()) as u16;
    (time, date)
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_is_the_zip_one() {
        assert_eq!(!crc32_update(!0, b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn the_length_is_known_before_writing() {
        let dir = std::env::temp_dir().join(format!("wildtrack-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for (name, len) in [("a.wav", 1000usize), ("b.wav", 0), ("c.wav", 300_000)] {
            let path = dir.join(name);
            std::fs::write(&path, vec![7u8; len]).unwrap();
            entries.push(Entry { name: format!("2026-12-23/{name}"), path, size: len as u64, modified: None });
        }
        let mut out = Vec::new();
        write(&entries, &mut out).unwrap();
        assert_eq!(out.len() as u64, length(&entries));
        assert_eq!(&out[..4], b"PK\x03\x04");
        // The same with ZIP64 everywhere, as for files past 4 GiB.
        let mut out64 = Vec::new();
        write_with(&entries, &mut out64, 1).unwrap();
        assert_eq!(out64.len() as u64, layout(&entries, 1).total);
        // To check them with other tools: WILDTRACK_KEEP_ZIP=<folder>.
        if let Some(keep) = std::env::var_os("WILDTRACK_KEEP_ZIP") {
            std::fs::write(PathBuf::from(&keep).join("wt-test.zip"), &out).unwrap();
            std::fs::write(PathBuf::from(&keep).join("wt-test64.zip"), &out64).unwrap();
        }
        // A file that shrank since it was listed fails the archive.
        std::fs::write(dir.join("c.wav"), b"short").unwrap();
        assert!(write(&entries, &mut Vec::new()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
