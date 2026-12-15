# Torrent Engine Build Instructions

## Default Build (No Torrent Support)

The default build does not include libtorrent support and requires no additional dependencies:

```sh
cargo build
cargo test
cargo run
```

## Torrent Engine Build

To enable torrent playback support, you need to build with the `torrent-engine` feature. This requires:

1. **vcpkg** - C++ package manager for Windows
2. **libtorrent 2.1.1** - Installed via vcpkg

### Windows Setup

1. Install vcpkg (if not already installed):
   ```powershell
   git clone https://github.com/Microsoft/vcpkg.git C:\vcpkg
   C:\vcpkg\bootstrap-vcpkg.bat
   ```

2. Install libtorrent with static CRT:
   ```powershell
   C:\vcpkg\vcpkg install libtorrent:x64-windows-static
   ```

3. Set environment variables:
   ```powershell
   $env:VCPKG_ROOT = "C:\vcpkg"
   $env:VCPKGRS_TRIPLET = "x64-windows-static"
   ```

4. Build with torrent-engine feature:
   ```powershell
   cargo build --features torrent-engine
   cargo test --features torrent-engine
   cargo run --features torrent-engine
   ```

### CI Configuration

The GitHub Actions workflow includes a matrix build that tests both:
- Default configuration (no torrent support)
- Torrent-engine configuration (with libtorrent)

### Verification

To verify libtorrent is linked correctly:

```powershell
cargo test --features torrent-engine torrent_engine
```

This should print the libtorrent version (e.g., "2.0.x") when the feature is enabled, or "libtorrent not available" when disabled.

## Native Dependencies

- libtorrent-sys is pinned to commit `f585ab6eda9b1411034548c131bb0dc30c6f5f9e` from stremio-native/stream-server
- Uses libtorrent 2.1.1 via vcpkg with static linking
- OpenSSL is statically linked via vcpkg dependencies
- No runtime DLLs required when built with `x64-windows-static`
