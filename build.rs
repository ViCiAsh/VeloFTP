fn main() {
    slint_build::compile(".").expect("Slint build failed");

    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=ui/assets/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "VeloFTP")
            .set(
                "FileDescription",
                "VeloFTP — Fast Desktop Cinema Browser & Streamer for FTP & HTTP Media Servers",
            )
            .set("CompanyName", "VeloFTP")
            .set("LegalCopyright", "Copyright © 2026 VeloFTP")
            .set("OriginalFilename", "veloftp.exe")
            .set("InternalName", "veloftp");

        if std::path::Path::new("ui/assets/icon.ico").exists() {
            res.set_icon("ui/assets/icon.ico");
        }
        if let Err(e) = res.compile() {
            println!("cargo:warning=Failed to embed Windows resources: {e}");
        }
    }
}
