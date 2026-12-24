use std::env;

fn main() {
    println!("cargo:rerun-if-changed=assets/flashrefresh.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is set by Cargo");
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("assets/flashrefresh.ico");
    resource.set_language(0x0409);
    resource.set("ProductName", "FlashRefresh");
    resource.set(
        "FileDescription",
        "FlashRefresh - NAND retention refresh for removable flash media",
    );
    resource.set("OriginalFilename", "FlashRefresh.exe");
    resource.set("ProductVersion", &version);
    resource.set("FileVersion", &version);
    resource.set(
        "LegalCopyright",
        "Copyright (c) 2026 FlashRefresh contributors",
    );
    resource
        .compile()
        .expect("failed to compile Windows icon and version resources");
}
