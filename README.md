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

## Features

### Library & Discovery
- **FTP & HTTP Directory Crawling**: Concurrent background BFS crawler with live incremental library updates, folder exclusion lists, server health ping checks, scheduled auto-sync, and JSON server import/export.
- **Live Directory Browser**: Browse any server's raw folder tree directly and stream files without waiting for a full index.
- **Smart Categorization**: Automatically parses titles, years, resolutions (`4K`/`1080p`/`720p`), seasons, episodes, and fansub conventions into **Movies**, **TV Shows**, **Anime**, and **Docs & Others**.
- **Duplicate Merging & Version Picker**: Automatically groups multiple sources/qualities of the same title so you can pick the best server or encode before playing.
- **Curation & Productivity**: **Continue Watching**, **My List (Watchlist)**, **Custom Playlists**, **Collections & "More Like This"**, **Watched** badges, **Global Command Palette (`Ctrl+K`)**, and **Watch Stats & Insights**.
- **Optional TMDB Enrichment**: Enter your own TMDB API key in Settings to automatically fetch and locally cache posters, backdrops, ratings, genres, and synopses — plus manual **Fix Match** per title.

### Built-in Cinema Player
- **Out-of-the-Box Playback**: Powered by bundled **FFmpeg / FFprobe** + **Rodio** with optional hardware-accelerated decoding (`-hwaccel auto`) and native 1080p Lanczos scaling.
- **Subtitles**: Embedded MKV/MP4 tracks, sidecar `.srt`/`.vtt`/`.ass` files, local subtitle file browser, **OpenSubtitles** online search & download, live sync delay (`±0.1s` / `±0.5s`), and customizable size, color, background, **Bold**, and **Italic** styles.
- **Audio & Playback Controls**: Multi-audio track switching, **Audio EQ presets** (Flat, Dialogue Boost, Night Mode, Bass Boost), volume slider up to `150%`, playback speed (`0.5x`–`2.0x`), aspect ratio cycling, **3D SBS / OU → 2D** auto-conversion, **A–B Repeat**, **Sleep Timer**, **PNG Snapshots**, **Always-on-Top**, and **Screen Lock**.
- **Episode Flow**: MKV chapter navigation, **+85s Skip Intro**, automatic resume, and a **15-second Up-Next** auto-play countdown for TV & Anime episodes.
- **External Player Picker**: Auto-detects Windows default and installed players (VLC, mpv, PotPlayer, MPC-HC, etc.) and supports custom `.exe` paths.

### Offline Downloads & Desktop Polish
- **Resumable Download Manager**: Queue individual titles or **Batch Download** an entire season with pause/resume, configurable speed limiter, live toast notifications, and offline playback.
- **Theme Studio**: 7 curated themes (`VeloFTP Studio`, `Midnight Cinema`, `AMOLED Pitch`, `Crimson Theater`, `Tokyo Sakura`, `Emerald Nord`, `Daylight Frost`) with custom accent colors, poster density, corner geometry, and `prefers-reduced-motion` support.
- **Native Windows Integration**: Custom frameless titlebar, **Start automatically at Windows startup**, **Close to System Tray**, automatic hardware/software renderer fallback for older GPUs, and structured crash logs in `%LOCALAPPDATA%\VeloFTP\logs`.

---

## Installation (Windows x64)

Download the latest release from the [**GitHub Releases**](https://github.com/ViCiAsh/VeloFTP/releases/latest) page:

1. **Windows Installer (Recommended)**: Run `VeloFTP-Setup-v1.0.0.exe`
   - Installs VeloFTP into `Program Files\VeloFTP`.
   - **Bundles `ffmpeg.exe` and `ffprobe.exe`** so the built-in player works immediately out of the box.
   - Automatically installs the **Microsoft Visual C++ 2015–2022 Redistributable (x64)** if it is not already present on your PC.
2. **Portable ZIP**: Extract `VeloFTP-v1.0.0-windows-x86_64.zip` anywhere and run `VeloFTP.exe` (`ffmpeg.exe` and `ffprobe.exe` are included alongside the executable).

> **Note:** All user data, indexed libraries, poster caches, settings, and logs are stored in standard Windows AppData folders (`%LOCALAPPDATA%\VeloFTP` / `%APPDATA%\VeloFTP`), never inside `Program Files`.

---

## Player Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Space` / `K` | Play / Pause |
| `←` / `→` | Seek `-10s` / `+10s` |
| `J` / `L` | Seek `-30s` / `+30s` |
| `↑` / `↓` | Volume Up / Down |
| `M` | Mute / Unmute |
| `F` | Toggle Fullscreen |
| `B` | Cycle Audio Track |
| `V` | Cycle Subtitle Track |
| `G` / `H` | Subtitle Delay `-0.1s` / `+0.1s` |
| `[` / `]` / `\` | Playback Speed `-` / `+` / Reset (`1.0x`) |
| `N` | Next Episode |
| `PgDn` | Skip Intro (`+85s`) |
| `D` | Cycle 3D → 2D Mode |
| `R` | Cycle Aspect Ratio |
| `O` | Toggle Always-on-Top |
| `Ctrl+K` | Global Command Palette (Library) |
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
cargo test
```

### Building the Windows Installer Locally
See [BUILDING_INSTALLER.md](BUILDING_INSTALLER.md) for instructions on packaging `VeloFTP-Setup-v1.0.0.exe` with Inno Setup 6 (`ISCC.exe`).

---

## License

VeloFTP is free and open-source software licensed under the **GNU General Public License v3.0 (GPLv3)**. See [LICENSE](LICENSE) for the full license text.

Copyright © 2026 **ViCiAsh**.
