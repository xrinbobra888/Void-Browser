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
    // `dx bundle` embeds the same icon itself (.winres/resource.rc:
    // `32512 ICON "assets/icon.ico"`), so linking this .res on top of it
    // fails with `CVT1100: duplicate resource. type:ICON, name:1`.
    // Opt out of the *icon* with VOID_SKIP_ICON_RESOURCE=1 when bundling
    // via Dioxus CLI; a plain `cargo build --release` keeps both.
    //
    // Do NOT skip the application manifest in that mode: the Dioxus
    // bundler embeds only the icon and VERSIONINFO, no RT_MANIFEST at
    // all. An exe shipped without the Common-Controls v6 dependency in
    // assets/app.manifest binds the v5 COMCTL32 from System32 and dies
    // at startup with "The ordinal 345 could not be located ..." 
    // (COMCTL32 #345 = TaskDialogIndirect). The manifest resource
    // (type 24, id 1) does not collide with anything the bundler links,
    // so it is always embedded here.
    println!("cargo:rerun-if-env-changed=VOID_SKIP_ICON_RESOURCE");
    let skip_icon = std::env::var_os("VOID_SKIP_ICON_RESOURCE").is_some();
    if skip_icon {
        println!("cargo:warning=VOID_SKIP_ICON_RESOURCE set, icon resource skipped (dx bundler embeds assets/icon.ico); application manifest still embedded");
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let icon_path = manifest_dir.join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    let app_manifest_path = manifest_dir.join("assets").join("app.manifest");
    println!("cargo:rerun-if-changed={}", app_manifest_path.display());

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found, icon AND application manifest resources skipped (exe will fail with COMCTL32 ordinal 345 on startup)");
        return;
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let rc_file = out_dir.join("app.rc");
    let res_file = out_dir.join("app.res");
    // Resource script: window icon + application manifest. The manifest
    // is NOT optional decoration: the binary imports COMCTL32 ordinals
    // that exist only in Common Controls v6 (e.g. #345
    // TaskDialogIndirect). Without the SxS dependency in app.manifest,
    // Windows binds the v5 COMCTL32 from System32 and startup dies with
    // "The ordinal 345 could not be located ...".
    let mut rc_text = String::new();
    // Icon: skipped under VOID_SKIP_ICON_RESOURCE (dx bundler embeds it).
    if !skip_icon && icon_path.exists() {
        let icon_escaped = icon_path.display().to_string().replace('\\', "\\\\");
        rc_text.push_str(&format!("32512 ICON \"{icon_escaped}\"\n"));
    } else if !skip_icon {
        println!("cargo:warning=assets/icon.ico not found, skipping icon resource");
    }
    if app_manifest_path.exists() {
        let manifest_escaped = app_manifest_path.display().to_string().replace('\\', "\\\\");
        rc_text.push_str(&format!("1 24 \"{manifest_escaped}\"\n"));
    } else {
        println!("cargo:warning=assets/app.manifest not found, skipping manifest resource");
    }
    if rc_text.is_empty() {
        return;
    }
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
