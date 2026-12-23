# Pilcrow ¶ — Master Spec (v1, 23 Dec 2026)

## Problem
Kabir has 2 Windows machines + 4 Linux VPSes with no continuity between them. Existing tools cover pieces (MeshCentral/RustDesk/Guacamole = heavy remote desktop; code-server/VS Code tunnels = editor only; Filebrowser+ttyd = duct tape; Kasm/Selkies = container-first; Open WebUI Open Terminal = closest but tied to their AI stack). Pilcrow is one lightweight agent per machine + one panel: files, persistent terminal, real Chromium profile, system info. Open source, built to solve Kabir's own problem first.

## Architecture (decided 23 Dec 2026)
- **Agent ("subservice")**: Rust, single static binary per machine, auto-starts on boot (Windows service / systemd unit / launchd later). Runs as the installing user, so file access = that user's access. Highly lightweight; kills stray processes it spawned automatically.
- **Panel**: central web app, installable as desktop/mobile app (PWA first; Tauri shell later per house default). Accessible WITHOUT Tailscale; panel has its own login. Extremely customisable appearance + keyboard shortcuts.
- **Connectivity**: agents dial OUT to the panel (reverse connection, no inbound ports on machines, works behind NAT). Panel is the rendezvous/relay; direct peer path via Tailscale used opportunistically when both ends are on the tailnet (faster, less relay load), relay fallback otherwise. Constant sync heartbeat; dropped connections auto-reconnect with backoff; offline machines show last-known state, queued actions expire visibly rather than silently.
- **Auth**: panel login (own accounts; single-user first, multi-user-ready). Agent enrolment via one-time token from panel; per-machine revocable keys. Tailscale identity is a transport optimisation, never the auth requirement.

## V1 scope — everything, end to end (Kabir, 23 Dec 2026)
1. **File explorer** per machine: browse as the agent's user, upload/download, rename/move/delete, range-request streaming so video seeks, image/video/audio/PDF preview, markdown rendering, syntax-highlighted editor with save.
2. **Persistent terminal**: PTY sessions survive disconnects and panel reloads (tmux-style reattach, scrollback kept). Windows: PowerShell, cmd, WSL. Linux: login shell. Modelled on Open WebUI Open Terminal's PTY-over-WebSocket approach.
3. **Browser**: launch/attach the machine's real Chromium-family browser (Brave/Chrome/Edge) with the user's real profile. CDP screencast into canvas (Page.startScreencast), input via CDP Input domain. Quality modes like Open Terminal (fps/resolution/JPEG quality presets, adaptive to connection) fast enough to watch video on stable connections. Handle profile locking: detect running instance, attach via CDP port if available, else launch with remote-debugging on a copied/locked-safe profile path and say so plainly.
4. **System info** per machine: CPU/RAM/disk/network, uptime, OS, running processes (view + kill), agent version, connection status/last seen.
5. **Panel UX**: machine switcher, tabs per machine (files/terminal/browser/system), customisable theme/layout/density, remappable keyboard shortcuts, works on mobile.

## Non-goals v1
Full remote desktop (non-browser apps), macOS agent (later), file sync between machines (continuity = access, not sync), multi-tenant SaaS hosting.

## Decisions (Kabir, 23 Dec 2026)
- Panel hosting: proper shippable product, host anywhere. Kabir would host on Godspeed (his VPS); hosting panel on a Windows machine supported but unrecommended.
- Browser audio: unnecessary, v1 silent.
- Licence: GPL-3.0.
- Priority: joins the queue, not a priority in any way; does not jump Colonnade/Sakhi.

## Build order (spec-first workflow)
Feature specs one at a time: agent core + enrolment → terminal → files → system info → browser → panel polish. Buffy gets one feature spec at a time; Muse verifies GitHub head. Sequencing vs Colonnade launch (1 Jan 2027) and Sakhi/HackTheCure (27 Dec–3 Jan) to be decided by Kabir — Pilcrow does not jump the queue unasked.
