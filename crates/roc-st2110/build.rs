//! With the `dpdk` feature on Linux: compile `native/dpdk_shim.c` against
//! libdpdk (pkg-config) and link it. DPDK's fast-path calls (rx burst, mbuf
//! access, flow setup) are static inline, so Rust goes through this shim.

use std::process::Command;

fn pkg_config(args: &[&str]) -> Vec<String> {
    let out = Command::new("pkg-config")
        .args(args)
        .arg("libdpdk")
        .output()
        .expect("pkg-config not found (needed for the dpdk feature)");
    if !out.status.success() {
        panic!(
            "pkg-config {args:?} libdpdk failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn main() {
    println!("cargo:rerun-if-changed=native/dpdk_shim.c");
    if std::env::var_os("CARGO_FEATURE_DPDK").is_none() {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        panic!("the dpdk feature is Linux-only");
    }

    let mut build = cc::Build::new();
    build.file("native/dpdk_shim.c").opt_level(3);
    for flag in pkg_config(&["--cflags"]) {
        if let Some(inc) = flag.strip_prefix("-I") {
            build.include(inc);
        } else {
            build.flag(&flag);
        }
    }
    build.compile("roc_dpdk_shim");

    for flag in pkg_config(&["--libs"]) {
        if let Some(dir) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
        // Other flags (`-Wl,--as-needed`, `-pthread`) can't be forwarded from a
        // library crate to the final link; plain dynamic linking works without them.
    }
}
