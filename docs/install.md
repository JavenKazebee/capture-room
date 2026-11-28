# Install

Full install reference for Capture Room. The short version is in the [README](../README.md#install).

## Prerequisites

[NDI Tools](https://ndi.video/tools/), which installs the NDI Runtime. Without it the node
starts but has no NDI sources or outputs.

## macOS

Needs macOS 11 or later, on Apple Silicon or Intel.

```
curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh | bash
```

It installs `Capture Room.app` in `/Applications` (or `~/Applications`), runs it as a
login service with a menu bar icon, and updates itself. Options go after `bash -s --`:

```
curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh | bash -s -- --controller
```

- `--controller` — make this node a controller (can also be turned on later on the Nodes page)
- `--port <n>` — API and UI port (default 7700)
- `--version <tag>` — install that release instead of the latest, e.g. `v0.2.0`
- `--prerelease` — also offer betas and release candidates as updates (remembered; Settings ›
  Updates changes it). Without `--version` it installs the newest release, beta or not

## Linux

Needs x86_64 and one of:

- Ubuntu 24.04 or later, or Debian 13 or later (GStreamer from `apt`)
- Arch or a derivative such as CachyOS, EndeavourOS or Manjaro (GStreamer from `pacman`)

Other distros may work with GStreamer 1.24 or later but aren't tested.

```
curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh | bash
```

Run it as the user the node should run as, not root. It installs the distro's GStreamer
packages with `apt` or `pacman` (asking for your password with `sudo` if any are
missing), puts the app in `~/.local/share/capture-room/app` with `capture-room` linked
into `~/.local/bin`, and runs it as a systemd user service that updates itself. It turns
on lingering (`loginctl enable-linger`) so the node starts at boot, before anyone logs
in. The same options as on macOS go after `bash -s --`.

On a desktop, the node shows a tray icon (a StatusNotifierItem) with the same menu as
on macOS. KDE and most other desktops show it; GNOME needs the
[AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/).
Copy Access Token needs `wl-copy` (wl-clipboard) or `xclip`. Without a tray, `capture-room`
(no arguments) opens the UI signed in on the machine itself; from another computer, sign
in with the access token (`capture-room access-token show`). Capture devices (`/dev/video*`) need the user in the
`video` group on a headless machine; Setup › Checks says so.

NDI Tools isn't made for Linux, and the NDI Runtime isn't bundled. For NDI, install the
[NDI SDK for Linux](https://ndi.video/for-developers/ndi-sdk/) and copy its
`libndi.so.6` into `/usr/local/lib` (then `sudo ldconfig`). On Arch, the AUR's `ndi-sdk`
package installs it in `/usr/lib` instead (`yay -S ndi-sdk`, or your AUR helper).

```
systemctl --user status capture-room     # running?
journalctl --user -u capture-room        # service events; the node's own log is in
                                         # ~/.local/state/capture-room/capture-room.log
```

## Windows

Needs Windows 10 or 11, x64. In PowerShell (not as administrator):

```
irm https://github.com/JavenKazebee/capture-room/releases/latest/download/install.ps1 | iex
```

It installs Capture Room for your user in `%LOCALAPPDATA%\Capture Room`, with GStreamer
inside, starts it when you sign in (a Task Scheduler logon task) with a tray icon, adds it
to the Start menu, and updates itself. With options:

```
& ([scriptblock]::Create((irm https://github.com/JavenKazebee/capture-room/releases/latest/download/install.ps1))) -Controller
```

- `-Controller`, `-Port <n>`, `-Version <tag>`, `-Prerelease` — as for macOS above

The first time it starts, Windows Firewall asks whether to let it in; allowing that takes
an administrator. Without it other machines can't reach the node; Setup › Checks has the
command that allows it.

## CLI paths

On macOS the app doesn't put `capture-room` on your `PATH` (on Linux it's in
`~/.local/bin`); from a terminal run it as

```
"/Applications/Capture Room.app/Contents/MacOS/capture-room" access-token show
```

(or from `~/Applications` if it was installed there). On Windows:

```
& "$env:LOCALAPPDATA\Capture Room\app\bin\capture-room.exe" access-token show
```

## Gatekeeper

The app is ad hoc signed, not notarized. Installed with the `curl` command above it isn't
quarantined, so it opens without a prompt. If you downloaded the archive in a browser,
macOS will refuse to open it: try to open it once, then System Settings › Privacy &
Security › Open Anyway (on macOS 14 and earlier, right-click › Open also works), or run

```
xattr -dr com.apple.quarantine "/Applications/Capture Room.app"
```

## SmartScreen

The Windows app isn't code-signed. Installed with the PowerShell command above it isn't
marked as downloaded, so it starts without a prompt. If you downloaded the archive in a
browser, Windows may stop it with "Windows protected your PC": click More info › Run
anyway, or unblock the files first:

```
Get-ChildItem -Recurse "$env:LOCALAPPDATA\Capture Room\app" | Unblock-File
```

If Smart App Control is on (Windows 11), it may block the app however it was installed,
because it isn't signed.

## Uninstall

### macOS

```
curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh | bash -s -- --uninstall
```

Stops the service and removes the app and its login item. The database stays in
`~/Library/Application Support/Capture Room`; add `--purge` to also remove it and the
logs in `~/Library/Logs/Capture Room`. Recordings in `~/capture-room` are never removed.

### Linux

```
curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh | bash -s -- --uninstall
```

Stops and removes the service and the app, and turns lingering off again if the install
turned it on. The database stays in `~/.local/share/capture-room`; add `--purge` to also
remove it and the logs in `~/.local/state/capture-room`. The GStreamer packages stay
installed. Recordings in `~/capture-room` are never removed.

### Windows

```
& ([scriptblock]::Create((irm https://github.com/JavenKazebee/capture-room/releases/latest/download/install.ps1))) -Uninstall
```

Stops it and removes the app, its logon task and Start menu shortcut. The database stays
in `%LOCALAPPDATA%\Capture Room\data`; add `-Purge` to also remove it and the logs in
`%LOCALAPPDATA%\Capture Room\logs`. Recordings in `~\capture-room` are never removed.

For the ports to allow in a firewall, see [network.md](network.md).
