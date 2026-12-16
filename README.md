<div align="center">
  <img src="git_assets/Logo.jpeg" alt="VeloFTP Banner" width="100%" />

  <h1>VeloFTP</h1>
  <p><strong>A fast, modern desktop cinema browser and streamer for FTP &amp; HTTP directory index media servers.</strong></p>
  <p>Built with <strong>Rust</strong> and <strong>Slint</strong> — zero external database required, hardware-accelerated UI, and a full-featured built-in cinema player.</p>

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

**VeloFTP** turns raw FTP (`ftp://`) and HTTP directory index (`http://` / `https://`) servers (such as local ISP/BDIX media servers, Apache/Nginx autoindex, or H5AI indexes) into a sleek, Netflix-style desktop library.

Add one or more servers, index them in the background into an embedded zero-SQL database (`redb`), and stream immediately with the built-in cinema player — or launch any external player like VLC, mpv, or PotPlayer.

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

### Library & Discovery
- **FTP & HTTP Directory Crawling**: Concurrent background BFS crawler with live incremental library updates, folder exclusion lists, server latency & throughput checks (`Ping All`), scheduled auto-sync, and JSON server import/export.
- **Live Directory Browser**: Browse any server's raw folder tree directly and stream files without waiting for a full index.
- **Smart Categorization**: Automatically parses titles, years, resolutions (`4K`/`1080p`/`720p`), seasons, episodes, and fansub conventions into **Movies**, **TV Shows**, **Anime**, and **Docs & Others**.
- **Duplicate Merging & Version Picker**: Automatically groups multiple sources/qualities of the same title so you can pick the best server or encode before playing.
- **Curation & Discovery**: **Continue Watching** (with per-item remove & Clear History), **My List (Watchlist)**, **Custom Playlists**, **Collections & "More Like This"**, **Watched** badges, **Surprise Me** random unwatched picker, **Watch Trailer** preview, and **Watch Stats & Insights**.
- **Optional TMDB Enrichment**: Enter your own TMDB API key in Settings to automatically fetch and locally cache posters, backdrops, ratings, genres, and synopses — plus manual **Fix Match** per title.

### Built-in Cinema Player
- **Out-of-the-Box Playback**: Powered by bundled **FFmpeg / FFprobe** + **Rodio** with optional hardware-accelerated decoding (`-hwaccel auto`) and native 1080p Lanczos scaling.
- **Natural Cinema Controls**: Click anywhere to pause/resume, scroll wheel to adjust volume (`0%`–`150%`), centered Play/Pause with **Previous / Next Video** switching, live **OSD feedback pill**, **Mini Floating Player (PiP)**, **Stats for Nerds (`I`)**, and **Windows hardware media keys** support.
- **Subtitles Studio**: Embedded MKV/MP4 tracks, sidecar `.srt`/`.vtt`/`.ass` auto-load (including for offline videos), local file browser, **OpenSubtitles** online search & download, live sync delay (`±0.1s` / `±0.5s`), **percentage size slider + direct input (`50%`–`250%`)**, **vertical position slider**, and Bold/Italic/Color/Background styles.
- **Audio & Playback Controls**: Multi-audio track switching, **Preferred Default Audio & Subtitle Languages**, **Audio EQ presets** (Normal, Dialogue Boost, Night Mode, Bass Boost), playback speed (`0.5x`–`2.0x`), aspect ratio cycling, **3D SBS / OU → 2D** auto-conversion, **A–B Repeat**, **Sleep Timer**, **PNG Snapshots**, **Always-on-Top**, and **Screen Lock**.
- **Episode Flow**: **In-player Season Episode switcher drawer**, MKV chapter markers, **customizable Skip Intro** (toggle + custom duration), automatic resume, and a **15-second Up-Next** auto-play countdown for TV & Anime episodes.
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
| `S` | Skip Intro (customizable duration) |
| `PageUp` / `N` | Previous / Next Video |
| `I` | Toggle Stats for Nerds |
| `W` | Toggle Mini Floating Player (PiP) |
| `D` | Cycle 3D → 2D Mode |
| `R` | Loop Video |
| `T` | Toggle Always-on-Top |
| `P` | Save PNG Snapshot |
| `Esc` | Close Drawer / Exit Player |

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
