# Wildtrack

A headless multi-channel field audio recorder written in **Rust**, running on an **Orange Pi CM4 (8 GB RAM / 64 GB eMMC)** on the **Orange Pi CM4 Base Board**.

Wildtrack records isolated multi-track audio from a **DJI Mic Series Mobile Receiver (USB-C)**. It gets timecode either over a wire from a **Deity TC-1** (LTC) or wirelessly from an **Atomos UltraSync BLUE** (BLE). It writes **Broadcast Wave Format (BWF `.wav`)** files with embedded `bext`/`iXML` timecode metadata, so they line up instantly in DaVinci Resolve with footage from a Sony a6700 + Atomos Ninja V rig.

---

## Current focus

1. **Audio in + Deity TC-1 (wired LTC).** Capture DJI USB audio together with LTC from the TC-1 on the Base Board's RK809 mic input. Decode the LTC into a running SMPTE clock.
2. **Bluetooth timecode with the UltraSync BLUE.** Use the BLE GATT handshake and notifications from the UltraSync BLUE to keep a freewheeling SMPTE clock.
3. **Terminal UI over SSH for testing and debugging.** A clear full-screen TUI (`ratatui` + `crossterm`) shown when you log in over SSH. It has:
   - per-channel peak/RMS meters with clip indicators
   - the LTC and BLE timecode next to each other, with lock state, fps and the offset between them
   - DJI receiver status (Stereo mode, gain, TX battery, RF link)
   - device and connection state, and a scrolling event log
   It reads the same lock-free state as the later hardware display, so it never blocks the audio thread.

Everything else waits until these work on hardware: the BWF writer, the hardware display, the buttons and the systemd service.

## Try the terminal UI

```sh
cargo run -- --demo
```

This runs the SSH dashboard with simulated devices; it works in any terminal of at least 80×24. Keys: `r` rec/stop, `m` mark, `q` quit. To simulate a dropout: `l` LTC, `b` UltraSync BLE, `u` unplug the DJI receiver.

## Web GUI

```sh
cargo run -- --demo --web 127.0.0.1:8080     # try it on this computer: http://127.0.0.1:8080
wildtrack --audio-device Receiver --web      # on the recorder: every network interface, port 8080
```

`--web` serves one page that shows the same state as the terminal UI, live, in a browser on a phone, tablet or laptop: timecode, levels, destinations, devices and events, with **REC** (one tap), **STOP** (hold for a second) and **MARK**. The page asks for a **PIN** first. It is shown at the bottom right of the terminal UI; without `--web-pin <digits>` a new random one is made at every start. A wrong PIN costs waiting time, doubling up to a minute.

- The web GUI is off unless `--web` is given. It is **plain HTTP**: use it on the recorder's own wifi only, not on a shared or open network. `scripts/pi-wifi.sh` sets that wifi up on the Orange Pi: see [docs/PI-SETUP.md](docs/PI-SETUP.md#the-recorders-own-wifi).
- A browser can never hold up a take. The page only reads what the recorder publishes; a page that cannot keep up is dropped, and at most 8 pages are open at once.
- When the link is lost, the page says so within 1.5 s, shows the last known state as such and disables its buttons. Commands are never queued.
- Who started, stopped or marked from a browser is in the events, with the address it came from.
- Not there: listening in, downloading files, changing settings, and cancelling the automatic resume after a lost input (that is `r` in the terminal UI).

Design, message format and decisions: [docs/webui/DESIGN.md](docs/webui/DESIGN.md). The page is `src/web/page.html`, built into the binary.

## Orange Pi

Setup, deploy and tonight's test plan: [docs/PI-SETUP.md](docs/PI-SETUP.md). The OS goes on the eMMC; recordings go to microSD or USB.

## Run live

```sh
wildtrack --audio-device Receiver --ltc-device rk809 --ltc-channel 1 --buffer 128 --rec-dir /media/sd
```

This runs the same dashboard on real devices: DJI audio meters, LTC from the TC-1 (FREE after a loss) and DJI status. **`r` records** a BWF take to `<rec-dir>/<date>/T001_YYYYMMDD_HHMMSS.wav`, stamped with the LTC timecode. Add `--format float32` for 32-bit float files. `--ble` connects to the UltraSync BLUE, but its timecode cannot be decoded until the byte layout is captured (D7).

**Redundant recording:** repeat `--rec-dir` (for example `--rec-dir /media/nvme --rec-dir /media/sd`) and every take is written to all of them at once, each by its own writer thread. A destination that fails or hangs mid-take (card pulled, disk full) drops out with an error in the events; the take goes on on the others, and the UI shows each destination with its free time, or why it cannot be used (`not mounted`, `read-only`, `full`, …). A destination that failed is not used again until a test write to it has succeeded. One that stops taking data for a few seconds shows `REC STALLED` while its audio waits in a queue.

**If the audio input goes away during a take** (receiver unplugged), the take is closed, the header shows `INPUT LOST`, and recording resumes in a new take once the input delivers audio again and a destination is usable. Lost audio (ring buffer overflow, a disk that is too slow) is reported in the events, flagged in the header as `AUDIO LOST`, and replaced by silence of the same length in the file, so everything after it stays on its timecode. Gaps inside the audio device itself (xruns) are counted but their length is unknown, so they are not padded.

**If the terminal goes away during a take** (SSH dropped), recording continues without a screen; see [docs/PI-SETUP.md](docs/PI-SETUP.md) for tmux, which keeps the screen too. Every event is also written to `~/.local/state/wildtrack/events.log` (`--log` changes the file).

## Hardware test commands

```sh
wildtrack devices                       # audio inputs (with supported configs) and DJI receivers
wildtrack capture -d Receiver -b 128    # capture; levels, real rate, drops/gaps each second
wildtrack capture -d rk809 --ltc 1      # ...and decode LTC live from channel 1
wildtrack capture -s 1800 ...           # 30-minute run; exit code 1 if anything was lost
wildtrack dji                           # put the DJI receiver in Stereo mode, show status
wildtrack dji --watch                   # keep running; handles unplug/replug
```

`-d` takes a device id as `wildtrack devices` prints it (`hw:CARD=…`), or part of the device name. On Linux the DJI receiver needs a udev rule for USB access; `wildtrack dji` prints it when access is denied.

## Check a TC-1 recording

Record a few seconds from the mic input on the Orange Pi (find the card with `arecord -l`), then decode it:

```sh
arecord -D plughw:<card>,0 -f S16_LE -r 48000 -c 2 -d 20 tc1.wav
wildtrack ltc tc1.wav            # LTC on channel 1
wildtrack ltc tc1.wav -c 2       # or on channel 2
wildtrack ltc tc1.wav --frames   # list every frame
```

It reports the peak level, lock/loss/jump events, the first and last timecode, the frame rate (23.976 and 29.97 are told apart from 24 and 30) and the timecode at sample 0 with its bext `time_reference`. The exit code is 0 when LTC was found, 1 when not, and 2 on an error.

---

## Hardware

- **SBC:** Orange Pi CM4 (RK3566) + Orange Pi CM4 Base Board, running Armbian / Debian 12 Bookworm (aarch64).
- **Audio input (USB):** DJI Mic Series Mobile Receiver (USB-C, `idVendor=2ca3`).
  - TX1 = DJI Mic 2 (Ch 1 / Left), TX2 = DJI Mic Mini (Ch 2 / Right).
  - Later: a second receiver for 4 channels. Each receiver is identified by its USB port path (`/dev/snd/by-path/...`).
- **Wired timecode (LTC):** Deity TC-1 `A-OUT` (mic level), through a TRRS-to-TRS splitter into the Base Board's RK809 3.5 mm mic input.
- **Wireless timecode (BLE):** Atomos UltraSync BLUE. It is synced over sub-GHz RF to an UltraSync ONE master clock, which also feeds the Ninja V through the Atomos TC Adapter.
- **Monitoring:** Base Board RK809 3.5 mm TRRS headphone output.
- **Display & controls:** to be decided (SSD1306/SH1106 I2C OLED, or an SPI TFT), plus GPIO push buttons (`REC/STOP`, `MARK`, `GAIN/MENU`).
- **Storage:** the OS and Wildtrack on the onboard eMMC (ext4). Recordings go to microSD or a USB stick (`--rec-dir`), never to the eMMC: `<rec-dir>/YYYY-MM-DD/`.

### 40-pin header notes

The header has a Raspberry Pi **layout** but is not fully Pi-**compatible**. This comes from a [community pin table](https://github.com/evgs/OrangePi-rk3566/blob/main/doc/gpios.md) and is not yet verified against the official manual:

- Power, ground and 3.3 V logic are in the same places as on a Pi. Check that the IO voltage jumper (R21/R22) is set to 3.3 V.
- SPI3 is on pins 19/21/23/24. Pin 26 is a plain GPIO, not a second chip select.
- I2C3 is on pins 27/28. Whether pins 3/5 can be I2C is still unverified.
- Pi-only software does not work here: no `rppal`, Pi overlays or HAT EEPROM. Use `gpiod` and `linux-embedded-hal` (`/dev/i2c-*`, `/dev/spidev*`).

---

## Technical notes

### 0. Platforms and audio backend
- **Audio I/O goes through `cpal`**, not the `alsa` crate directly. On Linux (the Orange Pi) cpal uses ALSA; on macOS it uses CoreAudio. So Wildtrack also runs on a Linux PC or a Mac with the same hardware attached.
- The other device crates are cross-platform too: `nusb` for DJI control and `btleplug` for BLE (BlueZ on Linux, CoreBluetooth on macOS).
- On a laptop, LTC from the TC-1 needs an audio input. A small USB audio interface is more reliable than a laptop headset jack.
- Every front end reads the same status snapshot, so a desktop GUI could later sit next to the TUI.

### Latency
- On Linux, **ALSA is the lowest-latency path**: PipeWire, JACK and PulseAudio all run on top of it. Open the `hw:` device directly, not `default` or `plughw`, and leave out PipeWire and JACK.
- ALSA is rarely the bottleneck. What sets latency:
  - **Buffer size** (period size × periods), the biggest knob. For example, 2 × 64 frames at 48 kHz ≈ 2.7 ms, set with `cpal::BufferSize::Fixed`.
  - **Real-time priority** (`SCHED_FIFO`) for the audio thread. Without it, small buffers cause xruns. On Linux Wildtrack sets it itself in the audio thread's first callback (cpal's `realtime` feature does nothing there without D-Bus and rtkit), and warns in the events when it is refused. The user needs RT rights: membership of the `audio` group plus `@audio - rtprio 95` in `/etc/security/limits.d/` (`scripts/pi-setup.sh` sets both).
  - **USB audio** works in 1 ms packets, and the receiver buffers internally. We do not control either.
  - **The wireless link** from TX to the DJI receiver. This is probably by far the largest delay; the exact figure is unknown.
- **Recording** does not depend on latency, only on tying every sample exactly to timecode (LTC ↔ sample counter).
- **Headphone monitoring** is where latency matters. The DJI receiver (USB) and the RK809 output run on **separate clocks**, so the passthrough needs a small buffer with drift-correcting resampling. That adds a few ms.

### 1. DJI USB-C Mobile Receiver (`2ca3:4011`)
- Shows up as a 2-channel 48 kHz USB Audio Class capture device. The audio is on interface MI_01; the vendor control interface is MI_06.
- Out of the box the screenless receiver sends a mono mix. The control protocol is already reverse-engineered:
  1. **Stereo tracking** puts TX1 alone on Left and TX2 alone on Right.
  2. It reads and sets the receiver gain (−12 / −6 / 0 / +6 / +12 dB).
  3. It reports battery, charging state and live input level for each TX, through status pushes.
- The settings stay on the receiver after unplugging. We still check stereo mode on every attach.
- The crate reads the receiver's gain but cannot set it. GM350234's tool shows the Mobile Receiver does accept gain writes; adding that is future work (lavdeck, GPL-3.0, may be a code source).
- **Plan:** use the `protocol` and `device` crates from ShadowBitBasher/DJI-Mic-Control (Unlicense, `nusb`) instead of writing our own `rusb` code. Its `PROTOCOL.md` is the reference.

### 2. Deity TC-1 LTC (wired)
- The TC-1 `A-OUT` carries an LTC signal at mic level. It goes into the RK809 mic input, captured via `cpal` (ALSA on Linux) at 48 kHz.
- Decode the LTC frames into SMPTE `HH:MM:SS:FF` and frame rate, using an existing crate. Candidates:
  - `timecode-tools`: MIT, no dependencies, recent.
  - `x42ltc`: a wrapper around libltc, which is proven in Ardour. LGPL; last updated in 2023.
  - `ltc`: BSD, from 2020.
- Tie each decoded frame to the audio sample counter, so timecode maps exactly to sample positions.
- **First hardware test:** run Koxuvar/ltc-lab (built with `--features live`) on the Orange Pi with the TC-1 plugged into the mic input. This proves the signal chain before we write any code. ltc-lab has no license, so we use it as a tool and reference only and do not copy its code.

### 3. Atomos UltraSync BLUE (BLE)
- **Source:** [neoguerrero.com – wireless timecode build notes](https://neoguerrero.com/build-notes/wireless-timecode), Aug 2025, updated Feb 2026. It has no code and no byte layouts. There is no public SDK: Atomos licenses the protocol to manufacturers as AirGlu BT.
- BlueZ via `btleplug` on `tokio`.
- GATT, from the source above, still **to be verified on hardware**:
  - Timecode service: `9383b854-8bee-11e7-bb31-be2e44b06b34`
  - Primary timecode (notify, read): `9383b110-8bee-11e7-bb31-be2e44b06b34`
  - Frame count / config (read, write): `9383b110-8bee-11e7-bb79-be2e44b06b34`
  - Secondary timecode / status (notify, read): `ce8dadf8-b7e0-4d9e-94cd-43f84803b361`
  - Status / sync (notify, read): `0252db82-f8a8-4874-b5cd-e65b7b3309b9`
  - The device name sits in a custom CTRL characteristic (`0x000F`), not in the advertising data.
- Initialization order: read frame count / config → read the device name → subscribe to the primary timecode. Without the frame count read first, timecode is unreliable.
- **Pairing:** a custom three-way handshake (CCID → BCID → Accept). The BCID is a persistent 4-byte identifier; early reads can return zeros, so retry with a delay. **If not paired, the BLUE stops after 10 packets.** The UltraSync Bluetooth menu must be open while pairing. The source also claims it has to stay open while streaming, citing the manual; that needs checking.
- Each notification carries H/M/S/F, frame rate configuration and status flags. **The byte layout of the pairing messages and the timecode payload is unknown.** We have to capture it from our own BLUE, with PacketLogger or a sniffer while the official UltraSync BlueSlate app on the Mac is connected.
- Treat each notification as a jam point: freewheel locally in between and apply a fixed latency offset.
- Tie each frame to `std::time::Instant` to absorb BLE jitter. Freewheel if the connection drops, and reconnect automatically.
- Phase 2: a software PLL / adaptive resampler (`rubato`) to correct crystal drift in long takes.
- Acting as an UltraSync BLUE towards an iPhone app was looked into and dropped (D15 in [docs/DELIVERABLES.md](docs/DELIVERABLES.md)).

### 4. File format
- Polyphonic BWF / RF64 via `bwavfile` (MIT, maintained). Filename: `T001_YYYYMMDD_HHMMSS.wav`.
- The take's stamp is the timecode at the moment its first sample arrived. Where it came from (`LTC locked`, `BLE freewheeling, 340 s without signal`, `none, system clock`) is written into the `bext` description and an iXML `NOTE`. Freewheel has no time limit: a stamp that has drifted a frame is more use than none, but REC warns and the UI shows how long the source has been gone.
- LTC cannot tell 24 from 23.976 (or 30 from 29.97) by its bits; Wildtrack measures the frame spacing in half-second pieces and takes the median of the last few, so samples lost in one piece cannot turn 23.976 into 24. Until the first 1.5 s have been measured the UI shows the rate with a `?`, and a take started in that window logs an error. After a loss or jump the rate measured before it is used until it has been measured again; a take started in that window says so.
- A source whose input stream stops (unplugged, stalled) goes to FREE and its clock runs on from the last sample that arrived; it never stays locked on its last value.
- With LTC on its own input (RK809), LTC and audio run on different clocks. The stamp is corrected for when each stream's last sample arrived, which leaves the difference in device latency (a few ms, not measured). Drift during a long take is not corrected yet (D14).
- Sample format (`--format`): **`int24`** (default) or **`float32`**. Float keeps peaks above 0 dBFS, but only when the input itself delivers float, as 32-bit float mics and receivers do. The DJI receiver and the RK809 deliver 24-bit integer, so for them float only makes files a third larger. In `int24`, overs are clipped to full scale (never wrapped). The header shows the active format.
- `bext`: `time_reference` (samples since midnight at 48 kHz), `origination_date`/`origination_time`.
- `iXML`: frame rate, track names, project/tape metadata.
- Mono and stereo files are tagged front centre and left/right. Files with three or more channels carry no speaker positions (channel mask 0): they are separate microphones, not a surround mix.
- The writer fsyncs every second and the chunk sizes are kept current, so a power loss leaves a playable file up to the last second. Files grow past 4 GiB as RF64 (tested with 4.5 GB files, read back by macOS).

---

## Coding rules

1. **Real-time safety:** inside the audio callbacks, never allocate memory, lock a mutex, touch the disk or log. Use lock-free SPSC ring buffers (`ringbuf`) to hand data to other threads.
2. **The recorder never waits for a user interface.** An engine thread (`src/engine.rs`) owns the recorder, ticks it every 20 ms and publishes copies of its state; the terminal UI and the web GUI only read the latest copy and queue commands. A hung SSH session or a slow browser cannot cost audio, and a screen showing state older than a second says so. Disk and storage calls run on their own threads for the same reason.
3. **Resilience:** reconnect over BLE automatically and freewheel meanwhile. Detect DJI receiver detach/attach and re-apply Stereo mode.
4. **Service:** take CLI flags (`--audio-device`, `--rec-dir`, `--headless`, …) and ship a systemd unit that boots into standby in under 10 seconds.

---

## Milestones

- [ ] **Phase 1, audio + LTC:** base setup, LTC chain test, capture, DJI control, LTC decoder, TUI on live data (D1–D6).
- [x] SSH terminal UI with simulated devices (`--demo`).
- [ ] **Phase 2, BLE timecode:** protocol capture, BLE client, TUI on live data (D7–D9).
- [ ] Later: BWF writer, monitoring, display + buttons, systemd, drift correction (D10–D14), web GUI (D16). Option: Deity TC-2 over Bluetooth (D17).

Deliverables with acceptance criteria and open decisions: [docs/DELIVERABLES.md](docs/DELIVERABLES.md).

---

## References

| What | Where | License | Use |
|---|---|---|---|
| DJI receiver USB protocol + Rust crates | [ShadowBitBasher/DJI-Mic-Control](https://github.com/ShadowBitBasher/DJI-Mic-Control) | Unlicense | dependency |
| DJI Mobile RX control (Rust, macOS) | [piedol/lavdeck](https://github.com/piedol/lavdeck) | GPL-3.0 | reference; code may be reused (same license) |
| DJI Mobile RX control (Python, Windows) | [GM350234/mic-series-mobile-receiver-control](https://github.com/GM350234/mic-series-mobile-receiver-control) | — | reference |
| Live LTC decode TUI (Rust) | [Koxuvar/ltc-lab](https://github.com/Koxuvar/ltc-lab) | none | test tool, reference only (no code reuse) |
| LTC library (C) | [x42/libltc](https://github.com/x42/libltc) | LGPL-3.0 | via `x42ltc` if chosen |
| SMPTE timecode arithmetic | [opencinemac/vtc-rs](https://github.com/opencinemac/vtc-rs) | MIT | candidate |
| UltraSync BLUE BLE notes | [neoguerrero.com](https://neoguerrero.com/build-notes/wireless-timecode) | — | protocol starting point |
| Orange Pi CM4 40-pin table | [evgs/OrangePi-rk3566](https://github.com/evgs/OrangePi-rk3566/blob/main/doc/gpios.md) | — | pinout |

---

## License

Wildtrack is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`); see [LICENSE](LICENSE).

Code from GPL-compatible projects (Unlicense, MIT, BSD, Apache-2.0, LGPL, GPL-3.0) may be used. Projects without a license, such as ltc-lab, are reference only.
