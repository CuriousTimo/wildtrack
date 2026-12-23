//! `wildtrack ble scan` / `wildtrack ble dump`: explore BLE devices, meant
//! for capturing what the UltraSync BLUE really does (D7).
//!
//! `dump` follows the known init order: it reads every readable
//! characteristic (the frame count / config one first) before subscribing
//! to notifications, then hex-dumps every notification with a timestamp.

use std::collections::BTreeMap;
use std::error::Error;
use std::time::{Duration, Instant};

use btleplug::api::{Central, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures_util::StreamExt;
use uuid::Uuid;

/// From the neoguerrero build notes (to be verified).
pub const ULTRASYNC_SERVICE: Uuid = Uuid::from_u128(0x9383b854_8bee_11e7_bb31_be2e44b06b34);
pub const FRAME_COUNT_CONFIG: Uuid = Uuid::from_u128(0x9383b110_8bee_11e7_bb79_be2e44b06b34);
pub const PRIMARY_TC: Uuid = Uuid::from_u128(0x9383b110_8bee_11e7_bb31_be2e44b06b34);

type Res<T> = Result<T, Box<dyn Error>>;

fn runtime() -> Res<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?)
}

pub async fn adapter() -> Res<Adapter> {
    let manager = Manager::new().await?;
    let adapter = manager.adapters().await?.into_iter().next().ok_or("no Bluetooth adapter found")?;
    Ok(adapter)
}

pub fn scan(seconds: u64) -> Res<()> {
    runtime()?.block_on(async {
        let adapter = adapter().await?;
        println!("Scanning {seconds} s…");
        adapter.start_scan(ScanFilter::default()).await?;
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        adapter.stop_scan().await.ok();

        let mut rows = Vec::new();
        for p in adapter.peripherals().await? {
            let Some(props) = p.properties().await? else {
                continue;
            };
            rows.push((props.rssi.unwrap_or(i16::MIN), p.id().to_string(), props));
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        for (_, id, props) in rows {
            let name = props.local_name.clone().or(props.advertisement_name.clone()).unwrap_or_default();
            let ultrasync = props.services.contains(&ULTRASYNC_SERVICE) || name.to_lowercase().contains("ultrasync");
            println!(
                "{} {:<40} rssi {:>4}  {}",
                if ultrasync { "★" } else { " " },
                id,
                props.rssi.map_or("?".into(), |r| r.to_string()),
                name
            );
            for (company, data) in &props.manufacturer_data {
                println!("      manufacturer 0x{company:04x}: {}", hex(data));
            }
            for uuid in &props.services {
                println!("      service {uuid}");
            }
            for (uuid, data) in &props.service_data {
                println!("      service data {uuid}: {}", hex(data));
            }
        }
        println!("\n★ = advertises the UltraSync timecode service or has UltraSync in its name.");
        Ok(())
    })
}

/// Connects to the first device whose id or name contains `target`.
pub fn dump(target: &str, seconds: u64) -> Res<()> {
    runtime()?.block_on(async {
        let adapter = adapter().await?;
        let peripheral = find(&adapter, target).await?;
        let props = peripheral.properties().await?.unwrap_or_default();
        println!("Device   {} ({})", props.local_name.unwrap_or_default(), peripheral.id());
        println!("Address  {}", peripheral.address());

        peripheral.connect().await?;
        peripheral.discover_services().await?;
        println!("Connected; services:");
        for s in peripheral.services() {
            println!("  service {}{}", s.uuid, if s.primary { "" } else { " (secondary)" });
            for c in &s.characteristics {
                println!("    char {}  [{}]", c.uuid, props_text(c.properties));
                for d in &c.descriptors {
                    println!("      descriptor {}", d.uuid);
                }
            }
        }

        // Read first (frame count / config before everything else), then subscribe.
        let mut chars: Vec<Characteristic> = peripheral.characteristics().into_iter().collect();
        chars.sort_by_key(|c| (c.uuid != FRAME_COUNT_CONFIG, c.uuid));
        println!("\nReads:");
        for c in chars.iter().filter(|c| c.properties.contains(CharPropFlags::READ)) {
            match peripheral.read(c).await {
                Ok(v) => println!("  {}  {}  |{}|", c.uuid, hex(&v), ascii(&v)),
                Err(e) => println!("  {}  read failed: {e}", c.uuid),
            }
        }

        let mut notify = peripheral.notifications().await?;
        println!("\nSubscriptions:");
        for c in chars.iter().filter(|c| c.properties.intersects(CharPropFlags::NOTIFY | CharPropFlags::INDICATE)) {
            match peripheral.subscribe(c).await {
                Ok(()) => println!("  {}  subscribed", c.uuid),
                Err(e) => println!("  {}  subscribe failed: {e}", c.uuid),
            }
        }

        println!("\nNotifications for {seconds} s (ms since subscribe, characteristic, bytes):");
        let start = Instant::now();
        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
        tokio::pin!(deadline);
        let mut counts: BTreeMap<Uuid, usize> = BTreeMap::new();
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                n = notify.next() => match n {
                    Some(n) => {
                        *counts.entry(n.uuid).or_default() += 1;
                        println!("{:>8} {}  {}", start.elapsed().as_millis(), n.uuid, hex(&n.value));
                    }
                    None => { println!("notification stream ended (disconnected?)"); break; }
                },
            }
        }
        println!("\nNotification counts:");
        for (uuid, n) in &counts {
            println!("  {uuid}  {n}");
        }
        if counts.values().any(|&n| n == 10) {
            println!("Exactly 10 notifications: matches the reported 'unpaired' limit (pairing handshake needed).");
        }
        peripheral.disconnect().await.ok();
        Ok(())
    })
}

async fn find(adapter: &Adapter, target: &str) -> Res<Peripheral> {
    adapter.start_scan(ScanFilter::default()).await?;
    let needle = target.to_lowercase();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        for p in adapter.peripherals().await? {
            let name = p.properties().await?.and_then(|pr| pr.local_name.or(pr.advertisement_name)).unwrap_or_default();
            if p.id().to_string().to_lowercase().contains(&needle) || name.to_lowercase().contains(&needle) {
                adapter.stop_scan().await.ok();
                return Ok(p);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    adapter.stop_scan().await.ok();
    Err(format!("no BLE device matching \"{target}\" within 15 s (try `wildtrack ble scan`)").into())
}

fn props_text(p: CharPropFlags) -> String {
    let names = [
        (CharPropFlags::READ, "read"),
        (CharPropFlags::WRITE, "write"),
        (CharPropFlags::WRITE_WITHOUT_RESPONSE, "write-no-resp"),
        (CharPropFlags::NOTIFY, "notify"),
        (CharPropFlags::INDICATE, "indicate"),
        (CharPropFlags::BROADCAST, "broadcast"),
        (CharPropFlags::AUTHENTICATED_SIGNED_WRITES, "signed-write"),
        (CharPropFlags::EXTENDED_PROPERTIES, "extended"),
    ];
    names.iter().filter(|(f, _)| p.contains(*f)).map(|(_, n)| *n).collect::<Vec<_>>().join(",")
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn ascii(data: &[u8]) -> String {
    data.iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes() {
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00 ab 10");
        assert_eq!(ascii(b"TC\x01 1"), "TC. 1");
        assert_eq!(props_text(CharPropFlags::READ | CharPropFlags::NOTIFY), "read,notify");
    }

    #[test]
    fn uuids_match_the_notes() {
        assert_eq!(ULTRASYNC_SERVICE.to_string(), "9383b854-8bee-11e7-bb31-be2e44b06b34");
        assert_eq!(FRAME_COUNT_CONFIG.to_string(), "9383b110-8bee-11e7-bb79-be2e44b06b34");
    }
}
