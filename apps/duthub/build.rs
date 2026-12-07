fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg-bin=duthub=/STACK:8388608");
        // The icon lives in the repository-level assets tree, outside this package.
        println!("cargo:rerun-if-changed=../../assets/images/app-icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/images/app-icon.ico");
        res.set("FileDescription", "duthub");
        res.set("ProductName", "Duthub");
        res.compile()
            .expect("embed Windows resources from ../../assets/images/app-icon.ico");
    }
}
