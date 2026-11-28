# Capture Room

> [!WARNING]
> **Alpha.** Capture Room may be unstable, and you may run into bugs.

Multi-feed capture, playout and instant replay for live video. Record every camera
as its own file, replay the last moments on demand, and play to screens and streams,
from one computer or several working together. It is controlled from your browser and
runs on macOS, Linux and Windows.

![The Record page: three live feeds with level meters and a Record button each](docs/images/record.png)

## Features

- **Multi-feed ISO recording:** record each source to its own file, at the same time.
- **Instant replay:** give a source a rolling replay buffer, then play back what
  just happened on a channel.
- **Playout channels:** play media and replays out over NDI, SRT, RTSP and WebRTC (WHEP).
- **Inputs:** NDI, Blackmagic DeckLink, capture devices, RTSP, SRT, RTMP, HLS and UDP
  streams, and WHIP publishers such as OBS.
- **Multi-node controller:** any node can also control other nodes on the network, from
  one UI.
- **Schedules:** record sources or play a channel's playlist at a set time or on a repeat.
- **Resolve markers:** download a recording's markers as an EDL for DaVinci Resolve.

## Install

| OS | Install | Needs |
|---|---|---|
| macOS | `curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh \| bash` | macOS 11 or later, Apple Silicon or Intel |
| Linux | `curl -fsSL https://github.com/JavenKazebee/capture-room/releases/latest/download/install.sh \| bash` | x86_64; Ubuntu 24.04+, Debian 13+, or Arch and derivatives |
| Windows | `irm https://github.com/JavenKazebee/capture-room/releases/latest/download/install.ps1 \| iex` | Windows 10 or 11, x64; in PowerShell, not as administrator |

For NDI, install [NDI Tools](https://ndi.video/tools/), which installs the NDI Runtime.
Without it the node starts but has no NDI sources or outputs.

Options, per-OS details, NDI on Linux, Gatekeeper and SmartScreen, and uninstalling are
in the [install guide](docs/install.md). Ports to open between machines are in
[docs/network.md](docs/network.md).

## Getting started

1. **Open the UI.** Click the menu bar icon (the tray icon on Windows and Linux) › Open
   Capture Room; it opens the browser already signed in. A node without a menu bar (run
   from a terminal) prints a one-time sign-in link instead, good for 10 minutes. From
   another computer, go to `https://<machine>:7700`, accept the self-signed certificate,
   and sign in with the access token (menu bar › Copy Access Token, or
   `capture-room access-token show`; [CLI paths](docs/install.md#cli-paths)).
2. **Set the access token on the controller** (Settings › Access token) before adding
   nodes, if you want one of your own. Nodes you add take the controller's token, and a
   change made later is pushed to them.
3. **Add nodes.** On the controller's Nodes page, turn on Controller. Nodes on the same
   network appear under Found on the network; Approve each with its pairing code. A node
   on another subnet: Add node, with its address (`192.168.1.20:7700`) and pairing code.
   The pairing code is in that node's menu bar (Pairing Code), or run
   `capture-room access-token show` on it. It changes once used. A node already using the
   controller's token needs no code.
4. **WHIP from OBS.** Each WHIP source has its own port and bearer token, shown in the
   source's settings with the address to publish to:
   `http://<node>:<port>/whip/endpoint` (port 8890 by default). In OBS 30 or later:
   Settings › Stream, Service: WHIP, Server: that address, Bearer Token: the source's
   token. One publisher at a time.

Setup › Checks shows what a node is missing (permissions, NDI, the clock) and, from a
controller, which of its ports are reachable.

## Develop

See [CONTRIBUTING.md](CONTRIBUTING.md).

## Security

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).

## License

Copyright © 2026 Javen Kazebee.

Capture Room is free software under the [GNU General Public License v3.0 or later](LICENSE).
The macOS and Windows apps bundle GStreamer, including GPL encoders (x264, x265); on
Linux it uses the distro's GStreamer.
