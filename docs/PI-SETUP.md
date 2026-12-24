# Orange Pi setup and first hardware test

## Storage: what goes where

| Storage | Use | Why |
|---|---|---|
| **eMMC (64 GB, on the CM4)** | Operating system + Wildtrack | Soldered flash: faster and far more reliable than an SD card, and it does not wear out or come loose in the field. |
| **microSD or USB stick** | Recordings (`--rec-dir`, D10) | Swappable media you can take to the Mac, like a field recorder card. |
| **M.2 NVMe SSD (optional)** | Second recording destination | The Base Board has an M.2 M-key slot (SATA3 or PCIe 2.0 NVMe). 2230 and 2242 fit with a screw; a 2280 works but cannot be screwed down, so not for the field. Fast and robust, but not removable: copy takes off over the network or USB. |

- **Redundancy:** repeat `--rec-dir` to write every take to several drives at once, for example the NVMe and the SD card. One failing does not stop the take on the others.
- **Mount under `/media`, `/mnt` or `/run/media`.** If a card is not mounted, its mount point is just an empty folder on the eMMC. For a `--rec-dir` under those folders Wildtrack checks that a drive is really mounted there: otherwise the destination shows `not mounted` and REC skips it. A folder elsewhere is taken as it is, so it could be on the eMMC: keep `--rec-dir` under these folders. The default `--rec-dir` is `/media/sd`.

- **SD over USB stick.** The USB bus also carries the DJI receiver. A stick sticks out, and it can drop off on a bump or when power sags. Use a "high endurance" or "video" class microSD card (V30 or better).
- **Not FAT32.** A FAT32 card cannot hold a file larger than 4 GiB, so a take ends there (about 4 hours of 2-channel 24-bit audio, less with more channels or float). Wildtrack shows `FAT32` on the destination and warns at REC; it does not split takes. Format cards as exFAT.
- **File system:** **exFAT** reads directly on the Mac, in Finder and in DaVinci Resolve. It has no journal, so a power cut can damage the file system. Wildtrack fsyncs periodically to limit the damage. **ext4** survives power cuts better, but the Mac cannot read it without extra software. **Start with exFAT** for the convenience.
- **To check on the board:** whether the Base Board's microSD slot works next to the eMMC. On some compute-module boards the SD slot is disabled when the module has eMMC. If it is, record to a USB stick or the NVMe. Recordings never go to the eMMC.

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
ssh -t user@pi ./pi-setup.sh
```

(`-t` gives `sudo` a terminal to ask for the password on.) The script installs the build tools, ALSA, BlueZ, tmux and Rust, adds the udev rule for the DJI receiver, grants real-time audio rights and creates the mount point `/media/sd` for the microSD card. It can be run again. **Log out and back in** afterwards. Then check:
- `ulimit -r` prints 95
- `groups` includes `audio` and `plugdev`

### Real-time priority

Wildtrack asks for real-time scheduling (`SCHED_FIFO`, priority 70) for its audio threads itself, the first time each one runs. That needs the right the setup script grants: membership of the `audio` group plus the `rtprio 95` limit, both of which only apply to logins made afterwards. If it is refused, the events show `no real-time priority (Operation not permitted)`; recording still works, but small buffers will then drop audio under load.

On kernels built with `CONFIG_RT_GROUP_SCHED` (the Orange Pi's Rockchip kernel is one) that is not enough: every login and every systemd service sits in a cgroup with the cpu controller on, and such a cgroup gets no real-time budget, so the request is refused anyway. The setup script therefore also sets `kernel.sched_rt_runtime_us = -1` (in `/etc/sysctl.d/90-wildtrack-rt.conf`), which switches the kernel's real-time bandwidth limit off. Check with `ps -eLo cls,rtprio,comm | grep cpal`: the audio threads show `FF 70`.

## 3. Build Wildtrack on the Pi

On the **Mac**:

```sh
scripts/deploy.sh user@pi
```

This syncs what the build needs (`Cargo.toml`, `Cargo.lock`, `src/`, `scripts/`) and runs `cargo build --release` on the Pi. Other files in `~/wildtrack` on the Pi are left alone. The first build takes several minutes. After that the binary is at `~/.local/bin/wildtrack`. Make sure `~/.local/bin` is in your `PATH`.

## 4. Run it inside tmux

Start Wildtrack in a `tmux` session, so the screen survives a dropped SSH connection:

```sh
tmux new -A -s wildtrack      # start the session, or get back into it
wildtrack --audio-device …    # inside it
```

Detach with `Ctrl-b d`; after a dropped connection log in again and run the same `tmux` command to get the screen back.

Without tmux a take is still safe: when the terminal goes away during a take, Wildtrack keeps recording without a screen and ends when the take does. There is then no way to get the screen back; stop the take cleanly with `pkill wildtrack` from a new login. With no take running it simply exits.

Every event is also written to `~/.local/state/wildtrack/events.log` (change with `--log`), with date and time. Read it after a session, or follow it from a second login with `tail -f`.

### Run it as a service

For use in the field, without a laptop: Wildtrack then starts at boot without a screen (`--headless`) and is steered from the web GUI. Copy the script to the Pi (`deploy.sh` puts `scripts/` in `~/wildtrack`) and run, as the user Wildtrack should run as:

```sh
sudo ~/wildtrack/scripts/pi-service.sh install --pin 2468                       # web GUI on every interface, port 8080
sudo ~/wildtrack/scripts/pi-service.sh install --pin 2468 --web 192.168.4.1:8080  # on the recorder's own wifi only
sudo ~/wildtrack/scripts/pi-service.sh status
sudo ~/wildtrack/scripts/pi-service.sh remove
```

This writes `/etc/systemd/system/wildtrack.service` and `/etc/default/wildtrack` (PIN, address and extra options, readable by root only), enables the service and starts it. Everything else comes from `~/.config/wildtrack/config.toml`, which the web GUI writes. The service stops with SIGTERM, which ends a running take cleanly, and restarts after a crash. Stop the service before starting Wildtrack by hand in tmux: two copies cannot open the same audio input. Messages of the service itself: `journalctl -u wildtrack`; the events stay in `events.log`.

### Web GUI

Add `--web` to serve the web GUI on port 8080 of every network interface (or `--web 192.168.4.1:8080` for one address). Open `http://<address of the Pi>:8080` in a browser and enter the PIN from the bottom right of the terminal UI; `--web-pin 2468` sets a fixed one. It is plain HTTP, meant for the recorder's own wifi, which comes next.

### The recorder's own wifi

The Pi makes a wifi network of its own, which the phone or tablet joins. `deploy.sh` has put the script on the Pi. Log in **over the network cable** and run:

```sh
cd ~/wildtrack/scripts
sudo ./pi-wifi.sh check              # does the wifi driver offer it? changes nothing
sudo ./pi-wifi.sh on --country NL    # starts it, now and at every boot; prints name and password
```

Then start the recorder so that the page is on that network only, not on the cable:

```sh
wildtrack --audio-device … --web 192.168.4.1:8080 --web-pin 2468
```

Join the network `Wildtrack` on the phone with the printed password and open `http://192.168.4.1:8080`. `sudo ./pi-wifi.sh status` shows the password again, `off` stops the network, and `--ssid` and `--password` choose your own.

- **One radio.** While this wifi is on, the Pi is not on your home wifi. Use the cable for internet, or `off`: the Pi then goes back to a wifi network it knows. SSH also works over the new network: `ssh <user>@192.168.4.1`.
- **Logged in over wifi?** Then `on` refuses, because it would cut you off. With `--over-wifi` it goes ahead: your login ends and you join the new network instead. If the network does not start, the Pi returns to the wifi it was on.
- **5 GHz first** (channel 36 or 44), because the DJI microphones and Bluetooth use 2.4 GHz. If the board cannot do that, it falls back to 2.4 GHz and says so. `--band 5` or `--band 2.4` forces one. `--country` is the country you are in; it decides which channels are allowed.
- **No internet on this network, on purpose.** The phone gets an address but no router and no DNS server, so that it can keep using mobile data next to it. If an Android phone cannot open the page, accept "stay connected without internet" or switch mobile data off for a moment.
- **Internet is needed once:** the first `on` may install `iw`, `dnsmasq-base` and `wireless-regdb`.
- The script needs an image that uses NetworkManager. It stops with a message if there is none.

**Tested** in a Debian 12 virtual machine with simulated wifi, not on the board: joining, a wrong password, the web GUI, a reboot, and falling back when a channel or the whole network fails. Which wifi chip the CM4 has, and whether its driver can really do this, is still **unverified**; real phones are untested too.

### The touch screen (optional)

A 3.5" SPI display of 480×320 with an XPT2046 touch controller ("3.5inch RPi Display", ILI9486) on pins 1–26 can be the recorder's own screen. Once the service above is installed:

```sh
sudo ./pi-display.sh install && sudo reboot   # the drivers; then text shows on the screen
sudo ./pi-display.sh gui on                   # Wildtrack on the screen, now and at every boot
```

![The touch screen: standby, recording, setup, scene and take](img/touch-screen.png)

- It shows only what is needed on set: the state and take, the timecode, a level per mic, and a yellow bar when something is wrong. Files, events and device details are in the web GUI.
- **REC** starts with a tap, **STOP** needs a one-second hold. **SETUP** (not during a take) has scene and take, the inputs, low cut and noise cancelling of the DJI mics, BLE timecode, the frame rate, and an info page with the IP address, the web GUI's address and PIN, processor, temperature, memory and recording time left.
- The first touch starts the calibration: touch four crosses. It is kept in `~/.config/wildtrack/touch.toml`. If the touch is ever so far off that no button works, hold any spot for 8 seconds in standby to calibrate again.
- While the Pi starts, the screen stays blank until its driver is there (about 11 seconds), then shows a boot screen until Wildtrack runs. How far it is, is estimated from the previous start.
- **Switch off** (SETUP, second page; hold for a second) shuts the Pi down properly. Wait 15 seconds before you unplug it. `gui on` gives the recorder's user the right to do that, and only that; run it again after updating from a version without this button.
- Movement not smooth? `install --speed 20` and a reboot raises the SPI clock (32 was too fast for the screen this was tried on; give `--rotate` again too if you used it). If the picture then shows wrong colours, stripes or stays white, go back with `install --speed 16`.
- Red looks blue? The overlay was installed by an older `pi-display.sh`: copy the new one over, run `install` again and reboot.
- `gui off` gives the screen back to the text console, `remove` turns it off. Upside down? `install --rotate 270`, reboot, and calibrate again.
- Do not use the `LCD-show` scripts sold with these screens: they are for a Raspberry Pi and overwrite boot files.
- The fonts in the program are DejaVu Sans, free to embed (Bitstream Vera licence).

## 5. Tonight's test plan

Run these on the Pi, over SSH, in order. Each step maps to a deliverable.

| Step | Command | Expect |
|---|---|---|
| D1: devices | `arecord -l` and `wildtrack devices` | The DJI receiver and the RK809 card are listed; `wildtrack devices` finds the DJI receiver. |
| D1: UI | `wildtrack --demo` | The dashboard works over SSH, in a terminal of at least 80×24. |
| D4: DJI | `wildtrack dji --watch` | Prints `STEREO … asked to switch to stereo` and then `now in stereo` (or it is already stereo). Shows TX names and battery. Unplug and replug to see it re-applied. |
| D3: capture | `wildtrack capture -d <DJI name> -b 128 -s 60` | Tap each mic: TX1 moves ch1, TX2 moves ch2. The run ends `CLEAN`. |
| D2: LTC chain | `arecord -D plughw:<rk809>,0 -f S16_LE -r 48000 -c 2 -d 20 tc1.wav` then `wildtrack ltc tc1.wav` (try `-c 2`) | LOCK, the TC-1 timecode, the right fps. Peak level roughly −30 to −10 dBFS. |
| D5: live LTC | `wildtrack capture -d <rk809> --ltc 1` | LTC timecode every second that matches the TC-1 display. |
| D6: live UI | `wildtrack --audio-device <DJI> --ltc-device <rk809> --ltc-channel 1 --buffer 128` | Meters move, LTC shows LOCK; pulling the TC-1 cable gives FREE with a timecode that keeps running. The opening events name each input with its id and sample format (`I24` or `I32`, not `I16`), and there is no `no real-time priority` warning. |
| D6: SSH drop | Start a take, close the terminal window, log in again, `tail ~/.local/state/wildtrack/events.log`, then `pkill wildtrack` | `Screen lost: recording goes on`, and after the `pkill` a `STOP` line; the file is complete. |
| D10: record | In the live UI press `r`, talk into both mics for ~20 s, press `r` again (add `--rec-dir` for the SD card or stick) | `STOP T001_…wav: N frames` in the events. |
| D10: redundancy | Run with two `--rec-dir` (SD + stick or NVMe), press `r`, pull the SD card after ~10 s, wait, press `r` | `Destination … failed` and `Take continues on 1 destination`; the other file is complete and the pulled one plays up to the pull. |
| D10: input lost | During a take, unplug the DJI receiver, wait for `INPUT LOST`, plug it back in | The take is closed and a new take starts by itself when the receiver is back. Press `r` while waiting to cancel that. |
| D10: Resolve | Copy the take to the Mac, import it into DaVinci Resolve next to Ninja V footage of the same moment, then *Auto Sync Audio → Based on Timecode* | The clip's start TC matches the event log; it lines up with the video. Track names come from the TX names. |
| D3: long run | `wildtrack capture -d <DJI> -b 128 -s 1800` | 30 minutes, `CLEAN`. If not, try `-b 256`. |
| D16: own wifi | Over the cable: `sudo ./pi-wifi.sh check`, then `on --country NL`; start the live UI with `--web 192.168.4.1:8080` | `check` ends with `access point mode is offered`, `status` shows channel 36 or 44. The phone joins and the page is live. With a take running, watch the events for lost audio. |
| D16: wifi and BLE | With the wifi on, run `wildtrack ble scan` | The UltraSync BLUE still shows up: wifi and Bluetooth probably share one chip. |
| D7: BLE | `wildtrack ble scan`, then `wildtrack ble dump <name or address>` | The UltraSync BLUE shows up; save the dump output for `docs/ultrasync-ble.md`. |

For `-d` / `--audio-device` / `--ltc-device`, give the device's **id** as `wildtrack devices` prints it (for example `hw:CARD=Receiver,DEV=0`, or just its start `hw:CARD=Receiver`), or any part of its name. On Linux one card shows up several times under the same name (`hw:`, `plughw:`, `sysdefault:`, …); only the id tells them apart, and a name picks the first one listed. Use the `hw:` id. If its only format is packed 24-bit, which the audio library cannot open (the DJI receiver), Wildtrack uses the `plughw:` device of the same card by itself. If it offers 16-bit only (the events say so), use the `plughw:` id of the same card: ALSA then converts packed 24-bit, which the audio library cannot open directly.

## If something fails

- **`no USB permission` for the DJI receiver:** run `pi-setup.sh` again, log out and back in, and replug the receiver.
- **Drops or gaps in `capture`:** use a bigger buffer (`-b 256`), and check `ulimit -r`. Without RT rights the audio thread runs at normal priority.
- **`no real-time priority` in the events:** log out and back in after `pi-setup.sh`; check `ulimit -r` (95) and `groups` (`audio`).
- **The own wifi does not start:** `journalctl -u NetworkManager -u wpa_supplicant -n 60`, and `sudo ./pi-wifi.sh on --band 2.4` to rule out 5 GHz. If `check` says the driver does not offer access point mode, a USB wifi adapter that does can be used with `--interface`.
- **LTC not found:** check the channel (`-c 1` or `-c 2`) and the level. On a mic input, LTC from the TC-1 `A-OUT` may need a lower mic gain in `alsamixer`.
- **LTC not found, only noise on the mic input (peaks around −45 dBFS):** the TC-1 cable has a 3-pole (TRS) plug. Plugged straight into the Base Board's 4-pole (TRRS) headset jack, its tip lands on the headphone output and its sleeve grounds the mic contact, so no LTC gets in. Pulling the plug part way out can make contact, but a bump undoes it. Put a TRRS headset splitter (CTIA) in the jack and the TC-1 cable in its mic socket. Set the TC-1 output to audio (mic level), not L. To check, `wildtrack capture -d rk809 --ltc 1` should show peaks of roughly −30 to −10 dBFS and a timecode every second.
