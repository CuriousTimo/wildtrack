# UltraSync BLUE over BLE

How wildtrack gets timecode from a Timecode Systems UltraSync BLUE, how we found out, and the check that it runs in sync. The code is in `src/ble_tc.rs`. Everything here was measured on 2026-12-23 with a BLUE (`Blue0393`) and the Orange Pi CM4.

## What we found, step by step

1. **GATT table.** `wildtrack ble dump` listed the custom service `9383b854-…` with its characteristics (see the table below). Without pairing, the BLUE sent 8 frame count notifications and then stopped.
2. **Pairing by trial.** We wrote the 4 bytes `"WTRK"` to the five write-only characteristics. "WTRK" then showed up in the BLUE's Bluetooth search. Once it was chosen there, the BLUE kept it as a known device. After that it dropped any connection that did not write the ID within seconds, and it kept connections that did. Writing to `b41d8bd4` alone was enough to stay connected.
3. **Frame count.** The notification on `9383b110-…-bb31-…` is a u16 LE frame count, sent once a second at 25 fps. Read as timecode, it matched the BLUE's display apart from a lag. With the BLUE paired, the count keeps streaming even when the Bluetooth menu is closed.
4. **The lag.** Photos of the BLUE next to wildtrack showed wildtrack **29–30 frames behind**. That lag was not ours:
   - btmon and dbus-monitor showed the notifications reach BlueZ and D-Bus within **1–5 ms**, about once a second with ±25 ms spread;
   - the TUI recomputes the timecode every 20 ms, and the web GUI runs its own clock in the browser;
   - the frame within the second at which the count is sent shifted during the evening, from 08 to 22. A fixed offset would therefore be wrong.

   The count itself is old when it is sent.
5. **Reading the count does not help.** A read of `9383b110-…-bb31-…` always returns `00 00`. The other notify characteristics stayed silent, even while paired.
6. **A working client.** A timecode app that stays in sync with the BLUE was captured on a Mac with PacketLogger. Apple's Bluetooth logging profile for macOS has to be installed first, or PacketLogger records nothing. The capture showed the missing parts: a client ID, an accept step, and a 16-byte timecode state that is read at every notification. The sections below describe what that capture showed.

## Characteristics

All of them are in service `9383b854-8bee-11e7-bb31-be2e44b06b34`.

| UUID | Access | Use |
|---|---|---|
| `9383b110-…-bb79-…` | read | BLUE name, `"Blue0393    "` |
| `ce8dadf8-b7e0-4d9e-94cd-43f84803b361` | read | BLUE ID, `04 cf 6b 18`. It reads zero while the BLUE decides on a new client. |
| `e751da25-85b1-46d4-aec4-5a0ee396670d` | read | `04 00`, meaning unknown |
| `b41d8bd4-a042-4fb4-9509-9bd3036d1ea2` | write | client name in ASCII (up to 12 bytes, NUL-terminated in the capture; wildtrack writes `"WTRK"`) |
| `385a8147-e59c-4657-ab1a-c20b4ebb7b95` | write | client ID, 4 bytes |
| `9383b110-…-bb31-…` | notify | u16 LE frame count, once a second |
| `e3366e3f-9115-417f-9081-6daeee0788f2` | read | timecode state, 16 bytes |
| `e107c6d9-d610-44e1-9cba-17fad3f4b9d7` | write | `63 00 00 00` after each state read, meaning unknown |
| `7c712e15-6378-439f-a706-d8fd0d9c70de` | read | always reads `00 00 00 00` |

## Sequence

On connect, the client does these steps in order:

1. Read the name and the BLUE ID, then read `e751da25`.
2. Write the client name, then the client ID.
3. Poll the BLUE ID every 200 ms. It reads zero until the BLUE accepts the client, then it reads its own ID again. This took about 3.7 s in the capture.
4. Subscribe to the frame count notifications.

The first time the BLUE sees a new client, the client shows up in its Bluetooth search. Choose it there, and the BLUE keeps it as a known device.

At every notification, the client then:

1. Reads `e3366e3f` (about 60 ms after the notification).
2. Writes `63 00 00 00` to `e107c6d9`.
3. Reads `7c712e15`.

## Timecode state

```
35 08 01 0c 1d 0a 00 00 00 00 a4 a8 81 18 02 3c
      HH MM SS FF             count
```

- Bytes 2–5 hold the timecode H/M/S/F, in binary (01:12:29:10 here). wildtrack uses this value: it is the default `--ble-layout`, `h=2,m=3,s=4,f=5`.
- Bytes 10–11 hold the same u16 count as the notification (`a8a4`, which is 01:12:28:08 after its 16-bit wrap).
- In all 20 captured cycles, the count was exactly 27 frames behind H/M/S/F. That gap is most of the lag from step 4.
- Unknown: byte 0 (different every read), byte 1 (always `08`), bytes 12–13 (always `81 18`) and bytes 14–15 (they vary, possibly a checksum).

## Sync check

Four photos were taken on 2026-12-23. Each one shows the BLUE's display, wildtrack's web GUI and wildtrack's TUI over ssh at the same moment, with the reference app next to them.

| Photo | BLUE | Web GUI | TUI (ssh) | Reference app |
|---|---|---|---|---|
| 1 | 01:20:17:17 | :18 | :16 | :18 |
| 2 | 01:20:21:15 | :15 | :13 | :16 |
| 3 | 01:20:28:22 | :22 | :21 | :23 |
| 4 | 01:20:37:15 | :15 | :13 | :15 |

- The web GUI is within 1 frame of the BLUE.
- The TUI is 1–2 frames behind. It is drawn on the CM4 and passes through ssh and Terminal before it reaches the screen.
- A photo is only accurate to about 1 frame.

![Photo 1](img/ble-sync/sync-1.jpg)
![Photo 2](img/ble-sync/sync-2.jpg)
![Photo 3](img/ble-sync/sync-3.jpg)
![Photo 4](img/ble-sync/sync-4.jpg)

## Open

- Once, the first connection attempt failed with `ATT error: 0x80` and the retry succeeded. A second client was connected to the BLUE at the same time.
- The meaning of `63 00 00 00`, of `e751da25`, and of the unknown bytes in the timecode state.
