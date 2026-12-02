use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let playfair_dir = manifest_dir.join("third_party").join("playfair");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let sources = [
        "playfair.c",
        "omg_hax.c",
        "sap_hash.c",
        "modified_md5.c",
        "hand_garble.c",
    ];

    println!("cargo:rerun-if-changed={}", playfair_dir.join("playfair.h").display());
    println!("cargo:rerun-if-changed={}", playfair_dir.join("omg_hax.h").display());

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_string());

    let mut objects = Vec::with_capacity(sources.len());
    for file in sources {
        let src_path = playfair_dir.join(file);
        println!("cargo:rerun-if-changed={}", src_path.display());
        let obj_path = out_dir.join(format!("{file}.o"));
        let status = Command::new(&cc)
            .arg("-O2")
            .arg("-fPIC")
            .arg("-w")
            .arg("-I")
            .arg(&playfair_dir)
            .arg("-c")
            .arg(&src_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .unwrap_or_else(|err| panic!("failed to invoke C compiler '{cc}': {err}"));
        assert!(status.success(), "C compiler failed on {}", src_path.display());
        objects.push(obj_path);
    }

    let lib_path = out_dir.join("libplayfair.a");
    let _ = std::fs::remove_file(&lib_path);
    let mut ar_cmd = Command::new(&ar);
    ar_cmd.arg("rcs").arg(&lib_path);
    for obj in &objects {
        ar_cmd.arg(obj);
    }
    let status = ar_cmd
        .status()
        .unwrap_or_else(|err| panic!("failed to invoke archiver '{ar}': {err}"));
    assert!(status.success(), "archiver failed building libplayfair.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=playfair");
}
