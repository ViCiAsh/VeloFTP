<div align="center">
  <img src="git_assets/Logo.jpeg" alt="VeloFTP Banner" width="100%" />

  <h1>VeloFTP</h1>
  <p><strong>A fast, modern desktop cinema browser and streamer for FTP, HTTP index servers, and Stremio/Torrent addons.</strong></p>
  <p>Built with <strong>Rust</strong> and <strong>Slint</strong> — zero external database required, hardware-accelerated UI, Trakt.tv sync, and a full-featured built-in cinema player.</p>

  <p>
    <a href="https://github.com/ViCiAsh/VeloFTP/releases/latest">
      <img src="https://img.shields.io/github/v/release/ViCiAsh/VeloFTP?style=for-the-badge&color=22C55E" alt="Latest Release" />
    </a>
    <a href="LICENSE">
      <img src="https://img.shields.io/badge/License-GPLv3-blue?style=for-the-badge" alt="License: GPLv3" />
    </a>
    <img src="https://img.shields.io/badge/Platform-Windows%20x64-0078D6?style=for-the-badge" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Built%20With-Rust%20%2B%20Slint-DEA584?style=for-the-badge" alt="Built with Rust + Slint" />
  </p>
</div>

---

## Overview

**VeloFTP** turns raw FTP (`ftp://`), HTTP directory index (`http://` / `https://`) servers (such as local ISP/BDIX media servers, Apache/Nginx autoindex, or H5AI indexes), and **Stremio-compatible Torrent/HTTP addons** into a sleek, Netflix-style desktop cinema app.

Discover titles through **TMDB-first catalogs**, track your library and airing schedules with **Trakt.tv** sync, and stream immediately via on-demand FTP search or built-in **librqbit** P2P streaming inside the hardware-accelerated cinema player — or launch any external player like VLC, mpv, or PotPlayer.

---

## Preview

### Home & Curated Shelves
![VeloFTP Home](git_assets/Home.jpg)

### Movies Library & Genre Filters
![VeloFTP Movies](git_assets/Movies.jpg)

### Built-in Cinema Player
![VeloFTP Player](git_assets/Player.jpg)

### Media Servers & Live Indexing
![VeloFTP Servers](git_assets/Servers.jpg)

---

## Features

### Discovery, Library & Airing Schedule
- **TMDB-First Discovery & Content Preferences**: Browse **Trending**, **Popular**, **Top Rated**, and **New Releases** across Movies, TV Shows, Anime, and Docs & Others with multi-select language & genre **Content Preferences** and paged **Refresh**.
- **Unified Library & List Statuses**: Organize saved FTP, Torrent, and Trakt titles with **Currently Watching**, **Plan to Watch**, **Completed**, **On Hold**, and **Dropped** statuses, hover quick-actions (toggle watched, remove), and split embedded `redb` storage (`media.redb` + `userdata.redb`).
- **Upcoming Episodes & Weekly Airing Calendar**: Live **Upcoming Episodes** strip in Library with cached anime/series posters, imminent release highlights (**Airs Today** / **Tomorrow**), Windows release notifications, and a full day-by-day **Airing Schedule** modal (`Mon`–`Sun`).
- **Series & Episode Ergonomics**: Hero **Continue / Resume / Play Next Episode** CTA, **Season Watched Progress Bar**, **Mark All / Mark Episode Range / Reset All**, plus inline **Episode Search**, **Hide Watched**, and **Oldest / Newest** sort controls.
- **Trakt.tv Integration**: OAuth PKCE sign-in, two-way watch history & watchlist sync, live playback scrobbling, and 1–10 star ratings.

### Sources: FTP/HTTP & Stremio/Torrent Addons
- **Lightweight Path-Only FTP/HTTP Indexing & Live Search**: Fast concurrent BFS path indexing with incremental on-demand live FTP stream search, folder exclusion lists, server latency checks (`Ping All`), scheduled auto-sync, JSON server import/export, and a **Live Directory Browser**.
- **Stremio Addon Plugins & Built-in Torrent Streaming**: Install Stremio-compatible HTTP & torrent addons (including one-click **AniScraper** preset), stream directly via embedded **librqbit** P2P engine or **Magnet / InfoHash** modal, and filter streams by quality (`4K`/`1080p`/`720p`), plugin, direct vs P2P, seeders, or size.

### Built-in Cinema Player
- **Out-of-the-Box Playback**: Powered by bundled **FFmpeg / FFprobe** + **Rodio** with optional hardware-accelerated decoding (`DXVA2 / D3D11VA`), native Lanczos scaling, and **seamless single-frame borderless fullscreen** on Windows.
- **Smart Intro / Outro Skipping**: Automatically detects OP/ED intervals from **embedded MKV/MP4 video chapters** (with multilingual + generic chapter heuristics) and **AniSkip v2** (season-aware Jikan lookup + caching), displays colored **OP/ED highlights on the seek bar**, shows a dynamic floating **Skip Intro / Skip Outro** pill, and offers an optional **Auto-Skip** toggle right in Player Settings — alongside the customizable fixed-duration fallback.
- **Natural Cinema Controls**: Click anywhere to pause/resume, scroll wheel to adjust volume (`0%`–`150%`), centered Play/Pause with **Previous / Next Video** switching, live **OSD feedback pill**, **Mini Floating Player (PiP)**, **Stats for Nerds (`I`)**, and **Windows hardware media keys** support.
- **Subtitles Studio**: Embedded MKV/MP4 tracks, sidecar `.srt`/`.vtt`/`.ass` auto-load (including for offline videos), local file browser, **OpenSubtitles** online search & download, live sync delay (`±0.1s` / `±0.5s`), **percentage size slider + direct input (`50%`–`250%`)**, **vertical position slider**, and Bold/Italic/Color/Background styles.
- **Audio & Playback Controls**: Multi-audio track switching, **Preferred Default Audio & Subtitle Languages**, **Audio EQ presets** (Normal, Dialogue Boost, Night Mode, Bass Boost), playback speed (`0.5x`–`2.0x`), aspect ratio cycling, **3D SBS / OU → 2D** auto-conversion, **A–B Repeat**, **Sleep Timer**, **PNG Snapshots**, **Always-on-Top**, and **Screen Lock**.
- **Episode Flow**: **In-player Season Episode switcher drawer**, MKV chapter markers, automatic resume, and a **15-second Up-Next** auto-play countdown for TV & Anime episodes.
- **Discord Rich Presence**: Optional toggle in Settings displays your currently playing title, resolution/codec, and **real-time video progress bar** on Discord.
- **External Player Picker**: Auto-detects Windows default and installed players (VLC, mpv, PotPlayer, MPC-HC, etc.) and supports custom `.exe` paths.

### Offline Downloads & Desktop Polish
- **Full Download Manager**: Live transfer speed & ETA, pause/resume/cancel/retry, **Pause All / Resume All / Clear Finished**, filter pills, configurable speed limiter, **Batch Season Download**, and **Delete** from disk.
- **Dedicated Downloaded Page**: Persistent offline video library that recursively scans your Settings download folder, displays cached posters offline, supports search & sorting, and plays directly inside the built-in or external player.
- **Theme Studio & Onboarding**: 3-step first-launch welcome wizard, 7 curated themes (`VeloFTP Studio`, `Midnight Cinema`, `AMOLED Pitch`, `Crimson Theater`, `Tokyo Sakura`, `Emerald Nord`, `Daylight Frost`), custom accent colors, poster density, corner geometry, and `prefers-reduced-motion` support.
- **Native Windows Integration**: Custom frameless titlebar, **Start automatically at Windows startup**, **Close to System Tray**, **Full JSON Backup & Restore**, automatic **GitHub Update Checker**, hardware/software renderer fallback, and structured crash logs in `%LOCALAPPDATA%\VeloFTP\logs`.

---

## Installation (Windows x64)

Download the latest release from the [**GitHub Releases**](https://github.com/ViCiAsh/VeloFTP/releases/latest) page:

1. **Windows Installer (Recommended)**: Run `VeloFTP-Setup-vX.Y.Z.exe`
   - Installs VeloFTP into `Program Files\VeloFTP`.
   - **Bundles `ffmpeg.exe` and `ffprobe.exe`** so the built-in player works immediately out of the box.
   - Automatically installs the **Microsoft Visual C++ 2015–2022 Redistributable (x64)** if it is not already present on your PC.
2. **Portable ZIP**: Extract `VeloFTP-vX.Y.Z-windows-x86_64.zip` anywhere and run `VeloFTP.exe` (`ffmpeg.exe` and `ffprobe.exe` are included alongside the executable).

> **Note:** All user data, indexed libraries, poster caches, settings, and logs are stored in standard Windows AppData folders (`%LOCALAPPDATA%\VeloFTP` / `%APPDATA%\VeloFTP`), never inside `Program Files`.

---

## Player Keyboard & Mouse Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Click` / `Space` / `K` | Play / Pause |
| `Double-Click` / `F` | Toggle Fullscreen |
| `Scroll Wheel` / `↑` `↓` | Volume Up / Down |
| `←` / `→` or `J` / `L` | Seek Backward / Forward |
| `M` | Mute / Unmute |
| `B` | Cycle Audio Track |
| `V` | Cycle Subtitle Track |
| `G` / `H` | Subtitle Delay `-0.1s` / `+0.1s` |
| `[` / `]` / `\` | Playback Speed `-` / `+` / Reset (`1.0x`) |
| `S` | Skip Intro / Outro (Embedded Chapter, AniSkip, or custom duration) |
| `PageUp` / `N` | Previous / Next Video |
| `I` | Toggle Stats for Nerds |
| `W` | Toggle Mini Floating Player (PiP) |
| `D` | Cycle 3D → 2D Mode |
| `R` | Loop Video |
| `T` | Toggle Always-on-Top |
| `P` | Save PNG Snapshot |
| `Esc` | Close Active Modal / Drawer / Exit Fullscreen or Player |

---

## Building From Source

### Prerequisites
- **Rust** (stable toolchain, `x86_64-pc-windows-msvc` on Windows)
- **FFmpeg & FFprobe** on `PATH` (or placed next to the compiled `veloftp.exe`)

### Build & Run
```powershell
git clone https://github.com/ViCiAsh/VeloFTP.git
cd VeloFTP
cargo run --release
```

### Run Unit Tests
```powershell
cargo test --locked
```

### Building the Windows Installer Locally
See [BUILDING_INSTALLER.md](BUILDING_INSTALLER.md) for instructions on packaging `VeloFTP-Setup-vX.Y.Z.exe` with Inno Setup 6 (`ISCC.exe`).

---

## License

VeloFTP is free and open-source software licensed under the **GNU General Public License v3.0 (GPLv3)**. See [LICENSE](LICENSE) for the full license text.

Copyright © 2026 **ViCiAsh**.
