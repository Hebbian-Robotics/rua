fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    // CONSTRAINT: WebRTC's Objective-C categories are in a static archive and otherwise
    // stripped, causing missing selectors when the publisher starts on macOS.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bin=hebbian-rua-media=-ObjC");
    }
}
