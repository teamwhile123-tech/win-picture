use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.manifest");

    #[cfg(target_os = "windows")]
    {
        let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/app.manifest");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest_path.display()
            );
        }
    }
}
