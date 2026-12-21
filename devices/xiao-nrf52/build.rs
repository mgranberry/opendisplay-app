fn main() {
    println!("cargo:rustc-check-cfg=cfg(od_board_qspi_dfu)");
    println!("cargo:rustc-cfg=od_board_qspi_dfu");
    println!("cargo:rustc-link-search=.");
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-link-arg=-Tdefmt.x");
    println!("cargo:rerun-if-changed=memory.x");
}
