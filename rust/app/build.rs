use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../../app.ico");
    println!("cargo:rerun-if-changed=../../app.manifest");
    println!("cargo:rerun-if-changed=../../domains.json");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // Embed icon and VersionInfo via winres without attaching requireAdministrator
        // to unit-test binaries, which must run unelevated under `cargo test`.
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../app.ico");
        res.set("ProductName", "WattLite");
        res.set("FileDescription", "WattLite 游戏加速器（纯 Rust 独立版）");
        res.set("FileVersion", "1.1.0.0");
        res.set("ProductVersion", "1.1.0.0");
        if let Err(err) = res.compile() {
            println!("cargo:warning=failed to embed Windows resources: {err}");
        }

        // Attach app.manifest (requireAdministrator + PerMonitorV2 DPI) only to WattLite.exe.
        let manifest_dir =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()));
        let manifest_path = manifest_dir
            .join("..")
            .join("..")
            .join("app.manifest")
            .canonicalize()
            .unwrap_or_else(|_| manifest_dir.join("..").join("..").join("app.manifest"));
        let manifest_str = manifest_path.to_string_lossy();
        let clean_manifest = manifest_str.strip_prefix(r"\\?\").unwrap_or(&manifest_str);

        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bin=WattLite=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg-bin=WattLite=/MANIFESTINPUT:{clean_manifest}");
            println!(
                "cargo:rustc-link-arg-bin=WattLite=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'"
            );
        }
    }
}
