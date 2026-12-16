fn main() {
    println!("cargo:rustc-check-cfg=cfg(syzygy_windows_app)");
    #[cfg(feature = "desktop")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/syzygy.ico");
        println!("cargo:rerun-if-changed=assets/syzygy.rc");
        embed_resource::compile_for("assets/syzygy.rc", ["syzygy"], embed_resource::NONE)
            .manifest_required()
            .expect("embed the Syzygy application icon");
    }
}
