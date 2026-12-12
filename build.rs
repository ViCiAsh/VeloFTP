fn main() {
    slint_build::compile(".").expect("Slint build failed");

    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=ui/assets/icon.ico");
        if std::path::Path::new("ui/assets/icon.ico").exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("ui/assets/icon.ico");
            if let Err(e) = res.compile() {
                println!("cargo:warning=Failed to embed icon.ico: {e}");
            }
        }
    }
}
