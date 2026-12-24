# Diagnostic logging (temporary)

For chasing freezes and unexpected keyframes. Off by default; costs nothing
when off. Everything lives in `crates/diag` (host) and `web/js/diag.js`
(browser) plus `diag!` / `diag?.` call sites, so it can be removed with a grep.

## Turning it on

Host, any of:

- From a terminal: `$env:WS_DIAG = 1; .\target\release\ws-host-gui.exe`
  (quit the running tray app first)
- Tray app or the web-stream service: create an empty file `ws-diag.on` next
  to the exe that runs the stream (`target\release\` for the tray app built by
  `update.ps1`, `C:\Program Files\web-stream\` for the service), then restart
  it. Delete the file to turn it off.

The log is `ws-diag-<unix seconds>.log` next to that exe (the temp folder if
that isn't writable). The normal log says `WS_DIAG on: diagnostic log at ...`.

Browser: open the page with `?diag` (for example `https://host:8443/?diag`),
connect, reproduce, then Settings > Save diag log.

## A useful run

1. Turn both on and connect. Leave the desktop still for ~5 s.
2. Drag a window around for ~20 s, until a freeze or keyframe shows.
3. Stop dragging, wait ~5 s, save the browser log, quit or disconnect.
4. Send both files (the host one is usually a few MB a minute).

## Host lines

`<unix ms> <host ms> <kind> <fields>`

| kind | what it says |
|---|---|
| `dxgi` | Desktop Duplication delivered an image: gap since the last, `acc` updates folded into it (>1 means DWM produced frames we missed), convert time |
| `frame` | One encode, logged as it comes out of the encoder: `idr`, `why` (requested by the transport or the start/a hand-off drop), `intra`/`repair` after invalidation, `repeat` (idle re-encode), size, `held_ms` capture to into the encoder, `enc_ms` into the encoder to out (including any wait behind the frame before it), `out` (`sent`, `full` = the hand-off channel to the transport was full) |
| `handoff` | The frame reached the host's forwarding task, `since_enc_ms` after encode |
| `send` | The transport loop wrote it: result (`Sent`, `Late`, `Broken`, `Skipped`), `since_enc_ms`, `batch` frames taken at once, the pacer queue's age/bytes/packets before the write |
| `late_drop`, `broken_drop`, `video_queue_drop` | A frame did not go out, and why |
| `frames_lost`, `keyframe_needed` | What the transport asked the encoder for, and the cause (`browser`, `repair_timed_out`, `keyframe_lost`, `connected`, ...; `suppressed` = within 300 ms of the last ask) |
| `browser_keyframe_request` | PLI/FIR from the browser |
| `cap_cmd` | The capture thread got a keyframe, recover (invalidated or not) or bitrate command, or heard a frame was `lost` on the way out |
| `bwe`, `encoder_bitrate`, `transport_stats`, `video_egress` | Bandwidth estimate, encoder rate changes, and once-a-second totals (NACKs, PLIs, loss, RTT) |
| `probe_hold` | Bandwidth probes stopped because the estimate covers the ceiling, or started again |
| `loop_timer_late` | The transport's timer fired more than 4 ms late (pool busy or coarse timer) |
| `media_slow_event` | The media task took over 5 ms on one event, holding up those behind it |
| `send_drop` | The socket refused a packet |

## Browser lines

`<unix ms> <page ms> <kind> <json>`: `video` (inbound counters every 250 ms:
frames, drops, keyframes decoded, freezes, NACK/PLI counts, loss), `audio` (the
same for sound: gaps filled, packets discarded and lost, stretching, buffer
time), `decoder` (on change; a switch to a software decoder is a clue),
`frame_gap` (no new frame shown for over 50 ms), `pair` (RTT), `host_stats` (the
host's once-a-second `videoStats`).

Line the two up by wall-clock time; the machines' clocks may differ by a
little, so anchor on a keyframe (`frame idr=true` on the host,
`keyFramesDecoded` going up in the browser).

## Sound, in the normal host log

Always on, and the only trace on the PC of a crackle heard on a phone. The
browser reports its sound counters once a second (the `audio` part of
`clientStats`), as long as it receives video; the host writes a line when a
report had a gap filled, a packet discarded, or more than 30 ms stretched and
squeezed, at most one per 5 s, and one line when the browser disconnects:

```
sound in the browser: gaps or stretching seconds=2 events=3 concealed_ms=45 silent_ms=0 discarded=4 redundant_s=0 lost=0 inserted_ms=12 removed_ms=6 buffer_ms=58
sound in the browser: whole session seconds=612 events=5 concealed_ms=80 silent_ms=10 discarded=6 redundant_s=31 lost=1 inserted_ms=140 removed_ms=155 buffer_min_ms=41 buffer_avg_ms=57 buffer_max_ms=96 first_trouble_s=2 last_trouble_s=388
sound in the browser: it reported no audio counters
```

- `seconds`: what the figures cover. The first kind counts from the last such
  line, or from the report before the trouble if all was well since. Far more
  than 5 means the page slept, for example on a locked phone.
- `events`, `concealed_ms`: gaps filled with made-up sound, `silent_ms` of it
  silence.
- `discarded` with no `lost`: packets came too late or with wrong timestamps.
  `lost`: the network dropped them; it can read slightly high, as a packet that
  arrives after all is not taken off again. Neither: the buffer ran empty, or
  the timestamps jumped ahead. A `buffer_ms` in the hundreds points to the
  timestamps (about 1000 at 192 kb/s with 10 ms frames before they were fixed),
  but a small one doesn't rule them out: at 510 kb/s with 20 ms frames it stayed
  around 50.
- `redundant_s`: how much of `seconds` had redundant audio, which the host turns
  on for a lossy link, with the two reports after it. The host then sends
  packets twice and the browser counts the copies it doesn't need as discarded,
  so `discarded` leaves that time out: a 0 says nothing if `redundant_s` is as
  long as `seconds`.
- `inserted_ms`, `removed_ms`: sound stretched or squeezed to steer the buffer;
  it can click without any `events`.
- `first_trouble_s`, `last_trouble_s`: seconds after `browser connected`;
  missing if there was none. Any other missing figure is one this browser
  doesn't report, not a 0.
- `it reported no audio counters`: the page is an older one, game audio is off,
  no video came, or the session was too short for two readings, a second apart.

No trouble here doesn't prove the sound was clean: faults in the captured sound
or after the browser's buffer (the speaker, Bluetooth, the iPhone's microphone
mode) don't show.
