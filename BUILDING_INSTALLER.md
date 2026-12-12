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

### 2. Download `vc_redist.x64.exe` into `installer\`
*(Ignored by Git via `.gitignore` so the large Microsoft redistributable is never committed.)*
```powershell
Invoke-WebRequest `
  -Uri "https://aka.ms/vs/17/release/vc_redist.x64.exe" `
  -OutFile "installer\vc_redist.x64.exe" `
  -UseBasicParsing
```

### 3. Compile the Installer with `ISCC.exe`
```powershell
& "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" `
  "/DMyAppVersion=0.1.0" `
  "installer\setup.iss"
```

The finished installer will be created at:
```text
installer\Output\VeloFTP-Setup-v0.1.0.exe
```

## Automated GitHub Releases

Pushing a version tag automatically runs tests, compiles the release `.exe`, downloads `vc_redist.x64.exe`, builds the Inno Setup installer + portable `.zip`, and publishes a GitHub Release:

```powershell
git tag v0.1.0
git push origin v0.1.0
```
