fn main() {
    // GPUI loads the window class icon from resource 1, also used by both trays.
    #[cfg(windows)]
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        const ICON: &str = "../../brand/magicdown.ico";
        println!("cargo:rerun-if-changed={ICON}");
        winresource::WindowsResource::new()
            .set_icon_with_id(ICON, "1")
            .compile()
            .expect("embed Magic Down icon");
    }
}
