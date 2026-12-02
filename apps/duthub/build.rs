fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg-bin=duthub=/STACK:8388608");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../desktop/assets/app.ico");
        res.set("FileDescription", "duthub");
        res.set("ProductName", "Duthub");
        res.compile()
            .expect("embed Windows resources from ../desktop/assets/app.ico");
    }
}
