use std::path::PathBuf;

fn main() {
    let icon_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/atalho.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());

    let target_os = std::env::var("CARGO_CFG_TARGET_OS")
        .expect("Cargo must provide the target operating system");
    if target_os == "windows" {
        winres::WindowsResource::new()
            .set_icon(icon_path.to_str().expect("icon path must be valid UTF-8"))
            .compile()
            .expect("failed to embed the Atalho application icon");
    }
}
