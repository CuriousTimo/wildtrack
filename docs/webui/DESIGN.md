# Web GUI: design

Status: proposal. Nothing here is built except the mockup, [mockup.html](mockup.html): open it from disk, no server needed. Statements marked **(unverified)** were not checked.

The web GUI shows the same state as the terminal UI, in a browser on a phone, tablet or laptop on the same network. It is a second front end, not a replacement.

## 1. What it has to do

You are on set, holding a boom or a camera, with one hand free. Three questions matter, in this order:

1. Are we recording?
2. Is the timecode right?
3. Is there sound on each mic?

Everything else is detail for when something is wrong. This gives four rules:

- **One page, no tabs or menus.** The three answers are on the first screen. Details are below on a phone, beside it on a laptop.
- **Starting is one tap, stopping is a one-second hold.** A missed start loses the moment and an unwanted start costs disk space, but an accidental stop loses the take.
- **Old data never looks live.** Without fresh data the timecode turns to dashes and the meters go blank.
- **Shape and words first, colour second.** Sun washes colour out, and not everyone sees it.

## 2. Layout

**Phone, top to bottom**

| Block | Content | Notes |
|---|---|---|
| Top line | Name, link state with round-trip time, Sun/Night switch | |
| State | `STANDBY`, next take / `REC`, take, elapsed time | Stays at the top while scrolling |
| Alerts | Only when something is wrong | Pushes the content below it down; the controls do not move |
| Timecode | Master timecode, full width; source, fps, lock | Digits about 75 px high on a 390 px wide phone |
| Levels | One bar per channel: RMS, peak, peak hold, CLIP | LTC input is a thinner bar: it is a check, not sound |
| Details | Recording to, timecode sources, devices, events | Scroll |
| Controls | `MARK`, `REC` / `STOP` | Fixed at the bottom, in reach of a thumb |

**Laptop (1000 px and wider):** state, timecode, levels and controls on the left; details and the event log on the right. Everything fits in 1280×800 without scrolling the page. A phone on its side gets a compact phone layout; the levels then need a scroll.

**Keys on a laptop:** `R` starts, holding `R` stops, `M` marks. These are the terminal UI's letters.

## 3. Visual language

| Meaning | How it looks |
|---|---|
| Recording | Solid red block, the word `REC`, and a red frame around the whole screen. Red is used for nothing but recording |
| Standby | Outline only |
| Needs attention | Yellow with black hazard stripes, plus a sentence. Warnings and errors share it; the words tell them apart |
| Fine | No colour at all |
| Not known | Hatching and dashed outlines |

- **Sun** is black on white with thicker lines. **Night** is light on true black. The page follows the device setting until the user switches.
- The timecode uses its own tall, narrow digits, drawn in the page, so eleven characters fill a phone's width.
- Channel levels have no green/yellow/red zones. A hatched area marks −6 dBFS and up, and the peak-hold marker gets wider and yellow there.
- All assets are inside the binary. The page loads nothing from the internet.

## 4. States and errors

| Situation | What the page shows |
|---|---|
| LTC lost, BLE locked | Alert "LTC lost"; the master switches to BLE, as `Snapshot::master()` does. The LTC row shows `FREE` and for how long |
| Both sources lost | `FREE`, hazard tape under the digits, alert that the clock drifts |
| No timecode at all | Dashes; alert that a new take gets the recorder's clock time |
| BLE lost, LTC locked | No alert, only the source and device rows change: the master is not affected |
| DJI receiver unplugged | Alert, hatched meters. If a take was running: "T004 stopped by itself at …", until dismissed |
| One destination failed | Alert naming it and what the take still goes to. After STOP: "T004 is incomplete on …" |
| REC refused | "Not done" with the recorder's reason |
| No answer to a command | "No answer from the recorder", after 2.5 s. The button never claims success before the recorder confirms |
| Link lost | See section 5 |

Losing the audio input **ends the take** today (`live.rs`, after a 1 s stall). The mockup shows that behaviour. `--demo` differs: there the take keeps running.

**Stopping.** The hold takes 0.9 s. The state block at the top fills along with the button, because the thumb covers the button. Sliding off cancels, and a short press explains itself. Assistive technology, which cannot hold, gets press twice within 4 s.

## 5. Live transport

### WebSocket or SSE

| | WebSocket | SSE + POST |
|---|---|---|
| Direction | Both ways on one connection | Down only; commands need separate requests |
| Order of command, answer and state | Guaranteed on one connection | Has to be matched up by id |
| Round-trip time, needed for the timecode clock | Ping on the same connection | Separate requests |
| Reconnect | We write it (small) | Built into the browser |
| Several tabs | No practical limit here | Six connections per browser and host without HTTP/2 ([MDN](https://developer.mozilla.org/en-US/docs/Web/API/EventSource)) |
| Debugging | Needs a tool | `curl` works |

**Recommendation: WebSocket, with JSON.** Commands and state in one ordered stream is what makes STOP trustworthy. Both run over TCP, so both stall on bad wifi in the same way.

### Messages

| Message | When | Size in the mockup |
|---|---|---|
| `hello` | On connect: protocol version, boot id, full state, last 200 events | a few kB to tens of kB |
| `state` | At once on a change, and every second | 1.6 kB |
| `meters` | 20 times a second | 0.1 kB |
| `event` | When it happens, with a rising id | 0.1 kB |
| `ack` | Answer to a command: ok, or the reason | |
| `ping` / `pong` | Every 5 s, three quick ones after connecting | |

That is roughly 4 kB/s per browser. A binary format is not worth it.

```json
{"type":"meters","t":5012345.6,"ch":[[-21.4,-14.2,-9.8,0],[-55.0,-49.1,-31.0,0],[-19.8,-16.8,-16.8,0]]}
{"type":"state","t":5012345.6,
 "snap":{"recording":{"take":4,"elapsed_ms":15400},"next_take":4,"channels":[],"ltc":{},"destinations":[]},
 "extra":{"tc":{"ltc":{"frames":910814.3,"at":5012345.6,"drop":false}},"free_ms":{"ltc":null,"ble":null},"take_end":null}}
{"cmd":"stop_record","take":4,"id":17}
{"type":"ack","id":17,"ok":true}
```

A meter entry is RMS, peak, peak hold and clip. `snap` is `Snapshot` with its own field names, shortened here. `t` is the recorder's monotonic clock in ms.

### Smooth timecode

Sending 25 timecodes a second would look jerky on wifi. Instead the recorder sends an **anchor**: "at recorder time `at`, the position was `frames`, at this rate". The browser works out the current frame for every screen refresh.

- It learns the recorder's clock from ping/pong and trusts the fastest of the last 12.
- The remaining error is at most half that round trip: 10 ms on a 20 ms link, under half a frame at 25 fps. Screen delay comes on top. **The page is for checking, not for filming as a slate.**
- The page counts on for at most 1.5 s without a message.

### Losing and regaining the link

- Messages arrive 20 times a second, so **1.5 s of silence means lost**. The page then says "No connection to the recorder", dashes the timecode, blanks the meters, hatches the state block with "was REC T004, 0:12 ago", and disables the buttons.
- It says the take "should still be" recording: it cannot know. That sentence only holds if a lost browser never affects a take, which section 6 requires.
- It retries every second, and at once when the page becomes visible again. Phones freeze background pages, so old data must be refused after waking: after a gap only a full `hello` counts.
- **Commands are never queued.** A STOP arriving 20 s late could hit the next take.
- After reconnecting it says what changed: "T004 kept recording" or "T004 has ended". A new boot id means the recorder restarted.

## 6. Fit with the existing code

### What has to change first

**Today the screen drives the recording.** `tui::run` calls `source.snapshot()`, `Live::tick` runs inside it, and that tick empties the 2 s capture ring and hands audio to the file writers. If drawing blocks for longer than the ring lasts, for example on a stalled SSH session **(unverified on hardware)**, samples are dropped. A web server must not be attached to that loop.

1. **An engine thread owns `Live` or `Demo`** and ticks every 40 ms, whether or not anyone is watching. This is also what `--headless` needs.
2. **It publishes copies.** After each tick it replaces the latest state in a `tokio::sync::watch` channel (or `Arc` swap). Readers take the latest and skip the rest. Events go in separately, so the 200-entry log is not copied 25 times a second.
3. **The TUI keeps its code.** A small `Remote` type implements `Source`: `snapshot()` returns the latest copy, `command()` sends to the engine through a bounded queue.
4. **The web server runs on its own thread** with a single-threaded tokio runtime, as the BLE client already does.

```
audio callback -> ring -> engine thread -> writer threads -> disks
                              |  ^
                 latest state |  | bounded command queue
                              v  |
                         TUI, web, display
```

### Never affecting audio

- The audio callback is not touched. It knows nothing of the web.
- The engine never waits for a front end. It overwrites the latest state and drains commands without blocking.
- A slow browser gets fewer updates, never a growing queue; one that cannot take a message for 5 s is dropped. At most 8 connections.
- The web thread runs at lower priority than the engine. If it fails, the engine logs an event and carries on.
- **Stopping blocks the tick today:** `finish_take` waits for each writer to finish and sync. On a slow card that eats into the 2 s ring and would make every page report a lost link. The wait should move off the engine thread.
- Test: a 30-minute take with 8 browsers, one of them on a throttled link, must show zero drops and gaps on the Orange Pi.

### Commands

`ToggleRecord` is unsafe with more than one screen: two people pressing STOP together would stop and start again. The web needs `StartRecord` and `StopRecord { take }`, refused when that take is not running, and an answer back. The TUI can keep its toggle. `SimulateFault` is not offered over the network outside `--demo`.

### What `Snapshot` lacks

| Needed | Why |
|---|---|
| Timecode as fractional frames + time + drop-frame flag | `Timecode` is whole frames; drop-frame is not in `TcSource` |
| Freewheel duration per source | To judge drift |
| How the last take ended, and which destinations failed | Only in the event text today; the failed state is gone after STOP |
| Lost samples and gaps | Counted in `capture::Stats`, but not shown while recording. The most important missing warning; **not in the mockup** |
| Event id, boot id | To notice missed events and restarts |

`Recording::started` is an `Instant`, which cannot be sent; it goes out as elapsed ms. Better to use separate message types for the network than to put `serde` on `Snapshot`, so internal changes do not break the page.

Two existing limits show up here too: marks only go to the event log, not into the file, and a missing card looks writable when its mount point is an ordinary folder (see PI-SETUP.md).

## 7. Crates

Versions and licences come from the crates.io API on 2026-12-23. All of them can be used in a GPL-3.0-or-later program. The licences of indirect dependencies were not checked **(unverified)**; run `cargo deny` before merging.

| Crate | Version | Licence | Verdict |
|---|---|---|---|
| `axum` (feature `ws`) | 0.8.9 | MIT | **Recommended.** Page, WebSocket and login in one, on the tokio we already use. Adds `hyper`, `tower` and more |
| `tokio-tungstenite` | 0.30.0 | MIT | Smaller, but does not serve the page; we would write HTTP handling ourselves |
| `warp` | 0.4.4 | MIT | Does the same as axum; no reason to prefer it |
| `tiny_http` | 0.12.0 | MIT OR Apache-2.0 | No tokio, one thread per client; last release 2022 |
| `serde` + `serde_json` | 1.0.230 / 1.0.157 | MIT OR Apache-2.0 | Needed for JSON. `serde` is already in `Cargo.lock` |
| `subtle` | 2.6.1 | BSD-3-Clause | Comparing the PIN or token safely |
| `mdns-sd` | 0.23.1 | Apache-2.0 OR MIT | Optional: a `wildtrack.local` address. Avahi on the system can do it too |
| `rustls`, `rcgen` | 0.23.49 / 0.14.12 | Apache-2.0 OR ISC OR MIT; MIT OR Apache-2.0 | Only if we serve HTTPS |

The page itself is one file, built in with `include_str!`. No JavaScript framework, no build step. The effect on binary size, build time on the Pi and memory use is **unverified**.

## 8. Security

On shared wifi anyone can find the recorder's address. The risks, worst first: someone stops a take, someone starts takes until the disk is full, someone reads names and levels.

**Proposal**

- Off by default; `--web` switches it on. It can be bound to one network interface.
- **Everyone needs a PIN**, shown in the terminal UI and later on the hardware display. It buys a token in an `HttpOnly`, `SameSite=Strict` cookie. Wrong attempts are slowed down.
- **Two roles:** *watch* and *control*. A director can watch without a STOP button.
- The event log records which device started, stopped or marked.
- The server checks `Origin` and `Host` on the WebSocket, so a website open in the same browser cannot press STOP.
- Device names are escaped in the page and requests are limited in size.

**Plain HTTP is not safe on an open network:** the cookie can be read and reused. The options:

| Option | For | Against |
|---|---|---|
| Recorder makes its own wifi with a password | Simple; works without any other network | Phone loses internet; whether the board's wifi can do it well is **unverified** |
| Web only through an SSH tunnel or WireGuard | Strong, nothing to build | Clumsy on a phone |
| HTTPS with our own certificate | Works on any network | Browser warnings until the certificate is installed on each device |

**HTTPS affects more than safety:** a page may only keep the phone's screen awake in a secure context ([MDN](https://developer.mozilla.org/en-US/docs/Web/API/Screen_Wake_Lock_API)). Over plain HTTP the phone locks after its normal timeout.

**Recommendation:** own wifi with a password, plus the PIN, for the first version.

## 9. Decisions (owner, 2026-12-23)

1. **Network:** the recorder makes its own wifi with a password, and the page asks for a PIN. No existing or open networks in the first version, so plain HTTP is acceptable. Whether the board's wifi can run an access point well is still unverified.
2. **Who may stop a take:** anyone with the PIN. No separate watch and control roles.
3. **Hold to stop:** about one second.
4. **Start:** a single tap.
5. **Lost audio input:** as the recorder does now: the take ends, and recording resumes in a new take when the input is back.
6. **Order:** the engine-thread change comes first, before any web code.

Left out on purpose: listening in the browser, file download, changing settings and gain.
