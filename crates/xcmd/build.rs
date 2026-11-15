//! Build script: embeds the application icon into the Windows executable.
//! (The window/taskbar icon is set at run time on every platform.)

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("../../assets/icon.ico");
            // Needs the Windows SDK resource compiler; a missing one only
            // costs the Explorer icon, so don't fail the build over it.
            if let Err(e) = res.compile() {
                println!("cargo:warning=could not embed the application icon: {e}");
            }
        }
    }
}
