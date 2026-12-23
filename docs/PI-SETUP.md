# Orange Pi setup and first hardware test

## Storage: what goes where

| Storage | Use | Why |
|---|---|---|
| **eMMC (64 GB, on the CM4)** | Operating system + Wildtrack | Soldered flash: faster and far more reliable than an SD card, and it does not wear out or come loose in the field. |
| **microSD or USB stick** | Recordings (`--rec-dir`, D10) | Swappable media you can take to the Mac, like a field recorder card. |
| **M.2 NVMe SSD (optional)** | Second recording destination | The Base Board has an M.2 M-key slot (SATA3 or PCIe 2.0 NVMe). 2230 and 2242 fit with a screw; a 2280 works but cannot be screwed down, so not for the field. Fast and robust, but not removable: copy takes off over the network or USB. |

- **Redundancy:** repeat `--rec-dir` to write every take to several drives at once, for example the NVMe and the SD card. One failing does not stop the take on the others.
- **Mount under `/media`, `/mnt` or `/run/media`.** If a card is not mounted, its mount point is just an empty folder on the eMMC. For a `--rec-dir` under those folders Wildtrack checks that a drive is really mounted there: otherwise the destination shows `not mounted` and REC skips it. A folder elsewhere (such as `/recordings`) is taken as it is.

- **SD over USB stick.** The USB bus also carries the DJI receiver. A stick sticks out, and it can drop off on a bump or when power sags. Use a "high endurance" or "video" class microSD card (V30 or better).
- **File system:** **exFAT** reads directly on the Mac, in Finder and in DaVinci Resolve. It has no journal, so a power cut can damage the file system. Wildtrack fsyncs periodically to limit the damage. **ext4** survives power cuts better, but the Mac cannot read it without extra software. **Start with exFAT** for the convenience.
- **To check on the board:** whether the Base Board's microSD slot works next to the eMMC. On some compute-module boards the SD slot is disabled when the module has eMMC. If it is, record to a USB stick or to the eMMC.

## 1. Put the OS on the eMMC

The usual route for RK3566 boards:

1. Flash the image (Orange Pi's Debian 12 Bookworm, or Armbian if it supports the CM4) to a **microSD card** with balenaEtcher or Raspberry Pi Imager.
2. Boot from the card and log in over SSH. Find the IP address in your router.
3. Copy the system to the eMMC with the image's installer tool:
   - **Armbian:** `sudo armbian-install`, then choose "boot from eMMC".
   - **Orange Pi images:** the Orange Pi CM4 user manual describes this, usually with `dd` of the image onto `/dev/mmcblk0` from the SD-booted system. Check which device is the eMMC with `lsblk` first.
4. Power off, remove the card and boot from the eMMC.

> I could not read the official Orange Pi manual (the site refused the connection). Check the exact eMMC step in their CM4 manual.

## 2. Set up the Pi for Wildtrack

On the **Mac**, copy the setup script over and run it on the Pi:

```sh
scp scripts/pi-setup.sh user@pi:
ssh user@pi ./pi-setup.sh
```

It installs the build tools, ALSA, BlueZ and Rust, adds the udev rule for the DJI receiver, grants real-time audio rights and creates `/recordings`. **Log out and back in** afterwards. Then check:
- `ulimit -r` prints 95
- `groups` includes `audio` and `plugdev`

## 3. Build Wildtrack on the Pi

On the **Mac**:

```sh
scripts/deploy.sh user@pi
```

This syncs the source (without `target/` and `.git`) and runs `cargo build --release` on the Pi. The first build takes several minutes. After that the binary is at `~/.local/bin/wildtrack`. Make sure `~/.local/bin` is in your `PATH`.

## 4. Tonight's test plan

Run these on the Pi, over SSH, in order. Each step maps to a deliverable.

| Step | Command | Expect |
|---|---|---|
| D1: devices | `arecord -l` and `wildtrack devices` | The DJI receiver and the RK809 card are listed; `wildtrack devices` finds the DJI receiver. |
| D1: UI | `wildtrack --demo` | The dashboard works over SSH, in a terminal of at least 80×24. |
| D4: DJI | `wildtrack dji --watch` | Prints `STEREO … switched from mono to stereo` (or is already stereo). Shows TX names and battery. Unplug and replug to see it re-applied. |
| D3: capture | `wildtrack capture -d <DJI name> -b 128 -s 60` | Tap each mic: TX1 moves ch1, TX2 moves ch2. The run ends `CLEAN`. |
| D2: LTC chain | `arecord -D plughw:<rk809>,0 -f S16_LE -r 48000 -c 2 -d 20 tc1.wav` then `wildtrack ltc tc1.wav` (try `-c 2`) | LOCK, the TC-1 timecode, the right fps. Peak level roughly −30 to −10 dBFS. |
| D5: live LTC | `wildtrack capture -d <rk809> --ltc 1` | LTC timecode every second that matches the TC-1 display. |
| D6: live UI | `wildtrack --audio-device <DJI> --ltc-device <rk809> --ltc-channel 1 --buffer 128` | Meters move, LTC shows LOCK; pulling the TC-1 cable gives FREE. |
| D10: record | In the live UI press `r`, talk into both mics for ~20 s, press `r` again (add `--rec-dir` for the SD card or stick) | `STOP T001_…wav: N frames` in the events. |
| D10: redundancy | Run with two `--rec-dir` (SD + stick or NVMe), press `r`, pull the SD card after ~10 s, wait, press `r` | `Destination … failed` and `Take continues on 1 destination`; the other file is complete and the pulled one plays up to the pull. |
| D10: input lost | During a take, unplug the DJI receiver, wait for `INPUT LOST`, plug it back in | The take is closed and a new take starts by itself when the receiver is back. Press `r` while waiting to cancel that. |
| D10: Resolve | Copy the take to the Mac, import it into DaVinci Resolve next to Ninja V footage of the same moment, then *Auto Sync Audio → Based on Timecode* | The clip's start TC matches the event log; it lines up with the video. Track names come from the TX names. |
| D3: long run | `wildtrack capture -d <DJI> -b 128 -s 1800` | 30 minutes, `CLEAN`. If not, try `-b 256`. |
| D7: BLE | `wildtrack ble scan`, then `wildtrack ble dump <name or address>` | The UltraSync BLUE shows up; save the dump output for `docs/ultrasync-ble.md`. |

Device names for `-d` / `--audio-device` are any part of the name shown by `wildtrack devices`.

## If something fails

- **`no USB permission` for the DJI receiver:** run `pi-setup.sh` again, log out and back in, and replug the receiver.
- **Drops or gaps in `capture`:** use a bigger buffer (`-b 256`), and check `ulimit -r`. Without RT rights the audio thread runs at normal priority.
- **LTC not found:** check the channel (`-c 1` or `-c 2`) and the level. On a mic input, LTC from the TC-1 `A-OUT` may need a lower mic gain in `alsamixer`.
