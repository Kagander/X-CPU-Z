//! Embed the Windows icon and version block into the executable.
//!
//! egui sets the icon of the running window, which is what the taskbar shows.
//! Explorer never asks the program: it reads the RT_GROUP_ICON resource out of
//! the file on disk, so without this the file itself has the default icon even
//! though the running window does not. Resources are a Windows concept and the
//! other platforms get their icons elsewhere - macOS from the bundle, Linux
//! from the window icon - so this does nothing for them.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    println!("cargo:rerun-if-changed=../../assets/icon.ico");

    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/icon.ico");
    // Explorer's details pane and the file properties dialog read these.
    res.set("ProductName", xcpuz_display_name());
    res.set("FileDescription", xcpuz_display_name());
    res.set("OriginalFilename", "X-CPU-Z.exe");
    res.set("LegalCopyright", "MIT licensed");

    // A failure here means the icon would silently be missing from the build,
    // which is the whole bug this file exists to fix. Stop instead.
    res.compile()
        .expect("could not embed the Windows resources");
}

/// The display name lives in xcpuz-core, which a build script cannot link
/// against. Keeping the literal here means it has to be kept in step, so the
/// crate has a test that compares the two.
fn xcpuz_display_name() -> &'static str {
    "X-CPU-Z"
}
