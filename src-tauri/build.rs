use std::path::PathBuf;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(mobile)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let frontend_dist = manifest_dir.join("../.build/frontend");
    let tauri_conf = manifest_dir.join("tauri.conf.json");
    let capabilities = manifest_dir.join("capabilities");

    println!("cargo:rerun-if-changed={}", frontend_dist.display());
    println!("cargo:rerun-if-changed={}", tauri_conf.display());
    println!("cargo:rerun-if-changed={}", capabilities.display());

    // Always run tauri_build. Cargo discards a build script's previous
    // directives whenever it reruns, so skipping this call (e.g. when the
    // embedded inputs are unchanged) drops the Windows resource/manifest
    // link args and the exe fails to start with STATUS_ENTRYPOINT_NOT_FOUND.
    tauri_build::build();
}
