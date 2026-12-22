use std::process::Command;

fn emit_build_identity() {
    println!("cargo:rerun-if-env-changed=OD_BUILD_IDENTITY");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if let Ok(explicit) = std::env::var("OD_BUILD_IDENTITY") {
        if !explicit.is_empty() {
            println!("cargo:rustc-env=OD_BUILD_IDENTITY={explicit}");
            return;
        }
    }
    let pkg = std::env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "unknown".into());
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "unknown".into());
    let git_rev = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "nogit".into());
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !o.stdout.is_empty());
    let suffix = if dirty { "-dirty" } else { "" };
    println!("cargo:rustc-env=OD_BUILD_IDENTITY={pkg}:{ver}:{target}:{profile}:{git_rev}{suffix}");
}

fn main() {
    emit_build_identity();
    println!("cargo:rustc-check-cfg=cfg(od_board_qspi_dfu)");
    println!("cargo:rustc-cfg=od_board_qspi_dfu");
    println!("cargo:rustc-link-search=.");
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-link-arg=-Tdefmt.x");
    println!("cargo:rerun-if-changed=memory.x");
}
