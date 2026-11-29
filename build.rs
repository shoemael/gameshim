use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/gameshim.rc");
    println!("cargo:rerun-if-changed=assets/gameshim.ico");
    println!("cargo:rerun-if-changed=assets/gameshim-active.ico");
    println!("cargo:rerun-if-changed=assets/gameshim-paused.ico");

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_file = manifest_dir.join("assets").join("gameshim.rc");
    if !rc_file.exists() {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let out_res = out_dir.join("gameshim.res");

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; skipping PE icon resource embedding");
        return;
    };

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&out_res)
        .arg(&rc_file)
        .status();

    match status {
        Ok(s) if s.success() && out_res.exists() => {
            println!("cargo:rustc-link-arg-bins={}", out_res.display());
        }
        Ok(s) => {
            println!("cargo:warning=rc.exe exited with status {s}");
        }
        Err(e) => {
            println!("cargo:warning=Failed to invoke rc.exe ({}): {e}", rc_exe.display());
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let Ok(entries) = std::fs::read_dir(kits_bin) else {
        return None;
    };

    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join("x64").join("rc.exe"))
        .filter(|p| p.is_file())
        .collect();
    candidates.sort();
    candidates.pop()
}
