# Deliverables

Each deliverable is a concrete, checkable result. **Done when** lists what must be shown before it counts as finished. **Needs** names the hardware or decisions it depends on. Items marked 🧑 need the owner's hands on the hardware.

Status: ⬜ open · 🟨 in progress · ✅ done

---

## Phase 1: Audio in + Deity TC-1 (wired LTC)

### D1. Orange Pi base setup 🧑 ⬜
Armbian (Debian 12 Bookworm) runs on the CM4 + Base Board, reachable over SSH, with a Rust toolchain or a cross-compile path from the Mac.
- **Done when:**
  - `arecord -l` lists the DJI receiver and the RK809 card.
  - `wildtrack --demo` runs over SSH.
- **Needs:** the board, a power supply, a network connection.

### D2. LTC signal chain verified 🧑 ⬜
The TC-1 `A-OUT` goes through the TRRS splitter into the RK809 mic input, and LTC decodes reliably, before any Wildtrack code exists.
- **Done when:**
  - A 10-minute `arecord` capture decoded with `wildtrack ltc` shows 0 losses and 0 jumps, and its timecode matches the TC-1 display. ltc-lab (`--features live`) can be used as a live cross-check.
  - The working mic gain / ALSA mixer settings are written down in the README.
- **Needs:** D1, the TC-1, the splitter cable.

### D3. Audio capture of both inputs 🟨
A `cpal` capture of the DJI receiver (2 ch) and the RK809 mic in (LTC), each on the `hw:` device with fixed small buffers. Each runs on its own real-time thread and feeds lock-free ring buffers. No allocation, locking, I/O or logging happens in the callbacks.
- **Done when:**
  - A 30-minute run shows zero xruns.
  - Sample counters for both streams are logged once a second from a non-RT thread.
- **Needs:** D1.
- **Progress:** `src/capture.rs` and `wildtrack capture`. The cpal stream uses a fixed buffer and feeds an `rtrb` ring buffer; on Linux the audio thread asks for `SCHED_FIFO` itself (compiled and unit-tested in an arm64 Linux container, not yet run on the Pi). It counts drops, timing gaps and errors with atomics, and reports levels and the measured rate each second. It can decode LTC live with `--ltc`. On the Mac (USB audio, 128-frame buffer) a 3 s run was CLEAN. Still open: the 30-minute runs on the Orange Pi.

### D4. DJI receiver control 🟨
Uses the ShadowBitBasher `protocol` and `device` crates.
- **Done when:**
  - On start and on every re-attach, Wildtrack ensures **Stereo** mode: TX1 on Left, TX2 on Right, checked by tapping each mic.
  - It reads gain, TX battery and link state.
  - An unplug/replug is detected and recovered without restarting.
- **Needs:** D1, the DJI receiver + Mic 2 TX + Mic Mini TX.
- **Progress:** `src/dji.rs` and `wildtrack dji [--watch]` use the DJI-Mic-Control `device` crate, pinned to a commit. Stereo is applied on attach, retried every 3 s while the receiver is still mono, and re-applied after a replug. The logic is unit-tested with a fake bus. Gain can be read but not set (the crate does not support it). Still open: a test with the real receiver.

### D5. LTC decoder tied to samples 🟨
Uses a chosen LTC crate (`timecode-tools` preferred). It decodes the mic-in stream into SMPTE TC + frame rate and tags each frame with the sample index of its sync word.
- **Done when:**
  - A unit test decodes a generated LTC file at 25, 24, 23.976 and 29.97 fps.
  - On hardware, TC matches the TC-1 and the frame rate is detected correctly.
  - It reports NOSIG within 1 s of pulling the cable.
- **Needs:** D2, D3.
- **Progress:** the software part is done in `src/ltc.rs`, on top of `timecode-tools`. Tests cover:
  - 25/24/23.976/29.97 DF and non-drop/30 fps, where 23.976 and 29.97 are told apart from 24 and 30 by measured frame spacing
  - mic level with noise
  - loss → relock, and jumps
  - LTC on the 2nd channel
  - sample → timecode for bext

  Still open: the hardware check on the TC-1.

### D6. TUI on live data (phase 1) 🟨
A real `Source` replaces the demo for audio, DJI and LTC: meters come from real peaks/RMS and the LTC row shows real lock state. `--demo` keeps working.
- **Done when:** over SSH the dashboard shows live meters for both mics plus the LTC input level, LTC timecode and lock, DJI status, and events for attach/detach and LTC loss.
- **Needs:** D3, D4, D5.
- **Progress:** `src/live.rs`. Start it with `wildtrack --audio-device <name> [--ltc-device <name>] [--ltc-channel N] [--buffer N]`.
  - Real meters with hold and clip.
  - LTC lock/lost/jump events, rate confirmation, and a wall-clock freewheel (FREE) after loss.
  - DJI status from a poller thread.
  - Stalled streams are reopened every 2 s.

  Checked on the Mac with a USB input. Still open: the check with the DJI receiver and the TC-1.

---

## Phase 2: UltraSync BLUE (BLE timecode)

### D7. BLE protocol capture 🧑 ⬜
Record what the BLUE really does, starting from the [neoguerrero notes](https://neoguerrero.com/build-notes/wireless-timecode).
- **Done when** `docs/ultrasync-ble.md` contains:
  - the real advertisement data and GATT table (from an nRF Connect scan)
  - the CCID → BCID → Accept byte sequences
  - the timecode payload byte layout, the notification rate and the meaning of the flags
  - whether the Bluetooth menu must stay open while streaming

  It also lists the captures used (PacketLogger with the BlueSlate app on the Mac, and/or `btmon`).
- **Needs:** the UltraSync BLUE (+ ONE master), a Mac with BlueSlate, optionally an nRF52840 sniffer.
- **Check the roles first:** according to the [BLUE's manual](https://www.atomos.com/wp-content/uploads/2024/01/ultrasync-blue-user-guide_2019.pdf) the BLUE itself searches for the phone while pairing. If `wildtrack ble scan` does not find it, the roles may be the other way round from what D8 assumes, and D8 has to change.
- **Side task:** ask the author of the notes whether they will share their spec.
- **Tooling:** `wildtrack ble scan` (★ marks the UltraSync service/name) and `wildtrack ble dump <name>`. The dump prints the GATT table, reads every readable characteristic (frame count/config first), subscribes to all notifications and hex-dumps them with ms timestamps. It notes when exactly 10 arrive, which matches the reported unpaired limit. Save the output with `| tee dump.txt`.

### D8. BLE timecode client 🟨
A `btleplug` client: connect, read config, read name, pair, subscribe, decode. Each notification is a jam point with an `Instant` anchor; between jams the clock freewheels with a fixed latency offset. It reconnects automatically.
- **Done when:**
  - Streaming continues past the 10-packet limit, so pairing works.
  - BLE TC matches the TC-1/LTC within 1 frame for 30 minutes.
  - After a forced disconnect it shows FREE and returns to LOCK on reconnect.
- **Needs:** D7.
- **Progress:** `src/ble_tc.rs`, started with `--ble` (`--ble-device <name>` narrows it). Built: find, connect, config read, subscribe, RSSI, reconnect, and a jam/freewheel clock that slews out jitter. Tested without a BLUE only: unit tests for decoding and the clock, and a real scan on the Mac that found nothing. Blocked on D7: the pairing handshake is **not** implemented, and the byte layout is unknown. Once a dump suggests a layout, try it live with `--ble-layout h=0,m=1,s=2,f=3[,bcd][,fps=25][,df][,lat=ms]` (the offsets here are only an example).

### D9. TUI on live data (phase 2) 🟨
The BLE row, the RSSI and the LTC−BLE offset come from real data.
- **Done when:**
  - Both sources are visible side by side.
  - The master falls back LTC → BLE → freewheel when sources drop.
  - The offset is measured, not simulated.
- **Needs:** D6, D8.
- **Progress:** the BLE row, RSSI, LTC−BLE offset (only while both are locked) and the take stamp's fallback to BLE are wired in `src/live.rs`. Not seen with a real BLUE yet.

---

## Later (not in current focus)

| # | Deliverable | Done when |
|---|---|---|
| D10 🟨 | BWF writer | **Built:** `src/recorder.rs` and `r` in the live UI (`--rec-dir`). It writes 24-bit integer or 32-bit float (`--format float32`) BWF/RF64 to `<rec_dir>/<date>/T001_YYYYMMDD_HHMMSS.wav`, with `bext` `time_reference` from LTC (or the system clock, with a warning) and `iXML` with rate, flag and track names (TX names). It fsyncs every second, and a lost input ends the take. A real 2 s take on the Mac was verified. Repeated `--rec-dir` writes each take to several destinations at once; a failing one drops out while the others continue (verified with two folders on the Mac, not yet with a pulled card). Storage checks and file I/O run on their own threads, so a hung card cannot stall the audio; an unmounted `/media` or `/mnt` path is refused; stopping does not wait for the disk; a lost input closes the take and resumes in a new one; RF64 past 4 GiB is tested. Lost audio becomes silence of the same length in the file; a destination that failed must pass a test write before it is used again; FAT32 is detected and warned about (a take ends there at 4 GiB; takes are not split). Still open: the Resolve test, and marks are not written into the file yet. **Done when:** `bwavfile` writes a polyphonic BWF/RF64 with `bext` `time_reference` and `iXML`. A take lands on the right timecode in DaVinci Resolve next to Ninja V footage. Periodic fsync; a pulled power plug leaves a playable file. |
| D11 | Headphone monitoring | DJI → RK809 passthrough with drift-correcting resampling between the two clock domains; latency is measured and noted. |
| D12 | Hardware display + buttons | The display choice is made. REC/STOP and MARK work through `gpiod` with debouncing. |
| D13 | systemd service | The board boots into standby in under 10 s; restart on failure. Already there: SIGTERM and SIGINT stop a take cleanly, a lost terminal (SIGHUP) does not end a running take, and events go to a log file. A unit needs `LimitRTPRIO=95` for the audio threads. |
| D14 | Drift correction | A software PLL / `rubato` keeps takes longer than 30 min within 1 frame. Until then, LTC on its own input (RK809) runs on another clock than the DJI audio: the stamp can be a few ms off, and the two drift apart in long takes. |
| D16 🟨 | Web GUI | **Built:** `--web [ADDR:PORT]` and `--web-pin` (`src/web.rs`, page in `src/web/page.html`). One page behind a PIN, a WebSocket with live state, levels and events, REC / hold-to-STOP / MARK with an answer from the recorder. Tested on the Mac against the demo and against a real input, in Chrome, including a lost link and a restarted recorder. The recorder's own wifi is `scripts/pi-wifi.sh` (NetworkManager access point, 5 GHz first, WPA2, starts at boot), tested in a Debian 12 VM with simulated radios. Still open: that wifi on the board itself (**unverified** whether its chip and driver can do it), a test on a phone, the 30-minute test with 8 browsers on the Pi, and cancelling the automatic resume from the page. **Done when:** a take can be started, watched and stopped from a phone on the recorder's own wifi, and that test shows zero drops. Design: [webui/DESIGN.md](webui/DESIGN.md). |
| ~~D15~~ | UltraSync emulation | **Dropped (2026-12-23).** Acting as an UltraSync BLUE towards an iPhone app cannot be built with what is known: the pairing messages and the timecode layout are not public. It would also gain little: a real BLUE is available and already sends timecode to Mavis Camera. Receiving from the BLUE (D7, D8) stays. |
| D17 | Deity TC-2 over Bluetooth (option) | Receive the continuous Bluetooth timecode of the [Deity TC-2](https://deitymic.com/products/tc-2/), a system of its own that does not work with UltraSync. Announced for Q1 2027, with "SDK support for third-party apps". **Decide when** Deity has answered whether that SDK works on Linux and may be used in a GPL program. The TC-1 has no continuous Bluetooth timecode, only a one-time jam; it stays on the cable (LTC). |

---

## Open decisions and unknowns

| Topic | Status |
|---|---|
| LTC crate | Decided: `timecode-tools` (MIT). |
| Own `timecode.rs` | Kept for now: `timecode-tools` cannot express 23.976 vs 24, which ours can (rational rate). Revisit once BWF/iXML needs more. |
| License wording | `GPL-3.0-or-later` chosen; switch to `GPL-3.0-only` if strict v3 is wanted. |
| Display | Parked: SSD1306 OLED vs. 3.5" SPI TFT (ILI9486). |
| 40-pin header | Pin table comes from a community source. I2C on pins 3/5 is unverified; check the IO voltage jumper R21/R22 (must be 3.3 V). |
| UltraSync menu | Unknown whether the Bluetooth menu must stay open while streaming; answer in D7. |
| Backup / remote | Private GitHub repo `CuriousTimo/wildtrack` since 2026-12-23. |
