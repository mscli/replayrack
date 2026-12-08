//! Embeds the application icon and version information into the Windows executable.

fn main() {
    println!("cargo:rerun-if-changed=assets/replayrack.ico");
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/replayrack.ico");
            res.set("ProductName", "ReplayRack");
            res.set("FileDescription", "ReplayRack");
            res.set("OriginalFilename", "replayrack.exe");
            // Only the app: the test game in examples/ must not pass for it.
            if let Err(e) = res.compile_for("replayrack") {
                println!("cargo:warning=failed to embed Windows resources: {e}");
            }
        }
    }
}
