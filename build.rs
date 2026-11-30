// build.rs — Embed windd.exe into windd_setup.exe at compile time
//
// Single-file distribution: users download only windd_setup.exe,
// which contains windd.exe baked inside. No NSIS, no external packaging.
//
// Mechanism:
//   1. If target/release/windd.exe exists → copy it to OUT_DIR/windd_embedded.exe
//   2. If not (first build) → create an empty placeholder file
//   3. Pass the path via cargo:rustc-env=EMBEDDED_DIR so setup.rs can use
//      include_bytes!(concat!(env!("EMBEDDED_DIR"), "/windd_embedded.exe"))
//
// Note: build.rs's OUT_DIR differs from setup.rs's OUT_DIR, so we must
// pass the path via rustc-env rather than relying on env!("OUT_DIR").

use std::path::PathBuf;

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let dest = out_dir.join("windd_embedded.exe");

    // Find target/release/ from OUT_DIR (OUT_DIR = target/release/build/windd-<hash>/out)
    let target_release = out_dir
        .ancestors()
        .nth(3)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("target/release"));

    let windd_exe = target_release.join("windd.exe");

    // Always watch windd.exe. If it does not exist yet (first pass), Cargo
    // treats the missing path as dirty and re-runs this script on the next
    // build, so the second pass can embed the freshly built binary.
    println!("cargo:rerun-if-changed={}", windd_exe.display());

    if windd_exe.exists() {
        std::fs::copy(&windd_exe, &dest)
            .unwrap_or_else(|e| panic!("failed to copy windd.exe to OUT_DIR: {}", e));
    } else {
        // First build: windd.exe not ready yet. Create empty placeholder.
        let _ = std::fs::write(&dest, b"");
        println!(
            "cargo:warning=windd.exe not found at {}, created empty placeholder.",
            windd_exe.display()
        );
        println!(
            "cargo:warning=Run 'cargo build --release' again to embed windd.exe into windd_setup.exe"
        );
    }

    // Pass the directory path to setup.rs via rustc-env.
    // setup.rs uses: include_bytes!(concat!(env!("EMBEDDED_DIR"), "/windd_embedded.exe"))
    println!("cargo:rustc-env=EMBEDDED_DIR={}", out_dir.display());

    println!("cargo:rerun-if-changed=build.rs");
}
