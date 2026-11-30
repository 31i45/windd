// build.rs — Embed windd.exe into windd_setup.exe at compile time
//
// Single-file distribution: users download only windd_setup.exe,
// which contains windd.exe baked inside. No NSIS, no external packaging.
//
// Mechanism:
//   1. Locate the freshly built windd.exe (env override, OUT_DIR ancestors,
//      or target/release) and copy it to OUT_DIR/windd_embedded.exe
//   2. If not found (first build) → create an empty placeholder file
//   3. Pass the path via cargo:rustc-env=EMBEDDED_DIR so setup.rs can use
//      include_bytes!(concat!(env!("EMBEDDED_DIR"), "/windd_embedded.exe"))
//
// Note: build.rs's OUT_DIR differs from setup.rs's OUT_DIR, so we must
// pass the path via rustc-env rather than relying on env!("OUT_DIR").

use std::path::{Path, PathBuf};

const WINDD_EXE: &str = "windd.exe";

/// Locate windd.exe without assuming a fixed OUT_DIR depth.
fn find_windd_exe(out_dir: &Path) -> Option<PathBuf> {
    // Explicit override (used by CI after the first build pass).
    if let Some(path) = std::env::var_os("WINDD_EMBED_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    // OUT_DIR is .../target/[<triple>/]release/build/windd-<hash>/out.
    for ancestor in out_dir.ancestors() {
        for candidate in [
            ancestor.join(WINDD_EXE),
            ancestor.join("release").join(WINDD_EXE),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Last resort: workspace-relative target/release.
    let fallback = std::env::current_dir()
        .ok()?
        .join("target/release")
        .join(WINDD_EXE);
    fallback.is_file().then_some(fallback)
}

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let dest = out_dir.join("windd_embedded.exe");

    println!("cargo:rerun-if-env-changed=WINDD_EMBED_PATH");

    match find_windd_exe(&out_dir) {
        Some(windd_exe) => {
            println!("cargo:rerun-if-changed={}", windd_exe.display());
            std::fs::copy(&windd_exe, &dest)
                .unwrap_or_else(|e| panic!("failed to copy windd.exe to OUT_DIR: {}", e));
        }
        None => {
            // First build: windd.exe not ready yet. Create an empty placeholder.
            let _ = std::fs::write(&dest, b"");
            println!("cargo:rerun-if-changed=target/release/windd.exe");
            println!("cargo:warning=windd.exe not found, created empty placeholder.");
            println!(
                "cargo:warning=Run 'cargo build --release' again to embed windd.exe into windd_setup.exe"
            );
        }
    }

    // Pass the directory path to setup.rs via rustc-env.
    // setup.rs uses: include_bytes!(concat!(env!("EMBEDDED_DIR"), "/windd_embedded.exe"))
    println!("cargo:rustc-env=EMBEDDED_DIR={}", out_dir.display());

    println!("cargo:rerun-if-changed=build.rs");
}
