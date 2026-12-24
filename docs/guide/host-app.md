# The host app

**web-stream host** is the program that runs on the PC being streamed. It
is a tray app: the window shows what the host is doing, and closing it
leaves the host running in the system tray. Click the tray icon to bring
the window back; **Quit** in the tray menu, or the **Quit** button, stops
the host. With the Windows service installed the button and menu item read
**Close tray (service keeps running)** and only close this app.

Only one copy of the app runs at a time. Starting it again brings the
existing window forward.

While the [Windows service](windows-service.md) is installed, the app
never hosts on its own: the service does, and the app, run as
administrator, attaches to it and shows it in this window. Settings the
service can't honour (receiving files, the web client folder) are greyed out
with a note; the **System** tab has **Stop the service** / **Start the
service**.

## The window

The window has six tabs.

**Home** shows what the host is doing:

- Whether it is running, with **Start** and **Stop**.
- **Connected:** who is connected, with **Disconnect**. While a browser is
  connected, **Send file...** offers files to it (or drop files onto the
  window). See [Sharing files](#sharing-files).
- **Pair a device:** opens pairing for two minutes and shows a QR code
  at once, with a one-time pairing link for a phone's camera. Under it: what
  the phone's certificate warning means and the first and last 8 hex digits
  of the fingerprint to compare. A browser can instead ask for a code, which
  appears here in large digits; the window comes forward by itself when that
  happens. The first time the app opens it starts pairing for you. The QR
  code is shown whenever pairing is open (120 seconds, single use), so don't
  screen-share or let anyone photograph this window while pairing is open.
  **Forget paired browsers...** removes every paired browser.
- The addresses to open in a browser (click one to copy it), the ports to
  forward on the router, and the certificate fingerprint to compare with the
  browser's.
- **Activity:** recent events.

If Windows has turned the monitors off after its idle timeout, a connecting
browser wakes them, and video starts once they are back (up to about 10
seconds). It does not wake a PC that is asleep. Linux does not wake monitors.

The other tabs hold the [settings](#settings). **Network** also has the port
test and shows the Cloudflare Tunnel and UPnP state, and **System** also has
[updates](#updating) and the [Windows service](windows-service.md), which
also streams the sign-in screen and UAC prompts.

At the bottom of the window, **Open data folder** opens the folder with the
full log (`ws-host-gui.log`). If the app crashes, the reason is at the end of
it; starting the app again starts a new log, so copy it first.

## Settings

| Tab | Settings |
|---|---|
| Video | Display to stream first, codec, quality, size, frame rate, bitrate cap |
| Audio & input | Game audio and the device it comes from, its bitrate and frame length, the browser mic and the device it plays into, gamepad type (Xbox 360 or DualShock 4) |
| Access | Clipboard sharing, receiving files and where they are saved, letting the browser change this PC's resolution, how long an unused browser stays paired (30 days by default) |
| Network | Cloudflare Tunnel (off, named with its token and address, or quick), port, ICE-TCP fallback and its port, extra UDP ports, public addresses, extra host names for the certificate, allowed origins, UPnP |
| System | Start with Windows (in the tray), checking for a new version at start, starting hosting when the app opens (on by default), the web client folder, **Extra options** |

In a build made from a git clone, **System** also has **Let the browser
update and restart this host**. **Extra options** takes any other host option
as command-line flags (see the [host options reference](../dev/host-options.md));
quote paths that contain spaces.

When something has changed, a bar at the bottom offers **Undo** and **Save
and restart** (just **Save** while the host is stopped: saving never starts a
stopped host; **Save and apply to the service** with the Windows service
installed). Restarting disconnects a streaming browser, which can reconnect
straight away. UPnP, **Start with Windows** and the update check apply at
once, without saving.

Settings are saved in `%LOCALAPPDATA%\web-stream\gui-settings.json`, next to
the certificate and the paired browsers.

## Updating

The app never installs anything on its own. On the **System** tab, press
**Check for updates** (or right-click the tray icon and choose **Check for
updates**, which names the new version once one is found). If there is a newer
release, the app shows its version and notes and downloads the installer from
the project's GitHub release. It checks the size and SHA-256 against the
release's `manifest.json`, and deletes a file that doesn't match.

Then press **Install now**. The app stops hosting, runs the installer (Windows
asks for administrator permission, and warns that the installer is not signed:
**More info > Run anyway**) and starts again, with your settings and paired
browsers kept and the Windows service updated if it is installed. If you
decline the administrator prompt, the old version keeps hosting. **Install
now** is greyed out while you have unsaved settings.

**Look for a new version when the app starts** (**System** tab, off by
default) only looks. A newer version is named in the tray menu and at the top
of the window, with a **Download** button. Pre-releases are never offered.
The first start after an update says "Updated to version X". The downloaded
installer is kept in `updates` in the data folder until the next start.

## Video quality

The encoder follows the connection's measured bandwidth, up to the bitrate
cap or the bitrate chosen in the browser. The codec is the one set here
unless the browser picks one. If the browser can't decode it, or the GPU
can't encode it (AV1 needs an RTX 40 series card or newer), the host falls
back to H.264 and says so in the browser.

**Quality** sets how hard the encoder works on each frame:

- **Balanced** (default): sharp in fast motion for a few milliseconds of
  extra encode time.
- **Speed:** the fastest encode. Use it on older GPUs or at very high
  resolutions or frame rates.
- **Clarity:** the most detail per bit.

**Resolution: Let the browser change it** (**Access** tab) allows the browser's
**Match host resolution** option to switch the streamed display to the
largest resolution that fits the browser's screen. It is off by default
because it changes this PC's screen. The change is temporary: it is never
saved as the display's setting, and the host restores the resolution when
the browser disconnects or the host quits. A reboot always clears it.

## Sharing files

**Send file...** (or dropping files on the window) offers files to the
connected browser. The browser lists them under **Files** and downloads one
when you click **Save** there. Shared files are listed with their progress
and **Stop sharing**, and are forgotten when the browser disconnects.

With **Receive files from the browser** ticked on the **Access** tab, the
browser can send files the other way. They are saved in
`Downloads\web-stream` (or the folder in **Save files in**), linked from the
**Home** tab while a browser is connected.

## Clipboard

**Share copied text** (**Access** tab; on by default) shares the clipboard's text both ways while a
browser is connected: what you copy here appears on the browser's
clipboard, and what the browser copies is put on this PC's, up to 256 KiB.
Only text is shared, not files or images (use **Send file...** for files).
Nothing is read from the clipboard while no browser is connected, and
text that a password manager marks as private (excluded from monitoring, clipboard history or the cloud clipboard) is never read. Any paired
browser can read what you copy here while it is connected, so turn the box
off if you don't want that (the flag is `--no-clipboard`).

## Where things are kept

| What | Where |
|---|---|
| Program | `C:\Program Files\web-stream` |
| Settings, certificate, paired browsers, logs | `%LOCALAPPDATA%\web-stream` |
| Files received from the browser | `Downloads\web-stream` |

Run the app normally, not as administrator. If starting fails with "access
denied" on the data folder, an older build ran as administrator and left
files only an administrator can open: run **web-stream host** as
administrator once (it repairs the folder for your account), or delete
`%LOCALAPPDATA%\web-stream` and pair again.
