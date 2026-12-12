# Building the VeloFTP Windows Installer Locally

This guide explains how to compile and test the **Inno Setup** Windows installer (`VeloFTP-Setup-vX.Y.Z.exe`) on your local Windows PC before pushing a GitHub release tag.

## Prerequisites

1. **Rust toolchain** (`x86_64-pc-windows-msvc`)
2. **Inno Setup 6**: Download and install from [jrsoftware.org/isdl.php](https://jrsoftware.org/isdl.php) (default path: `C:\Program Files (x86)\Inno Setup 6\ISCC.exe`).

## Step-by-Step Local Build (PowerShell)

### 1. Build the Optimized Release Binary
```powershell
cargo build --release
```
This produces `target\release\veloftp.exe` with the embedded icon, Windows File Properties metadata, static CRT, and hardware + software Slint renderers.

### 2. Download `vc_redist.x64.exe` and `ffmpeg` / `ffprobe` into `installer\`
*(Both `installer/vc_redist.x64.exe` and `installer/ffmpeg/` are ignored by Git via `.gitignore` so large binaries are never committed.)*
```powershell
# Visual C++ 2015-2022 Redistributable (x64)
Invoke-WebRequest `
  -Uri "https://aka.ms/vs/17/release/vc_redist.x64.exe" `
  -OutFile "installer\vc_redist.x64.exe" `
  -UseBasicParsing

# FFmpeg & FFprobe (Windows x64 Essentials)
New-Item -ItemType Directory -Force -Path "installer\ffmpeg" | Out-Null
Invoke-WebRequest `
  -Uri "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip" `
  -OutFile "installer\ffmpeg\ffmpeg.zip" `
  -UseBasicParsing
Expand-Archive -Path "installer\ffmpeg\ffmpeg.zip" -DestinationPath "installer\ffmpeg\extracted" -Force
Copy-Item (Get-ChildItem "installer\ffmpeg\extracted" -Filter "ffmpeg.exe" -Recurse | Select-Object -First 1).FullName "installer\ffmpeg\ffmpeg.exe"
Copy-Item (Get-ChildItem "installer\ffmpeg\extracted" -Filter "ffprobe.exe" -Recurse | Select-Object -First 1).FullName "installer\ffmpeg\ffprobe.exe"
Remove-Item "installer\ffmpeg\ffmpeg.zip", "installer\ffmpeg\extracted" -Recurse -Force
```

### 3. Compile the Installer with `ISCC.exe`
```powershell
& "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" `
  "/DMyAppVersion=1.0.0" `
  "installer\setup.iss"
```

The finished installer will be created at:
```text
installer\Output\VeloFTP-Setup-v1.0.0.exe
```

## Automated GitHub Releases

Pushing a version tag automatically runs tests, compiles the release `.exe`, downloads `vc_redist.x64.exe` and FFmpeg/FFprobe, builds the Inno Setup installer + portable `.zip` with `SHA256SUMS.txt`, and publishes a GitHub Release:

```powershell
git tag v1.0.0
git push origin v1.0.0
```
