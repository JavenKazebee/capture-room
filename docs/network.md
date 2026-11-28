# Network

Allow these in a firewall between nodes, controllers and the browsers that use them.

| Port | Protocol | What | When |
|---|---|---|---|
| 7700 | TCP | API, web UI (HTTPS; plain HTTP is redirected, except WHEP and from localhost), WHEP outputs | Always. `--port` |
| 5353 | UDP | mDNS, to find nodes (`_capture-room._tcp`) | Always |
| 7800 | UDP | Controller's clock, which nodes follow | Controllers. API port + 100, or `--clock-port` |
| 8554 | TCP | RTSP outputs | Once a channel has an RTSP output |
| 8890 (default) | TCP | WHIP ingest, plain HTTP | Per WHIP source, its own port |
| set in the URL | UDP | SRT listeners (`srt://:9000`), UDP stream inputs | Per stream input or SRT output that listens |
| 319, 320 | UDP | PTP | When the clock follows a PTP grandmaster |
| ephemeral | UDP | WebRTC media (WHIP and WHEP) and RTSP media over UDP | Per viewer or publisher |
| 5959, 5960 and up | TCP/UDP | NDI (per NDI's documentation) | NDI sources and outputs |

Nodes also make outgoing HTTPS requests to GitHub to check for updates.
