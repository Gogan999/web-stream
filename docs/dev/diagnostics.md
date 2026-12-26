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

As a service, web-stream is two processes with a normal log each (where they are:
[Windows service](../guide/windows-service.md)). `host.log` is the part on the
screen: capture, encoder, sound, input and the stream summary below.
`network.log` is the part that talks to the browser, and so has what the
transport says, such as a restarted bandwidth estimator. With `ws-diag.on` there
is one diagnostic log, that of the part on the screen: the network part, kept to
its own folder, can create one in neither place. So the transport's diagnostic lines (`bwe` and those
that start with it, `transport_stats`, `video_egress`, `probe`, `red_gate`,
`audio_egress`, ...) come only when a single process hosts, from the tray app or
a terminal.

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
| `dxgi` | Desktop Duplication delivered an image: gap since the last, `acc` updates folded into it (>1 means DWM produced frames we missed), `convert_ms` the time to issue the convert, `direct` whether the captured image was converted without copying it first, `in_slot` whether the result went straight into the encoder's input texture. Both `true` is one full-frame GPU pass; each `false` adds one (`WS_G50_PASSES=old` makes both `false`; Media Foundation encoders always have `in_slot=false`); `present_ms` from DWM presenting it (the frame info's `LastPresentTime`) to `AcquireNextFrame` handing it over, on the same performance counter. An image that came while the capture thread was busy or asleep waits in there too, so compare it with the display's refresh interval. The first image after an open or a switch can have been up for a long time; -1 = no time |
| `gpu_time` | What the GPU did for one frame, by its own timestamps; about one encoded frame in 10, written a frame or more later (Windows only). `idx` as in `frame`, `copy_us` the desktop copy, `blt_us` the convert (`VideoProcessorBlt`), `slot_us` the copy into the encoder's slot, `work_us` the three together (a pass that `dxgi` says was left out, by `direct` or `in_slot`, has about 0, and with `in_slot=true` so has `wait_us`), `wait_us` between the end of the convert and the start of the slot copy (the frame held, or the GPU busy with something else), `slot_gpu_us` when the slot copy started on the GPU's clock, `slot_cpu_us` when it was handed over on the host's (the clock of `submit_at_us` in `frame`). `in_slot=true` = this image was converted straight into the encoder's texture, so there was no slot copy and `slot_cpu_us` is when the convert was handed over; the frame can be held for a while between that and its `submit_at_us`. The two clocks have no common zero: only how their difference changes between frames says something. `disjoint=true` = the GPU's clock changed on the way, no times; `error=` a failed read; `unavailable=` no such queries on this GPU. A pass that another program's work interrupts counts that work too, and the encoder's engine is not in here |
| `cursor_send` | A pointer position went to the browser (relative mouse mode): `x` `y` as sent, `since_poll_ms` from the poll that saw it to the data channel taking it, `why` it was sent: `poll` (the pointer moved), or `target` (the display, channel or mouse mode changed) and `retry` (the channel had refused a message), where the reading can be old. The wait for the poll itself, up to 8 ms, is not in it |
| `convert_direct_refused` | The driver refused to convert the captured image itself, with the `error`; it is copied first until the stream is resized or the encoder rebuilt, when the direct way is tried again (so the line can come more than once). A GPU that was reset or removed is not a refusal: that is a `capture_error` |
| `dxgi_lost` | Windows took Desktop Duplication away (lock screen, UAC prompt, mode change), or `WS_G50_FORCE_LOST_EVERY_MS` pretended so. No fields |
| `capture_error` | A GPU or encoder error; the encoder is being rebuilt, or if Windows doesn't list the display right now (a driver reset can hide it), as soon as it does. The fourth within 30 s stops the capture instead |
| `capture_no_display` | Windows has listed no display for 3 s, so capture of `display` has none to move to. It waits for one, looking twice a second, and the browser keeps the last picture. Once any display is back, the captured one gets 3 s to follow before capture moves to the primary one. Logged once per wait; never with `WS_G50_RECOVER=old`, which stops the capture instead |
| `capture_resize` | The stream size changed to `size`: `in_place` whether the open encoder took it (`false` = a new one is opened, and `ms` leaves that out), `ms` the time until then. `later=true` = the encoder is waiting to be rebuilt, or the GPU was just lost: the size goes to the encoder opened once the display or GPU is back (no `ms`). A line with only `dup_failed=` = the resize worked, but Desktop Duplication did not reopen right after it, with the error |
| `capture_recovered` | The first new image after a `dxgi_lost` or `capture_error`, or after a resize that found the GPU or display gone (`why=fault` with no `capture_error` before it), or after a `capture_resize dup_failed=` (`why=lost` with no `dxgi_lost` before it, timed from the failed reopen): `why` (`lost`, `forced`, `fault`), `ms` since the loss, `reopen_ms` the part until duplication was open again, `tries` how often it was asked for on its own (0 when the encoder rebuild opened it, which only `WS_G50_RECOVER=old` does, and that arm also retries within one try, so compare `ms`, not `tries`). A capture that stopped instead logs none, and the next one starts afresh. `WS_G50_RECOVER=old` restores the earlier waits, and stops the capture when no display is listed |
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
| `bwe`, `encoder_bitrate`, `transport_stats`, `video_egress` | Bandwidth estimate, encoder rate changes, and once-a-second totals (NACKs, PLIs, loss, RTT; `transport_stats` ends with `audio_pkts`/`audio_bytes`, the Opus packets and bytes written since the last one, so digital silence under DTX shows as about 10 packets a second). `encoder_bitrate` ends with `sound`, the kb/s the video leaves of the estimate for game sound (`None` = not counted: game audio is off, or `WS_G50_AUDIO_SHARE=old`) |
| `probe` | Packets went out on the video resend (RTX) streams, or as padding on SSRC 0, since the last stats report. That is where str0m's bandwidth probes show, but answers to NACKs too, so check `nacks` in `video_egress` for the same second; a probe also uses any video and audio sent during it, which is not counted. `pkts` and `bytes` in all (UDP payload; keep-alive padding of up to 120 bytes a packet is left out), `burst_pkts`, `burst_bytes` and `burst_ago_ms` the largest burst (packets at most 10 ms apart) and how long before this line it began, `desired_bps` the bitrate str0m was told to aim for until now (a periodic probe goes at twice that for 15 ms), `bwe_bps` the estimate. So one probe is at most `desired_bps` x 0.03 s / 8 bytes plus a packet and headers. `RUST_LOG=info,str0m::pacer::leaky=trace` puts every probe's own configuration (`Probe start`: kind and target bitrate) in the normal log |
| `bwe_restart` | The bandwidth estimate fell to a fraction of what it was while the link looked healthy (round trip near its smallest, hardly any loss), so str0m's estimator was started over: `bps=` the collapsed estimate, `best_bps=` the best of the last minute, `start_bps=` where the new one starts, `limit_bps=` how far its probes may go, `rtt_ms=`, `rtt_min_ms=`, `loss=`, `wait_s=` the shortest time since the last restart that was allowed |
| `bwe_restart_result` | How that restart turned out, about 2 s later: `result=` `unanswered` (the estimate is still just what the new estimator started from), `recovered` (at least twice the collapsed estimate), `still_low` or `ended` (the connection went down first), `bps=` the estimate then, `was_bps=` the collapsed one, `ms=` since the restart |
| `bwe_blind` | The browser's feedback arrived in two reports in a row, but too late for str0m to use: it remembers the last 1000 packets sent, and those spanned at least 150 ms more than the smallest round trip, so there is a deep queue. Its estimate stands still then whatever the link does, so the estimator starts over from `start_bps=`, a quarter of the `bps=` it had (300 kb/s at least). An outage, or a link that is only long and fast, does not cause it |
| `loop_timer_late` | The transport's timer fired more than 4 ms late (pool busy or coarse timer) |
| `fine_timer` | The transport took (`held=true`) or let go of 1 ms timer resolution; `scoped=false` means `WS_G50_TIMER=old`, held for the whole run |
| `parked` | Capture kept from a dropped connection stopped by itself and was dropped (`why=stopped`), so the next connection opens its own |
| `media_slow_event` | The media task took over 5 ms on one event, holding up those behind it |
| `send_drop` | The socket refused a packet |
| `g50_switch` | A measurement switch was read: `name=WS_G50_TTFF old=` whether it restores the old start order (logged either way), `name=WS_G50_PARK old=` whether a parked capture keeps encoding (logged either way, the first time a connection's video is parked), `name=WS_G50_RESAMPLE old=` whether audio that Windows won't convert to 48 kHz is resampled by linear interpolation as before instead of the windowed-sinc filter (logged either way, the first time something needs resampling), `name=WS_G50_PROBE old=` whether bandwidth probes are sized from the bitrate ceiling all session, as before, rather than from the estimate once the start-up probes are done (logged either way, when the first session starts), `name=WS_G50_FLAP old=` whether the two controllers of the picture size (bitrate, and encoder or decoder) go back to knowing only their own steps up when they judge that a size didn't hold (logged either way, the first time either changes the size), `name=WS_G50_PASSES old=` whether a frame crosses the GPU in three passes again, and `name=WS_G50_RECOVER old=` whether capture recovers with the earlier fixed waits (both logged either way, when the first capture opens), `name=WS_G50_WORKERS old=` whether tokio starts one worker thread per core again instead of at most 4 (logged either way, once per process), `name=WS_G50_WAKEUPS old=` whether the network process polls while idle again (the same; the service, which the switch also covers, writes no diagnostic log and says `measurement switch WS_G50_WAKEUPS: old=` in `service.log` at its start), `name=WS_G50_AUTOCONVERT off=` whether game audio is captured in the output device's own format without asking Windows to convert it to 48 kHz first (`WS_G50_AUTOCONVERT=off`; logged either way, when the first loopback capture opens in a process; read only while diagnostics are on. It is there to reach the resampler: the device must be set to a rate other than 48 kHz, e.g. 44.1 kHz, or nothing is resampled), `name=WS_G50_AUDIO_SHARE old=` whether the video target is 0.75 of the bandwidth estimate whatever the sound takes, as before, instead of also staying under 0.95 of it less the rate game sound really sent of late (twice that while it goes out twice), with a floor of 300 kb/s instead of 500 (logged either way, the first time a target is worked out with game audio on), `name=WS_G50_RESTART old=` whether a collapsed bandwidth estimate is left to recover by itself, as before: with `WS_G50_RESTART=old` none of the `bwe_...` lines above come, and the host only ever gets str0m's averaged estimate (logged either way, when the first session starts; the normal log says so for `old`), or `name=WS_G50_START_KBPS kbps=` the start bandwidth estimate it sets for a connection with no kept one (100 to 50000; logged only when it applies, and anything else is ignored with a warning) |
| `red_gate` | Once per process, the first time a session starts: the audio redundancy (RED) gate in use. `settling_audio` which gate: `false` is the default, also under its other name `WS_G50_RED=old`; `true` is `WS_G50_RED=early`, where audio loss while the session settles turns RED on and stats reports without a loss figure count as loss-free, `on_loss` the loss fraction a report needs to count (`WS_G50_RED_ON_LOSS`, 0 to 1), `on_run` how many such reports in a row turn it on (`WS_G50_RED_ON_RUN`, at least 1), `settling` how many first reports the mixed loss does not count for (`WS_G50_RED_SETTLING`, at least 1), `clear` how many reports in a row without any loss, after settling and with at least 100 packets sent, turn off what audio loss while settling turned on (used with `settling_audio=true` only; `WS_G50_RED_CLEAR`, at least 1; 30 or more leaves it to the usual quiet spell). A switch value that does not parse or is out of range is ignored with a warning and the shipped one kept |
| `audio_egress` | An audio stats event from str0m: `nacks`, `packets`, `bytes` sent, `loss` the per-stream fraction, `rtt_ms`, `lost` the browser's cumulative count of audio packets lost from its latest RTCP receiver report (`None` before the first), `max_seq` that report's highest sequence number (it moves when a new report lands, so the gap between moves is the browser's report interval), `report` the stats reports counted so far (below `settling` the session is settling) |
| `audio_latency` | At most once a second while game audio is sent: `n` packets since the last line, and `p50_ms`, `p95_ms`, `max_ms` of the time from capturing a packet's first sample to handing the packet on. The time of capture is worked out when the buffer is read, from all that was waiting in Windows' buffer then, and not taken from WASAPI's own time, which for loopback is when the sample will be heard, some 20 to 40 ms ahead. So the figure includes the packet's own length (10 or 20 ms), the wait in the buffer, and the filter delay if the sound is resampled, but a capture thread that wakes up late is not seen until the next buffer has arrived. Not the same as the packet's `capture_time`, which counts samples and may be some 20 ms ahead, or behind. `to=rtp`: handed to the WebRTC stack. `to=pipe`: the service, where the media process writes the line and hands packets to the network process; the pipe and that process's queue come on top. Packets of digital silence don't count |
| `red` | RED turned on or off: `on`, `cause` (`report` = a once-a-second stats report, `audio_lost` = the browser's audio loss count while settling, only under `WS_G50_RED=early`), `report` as in `audio_egress`, `loss` the report's mixed loss figure, `lost` the audio loss count |
| `web_mode` | How the web client is served, once per process: `mode=gzip` (gzip when the browser accepts it, strong ETags, `304`s) or `mode=old` via `WS_G50_GZIP=old` (identity bodies, no ETag, as before) |
| `web_req` | One web-client response: `path`, `method`, `status`, `enc` (`gzip` or `identity`), `bytes` the body as sent (compressed size when `enc=gzip`; 0 for `HEAD` and `304`), `mode`. Only the web client's files: the API, `/ws`, `/ca.crt` and the host's own routes (`/admin`) are not logged, so summing `bytes` over a page load gives what it cost on the wire |
| `web_pack` | A file was compressed, the first time it was asked for (again when a `--web-root` file changes): `path`, `src` (`embedded` or `root`), `identity` and `gzip` sizes (`gzip=0` when it isn't sent compressed: PNGs, or files gzip doesn't shrink), `us` the time it took (on a blocking thread; only that first request waits for it) |

The service's processes don't see your own environment variables: set a switch
for them as a system variable (`setx /M`, as administrator) and restart the
service.

The tray app has one switch of its own, read once at its start. A window that
is hidden or minimized runs a pass at most once a second, and only when
something changed or eframe's event loop is found spinning;
`WS_G50_HIDDEN=old` asks eframe for every repaint as before, which can keep a
core busy while only the tray icon shows. `ws-host-gui.log` says so when it is
set.

A panic in any of the host's programs is written to that program's log as
`panic at <file>:<line>`, with its message and a backtrace. The installed
programs come without symbols: there the backtrace is a list of addresses, and
the line above it says where the program was loaded, so the difference between
the two can be looked up in the build's `.pdb`.

## Forcing a recovery

For measuring `capture_recovered` without locking the PC. Windows only, and
ignored unless host diagnostics are on. Set them in the environment the host
starts with:

- `WS_G50_FORCE_LOST_EVERY_MS=<n>`: every `n` ms (at least 100) the host acts
  as if Windows had just taken Desktop Duplication away. Windows gives it back
  at once, so this shows the host's own part, not how long a lock screen or a
  mode change keeps it away.
- `WS_G50_FORCE_FAULT_EVERY_MS=<n>`: the same for a GPU or encoder error, which
  rebuilds the encoder. Use 15000 or so: the fourth within 30 s stops the
  capture, as a real fault would.

## Browser lines

`<unix ms> <page ms> <kind> <json>`: `video` (inbound counters every 250 ms:
frames, drops, keyframes decoded, freezes, NACK/PLI counts, loss), `audio` (the
same for sound: gaps filled, packets discarded and lost, stretching, buffer
time), `decoder` (on change; a switch to a software decoder is a clue),
`frame_gap` (no new frame shown for over 50 ms), `pair` (RTT), `host_stats` (the
host's once-a-second `videoStats`), `stall_ask` (the page asked the host for a
keyframe because video arrives and nothing decodes), `input_held` (below),
`cursor_draw` (relative mouse mode: a pointer position, `x` `y` as the host sent
it, was put on the page; `recvToDrawMs` from its message to then; at most one
every 100 ms, and the screen shows it with that frame).

`input_held` counts how often input motion had to wait in the page because
more than 1024 bytes were still queued on the motion channel: `holds` waits
since the connection's input started, `heldMs` their total and `maxMs` the
longest, for `mouse` (mouse and touch motion) and `pads` (gamepad sticks and
triggers) apart. It is logged once at the start, then whenever it changes (at
most every 250 ms), so the last line has the totals. A wait ends when the page
next tries to send, on the next mouse event or screen refresh, so it reads up
to a frame long; gamepads are tried every 4 ms.

One measurement switch is in the page's address, not the host's environment:
`?WS_G50_WATCHDOG=old` (with `?diag`: `?diag&WS_G50_WATCHDOG=old`). Normally the
page asks for a keyframe once packets have been missing, or a complete frame
has stayed undecoded, for 1.2 s. `old` waits for 1 s of steadily arriving
frames, or 3.5 s of any bytes, as before.

Line the two up by wall-clock time; the machines' clocks may differ by a
little, so anchor on a keyframe (`frame idr=true` on the host,
`keyFramesDecoded` going up in the browser).

## The stream, in the normal host log

Always on, for what happens on a phone away from home. With the service these
lines are in `host.log`. At most one line a minute while a browser is connected,
and one for the whole connection when it ends:

```
stream, last minute: seconds=60 moved_s=50 delivered_fps=50.6 sent_fps=52.0 target_kbps=500/15000/15000 under_1m_s=10 estimate_kbps=667/21200/21234 rtt_ms=40/40/180 loss_pct=2.0 loss_max_pct=12.0 held=150 dropped=20 size=1920x1080:50s,720x400:10s route=udp:50s,tcp:10s sound_set_kbps=510 sound_kbps=440/480/480 sound_twice_s=10
stream, whole connection: seconds=812 moved_s=301 ...
the browser changed the bitrate limit from_kbps=20000 to_kbps=40000
```

A minute gets no line if the picture never moved, no frame was dropped and the
target stayed at 1 Mb/s or more (or at the browser's limit, if that is lower).
The figures come once a second and are those of the main monitor, but for the
estimate, round trip, loss, `dropped`, `route` and the sound, which are the whole
connection's. `a/b/c` is the least, the median (to three digits) and the most, and
a figure that never came is left out.

- `seconds`: how many the line covers. `moved_s`: those with 10 or more new
  desktop images.
- `delivered_fps`: frames the browser decoded, `sent_fps`: frames handed to the
  network, both averaged over the seconds that moved. `delivered_fps` leaves out
  seconds in which the page was in the background or did not report.
- `target_kbps`: the bitrate the encoder was asked for. `under_1m_s`: seconds it
  was under 1 Mb/s.
- `estimate_kbps`: str0m's bandwidth estimate as it is. The target is up to 0.75
  of the estimate the host was given, which is mostly the average of the last 3 s,
  so for a few seconds the target can lag behind.
- `rtt_ms`, `loss_pct`, `loss_max_pct`: round trip, and packets lost on the way
  to the browser, on average and in the worst second. A low `estimate_kbps` with
  a normal round trip and no loss is the estimate's fault, not the link's.
- `held`: frames that waited for the network's queue before they were encoded.
  `dropped`: frames that never went out, those of a second monitor among them. So
  with two monitors a line with `moved_s=0` can be there for the second one.
- `size`: the picture sizes streamed, with the seconds of each if there were
  several. `route`: `udp` or `tcp`, in the same way; TCP means the network lets
  no UDP through.
- `sound_set_kbps`: the bitrate game audio is set to. `sound_kbps`: what it
  really took, one copy of it. `sound_twice_s`: seconds it went out twice.
  `sound=off`: game audio is off.

The bandwidth estimator has its own lines, in `network.log` with the service, so
look there too before saying that nothing was wrong with the estimate:

```
bandwidth estimate collapsed on a healthy link; estimator restarted estimate_kbps=756 best_kbps=34882 rtt_ms=139 rtt_min_ms=93 loss=0.0 now_kbps=378 result="unanswered" start_kbps=378 age_ms=2000 probes=2 measured=0 rejected=2 highest_kbps=none first_rejection=bunched:all_at_once
feedback too late for the bandwidth estimator; sending less estimate_kbps=5700 now_kbps=1425
WS_G50_RESTART=old: a collapsed bandwidth estimate is left to recover
```

The first comes about 2 s after the restart (`age_ms`), with the figures of
`bwe_restart` and `bwe_restart_result` above and what the new estimator's probes
found up to then, as explained below. The second is `bwe_blind`. The third is
there once if the measurement switch is set.

What str0m's bandwidth probes found is in `network.log` too: one line about 3 s
after connecting, one a minute while connected, and one when the connection ends:

```
bandwidth probes after connecting: probes_kbps=30000>25981,54333>35178 estimate_kbps=35177,13978,15765,16981 averaged_kbps=22588,14512,14512,15238
bandwidth probes, last minute: seconds=61 overuse=46 probes=40 measured=26 bunched=11 rejected_otherwise=0 highest_kbps=35178 sent_kbps=190/496/16192 rtt_over_min_ms=0/41/79
bandwidth probes, whole connection: seconds=74 overuse=54 probes=46 measured=34 bunched=11 rejected_otherwise=0 highest_kbps=35178 sent_kbps=190/496/16192 rtt_over_min_ms=0/44/87
```

A probe is a burst of about 15 ms at a higher rate than the estimate. str0m
measures how fast it comes in, or throws the result away.

- `probes_kbps`: the start-up probes, each with its rate and what came of it: the
  rate measured, the reason it was rejected, or `open` if there is no result yet.
- `estimate_kbps`, `averaged_kbps`: str0m's estimate as it is, and the average of
  its changes in the last 3 s, at each report since connecting, one a second. The
  encoder starts from the averaged one.
- `overuse`: how often str0m decided that the delay rises, which cuts the estimate.
- `probes`: how many were sent. `measured`: those that gave a rate, `highest_kbps`
  the highest one. The rest got no result, because the estimator was restarted
  meanwhile, or not yet: in the minute lines a measurement counts 3 s after its
  probe was sent, so it can be in the line after the probe's own.
- `bunched`: rejected because the packets came in at over twice the rate they went
  out at, as they do when the network holds them back and lets them go together.
  `rejected_otherwise`: for any other reason, mostly too few packets.
  `rejected` in the restart line is both.
- `first_rejection`: the reason of the first since the restart. `bunched:3.02` is
  3.02 times the rate, `bunched:all_at_once` means that all packets came in at the
  same moment (str0m calls that an invalid receive interval).
  `cluster_too_small:0` means that none of the probe's packets was reported as
  received; the number can be up to 3, as str0m needs 4. The others are str0m's own
  words, such as `insufficient_bytes`.
- `sent_kbps`: video and sound sent, without the probes' padding, as least, median
  and most of the seconds. When nothing is lost, that is also what arrived.
- `rtt_over_min_ms`: the round trip less the smallest of the last 2 minutes, as
  least, median and 95th percentile. It is what queues and jitter add.

`none` means that there was none. `missing` means that it is not known: str0m has
said nothing of the kind on this connection yet, or not in the words this version
of web-stream knows. On a calm link `overuse` can stay `missing` to the end, as
str0m speaks of the delay only when its judgement of it changes. str0m does not
say which probe a result is for, so of two sent together the wrong one can be
named, but `probes`, `bunched` and `rejected_otherwise` are counted as str0m
reports them.

How to read a restart with `result="unanswered"`:

- `rejected` with `first_rejection=bunched:...`: the probes arrived but could not
  be measured. The link jitters; it may be fast or slow.
- `measured` with about the same low `highest_kbps` time and again: the link was
  slow.
- `rejected` with `first_rejection=cluster_too_small:0`: nothing was heard of the
  probe's packets, because they were lost or no feedback came. With 1 to 3, hardly
  any came. str0m gives up on a probe after a second, so this is what missing
  feedback looks like, and it is not the jitter above.
- `probes=0`: no probe was sent, so something else is wrong.
- `probes` with neither `measured` nor `rejected`: the probes went out less than
  about a second before the line, so their results were still to come.

`the encoder refused a bitrate asked_kbps=... running_kbps=...` is a warning, at
most once a minute: the encoder went as near to the rate as it could and tries
again a second later, over and over if it could not move at all. The host asks for no more than
the codec allows (300 Mb/s for H.264, 40 for H.265 and AV1), so it should not
come up. `cargo run -p ws-capture --release --example bitrate-limits` shows what
the PC's NVIDIA encoder takes.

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

## Summaries

`web/test/hardware/diaglog.mjs` reads both logs. `hostCounters(parseLog(text), from, to)` counts a
window of the host's (Unix ms), with these latencies among them (`p50`, `p95`, `p99`, `max`):

- `presentToAcquireMs`: DWM's present to capture having the image.
- `gpu`: the `gpu_time` lines joined with their frames. `workMs` is what the GPU did,
  `totalMs` capture to encoded, `notWorkMs` the difference; `queueMs` is how much longer than the
  quickest frames before and after it the slot copy waited to start (a steady drift between the two
  clocks is taken out), and `encodeMs` runs from the end of that copy to the encoder's completion
  event. A wait every frame has is in `encodeMs`, not in `queueMs`. With `in_slot=true` there is no
  copy: `queueMs` is the convert's wait, and `encodeMs` runs from the end of the convert or from the
  frame going into the encoder, whichever is later, so the time a frame is held is not in it.
- `cursorSendMs`: the host's part of the cursor latency.

`cursorLatency(hostLog, browserLog, from, to)` gives the whole of it, from the host's poll to the
browser's drawing, with its parts. It matches positions by wall-clock time, to about 1 ms, so run
both on one PC or sync their clocks first.
