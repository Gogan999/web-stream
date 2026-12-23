# UX improvements

What the December 2026 UX pass changed, and what is left to do, most useful
first within each group.

## Done

**Settings**

- Every setting in the browser and the desktop app is at most 3 clicks away,
  counting every click, Save included, and in fullscreen too. Tests count the
  clicks.
- The browser has one flat Settings panel with a jump row and a short note on
  each setting. The desktop app has tabs and a Save bar.

**Phones and tablets**

- Settings opens in fullscreen, and the tap that closes a panel never reaches
  the PC.
- Larger controls, safe areas, sideways layout, and page zoom outside the
  picture.
- A list of touch gestures, shown once on a new device and kept in Settings.

**Connecting**

- The stream area says what is happening and offers the next step.
- An unreachable PC is told apart from an unpaired browser. A proxy error no
  longer erases a pairing.
- A device that reconnects no longer shows as disconnected.
- Unpairing says so when the PC never got the request.

**Input**

- Ctrl+V right after a copy no longer pastes the previous text.
- Clicks work right after connecting in Desktop mode, fullscreen included.
- Nothing typed in an open panel reaches the PC.

**Updates**

- A stalled check or download ends by itself and says how to try again.

**Sound**

- Each Opus frame fits one packet. At 510 kb/s with 20 ms frames, Chromium 141
  discarded 1209 of 1250 frames before and none after.
- The default is 192 kb/s instead of 128.
- While the link keeps losing packets, each packet also carries the sound before
  it. Missing sound in 30 s, at 192 kb/s with 10 ms frames and video running, in
  Chromium on a simulated link:

  | Packets lost | Sent once | Sent twice under loss |
  |---|---|---|
  | 3% | 601 ms | 104 ms |
  | 20% | 4451 ms | 1340 ms |
  | 30% | 7196 ms | 2674 ms |

  It costs about 15% of the video bitrate on a 1 Mb/s link with loss, and stayed
  off on links without loss.

## To do

### Picture

1. **Check which devices get H.265.** It is the only change measured that saves
   more than 10%: about 27% less data for the same VMAF on game and motion clips
   at 1080p60, and about 12% on one clip at 720p30 (generated clips, one GPU).
   Auto picks it where the browser reports hardware decoding. iPhones are
   unconfirmed, Firefox does not support it over WebRTC, and Edge reportedly
   does not.
2. **Sharper coloured text.** Video carries colour at half resolution (4:2:0),
   which no encoder setting changes. Text measured 34 dB against 60 dB in 4:4:4.
   It needs a 4:4:4 mode that browsers can decode in hardware.
3. **Larger keyframes for still screens.** A budget of 3 or 4 frames instead of 2
   gains 7 to 24% on PSNR for a desktop, but under 1% on VMAF over the other
   clips, and sends a larger burst. Worth it only as a choice for screen work.
4. **More of a slow link for video.** Tested and not adopted: the encoder uses 75%
   of the bandwidth estimate. At 85% an 8 Mb/s link carries 23% more video, an
   estimated 4 VMAF points, but late frames go from 0 to 13 in 50 s and the
   audio buffer (95th percentile) from 36 to 96 ms. 80% has the same faults,
   smaller. An estimate that tracks the link's real capacity should come first.
5. **Loss recovery with the Media Foundation encoder.** It has no reference
   invalidation, so a lost frame costs a full keyframe.

### Sound

1. **Losses in bursts.** The redundant copy travels in the next packet, so losing
   both in a row defeats it. A copy two packets later should help, and is not
   measured.
2. **Redundancy outside Chromium.** Whether Safari and Firefox accept it is not
   known. They get plain Opus if they don't.
3. **The first seconds of a session.** Loss does not count for the first 8
   seconds, while a slow link settles, so sound on a lossy link is unprotected for
   about 11.
4. **Fallback resampler.** It has no anti-alias filter, so 96 kHz devices can
   alias. It is used only when Windows cannot convert the format itself.

### Browser and phones

1. **Try it on a real iPhone and Android phone.** Phones were tested as Chromium
   profiles; WebKit on Windows cannot stream. Check page zoom, the gesture card,
   Paste and fill-window mode.
2. **Second monitor on touch.** Gestures work only on the first monitor's picture.
3. **Controllers and open panels.** A controller keeps driving the PC while
   Settings is open.
4. **Real screen readers.** Announcements were checked only by watching the page.

### Desktop app

1. **Try it at 125% and 150% scaling,** and run a real update from download to
   install. Both are untested.
2. **Remove one paired browser.** The app can only forget all of them at once,
   which is no help after losing one phone.

### Tests

1. Run the browser sound tests in CI: build the `audio_path` example and set
   `WS_AUDIO_PATH_BIN`.
2. The browser's click-count test (`settings-clicks.test.js`, desktop size) has
   timed out a few times on a busy PC. The cause is unknown; a failure now names
   the control and the step.
