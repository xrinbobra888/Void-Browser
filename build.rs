// Embeds assets/icon.ico into the exe as a Windows icon resource (ID
// 32512 = IDI_APPLICATION, the ID Dioxus/tao look up for the window icon
// and Windows uses for the taskbar button of a running window) so
// Explorer / pinned shortcuts / Alt-Tab show the Void Browser icon.
// Without this a `cargo build` exe has no icon resource at all
// (Dioxus.toml bundle icons only apply when packaging via the Dioxus CLI).
// The running window's own taskbar icon is set separately in code
// (app::app_window_icon), which is what makes it identical on
// Windows/macOS/Linux.
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

fn main() {
    #[cfg(windows)]
    embed_icon_resource();
}

#[cfg(windows)]
fn embed_icon_resource() {

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let icon_path = manifest_dir.join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if !icon_path.exists() {
        println!("cargo:warning=assets/icon.ico not found, skipping icon resource");
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found, taskbar icon resource skipped");
        return;
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let rc_file = out_dir.join("app.rc");
    let res_file = out_dir.join("app.res");
    let icon_escaped = icon_path.display().to_string().replace('\\', "\\\\");
    let rc_text = format!("32512 ICON \"{icon_escaped}\"\n");
    if std::fs::write(&rc_file, rc_text).is_err() {
        println!("cargo:warning=failed to write .rc file, icon skipped");
        return;
    }

    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .status();
    match status {
        Ok(s) if s.success() && res_file.exists() => {
            println!("cargo:rustc-link-arg={}", res_file.display());
        }
        _ => {
            println!("cargo:warning=rc.exe failed, taskbar icon resource skipped");
        }
    }
}

#[cfg(windows)]
fn find_rc_exe() -> Option<PathBuf> {
    // PATH first.
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(';') {
            let candidate = Path::new(dir).join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    // Windows Kits: bin\<version>\x64\rc.exe, newest version wins.
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = kits
        .read_dir()
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort_by(|a, b| {
        b.file_name()
            .unwrap_or_default()
            .cmp(&a.file_name().unwrap_or_default())
    });
    for version in versions {
        let candidate = version.join("x64").join("rc.exe");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}
