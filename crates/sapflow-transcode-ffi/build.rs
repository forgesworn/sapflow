use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=native/vt_metal_bridge.h");
    println!("cargo:rerun-if-changed=native/vt_metal_bridge.m");
    println!("cargo:rerun-if-changed=include/sapflow_transcode.h");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set"));
    let src = manifest_dir.join("native/vt_metal_bridge.m");
    let obj = out_dir.join("vt_metal_bridge.o");
    let lib = out_dir.join("libsapflow_vt_metal.a");

    let sdk_root = env::var("SDKROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let mut clang = Command::new("clang");
    clang
        .arg("-c")
        .arg("-x")
        .arg("objective-c")
        .arg("-fobjc-arc")
        .arg("-O2")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-Wno-unused-parameter")
        .arg("-I")
        .arg(manifest_dir.join("native"));

    if let Some(sdk) = sdk_root {
        clang.arg("-isysroot").arg(sdk);
    }

    if let Ok(arch) = env::var("CARGO_CFG_TARGET_ARCH") {
        let clang_arch = match arch.as_str() {
            "aarch64" => Some("arm64"),
            "x86_64" => Some("x86_64"),
            _ => None,
        };
        if let Some(a) = clang_arch {
            clang.arg("-arch").arg(a);
        }
    }

    let status = clang
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("invoke clang for vt_metal_bridge.m");
    assert!(status.success(), "clang failed compiling vt_metal_bridge.m");

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("invoke ar for libsapflow_vt_metal.a");
    assert!(
        ar_status.success(),
        "ar failed archiving libsapflow_vt_metal.a"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=sapflow_vt_metal");
    println!("cargo:rustc-link-lib=framework=VideoToolbox");
    println!("cargo:rustc-link-lib=framework=CoreMedia");
    println!("cargo:rustc-link-lib=framework=CoreVideo");
    println!("cargo:rustc-link-lib=framework=IOSurface");
    println!("cargo:rustc-link-lib=framework=Metal");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=Foundation");
}
