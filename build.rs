use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn parse_kit_version(path: &std::path::Path) -> Option<Vec<u32>> {
    let name = path.file_name()?.to_str()?;
    let parts: Option<Vec<u32>> = name.split('.').map(|s| s.parse::<u32>().ok()).collect();
    let parts = parts?;
    if parts.len() >= 3 {
        Some(parts)
    } else {
        None
    }
}

fn find_windows_kit_rc() -> Option<PathBuf> {
    // rc.exe is a host build tool whose .res output is architecture-independent.
    let host_candidates: &[&str] = match std::env::consts::ARCH {
        "aarch64" => &["arm64", "x64", "x86"],
        "x86" => &["x86"],
        _ => &["x64", "x86"],
    };
    let program_files_x86 =
        env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());
    let kits_bin = PathBuf::from(program_files_x86).join(r"Windows Kits\10\bin");
    let mut versions: Vec<(Vec<u32>, PathBuf)> = fs::read_dir(&kits_bin)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .filter_map(|p| parse_kit_version(&p).map(|v| (v, p)))
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, ver) in versions {
        for arch in host_candidates {
            let candidate = ver.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "msvc" {
        // Enable 3+ GB user-mode address space on 32-bit x86 MSVC builds
        if target_arch == "x86" {
            println!("cargo:rustc-link-arg=/LARGEADDRESSAWARE");
        }

        let res_file = out_dir.join("app_res.res");
        let rc_tool = find_in_path("rc.exe")
            .or_else(find_windows_kit_rc)
            .or_else(|| find_in_path("llvm-rc.exe"));

        if let Some(rc) = rc_tool {
            let is_llvm_rc = rc
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("llvm-rc.exe"))
                .unwrap_or(false);
            let mut cmd = Command::new(&rc);
            if is_llvm_rc {
                cmd.arg("/no-preprocess");
            } else {
                cmd.arg("/nologo");
            }
            let status = cmd
                .args([
                    "/I",
                    "assets",
                    "/fo",
                    res_file.to_str().expect("utf8 path"),
                    "assets/app.rc",
                ])
                .status()
                .unwrap_or_else(|e| panic!("Failed to run {:?}: {}", rc, e));
            if !status.success() {
                panic!("rc.exe failed with status {:?}", status);
            }
            println!("cargo:rustc-link-arg={}", res_file.display());
            return;
        }

        // Fallback to llvm-windres if rc.exe is unavailable
        if let Some(windres) = find_in_path("llvm-windres.exe") {
            let status = Command::new(&windres)
                .args([
                    "--no-preprocess",
                    "-I",
                    "assets",
                    "-O",
                    "res",
                    "-i",
                    "assets/app.rc",
                    "-o",
                    res_file.to_str().expect("utf8 path"),
                ])
                .status()
                .unwrap_or_else(|e| panic!("Failed to run {:?}: {}", windres, e));
            if !status.success() {
                panic!("llvm-windres failed with status {:?}", status);
            }
            println!("cargo:rustc-link-arg={}", res_file.display());
            return;
        }

        panic!("Neither rc.exe (Windows SDK) nor llvm-rc.exe / llvm-windres.exe was found for MSVC resource compilation");
    }

    // GNU / gnullvm (llvm-mingw) toolchain path
    if target_arch == "x86" {
        println!("cargo:rustc-link-arg=-Wl,--large-address-aware");
    }

    let res_obj = out_dir.join("app_res.o");
    let local_appdata = env::var("LOCALAPPDATA").unwrap_or_default();
    let (arch_windres_exe, windres_target) = match target_arch.as_str() {
        "x86" => ("i686-w64-mingw32-windres.exe", Some("pe-i386")),
        "aarch64" => ("aarch64-w64-mingw32-windres.exe", None),
        _ => ("x86_64-w64-mingw32-windres.exe", Some("pe-x86-64")),
    };
    let local_arch_windres = PathBuf::from(&local_appdata)
        .join("llvm-mingw")
        .join("bin")
        .join(arch_windres_exe);
    let local_llvm_windres = PathBuf::from(&local_appdata)
        .join("llvm-mingw")
        .join("bin")
        .join("llvm-windres.exe");

    let windres = [local_arch_windres]
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| find_in_path(arch_windres_exe))
        .or_else(|| local_llvm_windres.is_file().then_some(local_llvm_windres))
        .or_else(|| find_in_path("llvm-windres.exe"))
        .or_else(|| find_in_path("windres.exe"))
        .unwrap_or_else(|| PathBuf::from("llvm-windres.exe"));

    let mut cmd = Command::new(&windres);
    // Explicitly specify COFF output format when invoking generic windres so x86 builds
    // never emit x86_64 COFF objects on 64-bit hosts.
    let windres_name = windres
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let using_arch_prefixed = windres_name.eq_ignore_ascii_case(arch_windres_exe);
    if windres_name.eq_ignore_ascii_case("llvm-windres.exe") {
        cmd.arg("--no-preprocess");
    }
    if !using_arch_prefixed {
        if let Some(fmt) = windres_target {
            cmd.args(["-F", fmt]);
        }
    }

    let status = cmd
        .args([
            "-I",
            "assets",
            "-O",
            "coff",
            "-i",
            "assets/app.rc",
            "-o",
            res_obj.to_str().expect("utf8 path"),
        ])
        .status()
        .unwrap_or_else(|e| panic!("Failed to run {:?}: {}", windres, e));

    if !status.success() {
        panic!("windres failed with status {:?}", status);
    }

    println!("cargo:rustc-link-arg={}", res_obj.display());
}
