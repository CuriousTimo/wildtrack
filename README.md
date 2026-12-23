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
- **Storage:** onboard eMMC (ext4). Recordings go to `/recordings/YYYY-MM-DD/`.

### 40-pin header notes

The header has a Raspberry Pi **layout** but is not fully Pi-**compatible**. This comes from a [community pin table](https://github.com/evgs/OrangePi-rk3566/blob/main/doc/gpios.md) and is not yet verified against the official manual:

- Power, ground and 3.3 V logic are in the same places as on a Pi. Check that the IO voltage jumper (R21/R22) is set to 3.3 V.
- SPI3 is on pins 19/21/23/24. Pin 26 is a plain GPIO, not a second chip select.
- I2C3 is on pins 27/28. Whether pins 3/5 can be I2C is still unverified.
- Pi-only software does not work here: no `rppal`, Pi overlays or HAT EEPROM. Use `gpiod` and `linux-embedded-hal` (`/dev/i2c-*`, `/dev/spidev*`).

---

## Technical notes

### 1. DJI USB-C Mobile Receiver (`idVendor=2ca3`)
- Shows up as a 2-channel 48 kHz USB Audio Class capture device.
- Out of the box the screenless receiver sends a mono mix. On startup and on every attach, send the reverse-engineered vendor/HID control packet. References: `chriscz/dji-mic-control`, `caballeropedro/dji-mic`. The packet:
  1. Forces **Stereo** mode, so TX1 is alone on Left and TX2 alone on Right.
  2. Reads and sets receiver gain (−12 to +12 dB) and polls TX battery and RF link status.

### 2. Deity TC-1 LTC (wired)
- The TC-1 `A-OUT` carries an LTC signal at mic level. It goes into the RK809 mic input, captured with ALSA at 48 kHz.
- Decode the LTC frames into SMPTE `HH:MM:SS:FF` and frame rate. Candidates: `oximedia-timecode`, or a small custom biphase-mark decoder.
- Tie each decoded frame to the audio sample counter, so timecode maps exactly to sample positions.

### 3. Atomos UltraSync BLUE (BLE)
- BlueZ via `btleplug` on `tokio`.
- GATT, still **to be verified on hardware**:
  - Timecode service: `9383b854-8bee-11e7-bb31-be2e44b06b34`
  - Primary timecode (notify, read): `9383b110-8bee-11e7-bb31-be2e44b06b34`
  - Frame count / config (read, write): `9383b110-8bee-11e7-bb79-be2e44b06b34`
  - Secondary timecode / status (notify, read): `ce8dadf8-b7e0-4d9e-94cd-43f84803b361`
  - Status / sync (notify, read): `0252db82-f8a8-4874-b5cd-e65b7b3309b9`
- Handshake: read the frame count / config characteristic **before** subscribing to the primary timecode notifications.
- Tie each frame to `std::time::Instant` to absorb BLE jitter. Freewheel if the connection drops, and reconnect automatically.
- Phase 2: a software PLL / adaptive resampler (`rubato`) to correct crystal drift in long takes.

### 4. File format
- Polyphonic BWF / RF64 via `bwavfile`. Filename: `T001_YYYYMMDD_HHMMSS.wav`.
- `bext`: `time_reference` (samples since midnight at 48 kHz), `origination_date`/`origination_time`.
- `iXML`: frame rate, track names, project/tape metadata.
- Flush and fsync periodically, so a power loss never corrupts a recording.

---

## Coding rules

1. **Real-time safety:** inside the audio callbacks, never allocate memory, lock a mutex, touch the disk or log. Use lock-free SPSC ring buffers (`ringbuf`) to hand data to other threads.
2. **Resilience:** reconnect over BLE automatically and freewheel meanwhile. Detect DJI receiver detach/attach and re-apply Stereo mode.
3. **Service:** take CLI flags (`--audio-device`, `--rec-dir`, `--headless`, …) and ship a systemd unit that boots into standby in under 10 seconds.

---

## Milestones

- [ ] **1. Audio + LTC:** ALSA capture of the DJI receiver (Stereo mode via `rusb`) and of the RK809 mic input. Decode TC-1 LTC into a SMPTE clock tied to sample counts.
- [ ] **2. BLE timecode:** `btleplug` connection to the UltraSync BLUE, the handshake, and a freewheeling SMPTE clock.
- [ ] **3. SSH terminal UI:** `ratatui` dashboard with meters, both timecode sources, device status and an event log. Grows along with milestones 1 and 2.
- [ ] 4. BWF disk writer with `bext` + `iXML`.
- [ ] 5. Hardware display + GPIO buttons.
- [ ] 6. systemd service, auto-reconnect polish, drift correction.
