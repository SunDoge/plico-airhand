fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        const ICON: &str = "assets/plico-airhand.ico";
        println!("cargo:rerun-if-changed={ICON}");
        println!("cargo:rerun-if-changed=Cargo.toml");
        tauri_winres::WindowsResource::new()
            .set_icon(ICON)
            .set("ProductName", "PlicoAirhand")
            .set("FileDescription", "PlicoAirhand")
            .set("OriginalFilename", "PlicoAirhand.exe")
            .compile()
            .expect("embed Windows icon and version");

        // Plico's window and tray APIs accept raw RGBA pixels.
        let icons = ico::IconDir::read(std::fs::File::open(ICON).unwrap()).unwrap();
        let image = icons
            .entries()
            .iter()
            .find(|entry| entry.width() == 32 && entry.height() == 32)
            .expect("32px Windows icon")
            .decode()
            .unwrap();
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("icon.rgba"), image.rgba_data()).unwrap();
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // The official GStreamer dylibs use @rpath install names. Prefer the
        // bundled framework directory. Dev builds also need the installed SDK.
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        if std::env::var("PROFILE").as_deref() == Ok("debug") {
            println!(
                "cargo:rustc-link-arg=-Wl,-rpath,/Library/Frameworks/GStreamer.framework/Versions/1.0/lib"
            );
        }
    }
}
