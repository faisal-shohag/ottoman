fn main() {
    // Icon and version info in the exe; the tray loads assets/tray.png at compile time instead.
    embed_resource::compile("assets/ottoman.rc", embed_resource::NONE).manifest_optional().unwrap();
}
