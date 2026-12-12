//! Embed the hex-nut icon into ferrocord.exe and ferrocordw.exe.
//! Checked at run time: build.rs runs on the host, so `cfg!(windows)` would be
//! wrong when cross-compiling.

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .compile()?;
    }
    Ok(())
}
