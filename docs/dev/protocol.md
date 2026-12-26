# Client ↔ host wire protocol

What the browser client in `web/` speaks. Control-channel JSON follows `ws-proto` (`crates/proto`: `type`-tagged, camelCase). The browser and the host must change together: update both sides in the same pull request.

## Pairing, signaling and channels

Defined in [signaling.md](signaling.md), which is authoritative. The client implements it as written:

- Pairing via `GET /api/session`, `POST /api/pair/start`, `POST /api/pair/confirm` and `POST /api/unpair`, using an HttpOnly `ws_device` cookie. A refused WebSocket upgrade sends the user back to the pairing screen.
- WebSocket at `/ws`, same origin; `/ws?media=none` asks for a session without picture and sound, if `welcome` lists `no-media` in `features` ([signaling.md](signaling.md)). The host sends `welcome {ice_servers, host_id, features}` and then `offer {sdp}`, and the browser replies `answer {sdp}` and `candidate {candidate,sdpMid,sdpMLineIndex}`. Once the connection is up and `control` is open, the browser sends `handoff` and the host closes the socket; the session then runs on the peer connection alone, and a `bye` comes over `control`. When ICE fails, the browser sends `restart` (up to 3 times) if the socket is still open, or opens a new socket (also up to 3 times) after a handoff, and answers the fresh offer on a new peer connection. `bye {reason}` and `error {code,message}` are shown to the user.
- The host opens the data channels. The client uses all four:

| Label | Options | Carries |
|---|---|---|
| `input-motion` | unordered, `maxRetransmits: 0` | mouse motion, gamepad state |
| `input` | ordered, reliable | keys, mouse buttons, wheel, gamepad button changes, gamepad disconnect, release-all |
| `control` | ordered, reliable, JSON text | `ClientControl` / `HostControl` |
| `file` | ordered, reliable, binary | bytes of a shared file (see File transfer) |

The client sets `jitterBufferTarget` to 0 on video receivers and to 25 on the audio one. Ahead of a session's first audio the host sends 10 ms of silence, so that the browser starts with a buffer. It answers audio `sendrecv`, except in a session without media (`media=none`, where it answers `recvonly`); the mic comes and goes with `replaceTrack` on that transceiver (no track: nothing is sent), alongside `{"type":"setMicEnabled","enabled":true|false}` on `control`, which the host refuses with `{"type":"micUnavailable","message":"…"}` when it runs with `--no-mic` or can't open its mic device; the client then stops sending and unticks Mic. The host's mic is off at the start of every session until the client turns it on.

## Input messages (`input`, `input-motion`)

One binary frame per message, little-endian, first byte is the type. The host side is implemented in `ws-proto::input`.

| Type | Name | Layout | Size | Channel |
|---|---|---|---|---|
| `0x01` | mouse relative | `u8 type, i16 dx, i16 dy` | 5 | input-motion |
| `0x02` | mouse absolute | `u8 type, u16 x, u16 y [, u16 seq]` (0..65535 across the active display) | 5 or 7 | input-motion, numbered (input: before a touch click and once the pointer rests, numbered too) |
| `0x03` | mouse button | `u8 type, u8 button, u8 down` (0 left, 1 middle, 2 right, 3 back, 4 forward; down 1/0) | 3 | input |
| `0x04` | wheel | `u8 type, i16 dx, i16 dy` (120 = one notch; +dy away from the user, +dx right, as Windows) | 5 | input |
| `0x05` | key | `u8 type, u16 usage, u8 down` (USB HID usage, Keyboard page 0x07, physical position; three track keys use the Consumer page, see below) | 4 | input |
| `0x06` | gamepad state | `u8 type, u8 index, u16 buttons, i16 lx, i16 ly, i16 rx, i16 ry, u8 lt, u8 rt [, u16 seq]` | 14 or 16 | input-motion |
| `0x07` | gamepad disconnect | `u8 type, u8 index` | 2 | input |
| `0x08` | release all | `u8 type` | 1 | input |
| `0x09` | gamepad buttons | same as `0x06`, `seq` required | 16 | input |
| `0x0a` | mouse absolute on another display | `u8 type, u8 lane, u16 x, u16 y [, u16 seq]` (across the display of video stream `lane`; lane 0 uses `0x02`) | 6 or 8 | as `0x02` |
| `0x0b` | text | `u8 type, UTF-8 bytes` (0..4096 bytes; typed as Unicode characters with `SendInput` `KEYEVENTF_UNICODE`, layout independent; invalid UTF-8 or too long is rejected whole) | 1 to 4097 | input |

- Motion is never queued: when `input-motion` has more than 1 KiB buffered the client holds relative deltas and sends their sum on the next free send; absolute keeps only the latest point.
- Touch in direct (absolute) mode sends the position where a click or drag starts as a `mouse absolute` on `input`, ahead of the button, so a lost or held motion packet can't move the click. The host decodes both channels the same way.
- `seq` numbers what rides the unordered channel, so the host can ignore a message overtaken by a newer one: one counter for absolute positions, one per gamepad index (shared by `0x06` and `0x09`), each a `u16` that wraps (compared as `(a - b) as i16 > 0`). Unnumbered messages always apply, as before.
- Absolute mouse: the last position before the pointer stops can be lost on `input-motion`, so after it rests 100 ms the client sends it again on `input`, numbered, so nothing older moves it afterwards.
- Gamepad: when the buttons change the client sends the snapshot as `0x09` on `input`, so a press or release is never lost; stick and trigger moves and the keepalive go as `0x06` on `input-motion`. The host always applies a `0x09`'s buttons (they arrive in order), and its sticks and triggers only if its `seq` is newer than the last state applied; an `0x06` older than the last state applied is ignored.
- Gamepad `buttons` are `XINPUT_GAMEPAD_*` flags (DPAD_UP 0x0001 … Y 0x8000, plus 0x0400 for Guide). Sticks use XInput's sign (+y up). Index 0–3. Full state is sent on change and every 100 ms as a keepalive; the first state for an index plugs in a virtual pad, disconnect unplugs it.
- `release all` is sent on window blur, tab hide, pointer-lock loss and disconnect; the host releases every key and button it holds for this client.
- Key repeat: repeated `keydown`s are forwarded as further key-down messages.
- Media keys: volume is on the Keyboard page (mute `0x7f`, up `0x80`, down `0x81`). Next track `0xb5`, previous track `0xb6` and play/pause `0xcd` have no usage there and are sent as their Consumer page (0x0c) usages; the message has no page field, so in `key` these three numbers always mean the track keys. A laptop's own media keys go to the host too while the page has the keyboard, if the browser and the system pass them to the page. A host that doesn't know a usage ignores the key without an error.
- Client hotkeys (Ctrl+Alt+Shift + 1–9, S, F, M, Q, E) are handled in the browser and never forwarded.

## Control messages (`control`)

JSON text, `ws-proto` `ClientControl` / `HostControl`. The client uses:

| Direction | Message |
|---|---|
| browser → host | `{"type":"listDisplays"}` when the channel opens; the host answers with `displays` and then `displayChanged` for what is streaming now |
| host → browser | `{"type":"displays","displays":[{"id":0,"name":"…","x":0,"y":0,"width":2560,"height":1440,"refreshMhz":143998,"primary":true}],"active":0}` |
| browser → host | `{"type":"selectDisplay","id":1}` |
| browser → host | `{"type":"selectSecondDisplay","id":0}` also streams display 0 on the second video track (`null` stops it); the host answers `{"type":"secondDisplay","id":0}`. The offer always has two video tracks, in the same order each time: the first carries the display from `selectDisplay`, the second the one chosen here. The second is encoded like the first (same codec, frame rate and quality) at the same scale of its own display, and the connection's bandwidth is shared between the two by pixels. Choosing the display the first track shows swaps them. `displays` also carries `second`. The pointer's position (`cursorPosition`) stays relative to the first display's corner; the browser works out which monitor it falls on. |
| host → browser | `{"type":"displayChanged","id":1,"config":{"codec":"h264","width":1920,"height":1080,"fps":60,"bitrateKbps":20000,"quality":"balanced"},"autoCodec":false}`. `config.codec` is the codec streaming now; `autoCodec` is true when the host picked it from the browser's `decoders` (older hosts leave it out: false). |
| browser → host | `{"type":"decoders","decoders":[{"codec":"h264","smooth":true,"powerEfficient":true},{"codec":"av1","smooth":true,"powerEfficient":false}],"auto":true}` as soon as `control` opens (it does not hold up the first frame), and again when the stream's size or frame rate or the codec setting changes. `decoders` lists each of `h264`, `h265`, `av1` that `RTCRtpReceiver.getCapabilities('video')` offers, rated by `navigator.mediaCapabilities.decodingInfo` at the stream's size, frame rate and bitrate (type `webrtc`, else `media-source`, else `file`; with no answer, both false). `auto` is the page's Auto codec setting. With `auto`, the host streams the codec that one of its probed encoders makes at the configured size and the browser decodes, among those the SDP answer accepted and the host has not failed to encode: power-efficient (hardware) decoding first, then smooth, then AV1, H.265, H.264. With no probed encoders or no fit, it keeps the configured codec as before. While the host picks, the codec in `setVideoConfig` is ignored. A change of codec restarts the encoder as a `setVideoConfig` would. Turning `auto` off keeps the codec streaming now until a `setVideoConfig` names another, so the browser sends `decoders` before that `setVideoConfig`. The host keeps the last `decoders` for the same paired device across reconnects and forgets them when another device connects; a browser that never sends `decoders` gets the configured codec. |
| browser → host | `{"type":"setVideoConfig","config":{"codec":"h264","width":2560,"height":1440,"fps":60,"bitrateKbps":30000,"quality":"clarity"}}`. A bitrate-only change applies in place; anything else rebuilds the encoder (at most once a second; a change that comes sooner is applied when the second is up). `quality` is `speed`, `balanced` (default), `clarity` or `source` (for reading and working: a fixed high-quality quantizer and the slowest presets, so each frame is as close to the desktop as the encoder allows; the host delays frames to fit the bitrate, so `fps` is only a ceiling and the delivered rate varies; older clients send `text`, which is the same).  `bitrateKbps` is the ceiling: the encoder follows the bandwidth estimate below it. |
| browser → host | `{"type":"setHostResolution","width":2560,"height":1600}` switches the streamed display to the largest mode that fits; `{"type":"restoreHostResolution"}` undoes it. Refused with an `error` unless the host runs with `--allow-resolution-change`; undone on disconnect. The host replies with a fresh `displays`. |
| browser → host | `{"type":"setAudioConfig","bitrateKbps":192,"frameMs":20}` sets game audio quality; `null` keeps the host's own (`--audio-kbps`, `--audio-frame-ms`). Bitrate is clamped to 32–510; frames are 10 or 20 ms. Sent when the channel opens and on every change; the host goes back to its own setting when the browser leaves. |
| host → browser | `{"type":"videoStats","encoderKbps":18000,"maxKbps":20000,"bweKbps":21500,"fps":60.0,"sentKbps":17200,"encodeMs":3.1,"keyframeRequests":0,"loss":0.0}` about once a second while video runs |
| host → browser | `{"type":"bye","reason":"replaced"}` (or `host_shutdown`, `revoked`) after a handoff, just before the host closes the peer connection; the same reasons as signaling's `bye`. |
| host → browser | `{"type":"rumble","index":0,"strong":0.0,"weak":0.0}` (0–1; sent on change, 0/0 stops). Proposed addition to `HostControl`. |
| host → browser | `{"type":"cursorShape","kind":"ew-resize","id":3,"image":{"width":32,"height":32,"hotX":15,"hotY":15,"rgba":"<base64>"}}` when the stream starts and whenever the host pointer changes shape. `kind` is a CSS cursor keyword (`default`, `pointer`, `text`, `wait`, `progress`, `crosshair`, `move`, `ew-resize`, `ns-resize`, `nwse-resize`, `nesw-resize`, `not-allowed`, `help`), `none` when the pointer is hidden, or `custom`. `id` names the host's image of the pointer for the session (always set for `custom`); `image` (RGBA, straight alpha, top row first, at most 128×128) comes only the first time an `id` is used, so the browser caches it by id (the host's id table and the browser's cache both hold 256). Images bigger than 128 px are scaled down to fit. |
| browser → host | `{"type":"setCursorPositions","enabled":true}` when the channel opens and when the mouse mode changes: `true` in relative mode, where the browser draws the pointer. Off until asked. |
| host → browser | `{"type":"cursorPosition","x":812,"y":440}`: the pointer's hotspot in host pixels from the streamed display's top-left (outside the display when it is on another one). Sent on change while the pointer shows and positions are enabled; only the newest matters (the host keeps just the latest and skips any it can't write). |
| browser → host | `{"type":"secureAttention"}`: Ctrl+Alt+Del, which a browser can't send as keys. The host running as the web-stream service asks Windows for it; any other host answers with an `error`. |
| host → browser | `{"type":"clipboard","text":"…"}` whenever the host clipboard text changes (debounced 250 ms), while a browser is connected and sharing is on. Text over 256 KiB is not sent. |
| browser → host | `{"type":"setClipboard","text":"…"}` writes the host clipboard; answered always with `{"type":"clipboardSet","ok":true\|false}` (false: sharing off, text over 256 KiB, or the clipboard was held by another program). The browser sends Ctrl+V keys only after the ack (or 300 ms). The host does not echo text it just set back to the browser. |
| host → browser | `{"type":"capabilities","clipboard":false,"sas":true,"hostName":"DESKTOP-1","version":"0.2.0"}` when the channel opens (after `uploads`): what this host can do. `sas` is true only for the web-stream service (the page hides Ctrl+Alt+Del otherwise); `clipboard` is whether the host shares its clipboard (text only, UTF-8, up to 256 KiB each way): false when it runs with `--no-clipboard` or could not open the Windows clipboard in its session (probed at start; the Windows service's session host reports this honestly), and the page then hides its clipboard controls; `hostName` titles the page. |
| host → browser | `{"type":"remoteUpdate","enabled":true}` when the channel opens: whether this browser may update and restart the host. Only the tray app started with `--allow-remote-update` ("Let the browser update and restart this host") from a git clone (not an installed build) says `true`. |
| browser → host | `{"type":"updateHost"}` runs `scripts\update.ps1` from the git clone the running host was built in (pull `main`, build beside the running host, restart the tray app). The browser chooses nothing about what is built. One update at a time; refused with an `error` when not enabled. |
| host → browser | `{"type":"updateStatus","state":"started","message":"…"}`. After `started` the host restarts once the build succeeds, which drops the session; the browser reconnects to the new build. `finished` (nothing to update) or `failed` (the old build keeps running) come instead when the script ends without a restart. The script's output is in `update.log` in the host's data dir. |

A display switch changes resolution mid-stream; the client handles that without renegotiation.

## File transfer (`control` and `file`)

The host user shares files from the tray app (**Send file...** or dropping files on its window) or the console (`send <path>`). Only those can be sent: the browser asks by the id the host gave, never by path. Offers last for the session; a new connection starts with none.

| Direction | Message |
|---|---|
| host → browser | `{"type":"fileOffer","id":6684867476655281,"name":"report.pdf","size":2202009}`. `id` is random, below 2^53; `name` is a bare file name, which the browser cleans again before suggesting it. |
| browser → host | `{"type":"requestFile","id":…}` asks for the bytes, from offset 0. Asking again starts over. An id not on offer gets `fileFailed`. |
| host → browser | bytes on `file`, below |
| browser → host | `{"type":"fileAck","id":…,"received":262144}` after storing every 256 KiB, and at the end. The host keeps at most 1 MiB in flight past the last ack, and counts the file as sent when `received` is its size. |
| browser → host | `{"type":"cancelFile","id":…}` stops the transfer; the file stays on offer. |
| host → browser | `{"type":"fileFailed","id":…,"message":"…"}` the host couldn't send it (read error, not on offer). |
| host → browser | `{"type":"fileWithdrawn","id":…}` the host user stopped sharing it. |

Each binary message on `file` is a 16-byte header, the id then the offset of its first byte (both big-endian u64), followed by at most 16 KiB of the file. One file is sent at a time; requests queue in order. The browser keeps a chunk only if its offset is where the file left off, which drops bytes still in flight from a cancelled try. There is no "done" message: the control and file channels aren't ordered with each other, so the browser finishes when it has `size` bytes.

File data isn't part of the video's bandwidth estimate, so while video streams the host paces it to a quarter of that estimate (at least 1 Mb/s), leaving the game stream its room. Without video it goes as fast as the connection allows.

The host opens each file when it is shared and reads only that handle, so renaming or replacing the file later can't change what is sent. On Windows it is opened with read sharing only: other programs can read it but not change or delete it while it is on offer, and a file another program is writing can't be shared.

The browser saves with Chrome's save dialog, writing to disk as the bytes arrive. Without that API (Firefox, Safari, Chrome on Android), or when the dialog refuses to open (blocked by policy, say), it collects the file in memory, up to 512 MiB, and hands it to the browser's downloads.

### Browser to host

Off unless the host runs with `--allow-upload` (the tray app's **Receive files from the browser**). Files go to `--upload-dir`, by default `Downloads\web-stream` in the host user's profile.

| Direction | Message |
|---|---|
| host → browser | `{"type":"uploads","enabled":true,"maxSize":4294967296}` when the control channel opens. The browser shows **Send files…** and takes dropped files only when enabled. |
| browser → host | `{"type":"uploadFile","id":1,"name":"save.dat","size":123456}`. `id` is the browser's own, new for each file. One file at a time: the next is offered after this one is saved or failed. |
| host → browser | `{"type":"uploadAccepted","id":1}`, then the browser sends the bytes on `file` as above (same header), at most 1 MiB past the host's last ack. |
| host → browser | `{"type":"uploadAck","id":1,"received":262144}` every 256 KiB written, and at the end. |
| host → browser | `{"type":"uploadSaved","id":1,"name":"save (2).dat"}`: the name it was saved under. |
| host → browser | `{"type":"uploadFailed","id":1,"message":"…"}`: refused (off, too big, another file still coming) or broken off. Nothing is kept. |
| browser → host | `{"type":"cancelUpload","id":1}` stops it; the host deletes what it has. |

The browser's name is only a suggestion. The host keeps the bare name, replaces what Windows would read as a path, a stream (`:`) or a wildcard, prefixes device names (`CON`, `COM1`…), drops trailing dots and spaces, and never overwrites: a taken name becomes `name (2).ext`. Bytes go to `name.part`, renamed when complete; a cancel, a gap in the offsets, too many bytes, a write error or a disconnect deletes it. On Windows the saved file gets a Mark of the Web (`Zone.Identifier`, internet zone), so SmartScreen and Office treat it as a download. The host never opens what it receives.

The video carries no pointer. In absolute mouse mode the browser sets the video's CSS `cursor` from `cursorShape` (its own cursor for standard kinds, the host image for `custom`), so it moves with no added latency. In relative mode pointer lock hides the browser's pointer, so it draws the host image over the video at `cursorPosition`.
