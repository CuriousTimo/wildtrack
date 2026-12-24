# Wildtrack

**A headless multi-track field audio recorder with timecode, written in Rust.** It runs on a small Linux board (developed on an Orange Pi CM4) and is steered from a phone over its own wifi, or over SSH in a terminal UI. Every take is a **Broadcast Wave (BWF)** file with `bext` and `iXML` metadata and a timecode stamp, so it drops into DaVinci Resolve, Premiere or any NLE in sync with the camera footage.

Timecode comes in over a wire as **LTC** (from any timecode box, on any audio input), or wirelessly over Bluetooth LE from an **Atomos UltraSync BLUE**.

![Web GUI while recording](docs/img/web-main.png)

## Features

- **Timecode:** LTC decoded live from any input channel, with lock, loss, jumps and freewheel; 23.976/24/25/29.97/29.97 DF/30/48/50/59.94/60 fps, with 23.976 and 29.97 told apart from 24 and 30 by measurement. Or BLE timecode from an UltraSync BLUE ([protocol](docs/ULTRASYNC-BLE.md)).
- **Files:** one polyphonic BWF/RF64 per take with every microphone on its own mono track (or a mono file for each), 24-bit integer or 32-bit float. `bext` time reference and description; `iXML` with frame rate, project, scene, take, tape and a name for every track. Files are synced to disk every second, so a power cut leaves a playable file.
- **Redundant recording** to several drives at once, each with its own writer; one that fails or fills up drops out while the take goes on.
- **Never on the system disk:** takes go to a microSD card or USB drive only.
- **Web GUI** for a phone, tablet or laptop: big timecode, meters, REC/STOP/MARK, scene and take, settings, and a file browser with download per take or per day (zip). PIN-protected.
- **Terminal UI** over SSH, with the same information and controls.
- **Robust:** the recorder never waits for a screen or a browser. A lost input closes the take and recording resumes in a new one; lost audio is replaced by silence of the same length so timecode stays right.
- **Runs as a system service**, without a screen, from boot.
- **Touch screen on the recorder** (optional, `--panel`): a 3.5" SPI display with REC, MARK, timecode and levels; see [PI-SETUP](docs/PI-SETUP.md#the-touch-screen-optional).
- **DJI Mic receivers** (USB-C Mobile Receiver): put into stereo mode automatically, with gain, battery and RF status shown. Noise cancelling, low cut, clipping control, auto-off, lights and voice tone can be set in the web GUI.
- Works with any audio input ALSA (Linux) or CoreAudio (macOS) can open.

## Try it without hardware

```sh
cargo run -- --demo                           # terminal UI with simulated devices
cargo run -- --demo --web 127.0.0.1:8080      # ...and the web GUI on http://127.0.0.1:8080
```

The terminal UI needs a terminal of at least 80×24. Keys: `r` rec/stop, `m` mark, `t` scene/take, `s` settings, `q` quit; `l`, `b` and `u` simulate losing LTC, BLE or the DJI receiver.

```text
 WILDTRACK  ● REC T001  00:00:00   DEMO                24-bit · 49h42m left on /media/sd   21:51:44
┌ LOCK · LTC · 25 fps ─────────────────────┐┌ Sources ─────────────────────────────────────────────┐
│   ███  █    ███  █    █ █ █ █    █  ███  ││Src  Timecode    fps     Lock  Device                 │
│     █ ██  █ █   ██  █ █ █ █ █ █ ██  █    ││LTC  21:51:44:16 25      LOCK  Line in, channel 1     │
│   ███  █    ███  █    ███ ███    █  ███  ││BLE  21:51:44:16 25      FREE  BLE timecode           │
│   █    █  █   █  █  █   █   █ █  █  █ █  ││                                                      │
│   ███ ███   ███ ███     █   █   ███ ███  ││                                                      │
└──────────────────────────────────────────┘└ LTC−BLE +3.0 ms (+0.08 fr) ──────────────────────────┘
┌ Levels (dBFS) ───────────────────────────────────────────────────────────────────────────────────┐
│CH1 DJI Mic 2    ···························································   -inf pk   -inf     │
│CH2 DJI Mic Mini ···························································   -inf pk   -inf     │
│LTC in           ████████████████████████████████████████▒▒▒················  -19.7 pk  -16.7     │
│                            -48         -36        -24   -18   -12   -6     0                     │
└──────────────────────────────────────────────────────────────────────────────────────────────────┘
┌ Devices ─────────────────────────────────┐┌ Events ──────────────────────────────────────────────┐
│Audio in   ● receiving · USB audio · 48 kH││21:51:44 INFO Demo mode: all devices are simulated    │
│DJI RX     Stereo  gain +0 dB             ││21:51:44 INFO DJI receiver attached (2ca3), Stereo    │
│  TX1 DJI Mic 2    ▮▮▮▮▮  81%  RF ok      ││              mode applied                            │
│  TX2 DJI Mic Mini ▮▮▮▮▯  63%  RF ok      ││21:51:44 INFO Mic in opened: 48 kHz, LTC locked at 25 │
│LTC in     ● receiving · Onboard in · 48 k││              fps                                     │
│BLE timecode  ○ ◦ disconnected            ││21:51:44 INFO UltraSync BLUE connected: config read,  │
│Rec        ● REC 49h42m   /media/sd       ││              timecode notifications subscribed       │
└──────────────────────────────────────────┘└──────────────────────────────────────────────────────┘
 q  quit   r  rec/stop   m  mark   t  take   s  settings   simulate:  l  LTC   b  BLE   u  DJI
```

## Web GUI

```sh
wildtrack --web                          # every network interface, port 8080, random PIN
wildtrack --web 192.168.4.1:8080 --web-pin 2468
```

`--web` serves one page that shows the recorder live: timecode, levels, destinations, devices and events, with **REC** (one tap), **STOP** (hold for a second) and **MARK**. It asks for a **PIN** first: the one given with `--web-pin`, or a random one shown at the bottom right of the terminal UI. A wrong PIN costs waiting time, doubling up to a minute. Light and dark theme.

| Settings | Scene and take | Files |
|---|---|---|
| ![Settings](docs/img/web-settings.png) | ![Scene and take](docs/img/web-slate.png) | ![Files](docs/img/web-files.png) |

- **Settings:** frame rate; per audio input a description, which one is recorded and which one carries LTC; channels, LTC channel and buffer size; descriptions of the audio outputs; the DJI microphones; BLE timecode; destinations, sample format, one file per take or a mono file per channel, project and tape. Applied without a restart (not while recording) and saved to the settings file.
- **Scene and take:** set the scene (e.g. `12A`) and, if needed, the take number. Files are named `12A_T003_20261223_205042.wav`; without a scene, `T003_…`. With a mono file per channel the channel number is added: `…_1.wav`, `…_2.wav`. A take number already recorded today is refused.
- **Files:** every take on every destination, newest first, with start timecode, length and size. Download one take or a whole day as a zip (stored, not compressed, streamed), or delete a take. Deleting is refused while recording.
- It is **plain HTTP**: use it on the recorder's own wifi only, not on a shared or open network. `scripts/pi-wifi.sh` sets that wifi up: see [docs/PI-SETUP.md](docs/PI-SETUP.md#the-recorders-own-wifi).
- A browser can never hold up a take: the page only reads what the recorder publishes, a page that cannot keep up is dropped, and at most 8 are open at once. When the link is lost the page says so within 1.5 s and disables its buttons; commands are never queued.
- Who started, stopped or marked from a browser is in the events, with the address it came from.

Design, message format and decisions: [docs/webui/DESIGN.md](docs/webui/DESIGN.md). The page is `src/web/page.html`, built into the binary.

## Settings

Settings live in `~/.config/wildtrack/config.toml` (`--config` chooses another file). The terminal UI (`s`) and the web GUI both edit and save it; command-line options go before it for that run. The descriptions given to inputs and outputs are shown everywhere and written into the files as track names.

## Run live

```sh
wildtrack --audio-device Receiver --ltc-device rk809 --ltc-channel 1 --buffer 128 --rec-dir /media/sd
```

This runs the terminal UI on real devices. **`r` records** a take to `<rec-dir>/<date>/`, stamped with the timecode of its first sample. `--format float32` writes 32-bit float; `--files mono` writes a mono file for each channel instead of one file with all of them. `--ble` adds the UltraSync BLUE as a timecode source. `wildtrack --help` lists every option.

**Redundant recording:** repeat `--rec-dir` (for example `--rec-dir /media/nvme --rec-dir /media/sd`) and every take is written to all of them at once, each by its own writer thread. A destination that fails or hangs mid-take (card pulled, disk full) drops out with an error in the events; the take goes on on the others, and the UI shows each destination with its free time, or why it cannot be used (`not mounted`, `read-only`, `full`, …). A destination that failed is not used again until a test write to it has succeeded. One that stops taking data for a few seconds shows `REC STALLED` while its audio waits in a queue.

**If the audio input goes away during a take** (receiver unplugged), the take is closed, the header shows `INPUT LOST`, and recording resumes in a new take once the input delivers audio again and a destination is usable. Lost audio (ring buffer overflow, a disk that is too slow) is reported in the events, flagged in the header as `AUDIO LOST`, and replaced by silence of the same length in the file, so everything after it stays on its timecode. Gaps inside the audio device itself (xruns) are counted but their length is unknown, so they are not padded.

**If the terminal goes away during a take** (SSH dropped), recording continues without a screen. Every event is also written to `~/.local/state/wildtrack/events.log` (`--log` changes the file).

## Run as a service

`--headless` runs the recorder without the terminal UI until it gets SIGTERM, which ends a running take cleanly; it is steered from the web GUI. On the Pi:

```sh
sudo scripts/pi-service.sh install --pin 2468     # install, enable and start wildtrack.service
sudo scripts/pi-service.sh status
```

It starts at boot as your user, with real-time priority for the audio threads, and restarts after a crash. The PIN and the web address are kept in `/etc/default/wildtrack`; everything else comes from the settings file. Details: [docs/PI-SETUP.md](docs/PI-SETUP.md#run-it-as-a-service).

## Orange Pi

Setup, building, the recorder's own wifi and the service: [docs/PI-SETUP.md](docs/PI-SETUP.md). The OS goes on the eMMC; recordings go to microSD or USB.

## Hardware test commands

```sh
wildtrack devices                       # audio inputs (with supported configs) and DJI receivers
wildtrack capture -d Receiver -b 128    # capture; levels, real rate, drops/gaps each second
wildtrack capture -d rk809 --ltc 1      # ...and decode LTC live from channel 1
wildtrack capture -s 1800 ...           # 30-minute run; exit code 1 if anything was lost
wildtrack dji                           # put the DJI receiver in Stereo mode, show status
wildtrack dji --watch                   # keep running; handles unplug/replug
wildtrack ble scan                      # Bluetooth LE devices nearby
```

`-d` takes a device id as `wildtrack devices` prints it (`hw:CARD=…`), or part of the device name. On Linux the DJI receiver needs a udev rule for USB access; `wildtrack dji` prints it when access is denied.

## Check an LTC recording

Record a few seconds of LTC (find the card with `arecord -l`), then decode it:

```sh
arecord -D plughw:<card>,0 -f S16_LE -r 48000 -c 2 -d 20 tc.wav
wildtrack ltc tc.wav            # LTC on channel 1
wildtrack ltc tc.wav -c 2       # or on channel 2
wildtrack ltc tc.wav --frames   # list every frame
```

It reports the peak level, lock/loss/jump events, the first and last timecode, the frame rate and the timecode at sample 0 with its bext `time_reference`. The exit code is 0 when LTC was found, 1 when not, and 2 on an error.

---

## Hardware

- **SBC:** Orange Pi CM4 (RK3566) + Orange Pi CM4 Base Board, running Armbian / Debian 12 Bookworm (aarch64).
- **Audio input (USB):** DJI Mic Series Mobile Receiver (USB-C, `idVendor=2ca3`), or any other USB audio input.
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
  - **Real-time priority** (`SCHED_FIFO`) for the audio thread. Without it, small buffers cause xruns. On Linux Wildtrack sets it itself in the audio thread's first callback (cpal's `realtime` feature does nothing there without D-Bus and rtkit), and warns in the events when it is refused. The user needs RT rights: membership of the `audio` group plus `@audio - rtprio 95` in `/etc/security/limits.d/`. On kernels with `CONFIG_RT_GROUP_SCHED` (the Rockchip ones) a process inside a systemd cgroup is still refused unless `kernel.sched_rt_runtime_us = -1`. `scripts/pi-setup.sh` sets all three.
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
- The receiver stays in stereo too: in its "mono" mode both microphones are mixed.
- Its other settings (noise cancelling, low cut and so on) are changed on request, not while recording. A change counts once the receiver reports the new value. They are not kept in Wildtrack's settings file.
- The crate reads the receiver's gain but cannot set it. GM350234's tool shows the Mobile Receiver does accept gain writes; adding that is future work (lavdeck, GPL-3.0, may be a code source).
- Control goes through the `device` crate from ShadowBitBasher/DJI-Mic-Control (Unlicense, `nusb`); its `PROTOCOL.md` is the reference.

### 2. LTC (wired)
- Any input channel can carry LTC; on the Orange Pi that is the Base Board's RK809 mic input, fed from the timecode box's mic-level output. It is captured via `cpal` (ALSA on Linux) at 48 kHz, on its own input or as a channel of the main one.
- Decoding, lock/jump/loss tracking and the sample→timecode regression come from `timecode-tools` (MIT). On top of that Wildtrack measures the real frame rate from frame spacing (see File format).
- Each decoded frame is tied to the audio sample counter, so timecode maps exactly to sample positions. Decoding runs on a normal thread fed from a ring buffer, never in the audio callback.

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
- **Pairing and timecode: solved.** Captured with PacketLogger from a client that stays in sync. The full protocol, byte by byte, and the photo check that wildtrack runs in sync are in [docs/ULTRASYNC-BLE.md](docs/ULTRASYNC-BLE.md). The notes above came from an outside source written before that capture. Where they disagree with that document, the document is right. The notification carries only a frame count, 27 frames behind the timecode state that is read at each notification. The Bluetooth menu only needs to be open the first time a new client pairs. After that, the timecode keeps streaming with the menu closed.
- Treat each notification as a jam point: freewheel locally in between and apply a fixed latency offset.
- Tie each frame to `std::time::Instant` to absorb BLE jitter. Freewheel if the connection drops, and reconnect automatically.
- Phase 2: a software PLL / adaptive resampler (`rubato`) to correct crystal drift in long takes.
- Acting as an UltraSync BLUE towards an iPhone app was looked into and dropped (D15 in [docs/DELIVERABLES.md](docs/DELIVERABLES.md)).

### 4. File format
- BWF / RF64 via `bwavfile` (MIT, maintained).
- A take is one file with a track per channel: `T001_YYYYMMDD_HHMMSS.wav`.
- With `--files mono` it is a mono file per channel: `T001_YYYYMMDD_HHMMSS_1.wav`, `…_2.wav`, numbered by the channel of the input. They have the same length and stamp, and an iXML `FILE_SET` that ties them together. One thread per destination writes them; if one fails, the whole destination counts as failed.
- The take's stamp is the timecode at the moment its first sample arrived. Where it came from (`LTC locked`, `BLE freewheeling, 340 s without signal`, `none, system clock`) is written into the `bext` description and an iXML `NOTE`. Freewheel has no time limit: a stamp that has drifted a frame is more use than none, but REC warns and the UI shows how long the source has been gone.
- LTC cannot tell 24 from 23.976 (or 30 from 29.97) by its bits; Wildtrack measures the frame spacing in half-second pieces and takes the median of the last few, so samples lost in one piece cannot turn 23.976 into 24. Until the first 1.5 s have been measured the UI shows the rate with a `?`, and a take started in that window logs an error. After a loss or jump the rate measured before it is used until it has been measured again; a take started in that window says so.
- A source whose input stream stops (unplugged, stalled) goes to FREE and its clock runs on from the last sample that arrived; it never stays locked on its last value.
- With LTC on its own input (RK809), LTC and audio run on different clocks. The stamp is corrected for when each stream's last sample arrived, which leaves the difference in device latency (a few ms, not measured). Drift during a long take is not corrected yet (D14).
- Sample format (`--format`): **`int24`** (default) or **`float32`**. Float keeps peaks above 0 dBFS, but only when the input itself delivers float, as 32-bit float mics and receivers do. The DJI receiver and the RK809 deliver 24-bit integer, so for them float only makes files a third larger. In `int24`, overs are clipped to full scale (never wrapped). The header shows the active format.
- `bext`: `time_reference` (samples since midnight at 48 kHz), `origination_date`/`origination_time`.
- `iXML`: frame rate, track names, project/tape metadata.
- Mono files are tagged front centre. Files with more channels, two included, carry no speaker positions (channel mask 0): they are separate microphones, not stereo or a surround mix.
- The writer fsyncs every second and the chunk sizes are kept current, so a power loss leaves a playable file up to the last second. Files grow past 4 GiB as RF64 (tested with 4.5 GB files, read back by macOS).

---

## Coding rules

1. **Real-time safety:** inside the audio callbacks, never allocate memory, lock a mutex, touch the disk or log. Use lock-free SPSC ring buffers (`ringbuf`) to hand data to other threads.
2. **The recorder never waits for a user interface.** An engine thread (`src/engine.rs`) owns the recorder, ticks it every 20 ms and publishes copies of its state; the terminal UI and the web GUI only read the latest copy and queue commands. A hung SSH session or a slow browser cannot cost audio, and a screen showing state older than a second says so. Disk and storage calls run on their own threads for the same reason.
3. **Resilience:** reconnect over BLE automatically and freewheel meanwhile. Detect DJI receiver detach/attach and re-apply Stereo mode.
4. **Service:** everything is a CLI flag or a setting; `--headless` plus a systemd unit (`scripts/pi-service.sh`) bring the recorder up in standby from boot.

---

## Milestones

- [x] LTC decoding tied to the sample clock, with frame rate measurement and freewheel.
- [x] BWF/RF64 writer with `bext` and `iXML`, redundant destinations, recovery from lost inputs.
- [x] Terminal UI over SSH, with a demo mode.
- [x] BLE timecode from the UltraSync BLUE.
- [x] Web GUI: control, settings, scene/take, file download.
- [x] systemd service.
- [ ] Headphone monitoring.
- [ ] Hardware display and buttons.
- [ ] Drift correction for long takes with LTC on a separate input (D14).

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
