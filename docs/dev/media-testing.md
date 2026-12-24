# Testing the media path without a GPU

Capture, NVENC, WASAPI and input injection only run on Windows with a GPU, which CI and cloud
sandboxes don't have. Three pieces let the rest of the media path (pacing, dropping late frames,
keyframe recovery, display switching, Opus, the transport, the browser) be tested anywhere, with
numbers instead of "it connected".

## Synthetic source

`test-host --synthetic[=N]`, built with `--features synthetic`:

```text
cargo build -p ws-host --example test-host --features synthetic
./target/debug/examples/test-host --synthetic=3 --pair
```

- **Video.** N fake displays (1 to 4, the first primary; different sizes and positions). Each frame
  is drawn in memory and encoded as H.264 by OpenH264, through the same pacing and backpressure
  code as the Windows pipeline (`crates/capture/src/pacing.rs`). The picture moves every frame
  and carries a stamp: two rows of 32 black or white cells at the top holding the capture time,
  display, frame index and a CRC (`crates/capture/src/synthetic/stamp.rs`). Display switching,
  resolution changes (`--allow-resolution-change`), bitrate changes and keyframe requests work.
  H.264 only, and a dropped frame is repaired with a keyframe (OpenH264 can't invalidate
  references like NVENC, so that path isn't covered).
- **Audio** (Linux and macOS). Game audio is a 100 ms 1 kHz beep at the top of every Unix second,
  Opus-encoded like the real capture. The browser mic plays into a meter that logs
  `synthetic mic: peak … dBFS` once a second.

What it can't tell you: DXGI, NVENC behaviour, WASAPI devices, SendInput. Those need the real
host on Windows.

## Measuring from the browser

`web/test/lib/probe.js` runs in the client page. For every frame the `<video>` presents it reads
the stamp, so each frame's index, display and age are known; it hears the beeps, and keeps the peer
connections for `getStats`. `web/test/lib/metrics.js` turns that into frame rate, lost frames
(gaps in the index, minus frames the browser presented but the probe missed), latency
percentiles, freezes (a gap of 200 ms or more), audio latency (how far past the whole second a beep
is heard) and the A/V offset.

```text
cd web && WS_HOST_BIN=../target/debug/examples/test-host npm run test:media
```

Needs Google Chrome (Playwright's Chromium has no H.264); `CHROME_PATH` picks a binary.
`MEDIA_REPORT=<file>` writes the figures as JSON. The limits in `web/test/media/*.test.js` are
loose on purpose: CI encodes in software on 4 cores, so they catch a broken path, not a few
milliseconds. Latency on loopback is capture-to-display with no real network in it.

## Bad networks

`web/test/lib/impair.js` is a UDP proxy between the browser and the host's media port (the probe
rewrites the offer's candidates to point at it). It adds delay and jitter, drops packets, limits
bandwidth with a router-like queue (towards the browser), or cuts the link, deterministically
(seeded). `web/test/media/network.test.js` runs the stream through 2% loss with 60 ms round trip, a
2.5 Mb/s link for an 8 Mb/s stream, and a 3 s outage. It runs as an ordinary user, so it works
in any CI and needs no `tc netem`.

Unit tests for the stamp, metrics and proxy are in `web/test/unit` (the stamp test checks the same
vector as the Rust one, so the two sides can't drift).

## Real hardware (one command)

The synthetic source can't tell you about DXGI, NVENC, WASAPI or SendInput. `web/test/hardware/run.mjs`
checks those on a real PC, with the real host, in a minute or two:

```text
cargo build --release -p ws-host --example test-host
cd web && npm ci
node test/hardware/run.mjs --displays "0,0;2560,0" --gpu-load
```

It opens a full-screen Chrome on each display (`source.html`: the stamp, moving noise, and a beep at
the top of every Unix second), streams them with the host, and measures from a headless Chrome
client: fps, latency, freezes, bitrate, decode time per frame, audio latency and A/V offset, then display switching, then
input (mouse and keys sent from the client must reach the page on the streamed display), then the
mic (the client's fake microphone must come out of the virtual cable; needs VB-CABLE), and with
`--gpu-load` all of it again while `load.html` keeps the GPU busy. It writes a JSON report and
exits 1 if any check found a problem. Run it with `--help`-style options in the file's header.

It takes over the displays and moves the mouse pointer while it runs, so the PC can't be in use.
Needs an unlocked interactive session (a disconnected one has nothing to capture), Google Chrome,
and an audio output device. The first run may raise a Windows Firewall prompt for `test-host.exe`;
Cancel is fine, and answering it before the input phase matters, because the prompt would swallow
the injected input. The host is bound to every LAN address, as in real use: a host bound to
loopback only can't answer the LAN addresses Chrome offers once it has media permission.

The browser's own figures (`receivedFps`, `freezeCount`, `decodeMsPerFrame`, `jitterBufferMs` and so on)
are changes over the measured window. With HEVC a browser sometimes shows no readable stamp. Decoded frames
then count as the picture: the phase says `picture: "decoded"` instead of `"stamps"`, and its stamp figures
(latency, lost frames, `freezes`) mean nothing. Decoded frames don't show that the picture is the right one.
With any other codec, no readable stamp is still a problem.

The input phase also reports input latency (`phases.input.latency` in the report): from the browser's
event in the client to the event in the page on the streamed display, split at the moment the message
is sent. Client and host are on one PC, so no real network is in it, and the wait for that page to take
the event (it is busy drawing) is. Messages and events are paired by order, so a kind whose counts
differ is left out and listed under `unmatched`. Mouse motion is merged before it is sent and is not
timed. The phase has one click and two keys, too few for a percentile. `--latency-keys 20` presses 20 more
keys; it is off by default because it starts the later phases about 1.5 s later than in the stored
baselines. Compare runs only when both had the same number.

### Comparing settings

`run.mjs`, `resources.mjs` (the host's CPU, memory, threads and packets per state), `soak.mjs` (a bad
network through the real host) and `connects.mjs` (below) take the same list of arms:

```text
--arms "name=<host args>[|ENV=V ...[|<query>]];name2=..."
node test/hardware/run.mjs --displays "0,0;2560,0" --arms "new=;old=|WS_G50_PASSES=old" --out ../passes --runs 6
node test/hardware/resources.mjs --arms "new=;old=|WS_G50_PARK=old" --out ../park --runs 6 --minutes 2
```

- An arm is a name, host options, environment variables, and text for the client page's address, each
  part optional: `page=||WS_G50_WATCHDOG=old` changes only the page.
- `--query Q` adds to the page's address in every arm; where both set the same thing, the arm's counts.
  With `diag` in it, `run.mjs`, `soak.mjs` and `resources.mjs` also save the page's own log
  (`*client-diag.log`).
- `--runs N` repeats the whole list, and `--gap S` pauses between runs. In `run.mjs` and
  `resources.mjs` each repetition starts one arm further on, so no arm always goes first.
- With `--arms`, `run.mjs` and `resources.mjs` start themselves again for every run. `--out` gets a
  folder per run (`<rep>-<arm>/`) and `runs.jsonl`, one line per run with its arm, exit code, problems
  and figures. An `--out` that already has a `runs.jsonl` is refused.

`resources.mjs --browser` also samples the client's Chrome while it streams: CPU, memory and threads,
summed over that Chrome's own processes and for each one. The figures are in `summary.json` under
`browserByState`. That client is headless, so they are not those of a visible window.

### A bad network, through the real host

`soak.mjs` streams through the proxy above, one run per link profile and arm, and keeps the window's figures
from the browser, the stamps, the proxy and the host's log in `run.json` and `soak.jsonl`:

- `proxy.queueMs` (`p50`, `p95`, `p99`, `max`) is the queue of the limited link: how long each packet to the
  browser waited there and took to go out. It leaves out the profile's round trip, and packets that the full
  queue dropped (`proxy.window.down.queueDrops`). It is 0 on an unlimited link.
- A run is kept but marked `valid: false`, with its `reasons`, when it measured nothing or when capture broke
  in the window, because the freezes that causes are not the link's. That includes an outage that began in a
  resize, which has no `dxgi_lost` line in the host's log, and one that began before the window and ended in it.
- An HEVC run without readable stamps stays valid if frames were decoded. It has a warning and no stamp
  latency.

### Connecting, many times

`connects.mjs` counts how many connections fail and where, and times the ones that work:

```text
node test/hardware/connects.mjs --out ../connects --connects 100
node test/hardware/connects.mjs --summarize ../connects
```

Each round is a new browser that pairs, streams for a moment, disconnects, and connects again while the
host still holds its capture ready. Every attempt is a line in `connects.jsonl`, with the times from the
click to the offer, the ICE connection, the full connection and the first picture. A failure has the stage it
reached: `host`, `page`, `pairing`, `signaling`, `connection`, `picture` or `stream`.

A failure is a first try that failed. When a connection fails, the page asks for a new one by itself, so the
viewer may only see a slow start. That attempt still counts as failed (`ok: false`, with `recovered: true`
and the number of `retries`), its stage is the one the first connection reached, and its times, those of the
connection that worked, stay out of the summary's. The summary says how many of the failures recovered
this way, and gives its "under N%" bound only when no first try failed. A stream that worked and then ended, was
interrupted or was connected again before the harness disconnected it is not a failure: it is reported
as `dropped`.

With `--arms` the arms
take turns by block of `--block` rounds, each block on a fresh host. Rounds on one host start at least
13 s apart because the host allows five pairings a minute, and by default leave the host 17 s to come
to rest, so 100 rounds take over 40 minutes. `--away 0` leaves the reconnect out.
