# Sign-in screen and administrator programs

Run normally, the host runs as you, and Windows keeps it out of three
places:

- programs running as administrator ignore its input;
- UAC prompts, and
- the lock and sign-in screens

are on a separate, protected desktop it can neither capture nor type into.
The stream freezes there until your desktop comes back.

To reach those too, install the host as a Windows service. This is what
**Allow use at the login screen** in the installer does.

## Installing the service

On the host app's **System** tab, under **Windows service**, click **Install
the service** and accept the administrator prompt. It copies the host to
`C:\Program Files\web-stream`, registers the **web-stream** service (which
starts with Windows) and starts it, using the saved settings. A message says
how it went. To change the settings later, edit them and press **Save and
apply to the service**.

The service then keeps a host running on the PC's screen from the sign-in
screen on: before anyone signs in, while the PC is locked, after signing out
and when switching users. It follows Windows onto the UAC and lock screens
and types into programs running as administrator.

## Using it

- **Only one host runs.** While the service is installed the tray app never
  starts a host of its own, because they use the same ports: it stops its
  own when it sees the service, and **Start** is replaced by the service's
  state.
- **The tray app attaches to the service.** Run as administrator, it shows
  the service's host in its own window as it would its own: the addresses,
  pairing codes and QR code, the connected browser, sending files. Click
  **Connect (administrator)** (one UAC prompt): the app reopens as
  administrator and attaches, and attaches again by itself whenever the
  service restarts its host. Without administrator rights it only shows
  whether the service runs, because pairing with the service lets a
  browser answer UAC prompts.
- **Settings go to the service.** With the service installed, **Save and
  apply to the service** saves the settings and reinstalls the service with
  them, which restarts it. Once attached, that takes no further prompt.
  **Start the service** and **Stop the service** do what they say.
- **Pair again.** The service has its own certificate (the browser warns
  about a new one) and its own paired browsers. Click **Pair a device
  (administrator)**, or **Pair a device** once attached, request a code in
  the browser, and type the code the app shows.
- **Updating:** a newer installer updates the service in place. From
  source, `scripts\update.ps1` updates it too (one UAC prompt), or build and
  click **Update the service** in the tray app.
- **Logs and data** are in
  `C:\Windows\System32\config\systemprofile\AppData\Local\web-stream`:
  `host.log` (the part on the screen), `network.log` (the network part) and
  `service.log` (the service starting and restarting them). A crash is written
  to the log of the part that crashed. The certificate
  and paired browsers are in its `network` folder.
- **Uninstall** (an administrator prompt) removes the service and the
  Program Files copy, and leaves its data. Click **Start** in the tray app
  to host from it again.

The service refuses a few settings: serving the web client from a folder,
receiving files from the browser, and updates from the browser. Sending
files from the host still works from the tray app, attached to the service.

## Clipboard

The clipboard is shared by the host process that runs on your desktop (the
one that streams the screen), which the service starts in your session. It
checks at start that it can open the Windows clipboard there, and tells the
browser; if it can't, the browser hides its clipboard controls instead of
pretending. On the sign-in and lock screens there is no user clipboard, so
nothing is shared there. Whether the service's session host can do this on
a given PC has to be confirmed by trying it with the service running (copy
on the PC and paste in the browser, then back); if it can't, the host log
says "clipboard sharing is unavailable in this session".

## Ctrl+Alt+Del

A browser can't send Ctrl+Alt+Del as keys, so use the **Ctrl+Alt+Del**
button in the browser's top bar (or under **Keys** on a phone). The service
asks Windows for it.

Windows only accepts it from a service when the policy *Disable or enable
software Secure Attention Sequence* (Computer Configuration > Administrative
Templates > Windows Components > Windows Logon Options) is enabled for
**Services**. That is the registry value `SoftwareSASGeneration` = 1 under
`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`. It is off
by default, and `service.log` says so when a request comes in. Most PCs
don't need Ctrl+Alt+Del to sign in: a click or a key opens the lock screen.

## Security

Whoever is paired with the service can do anything on this PC, including
answering UAC prompts. The service is built to keep that power away from
everyone else:

- **Pairing needs an administrator.** The pairing code is shown only to an
  administrator: the service's host is controlled through a pipe that
  requires an elevated prompt, so a program running as a normal user can't
  open pairing.
- **The network side has no privileges.** The host runs as two processes.
  Everything that reads what comes off the network (HTTPS and TLS, the
  signaling socket, the peer connection's DTLS, SRTP and data channels,
  cloudflared) runs as LocalService with every privilege removed but one
  (it can't impersonate other accounts, which would be a way back to
  SYSTEM), and can only read and write its own data folder. Its token is
  also write-restricted (a write must be allowed to LocalService itself, not
  merely to every user or service) and runs at low integrity, so it can't
  write to anything at medium integrity or above; its data folder is
  labelled low so it can still keep its certificate and paired browsers.
  If that label can't be applied the network side starts without low
  integrity rather than not at all. A bug there
  gives an attacker that process: they could stream the screen and send
  input, as a paired browser can, but not write to System32 or the registry
  or install a service.
- **The screen side runs as SYSTEM.** Capture, encoding, input and audio
  run as SYSTEM, which is effectively full control of the PC. Its privileges
  are removed (it can't load drivers, debug other processes or take
  ownership of files), but it keeps the SYSTEM account itself. It takes from
  the network process only what a browser could send (input, control
  messages, files it asked for), size-limited and checked. The browser mic's
  audio is decoded there.
- **Fallback.** If the network process can't be started at all (Windows
  refuses it a logon or a window station before any of its code runs), the
  service runs the whole host as SYSTEM, and `service.log` and `host.log`
  say so. It then keeps its certificate and paired browsers in the
  service's own data folder, so browsers have to pair again. A network
  process that crashes, or a `network` folder that can't be set up, is
  retried later, never replaced by a SYSTEM one.
- **Only administrators can change what runs.** What runs as SYSTEM is the
  copy in Program Files, never a build folder in a source checkout.
  `--cert`, `--key` and the Cloudflare Tunnel token are copied into the network
  process's data folder on install, so a user who can write where they came
  from can't swap them.
- **The control pipe can't be impersonated.** The service picks a new
  random name for it each time it starts the host and records it, with the
  host's process id, in its data folder. The tray app attaches only if that
  process answers.
- **Brief gap on restart.** While the host restarts (signing out, switching
  users) the ports are briefly free and any local program could listen on
  them. A browser that connects then sees a certificate other than the one
  it trusts, and warns.
- **Refused settings.** `--web-root` (a folder a user could change would run
  their code in a browser that controls the PC), `--data-dir`, and
  `--allow-upload` (it would write as SYSTEM into a folder a user controls).
