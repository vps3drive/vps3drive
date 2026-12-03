use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=assets/vps3drive.ico");

    let build_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=VPS3DRIVE_BUILD_TS={build_ts}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res_path = out_dir.join("app.res");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "msvc" {
        let rc = env::var("RC").unwrap_or_else(|_| "rc.exe".to_string());
        if let Ok(s) = Command::new(&rc)
            .args(["/nologo", "/fo", res_path.to_str().unwrap(), "app.rc"])
            .status()
        {
            if s.success() {
                println!("cargo:rustc-link-arg={}", res_path.display());
            }
        }
    } else {
        let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
        if let Ok(s) = Command::new(&windres)
            .args(["app.rc", "-O", "coff", "-o", res_path.to_str().unwrap()])
            .status()
        {
            if s.success() {
                println!("cargo:rustc-link-arg={}", res_path.display());
            }
        }
    }
}
