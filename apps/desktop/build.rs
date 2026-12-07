fn main() {
    // Windows: Embed application icons (Resource ID 1 — gpui load_icon will be loaded from here)
    // along with version information. The icon lives in the repository-level assets tree.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // GPUI constructs nested settings panels on the main thread. Debug
        // builds retain intermediate layout values and need more stack reserve.
        println!("cargo:rustc-link-arg-bin=duthub-client=/STACK:8388608");
        println!("cargo:rerun-if-changed=../../assets/images/app-icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/images/app-icon.ico");
        res.set("FileDescription", "duthub");
        res.set("ProductName", "Duthub");
        res.compile()
            .expect("Failed to embed Windows resources. The app-icon.ico file must be located in the repository assets/images/ directory.");
    }
}
