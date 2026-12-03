use std::path::PathBuf;
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    let pf = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| "C:\\Program Files (x86)".into());
    let bin = PathBuf::from(pf).join("Windows Kits\\10\\bin");
    let entries = std::fs::read_dir(bin).ok()?;
    for e in entries.flatten() {
        let rc = e.path().join("x64\\rc.exe");
        if rc.exists() {
            return Some(rc);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=app.ico");
    println!("cargo:rerun-if-changed=icon.rc");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/widgets.slint");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let res = dir.join("icon.res");
        if let Some(rc) = find_rc() {
            let out = Command::new(rc)
                .args(["/nologo", "/fo"])
                .arg(&res)
                .arg(dir.join("icon.rc"))
                .current_dir(&dir)
                .status();
            if out.map(|s| s.success()).unwrap_or(false) {
                println!("cargo:rustc-link-arg={}", res.display());
            } else {
                println!("cargo:warning=icon compile failed");
            }
        } else {
            println!("cargo:warning=rc.exe not found, icon not embedded");
        }
    }

    slint_build::compile("ui/main.slint").expect("slint ui compile failed");
}
