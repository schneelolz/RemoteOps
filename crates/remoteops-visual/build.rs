fn main() {
    println!("cargo:rerun-if-env-changed=REMOTEOPS_CROSSDESK_CAPTURE_SHA256");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .define("NOMINMAX", None)
        .define("UNICODE", None)
        .define("_UNICODE", None);
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        build.flag("/utf-8").flag("/EHsc");
    }
    println!("cargo:rerun-if-changed=native/visual_win32.cpp");
    build.file("native/visual_win32.cpp");
    build.compile("remoteops_visual_win32");
    for lib in [
        "user32",
        "gdi32",
        "ole32",
        "oleaut32",
        "uuid",
        "shcore",
        "windowscodecs",
        "uiautomationcore",
        "advapi32",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
