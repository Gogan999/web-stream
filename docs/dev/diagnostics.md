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
| `dxgi` | Desktop Duplication delivered an image: gap since the last, `acc` updates folded into it (>1 means DWM produced frames we missed), `convert_ms` the time to issue the convert, `present_ms` from DWM presenting it (the frame info's `LastPresentTime`) to `AcquireNextFrame` handing it over, on the same performance counter. An image that came while the capture thread was busy or asleep waits in there too, so compare it with the display's refresh interval. The first image after an open or a switch can have been up for a long time; -1 = no time |
| `gpu_time` | What the GPU did for one frame, by its own timestamps; about one encoded frame in 10, written a frame or more later (Windows only). `idx` as in `frame`, `copy_us` the desktop copy, `blt_us` the convert (`VideoProcessorBlt`), `slot_us` the copy into the encoder's slot, `work_us` the three together, `wait_us` between the end of the convert and the start of the slot copy (the frame held, or the GPU busy with something else), `slot_gpu_us` when the slot copy started on the GPU's clock, `slot_cpu_us` when it was handed over on the host's (as `submit_at_us` in `frame`). The two clocks have no common zero: only how their difference changes between frames says something. `disjoint=true` = the GPU's clock changed on the way, no times; `error=` a failed read; `unavailable=` no such queries on this GPU. A pass that another program's work interrupts counts that work too, and the encoder's engine is not in here |
| `cursor_send` | A pointer position went to the browser (relative mouse mode): `x` `y` as sent, `since_poll_ms` from the poll that saw it to the data channel taking it, `why` it was sent: `poll` (the pointer moved), or `target` (the display, channel or mouse mode changed) and `retry` (the channel had refused a message), where the reading can be old. The wait for the poll itself, up to 8 ms, is not in it |
| `frame` | One encode, logged as it comes out of the encoder: `idr`, `why` (requested by the transport or the start/a hand-off drop), `intra`/`repair` after invalidation, `repeat` (idle re-encode), size, `held_ms` capture to into the encoder, `enc_ms` into the encoder to out (including any wait behind the frame before it), `out` (`sent`, `full` = the hand-off channel to the transport was full) |
| `idle_repeat` | An unchanged image was encoded again: `n` repeats in a row, `interval_ms` the backed-off gap it waited for (100 ms doubling to 1000 ms, each gap after the first kept under 0.8 of Chrome's freeze threshold `max(3 x avg_ms, avg_ms + 150)`; a new image, keyframe or repair request, loss, or a bitrate cut of 15% or more starts it over), `gap_ms` since the last encode, `avg_ms` the mean of the last 30 encode gaps the cap was computed over (-1 before the first). Any other pending bitrate change on a still desktop goes in with the next repeat, up to 1 s later |
| `pacer_modes` | The capture pipeline started: `hold` how a held frame is released (`fresh` default, `ready`, `old` via `WS_G50_PACER`), `idle_backoff` (`false` via `WS_G50_IDLE=old`), `fps` target |
| `encode_pause` | Encoding stopped (`state=paused`) because the connection dropped and the capture is only kept open for 15 s in case it comes back, or started again (`state=resumed`, `after_ms` since the pause, `image=false` if there was no desktop image to encode yet). `WS_G50_PARK=old` keeps encoding, so neither line appears |
| `handoff` | The frame reached the host's forwarding task, `since_enc_ms` after encode |
| `send` | The transport loop wrote it: result (`Sent`, `Late`, `Broken`, `Skipped`), `since_enc_ms`, `batch` frames taken at once, the pacer queue's age/bytes/packets before the write |
| `late_drop`, `broken_drop`, `video_queue_drop` | A frame did not go out, and why |
| `frames_lost`, `keyframe_needed` | What the transport asked the encoder for, and the cause (`browser`, `repair_timed_out`, `keyframe_lost`, `connected`, ...; `suppressed` = within 300 ms of the last ask) |
| `browser_keyframe_request` | PLI/FIR from the browser |
| `cap_cmd` | The capture thread got a keyframe, recover (invalidated or not) or bitrate command, or heard a frame was `lost` on the way out |
| `bwe`, `encoder_bitrate`, `transport_stats`, `video_egress` | Bandwidth estimate, encoder rate changes, and once-a-second totals (NACKs, PLIs, loss, RTT; `transport_stats` ends with `audio_pkts`/`audio_bytes`, the Opus packets and bytes written since the last one, so digital silence under DTX shows as about 10 packets a second) |
| `loop_timer_late` | The transport's timer fired more than 4 ms late (pool busy or coarse timer) |
| `fine_timer` | The transport took (`held=true`) or let go of 1 ms timer resolution; `scoped=false` means `WS_G50_TIMER=old`, held for the whole run |
| `parked` | Capture kept from a dropped connection stopped by itself and was dropped (`why=stopped`), so the next connection opens its own |
| `media_slow_event` | The media task took over 5 ms on one event, holding up those behind it |
| `send_drop` | The socket refused a packet |
| `g50_switch` | A measurement switch was read: `name=WS_G50_TTFF old=` whether it restores the old start order (logged either way), `name=WS_G50_PARK old=` whether a parked capture keeps encoding (logged either way, the first time a connection's video is parked), or `name=WS_G50_START_KBPS kbps=` the start bandwidth estimate it sets for a connection with no kept one (100 to 50000; logged only when it applies, and anything else is ignored with a warning) |
| `red_gate` | Once per process, the first time a session starts: the audio redundancy (RED) gate in use. `settling_audio` (`false` via `WS_G50_RED=old`: audio loss while the session settles no longer turns RED on, and stats reports without a loss figure change nothing), `on_loss` the loss fraction a report needs to count (`WS_G50_RED_ON_LOSS`, 0 to 1), `on_run` how many such reports in a row turn it on (`WS_G50_RED_ON_RUN`, at least 1), `settling` how many first reports the mixed loss does not count for (`WS_G50_RED_SETTLING`, at least 1), `clear` how many reports in a row without any loss, after settling and with at least 100 packets sent, turn off what audio loss while settling turned on (`WS_G50_RED_CLEAR`, at least 1; 30 or more leaves it to the usual quiet spell). A switch value that does not parse or is out of range is ignored with a warning and the shipped one kept |
| `audio_egress` | An audio stats event from str0m: `nacks`, `packets`, `bytes` sent, `loss` the per-stream fraction, `rtt_ms`, `lost` the browser's cumulative count of audio packets lost from its latest RTCP receiver report (`None` before the first), `max_seq` that report's highest sequence number (it moves when a new report lands, so the gap between moves is the browser's report interval), `report` the stats reports counted so far (below `settling` the session is settling) |
| `red` | RED turned on or off: `on`, `cause` (`report` = a once-a-second stats report, `audio_lost` = the browser's audio loss count while settling), `report` as in `audio_egress`, `loss` the report's mixed loss figure, `lost` the audio loss count |
| `web_mode` | How the web client is served, once per process: `mode=gzip` (gzip when the browser accepts it, strong ETags, `304`s) or `mode=old` via `WS_G50_GZIP=old` (identity bodies, no ETag, as before) |
| `web_req` | One web-client response: `path`, `method`, `status`, `enc` (`gzip` or `identity`), `bytes` the body as sent (compressed size when `enc=gzip`; 0 for `HEAD` and `304`), `mode`. Only the web client's files: the API, `/ws`, `/ca.crt` and the host's own routes (`/admin`) are not logged, so summing `bytes` over a page load gives what it cost on the wire |
| `web_pack` | A file was compressed, the first time it was asked for (again when a `--web-root` file changes): `path`, `src` (`embedded` or `root`), `identity` and `gzip` sizes (`gzip=0` when it isn't sent compressed: PNGs, or files gzip doesn't shrink), `us` the time it took (on a blocking thread; only that first request waits for it) |

## Browser lines

`<unix ms> <page ms> <kind> <json>`: `video` (inbound counters every 250 ms:
frames, drops, keyframes decoded, freezes, NACK/PLI counts, loss), `decoder`
(on change; a switch to a software decoder is a clue), `frame_gap` (no new
frame shown for over 50 ms), `pair` (RTT), `host_stats` (the host's
once-a-second `videoStats`), `cursor_draw` (relative mouse mode: a pointer position,
`x` `y` as the host sent it, was put on the page; `recvToDrawMs` from its message to
then; at most one every 100 ms, and the screen shows it with that frame).

Line the two up by wall-clock time; the machines' clocks may differ by a
little, so anchor on a keyframe (`frame idr=true` on the host,
`keyFramesDecoded` going up in the browser).

## Summaries

`web/test/hardware/diaglog.mjs` reads both logs. `hostCounters(parseLog(text), from, to)` counts a
window of the host's (Unix ms), with these latencies among them (`p50`, `p95`, `p99`, `max`):

- `presentToAcquireMs`: DWM's present to capture having the image.
- `gpu`: the `gpu_time` lines joined with their frames. `workMs` is what the GPU did,
  `totalMs` capture to encoded, `notWorkMs` the difference; `queueMs` is how much longer than the
  quickest frames before and after it the slot copy waited to start (a steady drift between the two
  clocks is taken out), and `encodeMs` runs from the end of that copy to the encoder's completion
  event. A wait every frame has is in `encodeMs`, not in `queueMs`.
- `cursorSendMs`: the host's part of the cursor latency.

`cursorLatency(hostLog, browserLog, from, to)` gives the whole of it, from the host's poll to the
browser's drawing, with its parts. It matches positions by wall-clock time, to about 1 ms, so run
both on one PC or sync their clocks first.
