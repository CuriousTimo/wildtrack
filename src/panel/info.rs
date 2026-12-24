//! What the info page tells about the machine: its addresses, processor,
//! memory and temperature. Read only while that page is open.

use std::fs;
use std::net::Ipv4Addr;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    /// Network interfaces with an address: "wlan0", 192.168.1.20.
    pub nets: Vec<(String, Ipv4Addr)>,
    /// Use of all processor cores since the previous reading, 0 to 100.
    pub cpu_pct: Option<u32>,
    pub temp_c: Option<i32>,
    /// Memory in use and present, in kB.
    pub mem_kb: Option<(u64, u64)>,
    /// How long the machine has been on.
    pub up: Option<Duration>,
}

/// Processor time since the start, in ticks.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Ticks {
    busy: u64,
    all: u64,
}

/// Reads [`Info`]; keeps what it needs to tell how busy the processor is.
#[derive(Default)]
pub struct Reader {
    before: Option<Ticks>,
}

impl Reader {
    pub fn read(&mut self) -> Info {
        let file = |path: &str| fs::read_to_string(path).ok();
        let now = file("/proc/stat").and_then(|t| ticks(&t));
        let cpu_pct = self.before.zip(now).and_then(|(a, b)| used_pct(a, b));
        self.before = now;
        Info {
            nets: nets(),
            cpu_pct,
            temp_c: file("/sys/class/thermal/thermal_zone0/temp")
                .and_then(|t| t.trim().parse::<i32>().ok())
                .map(|milli| milli / 1000),
            mem_kb: file("/proc/meminfo").and_then(|t| memory(&t)),
            up: file("/proc/uptime").and_then(|t| t.split('.').next()?.parse().ok()).map(Duration::from_secs),
        }
    }
}

/// The first line of /proc/stat: user, nice, system, idle, iowait, irq,
/// softirq and steal. The guest times after those are in "user" already.
fn ticks(stat: &str) -> Option<Ticks> {
    let line = stat.lines().next()?.strip_prefix("cpu ")?;
    let n: Vec<u64> = line.split_whitespace().take(8).filter_map(|t| t.parse().ok()).collect();
    let idle = n.get(3)? + n.get(4)?;
    let all = n.iter().sum::<u64>();
    Some(Ticks { busy: all - idle, all })
}

fn used_pct(a: Ticks, b: Ticks) -> Option<u32> {
    let all = b.all.checked_sub(a.all).filter(|&n| n > 0)?;
    // The kernel's idle count can step back a little.
    let busy = b.busy.saturating_sub(a.busy).min(all);
    Some((busy * 100 / all) as u32)
}

fn memory(meminfo: &str) -> Option<(u64, u64)> {
    let get = |key: &str| {
        let line = meminfo.lines().find_map(|l| l.strip_prefix(key))?;
        line.split_whitespace().next()?.parse::<u64>().ok()
    };
    let total = get("MemTotal:")?;
    Some((total.saturating_sub(get("MemAvailable:")?), total))
}

/// Interfaces that lead out of the machine: no loopback, no containers.
fn leads_out(name: &str) -> bool {
    !["lo", "docker", "br-", "veth", "virbr"].iter().any(|p| match *p {
        "lo" => name == "lo" || name == "lo0",
        p => name.starts_with(p),
    })
}

#[cfg(not(target_os = "linux"))]
fn nets() -> Vec<(String, Ipv4Addr)> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn nets() -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: on success `list` is a linked list that stays valid until it
    // is freed below; every pointer in it is checked before it is followed,
    // and an address is read as IPv4 only when its family says so.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while let Some(i) = at.as_ref() {
            at = i.ifa_next;
            if i.ifa_addr.is_null() || i.ifa_name.is_null() || i32::from((*i.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let addr = i.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
            let name = std::ffi::CStr::from_ptr(i.ifa_name).to_string_lossy().into_owned();
            if leads_out(&name) {
                out.push((name, Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr))));
            }
        }
        libc::freeifaddrs(list);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_kernel_writes() {
        let a = ticks("cpu  10715 4974 3987 71638 34 0 622 0 0 0\ncpu0 1 2 3 4\n").unwrap();
        assert_eq!(a, Ticks { busy: 20_298, all: 91_970 });
        let b = Ticks { busy: a.busy + 30, all: a.all + 120 };
        assert_eq!(used_pct(a, b), Some(25));
        assert_eq!(used_pct(a, a), None, "no time has passed");
        assert_eq!(ticks("nonsense"), None);
        let mem = "MemTotal:        7873884 kB\nMemFree:  1 kB\nMemAvailable:    7581232 kB\n";
        assert_eq!(memory(mem), Some((292_652, 7_873_884)));
    }

    #[test]
    fn only_addresses_that_lead_out_count() {
        for name in ["end1", "wlan0", "en0", "eth0"] {
            assert!(leads_out(name), "{name}");
        }
        for name in ["lo", "docker0", "br-12ab", "veth1"] {
            assert!(!leads_out(name), "{name}");
        }
        assert!(nets().iter().all(|(_, ip)| !ip.is_loopback()));
    }
}
