# VeloFTP

A fast, modern desktop media browser and cinema streamer for **FTP** and **HTTP directory index** servers, built with **Rust** and **Slint**.

## Features

- **FTP & HTTP Directory Crawling:** Connect to `ftp://` servers and Apache/Nginx/H5AI HTTP directory indexes, with background BFS indexing into a zero-SQL embedded `redb` database.
- **Smart Categorization:** Automatically organizes your library into **Movies**, **TV Shows**, **Anime** (fansub & folder detection), and **Documentaries & Others**, with instant cross-server search and server/sort filters.
- **Built-in Cinema Player:** FFmpeg + Rodio player with live SRT/VTT/ASS subtitle rendering (embedded, sidecar, or local files + sync delay & styling), multi-audio track switching, playback speed (`0.5x`–`2.0x`), volume boost (`0%`–`150%`), aspect ratio cycling, screen lock, automatic **3D SBS / OU → 2D** conversion, and automatic playback resume.
- **External Player Picker:** Automatically detects Windows default and installed video apps (VLC, mpv, PotPlayer, MPC-HC, etc.) and lets you add custom `.exe` players.
- **Offline Downloads:** Download movies, episodes, and anime with live progress bars and offline playback.
- **Optional TMDB Enrichment:** Add a TMDB API key in Settings to fetch and locally cache posters, backdrops, ratings, and synopses.
- **Theme Studio:** 7 curated themes (`VeloFTP Studio`, `Midnight Cinema`, `AMOLED Pitch`, `Crimson Theater`, `Tokyo Sakura`, `Emerald Nord`, `Daylight Frost`) with custom accent colors, poster density, and corner geometry.

## Build & Run

```sh
cargo run
```

Requires `ffmpeg` and `ffprobe` on `PATH` for the built-in player (otherwise falls back to external players).
