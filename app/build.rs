// Embeds assets/icon.ico into the exe so Explorer, the taskbar pin and
// shortcuts show the app icon (the window icon is set separately in gui.rs),
// and the version from Cargo.toml so the file properties show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    let var = |name: &str| std::env::var(name).expect(name);
    let macros = [
        format!("VER_MAJOR={}", var("CARGO_PKG_VERSION_MAJOR")),
        format!("VER_MINOR={}", var("CARGO_PKG_VERSION_MINOR")),
        format!("VER_PATCH={}", var("CARGO_PKG_VERSION_PATCH")),
        format!("VER_FULL={}", var("CARGO_PKG_VERSION")),
    ];
    embed_resource::compile("assets/app.rc", &macros)
        .manifest_optional()
        .expect("embed app icon and version");
}
