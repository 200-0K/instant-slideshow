//! Gives the Windows exe its icon and name, which Explorer, the taskbar
//! and "Open with" show.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    // Icon 1, which the window loads too (`app::window_icon`).
    res.set_icon("assets/icon.ico").set("FileDescription", "Instant Slideshow").set("ProductName", "Instant Slideshow");
    res.compile_for(env!("CARGO_PKG_NAME")).expect("embedding the icon in the exe");
}
