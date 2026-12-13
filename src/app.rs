//! Void Browser - main application module
//!
//! Architecture overview:
//!   main.rs -> App() -> BrowserApp() -> [Tabs + NavBar + WebViews]
//!                      |
//!                      +-> OverlayMenuWindow (floating menus)
//!                      +-> DetachedTabWindow (torn-off tabs)
//!
//! Key subsystems:
//!   • WebView pool ──────> LRU keeps N tabs alive, rest hibernate
//!   • OS poll thread ────> cursor sampling for tab drag/scroll
//!   • Mouse hook ────────> wheel/click capture for overlay menus
//!   • Overlay windows ───> transparent always-on-top menus (no page shrink)
//!
//! Flow: user action -> signal update -> effect -> WebView bounds/visibility
//!       menu click -> OverlayCommand queue -> poll loop -> tab activation

use dioxus::desktop::tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use dioxus::html::input_data::MouseButton;
use dioxus::desktop::wry::{NewWindowResponse, Rect, WebView, WebViewBuilder};
use dioxus::desktop::{use_wry_event_handler, use_window, WindowEvent, Config, WindowBuilder};
use dioxus::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;

use crate::data::{
    data_dir, load_data, save_data, BookmarkEntry, DownloadRecord, HistoryEntry, PersistedData,
    SessionTab,
};
use crate::settings::{is_valid_hex_color, BrowserSettings, SearchEngine};
use crate::theme::FIREFOX_CSS;
use crate::types::TabInfo;
use crate::url::{extract_domain, normalize_url_with_engine};

// Submodules -> extracted from this file to keep modules focused:
//   utils ──> pure helpers (colors, geometry, encoding)
//             (app.rs keeps components + WebView/poll/overlay logic)
mod utils;
use utils::{
    b64_encode, bg_gradient_css, chrome_height, compute_visible_indices,
    content_bounds, derive_accent2, effective_font_scale, effective_live_limit, EST_MB_PER_LIVE_TAB,
    estimate_slot_width, favicon_url, hex_alpha, menu_bounds_tuple, preset_colors,
    provider_signin_url, sidebar_width,
};

// Layout constants (TOP_BAR_HEIGHT etc.) -> now in utils.rs chrome_height().
// How many pages keep a live WebView is a user setting
// (settings.keep_alive_tabs, default 5, LRU-evicted): recently used tabs
// switch instantly without a reload, older ones hibernate to just their
// domain/title until reactivated.

/// Tabs dragged out of a torn-off window back towards the main window.
/// All windows live in one process, so a plain static queue is enough:
/// the main window drains it on focus / mouse move and re-adds the tab.
static RETURNING_TABS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Cheap "queue non-empty" flag so the root mousemove handler (the
/// hottest path in the app) doesn't lock the queue on every mouse event.
static RETURNING_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn queue_returning_tab(url: String, title: String) {
    if let Ok(mut queue) = RETURNING_TABS.lock() {
        queue.push((url, title));
        RETURNING_PENDING.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn take_returning_tabs() -> Vec<(String, String)> {
    RETURNING_PENDING.store(false, std::sync::atomic::Ordering::Relaxed);
    RETURNING_TABS
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

/// Runs on every page load in every WebView: continuously saves the
/// scroll position per URL into localStorage and restores it when the
/// page is recreated (tab switch after hibernation, tear-off into a new
/// window, or returning to the main window). localStorage is shared by
/// all WebViews in this process, so the page "remembers" its place.
const PAGE_STATE_SCRIPT: &str = r#"(()=>{try{const k="__void_scroll_"+location.href;const tk="__void_title_"+location.href;const saveT=()=>{try{const t=document.title;if(t&&localStorage.getItem(tk)!==t)localStorage.setItem(tk,t)}catch(e){}try{if(localStorage.getItem("__void_muted_"+location.href)==="1")document.querySelectorAll("video,audio").forEach(function(m){m.muted=true})}catch(e){}};saveT();setInterval(saveT,700);let last=0;const save=()=>{const now=Date.now();if(now-last<400)return;last=now;try{localStorage.setItem(k,(window.scrollX||0)+","+(window.scrollY||0))}catch(e){}};window.addEventListener("scroll",save,{passive:true});window.addEventListener("beforeunload",save);const r=localStorage.getItem(k);if(r){const p=r.split(",");const x=parseFloat(p[0])||0,y=parseFloat(p[1])||0;const go=()=>{try{window.scrollTo(x,y)}catch(e){}};window.addEventListener("load",()=>setTimeout(go,50));setTimeout(go,250);setTimeout(go,900);setTimeout(go,1800);}}catch(e){}})();"#;

/// Script used to read the live page title back from a WebView.
const TITLE_SCRIPT: &str = r#"(function(){try{return (document.title||localStorage.getItem('__void_title_'+location.href)||'')+"\n"+location.href}catch(e){return (document.title||'')+"\n"+location.href}})()"#;

/// Best-effort profile snapshot ({name,email,avatar}) read from a
/// provider's signed-in profile page right after sign-in detection.
/// Only DISPLAY data the provider shows on its own page is read (the
/// name/avatar on the account page) — never credentials, never page
/// secrets: the password is typed only on the provider's own page and
/// Void never sees it. Result comes back through
/// evaluate_script_with_callback into PROFILE_RESULTS below.
const PROFILE_SCRIPT: &str = r#"(function(){try{
var out={name:'',email:'',avatar:'',url:location.href,title:document.title||''};
function txt(el){return el?(el.innerText||el.textContent||'').trim():''}
function meta(p){var m=document.querySelector('meta[property="'+p+'"],meta[name="'+p+'"]');return m?(m.content||''):''}
out.name=meta('og:title');
var inp=document.querySelectorAll('input');
for(var i=0;i<inp.length;i++){var v=inp[i].value||'';if(!out.email&&v.indexOf('@')>0&&v.indexOf('.')>0&&v.length<80)out.email=v;if(v&&inp[i].id&&/name/i.test(inp[i].id)&&!out.name)out.name=v;}
var h=document.querySelector('h1');if(!out.name)out.name=txt(h).split('\n')[0];
if(!out.name)out.name=meta('twitter:title')||'';
var els=document.querySelectorAll('[aria-label]');
for(var j=0;j<els.length;j++){var a=els[j].getAttribute('aria-label')||'';var m=a.match(/[\w.+-]+@[\w-]+\.[\w.]+/);if(m&&!out.email)out.email=m[0];if(!out.name&&/account/i.test(a)&&a.length<80)out.name=a;}
var imgs=document.querySelectorAll('img');
for(var k=0;k<imgs.length;k++){var im=imgs[k];var sig=((im.className||'')+' '+(im.alt||'')+' '+im.id+' '+(im.getAttribute('data-testid')||''));if(/avatar|profile|account|user/i.test(sig)&&im.src&&im.naturalWidth>=32){out.avatar=im.src;break;}}
if(!out.avatar){for(var k2=0;k2<imgs.length;k2++){var im2=imgs[k2];if(im2.src&&im2.naturalWidth>=64&&/photo|user|me/i.test(im2.alt||'')){out.avatar=im2.src;break;}}}
out.name=out.name.replace(/\s+/g,' ').slice(0,80);
return JSON.stringify(out);}catch(e){return JSON.stringify({name:'',email:'',avatar:'',url:location.href,title:document.title||''})}})()"#;

// ---------- OS-level cursor polling (tab drag & list scroll-drag) ----------
// DOM mousemove/wheel proved unreliable in this desktop runtime, so drag
// gestures are driven by a small thread sampling the real cursor position.
#[derive(Clone, Copy, PartialEq, Debug)]
enum PollKind {
    Idle,
    TabDrag,
    ScrollDrag,
}

static POLL_KIND: std::sync::Mutex<PollKind> = std::sync::Mutex::new(PollKind::Idle);
static CURSOR_SAMPLE: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);
static DRAG_START_SCREEN: std::sync::Mutex<(i32, i32)> = std::sync::Mutex::new((0, 0));
static SCROLL_DRAG_START: std::sync::Mutex<(i32, f64)> = std::sync::Mutex::new((0, 0.0));
static TITLE_RESULT: std::sync::Mutex<Option<(usize, String, String)>> =
    std::sync::Mutex::new(None);

/// Real navigations reported by each WebView (wry navigation handler):
/// (tab id, new URL). The poll loop drains this and keeps TabInfo.url in
/// sync with the page the user actually ended up on (link clicks, SPA
/// routes, redirects) — otherwise reactivating a tab would recreate the
/// stale URL it was first opened with (e.g. YouTube tab reopening
/// google.com).
static NAV_EVENTS: std::sync::Mutex<Vec<(usize, String)>> = std::sync::Mutex::new(Vec::new());

/// Profile-snapshot results reported by evaluate_script_with_callback
/// on provider sign-in tabs: (tab id, JSON-encoded result string).
/// Only non-empty while a post-sign-in profile fetch is in flight.
static PROFILE_RESULTS: std::sync::Mutex<Vec<(usize, String)>> =
    std::sync::Mutex::new(Vec::new());

fn drain_profile_results() -> Vec<(usize, String)> {
    PROFILE_RESULTS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// Real download lifecycle reported by the WebViews' download handlers;
/// the poll loop drains this into the downloads registry (the special
/// downloads.json file) and the Downloads panel.
#[derive(Clone)]
enum DownloadEvent {
    Started { url: String, path: PathBuf, tab_id: usize, private: bool },
    Completed { url: String, path: Option<PathBuf>, success: bool },
}

static DOWNLOAD_EVENTS: std::sync::Mutex<Vec<DownloadEvent>> =
    std::sync::Mutex::new(Vec::new());

fn queue_download_event(ev: DownloadEvent) {
    if let Ok(mut q) = DOWNLOAD_EVENTS.lock() {
        q.push(ev);
    }
}

/// (path,total) Content-Length probes from background curl threads;
/// the poll loop drains these into the records (for the % display).
static DOWNLOAD_TOTALS: std::sync::Mutex<Vec<(String, u64)>> =
    std::sync::Mutex::new(Vec::new());

/// Console-subsystem child processes (curl.exe, reg.exe) spawned from
/// this GUI-subsystem app would each flash their OWN console window for
/// a second (visible at startup: the home picture + weather curls).
/// CREATE_NO_WINDOW (0x08000000) suppresses it — output is piped anyway.
fn hidden_command(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Best-effort total-size probe for a direct download URL: one HEAD via
/// the Windows-shipped curl.exe on a worker thread. No cookies are sent
/// (we never touch the page session), so CDN/auth URLs simply yield no
/// total and the panel shows downloaded size without %. Never blocks.
fn spawn_download_total_probe(url: String, path: String) {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return;
    }
    std::thread::spawn(move || {
        let Ok(out) = hidden_command("curl.exe")
            .args(["-sI", "-L", "--max-time", "8", &url])
            .output()
        else {
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        // Last Content-Length wins (final response after redirects), but
        // only trust it when the FINAL response was a successful 2xx —
        // a 302-to-login or 403 page size would fake a wrong %.
        let mut total: Option<u64> = None;
        let mut final_status: u64 = 0;
        for line in text.lines() {
            let l = line.trim().to_ascii_lowercase();
            if let Some(rest) = l.strip_prefix("http/") {
                if let Some(code) = rest.split_whitespace().nth(1) {
                    final_status = code.parse().unwrap_or(0);
                    total = None;
                }
            } else if let Some(v) = l.strip_prefix("content-length:") {
                if let Ok(n) = v.trim().parse::<u64>() {
                    total = Some(n);
                }
            }
        }
        if !(200..300).contains(&final_status) {
            total = None;
        }
        if let Some(t) = total {
            if t > 0 {
                if let Ok(mut q) = DOWNLOAD_TOTALS.lock() {
                    q.push((path, t));
                }
            }
        }
    });
}

fn drain_download_events() -> Vec<DownloadEvent> {
    DOWNLOAD_EVENTS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// URLs requested via target=_blank / window.open. wry has no handler
/// by default and BLOCKS such navigations (links appear dead); the tab
/// builder denies the raw new window and queues the URL here instead —
/// the poll loop opens it as a proper new tab.
static NEW_TAB_EVENTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn queue_new_tab_request(url: String) {
    if let Ok(mut q) = NEW_TAB_EVENTS.lock() {
        q.push(url);
    }
}

fn drain_new_tab_requests() -> Vec<String> {
    NEW_TAB_EVENTS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Custom downloads folder override (settings.download_folder; "" = the
/// system %USERPROFILE%\Downloads). WebView download handlers run
/// outside Dioxus, so the folder lives in a static they can read; the
/// UI syncs it whenever settings change (and at boot).
static DOWNLOAD_FOLDER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn download_folder_override() -> String {
    DOWNLOAD_FOLDER
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn set_download_folder_override(folder: &str) {
    if let Ok(mut g) = DOWNLOAD_FOLDER.lock() {
        *g = folder.trim().to_string();
    }
}

/// The folder downloads actually go to: the custom override when set,
/// else %USERPROFILE%\Downloads.
fn effective_download_dir() -> PathBuf {
    let custom = download_folder_override();
    if !custom.trim().is_empty() {
        return PathBuf::from(custom);
    }
    std::env::var("USERPROFILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .map(|p| p.join("Downloads"))
        .or_else(|| data_dir().map(|d| d.join("Downloads")))
        .unwrap_or_else(|| std::env::temp_dir().join("VoidBrowserDownloads"))
}

/// Records one visit in the LOCAL (this-device) history: newest first,
/// de-duplicated by URL (revisiting moves the entry to the front with a
/// fresh title/timestamp), capped at 500. Called for address-bar
/// navigations AND for real in-page/link navigations reported by the
/// WebViews — recording only the former left History empty in practice.
fn record_local_history(hist: &mut Signal<Vec<HistoryEntry>>, url: &str, title: &str) {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return;
    }
    let title_owned = if title.trim().is_empty() {
        extract_domain(url)
    } else {
        title.trim().to_string()
    };
    let mut w = hist.write();
    if let Some(pos) = w.iter().position(|e| e.url == url) {
        // Already the newest entry with this title: skip the write
        // entirely (no signal churn, no autosave timer spawn) — SPA
        // route flapping used to retrigger saves constantly.
        if pos == 0 && w[0].title == title_owned {
            return;
        }
        w.remove(pos);
    }
    w.insert(
        0,
        HistoryEntry {
            url: url.to_string(),
            title: title_owned,
            ts: now_secs().to_string(),
        },
    );
    if w.len() > 500 {
        w.truncate(500);
    }
}

/// Opens Explorer showing `path` selected (or the folder itself when the
/// path is a directory, or its parent folder when the file is gone).
///
/// The path goes through ShellExecuteW with an explicitly quoted
/// `/select,"<path>"` parameter: passing it as a plain Command arg made
/// Rust quote the WHOLE switch whenever the path contained spaces (e.g.
/// a de-duplicated `SteamSetup (1).exe`), so Explorer never parsed
/// `/select` and opened Home/Quick Access instead of Downloads.
fn reveal_in_explorer(path: &str) {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return;
    }
    let p = PathBuf::from(trimmed);
    #[cfg(windows)]
    {
        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        // Absolute, canonical when possible, without the \\?\ prefix
        // (Explorer's /select parser does not expect it).
        let full: PathBuf = if p.is_absolute() {
            p.clone()
        } else {
            std::env::current_dir().unwrap_or_default().join(&p)
        };
        let full: PathBuf = std::fs::canonicalize(&full).unwrap_or(full);
        let mut full_str = full.to_string_lossy().into_owned();
        if let Some(rest) = full_str.strip_prefix(r"\\?\") {
            full_str = rest.to_string();
        }
        let shell_execute = |file: &str, params: Option<&str>| -> isize {
            let op = wide("open");
            let f = wide(file);
            let prm = params.map(wide);
            let prm_ptr = prm
                .as_ref()
                .map(|v| v.as_ptr())
                .unwrap_or(std::ptr::null());
            unsafe {
                ShellExecuteW(
                    0,
                    op.as_ptr(),
                    f.as_ptr(),
                    prm_ptr,
                    std::ptr::null(),
                    1, // SW_SHOWNORMAL
                )
            }
        };
        let open_folder = |folder: &std::path::Path| -> isize {
            let r = shell_execute(&folder.to_string_lossy(), None);
            if r <= 32 {
                // ShellExecute failed: plain explorer.exe <folder> still
                // lands in the right folder (its arg is quoted properly).
                let _ = std::process::Command::new("explorer.exe")
                    .arg(folder.as_os_str())
                    .spawn();
                0
            } else {
                r
            }
        };
        if full.is_dir() {
            let r = open_folder(&full);
            debug_log(&format!("reveal_in_explorer dir path={full_str} result={r}"));
        } else if full.exists() {
            let params = format!("/select,\"{full_str}\"");
            let r = shell_execute("explorer.exe", Some(&params));
            debug_log(&format!(
                "reveal_in_explorer path={full_str} result={r}"
            ));
            if r <= 32 {
                // Fallback: at least open the containing folder so the
                // user lands in Downloads instead of Home.
                if let Some(parent) = full.parent() {
                    open_folder(parent);
                }
            }
        } else if let Some(parent) = full.parent() {
            if parent.exists() {
                let r = open_folder(parent);
                debug_log(&format!(
                    "reveal_in_explorer missing path={full_str} parent result={r}"
                ));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let arg = if p.is_dir() {
            trimmed.to_string()
        } else {
            format!("/select,{trimmed}")
        };
        let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
    }
}

/// Deletes the file behind a download record and flips the record to
/// status "deleted" (deleted_ts = now; the app purges it ~30s later).
/// Returns true when the record changed.
fn mark_download_deleted(records: &mut Vec<DownloadRecord>, path: &str) -> bool {
    let Some(rec) = records.iter_mut().find(|r| r.path == path) else {
        return false;
    };
    if rec.status == "deleted" && rec.deleted_ts > 0 {
        return false;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    rec.status = "deleted".to_string();
    rec.deleted_ts = now_secs();
    true
}

fn fmt_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Rich status line for the Downloads panel: live size (and % when the
/// total is known) while downloading, final size when done.
fn download_status_text(rec: &DownloadRecord, lang: &str) -> String {
    match rec.status.as_str() {
        "downloading" => {
            if rec.total_bytes > 0 && rec.size_bytes > 0 {
                let pct = (rec.size_bytes as f64 / rec.total_bytes as f64 * 100.0).min(100.0);
                format!(
                    "{} {} / {} ({pct:.0}%)",
                    t(lang, "Downloading…"),
                    fmt_bytes(rec.size_bytes),
                    fmt_bytes(rec.total_bytes)
                )
            } else if rec.size_bytes > 0 {
                format!("{} {}", t(lang, "Downloading…"), fmt_bytes(rec.size_bytes))
            } else {
                t(lang, "Downloading…").to_string()
            }
        }
        "done" => {
            if rec.size_bytes > 0 {
                format!("{} · {}", t(lang, "Done"), fmt_bytes(rec.size_bytes))
            } else {
                t(lang, "Done").to_string()
            }
        }
        other => download_status_label(other, lang).to_string(),
    }
}

fn download_status_label(status: &str, lang: &str) -> &'static str {
    match status {
        "downloading" => t(lang, "Downloading…"),
        "done" => t(lang, "Done"),
        "failed" => t(lang, "Failed"),
        "deleted" => t(lang, "Deleted"),
        _ => t(lang, "Unknown"),
    }
}

/// Fresh theme snapshot (root class, inline style, accent attr, font
/// scale) for opening an overlay popup from the long-lived poll loop,
/// whose captured render values would go stale after a theme change.
/// Mirrors the snapshot the nav-bar openers take.
fn overlay_panel_theme(st: &BrowserSettings, win_w: f64) -> (String, String, String, f64) {
    let mut root_class = String::from("fx-root");
    if st.plasma_base { root_class.push_str(" fx-plasma"); }
    if effective_compact(st) { root_class.push_str(" fx-compact"); }
    if st.tabs_vertical { root_class.push_str(" fx-vertical"); }
    if !effective_dark_mode(st) { root_class.push_str(" fx-light"); }
    root_class.push_str(density_root_class(st));
    if !st.animations { root_class.push_str(" fx-no-animations"); }
    let (eff_a, eff_a2) = effective_accent(st);
    let style_extra = format!(
        "--accent: {eff_a}; --accent2: {eff_a2}; --sidebar-w: {:.0}px; {}",
        sidebar_width(st),
        custom_bg_style(st)
    );
    let accent_attr = if st.accent.is_empty() {
        "purple".to_string()
    } else {
        st.accent.clone()
    };
    let font_scale = effective_font_scale(st, win_w.max(480.0));
    (root_class, style_extra, accent_attr, font_scale)
}

/// Injected into every Void-owned WebView's <head> (main UI, detached
/// windows, overlay popups): swallow the native WebView2/Edge context
/// menu over the browser chrome. Capture phase, so no element handler
/// can stop it from preventing the default grey menu; the tab strip's
/// own right-click is handled via mousedown in Dioxus. (Page WebViews
/// keep sites' own context menus untouched.)
pub const NO_CONTEXT_MENU_HEAD: &str =
    "<script>document.addEventListener('contextmenu',function(e){e.preventDefault();},true);</script>";

/// Same listener as a bare JS snippet, for wry builders'
/// `with_initialization_script` (which executes raw JS, no tags).
pub const NO_CONTEXT_MENU_JS: &str =
    "document.addEventListener('contextmenu',function(e){e.preventDefault();},true);";

/// Escape a string for interpolation into the child-panel HTML.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Account mini-profile markup for the in-window child panel. Mirrors
/// the old overlay account card; clicks carry data-cmd attributes that
/// the panel's script forwards over IPC (see open_child_panel).
fn panel_inner_account(st: &BrowserSettings, accs: &crate::data::AccountsData) -> String {
    let active = accs
        .accounts
        .iter()
        .find(|a| Some(a.id) == accs.active_account_id);
    let (name, sub, initial, avatar) = match active {
        Some(a) => (
            a.name.clone(),
            if st.show_provider_profile_info && !a.email.is_empty() {
                format!("{} · {}", a.provider, a.email)
            } else if ui_lang(st) == "uk" {
                format!("{} обліковий запис", a.provider)
            } else {
                format!("{} account", a.provider)
            },
            a.name
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or('V')
                .to_string(),
            if !a.avatar_image.is_empty() {
                a.avatar_image.clone()
            } else {
                st.avatar_image_url.clone()
            },
        ),
        None => (
            "Void Browser".to_string(),
            t(ui_lang(st), "No account signed in").to_string(),
            "V".to_string(),
            st.avatar_image_url.clone(),
        ),
    };
    let avatar_html = if avatar.is_empty() {
        html_escape(&initial)
    } else {
        format!(
            "<img src=\"{}\" alt=\"\" draggable=\"false\">",
            html_escape(&avatar)
        )
    };
    let lang = ui_lang(st);
    format!(
        "<div class=\"fx-overlay-pad\"><div class=\"fx-overlay-card\">\
        <div class=\"fx-account-head\">\
        <span class=\"fx-account-avatar-big\">{}</span>\
        <div class=\"fx-account-head-text\">\
        <span class=\"fx-account-name\">{}</span>\
        <span class=\"fx-account-sub\">{}</span></div>\
        <button class=\"fx-overflow-close\" title=\"{}\" data-cmd=\"close\"><span class=\"fx-icon fx-icon-close\"></span></button></div>\
        <button class=\"fx-account-item\" data-cmd=\"profile\">{}</button>\
        <button class=\"fx-account-item\" title=\"Ctrl+H\" data-cmd=\"history\">{}</button>\
        <button class=\"fx-account-item\" data-cmd=\"downloads-item\">{}</button>\
        <button class=\"fx-account-item\" data-cmd=\"accounts\">{}</button>\
        <button class=\"fx-account-item\" data-cmd=\"settings\">{}</button>\
        <button class=\"fx-account-item\" data-cmd=\"privacy\">{}</button>\
        </div></div>",
        avatar_html,
        html_escape(&name),
        html_escape(&sub),
        html_escape(t(lang, "Close")),
        html_escape(t(lang, "Profile")),
        html_escape(t(lang, "Browser history · Ctrl+H")),
        html_escape(t(lang, "Downloads")),
        html_escape(t(lang, "Accounts")),
        html_escape(t(lang, "Settings")),
        html_escape(t(lang, "Privacy & security"))
    )
}

/// Downloads panel markup for the in-window child panel (same themed
/// rows/classes as the former DOM panel, incl. live progress bars).
fn panel_inner_downloads(recs: &[DownloadRecord], lang: &str) -> String {
    let mut rows = String::new();
    if recs.is_empty() {
        rows.push_str(&format!(
            "<div class=\"fx-overflow-empty\">{}</div>",
            html_escape(t(lang, "No downloads yet. Files you download will appear here."))
        ));
    }
    for rec in recs {
        let path_e = html_escape(&rec.path);
        let no_path = rec.path.trim().is_empty();
        let is_downloading = rec.status == "downloading";
        let is_deleted = rec.status == "deleted";
        let mut row = String::from("<div class=\"fx-download-row\">");
        row.push_str(&format!(
            "<div class=\"fx-download-meta\"><span class=\"fx-download-name\" title=\"{}\">{}</span><span class=\"fx-download-status {}\">{}</span></div>",
            path_e,
            html_escape(&rec.file_name),
            html_escape(&rec.status),
            html_escape(&download_status_text(rec, lang))
        ));
        if is_downloading {
            if rec.total_bytes > 0 && rec.size_bytes > 0 {
                let pct = (rec.size_bytes as f64 / rec.total_bytes as f64 * 100.0).min(100.0);
                row.push_str(&format!(
                    "<div class=\"fx-download-progress\"><div class=\"fx-download-progress-fill\" style=\"width:{pct:.0}%\"></div></div>"
                ));
            } else {
                row.push_str("<div class=\"fx-download-progress\"><div class=\"fx-download-progress-fill fx-download-progress-indet\"></div></div>");
            }
        }
        if !rec.url.is_empty() {
            row.push_str(&format!(
                "<span class=\"fx-small fx-download-url\" title=\"{}\">{}</span>",
                html_escape(&rec.url),
                html_escape(&rec.url)
            ));
        }
        if !no_path {
            row.push_str(&format!(
                "<span class=\"fx-small fx-download-url\" title=\"{}\">{}</span>",
                path_e, path_e
            ));
        }
        let dis_show = if no_path || is_deleted { " disabled" } else { "" };
        let dis_del = if no_path || is_deleted || is_downloading {
            " disabled"
        } else {
            ""
        };
        row.push_str(&format!(
            "<div class=\"fx-download-actions\">\
            <button class=\"fx-pill-btn\" style=\"height:28px; padding:0 10px; flex:0 0 auto;\" data-cmd=\"reveal\" data-path=\"{}\"{}>{}</button>\
            <button class=\"fx-pill-btn\" style=\"height:28px; padding:0 10px; flex:0 0 auto;\" data-cmd=\"delete\" data-path=\"{}\"{}>{}</button>\
            </div></div>",
            path_e, dis_show, html_escape(t(lang, "Show in folder")), path_e, dis_del, html_escape(t(lang, "Delete"))
        ));
        rows.push_str(&row);
    }
    format!(
        "<div class=\"fx-overlay-pad\"><div class=\"fx-overlay-card\">\
        <div class=\"fx-account-head\">\
        <div class=\"fx-account-head-text\">\
        <span class=\"fx-account-name\">Downloads</span>\
        <span class=\"fx-account-sub\">Files downloaded on this device</span></div>\
        <button class=\"fx-overflow-close\" title=\"Close\" data-cmd=\"close\"><span class=\"fx-icon fx-icon-close\"></span></button></div>\
        <div class=\"fx-overlay-list\">{}</div></div></div>",
        rows
    )
}

/// Full document for the child panel WebView: the normal browser theme
/// CSS + a themed root (same snapshot values as the overlay popups),
/// a #panel-inner container whose markup is swapped wholesale on each
/// content update, and one delegated click handler forwarding
/// data-cmd/data-path over IPC.
fn panel_shell_html(theme: &(String, String, String, f64), inner: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{height:100%;margin:0;padding:0;background:transparent;overflow:hidden}}{}</style></head>\
        <body><div id=\"panel-root\" class=\"{} fx-overlay-root\" data-accent=\"{}\" style=\"--fx-font-scale:{};font-size:{:.1}px;{};height:100%\">\
        <div id=\"panel-inner\" style=\"height:100%\">{}</div></div>\
        <script>document.addEventListener('click',function(e){{var t=e.target&&e.target.closest?e.target.closest('[data-cmd]'):null;if(!t)return;var c=t.getAttribute('data-cmd');var p=t.getAttribute('data-path')||'';if(window.ipc){{window.ipc.postMessage(p?c+':'+p:c);}}}});</script></body></html>",
        FIREFOX_CSS,
        html_escape(&theme.0),
        html_escape(&theme.2),
        theme.3,
        14.0 * theme.3,
        theme.1,
        inner
    )
}

/// JS that swaps the child panel's inner markup (JSON-encoded, so any
/// file name/path bytes are safe).
fn panel_set_inner_js(inner: &str) -> String {
    format!(
        "document.getElementById('panel-inner').innerHTML={};",
        serde_json::to_string(inner).unwrap_or_else(|_| "\"\"".to_string())
    )
}

#[cfg(windows)]
#[repr(C)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(windows)]
#[repr(C)]
struct WinPoint {
    x: i32,
    y: i32,
}

#[cfg(windows)]
extern "system" {
    fn GetWindow(hwnd: isize, u_cmd: u32) -> isize;
    fn GetWindowRect(hwnd: isize, rect: *mut WinRect) -> i32;
    fn IsWindow(hwnd: isize) -> i32;
    fn ScreenToClient(hwnd: isize, point: *mut WinPoint) -> i32;
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
    fn ShellExecuteW(
        hwnd: isize,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

/// Find the just-created panel child HWND among the main window's
/// children by its physical size. (GW_CHILD=5, GW_HWNDNEXT=2.)
#[cfg(windows)]
fn find_panel_hwnd(parent: isize, w_phys: i32, h_phys: i32) -> isize {
    unsafe {
        let mut child = GetWindow(parent, 5);
        while child != 0 {
            let mut rect = WinRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(child, &mut rect) != 0 {
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                if (w - w_phys).abs() <= 2 && (h - h_phys).abs() <= 2 {
                    return child;
                }
            }
            child = GetWindow(child, 2);
        }
    }
    0
}

/// All child HWNDs of `parent` in z-order (top first).
#[cfg(windows)]
fn enum_child_hwnds(parent: isize) -> Vec<isize> {
    let mut out = Vec::new();
    unsafe {
        let mut child = GetWindow(parent, 5);
        while child != 0 {
            out.push(child);
            child = GetWindow(child, 2);
        }
    }
    out
}

/// The child HWND that appeared since the `before` snapshot — the
/// deterministic way to identify the just-created panel (size
/// matching can miss or hit a same-sized page view).
#[cfg(windows)]
fn find_new_hwnd(parent: isize, before: &[isize]) -> isize {
    for h in enum_child_hwnds(parent) {
        if !before.contains(&h) {
            return h;
        }
    }
    0
}

/// Live screen->client conversion for the mouse hook (tao's cached
/// outer_position can be stale after an external maximize/restore).
#[cfg(windows)]
fn screen_to_client_logical(
    hwnd: isize,
    sx: i32,
    sy: i32,
    scale: f64,
) -> Option<(f64, f64)> {
    unsafe {
        let mut pt = WinPoint { x: sx, y: sy };
        if ScreenToClient(hwnd, &mut pt) != 0 {
            let s = scale.max(0.5);
            return Some((pt.x as f64 / s, pt.y as f64 / s));
        }
    }
    None
}

#[cfg(windows)]
fn tao_window_hwnd(win: &dioxus::desktop::tao::window::Window) -> isize {
    use dioxus::desktop::tao::rwh_06::{HasWindowHandle, RawWindowHandle};
    match win.window_handle() {
        Ok(h) => match h.as_raw() {
            RawWindowHandle::Win32(w) => w.hwnd.get(),
            _ => 0,
        },
        Err(_) => 0,
    }
}

/// Bring the child panel above freshly created page WebViews (child
/// HWNDs paint in z-order; wry's set_bounds uses SWP_NOZORDER).
#[cfg(windows)]
fn raise_panel_hwnd(hwnd: isize) {
    // SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE, insert after = HWND_TOP.
    if hwnd != 0 {
        unsafe {
            SetWindowPos(hwnd, 0, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010);
        }
    }
}

/// Default-browser launch prompt (child panel kind 3). Buttons:
/// open Windows default-apps, don't-remind-again, later/close.
fn panel_inner_default_prompt(lang: &str) -> String {
    format!(
        "<div class=\"fx-panel-card\">\
        <div class=\"fx-panel-head\"><span>{}</span>\
        <button class=\"fx-overflow-close\" title=\"{}\" data-cmd=\"close\"><span class=\"fx-icon fx-icon-close\"></span></button></div>\
        <p class=\"fx-small\" style=\"padding:0 14px;\">{}</p>\
        <div style=\"padding:0 14px 14px; display:flex; gap:8px; flex-wrap:wrap;\">\
        <button class=\"fx-pill-btn\" data-cmd=\"defopen\">{}</button>\
        <button class=\"fx-pill-btn\" data-cmd=\"defdont\">{}</button>\
        <button class=\"fx-pill-btn\" data-cmd=\"close\">{}</button>\
        </div></div>",
        html_escape(t(lang, "Make Void your default browser?")),
        html_escape(t(lang, "Later")),
        html_escape(t(lang, "Right now another app opens web links. Pick Void Browser as the default in Windows settings — it only takes a moment.")),
        html_escape(t(lang, "Open Windows settings")),
        html_escape(t(lang, "Don't remind me again")),
        html_escape(t(lang, "Later"))
    )
}

/// Snapshot for the tab context menu (child panel kind 4), taken at
/// right-click time. Only actions that apply to that tab are rendered.
#[derive(Clone, Default)]
struct TabMenuInfo {
    id: usize,
    pinned: bool,
    muted: bool,
    bookmarked: bool,
    can_reload: bool,
    can_bookmark: bool,
    can_close_others: bool,
    can_close_right: bool,
}

/// Tab context-menu markup for the in-window child panel (kind 4):
/// same items/order as the old popup-window version, but rendered as
/// panel HTML — clicks carry data-cmd/data-path (the tab id) that the
/// shell script forwards over IPC (see open_child_panel).
fn panel_inner_tab_menu(info: &TabMenuInfo, lang: &str) -> String {
    let id = info.id.to_string();
    let item = |cmd: &'static str, label: &'static str| {
        format!(
            "<button class=\"fx-account-item\" data-cmd=\"{cmd}\" data-path=\"{id}\">{}</button>",
            html_escape(t(lang, label))
        )
    };
    let mut s = String::from("<div class=\"fx-overlay-pad\"><div class=\"fx-overlay-card\">");
    s.push_str(&item("tabnewright", "New Tab to Right"));
    s.push_str(&item("tabduplicate", "Duplicate Tab"));
    s.push_str(&item(
        "tabpin",
        if info.pinned { "Unpin Tab" } else { "Pin Tab" },
    ));
    s.push_str("<div class=\"fx-overflow-divider\"></div>");
    if info.can_bookmark {
        s.push_str(&item(
            "tabbookmark",
            if info.bookmarked {
                "Remove Bookmark"
            } else {
                "Bookmark Tab"
            },
        ));
    }
    if info.can_reload {
        s.push_str(&item("tabreload", "Reload Tab"));
        s.push_str(&item(
            "tabmute",
            if info.muted { "Unmute Tab" } else { "Mute Tab" },
        ));
    }
    s.push_str(&item("tabopenwindow", "Open in new window"));
    s.push_str("<div class=\"fx-overflow-divider\"></div>");
    s.push_str(&item("tabclose", "Close Tab"));
    if info.can_close_others {
        s.push_str(&item("tabcloseothers", "Close Other Tabs"));
    }
    if info.can_close_right {
        s.push_str(&item("tabcloseright", "Close Tabs to the Right"));
    }
    s.push_str("</div></div>");
    s
}

/// Bounds of the in-window child panel (top-right over the page):
/// kind 1 = account mini-profile, 2 = Downloads, 3 = default prompt,
/// 4 = tab context menu (at the stored right-click rect `tab_rect`:
/// logical x, y, w, h). Pure geometry so the open path and the resize
/// handler compute identical rectangles.
fn child_panel_bounds(
    st: &BrowserSettings,
    inner_w: f64,
    inner_h: f64,
    kind: u8,
    tab_rect: (f64, f64, f64, f64),
) -> Rect {
    let inner_w = inner_w.max(320.0);
    let inner_h = inner_h.max(240.0);
    let top_h = chrome_height(effective_compact(st), st.tabs_vertical);
    let (bw, bh) = if kind == 1 {
        (312.0, 384.0)
    } else if kind == 3 {
        (360.0, 216.0)
    } else if kind == 4 {
        (tab_rect.2.max(200.0), tab_rect.3.max(120.0))
    } else {
        (404.0, 532.0)
    };
    let mut x = inner_w - 12.0 - bw;
    let mut y = top_h - 2.0;
    if kind == 4 {
        // Anchored at the right-click point (already clamped to the
        // window when stored); re-clamp below for resizes.
        x = tab_rect.0;
        y = tab_rect.1;
    } else if st.tabs_vertical {
        x = x.max(sidebar_width(st) + 8.0);
    }
    let x = x.clamp(0.0, (inner_w - bw).max(0.0));
    let y = y.clamp(0.0, (inner_h - bh).max(0.0));
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(bw, bh).into(),
    }
}

fn download_file_name(path: Option<&PathBuf>, url: &str) -> String {
    if let Some(p) = path {
        if let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) {
            if !name.trim().is_empty() {
                return name;
            }
        }
    }
    if let Ok(u) = url::Url::parse(url) {
        if let Some(last) = u
            .path_segments()
            .and_then(|segs| segs.filter(|s| !s.is_empty()).last())
        {
            return last.to_string();
        }
    }
    "download".to_string()
}

/// Applies one real download lifecycle event to the registry list
/// (newest first, capped). Only events from actual WebView downloads
/// reach this, so the panel never shows phantom files.
fn apply_download_event(records: &mut Vec<DownloadRecord>, ev: &DownloadEvent) {
    let now = now_secs();
    match ev {
        DownloadEvent::Started { url, path, tab_id, private } => {
            let path_str = path.to_string_lossy().into_owned();
            if let Some(rec) = records.iter_mut().find(|r| r.path == path_str) {
                rec.url = url.clone();
                rec.status = "downloading".to_string();
                rec.started_ts = now;
                rec.deleted_ts = 0;
                rec.tab_id = *tab_id;
                rec.private = *private;
            } else {
                records.insert(
                    0,
                    DownloadRecord {
                        path: path_str,
                        url: url.clone(),
                        file_name: download_file_name(Some(path), url),
                        status: "downloading".to_string(),
                        started_ts: now,
                        finished_ts: 0,
                        deleted_ts: 0,
                        size_bytes: 0,
                        total_bytes: 0,
                        tab_id: *tab_id,
                        private: *private,
                    },
                );
            }
        }
        DownloadEvent::Completed { url, path, success } => {
            let path_str: Option<String> =
                path.as_ref().map(|p| p.to_string_lossy().into_owned());
            let found = records.iter_mut().find(|r| match &path_str {
                Some(ps) => {
                    r.path == *ps || (r.url == *url && r.status == "downloading")
                }
                None => r.url == *url && r.status == "downloading",
            });
            match found {
                Some(rec) => {
                    rec.status = if *success { "done" } else { "failed" }.to_string();
                    rec.finished_ts = now;
                    if *success {
                        if let Some(pp) = path {
                            if let Ok(md) = std::fs::metadata(pp) {
                                rec.size_bytes = md.len();
                            }
                        }
                    }
                    if let (Some(ps), Some(pp)) = (&path_str, path) {
                        rec.path = ps.clone();
                        rec.file_name = download_file_name(Some(pp), url);
                    }
                }
                None => {
                    // No matching Started (should not happen): only a real
                    // completed file earns a record — never invent one.
                    if *success {
                        if let (Some(ps), Some(pp)) = (&path_str, path) {
                            let real_size =
                                std::fs::metadata(pp).map(|m| m.len()).unwrap_or(0);
                            records.insert(
                                0,
                                DownloadRecord {
                                    path: ps.clone(),
                                    url: url.clone(),
                                    file_name: download_file_name(Some(pp), url),
                                    status: "done".to_string(),
                                    started_ts: now,
                                    finished_ts: now,
                                    deleted_ts: 0,
                                    size_bytes: real_size,
                                    total_bytes: real_size,
                                    tab_id: 0,
                                    private: false,
                                },
                            );
                        }
                    }
                }
            }
        }
    }
    if records.len() > 200 {
        records.truncate(200);
    }
}

/// Display profile (name / email / avatar URL) collected from the
/// provider's own signed-in profile page after a sign-in completes.
/// All fields may be empty when a provider page exposes nothing
/// readable — the account entry then falls back to "Provider account".
#[derive(Clone, Debug, Default)]
struct ProviderProfile {
    name: String,
    email: String,
    avatar: String,
}

/// One pending provider sign-in tab:
/// (tab id, provider, seen_login, stage, stage_since_ms).
/// stage: 0 = waiting for sign-in, 1 = profile page requested (loading),
/// 2 = profile snapshot requested (waiting for the JS callback).
/// stage_since_ms stamps the current stage for the poll deadlines.
type ProviderPending = (usize, String, bool, u8, u64);

/// Commands from the floating overlay menu window (a separate native
/// window that renders the account / tabs-overflow menus literally
/// OVER the page). The main window's poll loop drains and executes
/// these, since only it owns the tabs/WebViews/settings signals.
#[allow(dead_code)] // AccountHistory kept: handler below still supports it.
enum OverlayCommand {
    ActivateTab(usize),
    DetachTab(usize),
    NewTab,
    Close,
    OpenAbout(String, Option<usize>),
    AccountHistory,
    /// A provider sign-in tab finished (auto-detected + profile fetched,
    /// or manual Done from the Accounts manager). Payload: provider,
    /// sign-in tab id to close afterwards (None when linked manually
    /// later), and the display profile collected from the provider's
    /// profile page when available (None = timeout/manual fallback).
    ProviderDone(String, Option<usize>, Option<ProviderProfile>),
    /// Manual "Link … account": start the profile fetch for this
    /// pending sign-in tab (the poll then navigates + snapshots, and
    /// finishes with ProviderDone) instead of linking blindly.
    BeginExtract(usize),
    /// Open the small Downloads panel (from the profile menu).
    OpenDownloadsPanel,
    /// Reveal a file/folder in Explorer (Downloads panel "Show" button).
    RevealPath(String),
    /// Delete a downloaded file (Downloads panel Delete button).
    DeleteDownload(String),
    /// Close the in-window child panel (its own X button): clears the
    /// panel flags in the poll loop, which then hides the panel.
    ClosePanel,
    /// Default-browser prompt "don't remind me again": turn the
    /// periodic check + launch prompt off (settings write in poll).
    DefaultPromptDontRemind,
    // --- Tab context menu (right-click on a tab) ---
    /// New blank tab immediately to the right of this tab.
    TabNewRight(usize),
    /// Duplicate this tab (same URL/title) right after it.
    TabDuplicate(usize),
    /// Pin/unpin this tab (pinned group parks at the strip's front).
    TabPinToggle(usize),
    /// Bookmark/unbookmark this tab's page (persisted list).
    TabBookmarkToggle(usize),
    /// Reload this tab's page (background tabs reload in place).
    TabReload(usize),
    /// Mute/unmute this tab's media.
    TabMuteToggle(usize),
    /// Open this tab in its own browser window (tear-off).
    TabOpenWindow(usize),
    /// Close this tab.
    TabClose(usize),
    /// Close every other non-pinned tab.
    TabCloseOthers(usize),
    /// Close all tabs to the right of this one (pinned ones survive).
    TabCloseRight(usize),
}

static OVERLAY_COMMANDS: std::sync::Mutex<Vec<OverlayCommand>> =
    std::sync::Mutex::new(Vec::new());

fn queue_overlay_command(cmd: OverlayCommand) {
    if let Ok(mut q) = OVERLAY_COMMANDS.lock() {
        q.push(cmd);
    }
}

fn drain_overlay_commands() -> Vec<OverlayCommand> {
    OVERLAY_COMMANDS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// Drops every tab for which `keep` is false; returns the removed ids
/// (in strip order) so callers can free their WebViews the same way.
fn retain_tabs(tabs: &mut Vec<TabInfo>, keep: impl Fn(&TabInfo) -> bool) -> Vec<usize> {
    let mut removed = Vec::new();
    tabs.retain(|t| {
        if keep(t) {
            true
        } else {
            removed.push(t.id);
            false
        }
    });
    removed
}

/// Incognito-download cleanup shared by the tab-close paths: when the
/// setting is on, files downloaded from the closing tabs are deleted
/// and their records flip to "deleted". Returns true when anything
/// changed (caller persists the registry snapshot).
fn purge_private_downloads(
    downloads: &mut Vec<DownloadRecord>,
    removed_ids: &[usize],
    delete_private: bool,
) -> bool {
    if !delete_private || removed_ids.is_empty() {
        return false;
    }
    let mut touched = false;
    for rec in downloads.iter_mut() {
        if rec.private && removed_ids.contains(&rec.tab_id) && rec.status != "deleted" {
            let _ = std::fs::remove_file(&rec.path);
            rec.status = "deleted".to_string();
            rec.deleted_ts = now_secs();
            touched = true;
        }
    }
    touched
}

/// One shared WebView2 profile for the whole app (tabs + provider sign-in
/// window), persisted under %APPDATA%\VoidBrowser\webview2. Cookies/site
/// storage (e.g. a Google sign-in done in the browser) therefore survive
/// restarts AND are shared between the sign-in window and normal tabs.
/// The context lives in a static so it is never dropped while pages exist.
fn shared_webview_context() -> &'static std::sync::Mutex<dioxus::desktop::wry::WebContext> {
    static CTX: std::sync::OnceLock<std::sync::Mutex<dioxus::desktop::wry::WebContext>> =
        std::sync::OnceLock::new();
    CTX.get_or_init(|| {
        let dir = data_dir().map(|d| d.join("webview2"));
        if let Some(d) = &dir {
            let _ = std::fs::create_dir_all(d);
        }
        std::sync::Mutex::new(dioxus::desktop::wry::WebContext::new(dir))
    })
}

/// Non-blocking try of the shared context -> NEVER wait on it while a
/// WebView is being built. Building pumps Windows messages, and a
/// re-entrant/concurrent build would otherwise deadlock on the mutex
/// (the "Continue with… freezes/crashes" bug). On contention we fall
/// back to a default-context builder for that one page.
fn try_shared_webview_context(
) -> Option<std::sync::MutexGuard<'static, dioxus::desktop::wry::WebContext>> {
    match shared_webview_context().try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// Async version for WebView creation sites: retry briefly (letting the
/// other build finish) instead of immediately falling back to a throwaway
/// default profile — a provider sign-in must land in the SHARED profile
/// or it would not persist into normal tabs. Still never blocks: the
/// sleep yields the executor, and the guard is taken only at the end.
async fn acquire_shared_webview_context(
) -> Option<std::sync::MutexGuard<'static, dioxus::desktop::wry::WebContext>> {
    for _ in 0..60 {
        if let Some(guard) = try_shared_webview_context() {
            return Some(guard);
        }
        thread_sleep(std::time::Duration::from_millis(5)).await;
    }
    try_shared_webview_context()
}

/// Client-only avatar picker: opens the Explorer file dialog, reads the
/// chosen image and returns it as a small data: URL ("" = cancelled/too
/// big). Capped at 2 MB so the encrypted accounts file stays light.
fn pick_avatar_data_url() -> Option<String> {
    let path = rfd::FileDialog::new()
        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"])
        .set_title("Choose your avatar image")
        .pick_file()?;
    let bytes = std::fs::read(&path).ok()?;
    if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    let mime = match path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        _ => "image/png",
    };
    Some(format!("data:{mime};base64,{}", b64_encode(&bytes)))
}

/// True when the provider WebView URL shows the user has finished
/// signing in at the provider (post-login landing page/host reached).
/// The check is deliberately conservative — known post-login hosts and
/// paths only, never "any page that is not the login page" — so clicking
/// a provider's "create account" link does not count as signed in. The
/// manual Done button stays as fallback for flows this misses. Void
/// only observes the URL (public navigation), never page contents or
/// credentials: the password is typed only on the provider's own page.
/// True when a URL belongs to a provider's login/auth flow (used to
/// remember that a pending sign-in tab actually passed through login
/// before its landing URL counts as signed-in).
fn provider_login_like_url(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    l.contains("login")
        || l.contains("signin")
        || l.contains("sign-in")
        || l.contains("/auth")
        || l.contains("session")
        || l.contains("accounts.google.com")
        || l.contains("login.live.com")
        || l.contains("appleid.apple.com")
        || l.contains("auth.opera.com")
}

fn provider_signin_completed(
    provider: &str,
    login_url: &str,
    url: &str,
    seen_login: bool,
) -> bool {
    let u = url.trim();
    if u.is_empty() || u == "about:blank" || u == login_url.trim() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(u) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    let login_like = ["/login", "/signin", "/sign-in", "/auth", "/session", "login.live.com"]
        .iter()
        .any(|s| path.contains(s) || (s.contains('.') && host == *s));
    match provider {
        // Only hosts that kick a signed-out visitor back to the login
        // page count (www.google.com/ is public either way — the cookie
        // check below is the primary Google signal).
        "Google" => {
            matches!(
                host.as_str(),
                "myaccount.google.com"
                    | "mail.google.com"
                    | "drive.google.com"
                    | "calendar.google.com"
                    | "photos.google.com"
                    | "docs.google.com"
            ) || (seen_login
                && host == "accounts.google.com"
                && !login_like
                && !path.contains("signin")
                && !path.contains("identifier")
                && !path.contains("challenge")
                && !path.contains("rejected"))
        }
        "Microsoft" => {
            matches!(
                host.as_str(),
                "account.microsoft.com"
                    | "outlook.live.com"
                    | "office.com"
                    | "www.office.com"
                    | "portal.office.com"
                    | "account.live.com"
            )
        }
        "Apple" => {
            host == "account.apple.com"
                || (seen_login
                    && host == "appleid.apple.com"
                    && !login_like
                    && !path.contains("signin")
                    && !path.contains("verify")
                    && !path.contains("authenticate")
                    && !path.contains("reset"))
        }
        // accounts.firefox.com/settings requires sign-in (signed-out
        // visitors are redirected to the login page first).
        "Firefox" => host == "accounts.firefox.com" && path.contains("/settings"),
        "Opera" => {
            seen_login
                && host == "auth.opera.com"
                && (path == "/account" || path.starts_with("/account/"))
                && !login_like
        }
        "GitHub" => {
            // github.com/ is IDENTICAL signed-out and signed-in (logo
            // click while logged out lands there too) — never count it
            // by URL alone; the user_session cookie check decides.
            // /settings and /notifications are auth-walled, so those
            // URLs are a reliable signal on their own.
            seen_login
                && host == "github.com"
                && (path == "/notifications" || path.starts_with("/settings"))
        }
        "Discord" => {
            host == "discord.com" && (path.starts_with("/app") || path.starts_with("/channels"))
        }
        "Steam" => {
            !login_like && host.contains("steampowered.com") && path.contains("/account")
        }
        _ => false,
    }
}

/// Feeds one real navigation URL of a pending sign-in tab: remembers
/// the login-flow visit and, on the post-login landing URL, moves the
/// entry to stage 1 (profile fetch requested) and returns the provider
/// (caller navigates the tab to its profile page). The entry is NOT
/// removed here anymore — the poll removes it once the profile snapshot
/// arrives (or the fetch times out) and queues ProviderDone then, so
/// several sign-ins of the same provider can be in flight at once.
fn provider_pending_check(
    pending: &mut Vec<ProviderPending>,
    tid: usize,
    url: &str,
) -> Option<String> {
    let pos = pending.iter().position(|(id, _, _, _, _)| *id == tid)?;
    if provider_login_like_url(url) {
        pending[pos].2 = true;
    }
    if pending[pos].3 != 0 {
        return None;
    }
    let prov = pending[pos].1.clone();
    let seen = pending[pos].2;
    let login_url = provider_signin_url(&prov)?;
    if provider_signin_completed(&prov, login_url, url, seen) {
        pending[pos].3 = 1;
        pending[pos].4 = now_millis();
        Some(prov)
    } else {
        None
    }
}

/// Move a pending sign-in tab into the profile-fetch stage (manual
/// "Link" button + cookie-based detection). Returns the provider when
/// this call performed the transition; None when the entry is gone or
/// a fetch is already running for it.
fn begin_provider_extract(
    pending: &mut Vec<ProviderPending>,
    tid: usize,
) -> Option<String> {
    let entry = pending.iter_mut().find(|e| e.0 == tid)?;
    if entry.3 != 0 {
        return None;
    }
    entry.3 = 1;
    entry.4 = now_millis();
    Some(entry.1.clone())
}

/// Signed-in profile page per provider: after sign-in detection the
/// sign-in tab is navigated here and PROFILE_SCRIPT reads the display
/// name/email/avatar the provider itself shows. Discord stays on its
/// app page (already signed-in there), hence None.
fn provider_profile_url(provider: &str) -> Option<&'static str> {
    match provider {
        "Google" => Some("https://myaccount.google.com/"),
        "Microsoft" => Some("https://account.microsoft.com/profile"),
        "Apple" => Some("https://account.apple.com/account"),
        "Firefox" => Some("https://accounts.firefox.com/settings"),
        "Opera" => Some("https://auth.opera.com/account"),
        "GitHub" => Some("https://github.com/settings/profile"),
        "Steam" => Some("https://store.steampowered.com/account/"),
        _ => None,
    }
}

/// Parse the evaluate_script_with_callback result of PROFILE_SCRIPT.
/// The callback receives a JSON-encoded string, so unwrap one layer
/// (like the title poll) and then the inner JSON object. Values are
/// sanitized (length caps, plausible email/avatar), generic page
/// headings ("My Account", "Settings"…) are discarded as names.
fn parse_provider_profile(raw: &str) -> ProviderProfile {
    let trimmed = raw.trim();
    let inner = if trimmed.starts_with('"') {
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&inner) else {
        return ProviderProfile::default();
    };
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let mut name = get("name");
    let lname = name.to_ascii_lowercase();
    if lname.is_empty()
        || lname.contains("my account")
        || lname == "account"
        || lname == "profile"
        || lname == "settings"
        || lname == "sign in"
        || lname == "login"
        || name.chars().count() > 80
    {
        name.clear();
    }
    let mut email = get("email");
    if email.chars().count() > 120 || !email.contains('@') || !email.contains('.') {
        email.clear();
    }
    let mut avatar = get("avatar");
    if avatar.chars().count() > 2048
        || !(avatar.starts_with("http://")
            || avatar.starts_with("https://")
            || avatar.starts_with("data:image/"))
    {
        avatar.clear();
    }
    ProviderProfile {
        name,
        email,
        avatar,
    }
}

/// Primary sign-in signal for providers whose post-login landing URL is
/// indistinguishable from the signed-out page (GitHub home, Google home,
/// SPA flows that never change the URL): the provider's session cookie
/// exists in the shared profile only AFTER a real sign-in. Only cookie
/// NAMES and domains are inspected — values are never read, logged or
/// stored, and Void still never sees any password (it is typed only on
/// the provider's own page).
fn provider_session_cookie_present(wv: &WebView, provider: &str) -> bool {
    let distinctive = matches!(
        provider,
        "Google" | "Microsoft" | "GitHub" | "Discord" | "Steam" | "Firefox"
    );
    if !distinctive {
        return false;
    }
    let Ok(list) = wv.cookies() else {
        return false;
    };
    list.iter().any(|c| {
        let name = c.name();
        let dom = c.domain().unwrap_or("");
        match provider {
            // Set only once authenticated (signed-out profiles carry
            // NID/AEC-style analytics cookies instead).
            "Google" => dom.contains("google.") && matches!(name, "SID" | "SAPISID"),
            "Microsoft" => {
                name.starts_with("ESTSAUTH")
                    && (dom.contains("live.com") || dom.contains("microsoft.com"))
            }
            "Firefox" => name == "session" && dom.contains("firefox.com"),
            "GitHub" => name == "user_session" && dom.contains("github.com"),
            "Discord" => name == "token" && dom.contains("discord.com"),
            "Steam" => name == "steamLoginSecure" && dom.contains("steampowered.com"),
            _ => false,
        }
    })
}

/// Folder picker for the custom downloads location (Settings → Profile &
/// security). Returns the chosen folder as a String (None = cancelled).
fn pick_download_folder() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("Choose downloads folder")
        .pick_folder()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Where a download goes: the configured downloads folder (custom
/// override, else %USERPROFILE%\Downloads) with a sanitized,
/// de-duplicated filename (never silently overwrite an earlier file).
fn download_target_path(url: &str, suggested: &PathBuf) -> PathBuf {
    let dir = effective_download_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut name = suggested
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.trim().is_empty() {
        if let Ok(u) = url::Url::parse(url) {
            if let Some(segs) = u.path_segments() {
                if let Some(last) = segs.filter(|s| !s.is_empty()).last() {
                    name = last.to_string();
                }
            }
        }
    }
    let mut clean: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while clean.ends_with('.') || clean.ends_with(' ') {
        clean.pop();
    }
    if clean.trim().is_empty() {
        clean = "download".to_string();
    }
    let (stem, ext) = match clean.rfind('.') {
        Some(i) if i > 0 => (clean[..i].to_string(), clean[i..].to_string()),
        _ => (clean.clone(), String::new()),
    };
    let mut candidate = dir.join(&clean);
    let mut n = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    candidate
}

/// One-line snapshot of every cookie a WebView exposes (name=value plus
/// domain/path/flags via Cookie's Display). The poll loop refreshes the
/// `site_cookies` signal with these lines; the cookies page deletes by
/// matching the exact same formatted line against a fresh listing, so
/// both sides must use this one formatter.
fn cookie_snapshot(wv: &WebView) -> Vec<String> {
    match wv.cookies() {
        Ok(list) => list.iter().map(|c| c.to_string()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Snapshot from any live WebView (cookies live in one shared store per
/// WebView2 profile, so any open page can list them all).
fn cookie_snapshot_any(wvs: &HashMap<usize, WebView>) -> Vec<String> {
    for wv in wvs.values() {
        let snap = cookie_snapshot(wv);
        if !snap.is_empty() {
            return snap;
        }
    }
    Vec::new()
}

/// Delete the cookie whose formatted line equals `target` from the
/// shared store, using the first WebView that knows it. Returns true
/// when something was deleted.
fn delete_cookie_line(wvs: &HashMap<usize, WebView>, target: &str) -> bool {
    for wv in wvs.values() {
        if let Ok(list) = wv.cookies() {
            if let Some(found) = list.iter().find(|c| c.to_string() == target) {
                return wv.delete_cookie(found).is_ok();
            }
        }
    }
    false
}

/// Delete every cookie visible through any live WebView.
fn delete_all_cookies(wvs: &HashMap<usize, WebView>) -> usize {
    let mut removed = 0usize;
    for wv in wvs.values() {
        if let Ok(list) = wv.cookies() {
            for c in &list {
                if wv.delete_cookie(c).is_ok() {
                    removed += 1;
                }
            }
            if removed > 0 {
                break;
            }
        }
    }
    removed
}

/// Client (logical window) coordinates where the current tab drag started.
/// The OS poll loop passes `initial + (screen_now - screen_start) / scale`
/// as the absolute cursor position; using the *initial* point (not the
/// signal, which shifts by one slot on every reorder swap) keeps the
/// passed coordinates equal to the real cursor position.
static INITIAL_DRAG_CLIENT: std::sync::Mutex<Option<(f64, f64)>> =
    std::sync::Mutex::new(None);

fn set_initial_drag_client(x: f64, y: f64) {
    if let Ok(mut g) = INITIAL_DRAG_CLIENT.lock() {
        *g = Some((x, y));
    }
}

fn clear_initial_drag_client() {
    if let Ok(mut g) = INITIAL_DRAG_CLIENT.lock() {
        *g = None;
    }
}

fn initial_drag_client() -> Option<(f64, f64)> {
    INITIAL_DRAG_CLIENT.lock().ok().and_then(|g| *g)
}

// ---------- debug logging (on by default, but only low-frequency ----------
// ---------- events are logged: activations, navigations, clicks in ----------
// ---------- Settings, visibility changes. Hot mousemove paths never log.) ----------
static DEBUG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn debug_enabled() -> bool {
    *DEBUG_ENABLED.get_or_init(|| {
        std::env::var("VOID_DEBUG")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true)
    })
}

pub fn reset_debug_log() {
    if !debug_enabled() {
        return;
    }
    let Some(dir) = data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("debug.log"), "");
}

/// The log file handle, opened ONCE and reused. The old version ran
/// create_dir_all + open/append on every call — that was polling-loop
/// friction on low-frequency events (navigations, RAM sleeps, clicks).
static DEBUG_FILE: std::sync::OnceLock<std::sync::Mutex<Option<std::fs::File>>> =
    std::sync::OnceLock::new();

pub fn debug_log(msg: &str) {
    if !debug_enabled() {
        return;
    }
    use std::io::Write as _;
    let slot = DEBUG_FILE.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        let Some(dir) = data_dir() else { return };
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        *guard = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("debug.log"))
            .ok();
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if let Some(f) = guard.as_mut() {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn GetCursorPos(point: *mut CursorPoint) -> i32;
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

#[repr(C)]
struct CursorPoint {
    x: i32,
    y: i32,
}

fn poll_cursor() -> (i32, i32) {
    #[cfg(windows)]
    unsafe {
        let mut pt = CursorPoint { x: 0, y: 0 };
        GetCursorPos(&mut pt as *mut CursorPoint);
        (pt.x, pt.y)
    }
    #[cfg(not(windows))]
    {
        (0, 0)
    }
}

fn poll_left_down() -> bool {
    #[cfg(windows)]
    unsafe {
        (GetAsyncKeyState(1) as u16) & 0x8000 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn poll_kind() -> PollKind {
    POLL_KIND.lock().map(|g| *g).unwrap_or(PollKind::Idle)
}

fn cursor_sample() -> Option<(i32, i32)> {
    CURSOR_SAMPLE.lock().ok().and_then(|g| *g)
}

fn drag_start_screen() -> (i32, i32) {
    DRAG_START_SCREEN.lock().map(|g| *g).unwrap_or((0, 0))
}

fn scroll_drag_start() -> (i32, f64) {
    SCROLL_DRAG_START.lock().map(|g| *g).unwrap_or((0, 0.0))
}

fn set_poll_kind(kind: PollKind) {
    if let Ok(mut g) = POLL_KIND.lock() {
        *g = kind;
    }
    if kind == PollKind::Idle {
        if let Ok(mut g) = CURSOR_SAMPLE.lock() {
            *g = None;
        }
    }
}

fn spawn_poll_thread() {
    std::thread::spawn(move || loop {
        if poll_kind() == PollKind::Idle {
            break;
        }
        if let Ok(mut g) = CURSOR_SAMPLE.lock() {
            *g = Some(poll_cursor());
        }
        if !poll_left_down() {
            debug_log("poll thread: left button released -> Idle");
            set_poll_kind(PollKind::Idle);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(6));
    });
}

fn begin_tab_drag_poll() {
    if poll_kind() != PollKind::Idle {
        debug_log("begin_tab_drag_poll IGNORED: poll not idle");
        return;
    }
    let pos = poll_cursor();
    debug_log(&format!("begin_tab_drag_poll screen=({},{}) left_down={}", pos.0, pos.1, poll_left_down()));
    if let Ok(mut g) = DRAG_START_SCREEN.lock() {
        *g = pos;
    }
    if let Ok(mut g) = CURSOR_SAMPLE.lock() {
        *g = Some(pos);
    }
    set_poll_kind(PollKind::TabDrag);
    spawn_poll_thread();
}

fn begin_scroll_drag(start_offset: f64) {
    if poll_kind() != PollKind::Idle {
        debug_log("begin_scroll_drag IGNORED: poll not idle");
        return;
    }
    let pos = poll_cursor();
    debug_log(&format!("begin_scroll_drag start_offset={start_offset:.0} screen=({},{})", pos.0, pos.1));
    if let Ok(mut g) = SCROLL_DRAG_START.lock() {
        *g = (pos.1, start_offset);
    }
    if let Ok(mut g) = CURSOR_SAMPLE.lock() {
        *g = Some(pos);
    }
    set_poll_kind(PollKind::ScrollDrag);
    spawn_poll_thread();
}

// ---------- low-level mouse wheel hook ----------
// WM_MOUSEWHEEL goes to the window with keyboard focus — after a page
// WebView is created it holds focus, so wheel events never reach the DOM
// (this is why the list could not be scrolled with the wheel). A
// WH_MOUSE_LL hook sees the wheel regardless of focus; events inside our
// window rect are queued for the poll loop to apply.
static WHEEL_EVENTS: std::sync::Mutex<Vec<(i32, i32, i32)>> = std::sync::Mutex::new(Vec::new());
/// Left-button-down screen points recorded by the same hook. Clicks on
/// the native page WebView never reach the DOM, so the poll loop uses
/// these to close an open dropdown when the user clicks outside it
/// (including clicks on the page itself).
static CLICK_EVENTS: std::sync::Mutex<Vec<(i32, i32)>> = std::sync::Mutex::new(Vec::new());
static APP_WINDOW_RECT: std::sync::Mutex<(i32, i32, i32, i32)> =
    std::sync::Mutex::new((0, 0, 0, 0));
static OVERFLOW_MAX_SCROLL: std::sync::Mutex<f64> = std::sync::Mutex::new(0.0);

fn set_overflow_max_scroll(v: f64) {
    if let Ok(mut g) = OVERFLOW_MAX_SCROLL.lock() {
        *g = v.max(0.0);
    }
}

fn overflow_max_scroll() -> f64 {
    OVERFLOW_MAX_SCROLL.lock().map(|g| *g).unwrap_or(0.0)
}
static MOUSE_HOOK_ONCE: std::sync::Once = std::sync::Once::new();

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn SetWindowsHookExW(
        id_hook: i32,
        lpfn: extern "system" fn(i32, usize, isize) -> isize,
        hmod: *mut std::ffi::c_void,
        thread_id: u32,
    ) -> *mut std::ffi::c_void;
    fn CallNextHookEx(
        hhk: *mut std::ffi::c_void,
        code: i32,
        wparam: usize,
        lparam: isize,
    ) -> isize;
    fn GetMessageW(msg: *mut RawMsg, hwnd: *mut std::ffi::c_void, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const RawMsg) -> i32;
    fn DispatchMessageW(msg: *const RawMsg) -> isize;
    fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
#[repr(C)]
struct HookPoint {
    x: i32,
    y: i32,
}

#[cfg(windows)]
#[repr(C)]
struct MouseHookStruct {
    pt: HookPoint,
    mouse_data: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

#[cfg(windows)]
#[repr(C)]
struct RawMsg {
    hwnd: *mut std::ffi::c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: HookPoint,
    l_private: u32,
}

#[cfg(windows)]
extern "system" fn mouse_hook_proc(code: i32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        let next = CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
        // WM_LBUTTONDOWN = 0x0201: record clicks for outside-menu closing.
        if code == 0 && wparam == 0x0201 && lparam != 0 {
            let info = &*(lparam as *const MouseHookStruct);
            let (x, y) = (info.pt.x, info.pt.y);
            if app_rect_contains(x, y) {
                if let Ok(mut q) = CLICK_EVENTS.lock() {
                    q.push((x, y));
                }
            }
        }
        // WM_MOUSEWHEEL = 0x020A; HC_ACTION = 0
        if code == 0 && wparam == 0x020A && lparam != 0 {
            let info = &*(lparam as *const MouseHookStruct);
            let delta = ((info.mouse_data >> 16) as u16 as i16) as i32;
            let (x, y) = (info.pt.x, info.pt.y);
            if app_rect_contains(x, y) {
                if let Ok(mut q) = WHEEL_EVENTS.lock() {
                    q.push((delta, x, y));
                }
            }
        }
        next
    }
}

fn app_rect_contains(x: i32, y: i32) -> bool {
    let Ok(g) = APP_WINDOW_RECT.lock() else { return true };
    let (l, t, r, b) = *g;
    if l == 0 && t == 0 && r == 0 && b == 0 {
        return true; // rect not published yet — accept, poll loop filters by menu state
    }
    x >= l && x < r && y >= t && y < b
}

fn set_app_window_rect(l: i32, t: i32, r: i32, b: i32) {
    if let Ok(mut g) = APP_WINDOW_RECT.lock() {
        *g = (l, t, r, b);
    }
}

#[cfg(windows)]
fn ensure_mouse_hook() {
    MOUSE_HOOK_ONCE.call_once(|| {
        std::thread::spawn(move || unsafe {
            let hmod = GetModuleHandleW(std::ptr::null());
            // WH_MOUSE_LL = 14
            let hook = SetWindowsHookExW(14, mouse_hook_proc, hmod, 0);
            debug_log(&format!("mouse wheel hook installed={}", !hook.is_null()));
            if hook.is_null() {
                return;
            }
            let mut msg: RawMsg = std::mem::zeroed();
            loop {
                let r = GetMessageW(&mut msg as *mut RawMsg, std::ptr::null_mut(), 0, 0);
                if r <= 0 {
                    break;
                }
                TranslateMessage(&msg as *const RawMsg);
                DispatchMessageW(&msg as *const RawMsg);
            }
        });
    });
}

#[cfg(not(windows))]
fn ensure_mouse_hook() {}

/// A sleep future backed by a plain thread (no tokio dependency needed).
struct ThreadSleep {
    rx: Option<std::sync::mpsc::Receiver<()>>,
    wake: std::sync::Arc<std::sync::Mutex<Option<std::task::Waker>>>,
}

impl std::future::Future for ThreadSleep {
    type Output = ();
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let Some(rx) = self.rx.as_ref() else {
            return std::task::Poll::Ready(());
        };
        match rx.try_recv() {
            Ok(()) => {
                self.rx = None;
                std::task::Poll::Ready(())
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                std::task::Poll::Ready(())
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if let Ok(mut slot) = self.wake.lock() {
                    *slot = Some(cx.waker().clone());
                }
                std::task::Poll::Pending
            }
        }
    }
}

fn thread_sleep(dur: std::time::Duration) -> ThreadSleep {
    let (tx, rx) = std::sync::mpsc::channel();
    let wake: std::sync::Arc<std::sync::Mutex<Option<std::task::Waker>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let wake2 = wake.clone();
    std::thread::spawn(move || {
        std::thread::sleep(dur);
        let _ = tx.send(());
        if let Ok(mut slot) = wake2.lock() {
            if let Some(w) = slot.take() {
                w.wake();
            }
        }
    });
    ThreadSleep {
        rx: Some(rx),
        wake,
    }
}

/// Writes the complete browser state (settings + history + open tabs +
/// active tab) to data.json — used by the debounced autosave, the manual
/// "Save settings" button and "Reload browser" (which must lose nothing).
fn persist_all(
    settings: BrowserSettings,
    history: Vec<HistoryEntry>,
    tabs: Vec<TabInfo>,
    active_tab_id: usize,
    bookmarks: Vec<BookmarkEntry>,
) {
    let active_idx = tabs.iter().position(|t| t.id == active_tab_id).unwrap_or(0);
    let (profile_password, history_enc) =
        crate::data::encrypted_history_for_save(&history);
    save_data(&PersistedData {
        settings: Some(settings),
        // With a profile password the plain field stays empty on disk —
        // only the encrypted blob carries the history.
        history: if profile_password { Vec::new() } else { history },
        history_enc,
        profile_password,
        // Consume the cloned tabs by value: title/url strings move into
        // the session rows instead of being cloned a second time.
        tabs: tabs
            .into_iter()
            .map(|t| SessionTab {
                title: t.title,
                url: t.url,
                pinned: t.pinned,
            })
            .collect(),
        active_tab: active_idx,
        bookmarks,
    });
}

/// True for legacy Yandex start-page/homepage URLs (removed engine):
/// old configs using ya.ru must not keep resurrecting the Russian-origin
/// start page.
fn is_yandex_url(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.contains("ya.ru") || l.contains("yandex.")
}

/// Start-page constructor list: the saved presets, or just the homepage
/// when the user has not built a list yet. Legacy Yandex entries are
/// filtered out (falling back to Google) so old settings migrate cleanly.
fn effective_start_pages(st: &BrowserSettings) -> Vec<String> {
    let mut list: Vec<String> = if st.start_pages.is_empty() {
        if is_yandex_url(&st.homepage) {
            vec!["https://www.google.com/".to_string()]
        } else {
            vec![st.homepage.clone()]
        }
    } else {
        st.start_pages
            .iter()
            .filter(|u| !is_yandex_url(u))
            .cloned()
            .collect()
    };
    if list.is_empty() {
        list.push("https://www.google.com/".to_string());
    }
    list
}

/// Effective (accent, accent2) for the current settings: a valid custom
/// hex wins (with derived second color), otherwise the named preset.
fn effective_accent(st: &BrowserSettings) -> (String, String) {
    if is_valid_hex_color(&st.accent_rgb) {
        return (st.accent_rgb.clone(), derive_accent2(&st.accent_rgb));
    }
    let (a, a2) = preset_colors(&st.accent);
    (a.to_string(), a2.to_string())
}

/// Is a window-client point inside an open dropdown (or on its toggle
/// button)? Used by the mouse-hook outside-click closer with generous
/// rectangles (menu max-height is 440px; zones extend a bit past the
/// real menu so a click on a menu item is never mistaken for outside).
fn click_inside_open_menu(
    x: f64,
    y: f64,
    win_w: f64,
    win_h: f64,
    top_h: f64,
    vertical: bool,
    sidebar_w: f64,
    account_open: bool,
    overflow_open: bool,
    downloads_open: bool,
    // Tab context menu (child panel, kind 4): its live logical rect
    // (x, y, w, h) while open. Clicks there land on the panel WebView
    // itself — never mistake them for an outside click (this also
    // covers a fresh right-click on another tab, which re-anchors the
    // menu under the cursor: the press point is inside the new rect).
    tab_ctx_rect: Option<(f64, f64, f64, f64)>,
) -> bool {
    // The account/Downloads toggle buttons sit in the nav row at the
    // top-right. A press there is handled by the buttons' own toggle
    // click — never treat it as an outside click (this also covers
    // the poll evaluating the queued opening press just after the
    // panel opened).
    if x >= win_w - 340.0 && y >= top_h - 75.0 && y <= top_h + 2.0 {
        return true;
    }
    if account_open
        && x >= win_w - 332.0
        && x <= win_w - 2.0
        && y >= top_h - 70.0
        && y <= top_h + 480.0
    {
        return true;
    }
    // Downloads overlay popup: ~404px wide at right:12px, ~532px tall.
    // (Clicks there land on the popup window itself, but the global
    // hook also sees the press — never mistake a panel click for an
    // outside one.)
    if downloads_open
        && x >= win_w - 416.0
        && x <= win_w - 2.0
        && y >= top_h - 70.0
        && y <= top_h + 590.0
    {
        return true;
    }
    if overflow_open {
        if vertical {
            if x >= sidebar_w - 6.0
                && x <= sidebar_w + 324.0
                && y >= win_h - 500.0
                && y <= win_h + 4.0
            {
                return true;
            }
            // Its toggle buttons live at the sidebar bottom.
            if x < sidebar_w && y >= win_h - 130.0 {
                return true;
            }
        } else if x >= win_w - 332.0
            && x <= win_w - 2.0
            && y >= top_h - 112.0
            && y <= top_h + 480.0
        {
            return true;
        }
    }
    if let Some((tx, ty, tw, th)) = tab_ctx_rect {
        // Small margin: the menu opens 6px below the cursor, so the
        // opening press itself sits just above the rect.
        if x >= tx - 10.0 && x <= tx + tw + 4.0 && y >= ty - 10.0 && y <= ty + th + 4.0 {
            return true;
        }
    }
    false
}

/// Inline custom properties for the manual customization (top-bar color,
/// app background color/gradient). Background *images* were removed on
/// purpose — color/gradient only. Everything degrades to the theme when
/// a value is empty/invalid.
fn custom_bg_style(st: &BrowserSettings) -> String {
    let mut out = String::new();
    if is_valid_hex_color(&st.chrome_color) {
        out.push_str(&format!(
            "--chrome-bg: {}; ",
            hex_alpha(&st.chrome_color, st.chrome_opacity)
        ));
    }
    if let Some(grad) = bg_gradient_css(&st.bg_gradient) {
        out.push_str(&format!("background: {grad};"));
    } else if is_valid_hex_color(&st.bg_color) {
        out.push_str(&format!("background: {}; --bg: {};", st.bg_color, st.bg_color));
    }
    out
}

/// --- New Settings batch helpers (launch / theme / home / a11y) ---

/// Windows light/dark preference, cached 30s (one `reg query` at most
/// per 30s, and only consulted while theme mode = system).
fn os_dark_mode() -> bool {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
        std::sync::Mutex::new(None);
    if let Ok(mut g) = CACHE.lock() {
        if let Some((at, v)) = *g {
            if at.elapsed() < std::time::Duration::from_secs(30) {
                return v;
            }
        }
        let v = read_os_dark();
        *g = Some((std::time::Instant::now(), v));
        return v;
    }
    read_os_dark()
}

// Direct advapi32 registry reads (HKCU). The previous implementation
// spawned `reg.exe` and waited for it — a process spawn + AV scan on
// the UI thread during startup/render whenever the theme followed
// Windows or the default-browser check ran. These reads are ~free.
#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: *mut std::ffi::c_void,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut *mut std::ffi::c_void,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: *mut std::ffi::c_void,
        value: *const u16,
        reserved: *mut std::ffi::c_void,
        value_type: *mut u32,
        data: *mut u8,
        size: *mut u32,
    ) -> i32;
    fn RegCloseKey(hkey: *mut std::ffi::c_void) -> i32;
}

/// (value type, raw bytes) of a registry value under `root`
/// (0x8000_0001 = HKCU, 0x8000_0002 = HKLM), or None if missing/unreadable.
#[cfg(windows)]
fn reg_read_root(root: usize, key_path: &str, value_name: &str) -> Option<(u32, Vec<u8>)> {
    const KEY_QUERY_VALUE: u32 = 0x0001;
    let key_w: Vec<u16> = key_path.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: *mut std::ffi::c_void = std::ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            root as *mut std::ffi::c_void,
            key_w.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if rc != 0 || hkey.is_null() {
        return None;
    }
    let mut buf = vec![0u8; 4096];
    let mut size = buf.len() as u32;
    let mut value_type = 0u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut value_type,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if rc != 0 {
        return None;
    }
    buf.truncate(size as usize);
    Some((value_type, buf))
}

#[cfg(windows)]
fn reg_read(key_path: &str, value_name: &str) -> Option<(u32, Vec<u8>)> {
    reg_read_root(0x8000_0001, key_path, value_name)
}

#[cfg(windows)]
fn reg_read_string_root(root: usize, key_path: &str, value_name: &str) -> Option<String> {
    // REG_SZ (1) / REG_EXPAND_SZ (2)
    let (value_type, bytes) = reg_read_root(root, key_path, value_name)?;
    if value_type != 1 && value_type != 2 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string(),
    )
}

#[cfg(windows)]
fn reg_read_string(key_path: &str, value_name: &str) -> Option<String> {
    // REG_SZ (1) / REG_EXPAND_SZ (2)
    let (value_type, bytes) = reg_read(key_path, value_name)?;
    if value_type != 1 && value_type != 2 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string(),
    )
}

#[cfg(windows)]
fn reg_read_u32(key_path: &str, value_name: &str) -> Option<u32> {
    // REG_DWORD (4)
    let (value_type, bytes) = reg_read(key_path, value_name)?;
    if value_type != 4 || bytes.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Official WebView2 download page (Evergreen Runtime bootstrapper).
#[cfg(windows)]
const WEBVIEW2_DOWNLOAD_URL: &str =
    "https://developer.microsoft.com/en-us/microsoft-edge/webview2/";

/// Fallback file check for the Evergreen Runtime: any version folder
/// under <Program Files (x86)>\Microsoft\EdgeWebView\Application with
/// msedgewebview2.exe in it.
#[cfg(windows)]
fn edge_webview2_folder_present() -> bool {
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(base) = std::env::var_os(var) else {
            continue;
        };
        let app_dir = PathBuf::from(base)
            .join("Microsoft")
            .join("EdgeWebView")
            .join("Application");
        if let Ok(entries) = std::fs::read_dir(&app_dir) {
            for entry in entries.flatten() {
                let exe = entry.path().join("msedgewebview2.exe");
                if exe.exists() {
                    return true;
                }
            }
        }
    }
    false
}

/// Is the Microsoft Edge WebView2 Runtime (Evergreen) installed?
/// Deliberately cheap so it adds nothing noticeable to launch time:
/// the runtime registers itself with EdgeUpdate under the WebView2
/// client GUID {F3017226-FE2A-4295-8BDF-00C3A9A7E4C5} with a non-empty
/// `pv` version value (HKLM per-machine / HKCU per-user, plus the
/// WOW6432Node views for 32-bit registrations on 64-bit Windows);
/// a couple of registry opens cost well under a millisecond. If the
/// registry somehow has nothing, fall back to looking for the
/// runtime binaries on disk.
pub fn webview2_runtime_present() -> bool {
    #[cfg(windows)]
    {
        // Diagnostic override (same style as VOID_DEBUG): forces the
        // "runtime missing" branch so the dialog can be exercised on
        // machines that do have WebView2 installed.
        if std::env::var_os("VOID_FORCE_MISSING_WEBVIEW2").is_some() {
            return false;
        }
        const CLIENT_GUID: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
        let keys = [
            format!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{CLIENT_GUID}"),
            format!(r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{CLIENT_GUID}"),
        ];
        for root in [0x8000_0002usize, 0x8000_0001usize] {
            for key in &keys {
                if let Some(pv) = reg_read_string_root(root, key, "pv") {
                    if !pv.trim().is_empty() {
                        return true;
                    }
                }
            }
        }
        edge_webview2_folder_present()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn open_webview2_download_page() {
    let op = wide("open");
    let url = wide(WEBVIEW2_DOWNLOAD_URL);
    unsafe {
        ShellExecuteW(
            0,
            op.as_ptr(),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

#[cfg(windows)]
#[repr(C)]
struct TaskDialogButton {
    n_button_id: i32,
    psz_button_text: *const u16,
}

#[cfg(windows)]
#[repr(C)]
struct TaskDialogConfig {
    cb_size: u32,
    hwnd_parent: *mut std::ffi::c_void,
    hinstance: *mut std::ffi::c_void,
    flags: u32,
    common_buttons: u32,
    window_title: *const u16,
    main_icon: *const u16,
    main_instruction: *const u16,
    content: *const u16,
    c_buttons: u32,
    p_buttons: *const TaskDialogButton,
    n_default_button: i32,
    c_radio_buttons: u32,
    p_radio_buttons: *const TaskDialogButton,
    n_default_radio_button: i32,
    verification_text: *const u16,
    expanded_information: *const u16,
    expanded_control_text: *const u16,
    collapsed_control_text: *const u16,
    footer_icon: *const u16,
    footer_text: *const u16,
    callback: *mut std::ffi::c_void,
    callback_data: isize,
    cx_width: u32,
}

#[cfg(windows)]
#[link(name = "comctl32")]
extern "system" {
    fn TaskDialogIndirect(
        config: *const TaskDialogConfig,
        button: *mut i32,
        radio: *mut i32,
        verification: *mut i32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(
        hwnd: *mut std::ffi::c_void,
        text: *const u16,
        caption: *const u16,
        typ: u32,
    ) -> i32;
}

// ShellExecuteW is already declared with the window helpers above.

/// System dialog shown when the WebView2 Runtime is missing: a native
/// Windows task dialog (English) with two buttons — OK just dismisses
/// it (the app then exits), Download opens the official WebView2 page.
pub fn show_missing_webview2_dialog() {
    #[cfg(windows)]
    {
        const DOWNLOAD_ID: i32 = 1002;
        let title = wide("Void Browser");
        let instruction = wide("Microsoft Edge WebView2 Runtime is missing");
        let content = wide(
            "Void Browser needs the Microsoft Edge WebView2 Runtime to display web pages, but it was not found on this computer.\n\n\
             Please download and install the WebView2 Runtime, then launch Void Browser again.",
        );
        let ok_text = wide("OK");
        let download_text = wide("Download...");
        let buttons = [
            TaskDialogButton {
                n_button_id: 1, // IDOK
                psz_button_text: ok_text.as_ptr(),
            },
            TaskDialogButton {
                n_button_id: DOWNLOAD_ID,
                psz_button_text: download_text.as_ptr(),
            },
        ];
        let config = TaskDialogConfig {
            cb_size: std::mem::size_of::<TaskDialogConfig>() as u32,
            hwnd_parent: std::ptr::null_mut(),
            hinstance: std::ptr::null_mut(),
            flags: 0x0000_0008, // TDF_ALLOW_DIALOG_CANCELLATION
            common_buttons: 0,
            window_title: title.as_ptr(),
            main_icon: std::ptr::null(),
            main_instruction: instruction.as_ptr(),
            content: content.as_ptr(),
            c_buttons: buttons.len() as u32,
            p_buttons: buttons.as_ptr(),
            n_default_button: DOWNLOAD_ID,
            c_radio_buttons: 0,
            p_radio_buttons: std::ptr::null(),
            n_default_radio_button: 0,
            verification_text: std::ptr::null(),
            expanded_information: std::ptr::null(),
            expanded_control_text: std::ptr::null(),
            collapsed_control_text: std::ptr::null(),
            footer_icon: std::ptr::null(),
            footer_text: std::ptr::null(),
            callback: std::ptr::null_mut(),
            callback_data: 0,
            cx_width: 0,
        };
        let mut pressed: i32 = 0;
        let hr = unsafe {
            TaskDialogIndirect(
                &config,
                &mut pressed,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if hr == 0 {
            if pressed == DOWNLOAD_ID {
                open_webview2_download_page();
            }
            return;
        }
        // Fallback (very old comctl32): standard MessageBox — OK/Cancel,
        // where Cancel opens the download page.
        let mr = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                content.as_ptr(),
                title.as_ptr(),
                0x0000_0001 | 0x0000_0010, // MB_OKCANCEL | MB_ICONERROR
            )
        };
        if mr == 2 {
            // IDCANCEL
            open_webview2_download_page();
        }
    }
    #[cfg(not(windows))]
    {
    }
}

fn read_os_dark() -> bool {
    #[cfg(windows)]
    {
        // AppsUseLightTheme: 1 = light apps (not dark), 0 = dark apps.
        // Unknown/unreadable keeps the historical dark default.
        match reg_read_u32(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        ) {
            Some(0) => true,
            Some(_) => false,
            None => true,
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Effective dark/light: explicit mode wins; "system" follows Windows;
/// "" (old files) derives from the legacy dark_mode flag.
fn effective_dark_mode(st: &BrowserSettings) -> bool {
    match st.theme_mode.as_str() {
        "light" => false,
        "system" => os_dark_mode(),
        "dark" => true,
        _ => st.dark_mode,
    }
}

/// Effective compact chrome: manual flag OR density = compact.
fn effective_compact(st: &BrowserSettings) -> bool {
    st.compact_tabs || st.window_density == "compact"
}

fn density_root_class(st: &BrowserSettings) -> &'static str {
    match st.window_density.as_str() {
        "compact" => " fx-density-compact",
        "touch" => " fx-density-touch",
        "auto" => " fx-density-auto",
        _ => "",
    }
}

/// Built-in starter bookmarks (no separate bookmarks store exists;
/// these seed the home shortcuts + address-bar bookmark results).
fn starter_bookmarks() -> Vec<(String, String)> {
    vec![
        ("Google".to_string(), "https://www.google.com".to_string()),
        ("GitHub".to_string(), "https://github.com".to_string()),
        (
            "Rust MC Launcher".to_string(),
            "https://github.com/xrinbobra888/Rust-Minecraft-Launcher".to_string(),
        ),
    ]
}

/// Normalised UI language code ("en" default, unknown -> "en").
/// Only English and Ukrainian are offered; any legacy ja/zh value
/// saved by older builds falls back to English here.
fn ui_lang(st: &BrowserSettings) -> &'static str {
    match st.ui_language.as_str() {
        "uk" => "uk",
        _ => "en",
    }
}

/// Heading translator: Settings nav/titles + home page strings.
fn tr(lang: &str, en: &'static str, uk: &'static str) -> &'static str {
    match lang {
        "uk" => uk,
        _ => en,
    }
}

/// Whole-interface translator: maps a visible English UI string to its
/// Ukrainian counterpart when the UI language is Ukrainian; anything not
/// in the table stays English (web-page content is never touched).
fn t(lang: &str, en: &'static str) -> &'static str {
    if lang != "uk" {
        return en;
    }
    match en {
        // --- chrome / nav / tabs ---
        "New tab" => "Нова вкладка",
        "+ New tab" => "+ Нова вкладка",
        "Close tab" => "Закрити вкладку",
        "New Tab to Right" => "Нова вкладка праворуч",
        "Duplicate Tab" => "Дублювати вкладку",
        "Pin Tab" => "Закріпити вкладку",
        "Unpin Tab" => "Відкріпити вкладку",
        "Bookmark Tab" => "Додати в закладки",
        "Remove Bookmark" => "Видалити з закладок",
        "Reload Tab" => "Перезавантажити вкладку",
        "Mute Tab" => "Вимкнути звук вкладки",
        "Unmute Tab" => "Увімкнути звук вкладки",
        "Muted" => "Звук вимкнено",
        "Close Other Tabs" => "Закрити інші вкладки",
        "Close Tabs to the Right" => "Закрити вкладки праворуч",
        "Close" => "Закрити",
        "Home" => "Додому",
        "Downloads" => "Завантаження",
        "Account" => "Обліковий запис",
        "Settings" => "Налаштування",
        "Search or enter address…" => "Пошук або адреса…",
        "Search tabs" => "Пошук вкладок",
        "No matching tabs" => "Немає відповідних вкладок",
        "Show hidden tabs" => "Показати приховані вкладки",
        "Another tab" => "Інша вкладка",
        "Browser history" => "Історія браузера",
        "Browser history · Ctrl+H" => "Історія браузера · Ctrl+H",
        "Ctrl+H — open browser history" => "Ctrl+H — відкрити історію браузера",
        "Ctrl+H" => "Ctrl+H",
        "Minimize" => "Згорнути",
        "Maximize / restore" => "Розгорнути / відновити",
        "Open in new window" => "Відкрити в новому вікні",
        "Scroll up" => "Прокрутити вгору",
        "Scroll down" => "Прокрутити вниз",
        "Example tab" => "Приклад вкладки",
        "Trending" => "Популярне",
        "Recent search" => "Недавній пошук",
        "Visited" => "Відвідано",
        "Bookmarked" => "У закладках",
        "Open tab" => "Відкрита вкладка",
        "Shortcut" => "Швидкий перехід",
        "Quick action" => "Швидка дія",
        "Discord — click to open Discord settings" => "Discord — натисніть, щоб відкрити налаштування Discord",
        // --- settings nav / sections ---
        "General" => "Загальне",
        "Appearance" => "Вигляд",
        "Interface" => "Інтерфейс",
        "Integrations" => "Інтеграції",
        "Performance" => "Продуктивність",
        "Profile & security" => "Профіль і безпека",
        "Accounts" => "Облікові записи",
        "Experimental" => "Експериментальне",
        "Accessibility" => "Доступність",
        "At launch" => "При запуску",
        "About Void" => "Про Void",
        "Start page" => "Стартова сторінка",
        "Search engine" => "Пошукова система",
        "Home page content" => "Вміст домашньої сторінки",
        "Address results" => "Результати адреси",
        "Reset defaults" => "Скинути до стандартних",
        "Theme mode & presets" => "Режим теми та пресети",
        "Theme accent" => "Акцент теми",
        "Top bar & background" => "Верхня панель і тло",
        "Live preview" => "Живий перегляд",
        "Window density" => "Густина вікна",
        "Home backdrops" => "Тла домашньої сторінки",
        "Related settings" => "Пов’язані налаштування",
        "Save settings" => "Зберегти налаштування",
        "Reload browser" => "Перезавантажити браузер",
        // --- common buttons / status ---
        "Clear" => "Очистити",
        "Delete" => "Видалити",
        "Delete all" => "Видалити все",
        "Remove" => "Прибрати",
        "Refresh" => "Оновити",
        "Show" => "Показати",
        "Hide" => "Сховати",
        "Active" => "Активно",
        "Idle" => "Бездіяльний",
        "Online" => "В мережі",
        "Blocked" => "Заблоковано",
        "On" => "Увімкнено",
        "Off" => "Вимкнено",
        "Status" => "Стан",
        "Profile" => "Профіль",
        "Cookies" => "Кукі",
        "Sign out" => "Вийти",
        "Signed in" => "Увійшли",
        "Upload your avatar" => "Завантажити аватар",
        "Avatar" => "Аватар",
        "Choose image…" => "Вибрати зображення…",
        "Choose folder…" => "Вибрати теку…",
        // --- settings: general / launch ---
        "Browser start pages" => "Стартові сторінки браузера",
        "Built-in home page" => "Вбудована домашня сторінка",
        "Active start page (manual)" => "Активна стартова сторінка (вручну)",
        "Add page" => "Додати сторінку",
        "Custom start page, e.g. my.site or https://example.com/" => "Власна стартова сторінка, напр. my.site або https://example.com/",
        "Previous session" => "Попередня сесія",
        "Reopen the previous session's windows and tabs at start" => "Відкривати вікна та вкладки попередньої сесії при старті",
        "Start with Windows" => "Запускати з Windows",
        "Open Void Browser automatically at Windows sign-in" => "Відкривати Void Browser автоматично при вході у Windows",
        "Default browser" => "Браузер за замовчуванням",
        "Periodically verify Void is the system default browser" => "Періодично перевіряти, чи Void є браузером за замовчуванням",
        "Open Windows default-apps settings now" => "Відкрити налаштування програм за замовчуванням Windows",
        "Show the reminder prompt at launch when it is not" => "Показувати нагадування при запуску, якщо це не так",
        "Display language" => "Мова інтерфейсу",
        "Settings & home language" => "Мова налаштувань і домашньої сторінки",
        "English" => "English",
        "Українська" => "Українська",
        // --- settings: appearance ---
        "Theme" => "Тема",
        "Theme mode" => "Режим теми",
        "Follow Windows" => "За Windows",
        "Always light" => "Завжди світла",
        "Always dark" => "Завжди темна",
        "Theme presets" => "Пресети тем",
        "Theme gallery & presets" => "Галерея тем і пресети",
        "Show theme presets" => "Показувати пресети тем",
        "Custom color" => "Власний колір",
        "Background color" => "Колір тла",
        "Top bar color" => "Колір верхньої панелі",
        "Top bar opacity %" => "Прозорість верхньої панелі %",
        "Background gradient" => "Градієнт тла",
        "Standard spacing" => "Стандартні відступи",
        "Compact spacing" => "Компактні відступи",
        "Roomy touch spacing" => "Просторі дотикові відступи",
        "Match window" => "За вікном",
        "Preset" => "Пресет",
        "Shared fallback backdrop" => "Спільне запасне тло",
        "(none)" => "(немає)",
        "(none — uses shared fallback)" => "(немає — спільне запасне)",
        "Arctic Light" => "Арктичне світло",
        "Midnight" => "Північ",
        "Midnight Plasma" => "Midnight Plasma",
        "Aurora" => "Аврора",
        "Aurora Borealis" => "Північне сяйво",
        "Sunset" => "Захід сонця",
        "Sunset Vibes" => "Sunset Vibes",
        "Forest" => "Ліс",
        "Ocean" => "Океан",
        "Dawn" => "Світанок",
        "Amber" => "Бурштин",
        "Crimson" => "Малиновий",
        "Purple" => "Фіолетовий",
        "Blue" => "Синій",
        "Green" => "Зелений",
        "Teal" => "Бірюзовий",
        "Cyan" => "Блакитний",
        "Lime" => "Лаймовий",
        "Orange" => "Помаранчевий",
        "Red" => "Червоний",
        "Pink" => "Рожевий",
        "Rose" => "Рожевий",
        "Indigo" => "Індиго",
        // --- settings: interface / home ---
        "Tabs position" => "Положення вкладок",
        "Top (horizontal)" => "Зверху (горизонтально)",
        "Left (vertical)" => "Зліва (вертикально)",
        "Compact tabs" => "Компактні вкладки",
        "Animations" => "Анімації",
        "KDE Plasma base" => "База KDE Plasma",
        "Sidebar width px" => "Ширина бічної панелі (px)",
        "History on this device only." => "Історія лише на цьому пристрої.",
        "History in your profile" => "Історія у вашому профілі",
        "Show the Void mark at the top" => "Показувати логотип Void угорі",
        "Show the big search box in the middle" => "Показувати велике поле пошуку посередині",
        "Show shortcut tiles (your most visited places)" => "Показувати плитки швидких переходів (найвідвідуваніші місця)",
        "Shortcut tile rows" => "Рядки плиток швидких переходів",
        "1 row" => "1 рядок",
        "2 rows" => "2 рядки",
        "3 rows" => "3 рядки",
        "4 rows" => "4 рядки",
        "Show home widgets" => "Показувати віджети домашньої сторінки",
        "Clock widget" => "Віджет годинника",
        "Timer widget" => "Віджет таймера",
        "Lists widget (your own lines, saved here)" => "Віджет списків (ваші рядки, збережено тут)",
        "Mini crossword widget" => "Міні-кросворд",
        "Picture-of-the-day widget" => "Віджет «Картина дня»",
        "Weather widget (opens a search — no weather service built in)" => "Віджет погоди (відкриває пошук — службу погоди не вбудовано)",
        "Quick shortcuts" => "Швидкі переходи",
        "Shortcuts list" => "Список швидких переходів",
        "Show recent activity cards" => "Показувати картки недавньої активності",
        "Visited pages card" => "Картка відвіданих сторінок",
        "Bookmarked pages card" => "Картка збережених сторінок",
        "Latest downloads card" => "Картка останніх завантажень",
        "Items per recent-activity card" => "Елементів у картці недавньої активності",
        "Show suggestions while typing an address or search" => "Показувати підказки під час введення адреси чи пошуку",
        "Allow suggestions in incognito tabs (cookies off)" => "Дозволяти підказки в приватних вкладках (кукі вимкнено)",
        "Place web suggestions above visited matches" => "Показувати веб-підказки перед відвіданими",
        "Include trending searches (background fetch, heavier — off by default)" => "Включати популярні запити (фонове отримання, важче — вимкнено за замовчуванням)",
        "Skip the results list when Tab moves focus away" => "Пропускати список результатів при Tab",
        "Visited history matches" => "Відвідані збіги в історії",
        "Bookmarked matches" => "Збіги в закладках",
        "Already-open tabs" => "Вже відкриті вкладки",
        "Built-in quick actions (settings, history, cookies)" => "Вбудовані швидкі дії (налаштування, історія, кукі)",
        "Your recent searches" => "Ваші недавні запити",
        "Offer to search with another engine" => "Пропонувати пошук іншою системою",
        "Show provider email in profile" => "Показувати email провайдера у профілі",
        "Reset all settings" => "Скинути всі налаштування",
        "Restore every setting to its factory state" => "Повернути кожне налаштування до заводських значень",
        "Confirm (reload required)" => "Підтвердити (потрібне перезавантаження)",
        "Tick Confirm above to arm it." => "Встановіть «Підтвердити» вище, щоб активувати.",
        // --- settings: performance / profile / downloads ---
        "Keep-alive pages" => "Сторінки в пам’яті",
        "Keep-alive count" => "Кількість сторінок у пам’яті",
        "Sleep background tabs" => "Присипляти фонові вкладки",
        "Unload background pages (tabs stay, reload on open)" => "Вивантажувати фонові сторінки (вкладки лишаються, перезавантаження при відкритті)",
        "RAM for tabs (MB, 0 = off)" => "RAM для вкладок (МБ, 0 = вимкнено)",
        "512 MB" => "512 МБ",
        "1 GB" => "1 ГБ",
        "2 GB" => "2 ГБ",
        "4 GB" => "4 ГБ",
        "8 GB" => "8 ГБ",
        "Allow sites to save cookies & site data" => "Дозволяти сайтам зберігати кукі та дані",
        "Allow JavaScript in pages (off: most sites will look broken)" => "Дозволяти JavaScript на сторінках (вимкнено: більшість сайтів виглядатиме зламаною)",
        "Cookies & JavaScript" => "Кукі та JavaScript",
        "Privacy & security" => "Приватність і безпека",
        "Password manager" => "Менеджер паролів",
        "Download behaviour" => "Поведінка завантажень",
        "Ask where to save each file before downloading" => "Питати, куди зберегти файл перед завантаженням",
        "Use system Downloads" => "Використовувати системну теку «Завантаження»",
        "Remove downloads from incognito tabs when the tab closes" => "Видаляти завантаження з приватних вкладок при закритті вкладки",
        "Files downloaded on this device" => "Файли, завантажені на цьому пристрої",
        "Open folder" => "Відкрити теку",
        "Show in folder" => "Показати в теці",
        "No downloads yet. Files you download will appear here." => "Ще немає завантажень. Завантажені файли з’являться тут.",
        "Clear history" => "Очистити історію",
        "Filter cookies…" => "Фільтр кукі…",
        "No cookies match" => "Немає збігів серед кукі",
        // --- settings: accessibility / experimental ---
        "Font scale" => "Масштаб шрифту",
        "Font scale (%, type a number)" => "Масштаб шрифту (%, введіть число)",
        "12 px — small" => "12 px — малий",
        "14 px" => "14 px",
        "16 px — standard" => "16 px — стандартний",
        "18 px" => "18 px",
        "20 px — large" => "20 px — великий",
        "24 px" => "24 px",
        "28 px" => "28 px",
        "32 px — very large" => "32 px — дуже великий",
        "Fonts" => "Шрифти",
        "Page font family" => "Сім’я шрифтів сторінок",
        "Page font size" => "Розмір шрифту сторінок",
        "Enlarge text only (not images/layout)" => "Збільшувати лише текст (не зображення/розкладку)",
        "Default page zoom" => "Типовий масштаб сторінок",
        "Website colours" => "Кольори сайтів",
        "Override site colours" => "Перевизначати кольори сайтів",
        "Site decides" => "Вирішує сайт",
        "Use my palette" => "Моя палітра",
        "Leave untouched" => "Не чіпати",
        "Page background" => "Тло сторінок",
        "Page text" => "Текст сторінок",
        "Link colour" => "Колір посилань",
        "Motion & links" => "Рух і посилання",
        "Always underline links" => "Завжди підкреслювати посилання",
        "Smooth scrolling" => "Плавне прокручування",
        "Keyboard & scrolling" => "Клавіатура та прокручування",
        "Let media keys control playback in pages" => "Дозволити медіаклавішам керувати відтворенням",
        "Middle-click autoscrolling on long pages" => "Автопрокручування середньою кнопкою на довгих сторінках",
        "Show the on-screen (touch) keyboard when a text field is focused" => "Показувати екранну клавіатуру при фокусі у полі введення",
        "Keep address results visible while composing text with an input method (IME)" => "Тримати результати адреси видимими під час введення IME",
        "Remapping these keys is not available yet; the list above is the current built-in set." => "Переналаштування цих клавіш ще недоступне; вище — поточний вбудований набір.",
        "AI features" => "Функції ШІ",
        "Block every AI enhancement in Void" => "Блокувати всі ШІ-покращення у Void",
        "Tab notes" => "Нотатки вкладок",
        "Keep a small note per page address" => "Зберігати невелику нотатку для кожної адреси",
        "No notes yet." => "Ще немає нотаток.",
        "Your note (up to 500 characters)" => "Ваша нотатка (до 500 символів)",
        "Page address, e.g. https://example.com/" => "Адреса сторінки, напр. https://example.com/",
        "Save note" => "Зберегти нотатку",
        "Hide this group" => "Сховати цю групу",
        "Show this group" => "Показати цю групу",
        // --- accounts / discord / history / cookies ---
        "Accounts manager" => "Менеджер облікових записів",
        "Active account" => "Активний обліковий запис",
        "Switch" => "Перемкнути",
        "Make this the active account (profile shows it)" => "Зробити цей обліковий запис активним (показується у профілі)",
        "Provider profile" => "Профіль провайдера",
        "Fetch this account's profile (name, email, avatar) from the provider and link it" => "Отримати профіль цього запису (ім’я, email, аватар) від провайдера та прив’язати",
        "Profile avatar" => "Аватар профілю",
        "Shown instead of the letter in the account menu and nav bar. Empty = letter avatar. Per-account avatars take priority." => "Показується замість літери в меню запису та панелі навігації. Порожньо = аватар-літера. Аватари окремих записів мають пріоритет.",
        "Discord name" => "Ім’я Discord",
        "Discord user" => "Користувач Discord",
        "Activity (e.g. Browsing in Void Browser)" => "Активність (напр. Перегляд у Void Browser)",
        "Open Discord" => "Відкрити Discord",
        "Open Discord in a tab" => "Відкрити Discord у вкладці",
        "No history yet." => "Ще немає історії.",
        "Recent pages" => "Недавні сторінки",
        "Recent pages shown (profile/accounts)" => "Недавні сторінки у профілі/записах",
        "How many of your most recently visited pages the profile/account previews list. Default 10. Disclaimer: a bigger number draws a longer list — more memory and slower rendering of those previews on very large histories (the stored history itself is capped at 500 entries, so 500 is the real ceiling)." => "Скільки останніх відвіданих сторінок показують прев’ю профілю/запису. Типово 10. Зауважте: більше число — довший список, більше пам’яті та повільніше відмальовування прев’ю на дуже великих історіях (сама історія обмежена 500 записами, тож 500 — реальна стеля).",
        "No cookies seen yet — open any website first, then they show up here and on the cookies page." => "Ще не видно кукі — спершу відкрийте будь-який сайт, тоді вони з’являться тут і на сторінці кукі.",
        "No website is open right now, so there is no page to read cookies through. Open any website (e.g. your start page), then come back to this tab." => "Зараз не відкрито жодного сайту, тож немає сторінки для читання кукі. Відкрийте будь-який сайт (напр. стартову сторінку) і поверніться сюди.",
        "Loaded now" => "Завантажено зараз",
        "Coming soon — saved logins will live here. Nothing is stored yet, so there are no passwords to show." => "Незабаром — збережені входи житимуть тут. Поки що нічого не зберігається, тож паролів немає.",
        "This build" => "Ця збірка",
        "Also from the makers" => "Також від творців",
        "Open the Void Launcher page" => "Відкрити сторінку Void Launcher",
        "Heads up: the account hub is still rough and buggy — please hold off using it for now while it gets reworked." => "Увага: центр облікових записів ще сирий і з помилками — поки що краще ним не користуватися, доки його переробляють.",
        "Accounts are managed through the official provider windows only. Sign in with a provider below — its window opens, and after Done the account appears here." => "Облікові записи керуються лише через офіційні вікна провайдерів. Увійдіть провайдером нижче — відкриється його вікно, а після завершення запис з’явиться тут.",
        "No accounts yet — sign in with a provider above." => "Ще немає облікових записів — увійдіть провайдером вище.",
        "When you sign in with a provider account (official sign-in window), the profile shows that account's provider and email." => "Коли ви входите через запис провайдера (офіційне вікно входу), профіль показує провайдера та email цього запису.",
        "Account button" => "Кнопка облікового запису",
        "Account avatar button" => "Кнопка аватара облікового запису",
        "Open Accessibility" => "Відкрити доступність",
        "Open Accounts" => "Відкрити облікові записи",
        "Open cookies page" => "Відкрити сторінку кукі",
        "Open General start page" => "Відкрити стартову сторінку (Загальне)",
        "Open Interface fonts" => "Відкрити шрифти інтерфейсу",
        // --- settings: long descriptions ---
        "Opens at browser start and in new tabs. Pick a preset or build your own list like a constructor — click a page in the list to make it the active start page." => "Відкривається при старті браузера та в нових вкладках. Виберіть пресет або зберіть власний список як конструктор — натисніть сторінку в списку, щоб зробити її активною стартовою.",
        "Off = every fresh launch opens just your start page. “Reload browser” (top of Settings) always restores the current window either way — it restarts with an explicit restore flag." => "Вимкнено = кожен новий старт відкриває лише вашу стартову сторінку. «Перезавантажити браузер» (угорі налаштувань) завжди відновлює поточне вікно — він перезапускається з явним прапором відновлення.",
        "Compact tabs shrink the whole chrome: window bar, tab strip and navigation bar." => "Компактні вкладки зменшують весь інтерфейс: панель вікна, стрічку вкладок і панель навігації.",
        "Compact spacing shrinks the whole top chrome exactly like the manual Compact tabs toggle (Interface) — either one turns it on. Touch spacing enlarges tap targets. “Match window” currently follows the manual toggle; automatic shrinking by window width is not applied, to avoid surprise layout jumps." => "Компактні відступи зменшують верхній інтерфейс точно як ручний перемикач «Компактні вкладки» (Інтерфейс) — будь-який із них вмикає це. Дотичні відступи збільшують цілі дотику. «За вікном» наразі повторює ручний перемикач; автоматичне зменшення за шириною вікна не застосовується, щоб уникнути несподіваних стрибків розкладки.",
        "Per-search-engine backdrops for the built-in home page (General → pick “Built-in home page” as start page). The picture for the currently selected search engine wins; the shared fallback below is used when an engine has none. Client-side only: the file is read once when you pick it (max 3 MB, stored in your profile settings) and decoded by the browser only while the home page is open — no network, no polling, no effect on other pages." => "Тла для кожної пошукової системи для вбудованої домашньої сторінки (Загальне → оберіть «Вбудовану домашню сторінку» стартовою). Картинка для поточно вибраної системи має пріоритет; якщо її немає — спільне запасне нижче. Лише локально: файл читається один раз при виборі (макс. 3 МБ, зберігається в налаштуваннях профілю) і розкодовується браузером лише поки відкрита домашня сторінка — без мережі, без опитувань, без впливу на інші сторінки.",
        "What the built-in home page (about:home — pick “Built-in home page” above as your start page) shows. Backdrop pictures per search engine live in Appearance → Home backdrops." => "Що показує вбудована домашня сторінка (about:home — оберіть «Вбудовану домашню сторінку» вище стартовою). Картинки тла для систем — у Вигляд → Тла домашньої сторінки.",
        "Everything here is local: shortcuts and visited cards come from this device's history, lists are stored in your settings, and the clock/timer only tick while the home page itself is open." => "Усе тут локальне: переходи та картки відвіданих беруться з історії цього пристрою, списки зберігаються у ваших налаштуваннях, а годинник/таймер ідуть лише поки відкрита сама домашня сторінка.",
        "Recently used pages stay loaded, so switching back is instant. Beyond this limit, background tabs go to sleep: the tab stays (title + address), but nothing renders and it costs no RAM — it reloads from cache the moment you open it. The visible tab never sleeps." => "Нещодавно використані сторінки лишаються завантаженими, тож перемикання назад миттєве. За цією межею фонові вкладки присипляються: вкладка лишається (назва + адреса), але нічого не рендериться і не коштує RAM — вона перезавантажується з кешу, щойно ви її відкриєте. Видима вкладка ніколи не присипляється.",
        "These toggles apply to pages created after the change; already-open pages keep their current mode (switching a tab away and back recreates it). With cookies off, new pages run incognito — cookies and site storage are discarded instead of saved." => "Ці перемикачі застосовуються до сторінок, створених після зміни; уже відкриті сторінки лишають поточний режим (перемикання вкладки туди-назад створює її заново). З вимкненими кукі нові сторінки працюють приватно — кукі та сховище сайтів відкидаються замість збереження.",
        "Cookies saved by the websites you opened, in this browser profile. They refresh automatically while a page is open; Refresh re-reads the store now. To stop sites storing new ones, turn off Settings → Profile & security → Cookies." => "Кукі, збережені сайтами, які ви відкривали, у цьому профілі браузера. Вони оновлюються автоматично, поки відкрита сторінка; «Оновити» перечитує сховище зараз. Щоб заборонити сайтам зберігати нові, вимкніть Налаштування → Профіль і безпека → Кукі.",
        "Turning animations off removes transition/paint work in the chrome. New pages also reuse the browser HTTP cache, so repeat visits load from disk instead of the network." => "Вимкнення анімацій прибирає роботу переходів/фарбування в інтерфейсі. Нові сторінки також перевикористовують HTTP-кеш браузера, тож повторні візити вантажаться з диска замість мережі.",
        "Advanced: family + size are injected as one small stylesheet per page (only when changed from site defaults), so untouched browsing pays nothing." => "Розширено: сім’я + розмір вставляються одним невеликим стилем на сторінку (лише коли змінено порівняно з сайтом), тож звичайний перегляд нічого не коштує.",
        "Applies to web pages: full zoom goes through the page engine; text-only uses the text-size adjustment instead. Changes apply to the open page right away and to every page opened later. At 100% with everything else default there is no added cost." => "Застосовується до вебсторінок: повний масштаб іде через движок сторінки; лише текст використовує налаштування розміру тексту. Зміни застосовуються до відкритої сторінки одразу та до кожної відкритої пізніше. За 100% і решти типового нічого додаткового не коштує.",
        "Manage colours above: pick a background, text and link colour once; every web page then renders with that palette. “Leave untouched” never recolours anything (same as site decides, kept for clarity)." => "Керуйте кольорами вище: оберіть колір тла, тексту та посилань один раз; кожна вебсторінка тоді рендериться з цією палітрою. «Не чіпати» ніколи нічого не перефарбовує (те саме, що «вирішує сайт», лишено для ясності).",
        // --- settings: remaining paragraphs ---
        "Underline and motion choices apply to Void's own pages immediately and to web pages through the same tiny override stylesheet (turning smooth scrolling OFF injects scroll-behavior:auto; ON leaves sites to their own behaviour)." => "Вибір підкреслення та руху застосовується до власних сторінок Void одразу, а до вебсторінок — через той самий крихітний перевизначальний стиль (вимкнене плавне прокручування вставляє scroll-behavior:auto; увімкнене лишає сайтам їхню поведінку).",
        "Middle-click autoscroll itself is performed by the page engine where the site/platform supports it — this preference records your intent and changes no background behaviour either way." => "Автопрокручування середньою кнопкою виконує движок сторінки там, де це підтримують сайт/платформа, — це налаштування фіксує ваш намір і жодним чином не змінює фонової поведінки.",
        "Windows owns the touch keyboard itself — this preference is remembered here, but whether it actually appears is decided by the system touch-keyboard setting." => "Екранна клавіатура належить самій Windows — це налаштування тут запам’ятовується, але чи з’явиться вона насправді, вирішує системне налаштування сенсорної клавіатури.",
        "For keyboards that compose complex symbols (East Asian / Indic input methods): some IMEs draw their own floating panel over the results, which this cannot override. The preference is remembered here; where the platform reports composition state, the list stays open instead of collapsing." => "Для клавіатур, що складають складні символи (східноазійські / індійські методи введення): деякі IME малюють власну плавальну панель поверх результатів, і це не можна перевизначити. Налаштування запам’ятовується тут; там, де платформа повідомляє стан складання, список лишається відкритим замість згортання.",
        "Queries you submit from the address bar are remembered on this device (newest 20) for the recent-searches row. Trending entries, when enabled, are fetched from your search engine's own suggestion endpoint in the background while you type — nothing is fetched while the dropdown is closed." => "Запити, надіслані з адресного рядка, запам’ятовуються на цьому пристрої (останні 20) для рядка недавніх пошуків. Популярні записи, коли ввімкнено, отримуються з власного кінцевого пункту підказок вашої пошукової системи у фоні, поки ви друкуєте, — нічого не отримується, поки список закритий.",
        "Which kinds of results may appear in the dropdown:" => "Які види результатів можуть з’являтися у списку:",
        "Address bar results & shortcuts (General)" => "Результати адресного рядка та переходи (Загальне)",
        "Enter in the address bar — go to the address / run the search" => "Enter в адресному рядку — перейти за адресою / виконати пошук",
        "Esc in the address bar — close the results list" => "Esc в адресному рядку — закрити список результатів",
        "Tab in the address bar — optionally skip the results list (General → Address results)" => "Tab в адресному рядку — за бажання пропустити список результатів (Загальне → Результати адреси)",
        "Ask-before-saving applies to pages created after the change (each download then opens a save picker prefilled with the usual target name). Private downloads are files started from incognito tabs; normal downloads are never removed by this switch." => "«Питати перед збереженням» застосовується до сторінок, створених після зміни (кожне завантаження тоді відкриває вибір місця зі звичайним ім’ям файлу). Приватні завантаження — файли з приватних вкладок; звичайні завантаження цей перемикач ніколи не видаляє.",
        "When blocked, no AI surface or pop-up appears anywhere. Below each feature can instead be left reachable, switched on by you, or blocked on its own. Honest note: this build ships no AI features at all and downloads no models — these switches only record your preference for whenever such a feature lands, and they cost nothing at run time." => "Коли заблоковано, жодна поверхня чи сплив ШІ ніде не з’являється. Нижче кожну функцію натомість можна лишити доступною, вмикати вручну або блокувати окремо. Чесна нотатка: у цій збірці взагалі немає функцій ШІ та нічого не завантажує моделей — ці перемикачі лише фіксують вашу перевагу на випадок появи такої функції і нічого не коштують під час виконання.",
        "Experimental and local only: notes are stored on this device keyed by page address — nothing is uploaded, and nothing runs in the background. Add or replace a note below, then it stays attached to that address in this list." => "Експериментально та лише локально: нотатки зберігаються на цьому пристрої за адресою сторінки — нічого не надсилається і нічого не працює у фоні. Додайте або замініть нотатку нижче, і вона лишиться прив’язаною до цієї адреси в списку.",
        "The prompt at launch has its own “don't remind me again” checkbox — ticking it turns the periodic check off for good. Registering Void inside Windows' default-apps list is done by Windows itself on that settings page." => "Запит при запуску має власний прапорець «більше не нагадувати» — його ввімкнення назавжди вимикає періодичну перевірку. Реєстрацію Void у списку програм за замовчуванням Windows виконує сама Windows на тій сторінці налаштувань.",
        "Writes/removes this app's entry in the current user's Windows start-up list (HKCU Run key) pointing at the running executable. Nothing is scheduled in the background." => "Записує/видаляє запис цієї програми у списку автозапуску Windows поточного користувача (ключ Run у HKCU), що вказує на виконуваний файл. Нічого не планується у фоні.",
        "Note: this is the in-browser Discord presence (chip + card). Publishing Rich Presence into the Discord desktop app itself needs a Discord developer application ID, which is not wired up yet." => "Примітка: це присутність Discord усередині браузера (чіп + картка). Публікація Rich Presence у сам застосунок Discord потребує ID застосунку розробника Discord, який ще не підключено.",
        "Your Discord identity as shown in Void Browser — the chip in the navigation bar and the profile card below. Press Reload browser (top) after changing it to apply everywhere." => "Ваша ідентичність Discord, як показано у Void Browser, — чіп у панелі навігації та картка профілю нижче. Натисніть «Перезавантажити браузер» (угорі) після зміни, щоб застосувати всюди.",
        "The top bar color paints the window/tab/navigation strip. A background color or gradient replaces the app background behind the page area (background images were removed)." => "Колір верхньої панелі фарбує смугу вікна/вкладок/навігації. Колір тла або градієнт замінює тло застосунку за областю сторінки (зображення тла прибрано).",
        "A valid custom #RRGGBB color overrides the preset; the second accent color is derived from it automatically." => "Дійсний власний колір #RRGGBB перевизначає пресет; другий акцентний колір виводиться з нього автоматично.",
        "Vertical tabs live in a left sidebar that scrolls on its own; drag a tab down to reorder, drag right out of the sidebar to tear it into a window." => "Вертикальні вкладки живуть у лівій бічній панелі, що прокручується сама; тягніть вкладку вниз, щоб перевпорядкувати, тягніть праворуч з панелі, щоб відірвати її у вікно.",
        "Reload browser to apply" => "Перезавантажте браузер, щоб застосувати",
        "On — press Reload browser to apply." => "Увімкнено — натисніть «Перезавантажити браузер», щоб застосувати.",
        "Off — the Settings gear stays." => "Вимкнено — шестерня налаштувань лишається.",
        "Experimental: show your account avatar instead of the Settings gear. Reload required." => "Експериментально: показувати аватар облікового запису замість шестерні налаштувань. Потрібне перезавантаження.",
        "Not checked yet this launch — the check runs once, shortly after start." => "Ще не перевірено в цьому запуску — перевірка виконується один раз невдовзі після старту.",
        "Applies to the Settings navigation, section titles and the built-in home page. Web-page content and a few deep labels remain English for now — full translation is still in progress." => "Стосується всього інтерфейсу Void: панелі навігації, меню вкладок, налаштувань, історії, кукі, панелей завантажень/облікового запису та вбудованої домашньої сторінки. Вміст вебсайтів не перекладається — сайти показуються як є.",
        "Site appearance follows the mode above" => "Вигляд сайтів відповідає режиму вище",
        "Zoom & text size" => "Масштаб і розмір тексту",
        "Zoom, fonts & page colours" => "Масштаб, шрифти та кольори сторінок",
        "Start page & built-in home" => "Стартова сторінка та домашня",
        "Compact & animation" => "Компактність та анімація",
        "Site default" => "Типово для сайту",
        "Switched on" => "Увімкнено",
        "No account signed in" => "Не увійшли в обліковий запис",
        "Downloading…" => "Завантаження…",
        "Done" => "Готово",
        "Failed" => "Не вдалося",
        "Deleted" => "Видалено",
        "Unknown" => "Невідомо",
        "Make Void your default browser?" => "Зробити Void браузером за замовчуванням?",
        "Right now another app opens web links. Pick Void Browser as the default in Windows settings — it only takes a moment." => "Зараз вебпосилання відкриває інший застосунок. Оберіть Void Browser за замовчуванням у налаштуваннях Windows — це займе лише мить.",
        "Open Windows settings" => "Відкрити налаштування Windows",
        "Don't remind me again" => "Більше не нагадувати",
        "Later" => "Пізніше",
        "Search" => "Пошук",
        "Focus" => "Фокус",
        "Break" => "Перерва",
        "Suggested" => "Підказки",
        "Weather widget" => "Віджет погоди",
        _ => en,
    }
}

/// Backdrop for the built-in home page: per-engine image for the
/// current search engine wins, global home image is the fallback.
fn effective_home_wallpaper(st: &BrowserSettings) -> String {
    if let Some(w) = st.engine_wallpapers.get(st.search_engine.key()) {
        if !w.is_empty() {
            return w.clone();
        }
    }
    st.home_wallpaper.clone()
}

/// Wallpaper picker (same client-only data-URL approach as avatars,
/// capped at 3 MB so the settings file stays light).
fn pick_wallpaper_data_url() -> Option<String> {
    let path = rfd::FileDialog::new()
        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
        .set_title("Choose a backdrop image")
        .pick_file()?;
    let bytes = std::fs::read(&path).ok()?;
    if bytes.is_empty() || bytes.len() > 3 * 1024 * 1024 {
        return None;
    }
    let mime = match path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "image/png",
    };
    Some(format!("data:{mime};base64,{}", b64_encode(&bytes)))
}

/// Windows start-up entry (HKCU Run key) via one-off `reg.exe` calls.
fn set_autostart(enabled: bool) -> bool {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let out = if enabled {
            hidden_command("reg.exe")
                .args(["add", run_key, "/v", "VoidBrowser", "/t", "REG_SZ", "/d", &format!("\"{exe}\""), "/f"])
                .output()
        } else {
            hidden_command("reg.exe")
                .args(["delete", run_key, "/v", "VoidBrowser", "/f"])
                .output()
        };
        matches!(out, Ok(o) if o.status.success())
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        false
    }
}

/// Is Void the current http(s) default? Reads the UserChoice ProgId.
fn void_is_default_browser() -> Option<bool> {
    #[cfg(windows)]
    {
        // Direct registry read instead of two `reg.exe` spawns on the
        // UI thread at startup (see reg_read above).
        for proto in ["http", "https"] {
            let key = format!(
                r"Software\Microsoft\Windows\CurrentVersion\UrlAssociations\{proto}\UserChoice"
            );
            let Some(progid) = reg_read_string(&key, "ProgId") else {
                continue;
            };
            if progid.to_lowercase().contains("voidbrowser") {
                return Some(true);
            }
            return Some(false);
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn open_default_apps_settings() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg("ms-settings:defaultapps")
            .spawn();
    }
}

/// CSS injected into web pages for the Accessibility overrides.
/// Empty at defaults, so untouched pages pay zero cost.
fn page_a11y_css(st: &BrowserSettings) -> String {
    let mut css = String::new();
    if !st.page_font_family.is_empty() || st.page_font_size > 0 {
        let fam = if st.page_font_family.is_empty() {
            "inherit".to_string()
        } else {
            st.page_font_family.clone()
        };
        let size = if st.page_font_size > 0 {
            format!("{}px", st.page_font_size.clamp(9, 32))
        } else {
            "inherit".to_string()
        };
        css.push_str(&format!(
            "body, p, li, td, th, span, div, a, h1, h2, h3, h4, h5, h6, button, input, select, textarea {{ font-family: {fam} !important; font-size: {size} !important; }}"
        ));
    }
    if st.page_zoom_text_only && st.page_zoom_pct != 100 {
        css.push_str(&format!(
            "html {{ -webkit-text-size-adjust: {}% !important; text-size-adjust: {}% !important; }}",
            st.page_zoom_pct.clamp(50, 200),
            st.page_zoom_pct.clamp(50, 200)
        ));
    }
    if st.contrast_mode == "custom" {
        if is_valid_hex_color(&st.page_color_bg) {
            css.push_str(&format!(
                "html, body {{ background: {} !important; color: {} !important; }}",
                st.page_color_bg,
                if is_valid_hex_color(&st.page_color_text) { st.page_color_text.as_str() } else { "inherit" }
            ));
        }
        if is_valid_hex_color(&st.page_color_text) {
            css.push_str(&format!("p, li, span, div, td, th, h1, h2, h3, h4, h5, h6 {{ color: {} !important; }}", st.page_color_text));
        }
        if is_valid_hex_color(&st.page_color_link) {
            css.push_str(&format!("a {{ color: {} !important; }}", st.page_color_link));
        }
    }
    if st.underline_links {
        css.push_str("a { text-decoration: underline !important; }");
    }
    if !st.smooth_scrolling {
        css.push_str("html { scroll-behavior: auto !important; }");
    }
    css
}

/// Script that (re)installs the a11y style tag; empty css removes it.
fn page_a11y_script(css: &str) -> String {
    let lit = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "(function(){{var id='void-a11y-style';var el=document.getElementById(id);var css={lit};if(!css){{if(el)el.remove();return;}}if(!el){{el=document.createElement('style');el.id=id;document.documentElement.appendChild(el);}}if(el.textContent!==css)el.textContent=css;}})();"
    )
}

/// Trending fetch results delivered by background curl threads:
/// (query, suggestions). Drained by the poll loop (cheap, main-side).
static TRENDING_RESULTS: std::sync::Mutex<Vec<(String, Vec<String>)>> =
    std::sync::Mutex::new(Vec::new());

/// Trending suggestions from the engine's own suggest endpoint.
/// Background, opt-in only (curl, 3s cap); [] on any failure.
fn fetch_trending_suggestions(query: &str, engine: &SearchEngine) -> Vec<String> {
    use crate::url::form_encode_pub;
    let q = form_encode_pub(query);
    let url = match engine {
        SearchEngine::Bing => {
            format!("https://api.bing.microsoft.com/qsonhs.aspx?q={q}&type=cb")
        }
        SearchEngine::DuckDuckGo => {
            format!("https://duckduckgo.com/ac/?q={q}&type=list")
        }
        _ => format!("https://suggestqueries.google.com/complete/search?client=firefox&q={q}"),
    };
    let Ok(out) = hidden_command("curl.exe")
        .args(["-s", "-m", "3", &url])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let mut items: Vec<String> = Vec::new();
    // Google/DDG: ["q", ["a", "b"]]; Bing: {"AS":{"Results":[{"Suggests":[...]}]}}
    fn collect(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Array(arr) => {
                for x in arr {
                    match x {
                        serde_json::Value::String(s) => out.push(s.clone()),
                        other => collect(other, out),
                    }
                }
            }
            serde_json::Value::Object(map) => {
                for (k, sub) in map {
                    if k.eq_ignore_ascii_case("suggests") || k.eq_ignore_ascii_case("results") {
                        collect(sub, out);
                    }
                }
            }
            _ => {}
        }
    }
    collect(&val, &mut items);
    items.retain(|s| !s.is_empty() && s.len() <= 120);
    items.dedup();
    items.truncate(6);
    items
}

/// Background results for the one-shot home fetches (Wikimedia picture
/// of the day + Open-Meteo weather). Delivered as (kind, payload).
static HOME_FETCH_RESULTS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());
static HOME_FETCH_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Wikimedia Commons picture of the day: fetch the Commons POTD page
/// once and pull the first upload.wikimedia.org image URL out of it.
/// Background curl, 5s cap; empty on any failure (gradient fallback).
fn fetch_wikimedia_potd() -> String {
    // Today's template transcludes the featured picture; its first
    // <img> URL is the picture of the day (thumb.wikimedia.org).
    let now = time::OffsetDateTime::now_local()
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let date = format!("{:04}-{:02}-{:02}", now.year(), u8::from(now.month()), now.day());
    let url = format!("https://commons.wikimedia.org/wiki/Template:Potd/{date}");
    let Ok(out) = hidden_command("curl.exe")
        .args(["-sL", "-m", "5", &url])
        .output()
    else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    for marker in ["https://thumb.wikimedia.org/", "https://upload.wikimedia.org/"] {
        if let Some(pos) = text.find(marker) {
            let rest = &text[pos..];
            let end = rest
                .find(|c: char| c == '"' || c == '\'' || c == '<' || c == ' ' || c == ')')
                .unwrap_or(rest.len());
            let mut u = rest[..end].replace("&amp;", "&");
            if let Some(q) = u.find('?') {
                u.truncate(q);
            }
            if u.len() > 40 {
                return u;
            }
        }
    }
    String::new()
}

/// Weather for Stryi from Open-Meteo (free, no key): returns
/// "temp,hi,lo,code" rounded to integers; empty on any failure.
fn fetch_weather_stryi() -> String {
    let url = "https://api.open-meteo.com/v1/forecast?latitude=49.255&longitude=23.851&current=temperature_2m,weather_code&daily=temperature_2m_max,temperature_2m_min&timezone=auto";
    let Ok(out) = hidden_command("curl.exe")
        .args(["-s", "-m", "5", url])
        .output()
    else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return String::new();
    };
    let cur = val.get("current");
    let temp = cur.and_then(|c| c.get("temperature_2m")).and_then(|v| v.as_f64());
    let code = cur.and_then(|c| c.get("weather_code")).and_then(|v| v.as_u64());
    let hi = val
        .get("daily")
        .and_then(|d| d.get("temperature_2m_max"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_f64());
    let lo = val
        .get("daily")
        .and_then(|d| d.get("temperature_2m_min"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_f64());
    match (temp, hi, lo, code) {
        (Some(t), Some(h), Some(l), Some(c)) => {
            format!("{},{},{},{}", t.round() as i32, h.round() as i32, l.round() as i32, c)
        }
        _ => String::new(),
    }
}

/// The app icon (assets/icon.png) embedded as a data URI. `asset!()` paths
/// are not served by a plain `cargo build` exe (only via the Dioxus CLI
/// bundler), which showed a broken-image placeholder — embedding the
/// bytes makes the icon work everywhere with zero external files.
fn app_icon_data_uri() -> &'static str {
    static URI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    URI.get_or_init(|| {
        format!(
            "data:image/png;base64,{}",
            b64_encode(include_bytes!("../assets/icon.png"))
        )
    })
}

/// Cross-platform window/taskbar/dock icon: decoded once from the single
/// master `assets/icon.png` (512x512) and handed to tao on every OS, so
/// Windows taskbar, macOS Dock and Linux dash all show the Void Browser
/// icon — the same picture everywhere. (The exe-resource icon in
/// build.rs only covers Explorer/pinned shortcuts; the *window* icon is
/// what the running app's taskbar button actually displays, which is
/// why the taskbar stayed blank while the exe icon existed.)
pub fn app_window_icon() -> Option<dioxus::desktop::tao::window::Icon> {
    dioxus::desktop::icon_from_memory(include_bytes!("../assets/icon.png")).ok()
}

/// Whether a Settings sub-group is currently expanded. The closed-group
/// list is kept only in memory for this window/session: reopening Settings
/// starts expanded again, which keeps the page deterministic and fast.
fn settings_group_open(closed_groups: Signal<Vec<String>>, group_id: &str) -> bool {
    !closed_groups.read().iter().any(|g| g == group_id)
}

/// Header for a third-level Settings group (section -> sub-group -> controls).
/// The sidebar subnav removes the same group id from `closed_groups` when a
/// collapsed group needs to be reopened.
fn settings_group_header(
    mut closed_groups: Signal<Vec<String>>,
    group_id: &str,
    title: &str,
) -> Element {
    let group_id = group_id.to_string();
    let is_open = !closed_groups.read().iter().any(|g| g == &group_id);
    let toggle_label = if is_open { "Hide" } else { "Show" };
    rsx! {
        div { class: "fx-settings-group-head", id: "{group_id}",
            h3 { "{title}" }
            button {
                class: "fx-pill-btn fx-group-toggle",
                title: if is_open { "Hide this group" } else { "Show this group" },
                onclick: move |_| {
                    let mut closed = closed_groups.write();
                    if let Some(pos) = closed.iter().position(|g| g == &group_id) {
                        closed.remove(pos);
                    } else {
                        closed.push(group_id.clone());
                    }
                },
                "{toggle_label}"
            }
        }
    }
}

/// Root component for the main window.
#[component]
pub fn App() -> Element {
    rsx! {
        BrowserApp { initial_url: None::<String>, initial_title: None::<String> }
    }
}

/// Root component for a window created by tearing a tab off (floating).
/// It is a full browser window, but its first tab is the torn-off page.
#[component]
pub fn DetachedTabWindow(url: String, title: String) -> Element {
    rsx! {
        BrowserApp { initial_url: Some(url), initial_title: Some(title) }
    }
}

/// Floating overlay menu window: renders the account menu or the tabs
/// overflow menu in its own transparent, always-on-top native window,
/// positioned exactly over the menu's spot — so the menu literally
/// floats OVER the page (the page WebView keeps its full size and
/// stays visible underneath). Selections are queued as
/// OverlayCommands for the main window to execute. The data props are
/// a snapshot taken when the menu opens.
#[component]
pub fn OverlayMenuWindow(
    kind: String,
    root_class: String,
    style_extra: String,
    accent_attr: String,
    font_scale: f64,
    acc_name: String,
    acc_sub: String,
    acc_initial: String,
    acc_avatar: String,
    overlay_tabs: Vec<TabInfo>,
    overlay_downloads: Vec<DownloadRecord>,
    lang_ov: String,
    // Tab context menu snapshot (kind == "tab" only; defaults elsewhere).
    ctx_tab_id: usize,
    ctx_pinned: bool,
    ctx_muted: bool,
    ctx_bookmarked: bool,
    ctx_can_reload: bool,
    ctx_can_bookmark: bool,
    ctx_can_close_others: bool,
    ctx_can_close_right: bool,
) -> Element {
    let window = use_window();
    let query = use_signal(String::new);
    let favicon_failed_ov = use_signal(Vec::<String>::new);
    // NOTE: no self-refresh loop here anymore — the mini-profile /
    // Downloads panels now live in an in-window child WebView (see
    // open_child_panel) updated by the main poll only on real changes,
    // so an open menu costs no periodic wakeups at all.
    let q_lower = query.read().to_lowercase();
    let filtered: Vec<TabInfo> = overlay_tabs
        .iter()
        .filter(|t| {
            q_lower.is_empty()
                || t.title.to_lowercase().contains(&q_lower)
                || t.url.to_lowercase().contains(&q_lower)
        })
        .cloned()
        .collect();
    let dl_live: Vec<DownloadRecord> = overlay_downloads.clone();
    // Tab-menu labels are resolved here (state-dependent wording) so the
    // rsx below stays plain format strings.
    let pin_label = t(&lang_ov, if ctx_pinned { "Unpin Tab" } else { "Pin Tab" }).to_string();
    let bookmark_label =
        t(&lang_ov, if ctx_bookmarked { "Remove Bookmark" } else { "Bookmark Tab" }).to_string();
    let mute_label = t(&lang_ov, if ctx_muted { "Unmute Tab" } else { "Mute Tab" }).to_string();
    rsx! {
        style { {FIREFOX_CSS} }
        div { class: "{root_class} fx-overlay-root", "data-accent": "{accent_attr}", style: "--fx-font-scale: {font_scale}; font-size: {14.0 * font_scale:.1}px; {style_extra}",
            div { class: "fx-overlay-pad",
                if kind == "account" {
                    div { class: "fx-overlay-card",
                        div { class: "fx-account-head",
                            span { class: "fx-account-avatar-big",
                                if !acc_avatar.is_empty() {
                                    img { src: "{acc_avatar}", alt: "", draggable: "false" }
                                } else {
                                    "{acc_initial}"
                                }
                            }
                            div { class: "fx-account-head-text",
                                span { class: "fx-account-name", "{acc_name}" }
                                span { class: "fx-account-sub", "{acc_sub}" }
                            }
                            { let w = window.clone(); rsx! { button { class: "fx-overflow-close", title: "Close", onclick: move |_| { queue_overlay_command(OverlayCommand::Close); w.close(); }, span { class: "fx-icon fx-icon-close" } } } }
                        }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenAbout("about:settings".to_string(), Some(7))); w.close(); }, "{t(&l, \"Profile\")}" } } }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", title: "Ctrl+H", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenAbout("about:history".to_string(), None)); w.close(); }, "{t(&l, \"Browser history · Ctrl+H\")}" } } }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenDownloadsPanel); w.close(); }, "{t(&l, \"Downloads\")}" } } }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenAbout("about:settings".to_string(), Some(7))); w.close(); }, "{t(&l, \"Accounts\")}" } } }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenAbout("about:settings".to_string(), Some(0))); w.close(); }, "{t(&l, \"Settings\")}" } } }
                        { let w = window.clone(); let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::OpenAbout("about:settings".to_string(), Some(5))); w.close(); }, "{t(&l, \"Privacy & security\")}" } } }
                    }
                } else if kind == "downloads" {
                    div { class: "fx-overlay-card",
                        div { class: "fx-account-head",
                            div { class: "fx-account-head-text",
                                span { class: "fx-account-name", "{t(&lang_ov, \"Downloads\")}" }
                                span { class: "fx-account-sub", "{t(&lang_ov, \"Files downloaded on this device\")}" }
                            }
                            { let w = window.clone(); rsx! { button { class: "fx-overflow-close", title: "Close", onclick: move |_| { queue_overlay_command(OverlayCommand::Close); w.close(); }, span { class: "fx-icon fx-icon-close" } } } }
                        }
                        div { class: "fx-overlay-list",
                            if dl_live.is_empty() {
                                div { class: "fx-overflow-empty", "{t(&lang_ov, \"No downloads yet. Files you download will appear here.\")}" }
                            }
                            for rec in dl_live.iter() {
                                {
                                    let path_now = rec.path.clone();
                                    let status_now = rec.status.clone();
                                    let status_label = download_status_text(rec, &lang_ov);
                                    let p_show = path_now.clone();
                                    let p_del = path_now.clone();
                                    let no_path = path_now.trim().is_empty();
                                    let is_deleted = status_now == "deleted";
                                    let is_downloading = status_now == "downloading";
                                    let pct_width = if rec.total_bytes > 0 && rec.size_bytes > 0 {
                                        (rec.size_bytes as f64 / rec.total_bytes as f64 * 100.0).min(100.0)
                                    } else { 0.0 };
                                    rsx! {
                                        div { class: "fx-download-row",
                                            div { class: "fx-download-meta",
                                                span { class: "fx-download-name", title: "{path_now}", "{rec.file_name}" }
                                                span { class: "fx-download-status {status_now}", "{status_label}" }
                                            }
                                            if is_downloading {
                                                div { class: "fx-download-progress",
                                                    if pct_width > 0.0 {
                                                        div { class: "fx-download-progress-fill", style: "width:{pct_width:.0}%" }
                                                    } else {
                                                        div { class: "fx-download-progress-fill fx-download-progress-indet" }
                                                    }
                                                }
                                            }
                                            if !rec.url.is_empty() {
                                                span { class: "fx-small fx-download-url", title: "{rec.url}", "{rec.url}" }
                                            }
                                            if !no_path {
                                                span { class: "fx-small fx-download-url", title: "{path_now}", "{path_now}" }
                                            }
                                            div { class: "fx-download-actions",
                                                button { class: "fx-pill-btn", style: "height:28px; padding:0 10px; flex:0 0 auto;", disabled: no_path || is_deleted, onclick: move |_| { queue_overlay_command(OverlayCommand::RevealPath(p_show.clone())); }, "Show in folder" }
                                                button { class: "fx-pill-btn", style: "height:28px; padding:0 10px; flex:0 0 auto;", disabled: no_path || is_deleted || is_downloading, onclick: move |_| { queue_overlay_command(OverlayCommand::DeleteDownload(p_del.clone())); }, "Delete" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if kind == "tab" {
                    // Tab context menu: only actions that actually apply
                    // to this tab are rendered (no greyed-out entries).
                    div { class: "fx-overlay-card",
                        { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabNewRight(tid)); w.close(); }, "{t(&l, \"New Tab to Right\")}" } } }
                        { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabDuplicate(tid)); w.close(); }, "{t(&l, \"Duplicate Tab\")}" } } }
                        { let w = window.clone(); let tid = ctx_tab_id; rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabPinToggle(tid)); w.close(); }, "{pin_label}" } } }
                        div { class: "fx-overflow-divider" }
                        if ctx_can_bookmark {
                            { let w = window.clone(); let tid = ctx_tab_id; rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabBookmarkToggle(tid)); w.close(); }, "{bookmark_label}" } } }
                        }
                        if ctx_can_reload {
                            { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabReload(tid)); w.close(); }, "{t(&l, \"Reload Tab\")}" } } }
                            { let w = window.clone(); let tid = ctx_tab_id; rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabMuteToggle(tid)); w.close(); }, "{mute_label}" } } }
                        }
                        { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabOpenWindow(tid)); w.close(); }, "{t(&l, \"Open in new window\")}" } } }
                        div { class: "fx-overflow-divider" }
                        { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabClose(tid)); w.close(); }, "{t(&l, \"Close Tab\")}" } } }
                        if ctx_can_close_others {
                            { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabCloseOthers(tid)); w.close(); }, "{t(&l, \"Close Other Tabs\")}" } } }
                        }
                        if ctx_can_close_right {
                            { let w = window.clone(); let tid = ctx_tab_id; let l = lang_ov.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::TabCloseRight(tid)); w.close(); }, "{t(&l, \"Close Tabs to the Right\")}" } } }
                        }
                    }
                } else {
                    div { class: "fx-overlay-card",
                        div { class: "fx-overflow-search-row",
                            { let mut q_sig = query; rsx! { input { class: "fx-overflow-search", placeholder: "Search tabs", value: "{q_sig.read().clone()}", oninput: move |evt| q_sig.set(evt.value()) } } }
                            { let w = window.clone(); rsx! { button { class: "fx-overflow-close", title: "Close", onclick: move |_| { queue_overlay_command(OverlayCommand::Close); w.close(); }, span { class: "fx-icon fx-icon-close" } } } }
                        }
                        div { class: "fx-overlay-list",
                            if filtered.is_empty() {
                                div { class: "fx-overflow-empty", "No matching tabs" }
                            }
                            for tab in filtered.iter() {
                                {
                                    let tid = tab.id;
                                    let turl = tab.url.clone();
                                    let ttl = tab.title.clone();
                                    let w = window.clone();
                                    let w2 = window.clone();
                                    let fav = favicon_url(&turl);
                                    let failed = favicon_failed_ov.read().contains(&turl);
                                    let mut fav_fail = favicon_failed_ov;
                                    let turl2 = turl.clone();
                                    let letter = ttl
                                        .chars()
                                        .next()
                                        .map(|c| c.to_ascii_uppercase())
                                        .unwrap_or('V');
                                    rsx! {
                                        div { class: "fx-overflow-item",
                                            button {
                                                class: "fx-overflow-item-main",
                                                title: "{turl}",
                                                onclick: move |_| {
                                                    queue_overlay_command(OverlayCommand::ActivateTab(tid));
                                                    w.close();
                                                },
                                                span { class: "fx-tab-favicon",
                                                    if let Some(fu) = fav.clone() {
                                                        if failed {
                                                            "{letter}"
                                                        } else {
                                                            img { src: "{fu}", alt: "", draggable: "false",
                                                                onerror: move |_| {
                                                                    let mut v = fav_fail.write();
                                                                    if !v.contains(&turl2) {
                                                                        v.push(turl2.clone());
                                                                    }
                                                                },
                                                            }
                                                        }
                                                    } else {
                                                        "{letter}"
                                                    }
                                                }
                                                span { class: "fx-overflow-item-title", "{ttl}" }
                                            }
                                            button {
                                                class: "fx-overflow-detach",
                                                title: "Open in new window",
                                                onclick: move |evt| {
                                                    evt.stop_propagation();
                                                    queue_overlay_command(OverlayCommand::DetachTab(tid));
                                                    w2.close();
                                                },
                                                span { class: "fx-icon fx-icon-external" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        { let w = window.clone(); rsx! { button { class: "fx-account-item", onclick: move |_| { queue_overlay_command(OverlayCommand::NewTab); w.close(); }, span { class: "fx-icon fx-icon-plus" } "+ New tab" } } }
                    }
                }
            }
        }
    }
}

#[component]
fn BrowserApp(initial_url: Option<String>, initial_title: Option<String>) -> Element {
    let window = use_window();
    // Startup placement guard (once at mount; reads no signals, so
    // it never re-runs): a freshly created tao window can end up
    // "parked" far off-screen — observed at (-25600,-25600) with a
    // ~170px size when launched while a fullscreen-exclusive app
    // owns the display — visible on the taskbar but on no monitor.
    // If this window's rect doesn't intersect the primary monitor
    // (or is absurdly small), give it a sane size and center it
    // there. Covers the main window and torn-off windows alike
    // (both mount BrowserApp).
    {
        let win_guard = window.clone();
        use_effect(move || {
            let w = &win_guard.window;
            let outer = w
                .outer_position()
                .unwrap_or(PhysicalPosition::new(0, 0));
            let sz = w.inner_size();
            if let Some(mon) = w.primary_monitor().or_else(|| w.current_monitor()) {
                let mp = mon.position();
                let ms = mon.size();
                let intersects = outer.x < mp.x + ms.width as i32
                    && outer.x + sz.width as i32 > mp.x
                    && outer.y < mp.y + ms.height as i32
                    && outer.y + sz.height as i32 > mp.y;
                let tiny = sz.width < 300 || sz.height < 200;
                if !intersects || tiny {
                    let scale = w.scale_factor().max(0.5);
                    let vw = (ms.width as f64 / scale * 0.85).min(1280.0).max(480.0);
                    let vh = (ms.height as f64 / scale * 0.85).min(800.0).max(320.0);
                    let pw = (vw * scale).round() as i32;
                    let ph = (vh * scale).round() as i32;
                    w.set_inner_size(LogicalSize::new(vw, vh));
                    w.set_outer_position(PhysicalPosition::new(
                        mp.x + ((ms.width as i32 - pw) / 2).max(0),
                        mp.y + ((ms.height as i32 - ph) / 2).max(0),
                    ));
                    w.set_visible(true);
                    w.set_focus();
                    debug_log(&format!(
                        "startup: parked/off-screen window recentered from ({},{}) {}x{} -> {}x{} logical on monitor {}x{}",
                        outer.x,
                        outer.y,
                        sz.width,
                        sz.height,
                        vw.round() as i32,
                        vh.round() as i32,
                        ms.width,
                        ms.height
                    ));
                }
            }
        });
    }
    let persisted = use_hook(|| load_data());

    let settings = use_signal(|| persisted.settings.clone().unwrap_or_default());
    let mut history: Signal<Vec<HistoryEntry>> = use_signal(|| persisted.history.clone());
    // User bookmarks (tab context menu). Persisted via persist_all like
    // history; shown in address-bar suggestions next to the starters.
    let bookmarks = use_signal(|| persisted.bookmarks.clone());

    // Session restore (main window only): reopen the tabs that were open
    // last time — this is what makes "Reload browser" preserve everything.
    // A torn-off window always starts from its single carried-over tab.
    let restored_tabs: Vec<SessionTab> = if initial_url.is_none()
        && (std::env::var_os("VOID_RELOAD_RESTORE").is_some()
            || persisted
                .settings
                .as_ref()
                .map(|s| s.restore_previous)
                .unwrap_or(true))
    {
        persisted.tabs.clone()
    } else {
        Vec::new()
    };
    let restored_active_idx = if restored_tabs.is_empty() {
        0
    } else {
        persisted.active_tab.min(restored_tabs.len() - 1)
    };
    let boot_url = if let Some(restored) = restored_tabs.get(restored_active_idx) {
        if is_yandex_url(&restored.url) {
            "https://www.google.com/".to_string()
        } else {
            restored.url.clone()
        }
    } else {
        initial_url
            .clone()
            .unwrap_or_else(|| {
                // No restored session: start on the configured start page
                // (homepage preset/constructor), Google by default.
                let st = persisted.settings.clone().unwrap_or_default();
                let home = if is_yandex_url(&st.homepage) {
                    "https://www.google.com/".to_string()
                } else {
                    st.homepage.clone()
                };
                normalize_url_with_engine(&home, &st.search_engine)
            })
    };
    let boot_title = match (&initial_title, &initial_url) {
        (_, Some(url)) if url == "about:home" || url == "about:newtab" => "New Page".to_string(),
        (Some(title), _) if !title.trim().is_empty() && title != "Browser" => title.clone(),
        (_, Some(url)) if url == "about:settings" => "Settings".to_string(),
        (_, Some(url)) if url == "about:history" => "Browser history".to_string(),
        (_, Some(url)) if url == "about:cookies" => "Cookies".to_string(),
        (_, Some(url)) => extract_domain(url),
        (_, None) if !restored_tabs.is_empty() => {
            let rt = &restored_tabs[restored_active_idx];
            if rt.url == "about:home" || rt.url == "about:newtab" || rt.title == "Browser" {
                "New Page".to_string()
            } else if rt.title == "Only local history" {
                "Browser history".to_string()
            } else {
                rt.title.clone()
            }
        }
        _ => {
            if boot_url.contains("google.com") {
                "Google".to_string()
            } else {
                extract_domain(&boot_url)
            }
        }
    };

    let boot_url_for_tabs = boot_url.clone();
    let boot_title_for_tabs = boot_title.clone();
    let restored_for_tabs = restored_tabs.clone();
    let mut tabs = use_signal(move || {
        if restored_for_tabs.is_empty() {
            vec![TabInfo {
                id: 1,
                title: boot_title_for_tabs,
                url: boot_url_for_tabs,
                hibernated: false,
                pinned: false,
                muted: false,
            }]
        } else {
            restored_for_tabs
                .iter()
                .enumerate()
                .map(|(i, t)| TabInfo {
                    id: i + 1,
                    title: if t.url == "about:home"
                        || t.url == "about:newtab"
                        || t.title == "Browser"
                    {
                        "New Page".to_string()
                    } else if t.title == "Only local history" {
                        "Browser history".to_string()
                    } else if t.title.trim().is_empty() {
                        extract_domain(&t.url)
                    } else {
                        t.title.clone()
                    },
                    url: if is_yandex_url(&t.url) {
                        "https://www.google.com/".to_string()
                    } else {
                        t.url.clone()
                    },
                    hibernated: i != restored_active_idx,
                    pinned: t.pinned,
                    muted: false,
                })
                .collect()
        }
    });
    let boot_active_id = restored_active_idx + 1;
    let mut active_tab_id = use_signal(|| boot_active_id);
    let mut address_input = use_signal(|| boot_url.clone());
    let mut next_id = use_signal(|| {
        if restored_tabs.is_empty() {
            2
        } else {
            restored_tabs.len() + 1
        }
    });
    let window_width = use_signal(|| {
        window
            .inner_size()
            .to_logical::<f64>(window.scale_factor())
            .width
    });
    let window_height = use_signal(|| {
        window
            .inner_size()
            .to_logical::<f64>(window.scale_factor())
            .height
    });
    let mut show_overflow_menu = use_signal(|| false);
    // Tab context menu (right-click on a tab): Some(tab_id) while its
    // overlay popup is open; the poll loop keeps the popup alive while
    // this is set and closes it once cleared.
    let mut tab_context_tab = use_signal(|| None::<usize>);
    let overflow_query = use_signal(String::new);
    let overflow_scroll = use_signal(|| 0.0f64);
    let settings_section = use_signal(|| 0usize);
    // Collapsed settings sub-groups (Settings → section → sub-group →
    // controls). Empty = everything expanded; ids are like "g-app-accent".
    let settings_closed_groups = use_signal(Vec::<String>::new);
    let favicon_failed = use_signal(Vec::<String>::new);
    let boot_started = use_signal(|| false);
    let save_note = use_signal(String::new);
    // Settings sub-tab jump target: set by the sidebar sub-links, the
    // effect below scrolls that group header into view (and expands it).
    let settings_jump = use_signal(String::new);
    // --- New-batch UI state (all zero-cost while unused) ---
    // Wall-clock seconds for the home Clock/Timer widgets; the poll
    // loop refreshes it ~1/s ONLY while about:home is the active tab.
    let home_now = use_signal(|| 0u64);
    let home_search_draft = use_signal(String::new);
    let home_list_draft = use_signal(String::new);
    let tab_note_url_draft = use_signal(String::new);
    let tab_note_text_draft = use_signal(String::new);
    let timer_remaining = use_signal(|| 1500u64);
    let timer_running = use_signal(|| false);
    let timer_total = use_signal(|| 1500u64);
    let timer_focus = use_signal(|| true);
    // Home predicted search suggestions (background fetch, like the
    // address-bar trending cache but for the New Page search box).
    let home_remote_sugg = use_signal(Vec::<String>::new);
    // Wikimedia Commons picture of the day + Open-Meteo weather for the
    // home widgets: fetched once per session in the background, empty
    // until (and unless) the fetch succeeds.
    let home_pic_url = use_signal(String::new);
    let home_weather = use_signal(|| None::<(i32, i32, i32, u32)>);
    // Downloads nav button: hidden while nothing downloads; appears
    // (animated) while a download runs and stays ~90s after the last
    // activity, then disappears again (poll-managed, no idle ticking).
    let downloads_btn_visible = use_signal(|| false);
    let downloads_btn_gen = use_signal(|| 0u64);
    // Address-bar results dropdown focus + trending fetch cache.
    let mut addr_focused = use_signal(|| false);
    let addr_trending = use_signal(Vec::<String>::new);
    // Default-browser launch prompt + one-shot check result text.
    let default_prompt_open = use_signal(|| false);
    let default_check_text = use_signal(String::new);
    {
        let win_jump = window.clone();
        let mut target_jump = settings_jump;
        use_effect(move || {
            let target = target_jump.read().clone();
            if target.is_empty() {
                return;
            }
            target_jump.set(String::new());
            // Runs after render, so an initially-collapsed group is already
            // expanded by the time we scroll its header into view.
            let _ = win_jump.webview.evaluate_script(&format!(
                "document.getElementById('{target}')?.scrollIntoView({{behavior:'smooth',block:'start'}})"
            ));
        });
    }
    let start_draft = use_signal(String::new);
    // Live cookie snapshot (Display strings from the WebView2 cookie
    // store), refreshed by the poll loop while a web page is open and
    // shown on about:cookies / in Profile & security.
    let site_cookies = use_signal(Vec::<String>::new);
    let cookies_query = use_signal(String::new);
    let download_note = use_signal(String::new);
    // Real downloads only, from the special downloads.json registry.
    // Loaded after the first frame (see the one-shot effect below):
    // file IO/decrypt during the initial render delayed the first paint.
    let mut downloads_list = use_signal(Vec::<DownloadRecord>::new);
    // Open provider sign-in tabs: (tab id, provider, seen-login-flow).
    // Sign-in happens on the provider's own page inside a normal tab of
    // this browser (shared profile), so the session is immediately
    // valid everywhere in the browser. The poll loop auto-detects the
    // post-login landing URL, links the account and closes the tab.
    let provider_pending_tabs = use_signal(Vec::<ProviderPending>::new);
    // Keep the WebView download handlers' folder override in sync with
    // the setting (boot value + every change of download_folder).
    {
        let folder_sync = settings;
        use_effect(move || {
            let f = folder_sync.read().download_folder.clone();
            set_download_folder_override(&f);
        });
    }
    // Accounts ecosystem (encrypted accounts.laccounts) + the experimental
    // floating account button. The mode is snapshotted at boot, so
    // toggling it in Experimental settings only applies after a reload.
    let accounts_data = use_signal(|| crate::data::AccountsData::default());
    let mut show_account_menu = use_signal(|| false);
    // Downloads floating panel open flag: keeps the poll loop's
    // "close popup when no menu is open" guard from killing it.
    let mut show_downloads_panel = use_signal(|| false);
    // Accounts are managed only through the official provider windows
    // (Settings → Accounts → Accounts manager): no local create form and
    // no per-row password drafts anymore.
    let account_note = use_signal(String::new);
    let account_mode_at_boot = use_signal(|| {
        let st = persisted.settings.clone().unwrap_or_default();
        st.experimental_account_button && st.account_button_confirm
    });
    // One-shot deferred load of downloads/accounts (see their signal
    // initializers above): runs right after mount/first frame, long
    // before any interaction could save over the on-disk state.
    {
        let mut dl_lazy = downloads_list;
        let mut acc_lazy = accounts_data;
        let mut lazy_loaded = use_signal(|| false);
        use_effect(move || {
            if *lazy_loaded.read() {
                return;
            }
            lazy_loaded.set(true);
            dl_lazy.set(crate::data::load_downloads());
            acc_lazy.set(crate::data::load_accounts());
            debug_log("startup: downloads+accounts loaded (deferred)");
        });
    }
    // Only the main window may write accounts.laccounts (torn-off windows
    // hold a stale in-memory copy and must never overwrite it).
    let is_main_window = initial_url.is_none();
    let mut drag_tab_id = use_signal(|| Option::<usize>::None);
    let mut drag_start = use_signal(|| Option::<(f64, f64)>::None);
    let mut drag_offset = use_signal(|| (0.0f64, 0.0f64));
    let drag_moved = use_signal(|| false);

    let webviews: Rc<RefCell<HashMap<usize, WebView>>> = use_hook(|| Rc::new(RefCell::new(HashMap::new())));
    let recent_order: Rc<RefCell<VecDeque<usize>>> = use_hook(|| Rc::new(RefCell::new(VecDeque::new())));

    // Native WebViews always paint above the DOM, so a dropdown drawn
    // in this window's DOM would be covered by the active page (and
    // hiding/shrinking the page to reveal it felt broken). Menus that
    // overlap the page therefore float OVER it natively: account/
    // Downloads/the tab context menu in the in-window child panel
    // (open_child_panel, kinds 1/2/4 — no separate window), the
    // tabs-overflow list still in a transparent always-on-top popup
    // window (OverlayMenuWindow). The page keeps its full bounds
    // underneath either way. The visibility effect below still
    // tracks the menu signals so the page is never hidden or shrunk
    // while a menu is open.
    let applied_menu_bounds =
        use_hook(|| Rc::new(RefCell::new(None::<(usize, i64, i64, i64, i64)>)));
    let overlay_window_store: Rc<RefCell<Option<dioxus::desktop::DesktopContext>>> =
        use_hook(|| Rc::new(RefCell::new(None)));
    // The small official provider sign-in window (replaced if reopened).
    // Provider sign-ins now run as ordinary tabs in this window (see
    // provider_pending_tabs below) — no separate native windows.
    let open_overlay_menu = {
        let win_ov = window.clone();
        let settings_ov = settings;
        let tabs_ov = tabs;
        let accs_ov = accounts_data;
        let downloads_ov = downloads_list;
        let w_ov = window_width;
        let h_ov = window_height;
        let store_ov = overlay_window_store.clone();
        move |kind: String,
              root_class: String,
              style_extra: String,
              accent_attr: String,
              font_scale: f64| {
            // Fresh account snapshot for the popup.
            let accs = accs_ov.read().clone();
            let active_acc = accs
                .accounts
                .iter()
                .find(|a| Some(a.id) == accs.active_account_id);
            let st_snapshot = settings_ov.read().clone();
            let (acc_name, acc_sub, acc_initial, acc_avatar) = match active_acc {
                Some(a) => (
                    a.name.clone(),
                    // Experimental provider profile info: also show the
                    // provider email in the profile when the toggle is on.
                    if st_snapshot.show_provider_profile_info && !a.email.is_empty() {
                        format!("{} · {}", a.provider, a.email)
                    } else if ui_lang(&st_snapshot) == "uk" {
                        format!("{} обліковий запис", a.provider)
                    } else {
                        format!("{} account", a.provider)
                    },
                    a.name
                        .chars()
                        .next()
                        .unwrap_or('V')
                        .to_string(),
                    if !a.avatar_image.is_empty() {
                        a.avatar_image.clone()
                    } else {
                        st_snapshot.avatar_image_url.clone()
                    },
                ),
                None => (
                    "Void Browser".to_string(),
                    t(ui_lang(&st_snapshot), "No account signed in").to_string(),
                    "V".to_string(),
                    st_snapshot.avatar_image_url.clone(),
                ),
            };
            let overlay_tabs: Vec<TabInfo> = if kind == "overflow" {
                tabs_ov.read().clone()
            } else {
                Vec::new()
            };
            let overlay_downloads: Vec<DownloadRecord> = if kind == "downloads" {
                downloads_ov.read().clone()
            } else {
                Vec::new()
            };
            // Position the popup exactly over the menu's usual spot.
            let st = settings_ov.read().clone();
            let lang_ov = ui_lang(&st).to_string();
            let inner_w = (*w_ov.read()).max(480.0);
            let inner_h = (*h_ov.read()).max(320.0);
            let top_h = chrome_height(effective_compact(&st), st.tabs_vertical);
            let (w_log, h_log, x_log, y_log) = if kind == "downloads" {
                (392.0, 520.0, inner_w - 12.0 - 392.0, top_h - 2.0)
            } else if kind == "account" {
                (312.0, 384.0, inner_w - 12.0 - 312.0, top_h - 2.0)
            } else if st.tabs_vertical {
                let h = 452.0;
                (312.0, h, sidebar_width(&st) + 8.0, inner_h - 10.0 - h)
            } else {
                (312.0, 452.0, inner_w - 12.0 - 312.0, (top_h - 48.0).max(0.0))
            };
            let x_log = x_log.clamp(0.0, (inner_w - w_log).max(0.0));
            let y_log = y_log.clamp(0.0, (inner_h - h_log).max(0.0));
            let scale = win_ov.scale_factor().max(0.5);
            let outer = win_ov
                .window
                .outer_position()
                .unwrap_or(PhysicalPosition::new(0, 0));
            let px = outer.x + ((x_log - 6.0) * scale).round() as i32;
            let py = outer.y + ((y_log - 6.0) * scale).round() as i32;
            // Replace any previous popup.
            if let Some(prev) = store_ov.borrow_mut().take() {
                prev.close();
            }
            let dom = VirtualDom::new_with_props(
                OverlayMenuWindow,
                OverlayMenuWindowProps {
                    kind,
                    root_class,
                    style_extra,
                    accent_attr,
                    font_scale,
                    acc_name,
                    acc_sub,
                    acc_initial,
                    acc_avatar,
                    overlay_tabs,
                    overlay_downloads,
                    lang_ov,
                    ctx_tab_id: 0,
                    ctx_pinned: false,
                    ctx_muted: false,
                    ctx_bookmarked: false,
                    ctx_can_reload: false,
                    ctx_can_bookmark: false,
                    ctx_can_close_others: false,
                    ctx_can_close_right: false,
                },
            );
            let cfg = Config::new()
                .with_disable_context_menu(true)
                .with_custom_head(NO_CONTEXT_MENU_HEAD.to_string())
                .with_window(
                WindowBuilder::new()
                    .with_title("")
                    .with_decorations(false)
                    .with_transparent(true)
                    .with_always_on_top(true)
                    .with_resizable(false)
                    .with_inner_size(LogicalSize::new(w_log + 12.0, h_log + 12.0))
                    .with_position(PhysicalPosition::new(px, py))
                    .with_window_icon(app_window_icon()),
            );
            let win_spawn = win_ov.clone();
            let store_spawn = store_ov.clone();
            spawn(async move {
                let ctx = win_spawn.new_window(dom, cfg).resolve().await;
                *store_spawn.borrow_mut() = Some(ctx);
                debug_log("overlay menu window created");
            });
        }
    };
    let close_overlay_menu = {
        let store_co = overlay_window_store.clone();
        move || {
            if let Some(ctx) = store_co.borrow_mut().take() {
                ctx.close();
            }
        }
    };

    // In-window child panel (mini-profile / Downloads): a transparent
    // child WebView of THIS window (same build_as_child pattern as the
    // page tabs), floating OVER the page — not a separate top-level
    // window, and the page WebView is never hidden or resized, so
    // opening/closing costs no page reflow/reload and ~zero CPU while
    // open (content swaps only when the data actually changes).
    // Created lazily on first open in each window, then reused.
    let child_panel_store: Rc<RefCell<Option<WebView>>> =
        use_hook(|| Rc::new(RefCell::new(None)));
    let child_panel_kind: Rc<RefCell<u8>> = use_hook(|| Rc::new(RefCell::new(0u8)));
    let child_panel_hwnd: Rc<std::cell::Cell<isize>> =
        use_hook(|| Rc::new(std::cell::Cell::new(0isize)));
    // Tab context menu (child panel kind 4): the snapshot + logical
    // rect (x, y, w, h) handed to open_child_panel at right-click
    // time; the resize/poll paths re-clamp the rect from here.
    let tab_ctx_info: Rc<RefCell<Option<TabMenuInfo>>> =
        use_hook(|| Rc::new(RefCell::new(None)));
    let tab_ctx_rect: Rc<std::cell::Cell<(f64, f64, f64, f64)>> =
        use_hook(|| Rc::new(std::cell::Cell::new((0.0, 0.0, 264.0, 300.0))));
    let close_child_panel = {
        let store_c = child_panel_store.clone();
        let kind_c = child_panel_kind.clone();
        move || {
            if *kind_c.borrow() != 0 {
                *kind_c.borrow_mut() = 0;
                if let Some(wv) = store_c.borrow().as_ref() {
                    let _ = wv.set_visible(false);
                    #[cfg(windows)]
                    {
                        use dioxus::desktop::wry::WebViewExtWindows;
                        let _ = wv.set_memory_usage_level(
                            dioxus::desktop::wry::MemoryUsageLevel::Low,
                        );
                    }
                }
            }
        }
    };
    let open_child_panel = {
        let win_p = window.clone();
        let settings_p = settings;
        let accs_p = accounts_data;
        let downloads_p = downloads_list;
        let store_p = child_panel_store.clone();
        let kind_p = child_panel_kind.clone();
        let hwnd_p = child_panel_hwnd.clone();
        let acc_flag_p = show_account_menu;
        let dl_flag_p = show_downloads_panel;
        let def_flag_p = default_prompt_open;
        let tab_flag_p = tab_context_tab;
        let info_p = tab_ctx_info.clone();
        let rect_p = tab_ctx_rect.clone();
        let close_p = close_child_panel.clone();
        move |kind: &'static str| {
            // Fresh theme + content snapshot at open time.
            let (theme, inner, bounds) = {
                let st = settings_p.read();
                let theme = overlay_panel_theme(&st, *window_width.read());
                let inner = if kind == "account" {
                    let accs = accs_p.read();
                    panel_inner_account(&st, &accs)
                } else if kind == "defaultprompt" {
                    panel_inner_default_prompt(ui_lang(&st))
                } else if kind == "tab" {
                    let info = info_p.borrow().clone().unwrap_or_default();
                    panel_inner_tab_menu(&info, ui_lang(&st))
                } else {
                    let recs = downloads_p.read();
                    panel_inner_downloads(&recs, ui_lang(&st))
                };
                let kind_code_pre: u8 = if kind == "account" {
                    1
                } else if kind == "defaultprompt" {
                    3
                } else if kind == "tab" {
                    4
                } else {
                    2
                };
                let bounds = child_panel_bounds(
                    &st,
                    *window_width.read(),
                    *window_height.read(),
                    kind_code_pre,
                    rect_p.get(),
                );
                (theme, inner, bounds)
            };
            let kind_code: u8 = if kind == "account" {
                1
            } else if kind == "defaultprompt" {
                3
            } else if kind == "tab" {
                4
            } else {
                2
            };
            if let Some(wv) = store_p.borrow().as_ref() {
                // Reuse: raise above page WebViews, move/resize, swap
                // content, show. No creation cost; the page WebView
                // is not touched at all.
                #[cfg(windows)]
                raise_panel_hwnd(hwnd_p.get());
                let _ = wv.set_bounds(bounds);
                #[cfg(windows)]
                {
                    use dioxus::desktop::wry::WebViewExtWindows;
                    let _ = wv.set_memory_usage_level(
                        dioxus::desktop::wry::MemoryUsageLevel::Normal,
                    );
                }
                let _ = wv.evaluate_script(&panel_set_inner_js(&inner));
                let _ = wv.set_visible(true);
                *kind_p.borrow_mut() = kind_code;
                return;
            }
            // First open in this window: build the child WebView
            // async (WebView2 creation can take ~100ms; never block
            // the click/poll path), then show it if still wanted.
            let html = panel_shell_html(&theme, &inner);
            let win_spawn = win_p.clone();
            let store_spawn = store_p.clone();
            let kind_spawn = kind_p.clone();
            let hwnd_spawn = hwnd_p.clone();
            let close_spawn = close_p.clone();
            let acc_spawn = acc_flag_p;
            let dl_spawn = dl_flag_p;
            let def_spawn = def_flag_p;
            let tab_spawn = tab_flag_p;
            spawn(async move {
                let handler_close = close_spawn.clone();
                // WebView2 creation can fail transiently (e.g. while the
                // window is still moving/maximizing) — retry once after
                // a short pause instead of leaving a dead open-flag.
                let mut built = false;
                for attempt in 0..2 {
                    if attempt > 0 {
                        thread_sleep(std::time::Duration::from_millis(250)).await;
                    }
                    let hc = handler_close.clone();
                    // Snapshot child HWNDs before building so the new
                    // panel HWND can be identified deterministically
                    // (the previous size match could miss or hit a
                    // same-sized page view, leaving the panel stuck
                    // under later page WebViews).
                    #[cfg(windows)]
                    let children_before: Vec<isize> = {
                        let parent_pre = tao_window_hwnd(&win_spawn.window);
                        if parent_pre != 0 {
                            enum_child_hwnds(parent_pre)
                        } else {
                            Vec::new()
                        }
                    };
                    #[cfg(not(windows))]
                    let children_before: Vec<isize> = Vec::new();
                    let bounds_show = bounds;
                    let builder = WebViewBuilder::new()
                    .with_html(html.clone())
                    .with_transparent(true)
                    .with_visible(false)
                    .with_devtools(false)
                    .with_initialization_script(NO_CONTEXT_MENU_JS)
                    .with_bounds(bounds_show)
                    .with_ipc_handler(move |req| {
                        let msg = req.body().clone();
                        let (cmd, arg) = match msg.split_once(':') {
                            Some((c, a)) => (c, Some(a.to_string())),
                            None => (msg.as_str(), None),
                        };
                        match cmd {
                            "close" => {
                                hc();
                                queue_overlay_command(OverlayCommand::ClosePanel);
                            }
                            "profile" | "accounts" => {
                                queue_overlay_command(OverlayCommand::OpenAbout(
                                    "about:settings".to_string(),
                                    Some(7),
                                ));
                                hc();
                            }
                            "settings" => {
                                queue_overlay_command(OverlayCommand::OpenAbout(
                                    "about:settings".to_string(),
                                    Some(0),
                                ));
                                hc();
                            }
                            "privacy" => {
                                queue_overlay_command(OverlayCommand::OpenAbout(
                                    "about:settings".to_string(),
                                    Some(5),
                                ));
                                hc();
                            }
                            "history" => {
                                queue_overlay_command(OverlayCommand::OpenAbout(
                                    "about:history".to_string(),
                                    None,
                                ));
                                hc();
                            }
                            "downloads-item" => {
                                queue_overlay_command(OverlayCommand::OpenDownloadsPanel);
                            }
                            "reveal" => {
                                if let Some(p) = arg {
                                    queue_overlay_command(OverlayCommand::RevealPath(p));
                                }
                            }
                            "delete" => {
                                if let Some(p) = arg {
                                    queue_overlay_command(OverlayCommand::DeleteDownload(p));
                                }
                            }
                            "defopen" => {
                                open_default_apps_settings();
                                queue_overlay_command(OverlayCommand::ClosePanel);
                                hc();
                            }
                            "defdont" => {
                                queue_overlay_command(OverlayCommand::DefaultPromptDontRemind);
                                hc();
                            }
                            // Tab context menu (kind 4): data-path is
                            // the tab id; run it in the poll loop like
                            // the old popup version, then close panel.
                            "tabnewright" | "tabduplicate" | "tabpin" | "tabbookmark"
                            | "tabreload" | "tabmute" | "tabopenwindow" | "tabclose"
                            | "tabcloseothers" | "tabcloseright" => {
                                if let Some(a) = arg {
                                    if let Ok(id) = a.trim().parse::<usize>() {
                                        let cmd = match cmd {
                                            "tabnewright" => OverlayCommand::TabNewRight(id),
                                            "tabduplicate" => OverlayCommand::TabDuplicate(id),
                                            "tabpin" => OverlayCommand::TabPinToggle(id),
                                            "tabbookmark" => {
                                                OverlayCommand::TabBookmarkToggle(id)
                                            }
                                            "tabreload" => OverlayCommand::TabReload(id),
                                            "tabmute" => OverlayCommand::TabMuteToggle(id),
                                            "tabopenwindow" => {
                                                OverlayCommand::TabOpenWindow(id)
                                            }
                                            "tabclose" => OverlayCommand::TabClose(id),
                                            "tabcloseothers" => {
                                                OverlayCommand::TabCloseOthers(id)
                                            }
                                            _ => OverlayCommand::TabCloseRight(id),
                                        };
                                        queue_overlay_command(cmd);
                                    }
                                }
                                hc();
                            }
                            _ => {}
                        }
                    });
                // No grey WebView2/Edge menu over Void's own panels:
                // turn the browser-level default off as well (the
                // init script above covers non-Windows engines).
                #[cfg(windows)]
                let builder = {
                    use dioxus::desktop::wry::WebViewBuilderExtWindows;
                    builder.with_default_context_menus(false)
                };
                match builder.build_as_child(&win_spawn.window) {
                Ok(wv) => {
                    #[cfg(windows)]
                    {
                        let parent = tao_window_hwnd(&win_spawn.window);
                        if parent != 0 {
                            // Identify the new panel HWND by diffing
                            // the children against the pre-build
                            // snapshot; fall back to size matching.
                            let mut hwnd = find_new_hwnd(parent, &children_before);
                            if hwnd == 0 {
                                let scale = win_spawn.window.scale_factor();
                                let (bw, bh): (f64, f64) = if kind_code == 1 {
                                    (312.0, 384.0)
                                } else if kind_code == 3 {
                                    (360.0, 216.0)
                                } else if kind_code == 4 {
                                    // Dynamic rect: convert the physical
                                    // bounds back to logical units.
                                    let s = scale.max(0.5);
                                    let phys = bounds_show.size.to_physical::<u32>(s);
                                    (phys.width as f64 / s, phys.height as f64 / s)
                                } else {
                                    (404.0, 532.0)
                                };
                                hwnd = find_panel_hwnd(
                                    parent,
                                    (bw * scale).round() as i32,
                                    (bh * scale).round() as i32,
                                );
                            }
                            if hwnd == 0 {
                                hwnd = unsafe { GetWindow(parent, 5) };
                            }
                            hwnd_spawn.set(hwnd);
                            debug_log(&format!(
                                "child panel built kind={} hwnd={} children_before={}",
                                kind_code,
                                hwnd,
                                children_before.len()
                            ));
                        }
                    }
                    *store_spawn.borrow_mut() = Some(wv);
                    let wanted = if kind_code == 1 {
                        *acc_spawn.read()
                    } else if kind_code == 3 {
                        *def_spawn.read()
                    } else if kind_code == 4 {
                        tab_spawn.read().is_some()
                    } else {
                        *dl_spawn.read()
                    };
                    if wanted {
                        if let Some(wv) = store_spawn.borrow().as_ref() {
                            let _ = wv.set_bounds(bounds_show);
                            #[cfg(windows)]
                            raise_panel_hwnd(hwnd_spawn.get());
                            let _ = wv.set_visible(true);
                            #[cfg(windows)]
                            {
                                use dioxus::desktop::wry::WebViewExtWindows;
                                let _ = wv.set_memory_usage_level(
                                    dioxus::desktop::wry::MemoryUsageLevel::Normal,
                                );
                            }
                        }
                        *kind_spawn.borrow_mut() = kind_code;
                    }
                    built = true;
                    break;
                }
                Err(e) => {
                    debug_log(&format!(
                        "child panel webview build failed attempt={attempt}: {e}"
                    ));
                }
                }
                }
                if !built {
                    // Give up quietly: clear the open flag on our Signal
                    // copy so the next click on the nav button retries
                    // the build instead of toggling a phantom panel.
                    if kind_code == 1 {
                        let mut flag = acc_spawn;
                        flag.set(false);
                    } else if kind_code == 4 {
                        let mut flag = tab_spawn;
                        flag.set(None);
                    } else {
                        let mut flag = dl_spawn;
                        flag.set(false);
                    }
                }
            });
        }
    };
    // Tab context menu (right-click on a tab): NOT a separate window —
    // the in-window child panel (kind 4) anchored at the click point,
    // floating OVER the page like account/Downloads. The snapshot and
    // logical rect are handed over through tab_ctx_info/tab_ctx_rect;
    // selections return via the panel IPC handler as Tab* commands.
    // (root_class/style_extra/accent_attr/font_scale are kept in the
    // signature for the call site; the panel takes its own themed
    // snapshot inside open_child_panel.)
    let open_tab_context_menu = {
        let w_ctx = window_width;
        let h_ctx = window_height;
        let info_ctx = tab_ctx_info.clone();
        let rect_ctx = tab_ctx_rect.clone();
        let mut ctx_signal = tab_context_tab;
        let open_panel_ctx = open_child_panel.clone();
        move |tab_id: usize,
              pinned: bool,
              muted: bool,
              bookmarked: bool,
              can_reload: bool,
              can_bookmark: bool,
              can_close_others: bool,
              can_close_right: bool,
              click_x: f64,
              click_y: f64,
              _root_class: String,
              _style_extra: String,
              _accent_attr: String,
              font_scale: f64| {
            let inner_w = (*w_ctx.read()).max(480.0);
            let inner_h = (*h_ctx.read()).max(320.0);
            let w_log = 264.0;
            // Always-on rows: new-to-right, duplicate, pin,
            // open-in-window, close. Conditional: bookmark,
            // reload+mute, close-others, close-right. Row height
            // follows the font scale (9px vertical padding + text +
            // 4px flex gap); +32px panel/card padding, +18px for the
            // two dividers, +8px slack so nothing is ever clipped.
            let mut items = 5.0f64;
            if can_bookmark {
                items += 1.0;
            }
            if can_reload {
                items += 2.0;
            }
            if can_close_others {
                items += 1.0;
            }
            if can_close_right {
                items += 1.0;
            }
            let row_h = 36.0 * font_scale.max(0.85) + 4.0;
            let h_log = items * row_h + 58.0;
            let x_log = click_x.clamp(0.0, (inner_w - w_log).max(0.0));
            let mut y_log = click_y + 6.0;
            if y_log + h_log > inner_h - 4.0 {
                y_log = click_y - h_log - 6.0;
            }
            let y_log = y_log.clamp(0.0, (inner_h - h_log).max(0.0));
            debug_log(&format!(
                "tab ctx menu (child panel) id={tab_id} click=({click_x:.0},{click_y:.0}) pos=({x_log:.0},{y_log:.0}) size=({w_log:.0}x{h_log:.0}) inner=({inner_w:.0}x{inner_h:.0}) reload={can_reload} bookmark={can_bookmark} close_others={can_close_others} close_right={can_close_right} pinned={pinned} muted={muted} bookmarked={bookmarked}"
            ));
            *info_ctx.borrow_mut() = Some(TabMenuInfo {
                id: tab_id,
                pinned,
                muted,
                bookmarked,
                can_reload,
                can_bookmark,
                can_close_others,
                can_close_right,
            });
            rect_ctx.set((x_log, y_log, w_log, h_log));
            ctx_signal.set(Some(tab_id));
            open_panel_ctx("tab");
        }
    };
    {
        let wvs_menu = webviews.clone();
        let bounds_cache_menu = applied_menu_bounds.clone();
        use_effect(move || {
            let open_ovf = *show_overflow_menu.read();
            let open_acc = *show_account_menu.read();
            // Mini-profile / Downloads live in an in-window child
            // panel WebView; the tabs-overflow menu in the floating
            // overlay popup — both hover OVER the page, so on http
            // pages the page WebView keeps FULL bounds whether a menu
            // is open or not: never hidden, never shrunk, everywhere.
            let _ = show_downloads_panel.read();
            let active = *active_tab_id.read();
            let active_is_about = tabs
                .read()
                .iter()
                .find(|t| t.id == active)
                .map(|t| t.url.starts_with("about:"))
                .unwrap_or(true);
            if active_is_about {
                *bounds_cache_menu.borrow_mut() = None;
                // Belt and suspenders: no native window may be VISIBLE
                // above a DOM page (Settings/History) — it would eat
                // clicks. about:cookies is the one exception: it must
                // keep a live WebView handle to list/delete cookies, so
                // there we only hide everything instead of destroying.
                let active_url_now = tabs
                    .read()
                    .iter()
                    .find(|t| t.id == active)
                    .map(|t| t.url.clone())
                    .unwrap_or_default();
                if active_url_now == "about:cookies" {
                    for wv in wvs_menu.borrow().values() {
                        let _ = wv.set_visible(false);
                    }
                } else {
                    wvs_menu.borrow_mut().clear();
                }
                return;
            }
            // Http page: ALWAYS full bounds. The menus float OVER the
            // page in the overlay popup window, so the page is never
            // hidden or shrunk while a menu/panel is open.
            // set_bounds only when the target actually changed, so the
            // frequent effect runs (title poll etc.) don't thrash the
            // page with resize events.
            // Borrow, don't clone the whole settings (it can carry a
            // multi-MB avatar data URL) just to read layout fields.
            let st = settings.read();
            let inner_w = (*window_width.read()).max(320.0);
            let inner_h = (*window_height.read()).max(240.0);
            let _ = (open_acc, open_ovf);
            let (bx, by, bw, bh) =
                menu_bounds_tuple(&st, inner_w, inner_h, false, false);
            let key = (
                active,
                bx.round() as i64,
                by.round() as i64,
                bw.round() as i64,
                bh.round() as i64,
            );
            let need_bounds = {
                let mut c = bounds_cache_menu.borrow_mut();
                if *c == Some(key) {
                    false
                } else {
                    *c = Some(key);
                    true
                }
            };
            // Same tuple as the cache key above — build the Rect directly
            // instead of recomputing the bounds a second time.
            let bounds = Rect {
                position: LogicalPosition::new(bx, by).into(),
                size: LogicalSize::new(bw, bh).into(),
            };
            for (id, wv) in wvs_menu.borrow().iter() {
                if *id == active {
                    let _ = wv.set_visible(true);
                    if need_bounds {
                        let _ = wv.set_bounds(bounds);
                    }
                } else {
                    let _ = wv.set_visible(false);
                }
            }
        });
    }

    // Manual save / full browser reload (Settings buttons). Both write
    // the *complete* state synchronously first — the debounced autosave
    // below would otherwise race a restart and lose the last changes.
    let save_now_all = {
        let tabs_s = tabs;
        let active_s = active_tab_id;
        let settings_s = settings;
        let history_s = history;
        let bookmarks_s = bookmarks;
        let mut note_s = save_note;
        move || {
            persist_all(
                settings_s.read().clone(),
                history_s.read().clone(),
                tabs_s.read().clone(),
                *active_s.read(),
                bookmarks_s.read().clone(),
            );
            note_s.set("Saved ✓".to_string());
            debug_log("manual save: settings+history+tabs written");
        }
    };
    let reload_browser = {
        let tabs_s = tabs;
        let active_s = active_tab_id;
        let settings_s = settings;
        let history_s = history;
        let bookmarks_s = bookmarks;
        let mut note_s = save_note;
        move || {
            persist_all(
                settings_s.read().clone(),
                history_s.read().clone(),
                tabs_s.read().clone(),
                *active_s.read(),
                bookmarks_s.read().clone(),
            );
            note_s.set("Reloading… everything is saved".to_string());
            debug_log("reload browser: state saved, restarting process");
            // Restart as a fresh process with the just-saved state on
            // disk: the new instance restores tabs/settings/history.
            // The old process exits shortly after so the two never fight
            // over data.json (its pending debounced save dies with it).
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe)
                    .env("VOID_RELOAD_RESTORE", "1")
                    .spawn();
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                std::process::exit(0);
            });
        }
    };
    // Same reload, for the Experimental section's own button (the header
    // closure above is moved into the Settings header handler). Shared
    // via Rc so several buttons can call it.
    let reload_browser_exp: Rc<RefCell<Box<dyn FnMut()>>> = {
        let tabs_s = tabs;
        let active_s = active_tab_id;
        let settings_s = settings;
        let history_s = history;
        let bookmarks_s = bookmarks;
        let mut note_s = save_note;
        Rc::new(RefCell::new(Box::new(move || {
            persist_all(
                settings_s.read().clone(),
                history_s.read().clone(),
                tabs_s.read().clone(),
                *active_s.read(),
                bookmarks_s.read().clone(),
            );
            note_s.set("Reloading… everything is saved".to_string());
            debug_log("reload browser (experimental): state saved, restarting");
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe)
                    .env("VOID_RELOAD_RESTORE", "1")
                    .spawn();
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                std::process::exit(0);
            });
        }) as Box<dyn FnMut()>))
    };
    {
        let s = settings;
        let h = history;
        let tabs_persist = tabs;
        let active_persist = active_tab_id;
        let bookmarks_persist = bookmarks;
        // Detached (torn-off) windows read the shared settings/history at boot
        // but must not persist their own copy, otherwise they could overwrite
        // changes made in the main window with stale data.
        let persist_state = initial_url.is_none();
        use_effect(move || {
            if !persist_state {
                return;
            }
            // Debounced persistence: writing data.json on every keystroke
            // (homepage field, color picker drag...) caused visible lag in
            // Settings. Bump a generation counter; only the last scheduled
            // save (300ms after the final change) actually writes.
            static SAVE_GEN: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            // Subscribe to tab/active changes too, so the saved session
            // always matches what is on screen (open/close/switch/navigate).
            let _ = tabs_persist.read().len();
            let _ = *active_persist.read();
            // Subscribe to history too: recording a visit alone (link
            // click, no tab change) must still schedule a save, otherwise
            // History looked empty after a restart.
            let _ = h.read().len();
            // Bookmarks too: toggling one must reach data.json even when
            // no tab/settings/history change follows it.
            let _ = bookmarks_persist.read().len();
            let gen = SAVE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            spawn(async move {
                thread_sleep(std::time::Duration::from_millis(300)).await;
                if SAVE_GEN.load(std::sync::atomic::Ordering::Relaxed) != gen {
                    return;
                }
                persist_all(
                    s.read().clone(),
                    h.read().clone(),
                    tabs_persist.read().clone(),
                    *active_persist.read(),
                    bookmarks_persist.read().clone(),
                );
            });
        });
    }

    let wvs_for_activate = webviews.clone();
    let order_for_activate = recent_order.clone();
    let window_for_activate = window.clone();
    let settings_for_activate = settings;
    let activate_tab_state = move |target_id: usize, target_url: String| {
        debug_log(&format!("activate id={target_id} url={target_url}"));
        // Always trust the tab's current stored URL over the caller's
        // copy: render-time captures go stale after in-page navigation,
        // and recreating a WebView with a stale URL is exactly the
        // "YouTube became google.com again" bug.
        let target_url = tabs
            .read()
            .iter()
            .find(|t| t.id == target_id)
            .map(|t| t.url.clone())
            .unwrap_or(target_url);
        let win = window_for_activate.clone();
        let scale = win.scale_factor();
        let inner = win.inner_size().to_logical::<f64>(scale);
        let bounds = content_bounds(&settings_for_activate.read(), inner.width, inner.height);
        let max_wv = effective_live_limit(&settings_for_activate.read());

        if target_url.starts_with("about:") {
            // Destroy page WebViews while a DOM (about:) page is shown:
            // a retained native window anywhere above the DOM risks
            // swallowing every click in Settings. Returning to a page
            // reloads it from the HTTP cache (keep-alive still applies
            // between http tabs themselves).
            if target_url == "about:cookies" {
                // Keep (hidden) WebViews alive so the cookies page can
                // read/delete cookies through one of them; every other
                // about: page destroys them so nothing covers the DOM.
                for wv in wvs_for_activate.borrow().values() {
                    let _ = wv.set_visible(false);
                }
            } else {
                // Sleep, not close: the tabs stay (title + URL) and reload
                // from cache when reopened — only their live WebViews and
                // LRU queue slots go away.
                let gone: Vec<usize> = {
                    let mut map = wvs_for_activate.borrow_mut();
                    let keys: Vec<usize> = map.keys().copied().collect();
                    map.clear();
                    keys
                };
                order_for_activate.borrow_mut().clear();
                for t in tabs.write().iter_mut() {
                    if t.id != target_id && gone.contains(&t.id) {
                        t.hibernated = true;
                    }
                }
            }
            active_tab_id.set(target_id);
            address_input.set(target_url.clone());
            let title = match target_url.as_str() {
                "about:settings" => "Settings",
                "about:history" => "Browser history",
                "about:cookies" => "Cookies",
                "about:home" | "about:newtab" => "New Page",
                _ => "New Page",
            };
            for t in tabs.write().iter_mut() {
                if t.id == target_id {
                    t.url = target_url.clone();
                    t.title = title.to_string();
                    t.hibernated = false;
                }
            }
            return;
        }

        // Update UI state immediately (no lag)
        active_tab_id.set(target_id);
        address_input.set(target_url.clone());

        let mut hibernated_ids = Vec::new();
        {
            let mut map = wvs_for_activate.borrow_mut();
            let mut queue = order_for_activate.borrow_mut();

            for wv in map.values() {
                let _ = wv.set_visible(false);
            }
            queue.retain(|id| *id != target_id);
            queue.push_back(target_id);

            if let Some(wv) = map.get(&target_id) {
                let _ = wv.set_visible(true);
                let _ = wv.set_bounds(bounds);
            } else {
                // WebView doesn't exist yet — create it ASYNC to avoid UI lag
                let wvs_clone = wvs_for_activate.clone();
                let win_clone = win.clone();
                let url_clone = target_url.clone();
                let bounds_clone = bounds;
                let target_id_clone = target_id;
                let active_for_spawn = active_tab_id;
                let mut tabs_for_spawn = tabs;
                let queue_clone = order_for_activate.clone();
                let max_wv_clone = max_wv;
                // Site-data toggles are read at creation time: they apply
                // to pages created after the change (already-open pages
                // keep the mode they were created with).
                let cookies_on = settings_for_activate.read().cookies_enabled;
                let js_on = settings_for_activate.read().javascript_enabled;
                // Accessibility overrides baked into every new page's
                // init script (empty at defaults = one no-op script).
                let init_script = {
                    let g = settings_for_activate.read();
                    format!(
                        "{PAGE_STATE_SCRIPT}\n{}",
                        page_a11y_script(&page_a11y_css(&g))
                    )
                };
                let zoom_setup = {
                    let g = settings_for_activate.read();
                    if g.page_zoom_text_only {
                        1.0f64
                    } else {
                        (g.page_zoom_pct.clamp(50, 200) as f64) / 100.0
                    }
                };
                let ask_loc = settings_for_activate.read().ask_download_location;
                spawn(async move {
                    let nav_tab_id = target_id_clone;
                    // Shared persistent profile (see shared_webview_context):
                    // sign-ins/cookies saved in this browser stay saved.
                    // (Incognito pages below ignore the context, as before.)
                    // Async try_lock with brief retries — never block a
                    // build, but keep the shared profile when possible.
                    let mut ctx_guard = acquire_shared_webview_context().await;
                    let mut builder = match ctx_guard.as_deref_mut() {
                        Some(ctx) => WebViewBuilder::new_with_web_context(ctx),
                        None => WebViewBuilder::new(),
                    }
                            .with_url(&url_clone)
                            .with_devtools(false)
                            .with_bounds(bounds_clone)
                            .with_initialization_script(init_script)
                            .with_navigation_handler(move |nav_url: String| {
                                if let Ok(mut q) = NAV_EVENTS.lock() {
                                    q.push((nav_tab_id, nav_url));
                                }
                                true
                            });
                    // target=_blank / window.open links: wry has no default
                    // handler and BLOCKS them (clicked links looked dead).
                    // Deny the raw popup window and queue the URL instead —
                    // the poll loop opens it as a new tab.
                    builder = builder.with_new_window_req_handler(
                        |url: String, _features| {
                            if !url.trim().is_empty() && url != "about:blank" {
                                queue_new_tab_request(url);
                            }
                            NewWindowResponse::Deny
                        },
                    );
                    if !js_on {
                        builder = builder.with_javascript_disabled();
                    }
                    // Provider sign-in tabs (opened exactly on a provider
                    // login URL) get their OWN ephemeral session jar:
                    // several accounts of the same provider can then be
                    // signed in simultaneously (5 Microsoft, 10 Google…)
                    // without one tab's cookies clobbering another's, and
                    // a stale session from the shared browsing profile
                    // can never false-trigger completion detection.
                    // The collected profile (name/email/avatar) is what
                    // persists — as a manager account entry.
                    let isolated_signin = [
                        "Google",
                        "Microsoft",
                        "Apple",
                        "Firefox",
                        "Opera",
                        "GitHub",
                        "Discord",
                        "Steam",
                    ]
                    .iter()
                    .any(|p| provider_signin_url(p) == Some(url_clone.as_str()));
                    if isolated_signin || !cookies_on {
                        // Incognito: cookies/storage are ephemeral and
                        // discarded instead of written to the profile.
                        builder = builder.with_incognito(true);
                    }
                    // Downloads go to the configured folder (default:
                    // %USERPROFILE%\Downloads, de-duplicated name) and are
                    // recorded in the downloads registry as they happen.
                    let handler_private = isolated_signin || !cookies_on;
                    let handler_tab = target_id_clone;
                    let handler_ask = ask_loc;
                    builder = builder
                        .with_download_started_handler(
                            move |dl_url: String, suggested: &mut PathBuf| {
                                let current = suggested.clone();
                                if handler_ask {
                                    // Ask-before-saving: modal picker
                                    // prefilled with the deduped target.
                                    let target = download_target_path(&dl_url, &current);
                                    let fname = target
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    let picked = rfd::FileDialog::new()
                                        .set_directory(effective_download_dir())
                                        .set_file_name(&fname)
                                        .save_file();
                                    match picked {
                                        Some(p) => {
                                            *suggested = download_target_path(&dl_url, &p);
                                        }
                                        None => return false,
                                    }
                                } else {
                                    *suggested = download_target_path(&dl_url, &current);
                                }
                                queue_download_event(DownloadEvent::Started {
                                    url: dl_url.clone(),
                                    path: suggested.clone(),
                                    tab_id: handler_tab,
                                    private: handler_private,
                                });
                                true
                            },
                        )
                        .with_download_completed_handler(
                            move |dl_url: String, path: Option<PathBuf>, success: bool| {
                                queue_download_event(DownloadEvent::Completed {
                                    url: dl_url,
                                    path,
                                    success,
                                });
                            },
                        );
                    if let Ok(wv) = builder.build_as_child(&win_clone.window) {
                        debug_log(&format!("webview built id={target_id_clone}"));
                        // Only the currently active tab may keep (and load)
                        // a WebView. If the user already switched away,
                        // drop this one — the tab stays unloaded, showing
                        // just its domain until it becomes active.
                        let still_same_url = tabs_for_spawn
                            .read()
                            .iter()
                            .find(|t| t.id == target_id_clone)
                            .map(|t| t.url.clone())
                            == Some(url_clone.clone());
                        if *active_for_spawn.read() == target_id_clone && still_same_url {
                            let _ = wv.set_visible(true);
                            let _ = wv.zoom(zoom_setup);
                            // Keep-alive LRU: insert, then evict only the
                            // least recently used pages beyond the limit
                            // (previously every switch destroyed all other
                            // WebViews, forcing a full reload each time).
                            let removed: Vec<usize> = {
                                let mut map = wvs_clone.borrow_mut();
                                let mut queue = queue_clone.borrow_mut();
                                map.insert(target_id_clone, wv);
                                let mut removed = Vec::new();
                                while map.len() > max_wv_clone {
                                    if let Some(pos) =
                                        queue.iter().position(|id| *id != target_id_clone)
                                    {
                                        let old = queue.remove(pos).unwrap();
                                        if map.remove(&old).is_some() {
                                            removed.push(old);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                removed
                            };
                            if !removed.is_empty() {
                                for t in tabs_for_spawn.write().iter_mut() {
                                    if removed.contains(&t.id) {
                                        t.hibernated = true;
                                    }
                                }
                            }
                        }
                    }
                });
            }

            while map.len() > max_wv {
                if let Some(oldest_id) = queue.pop_front() {
                    if oldest_id != target_id && map.remove(&oldest_id).is_some() {
                        hibernated_ids.push(oldest_id);
                    }
                } else {
                    break;
                }
            }
        }

        for t in tabs.write().iter_mut() {
            if t.id == target_id {
                t.url = target_url.clone();
                t.hibernated = false;
            } else if hibernated_ids.contains(&t.id) {
                t.hibernated = true;
            }
        }
    };

    {
        let wvs = webviews.clone();
        let init_tab = activate_tab_state.clone();
        let boot_url_for_init = boot_url.clone();
        let mut boot_flag = boot_started;
        let tabs_for_init = tabs;
        use_effect(move || {
            // Run exactly once. Without this guard the effect re-ran on
            // every settings change (activate reads the settings signal),
            // and whenever the WebView map was empty — e.g. right after
            // opening Settings — it re-activated the boot tab, covering
            // the Settings DOM with a native WebView: buttons went dead.
            if *boot_flag.read() {
                return;
            }
            boot_flag.set(true);
            let tab_url = tabs_for_init
                .read()
                .iter()
                .find(|t| t.id == boot_active_id)
                .map(|t| t.url.clone())
                .unwrap_or_default();
            if wvs.borrow().is_empty() && tab_url == boot_url_for_init {
                // Defer the first WebView creation briefly so the shell
                // (tabs bar / address bar) paints and stays interactive
                // first. Creating a WebView blocks the UI thread while
                // WebView2 spins up its environment+controller (slow on
                // a cold start) — doing it in the boot effect made the
                // window sit blank/"not responding" before anything
                // even painted. The activate log now marks when the
                // deferred creation actually starts.
                let mut init_deferred = init_tab.clone();
                let deferred_url = boot_url_for_init.clone();
                spawn(async move {
                    thread_sleep(std::time::Duration::from_millis(120)).await;
                    init_deferred(boot_active_id, deferred_url);
                });
            }
        });
    }

    // Drains tabs returned from torn-off windows (shared static queue):
    // re-adds them to this (main) window and activates the last one.
    let receive_returned_tabs = {
        let mut tabs_recv = tabs;
        let mut next_recv = next_id;
        let mut activate_recv = activate_tab_state.clone();
        move || {
            for (url, title) in take_returning_tabs() {
                if let Some(existing) = tabs_recv
                    .read()
                    .iter()
                    .find(|t| t.url == url)
                    .cloned()
                {
                    activate_recv(existing.id, existing.url);
                    continue;
                }
                let id = *next_recv.read();
                next_recv.set(id + 1);
                tabs_recv.write().push(TabInfo {
                    id,
                    title,
                    url: url.clone(),
                    hibernated: false,
                    pinned: false,
                    muted: false,
                });
                activate_recv(id, url);
            }
        }
    };

    {
        let wvs = webviews.clone();
        let mut receive_focus = receive_returned_tabs.clone();
        let win_for_resize = window.clone();
        let settings_for_resize = settings;
        let mut width_for_resize = window_width;
        let mut height_for_resize = window_height;
        let mut ovf_for_resize = show_overflow_menu;
        let panel_store_resize = child_panel_store.clone();
        let panel_kind_resize = child_panel_kind.clone();
        let panel_hwnd_resize = child_panel_hwnd.clone();
        let tab_rect_resize = tab_ctx_rect.clone();
        use_wry_event_handler(move |event, _| {
            if let dioxus::desktop::tao::event::Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } = event {
                // A torn-off window was closed to return its tab here.
                receive_focus();
            } else if let dioxus::desktop::tao::event::Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } = event {
                let scale = win_for_resize.scale_factor();
                let inner = win_for_resize.inner_size().to_logical::<f64>(scale);
                width_for_resize.set(inner.width);
                height_for_resize.set(inner.height);
                // The floating overlay popup would end up at the old
                // spot after a resize — close just that menu. The
                // in-window child panel instead follows the new size:
                // repositioning it is one cheap set_bounds call.
                if *ovf_for_resize.read() {
                    ovf_for_resize.set(false);
                }
                {
                    let kind = *panel_kind_resize.borrow();
                    if kind != 0 {
                        if let Some(wv) = panel_store_resize.borrow().as_ref() {
                            let bounds = child_panel_bounds(
                                &settings_for_resize.read(),
                                inner.width,
                                inner.height,
                                kind,
                                tab_rect_resize.get(),
                            );
                            let _ = wv.set_bounds(bounds);
                            #[cfg(windows)]
                            raise_panel_hwnd(panel_hwnd_resize.get());
                        }
                    }
                }
                let bounds = content_bounds(
                    &settings_for_resize.read(),
                    inner.width,
                    inner.height,
                );
                let active_id = *active_tab_id.read();
                let active_url = tabs
                    .read()
                    .iter()
                    .find(|t| t.id == active_id)
                    .map(|t| t.url.clone())
                    .unwrap_or_default();
                if !active_url.starts_with("about:") {
                    if let Some(wv) = wvs.borrow().get(&active_id) {
                        let _ = wv.set_bounds(bounds);
                    }
                }
            }
        });
    }

    let navigate_to = {
        let wvs = webviews.clone();
        let mut ensure_open = activate_tab_state.clone();
        let mut settings_nav = settings;
        let mut history_push = history;
        move |raw_input: String| {
            let formatted_url = normalize_url_with_engine(&raw_input, &settings_nav.read().search_engine);
            // Recent searches feed (address results category): record
            // only true searches (not typed URLs), newest first, cap 20.
            {
                let eng = settings_nav.read().search_engine.clone();
                let q = raw_input.trim();
                if !q.is_empty() && formatted_url == eng.query_url(q) {
                    let mut w = settings_nav.write();
                    w.addr_recent_searches.retain(|x| x != q);
                    w.addr_recent_searches.insert(0, q.to_string());
                    w.addr_recent_searches.truncate(20);
                }
            }
            let title = extract_domain(&formatted_url);
            address_input.set(formatted_url.clone());

            let current_id = *active_tab_id.read();
            for tab in tabs.write().iter_mut() {
                if tab.id == current_id {
                    tab.url = formatted_url.clone();
                    tab.title = title.clone();
                    tab.hibernated = false;
                    break;
                }
            }

            if formatted_url.starts_with("about:") {
                ensure_open(current_id, formatted_url);
                return;
            }
            if formatted_url.starts_with("http://") || formatted_url.starts_with("https://") {
                record_local_history(&mut history_push, &formatted_url, &title);
                // Browser history: visits go to this device's history
                // above — nothing is mirrored into accounts anymore (that
                // also removes an accounts-file write on every navigation).
            }
            let exists = wvs.borrow().contains_key(&current_id);
            if exists {
                if let Some(wv) = wvs.borrow().get(&current_id) {
                    let _ = wv.load_url(&formatted_url);
                    let _ = wv.set_visible(true);
                }
            } else {
                ensure_open(current_id, formatted_url);
            }
        }
    };

    let add_tab = {
        let open_new = activate_tab_state.clone();
        let settings_add = settings;
        let tabs_add = tabs;
        move |url_opt: Option<String>| {
            let raw_default =
                url_opt.unwrap_or_else(|| settings_add.read().homepage.clone());
            // Normalize homepage too: users type "youtube.com", and a
            // schemeless URL made WebView creation fail (blank tab).
            let default_url = normalize_url_with_engine(
                &raw_default,
                &settings_add.read().search_engine,
            );
            // Built-in pages (Settings/History/Cookies) are singletons:
            // reopening one jumps to the existing tab instead of stacking
            // a fresh copy — a fresh Settings tab felt like the page
            // "reset" (and lost your place) every time Profile was opened.
            // about:home / about:newtab are NOT singletons: every "+"
            // click must add another home tab. Treating them as
            // singletons made the new-tab button work exactly once and
            // then just re-activate the already-open home tab.
            let singleton_about = matches!(
                default_url.as_str(),
                "about:settings" | "about:history" | "about:cookies"
            );
            if singleton_about {
                if let Some(existing) = tabs_add
                    .read()
                    .iter()
                    .find(|t| t.url == default_url)
                    .map(|t| t.id)
                {
                    let mut open_existing = open_new.clone();
                    spawn(async move {
                        open_existing(existing, default_url);
                    });
                    return;
                }
            }
            let id = *next_id.read();
            next_id.set(id + 1);
            let title = if default_url.starts_with("about:settings") {
                "Settings".to_string()
            } else if default_url.starts_with("about:history") {
                "Browser history".to_string()
            } else if default_url.starts_with("about:cookies") {
                "Cookies".to_string()
            } else {
                extract_domain(&default_url)
            };
            tabs.write().push(TabInfo {
                id,
                title,
                url: default_url.clone(),
                hibernated: false,
                pinned: false,
                muted: false,
            });
            debug_log(&format!("add_tab clicked -> new tab id={id} url={default_url}"));
            let mut open_new2 = open_new.clone();
            spawn(async move {
                open_new2(id, default_url);
            });
        }
    };

    // "Sign in with {provider}": opens the provider's official login
    // page as a normal tab in THIS window. Every click opens a NEW
    // sign-in tab (built incognito-isolated, see the tab builder), so
    // several accounts — including several of the SAME provider (e.g.
    // 5 Microsoft, 10 Google) — can be signed in simultaneously without
    // clobbering each other's session cookies. The poll loop watches
    // each tab's real URL; once a sign-in completes it navigates that
    // tab to the provider's profile page, snapshots the display
    // name/email/avatar, links a separate manager entry per account,
    // and closes the tab. The Accounts manager also offers a manual
    // "link" button for flows the detector misses.
    let open_provider_login = {
        let mut add_pv = add_tab.clone();
        let mut pending_pv = provider_pending_tabs;
        let tabs_pv = tabs;
        move |provider: String| {
            let Some(login_url) = provider_signin_url(&provider) else {
                debug_log(&format!("provider sign-in: unknown provider {provider}"));
                return;
            };
            add_pv(Some(login_url.to_string()));
            // add_tab pushes the new tab synchronously with the highest
            // id; remember it as a pending sign-in tab (stage 0). No
            // de-duplication by provider: parallel sign-ins of the same
            // provider are the whole point.
            // seen_login starts true: this tab IS on the provider's
            // login page right now (the poll's URL-change checks skip
            // the initial URL because tab.url already equals it).
            if let Some(new_id) = tabs_pv.read().iter().map(|t| t.id).max() {
                let mut w = pending_pv.write();
                if !w.iter().any(|e| e.0 == new_id) {
                    w.push((
                        new_id,
                        provider.clone(),
                        provider_login_like_url(login_url),
                        0,
                        0,
                    ));
                }
                debug_log(&format!(
                    "provider sign-in tab opened: {provider} tab={new_id}"
                ));
            }
        }
    };

    // Ctrl+H -> History tab (Firefox-style shortcut). A second native
    // wry-handler tracks Ctrl via ModifiersChanged and opens the
    // (singleton) about:history tab on a non-repeating H press.
    {
        let mut open_history_tab = add_tab.clone();
        let media_settings = settings;
        let media_wvs = webviews.clone();
        let media_active = active_tab_id;
        let mods_state: Rc<RefCell<dioxus::desktop::tao::keyboard::ModifiersState>> =
            Rc::new(RefCell::new(dioxus::desktop::tao::keyboard::ModifiersState::empty()));
        let mods_for_keys = mods_state.clone();
        use_wry_event_handler(move |event, _| {
            use dioxus::desktop::tao::event::ElementState;
            use dioxus::desktop::tao::keyboard::{KeyCode, ModifiersState};
            if let dioxus::desktop::tao::event::Event::WindowEvent {
                event: WindowEvent::ModifiersChanged(m),
                ..
            } = event
            {
                *mods_for_keys.borrow_mut() = *m;
            } else if let dioxus::desktop::tao::event::Event::WindowEvent {
                event: WindowEvent::KeyboardInput { event: key, .. },
                ..
            } = event
            {
                if key.physical_key == KeyCode::KeyH
                    && key.state == ElementState::Pressed
                    && !key.repeat
                    && mods_for_keys.borrow().contains(ModifiersState::CONTROL)
                {
                    debug_log("shortcut Ctrl+H -> History");
                    open_history_tab(Some("about:history".to_string()));
                } else if key.state == ElementState::Pressed
                    && !key.repeat
                    && media_settings.read().media_key_control
                {
                    // Media keys (Accessibility setting): drive the active
                    // page's media elements. Only runs on the key press
                    // itself — no timers, no polling.
                    let script = match key.physical_key {
                        KeyCode::MediaPlayPause => Some("document.querySelectorAll('video,audio').forEach(function(m){try{if(m.paused){m.play()}else{m.pause()}}catch(e){}})"),
                        KeyCode::MediaTrackNext => Some("document.querySelectorAll('video,audio').forEach(function(m){try{m.currentTime=Math.min((m.duration||1e9),(m.currentTime||0)+15)}catch(e){}})"),
                        KeyCode::MediaTrackPrevious => Some("document.querySelectorAll('video,audio').forEach(function(m){try{m.currentTime=Math.max(0,(m.currentTime||0)-15)}catch(e){}})"),
                        KeyCode::MediaStop => Some("document.querySelectorAll('video,audio').forEach(function(m){try{m.pause();m.currentTime=0}catch(e){}})"),
                        _ => None,
                    };
                    if let Some(s) = script {
                        if let Some(wv) = media_wvs.borrow().get(&*media_active.read()) {
                            let _ = wv.evaluate_script(s);
                        }
                    }
                }
            }
        });
    }

    // floating tear-off: move a tab into its own browser window, keeping
    // its page (URL + title) in the new window.
    let tear_off_tab = {
        let mut tabs_tear = tabs;
        let active_tear = active_tab_id;
        let wvs_tear = webviews.clone();
        let order_tear = recent_order.clone();
        let window_tear = window.clone();
        let mut activate_tear = activate_tab_state.clone();
        let mut next_id_tear = next_id;
        let settings_tear = settings;
        let is_detached_tear = initial_url.is_some();
        move |tab_id: usize, tab_url: String, tab_title: String| {
            let was_active = *active_tear.read() == tab_id;
            let mut updated = tabs_tear.read().clone();
            let Some(pos) = updated.iter().position(|t| t.id == tab_id) else {
                return;
            };
            updated.remove(pos);
            wvs_tear.borrow_mut().remove(&tab_id);
            order_tear.borrow_mut().retain(|id| *id != tab_id);

            if is_detached_tear && updated.is_empty() {
                // The only tab of a torn-off window was dragged away:
                // send it back to the main window and close this one
                // (floating "drag tab back"), page state included.
                queue_returning_tab(tab_url.clone(), tab_title.clone());
                tabs_tear.set(updated);
                window_tear.close();
                return;
            }

            if updated.is_empty() {
                // Never leave this window empty: replace with a fresh tab.
                let new_id = *next_id_tear.read();
                next_id_tear.set(new_id + 1);
                let replacement_url = settings_tear.read().homepage.clone();
                let replacement_title = extract_domain(&replacement_url);
                updated.push(TabInfo {
                    id: new_id,
                    title: replacement_title,
                    url: replacement_url.clone(),
                    hibernated: false,
                    pinned: false,
                    muted: false,
                });
                tabs_tear.set(updated);
                activate_tear(new_id, replacement_url);
            } else {
                let fallback = updated
                    .get(pos)
                    .cloned()
                    .or_else(|| updated.last().cloned());
                tabs_tear.set(updated);
                if was_active {
                    if let Some(fallback_tab) = fallback {
                        activate_tear(fallback_tab.id, fallback_tab.url);
                    }
                }
            }

            let window_title = if tab_title.trim().is_empty() {
                format!("{} - Void Browser", extract_domain(&tab_url))
            } else {
                format!("{} - Void Browser", tab_title)
            };
            let cfg = Config::new()
                .with_disable_context_menu(true)
                .with_custom_head(NO_CONTEXT_MENU_HEAD.to_string())
                .with_window(
                WindowBuilder::new()
                    .with_title(window_title)
                    .with_decorations(false)
                    .with_window_icon(app_window_icon())
                    .with_inner_size(LogicalSize::new(1100.0, 760.0)),
            );
            let dom = VirtualDom::new_with_props(
                DetachedTabWindow,
                DetachedTabWindowProps {
                    url: tab_url,
                    title: tab_title,
                },
            );
            let win = window_tear.clone();
            spawn(async move {
                let _created = win.new_window(dom, cfg).resolve().await;
            });
        }
    };

    let tabs_list = tabs.read().clone();
    let current_active_id = *active_tab_id.read();
    let current_url = tabs_list
        .iter()
        .find(|t| t.id == current_active_id)
        .map(|t| t.url.clone())
        .unwrap_or_default();
    // One settings guard for the whole prelude (was ~9 separate reads,
    // several cloning fields, on every render incl. drag ticks).
    let st_r = settings.read();
    let vertical_tabs = st_r.tabs_vertical;
    let compact_tabs = effective_compact(&st_r);
    let top_h = chrome_height(compact_tabs, vertical_tabs);
    let plasma = st_r.plasma_base;
    let win_w_pre = (*window_width.read()).max(480.0);
    let font_scale = effective_font_scale(&st_r, win_w_pre);
    let lang_now = ui_lang(&st_r);
    let mut root_class = String::from("fx-root");
    if plasma { root_class.push_str(" fx-plasma"); }
    if compact_tabs { root_class.push_str(" fx-compact"); }
    if vertical_tabs { root_class.push_str(" fx-vertical"); }
    if !effective_dark_mode(&st_r) { root_class.push_str(" fx-light"); }
    if !st_r.animations { root_class.push_str(" fx-no-animations"); }
    root_class.push_str(density_root_class(&st_r));
    if st_r.underline_links { root_class.push_str(" fx-underline-links"); }
    if st_r.smooth_scrolling { root_class.push_str(" fx-smooth-scroll"); }
    let accent = st_r.accent.clone();
    let accent_attr = if accent.is_empty() { "purple" } else { accent.as_str() };
    let (eff_accent, eff_accent2) = effective_accent(&st_r);
    let custom_bg = custom_bg_style(&st_r);
    let custom_accent_style = format!(
        "--accent: {eff_accent}; --accent2: {eff_accent2}; --sidebar-w: {:.0}px; {custom_bg}",
        sidebar_width(&st_r)
    );
    drop(st_r);
    // Address-results dropdown gate (cheap: a few flag reads, no
    // clones). The full item list is built in the nav bar block only
    // while this is true.
    let addr_drop_open = {
        let g = settings.read();
        let inp = address_input.read();
        let private_mode = !g.cookies_enabled;
        g.addr_suggestions
            && *addr_focused.read()
            && !inp.trim().is_empty()
            && *inp != current_url
            && (!private_mode || g.addr_sugg_private)
    };

    // Dynamic Firefox-style overflow:
    // 1) tabs shrink (CSS flex + narrow/icon modes below),
    // 2) once even the minimum tab width does not fit, the remaining tabs
    //    move behind the "…" button. The active tab is always kept visible.
    let win_w = (*window_width.read()).max(480.0);
    // Reserve space for the always-visible "+" button (and the "…" slot).
    let avail_for_tabs = (win_w - 84.0).max(160.0);
    let (visible_tabs, overflow_tabs, overflow_count) = if tabs_list.is_empty() {
        (Vec::new(), Vec::new(), 0usize)
    } else if vertical_tabs {
        // Vertical sidebar: every tab renders; the strip scrolls itself.
        (tabs_list.clone(), Vec::new(), 0usize)
    } else {
        let active_idx = tabs_list
            .iter()
            .position(|t| t.id == current_active_id)
            .unwrap_or(0);
        let drag_idx_now = drag_tab_id
            .read()
            .and_then(|drag_id| tabs_list.iter().position(|t| t.id == drag_id));
        let visible_idx =
            compute_visible_indices(tabs_list.len(), active_idx, drag_idx_now, win_w);
        let visible: Vec<TabInfo> =
            visible_idx.iter().map(|&i| tabs_list[i].clone()).collect();
        let count = tabs_list.len() - visible_idx.len();
        // The overflow LIST is only consumed while its menu is open —
        // cloning every hidden tab on every render (incl. drag ticks)
        // was wasted work. The "…" button gates on the count instead;
        // opening the menu re-renders and builds the list then.
        let overflow: Vec<TabInfo> = if *show_overflow_menu.read() {
            let visible_set: std::collections::HashSet<usize> =
                visible_idx.iter().copied().collect();
            tabs_list
                .iter()
                .enumerate()
                .filter(|(i, _)| !visible_set.contains(i))
                .map(|(_, t)| t.clone())
                .collect()
        } else {
            Vec::new()
        };
        (visible, overflow, count)
    };
    let approx_tab_w = if visible_tabs.is_empty() {
        200.0
    } else {
        avail_for_tabs / visible_tabs.len() as f64
    };
    let tab_mode_class = if vertical_tabs {
        ""
    } else if approx_tab_w < 72.0 {
        " icon-mode"
    } else if approx_tab_w < 118.0 {
        " narrow"
    } else {
        ""
    };
    // While dragging, the strip must not clip the dragged tab at its
    // edges (tear-off towards the nav bar / out of the sidebar) — the
    // .drag-active rule lifts the inner overflow only for the drag.
    let drag_active_class = if drag_tab_id.read().is_some() {
        " drag-active"
    } else {
        ""
    };
    let mut receive_for_mouse = receive_returned_tabs.clone();

    // Shared drag-move logic, called from BOTH the root element and the
    // dragged tab itself (the tab follows the cursor, so its own
    // mousemove keeps firing even if bubbling to the root is unreliable).
    let handle_drag_move = {
        let mut drag_id_h = drag_tab_id;
        let mut drag_start_h = drag_start;
        let mut drag_offset_h = drag_offset;
        let mut drag_moved_h = drag_moved;
        let mut tabs_h = tabs;
        let width_h = window_width;
        let active_h = active_tab_id;
        let settings_h = settings;
        let mut tear_h = tear_off_tab.clone();
        move |cur_x: f64, cur_y: f64| {
            let Some(drag_id) = *drag_id_h.read() else { return };
            let Some((start_x, start_y)) = *drag_start_h.read() else { return };
            let dx = cur_x - start_x;
            let dy = cur_y - start_y;
            // Reorder axis follows the strip orientation: horizontal tabs
            // reorder along X, vertical (sidebar) tabs along Y. Tear-off
            // is perpendicular out of the strip (down, or right when the
            // strip is on the left edge).
            let vertical_now = settings_h.read().tabs_vertical;
            let main_delta = if vertical_now { dy } else { dx };
            let tear_out = if vertical_now {
                dx > 120.0 && dx > dy.abs()
            } else {
                dy > 120.0 && dy > dx.abs()
            };
            if dx.abs() > 3.0 || dy.abs() > 3.0 {
                drag_moved_h.set(true);
            }
            drag_offset_h.set((dx, dy));

            // floating tear-off: only when dragged clearly out of the
            // tab strip — never during a mostly-along-strip drag
            // (a diagonal drag must reorder, not tear off).
            if tear_out {
                let torn = tabs_h
                    .read()
                    .iter()
                    .find(|t| t.id == drag_id)
                    .cloned();
                drag_id_h.set(None);
                drag_start_h.set(None);
                drag_offset_h.set((0.0, 0.0));
                if let Some(tab) = torn {
                    debug_log(&format!("drag tear-off id={} url={}", tab.id, tab.url));
                    tear_h(tab.id, tab.url, tab.title);
                }
                return;
            }

            // Horizontal reorder (floating): crossing the midpoint of
            // the neighbouring tab swaps places — in both directions.
            // drag_start shifts by exactly one slot, so the tab stays
            // under the cursor instead of jumping back.
            // Reorder operates on the *visible* strip order (the same
            // indices the renderer draws), so dragging the pinned active
            // tab across hidden overflow tabs still moves one visible
            // slot at a time. Hidden tabs keep their full-list slots.
            let win_w_now = (*width_h.read()).max(480.0);
            let compact_now = effective_compact(&settings_h.read());
            let active_now = *active_h.read();
            // Fast path: decide from a read-only borrow whether any slot
            // boundary is crossed. Most mousemove events are not — they
            // must not clone the tab list (String allocations per event).
            let crosses_boundary = {
                let g = tabs_h.read();
                if g.len() <= 1 || !g.iter().any(|t| t.id == drag_id) {
                    false
                } else {
                    let ai = g.iter().position(|t| t.id == active_now).unwrap_or(0);
                    let di = g.iter().position(|t| t.id == drag_id).unwrap_or(0);
                    let vis = if vertical_now {
                        (0..g.len()).collect::<Vec<usize>>()
                    } else {
                        compute_visible_indices(g.len(), ai, Some(di), win_w_now)
                    };
                    let slot = if vertical_now {
                        if compact_now { 36.0 } else { 42.0 }
                    } else {
                        estimate_slot_width(
                            win_w_now,
                            vis.len(),
                            vis.len() < g.len(),
                            compact_now,
                        )
                    };
                    main_delta.abs() > slot * 0.5
                        && vis
                            .iter()
                            .position(|&i| g[i].id == drag_id)
                            .map(|p| {
                                if main_delta > 0.0 { p + 1 < vis.len() } else { p > 0 }
                            })
                            .unwrap_or(false)
                }
            };
            if crosses_boundary {
                let mut list_work = tabs_h.read().clone();
                let mut origin_main = if vertical_now { start_y } else { start_x };
                let mut changed = false;
                loop {
                    let residual = if vertical_now {
                        cur_y - origin_main
                    } else {
                        cur_x - origin_main
                    };
                    let active_idx_now = list_work
                        .iter()
                        .position(|t| t.id == active_now)
                        .unwrap_or(0);
                    let drag_idx_now = list_work
                        .iter()
                        .position(|t| t.id == drag_id)
                        .unwrap_or(0);
                    let vis_idx = if vertical_now {
                        (0..list_work.len()).collect::<Vec<usize>>()
                    } else {
                        compute_visible_indices(
                            list_work.len(),
                            active_idx_now,
                            Some(drag_idx_now),
                            win_w_now,
                        )
                    };
                    let slot_w = if vertical_now {
                        if compact_now { 36.0 } else { 42.0 }
                    } else {
                        estimate_slot_width(
                            win_w_now,
                            vis_idx.len(),
                            vis_idx.len() < list_work.len(),
                            compact_now,
                        )
                    };
                    // floating midpoint rule: swap only once the cursor
                    // has crossed half of the neighbouring slot.
                    if residual.abs() <= slot_w * 0.5 {
                        break;
                    }
                    let Some(vis_pos) = vis_idx
                        .iter()
                        .position(|&i| list_work[i].id == drag_id)
                    else {
                        break;
                    };
                    let target_pos = if residual > 0.0 {
                        vis_pos + 1
                    } else {
                        vis_pos.saturating_sub(1)
                    };
                    if target_pos == vis_pos || target_pos >= vis_idx.len() {
                        break;
                    }
                    let mut vis_tabs: Vec<TabInfo> =
                        vis_idx.iter().map(|&i| list_work[i].clone()).collect();
                    vis_tabs.swap(vis_pos, target_pos);
                    for (slot_i, tab) in vis_idx.iter().zip(vis_tabs.iter()) {
                        list_work[*slot_i] = tab.clone();
                    }
                    origin_main += if residual > 0.0 { slot_w } else { -slot_w };
                    changed = true;
                }
                if changed {
                    debug_log(&format!("drag reorder id={drag_id} cur_x={cur_x:.0}"));
                    tabs_h.set(list_work);
                    if vertical_now {
                        drag_start_h.set(Some((start_x, origin_main)));
                        drag_offset_h.set((dx, cur_y - origin_main));
                    } else {
                        drag_start_h.set(Some((origin_main, start_y)));
                        drag_offset_h.set((cur_x - origin_main, dy));
                    }
                    drag_moved_h.set(true);
                }
            }
        }
    };
    let mut drag_move_root = handle_drag_move.clone();

    // OS-level poll loop: DOM mousemove/wheel proved unreliable in this
    // desktop runtime, so (a) tab dragging is driven by sampling the real
    // cursor position + left-button state, (b) the overflow list scroll
    // drag uses the same samples, (c) the active page title is fetched
    // from the WebView a few times per second (real tab titles, live),
    // and (d) the main window instantly picks up returned tabs.
    {
        let poll_drag_move_outer = handle_drag_move.clone();
        let poll_receive_outer = receive_returned_tabs.clone();
        let wvs_poll_outer = webviews.clone();
        let window_poll_outer = window.clone();
        let poll_returns = initial_url.is_none();
        let mut drag_id_poll = drag_tab_id;
        let mut drag_start_poll = drag_start;
        let mut drag_offset_poll = drag_offset;
        let mut scroll_poll = overflow_scroll;
        let mut tabs_poll = tabs;
        let active_poll = active_tab_id;
        let mut show_menu_poll = show_overflow_menu;
        let mut address_poll = address_input;
        let cookies_poll_outer = site_cookies;
        let download_poll_outer = download_note;
        let history_poll_outer = history;
        let downloads_poll_outer = downloads_list;
        let overlay_store_poll_outer = overlay_window_store.clone();
        let open_panel_poll_outer = open_child_panel.clone();
        let close_panel_poll_outer = close_child_panel.clone();
        let panel_store_poll_outer = child_panel_store.clone();
        let panel_kind_poll_outer = child_panel_kind.clone();
        let panel_hwnd_poll_outer = child_panel_hwnd.clone();
        let tab_rect_poll_outer = tab_ctx_rect.clone();
        let activate_poll_outer = activate_tab_state.clone();
        let add_poll_outer = add_tab.clone();
        let tear_poll_outer = tear_off_tab.clone();
        let section_poll_outer = settings_section;
        let is_main_poll = is_main_window;
        let acc_note_poll_outer = account_note;
        let accounts_poll_outer = accounts_data;
        let order_poll_outer = recent_order.clone();
        let settings_poll_outer = settings;
        let show_acc_poll_outer = show_account_menu;
        let show_dl_poll_outer = show_downloads_panel;
        let provider_pending_poll_outer = provider_pending_tabs;
        let width_poll_outer = window_width;
        let height_poll_outer = window_height;
        let home_now_poll_outer = home_now;
        let timer_rem_poll_outer = timer_remaining;
        let timer_run_poll_outer = timer_running;
        let addr_focus_poll_outer = addr_focused;
        let addr_trend_poll_outer = addr_trending;
        let home_search_poll_outer = home_search_draft;
        let home_remote_poll_outer = home_remote_sugg;
        let home_pic_poll_outer = home_pic_url;
        let home_weather_poll_outer = home_weather;
        let dl_btn_vis_poll_outer = downloads_btn_visible;
        let dl_btn_gen_poll_outer = downloads_btn_gen;
        let def_prompt_poll_outer = default_prompt_open;
        let def_text_poll_outer = default_check_text;
        let next_id_poll_outer = next_id;
        let bookmarks_poll_outer = bookmarks;
        let tab_ctx_poll_outer = tab_context_tab;
        use_future(move || {
            let mut drag_move_poll = poll_drag_move_outer.clone();
            let mut receive_poll = poll_receive_outer.clone();
            let wvs_poll = wvs_poll_outer.clone();
            let window_poll = window_poll_outer.clone();
            let mut cookies_poll = cookies_poll_outer;
            let mut download_poll = download_poll_outer;
            let mut history_poll = history_poll_outer;
            let mut downloads_poll = downloads_poll_outer;
            let overlay_store_poll = overlay_store_poll_outer.clone();
            let open_panel_poll = open_panel_poll_outer.clone();
            let close_panel_poll = close_panel_poll_outer.clone();
            let panel_store_poll = panel_store_poll_outer.clone();
            let panel_kind_poll = panel_kind_poll_outer.clone();
            let panel_hwnd_poll = panel_hwnd_poll_outer.clone();
            let tab_rect_poll = tab_rect_poll_outer.clone();
            let mut activate_poll = activate_poll_outer.clone();
            let mut add_poll = add_poll_outer.clone();
            let mut tear_poll = tear_poll_outer.clone();
            let mut section_poll = section_poll_outer;
            let is_main_poll = is_main_poll;
            let mut acc_note_poll = acc_note_poll_outer;
            let mut accounts_poll = accounts_poll_outer;
            let order_poll = order_poll_outer.clone();
            let mut settings_poll = settings_poll_outer;
            let mut acc_menu_poll = show_acc_poll_outer;
            let mut dl_panel_poll = show_dl_poll_outer;
            let mut provider_pending_poll = provider_pending_poll_outer;
            let width_poll = width_poll_outer;
            let height_poll = height_poll_outer;
            let mut home_now_poll = home_now_poll_outer;
            let mut timer_rem_poll = timer_rem_poll_outer;
            let mut timer_run_poll = timer_run_poll_outer;
            let addr_focus_poll = addr_focus_poll_outer;
            let mut addr_trend_poll = addr_trend_poll_outer;
            let home_search_poll = home_search_poll_outer;
            let mut home_remote_poll = home_remote_poll_outer;
            let mut home_pic_poll = home_pic_poll_outer;
            let mut home_weather_poll = home_weather_poll_outer;
            let mut dl_btn_vis_poll = dl_btn_vis_poll_outer;
            let mut dl_btn_gen_poll = dl_btn_gen_poll_outer;
            let mut def_prompt_poll = def_prompt_poll_outer;
            let mut def_text_poll = def_text_poll_outer;
            let mut next_id_poll = next_id_poll_outer;
            let mut bookmarks_poll = bookmarks_poll_outer;
            let mut tab_ctx_poll = tab_ctx_poll_outer;
            async move {
                ensure_mouse_hook();
                let mut next_title_poll = std::time::Instant::now();
                let mut next_cookie_poll = std::time::Instant::now();
                let mut next_ram_poll = std::time::Instant::now();
                let mut next_download_check = std::time::Instant::now();
                let mut next_download_stat = std::time::Instant::now();
                let mut last_panel_sig = String::new();
                let mut prev_dl_active = false;
                let mut last_home_sugg: Option<(String, std::time::Instant)> = None;
                let mut home_fetch_kicked = false;
                let mut was_tab_drag = false;
                let mut poll_drag_logged = false;
                let mut poll_scroll_logged = false;
                let mut last_polled_href = String::new();
                let mut last_poll_log = std::time::Instant::now();
                let mut last_rect_publish = std::time::Instant::now()
                    - std::time::Duration::from_millis(1000);
                let mut last_outer_poll: Option<(i32, i32)> = None;
                let mut last_panel_size: Option<(u32, u32)> = None;
                let mut was_any_menu_open = false;
                // New-batch poll locals: one-shot default check, trending
                // debounce, a11y fingerprint, home clock second.
                let mut default_checked = false;
                let mut last_trending: Option<(String, std::time::Instant)> = None;
                let mut last_a11y_fp = String::new();
                let mut last_home_sec = 0u64;
                loop {
                    // Publish this window's screen rect (wheel-hook filter),
                    // throttled: the window rarely moves, and querying it
                    // every 8-40ms is wasted IPC.
                    if last_rect_publish.elapsed() >= std::time::Duration::from_millis(250) {
                        last_rect_publish = std::time::Instant::now();
                        if let Ok(outer) = window_poll.window.outer_position() {
                            let inner = window_poll.window.inner_size();
                            set_app_window_rect(
                                outer.x,
                                outer.y,
                                outer.x + inner.width as i32,
                                outer.y + inner.height as i32,
                            );
                            // Main window moved while the floating
                            // tabs-overflow popup is open: the popup
                            // would float at the old spot — close just
                            // it. The in-window child panel is a child
                            // HWND: it follows the window by itself, so
                            // the account/Downloads panels stay open.
                            let cur_outer = (outer.x, outer.y);
                            if let Some(prev_outer) = last_outer_poll {
                                if prev_outer != cur_outer
                                    && (*show_menu_poll.read() || tab_ctx_poll.read().is_some())
                                {
                                    show_menu_poll.set(false);
                                    tab_ctx_poll.set(None);
                                    debug_log("window moved: overlay popup closed");
                                }
                            }
                            last_outer_poll = Some(cur_outer);
                            // Child panel follows window resizes: the
                            // wry Resized event can fire with a stale
                            // size (e.g. un-maximizing), so also check
                            // the settled size here — acts only when the
                            // size actually changed while panel is open.
                            {
                                let cur_size = (inner.width, inner.height);
                                if last_panel_size != Some(cur_size) {
                                    let first = last_panel_size.is_none();
                                    last_panel_size = Some(cur_size);
                                    if !first {
                                        let kind = *panel_kind_poll.borrow();
                                        if kind != 0 {
                                            if let Some(wv) =
                                                panel_store_poll.borrow().as_ref()
                                            {
                                                let scale =
                                                    window_poll.scale_factor().max(0.5);
                                                let st = settings_poll.read();
                                                let bounds = child_panel_bounds(
                                                    &st,
                                                    inner.width as f64 / scale,
                                                    inner.height as f64 / scale,
                                                    kind,
                                                    tab_rect_poll.get(),
                                                );
                                                drop(st);
                                                let _ = wv.set_bounds(bounds);
                                                #[cfg(windows)]
                                                raise_panel_hwnd(panel_hwnd_poll.get());
                                            }
                                        }
                                        // Same settled-size fix for the
                                        // active page WebView.
                                        {
                                            let scale =
                                                window_poll.scale_factor().max(0.5);
                                            let lw = inner.width as f64 / scale;
                                            let lh = inner.height as f64 / scale;
                                            let st = settings_poll.read();
                                            let pb = content_bounds(&st, lw, lh);
                                            drop(st);
                                            let active_id = *active_poll.read();
                                            let active_url = tabs_poll
                                                .read()
                                                .iter()
                                                .find(|t| t.id == active_id)
                                                .map(|t| t.url.clone())
                                                .unwrap_or_default();
                                            if !active_url.starts_with("about:") {
                                                if let Some(wv) =
                                                    wvs_poll.borrow().get(&active_id)
                                                {
                                                    let _ = wv.set_bounds(pb);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // While the panel is open, keep it above page
                        // WebViews created after it (new tabs, downloads
                        // navigating a DOM tab): one cheap SetWindowPos
                        // per 250ms tick, only while a panel is open.
                        // Self-heal a lost/stale HWND by recapturing it
                        // by the panel's current size.
                        if *panel_kind_poll.borrow() != 0 {
                            #[cfg(windows)]
                            {
                                let mut hwnd = panel_hwnd_poll.get();
                                if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
                                    let kind_now = *panel_kind_poll.borrow();
                                    let scale_now =
                                        window_poll.scale_factor().max(0.5);
                                    let (bw_now, bh_now): (f64, f64) =
                                        if kind_now == 1 {
                                            (312.0, 384.0)
                                        } else if kind_now == 4 {
                                            let r = tab_rect_poll.get();
                                            (r.2.max(200.0), r.3.max(120.0))
                                        } else {
                                            (404.0, 532.0)
                                        };
                                    let parent_now =
                                        tao_window_hwnd(&window_poll.window);
                                    if parent_now != 0 {
                                        hwnd = find_panel_hwnd(
                                            parent_now,
                                            (bw_now * scale_now).round() as i32,
                                            (bh_now * scale_now).round() as i32,
                                        );
                                        panel_hwnd_poll.set(hwnd);
                                        if hwnd != 0 {
                                            debug_log(
                                                "child panel hwnd recaptured",
                                            );
                                        }
                                    }
                                }
                                raise_panel_hwnd(hwnd);
                            }
                        }
                    }
                    // Apply wheel events captured by the low-level hook.
                    let wheel_sum: i32 = if let Ok(mut q) = WHEEL_EVENTS.lock() {
                        q.drain(..).map(|(d, _, _)| d).sum()
                    } else {
                        0
                    };
                    if wheel_sum != 0 && *show_menu_poll.read() {
                        let next = (*scroll_poll.read()
                            - (wheel_sum as f64 / 120.0) * 48.0)
                            .clamp(0.0, overflow_max_scroll());
                        scroll_poll.set(next);
                        debug_log(&format!("hook wheel sum={wheel_sum} scroll={next:.0}"));
                    }

                    // Forget pending sign-ins whose tab the user closed
                    // manually (otherwise the entry would linger forever
                    // and the manual Link button would target a dead tab).
                    if !provider_pending_poll.read().is_empty() {
                        let tab_ids: Vec<usize> =
                            tabs_poll.read().iter().map(|t| t.id).collect();
                        provider_pending_poll
                            .write()
                            .retain(|e| tab_ids.contains(&e.0));
                    }

                    // --- sync tab URLs with real WebView navigations ---
                    {
                        let nav_events: Vec<(usize, String)> =
                            if let Ok(mut q) = NAV_EVENTS.lock() {
                                std::mem::take(&mut *q)
                            } else {
                                Vec::new()
                            };
                        for (tid, nav_url) in nav_events {
                            if !nav_url.starts_with("http://")
                                && !nav_url.starts_with("https://")
                            {
                                continue;
                            }
                            let prev_url = tabs_poll
                                .read()
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.url.clone())
                                .unwrap_or_default();
                            if prev_url == nav_url {
                                continue;
                            }
                            let tab_title_now = tabs_poll
                                .read()
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.title.clone())
                                .unwrap_or_default();
                            for t in tabs_poll.write().iter_mut() {
                                if t.id == tid {
                                    t.url = nav_url.clone();
                                }
                            }
                            // Local history: real in-page/link navigations
                            // are the visits that matter (address-bar-only
                            // recording left History empty in practice).
                            record_local_history(&mut history_poll, &nav_url, &tab_title_now);
                            // Provider sign-in tab landed signed-in?
                            // URL rule first, then the session-cookie
                            // signal (covers landing pages that look the
                            // same signed-out, e.g. github.com/).
                            {
                                let done_prov = {
                                    let mut pend = provider_pending_poll.write();
                                    provider_pending_check(&mut pend, tid, &nav_url)
                                };
                                let done_prov = match done_prov {
                                    Some(p) => Some(p),
                                    None => {
                                        let prov_now = provider_pending_poll
                                            .read()
                                            .iter()
                                            .find(|e| e.0 == tid && e.3 == 0)
                                            .map(|e| e.1.clone());
                                        match prov_now {
                                            Some(p)
                                                if wvs_poll
                                                    .borrow()
                                                    .get(&tid)
                                                    .map(|wv| {
                                                        provider_session_cookie_present(wv, &p)
                                                    })
                                                    .unwrap_or(false) =>
                                            {
                                                debug_log(&format!(
                                                    "provider sign-in detected via session cookie: {p} tab={tid}"
                                                ));
                                                begin_provider_extract(
                                                    &mut provider_pending_poll.write(),
                                                    tid,
                                                )
                                            }
                                            _ => None,
                                        }
                                    }
                                };
                                if let Some(prov) = done_prov {
                                    // Sign-in detected: fetch the display
                                    // profile from the provider page before
                                    // linking/closing (poll finishes it).
                                    if let Some(wv) = wvs_poll.borrow().get(&tid) {
                                        if let Some(purl) = provider_profile_url(&prov) {
                                            let _ = wv.load_url(purl);
                                        }
                                    }
                                    debug_log(&format!(
                                        "provider profile fetch started: {prov} tab={tid}"
                                    ));
                                }
                            }
                            if *active_poll.read() == tid {
                                let cur_addr = address_poll.read().clone();
                                if cur_addr == prev_url || cur_addr == last_polled_href {
                                    address_poll.set(nav_url.clone());
                                }
                            }
                            last_polled_href = nav_url.clone();
                            debug_log(&format!("nav sync id={tid} url={nav_url}"));
                        }
                    }

                    // --- live page title for the active tab ---
                    if std::time::Instant::now() >= next_title_poll {
                        next_title_poll = std::time::Instant::now()
                            + std::time::Duration::from_millis(500);
                        let active_id = *active_poll.read();
                        let active_url = tabs_poll
                            .read()
                            .iter()
                            .find(|t| t.id == active_id)
                            .map(|t| t.url.clone())
                            .unwrap_or_default();
                        // --- new-batch hooks (all gated; zero cost idle) ---
                        // One-shot default-browser check at launch.
                        if !default_checked {
                            default_checked = true;
                            let (chk, prm) = {
                                let g = settings_poll.read();
                                (g.check_default_browser, g.default_browser_prompt)
                            };
                            // Registry read happens once, here only.
                            let is_def = void_is_default_browser();
                            def_text_poll.set(match is_def {
                                Some(true) => "Void Browser is the current default browser.".to_string(),
                                Some(false) => "Another app is the current default browser.".to_string(),
                                None => "Could not read the Windows default-browser setting.".to_string(),
                            });
                            if chk && prm && is_def == Some(false) {
                                def_prompt_poll.set(true);
                                open_panel_poll("defaultprompt");
                            }
                        }
                        // Home clock/timer: 1s tick only while the
                        // built-in home page is the active tab.
                        if active_url == "about:home" || active_url == "about:newtab" {
                            let sec = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            if sec != last_home_sec {
                                last_home_sec = sec;
                                home_now_poll.set(sec);
                                if *timer_run_poll.read() {
                                    let rem = *timer_rem_poll.read();
                                    if rem > 0 {
                                        timer_rem_poll.set(rem - 1);
                                    } else {
                                        timer_run_poll.set(false);
                                    }
                                }
                            }
                        }
                        // Trending suggestions: debounce + drain the
                        // background curl results (opt-in setting only).
                        {
                            let mut fresh: Option<(String, Vec<String>)> = None;
                            if let Ok(mut g) = TRENDING_RESULTS.lock() {
                                if let Some(pos) = g.iter().rposition(|(q, _)| {
                                    *q == *address_poll.read()
                                }) {
                                    fresh = Some(g.remove(pos));
                                }
                            }
                            if let Some((_, items)) = fresh {
                                addr_trend_poll.set(items);
                            }
                            if *addr_focus_poll.read() {
                                let q = address_poll.read().clone();
                                let (on, eng) = {
                                    let g = settings_poll.read();
                                    (
                                        g.addr_suggestions && g.addr_sugg_trending,
                                        g.search_engine.clone(),
                                    )
                                };
                                let due = match &last_trending {
                                    None => true,
                                    Some((pq, at)) => {
                                        *pq != q
                                            && at.elapsed()
                                                >= std::time::Duration::from_millis(700)
                                    }
                                };
                                if on && q.trim().len() >= 2 && due {
                                    last_trending =
                                        Some((q.clone(), std::time::Instant::now()));
                                    std::thread::spawn(move || {
                                        let items =
                                            fetch_trending_suggestions(&q, &eng);
                                        if let Ok(mut g2) = TRENDING_RESULTS.lock() {
                                            if g2.len() > 4 {
                                                g2.remove(0);
                                            }
                                            g2.push((q, items));
                                        }
                                    });
                                }
                            }
                        }
                        // Home (New Page) search: predicted queries like
                        // Google's autocomplete, fetched in the background
                        // (debounced) only while the home page is showing.
                        // No visited pages are ever put in this list.
                        {
                            let on_home = active_url == "about:home" || active_url == "about:newtab";
                            let hq = home_search_poll.read().clone();
                            if hq.trim().is_empty() {
                                if !home_remote_poll.read().is_empty() {
                                    home_remote_poll.set(Vec::new());
                                }
                            } else if on_home {
                                let mut fresh: Option<Vec<String>> = None;
                                if let Ok(mut g) = TRENDING_RESULTS.lock() {
                                    if let Some(pos) = g.iter().rposition(|(q, _)| *q == hq) {
                                        fresh = Some(g.remove(pos).1);
                                    }
                                }
                                if let Some(items) = fresh {
                                    home_remote_poll.set(items);
                                }
                                let (on, eng) = {
                                    let g = settings_poll.read();
                                    (
                                        g.addr_suggestions
                                            && (g.cookies_enabled || g.addr_sugg_private),
                                        g.search_engine.clone(),
                                    )
                                };
                                let due = match &last_home_sugg {
                                    None => true,
                                    Some((pq, at)) => {
                                        *pq != hq
                                            && at.elapsed()
                                                >= std::time::Duration::from_millis(500)
                                    }
                                };
                                if on && hq.trim().len() >= 2 && due {
                                    last_home_sugg =
                                        Some((hq.clone(), std::time::Instant::now()));
                                    std::thread::spawn(move || {
                                        let items = fetch_trending_suggestions(&hq, &eng);
                                        if let Ok(mut g2) = TRENDING_RESULTS.lock() {
                                            if g2.len() > 4 {
                                                g2.remove(0);
                                            }
                                            g2.push((hq, items));
                                        }
                                    });
                                }
                            }
                            // One-shot Wikimedia picture + weather fetch,
                            // only once the home page is actually shown.
                            if is_main_poll
                                && on_home
                                && !home_fetch_kicked
                                && !HOME_FETCH_STARTED.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                let want = {
                                    let g = settings_poll.read();
                                    g.widget_picture || g.widget_weather
                                };
                                if want {
                                    home_fetch_kicked = true;
                                    HOME_FETCH_STARTED
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                    std::thread::spawn(move || {
                                        let pic = fetch_wikimedia_potd();
                                        if let Ok(mut g) = HOME_FETCH_RESULTS.lock() {
                                            g.push(("pic".to_string(), pic));
                                        }
                                        let w = fetch_weather_stryi();
                                        if let Ok(mut g) = HOME_FETCH_RESULTS.lock() {
                                            g.push(("weather".to_string(), w));
                                        }
                                    });
                                }
                            }
                            if let Ok(mut g) = HOME_FETCH_RESULTS.lock() {
                                for (kind, payload) in g.drain(..) {
                                    if kind == "pic" && !payload.is_empty() {
                                        home_pic_poll.set(payload);
                                    } else if kind == "weather" && !payload.is_empty() {
                                        let parts: Vec<&str> = payload.split(',').collect();
                                        if parts.len() == 4 {
                                            if let (Ok(t), Ok(h), Ok(l), Ok(c)) = (
                                                parts[0].parse::<i32>(),
                                                parts[1].parse::<i32>(),
                                                parts[2].parse::<i32>(),
                                                parts[3].parse::<u32>(),
                                            ) {
                                                home_weather_poll.set(Some((t, h, l, c)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Accessibility overrides: fingerprint-gated, so
                        // a settings change applies once to the open
                        // page; unchanged = no script, no zoom call.
                        if !active_url.starts_with("about:")
                            && wvs_poll.borrow().contains_key(&active_id)
                        {
                            let (fp, css, zoom_f) = {
                                let g = settings_poll.read();
                                let fp = format!(
                                    "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                                    g.page_zoom_pct,
                                    g.page_zoom_text_only,
                                    g.page_font_family,
                                    g.page_font_size,
                                    g.contrast_mode,
                                    g.page_color_bg,
                                    g.page_color_text,
                                    g.page_color_link,
                                    g.underline_links,
                                    g.smooth_scrolling
                                );
                                let zf = if g.page_zoom_text_only {
                                    1.0f64
                                } else {
                                    (g.page_zoom_pct.clamp(50, 200) as f64) / 100.0
                                };
                                (fp, page_a11y_css(&g), zf)
                            };
                            if fp != last_a11y_fp {
                                last_a11y_fp = fp;
                                if let Some(wv) = wvs_poll.borrow().get(&active_id) {
                                    let _ = wv.evaluate_script(&page_a11y_script(&css));
                                    let _ = wv.zoom(zoom_f);
                                }
                            }
                        }
                        if !active_url.is_empty() && !active_url.starts_with("about:") {
                            if let Some(wv) = wvs_poll.borrow().get(&active_id) {
                                let _ = wv.evaluate_script_with_callback(TITLE_SCRIPT, move |raw| {
                                    if let Ok(mut slot) = TITLE_RESULT.lock() {
                                        *slot = Some((active_id, raw, String::new()));
                                    }
                                });
                            }
                        }
                        let drained = if let Ok(mut slot) = TITLE_RESULT.lock() {
                            slot.take()
                        } else {
                            None
                        };
                        if let Some((tid, raw, _expected)) = drained {
                            let trimmed = raw.trim();
                            let parsed = if trimmed.starts_with('"') {
                                serde_json::from_str::<String>(trimmed)
                                    .unwrap_or_else(|_| trimmed.trim_matches('"').to_string())
                            } else {
                                trimmed.trim_matches('"').to_string()
                            };
                            let parsed = parsed.trim().to_string();
                            let mut parts = parsed.splitn(2, '\n');
                            let page_title =
                                parts.next().unwrap_or("").trim().to_string();
                            let page_href =
                                parts.next().unwrap_or("").trim().to_string();
                            if !page_title.is_empty() {
                                for t in tabs_poll.write().iter_mut() {
                                    if t.id == tid && t.title != page_title {
                                        t.title = page_title.clone();
                                    }
                                }
                            }
                            // Sync the tab's real URL (in-page navigation,
                            // redirects, SPA routes) so re-activating the
                            // tab later recreates the *actual* page instead
                            // of the stale start URL.
                            if page_href.starts_with("http://")
                                || page_href.starts_with("https://")
                            {
                                let prev_url = {
                                    tabs_poll
                                        .read()
                                        .iter()
                                        .find(|t| t.id == tid)
                                        .map(|t| t.url.clone())
                                        .unwrap_or_default()
                                };
                                if prev_url != page_href {
                                    for t in tabs_poll.write().iter_mut() {
                                        if t.id == tid {
                                            t.url = page_href.clone();
                                        }
                                    }
                                    record_local_history(
                                        &mut history_poll,
                                        &page_href,
                                        &page_title,
                                    );
                                    {
                                        let done_prov = {
                                            let mut pend = provider_pending_poll.write();
                                            provider_pending_check(
                                                &mut pend,
                                                tid,
                                                &page_href,
                                            )
                                        };
                                        let done_prov = match done_prov {
                                            Some(p) => Some(p),
                                            None => {
                                                let prov_now = provider_pending_poll
                                                    .read()
                                                    .iter()
                                                    .find(|e| e.0 == tid && e.3 == 0)
                                                    .map(|e| e.1.clone());
                                                match prov_now {
                                                    Some(p)
                                                        if wvs_poll
                                                            .borrow()
                                                            .get(&tid)
                                                            .map(|wv| {
                                                                provider_session_cookie_present(
                                                                    wv, &p,
                                                                )
                                                            })
                                                            .unwrap_or(false) =>
                                                    {
                                                        begin_provider_extract(
                                                            &mut provider_pending_poll.write(),
                                                            tid,
                                                        )
                                                    }
                                                    _ => None,
                                                }
                                            }
                                        };
                                        if let Some(prov) = done_prov {
                                            debug_log(&format!(
                                                "provider sign-in auto-detected (title poll): {prov} tab={tid}"
                                            ));
                                            if let Some(wv) = wvs_poll.borrow().get(&tid) {
                                                if let Some(purl) =
                                                    provider_profile_url(&prov)
                                                {
                                                    let _ = wv.load_url(purl);
                                                }
                                            }
                                        }
                                    }
                                    if *active_poll.read() == tid {
                                        let cur_addr = address_poll.read().clone();
                                        if cur_addr == prev_url
                                            || cur_addr == last_polled_href
                                        {
                                            address_poll.set(page_href.clone());
                                        }
                                    }
                                }
                                last_polled_href = page_href;
                            }
                        }
                        // SPA sign-in flows (Discord/Steam) can complete
                        // without any URL change: while the ACTIVE tab is
                        // a pending sign-in tab, re-check its session
                        // cookie on this 500ms tick (names only). Runs
                        // only during a sign-in, never routinely.
                        {
                            let prov_now = provider_pending_poll
                                .read()
                                .iter()
                                .find(|e| e.0 == active_id && e.3 == 0)
                                .map(|e| e.1.clone());
                            if let Some(p) = prov_now {
                                // Don't fire while still sitting on the
                                // initial login URL: a session cookie from
                                // an earlier sign-in in this profile would
                                // otherwise close the tab instantly. Once
                                // the flow moves (credentials submitted,
                                // redirects), the cookie is decisive.
                                let login_url_p = provider_signin_url(&p).unwrap_or("");
                                let tab_url_now = tabs_poll
                                    .read()
                                    .iter()
                                    .find(|t| t.id == active_id)
                                    .map(|t| t.url.clone())
                                    .unwrap_or_default();
                                let signed_in = tab_url_now != login_url_p
                                    && wvs_poll
                                        .borrow()
                                        .get(&active_id)
                                        .map(|wv| provider_session_cookie_present(wv, &p))
                                        .unwrap_or(false);
                                if signed_in {
                                    debug_log(&format!(
                                        "provider sign-in detected via session cookie (periodic): {p} tab={active_id}"
                                    ));
                                    if begin_provider_extract(
                                        &mut provider_pending_poll.write(),
                                        active_id,
                                    )
                                    .is_some()
                                    {
                                        if let Some(wv) = wvs_poll.borrow().get(&active_id) {
                                            if let Some(purl) = provider_profile_url(&p) {
                                                let _ = wv.load_url(purl);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // --- provider profile fetch progression ---
                    // Only while a sign-in tab is in stage 1/2 (never
                    // routinely): stage 1 waits ~1.5s for the profile
                    // page to load, then snapshots it via
                    // evaluate_script_with_callback; stage 2 waits for
                    // the callback result. Deadlines finish the link
                    // without a profile rather than hanging the tab.
                    {
                        let has_extract = provider_pending_poll
                            .read()
                            .iter()
                            .any(|e| e.3 > 0);
                        if has_extract {
                            for (tid, raw) in drain_profile_results() {
                                let prof = parse_provider_profile(&raw);
                                let prov = {
                                    let mut pend = provider_pending_poll.write();
                                    match pend.iter().position(|e| e.0 == tid && e.3 > 0) {
                                        Some(pos) => Some(pend.remove(pos).1),
                                        None => None,
                                    }
                                };
                                if let Some(p) = prov {
                                    debug_log(&format!(
                                        "provider profile fetched: {p} tab={tid} name='{}' email='{}' avatar={}",
                                        prof.name,
                                        prof.email,
                                        !prof.avatar.is_empty()
                                    ));
                                    queue_overlay_command(OverlayCommand::ProviderDone(
                                        p,
                                        Some(tid),
                                        Some(prof),
                                    ));
                                }
                            }
                            let now_ms = now_millis();
                            let stage1_tabs: Vec<usize> = provider_pending_poll
                                .read()
                                .iter()
                                .filter(|e| e.3 == 1 && now_ms.saturating_sub(e.4) >= 1500)
                                .map(|e| e.0)
                                .collect();
                            for tid in stage1_tabs {
                                let sent = {
                                    let wvs_b = wvs_poll.borrow();
                                    match wvs_b.get(&tid) {
                                        Some(wv) => {
                                            let cap_tid = tid;
                                            wv.evaluate_script_with_callback(
                                                PROFILE_SCRIPT,
                                                move |raw| {
                                                    if let Ok(mut q) =
                                                        PROFILE_RESULTS.lock()
                                                    {
                                                        q.push((cap_tid, raw));
                                                    }
                                                },
                                            )
                                            .is_ok()
                                        }
                                        None => false,
                                    }
                                };
                                if sent {
                                    let mut pend = provider_pending_poll.write();
                                    if let Some(e) =
                                        pend.iter_mut().find(|e| e.0 == tid && e.3 == 1)
                                    {
                                        e.3 = 2;
                                        e.4 = now_millis();
                                    }
                                }
                            }
                            // Timeouts: stage 1 (page never loaded / tab
                            // asleep) 12s, stage 2 (callback never came) 7s.
                            let timed_out: Vec<ProviderPending> = {
                                let mut pend = provider_pending_poll.write();
                                let mut out = Vec::new();
                                let mut i = 0;
                                while i < pend.len() {
                                    let e = &pend[i];
                                    let expired = (e.3 == 1
                                        && now_ms.saturating_sub(e.4) > 12_000)
                                        || (e.3 == 2
                                            && now_ms.saturating_sub(e.4) > 7_000);
                                    if expired {
                                        out.push(pend.remove(i));
                                    } else {
                                        i += 1;
                                    }
                                }
                                out
                            };
                            for e in timed_out {
                                debug_log(&format!(
                                    "provider profile fetch timed out: {} tab={} stage={}",
                                    e.1, e.0, e.3
                                ));
                                queue_overlay_command(OverlayCommand::ProviderDone(
                                    e.1,
                                    Some(e.0),
                                    None,
                                ));
                            }
                        }
                    }

                    // --- overlay popup commands (menu selections) ---
                    {
                        let cmds = drain_overlay_commands();
                        if !cmds.is_empty() {
                            for cmd in cmds {
                                match cmd {
                                    OverlayCommand::ActivateTab(id) => {
                                        let url = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .map(|t| t.url.clone())
                                            .unwrap_or_default();
                                        activate_poll(id, url);
                                    }
                                    OverlayCommand::DetachTab(id) => {
                                        if let Some(t) = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .cloned()
                                        {
                                            tear_poll(t.id, t.url, t.title);
                                        }
                                    }
                                    OverlayCommand::NewTab => add_poll(None),
                                    OverlayCommand::OpenAbout(url, section) => {
                                        if let Some(s) = section {
                                            section_poll.set(s);
                                        }
                                        add_poll(Some(url));
                                    }
                                    OverlayCommand::AccountHistory => {
                                        // History is local-only now.
                                        add_poll(Some("about:history".to_string()));
                                    }
                                    OverlayCommand::ProviderDone(provider, signin_tab_id, profile) => {
                                        // Sign-in finished (profile snapshot
                                        // fetched when the flow allowed): link
                                        // it as its OWN manager entry — several
                                        // accounts per provider coexist; an
                                        // existing entry is reused only when
                                        // the fetched email matches it exactly.
                                        // LIGHT PATH: no tab switch, and the
                                        // encrypted save runs on a worker thread.
                                        if *section_poll.read() != 7 {
                                            section_poll.set(7);
                                        }
                                        let prof = profile.unwrap_or_default();
                                        let done_note =
                                            if !prof.email.is_empty() {
                                                format!(
                                                    "Signed in with {provider} ({}) ✓",
                                                    prof.email
                                                )
                                            } else if !prof.name.is_empty() {
                                                format!(
                                                    "Signed in with {provider}: {} ✓",
                                                    prof.name
                                                )
                                            } else {
                                                format!("Signed in with {provider} ✓")
                                            };
                                        let changed = {
                                            let mut w = accounts_poll.write();
                                            let mut changed_now = false;
                                            let existing_id =
                                                if !prof.email.is_empty() {
                                                    w.accounts
                                                        .iter()
                                                        .find(|a| {
                                                            a.provider == provider
                                                                && (a.email == prof.email
                                                                    || a.provider_subject
                                                                        == prof.email)
                                                        })
                                                        .map(|a| a.id)
                                                } else {
                                                    None
                                                };
                                            let target_id = match existing_id {
                                                Some(id) => {
                                                    if let Some(a) = w
                                                        .accounts
                                                        .iter_mut()
                                                        .find(|a| a.id == id)
                                                    {
                                                        if !prof.name.is_empty()
                                                            && a.name != prof.name
                                                        {
                                                            a.name = prof.name.clone();
                                                            changed_now = true;
                                                        }
                                                        if !prof.email.is_empty()
                                                            && a.email != prof.email
                                                        {
                                                            a.email = prof.email.clone();
                                                            changed_now = true;
                                                        }
                                                        if !prof.email.is_empty()
                                                            && a.provider_subject
                                                                != prof.email
                                                        {
                                                            a.provider_subject =
                                                                prof.email.clone();
                                                            changed_now = true;
                                                        }
                                                        // A user-uploaded avatar
                                                        // is never overwritten by
                                                        // the provider picture.
                                                        if !prof.avatar.is_empty()
                                                            && a.avatar_image.is_empty()
                                                        {
                                                            a.avatar_image =
                                                                prof.avatar.clone();
                                                            changed_now = true;
                                                        }
                                                    }
                                                    id
                                                }
                                                None => {
                                                    let mut new_id = std::time::SystemTime::now()
                                                        .duration_since(std::time::UNIX_EPOCH)
                                                        .map(|d| d.as_millis() as u64)
                                                        .unwrap_or(1);
                                                    while w.accounts.iter().any(|a| a.id == new_id) {
                                                        new_id += 1;
                                                    }
                                                    w.accounts.push(crate::data::AccountEntry {
                                                        id: new_id,
                                                        name: if prof.name.is_empty() {
                                                            format!("{provider} account")
                                                        } else {
                                                            prof.name.clone()
                                                        },
                                                        provider: provider.clone(),
                                                        email: prof.email.clone(),
                                                        avatar_image: prof.avatar.clone(),
                                                        password_hash: String::new(),
                                                        provider_subject: prof.email.clone(),
                                                    });
                                                    changed_now = true;
                                                    new_id
                                                }
                                            };
                                            if w.active_account_id != Some(target_id) {
                                                w.active_account_id = Some(target_id);
                                                changed_now = true;
                                            }
                                            changed_now
                                        };
                                        if changed && is_main_poll {
                                            let snap = accounts_poll.read().clone();
                                            std::thread::spawn(move || {
                                                crate::data::save_accounts(&snap);
                                            });
                                        }
                                        if *acc_note_poll.read() != done_note {
                                            acc_note_poll.set(done_note);
                                        }
                                        // Forget THIS pending sign-in only —
                                        // parallel sign-ins (incl. same
                                        // provider) keep running. Then close
                                        // its tab. Idempotent: duplicates
                                        // find nothing left to close.
                                        if let Some(tid) = signin_tab_id {
                                            provider_pending_poll
                                                .write()
                                                .retain(|e| e.0 != tid);
                                        }
                                        if let Some(tid) = signin_tab_id {
                                            let was_active = *active_poll.read() == tid;
                                            let next_tab: Option<(usize, String)> = {
                                                let mut w = tabs_poll.write();
                                                if w.len() > 1 {
                                                    w.retain(|t| t.id != tid);
                                                    w.last().map(|t| (t.id, t.url.clone()))
                                                } else {
                                                    None
                                                }
                                            };
                                            if next_tab.is_some() {
                                                wvs_poll.borrow_mut().remove(&tid);
                                                order_poll.borrow_mut().retain(|id| *id != tid);
                                                if was_active {
                                                    let (nid, nurl) = next_tab.unwrap();
                                                    activate_poll(nid, nurl);
                                                }
                                            }
                                            debug_log(&format!(
                                                "provider sign-in tab closed: {provider} tab={tid}"
                                            ));
                                        }
                                    }
                                    OverlayCommand::BeginExtract(tid) => {
                                        let started = begin_provider_extract(
                                            &mut provider_pending_poll.write(),
                                            tid,
                                        );
                                        if let Some(prov) = started {
                                            debug_log(&format!(
                                                "provider profile fetch started (manual): {prov} tab={tid}"
                                            ));
                                            if let Some(wv) = wvs_poll.borrow().get(&tid) {
                                                if let Some(purl) =
                                                    provider_profile_url(&prov)
                                                {
                                                    let _ = wv.load_url(purl);
                                                }
                                            }
                                        }
                                    }
                                    OverlayCommand::OpenDownloadsPanel => {
                                        // Floating overlay popup OVER the
                                        // page (page keeps full size; the
                                        // popup refreshes its list live).
                                        open_panel_poll("downloads");
                                        dl_panel_poll.set(true);
                                        acc_menu_poll.set(false);
                                    }
                                    OverlayCommand::RevealPath(path) => {
                                        reveal_in_explorer(&path);
                                    }
                                    OverlayCommand::DeleteDownload(path) => {
                                        let changed: bool;
                                        {
                                            let mut w = downloads_poll.write();
                                            changed = mark_download_deleted(&mut w, &path);
                                            if changed {
                                                let snap = w.clone();
                                                drop(w);
                                                if is_main_poll {
                                                    crate::data::save_downloads(&snap);
                                                }
                                            }
                                        }
                                        if changed {
                                            download_poll
                                                .set(format!("Deleted: {path}"));
                                        }
                                        // The Downloads popup reloads the
                                        // registry from disk, so the row
                                        // flips to "Deleted" live (and leaves
                                        // panel + config ~30s later).
                                    }
                                    OverlayCommand::TabNewRight(id) => {
                                        // Homepage tab inserted right after
                                        // the target (add_tab appends at
                                        // the end instead); the about-page
                                        // singletons keep their jump-to-
                                        // existing behaviour.
                                        let raw_default = settings_poll.read().homepage.clone();
                                        let engine = settings_poll.read().search_engine.clone();
                                        let url = normalize_url_with_engine(&raw_default, &engine);
                                        let singleton = matches!(
                                            url.as_str(),
                                            "about:settings" | "about:history" | "about:cookies"
                                        );
                                        let existing = if singleton {
                                            tabs_poll
                                                .read()
                                                .iter()
                                                .find(|t| t.url == url)
                                                .map(|t| t.id)
                                        } else {
                                            None
                                        };
                                        if let Some(existing_id) = existing {
                                            activate_poll(existing_id, url);
                                        } else {
                                            let new_id = *next_id_poll.read();
                                            next_id_poll.set(new_id + 1);
                                            let title = if url.starts_with("about:settings") {
                                                "Settings".to_string()
                                            } else if url.starts_with("about:history") {
                                                "Browser history".to_string()
                                            } else if url.starts_with("about:cookies") {
                                                "Cookies".to_string()
                                            } else {
                                                extract_domain(&url)
                                            };
                                            {
                                                let mut w = tabs_poll.write();
                                                let pos = w
                                                    .iter()
                                                    .position(|t| t.id == id)
                                                    .map(|p| p + 1)
                                                    .unwrap_or(w.len());
                                                w.insert(
                                                    pos,
                                                    TabInfo {
                                                        id: new_id,
                                                        title,
                                                        url: url.clone(),
                                                        hibernated: false,
                                                        pinned: false,
                                                        muted: false,
                                                    },
                                                );
                                            }
                                            activate_poll(new_id, url);
                                        }
                                    }
                                    OverlayCommand::TabDuplicate(id) => {
                                        let src = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .cloned();
                                        if let Some(src) = src {
                                            let new_id = *next_id_poll.read();
                                            next_id_poll.set(new_id + 1);
                                            {
                                                let mut w = tabs_poll.write();
                                                let pos = w
                                                    .iter()
                                                    .position(|t| t.id == id)
                                                    .map(|p| p + 1)
                                                    .unwrap_or(w.len());
                                                w.insert(
                                                    pos,
                                                    TabInfo {
                                                        id: new_id,
                                                        title: src.title.clone(),
                                                        url: src.url.clone(),
                                                        hibernated: false,
                                                        pinned: src.pinned,
                                                        muted: src.muted,
                                                    },
                                                );
                                            }
                                            activate_poll(new_id, src.url.clone());
                                        }
                                    }
                                    OverlayCommand::TabPinToggle(id) => {
                                        let mut w = tabs_poll.write();
                                        if let Some(pos) = w.iter().position(|t| t.id == id) {
                                            let mut t = w.remove(pos);
                                            t.pinned = !t.pinned;
                                            // Pinned tabs park at the front:
                                            // pinning and unpinning both land
                                            // right behind the pinned group.
                                            let insert_at =
                                                w.iter().filter(|x| x.pinned).count().min(w.len());
                                            w.insert(insert_at, t);
                                        }
                                    }
                                    OverlayCommand::TabBookmarkToggle(id) => {
                                        let tab_now = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .map(|t| (t.title.clone(), t.url.clone()));
                                        if let Some((title, url)) = tab_now {
                                            if url.starts_with("http://")
                                                || url.starts_with("https://")
                                            {
                                                let mut b = bookmarks_poll.write();
                                                if let Some(pos) =
                                                    b.iter().position(|x| x.url == url)
                                                {
                                                    b.remove(pos);
                                                } else {
                                                    b.push(BookmarkEntry { title, url });
                                                }
                                            }
                                        }
                                    }
                                    OverlayCommand::TabReload(id) => {
                                        if let Some(wv) = wvs_poll.borrow().get(&id) {
                                            let _ = wv.evaluate_script("location.reload()");
                                        } else if let Some(url) = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .map(|t| t.url.clone())
                                        {
                                            // No live page (hibernated): activating
                                            // loads it fresh — same effect.
                                            activate_poll(id, url);
                                        }
                                    }
                                    OverlayCommand::TabMuteToggle(id) => {
                                        let new_muted = {
                                            let mut w = tabs_poll.write();
                                            match w.iter_mut().find(|t| t.id == id) {
                                                Some(t) => {
                                                    t.muted = !t.muted;
                                                    Some(t.muted)
                                                }
                                                None => None,
                                            }
                                        };
                                        if let Some(muted_now) = new_muted {
                                            if let Some(wv) = wvs_poll.borrow().get(&id) {
                                                // The localStorage flag is what
                                                // the page-state script enforces
                                                // on every load/tick, so the mute
                                                // survives hibernation; also apply
                                                // to already-playing media now.
                                                let script = if muted_now {
                                                    "(()=>{try{localStorage.setItem(\"__void_muted_\"+location.href,\"1\");document.querySelectorAll('video,audio').forEach(m=>m.muted=true)}catch(e){}})()"
                                                } else {
                                                    "(()=>{try{localStorage.setItem(\"__void_muted_\"+location.href,\"0\");document.querySelectorAll('video,audio').forEach(m=>m.muted=false)}catch(e){}})()"
                                                };
                                                let _ = wv.evaluate_script(script);
                                            }
                                        }
                                    }
                                    OverlayCommand::TabOpenWindow(id) => {
                                        if let Some(t) = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .cloned()
                                        {
                                            tear_poll(t.id, t.url, t.title);
                                        }
                                    }
                                    OverlayCommand::TabClose(id) => {
                                        let active_now = *active_poll.read();
                                        let mut fallback: Option<(usize, String)> = None;
                                        let mut removed: Vec<usize> = Vec::new();
                                        {
                                            let mut w = tabs_poll.write();
                                            if let Some(pos) =
                                                w.iter().position(|t| t.id == id)
                                            {
                                                removed = retain_tabs(&mut w, |t| t.id != id);
                                                fallback = w
                                                    .get(pos)
                                                    .cloned()
                                                    .or_else(|| w.last().cloned())
                                                    .map(|t| (t.id, t.url.clone()));
                                            }
                                        }
                                        if !removed.is_empty() {
                                            let touched = {
                                                let mut dl = downloads_poll.write();
                                                purge_private_downloads(
                                                    &mut dl,
                                                    &removed,
                                                    settings_poll.read().delete_private_downloads,
                                                )
                                            };
                                            if touched && is_main_poll {
                                                let snap = downloads_poll.read().clone();
                                                std::thread::spawn(move || {
                                                    crate::data::save_downloads(&snap);
                                                });
                                            }
                                            for rid in &removed {
                                                wvs_poll.borrow_mut().remove(rid);
                                            }
                                            order_poll
                                                .borrow_mut()
                                                .retain(|x| !removed.contains(x));
                                            if active_now == id {
                                                if let Some((fid, furl)) = fallback {
                                                    activate_poll(fid, furl);
                                                } else {
                                                    // Last tab closed: like
                                                    // Chrome, the window goes.
                                                    window_poll.close();
                                                }
                                            }
                                        }
                                    }
                                    OverlayCommand::TabCloseOthers(id) => {
                                        let active_now = *active_poll.read();
                                        let target_url = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .map(|t| t.url.clone());
                                        if let Some(target_url) = target_url {
                                            let removed: Vec<usize>;
                                            {
                                                let mut w = tabs_poll.write();
                                                removed = retain_tabs(&mut w, |t| {
                                                    t.id == id || t.pinned
                                                });
                                            }
                                            if !removed.is_empty() {
                                                let touched = {
                                                    let mut dl = downloads_poll.write();
                                                    purge_private_downloads(
                                                        &mut dl,
                                                        &removed,
                                                        settings_poll.read().delete_private_downloads,
                                                    )
                                                };
                                                if touched && is_main_poll {
                                                    let snap = downloads_poll.read().clone();
                                                    std::thread::spawn(move || {
                                                        crate::data::save_downloads(&snap);
                                                    });
                                                }
                                                for rid in &removed {
                                                    wvs_poll.borrow_mut().remove(rid);
                                                }
                                                order_poll
                                                    .borrow_mut()
                                                    .retain(|x| !removed.contains(x));
                                                if active_now != id && removed.contains(&active_now) {
                                                    activate_poll(id, target_url);
                                                }
                                            }
                                        }
                                    }
                                    OverlayCommand::TabCloseRight(id) => {
                                        let active_now = *active_poll.read();
                                        let target_url = tabs_poll
                                            .read()
                                            .iter()
                                            .find(|t| t.id == id)
                                            .map(|t| t.url.clone());
                                        // Keep everything up to the target
                                        // plus any pinned tab (those park at
                                        // the front, but stay safe anyway).
                                        let keep_ids: Vec<usize> = {
                                            let r = tabs_poll.read();
                                            match r.iter().position(|t| t.id == id) {
                                                Some(p) => r
                                                    .iter()
                                                    .enumerate()
                                                    .filter(|(i, t)| *i <= p || t.pinned)
                                                    .map(|(_, t)| t.id)
                                                    .collect(),
                                                None => Vec::new(),
                                            }
                                        };
                                        if let Some(target_url) = target_url {
                                            let removed: Vec<usize>;
                                            {
                                                let mut w = tabs_poll.write();
                                                removed = retain_tabs(&mut w, |t| {
                                                    keep_ids.contains(&t.id)
                                                });
                                            }
                                            if !removed.is_empty() {
                                                let touched = {
                                                    let mut dl = downloads_poll.write();
                                                    purge_private_downloads(
                                                        &mut dl,
                                                        &removed,
                                                        settings_poll.read().delete_private_downloads,
                                                    )
                                                };
                                                if touched && is_main_poll {
                                                    let snap = downloads_poll.read().clone();
                                                    std::thread::spawn(move || {
                                                        crate::data::save_downloads(&snap);
                                                    });
                                                }
                                                for rid in &removed {
                                                    wvs_poll.borrow_mut().remove(rid);
                                                }
                                                order_poll
                                                    .borrow_mut()
                                                    .retain(|x| !removed.contains(x));
                                                if active_now != id && removed.contains(&active_now) {
                                                    activate_poll(id, target_url);
                                                }
                                            }
                                        }
                                    }
                                    OverlayCommand::Close => {
                                        dl_panel_poll.set(false);
                                    }
                                    OverlayCommand::ClosePanel => {
                                        // Child panel X: flags clear here
                                        // (acc flag is cleared after the
                                        // drain below); the guard further
                                        // down hides the panel itself.
                                        dl_panel_poll.set(false);
                                        if *panel_kind_poll.borrow() == 3 {
                                            def_prompt_poll.set(false);
                                        }
                                    }
                                    OverlayCommand::DefaultPromptDontRemind => {
                                        def_prompt_poll.set(false);
                                        {
                                            let mut w = settings_poll.write();
                                            w.check_default_browser = false;
                                            w.default_browser_prompt = false;
                                        }
                                        def_text_poll.set("Reminders turned off — the periodic check is now disabled.".to_string());
                                        debug_log("default-browser prompt: don't remind again");
                                    }
                                }
                            }
                            show_menu_poll.set(false);
                            acc_menu_poll.set(false);
                            tab_ctx_poll.set(None);
                        }
                        // Tab context menu whose tab vanished through
                        // another path (its own close button, Ctrl+W,
                        // tear-off…): drop the stale target so the
                        // guard below closes the popup.
                        let ctx_id = *tab_ctx_poll.read();
                        if let Some(cid) = ctx_id {
                            if !tabs_poll.read().iter().any(|t| t.id == cid) {
                                tab_ctx_poll.set(None);
                            }
                        }
                        // Menu closed (any path) -> popup window must go.
                        // (The Downloads panel sets its own flag so it is
                        // not closed by this guard.)
                        if !*show_menu_poll.read()
                            && !*acc_menu_poll.read()
                            && !*dl_panel_poll.read()
                            && tab_ctx_poll.read().is_none()
                            && !(*panel_kind_poll.borrow() == 3 && *def_prompt_poll.read())
                        {
                            if let Some(ctx) = overlay_store_poll.borrow_mut().take() {
                                ctx.close();
                            }
                            // In-window child panel: hide (cheap no-op
                            // when already hidden via the kind cell).
                            close_panel_poll();
                        }
                    }

                    // --- RAM budget: hibernate longest-background pages ---
                    // Runs about once a second. Activation-time eviction
                    // handles the common path; this covers lowering the
                    // budget in Settings while pages stay loaded. The
                    // visible page is never hibernated (Firefox-style).
                    if std::time::Instant::now() >= next_ram_poll {
                        next_ram_poll = std::time::Instant::now()
                            + std::time::Duration::from_millis(1000);
                        let limit = effective_live_limit(&settings_poll.read());
                        let active_now = *active_poll.read();
                        loop {
                            let victim = {
                                let map = wvs_poll.borrow();
                                if map.len() <= limit {
                                    None
                                } else {
                                    // Longest-background first (LRU queue); if the
                                    // queue lost track of a page, fall back to any
                                    // background page so the budget still holds.
                                    let queued = order_poll
                                        .borrow()
                                        .iter()
                                        .copied()
                                        .find(|id| *id != active_now && map.contains_key(id));
                                    queued.or_else(|| {
                                        map.keys().copied().find(|id| *id != active_now)
                                    })
                                }
                            };
                            match victim {
                                Some(vid) => {
                                    // Sleep, not close: drop only the live WebView
                                    // (no rendering/RAM); the tab entry (title+URL)
                                    // stays and reloads from cache when reopened.
                                    // Keep the LRU queue in sync too.
                                    {
                                        let mut q = order_poll.borrow_mut();
                                        while let Some(pos) =
                                            q.iter().position(|id| *id == vid)
                                        {
                                            q.remove(pos);
                                        }
                                    }
                                    wvs_poll.borrow_mut().remove(&vid);
                                    for t in tabs_poll.write().iter_mut() {
                                        if t.id == vid {
                                            t.hibernated = true;
                                        }
                                    }
                                    debug_log(&format!(
                                        "ram budget: hibernated longest-background tab {vid} (limit {limit})"
                                    ));
                                }
                                None => break,
                            }
                        }
                    }

                    // --- downloads from the WebView handlers ---
                    // Real lifecycle events only: apply to the registry,
                    // persist downloads.json, and mirror a short note.
                    // Main window only: it owns downloads.json; torn-off
                    // windows must not steal the shared event queue.
                    if is_main_poll {
                        let events = drain_download_events();
                        if !events.is_empty() {
                            let mut last_note: Option<String> = None;
                            let mut saw_started = false;
                            {
                                let mut w = downloads_poll.write();
                                for ev in &events {
                                    apply_download_event(&mut w, ev);
                                    last_note = Some(match ev {
                                        DownloadEvent::Started { url, path, .. } => {
                                            saw_started = true;
                                            spawn_download_total_probe(
                                                url.clone(),
                                                path.to_string_lossy().into_owned(),
                                            );
                                            format!(
                                                "Downloading: {}",
                                                download_file_name(Some(path), "")
                                            )
                                        }
                                        DownloadEvent::Completed {
                                            url,
                                            path,
                                            success,
                                        } => {
                                            let name =
                                                download_file_name(path.as_ref(), url);
                                            if *success {
                                                format!("Downloaded: {name}")
                                            } else {
                                                format!("Download failed: {name}")
                                            }
                                        }
                                    });
                                }
                                let snap = w.clone();
                                drop(w);
                                crate::data::save_downloads(&snap);
                            }
                            if let Some(note) = last_note {
                                if *download_poll.read() != note {
                                    download_poll.set(note);
                                }
                            }
                            // A download just started: open the in-window
                            // Downloads child panel (live progress bars)
                            // OVER the page, like a download shelf. The
                            // page keeps its full size underneath; the
                            // poll pushes updates only on real changes.
                            // Close: X/outside click/toggle button.
                            if saw_started {
                                acc_menu_poll.set(false);
                                open_panel_poll("downloads");
                                dl_panel_poll.set(true);
                            }
                        }
                    }

                    // --- new-window (target=_blank / window.open) tabs ---
                    if is_main_poll {
                        let reqs = drain_new_tab_requests();
                        for u in reqs {
                            if u.trim().is_empty() || u == "about:blank" {
                                continue;
                            }
                            let engine = settings_poll.read().search_engine.clone();
                            let norm = normalize_url_with_engine(&u, &engine);
                            record_local_history(&mut history_poll, &norm, "");
                            add_poll(Some(norm));
                        }
                    }

                    // --- live download sizes (every ~700ms, active only) ---
                    // One stat() per in-flight download: cheap, and it is
                    // what makes the panel/progress status move in real
                    // time without busy-looping. Totals land here too.
                    if is_main_poll && std::time::Instant::now() >= next_download_stat {
                        next_download_stat = std::time::Instant::now()
                            + std::time::Duration::from_millis(700);
                        let totals: Vec<(String, u64)> =
                            if let Ok(mut q) = DOWNLOAD_TOTALS.lock() {
                                std::mem::take(&mut *q)
                            } else {
                                Vec::new()
                            };
                        let has_active = downloads_poll
                            .read()
                            .iter()
                            .any(|r| r.status == "downloading");
                        // Downloads nav button lifecycle: appears while
                        // anything downloads, hides ~90s after the last
                        // download finishes (one-shot timer, gen-guarded).
                        if has_active && !*dl_btn_vis_poll.read() {
                            dl_btn_vis_poll.set(true);
                        }
                        if prev_dl_active && !has_active {
                            let gen = *dl_btn_gen_poll.read() + 1;
                            dl_btn_gen_poll.set(gen);
                            spawn(async move {
                                thread_sleep(std::time::Duration::from_secs(90)).await;
                                if *dl_btn_gen_poll.read() == gen {
                                    dl_btn_vis_poll.set(false);
                                }
                            });
                        }
                        prev_dl_active = has_active;
                        if has_active || !totals.is_empty() {
                            // Size-only changes update the panel live but
                            // are NOT persisted every 700ms (full registry
                            // rewrite per tick during a big download); the
                            // Completed event persists the final size, and
                            // an interrupted download is marked failed on
                            // load anyway. Only a newly known total (or a
                            // rectified status) is worth a write.
                            let mut persist = false;
                            {
                                let mut w = downloads_poll.write();
                                for rec in w.iter_mut() {
                                    if rec.status == "downloading"
                                        && !rec.path.trim().is_empty()
                                    {
                                        if let Ok(md) =
                                            std::fs::metadata(&rec.path)
                                        {
                                            if md.len() != rec.size_bytes {
                                                rec.size_bytes = md.len();
                                            }
                                        }
                                    }
                                }
                                for (p, t) in &totals {
                                    if let Some(rec) =
                                        w.iter_mut().find(|r| &r.path == p)
                                    {
                                        if rec.total_bytes != *t {
                                            rec.total_bytes = *t;
                                            persist = true;
                                        }
                                    }
                                }
                                if persist {
                                    let snap = w.clone();
                                    drop(w);
                                    crate::data::save_downloads(&snap);
                                }
                            }
                        }
                        // Push live progress into the open child
                        // Downloads panel — only when something actually
                        // changed (signature compare), so an open panel
                        // costs nothing while idle and the page WebView
                        // is never touched (no resize/reload).
                        if *dl_panel_poll.read() {
                            let recs = downloads_poll.read();
                            let sig = recs
                                .iter()
                                .map(|r| {
                                    format!(
                                        "{}|{}|{}|{}",
                                        r.path, r.status, r.size_bytes, r.total_bytes
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            if sig != last_panel_sig {
                                last_panel_sig = sig;
                                let inner = panel_inner_downloads(&recs, ui_lang(&settings_poll.read()));
                                drop(recs);
                                if let Some(wv) = panel_store_poll.borrow().as_ref() {
                                    let _ =
                                        wv.evaluate_script(&panel_set_inner_js(&inner));
                                }
                            }
                        }
                    }

                    // --- downloads housekeeping (every ~10s) ---
                    // A completed file removed in Explorer flips to
                    // "deleted"; deleted records leave the panel + config
                    // ~30s after that. 10s cadence (+8s worst detection
                    // delay vs the 30s grace) keeps idle stat syscalls
                    // negligible instead of ~100/s over a long history.
                    if is_main_poll && std::time::Instant::now() >= next_download_check {
                        next_download_check = std::time::Instant::now()
                            + std::time::Duration::from_millis(10000);
                        let now = now_secs();
                        let mut changed = false;
                        let needs_check = downloads_poll
                            .read()
                            .iter()
                            .any(|r| r.status == "done" || r.deleted_ts > 0);
                        if needs_check {
                            let mut w = downloads_poll.write();
                            for rec in w.iter_mut() {
                                if rec.status == "done"
                                    && !rec.path.trim().is_empty()
                                    && !std::path::Path::new(&rec.path).exists()
                                {
                                    rec.status = "deleted".to_string();
                                    rec.deleted_ts = now;
                                    changed = true;
                                }
                            }
                            let before = w.len();
                            w.retain(|r| {
                                !(r.deleted_ts > 0 && now.saturating_sub(r.deleted_ts) >= 30)
                            });
                            if w.len() != before {
                                changed = true;
                            }
                            if changed {
                                let snap = w.clone();
                                drop(w);
                                crate::data::save_downloads(&snap);
                            }
                        }
                    }

                    // --- cookie snapshot (throttled, only when shown) ---
                    // site_cookies is displayed only by the Cookies page
                    // and the Settings preview (both also have explicit
                    // Refresh buttons), so rebuilding it (WebView2 IPC +
                    // stringifying every cookie incl. values) every 2s
                    // while browsing normal pages was pure waste.
                    if std::time::Instant::now() >= next_cookie_poll {
                        next_cookie_poll = std::time::Instant::now()
                            + std::time::Duration::from_millis(2000);
                        let want_cookies = {
                            let act = *active_poll.read();
                            tabs_poll
                                .read()
                                .iter()
                                .find(|t| t.id == act)
                                .map(|t| {
                                    t.url.starts_with("about:cookies")
                                        || t.url.starts_with("about:settings")
                                })
                                .unwrap_or(false)
                        };
                        // Skip when no WebView exists (e.g. a DOM about:
                        // page destroyed them): keep the last snapshot so
                        // Settings → Profile previews don't flicker empty.
                        if want_cookies && !wvs_poll.borrow().is_empty() {
                            let snap = cookie_snapshot_any(&wvs_poll.borrow());
                            if snap != *cookies_poll.read() {
                                cookies_poll.set(snap);
                            }
                        }
                    }

                    // --- outside click closes open dropdowns ---
                    // Clicks on the native page WebView never reach the
                    // DOM (the root onmousedown handles DOM clicks), so
                    // the mouse hook's recorded button-downs are checked
                    // here: a click outside the open menu (and outside
                    // its toggle button zone) closes the menu.
                    {
                        let clicks: Vec<(i32, i32)> =
                            if let Ok(mut q) = CLICK_EVENTS.lock() {
                                std::mem::take(&mut *q)
                            } else {
                                Vec::new()
                            };
                        let any_open_now = *show_menu_poll.read()
                            || *acc_menu_poll.read()
                            || *dl_panel_poll.read()
                            || tab_ctx_poll.read().is_some();
                        // Skip evaluation on the iteration where a menu
                        // just opened: the queued click may be the very
                        // press that opened it (its drain can lag the
                        // toggle click), and closing on it would flash
                        // the panel shut right after opening.
                        if !clicks.is_empty() && any_open_now && was_any_menu_open
                        {
                            if let Some(&(sx, sy)) = clicks.last() {
                                let scale = window_poll.scale_factor().max(0.5);
                                let parent_hwnd = tao_window_hwnd(&window_poll.window);
                                let live_pt = if parent_hwnd != 0 {
                                    screen_to_client_logical(parent_hwnd, sx, sy, scale)
                                } else {
                                    None
                                };
                                let outer_pt = if live_pt.is_none() {
                                    window_poll.window.outer_position().ok()
                                } else {
                                    None
                                };
                                if live_pt.is_some() || outer_pt.is_some() {
                                    let (cx, cy) = match live_pt {
                                        Some(p) => p,
                                        None => {
                                            let o = outer_pt.unwrap();
                                            (
                                                (sx - o.x) as f64 / scale,
                                                (sy - o.y) as f64 / scale,
                                            )
                                        }
                                    };
                                    let st = settings_poll.read().clone();
                                    let win_w = (*width_poll.read()).max(320.0);
                                    let win_h = (*height_poll.read()).max(240.0);
                                    let top_h = chrome_height(
                                        effective_compact(&st),
                                        st.tabs_vertical,
                                    );
                                    let tab_rect_now =
                                        if tab_ctx_poll.read().is_some() {
                                            Some(tab_rect_poll.get())
                                        } else {
                                            None
                                        };
                                    let inside = click_inside_open_menu(
                                        cx,
                                        cy,
                                        win_w,
                                        win_h,
                                        top_h,
                                        st.tabs_vertical,
                                        sidebar_width(&st),
                                        *acc_menu_poll.read(),
                                        *show_menu_poll.read(),
                                        *dl_panel_poll.read(),
                                        tab_rect_now,
                                    );
                                    if !inside {
                                        show_menu_poll.set(false);
                                        acc_menu_poll.set(false);
                                        dl_panel_poll.set(false);
                                        tab_ctx_poll.set(None);
                                        debug_log(&format!(
                                            "hook outside click closed menus at ({cx:.0},{cy:.0})"
                                        ));
                                    }
                                }
                            }
                        }
                        was_any_menu_open = any_open_now;
                    }

                    // Main window only: instantly receive returned tabs.
                    if poll_returns {
                        receive_poll();
                    }

                    match poll_kind() {
                        PollKind::TabDrag => {
                            was_tab_drag = true;
                            if let Some(sample) = cursor_sample() {
                                // Absolute client coords = initial client
                                // point + screen delta. (The drag_start
                                // signal shifts on every swap, so it must
                                // NOT be used as the base here.)
                                if let Some((init_x, init_y)) = initial_drag_client() {
                                    let (start_sx, start_sy) = drag_start_screen();
                                    let scale = window_poll.scale_factor().max(0.5);
                                    let dx = (sample.0 - start_sx) as f64 / scale;
                                    let dy = (sample.1 - start_sy) as f64 / scale;
                                    let (cur_x, cur_y) = (init_x + dx, init_y + dy);
                                    if !poll_drag_logged
                                        || last_poll_log.elapsed()
                                            >= std::time::Duration::from_millis(500)
                                    {
                                        poll_drag_logged = true;
                                        last_poll_log = std::time::Instant::now();
                                        debug_log(&format!(
                                            "poll TabDrag sample=({},{}) passed=({:.0},{:.0}) drag_id={:?}",
                                            sample.0, sample.1, cur_x, cur_y,
                                            drag_id_poll.read().clone()
                                        ));
                                    }
                                    drag_move_poll(cur_x, cur_y);
                                }
                            }
                            thread_sleep(std::time::Duration::from_millis(8)).await;
                        }
                        PollKind::ScrollDrag => {
                            let (start_sy, start_offset) = scroll_drag_start();
                            if let Some(sample) = cursor_sample() {
                                let scale = window_poll.scale_factor().max(0.5);
                                let dy = (sample.1 - start_sy) as f64 / scale;
                                let next = (start_offset + dy).clamp(0.0, 100000.0);
                                if !poll_scroll_logged
                                    || last_poll_log.elapsed()
                                        >= std::time::Duration::from_millis(500)
                                {
                                    poll_scroll_logged = true;
                                    last_poll_log = std::time::Instant::now();
                                    debug_log(&format!(
                                        "poll ScrollDrag sample_y={} dy={:.0} scroll={:.0}",
                                        sample.1, dy, next
                                    ));
                                }
                                scroll_poll.set(next.min(overflow_max_scroll()));
                            }
                            thread_sleep(std::time::Duration::from_millis(8)).await;
                        }
                        PollKind::Idle => {
                            if was_tab_drag {
                                was_tab_drag = false;
                                poll_drag_logged = false;
                                poll_scroll_logged = false;
                                debug_log("poll loop: TabDrag finished");
                                // Button released: finish the drag exactly
                                // like the DOM mouseup handlers do (keep
                                // drag_moved so the trailing click is ignored).
                                if drag_id_poll.read().is_some() {
                                    drag_id_poll.set(None);
                                    drag_start_poll.set(None);
                                    drag_offset_poll.set((0.0, 0.0));
                                }
                                clear_initial_drag_client();
                            }
                            // Adaptive idle: each sleep spawns a timer
                            // thread, so while nothing is happening (no
                            // menus/panels, no sign-in pending, no active
                            // download) wake at ~10Hz instead of 25Hz.
                            // Worst added pickup latency for navigations /
                            // commands / returned tabs is ~60ms — far
                            // under the 500ms title gate. Interaction
                            // immediately restores the fast cadence.
                            let busy_idle = *show_menu_poll.read()
                                || *acc_menu_poll.read()
                                || *dl_panel_poll.read()
                                || !provider_pending_poll.read().is_empty()
                                || downloads_poll
                                    .read()
                                    .iter()
                                    .any(|r| r.status == "downloading");
                            thread_sleep(std::time::Duration::from_millis(if busy_idle {
                                40
                            } else {
                                100
                            }))
                            .await;
                        }
                    }
                }
            }
        });
    }

    // Window controls live in the tab row now (no separate title row):
    // one clone to drag by the empty tab-strip area, one per button.
    let win_drag_tabs = window.clone();
    let win_min_tabs = window.clone();
    let win_max_tabs = window.clone();
    let win_close_tabs = window.clone();

    rsx! {
        style { {FIREFOX_CSS} }
        div { class: "{root_class}", "data-accent": "{accent_attr}", style: "--top-h: {top_h}px; --fx-font-scale: {font_scale}; font-size: {14.0 * font_scale:.1}px; {custom_accent_style}",
            oncontextmenu: move |evt| {
                // No native WebView2/Edge grey menu over the browser
                // UI (tabs, nav, panels). Right-clicks on tabs are
                // handled below via onmousedown -> in-window menu;
                // the <head> capture listener is the backstop.
                evt.prevent_default();
            },
            onmousemove: move |evt| {
                // Instantly pick up tabs returned from torn-off windows.
                // (No logging here: this is the hottest path in the app —
                // the atomic flag avoids a queue lock per mouse event.)
                if RETURNING_PENDING.load(std::sync::atomic::Ordering::Relaxed) {
                    receive_for_mouse();
                }
                drag_move_root(evt.client_coordinates().x, evt.client_coordinates().y);
            },
            onmousedown: move |_| {
                // Outside click (DOM side): the menus themselves and
                // their toggle buttons stopPropagation their mousedown,
                // so anything reaching the root is outside — close.
                // Clicks on the native page are handled by the mouse
                // hook in the poll loop (they never reach the DOM).
                if *show_overflow_menu.read() || *show_account_menu.read() || *show_downloads_panel.read() || tab_context_tab.read().is_some() {
                    show_overflow_menu.set(false);
                    show_account_menu.set(false);
                    show_downloads_panel.set(false);
                    tab_context_tab.set(None);
                    debug_log("root mousedown: outside click closed menus");
                }
                if *addr_focused.read() {
                    addr_focused.set(false);
                    if let Some(wv) = webviews.borrow().get(&*active_tab_id.read()) {
                        let _ = wv.set_visible(true);
                    }
                }
            },
            onmouseup: move |_| {
                drag_tab_id.set(None);
                drag_start.set(None);
                drag_offset.set((0.0, 0.0));
                // drag_moved intentionally kept: the following click uses it
                // to ignore the click that ends a reorder/tear-off drag.
            },
            div { class: "fx-chrome", style: "min-height: {top_h}px;",
                div { class: "fx-tabs-bar", onmousedown: move |_| win_drag_tabs.drag(),
                    div { class: "fx-tabs-inner{tab_mode_class}{drag_active_class}",
                        for tab in visible_tabs.iter() {
                            {
                                let tab_id = tab.id;
                                let tab_url = tab.url.clone();
                                let tab_title = tab.title.clone();
                                let is_active = current_active_id == tab_id;
                                let mut on_select = activate_tab_state.clone();
                                let mut on_close_select = activate_tab_state.clone();
                                let wvs_close = webviews.clone();
                                let order_close = recent_order.clone();
                                let mut drag_id_signal = drag_tab_id;
                                let mut drag_start_signal = drag_start;
                                let mut drag_offset_signal = drag_offset;
                                let mut drag_moved_signal = drag_moved;
                                let mut drag_moved_for_click = drag_moved;
                                let mut drag_id_for_close = drag_tab_id;
                                let mut drag_start_for_close = drag_start;
                                let mut drag_offset_for_close = drag_offset;
                                let mut drag_move_tab = handle_drag_move.clone();
                                let drag_id_for_move = drag_tab_id;
                                let mut drag_id_for_up = drag_tab_id;
                                let mut drag_start_for_up = drag_start;
                                let mut drag_offset_for_up = drag_offset;
                                let mut menu_state_for_tab = show_overflow_menu;
                                let is_dragging_this = *drag_tab_id.read() == Some(tab_id);
                                let (drag_dx, drag_dy) = if is_dragging_this {
                                    *drag_offset.read()
                                } else {
                                    (0.0, 0.0)
                                };
                                let (tdx, tdy) = if vertical_tabs {
                                    (drag_dx.clamp(-4.0, 160.0), drag_dy)
                                } else {
                                    (drag_dx, drag_dy.clamp(-4.0, 120.0))
                                };
                                let tab_style = format!(
                                    "transform: translate({:.0}px, {:.0}px);",
                                    tdx, tdy
                                );
                                let active_class = format!(
                                    "{} {}",
                                    match (is_active, is_dragging_this) {
                                        (true, true) => "fx-tab active dragging",
                                        (true, false) => "fx-tab active",
                                        (false, true) => "fx-tab dragging",
                                        (false, false) => "fx-tab",
                                    },
                                    if tab.pinned { "pinned" } else { "" }
                                );
                                let favicon_char = tab_title
                                    .chars()
                                    .next()
                                    .map(|c| c.to_ascii_uppercase())
                                    .unwrap_or('V');
                                let fav_url = favicon_url(&tab_url);
                                let fav_is_failed =
                                    favicon_failed.read().contains(&tab_url);
                                let is_about_tab = tab_url.starts_with("about:");
                                let mut fav_failed_signal = favicon_failed;
                                let tab_url_for_fav = tab_url.clone();
                                // Tab context-menu (right-click) snapshot:
                                // only actions that apply to THIS tab are
                                // offered in the menu.
                                let tab_pinned = tab.pinned;
                                let tab_muted = tab.muted;
                                let is_bookmarked =
                                    bookmarks.read().iter().any(|b| b.url == tab_url);
                                let can_bookmark = tab_url.starts_with("http://")
                                    || tab_url.starts_with("https://");
                                let tab_pos = tabs_list
                                    .iter()
                                    .position(|t| t.id == tab_id)
                                    .unwrap_or(0);
                                let can_close_others_flag = tabs_list
                                    .iter()
                                    .any(|t| t.id != tab_id && !t.pinned);
                                let can_close_right_flag = tabs_list
                                    .iter()
                                    .skip(tab_pos + 1)
                                    .any(|t| !t.pinned);
                                let mut open_tab_ctx = open_tab_context_menu.clone();
                                let mut acc_menu_for_tab = show_account_menu;
                                let mut dl_panel_for_tab = show_downloads_panel;
                                let root_class_ctx = root_class.clone();
                                let accent_style_ctx = custom_accent_style.clone();
                                let accent_attr_ctx = accent_attr.to_string();
                                rsx! {
                                    div {
                                        key: "{tab_id}",
                                        class: "{active_class}",
                                        style: "{tab_style}",
                                        title: "{tab_title} - {tab_url}",
                                        onclick: move |_| {
                                            if *drag_moved_for_click.read() {
                                                drag_moved_for_click.set(false);
                                                return;
                                            }
                                            on_select(tab_id, tab_url.clone());
                                        },
                                        onmousedown: move |evt| {
                                            evt.stop_propagation();
                                            // Right-click: tab context menu
                                            // instead of starting a drag.
                                            if evt.trigger_button() == Some(MouseButton::Secondary)
                                                || evt.held_buttons().contains(MouseButton::Secondary)
                                            {
                                                menu_state_for_tab.set(false);
                                                acc_menu_for_tab.set(false);
                                                dl_panel_for_tab.set(false);
                                                debug_log(&format!(
                                                    "tab right-click id={tab_id} trigger={:?} held={:?} client=({:.0},{:.0})",
                                                    evt.trigger_button(),
                                                    evt.held_buttons(),
                                                    evt.client_coordinates().x,
                                                    evt.client_coordinates().y
                                                ));
                                                open_tab_ctx(
                                                    tab_id,
                                                    tab_pinned,
                                                    tab_muted,
                                                    is_bookmarked,
                                                    !is_about_tab,
                                                    can_bookmark,
                                                    can_close_others_flag,
                                                    can_close_right_flag,
                                                    evt.client_coordinates().x,
                                                    evt.client_coordinates().y,
                                                    root_class_ctx.clone(),
                                                    accent_style_ctx.clone(),
                                                    accent_attr_ctx.clone(),
                                                    font_scale,
                                                );
                                                return;
                                            }
                                            menu_state_for_tab.set(false);
                                            drag_moved_signal.set(false);
                                            drag_id_signal.set(Some(tab_id));
                                            drag_start_signal.set(Some((evt.client_coordinates().x, evt.client_coordinates().y)));
                                            drag_offset_signal.set((0.0, 0.0));
                                            set_initial_drag_client(evt.client_coordinates().x, evt.client_coordinates().y);
                                            debug_log(&format!(
                                                "tab mousedown id={tab_id} client=({:.0},{:.0}) cursor_screen=({},{})",
                                                evt.client_coordinates().x,
                                                evt.client_coordinates().y,
                                                poll_cursor().0,
                                                poll_cursor().1
                                            ));
                                            // Start OS cursor polling: drives
                                            // the drag even if DOM mousemove
                                            // events are dropped by the runtime.
                                            begin_tab_drag_poll();
                                        },
                                        onmousemove: move |evt| {
                                            if *drag_id_for_move.read() == Some(tab_id) {
                                                drag_move_tab(evt.client_coordinates().x, evt.client_coordinates().y);
                                            }
                                        },
                                        onmouseup: move |_| {
                                            if *drag_id_for_up.read() == Some(tab_id) {
                                                drag_id_for_up.set(None);
                                                drag_start_for_up.set(None);
                                                drag_offset_for_up.set((0.0, 0.0));
                                            }
                                        },
                                        span { class: "fx-tab-favicon",
                                            if let Some(fu) = fav_url.clone() {
                                                if fav_is_failed {
                                                    "{favicon_char}"
                                                } else {
                                                    img { src: "{fu}", alt: "", draggable: "false",
                                                        onerror: move |_| {
                                                            let mut v = fav_failed_signal.write();
                                                            if !v.contains(&tab_url_for_fav) {
                                                                v.push(tab_url_for_fav.clone());
                                                            }
                                                        },
                                                    }
                                                }
                                            } else if is_about_tab {
                                                img { class: "fx-window-icon", src: "{app_icon_data_uri()}", alt: "", draggable: "false" }
                                            } else {
                                                "{favicon_char}"
                                            }
                                        }
                                        span { class: "fx-tab-title", "{tab_title}" }
                                        if tab_muted {
                                            span { class: "fx-tab-indicator", title: "{t(lang_now, \"Muted\")}", "🔇" }
                                        }
                                        if is_bookmarked {
                                            span { class: "fx-tab-indicator fx-tab-bookmarked", title: "{t(lang_now, \"Bookmarked\")}", "★" }
                                        }
                                        if tabs_list.len() > 1 && !tab_pinned {
                                            button { class: "fx-tab-close", title: "{t(lang_now, \"Close tab\")}",
                                                onmousedown: move |evt| evt.stop_propagation(),
                                                onclick: move |evt| {
                                                    evt.stop_propagation();
                                                    if *drag_id_for_close.read() == Some(tab_id) {
                                                        drag_id_for_close.set(None);
                                                        drag_start_for_close.set(None);
                                                        drag_offset_for_close.set((0.0, 0.0));
                                                    }
                                                    // Private-download cleanup: files from this incognito tab
                                                     // are deleted on close (record -> deleted -> purge).
                                                     if settings.read().delete_private_downloads {
                                                         let mut dl = downloads_list.write();
                                                         let mut touched = false;
                                                         for rec in dl.iter_mut() {
                                                             if rec.private && rec.tab_id == tab_id && rec.status != "deleted" {
                                                                 let _ = std::fs::remove_file(&rec.path);
                                                                 rec.status = "deleted".to_string();
                                                                 rec.deleted_ts = now_secs();
                                                                 touched = true;
                                                             }
                                                         }
                                                         if touched {
                                                             let snap = dl.clone();
                                                             drop(dl);
                                                             if is_main_window { crate::data::save_downloads(&snap); }
                                                         }
                                                     }
                                                     wvs_close.borrow_mut().remove(&tab_id);
                                                    order_close.borrow_mut().retain(|id| *id != tab_id);
                                                    let mut updated = tabs.read().clone();
                                                    let pos = updated.iter().position(|t| t.id == tab_id).unwrap_or(0);
                                                    updated.retain(|t| t.id != tab_id);
                                                    let fallback = updated.get(pos).cloned().or_else(|| updated.last().cloned());
                                                    tabs.set(updated);
                                                    if *active_tab_id.read() == tab_id {
                                                        if let Some(fallback_tab) = fallback { on_close_select(fallback_tab.id, fallback_tab.url); }
                                                    }
                                                }, span { class: "fx-icon fx-icon-close" } }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    {
                        let mut add_tab_for_new = add_tab.clone();
                        let mut add_tab_for_menu = add_tab.clone();
                        let overflow_tabs_clone = overflow_tabs.clone();
                        let activate_overflow = activate_tab_state.clone();
                        let mut menu_state = show_overflow_menu;
                        let mut tab_ctx_ovf = tab_context_tab;
                        let mut query_state = overflow_query;
                        let tear_for_overflow = tear_off_tab.clone();
                        let overflow_open = *show_overflow_menu.read();
                        // Only filter when the menu is actually open — this
                        // runs on every render (incl. every drag mousemove).
                        let overflow_query_value = if overflow_open {
                            overflow_query.read().clone()
                        } else {
                            String::new()
                        };
                        let query_lower = overflow_query_value.to_lowercase();
                        let filtered_overflow: Vec<TabInfo> = if overflow_open {
                            overflow_tabs_clone
                                .iter()
                                .filter(|tab| {
                                    query_lower.is_empty()
                                        || tab.title.to_lowercase().contains(&query_lower)
                                        || tab.url.to_lowercase().contains(&query_lower)
                                })
                                .cloned()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let mut scroll_state = overflow_scroll;
                        let win_h_now = (*window_height.read()).max(300.0);
                        let list_viewport_h = (0.42 * win_h_now).min(300.0).max(80.0);
                        let content_h = filtered_overflow.len() as f64 * 40.0;
                        let max_scroll = (content_h - list_viewport_h).max(0.0);
                        set_overflow_max_scroll(max_scroll);
                        let effective_scroll = (*overflow_scroll.read()).min(max_scroll);
                        let list_inner_style =
                            format!("transform: translateY(-{:.0}px);", effective_scroll);
                        let thumb_h_pct = if content_h > 0.0 {
                            ((list_viewport_h / content_h) * 100.0).clamp(12.0, 100.0)
                        } else {
                            100.0
                        };
                        let thumb_top_pct = if max_scroll > 0.0 {
                            (effective_scroll / max_scroll) * (100.0 - thumb_h_pct)
                        } else {
                            0.0
                        };
                        let thumb_style =
                            format!("height: {:.1}%; top: {:.1}%;", thumb_h_pct, thumb_top_pct);
                        let open_overlay_ovf = open_overlay_menu.clone();
                        let close_overlay_ovf = close_overlay_menu.clone();
                        let close_panel_ovf = close_child_panel.clone();
                        let oc_class_ovf = root_class.clone();
                        let oc_style_ovf = custom_accent_style.clone();
                        let oc_fscale_ovf = font_scale;
                        let oc_accent_ovf = accent_attr.to_string();
                        rsx! {
                            div { class: "fx-tabs-controls",
                                if overflow_count > 0 {
                                    button {
                                        class: "fx-tab-overflow-btn",
                                        title: "{t(lang_now, \"Show hidden tabs\")}",
                                        onmousedown: move |evt| evt.stop_propagation(),
                                        onclick: move |evt| {
                                            evt.stop_propagation();
                                            let now_open = !*menu_state.read();
                                            debug_log(&format!("overflow toggle -> open={now_open}"));
                                            // The menu lives in the floating
                                            // overlay popup window (always on
                                            // top of the page) — the page
                                            // WebView is never touched.
                                            if now_open {
                                                scroll_state.set(0.0);
                                                // Same physical panel slot:
                                                // a tab context menu must
                                                // not linger under the popup.
                                                tab_ctx_ovf.set(None);
                                                close_panel_ovf();
                                                open_overlay_ovf(
                                                    "overflow".to_string(),
                                                    oc_class_ovf.clone(),
                                                    oc_style_ovf.clone(),
                                                    oc_accent_ovf.clone(),
                                                    oc_fscale_ovf,
                                                );
                                            } else {
                                                close_overlay_ovf();
                                            }
                                            menu_state.set(now_open);
                                        },
                                        "..."
                                    }
                                }
                                button {
                                    class: "fx-new-tab-btn",
                                    title: "{t(lang_now, \"New tab\")}",
                                    onmousedown: move |evt| evt.stop_propagation(),
                                    onclick: move |_| {
                                        add_tab_for_new(None);
                                        menu_state.set(false);
                                    },
                                    span { class: "fx-icon fx-icon-plus" }
                                }
                                if false && overflow_open {
                                    div { class: "fx-tab-overflow-menu open", onmousedown: move |evt| evt.stop_propagation(),
                                        div { class: "fx-overflow-search-row",
                                            input {
                                                class: "fx-overflow-search",
                                                placeholder: "{t(lang_now, \"Search tabs\")}",
                                                value: "{overflow_query_value}",
                                                onmousedown: move |evt| evt.stop_propagation(),
                                                oninput: move |evt| {
                                                    query_state.set(evt.value());
                                                    scroll_state.set(0.0);
                                                },
                                            }
                                            button {
                                                class: "fx-overflow-close",
                                                title: "{t(lang_now, \"Close\")}",
                                                onclick: move |evt| {
                                                    evt.stop_propagation();
                                                    menu_state.set(false);
                                                    query_state.set(String::new());
                                                },
                                                span { class: "fx-icon fx-icon-close" }
                                            }
                                        }
                                        div { class: "fx-overflow-body",
                                        div { class: "fx-overflow-list",
                                            div { class: "fx-overflow-list-inner", style: "{list_inner_style}",
                                            if filtered_overflow.is_empty() {
                                                div { class: "fx-overflow-empty", "{t(lang_now, \"No matching tabs\")}" }
                                            }
                                            for tab in filtered_overflow.iter() {
                                                {
                                                    let tab_id = tab.id;
                                                    let tab_url = tab.url.clone();
                                                    let tab_title = tab.title.clone();
                                                    let is_active = current_active_id == tab_id;
                                                    let mut on_select = activate_overflow.clone();
                                                    let mut on_tear = tear_for_overflow.clone();
                                                    let tab_url_for_tear = tab_url.clone();
                                                    let tab_title_for_tear = tab_title.clone();
                                                    let mut menu_state_item = menu_state;
                                                    let mut query_state_item = query_state;
                                                    let item_favicon = tab_title
                                                        .chars()
                                                        .next()
                                                        .map(|c| c.to_ascii_uppercase())
                                                        .unwrap_or('V');
                                                    let fav_url_item = favicon_url(&tab_url);
                                                    let fav_failed_item_flag =
                                                        favicon_failed.read().contains(&tab_url);
                                                    let mut fav_failed_item = favicon_failed;
                                                    let tab_url_for_fav_item = tab_url.clone();
                                                    rsx! {
                                                        div { class: if is_active { "fx-overflow-item active" } else { "fx-overflow-item" },
                                                            button {
                                                                class: "fx-overflow-item-main",
                                                                title: "{tab_url}",
                                                                onclick: move |_| {
                                                                    on_select(tab_id, tab_url.clone());
                                                                    menu_state_item.set(false);
                                                                    query_state_item.set(String::new());
                                                                },
                                                                span { class: "fx-tab-favicon",
                                                                    if let Some(fu) = fav_url_item.clone() {
                                                                        if fav_failed_item_flag {
                                                                            "{item_favicon}"
                                                                        } else {
                                                                            img { src: "{fu}", alt: "", draggable: "false",
                                                                                onerror: move |_| {
                                                                                    let mut v = fav_failed_item.write();
                                                                                    if !v.contains(&tab_url_for_fav_item) {
                                                                                        v.push(tab_url_for_fav_item.clone());
                                                                                    }
                                                                                },
                                                                            }
                                                                        }
                                                                    } else {
                                                                        "{item_favicon}"
                                                                    }
                                                                }
                                                                span { class: "fx-overflow-item-title", "{tab_title}" }
                                                            }
                                                            button {
                                                                class: "fx-overflow-detach",
                                                                title: "{t(lang_now, \"Open in new window\")}",
                                                                onclick: move |evt| {
                                                                    evt.stop_propagation();
                                                                    on_tear(tab_id, tab_url_for_tear.clone(), tab_title_for_tear.clone());
                                                                    menu_state_item.set(false);
                                                                    query_state_item.set(String::new());
                                                                },
                                                                span { class: "fx-icon fx-icon-external" }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            }
                                        }
                                        div { class: "fx-overflow-scrollcol",
                                            button {
                                                class: "fx-overflow-scrollbtn",
                                                title: "{t(lang_now, \"Scroll up\")}",
                                                onmousedown: move |evt| evt.stop_propagation(),
                                                onclick: move |_| {
                                                    let cur = *scroll_state.read();
                                                    let next = (cur - 80.0).clamp(0.0, max_scroll);
                                                    debug_log(&format!(
                                                        "scroll UP button cur={cur:.0} max={max_scroll:.0} next={next:.0}"
                                                    ));
                                                    scroll_state.set(next);
                                                },
                                                span { class: "fx-icon fx-icon-chevron fx-icon-chevron-up" }
                                            }
                                            div { class: "fx-overflow-track",
                                                div { class: "fx-overflow-thumb", style: "{thumb_style}",
                                                    onmousedown: move |evt| {
                                                        evt.stop_propagation();
                                                        debug_log(&format!(
                                                            "thumb mousedown effective_scroll={effective_scroll:.0}"
                                                        ));
                                                        begin_scroll_drag(effective_scroll);
                                                    },
                                                }
                                            }
                                            button {
                                                class: "fx-overflow-scrollbtn",
                                                title: "{t(lang_now, \"Scroll down\")}",
                                                onmousedown: move |evt| evt.stop_propagation(),
                                                onclick: move |_| {
                                                    let cur = *scroll_state.read();
                                                    let next = (cur + 80.0).clamp(0.0, max_scroll);
                                                    debug_log(&format!(
                                                        "scroll DOWN button cur={cur:.0} max={max_scroll:.0} next={next:.0}"
                                                    ));
                                                    scroll_state.set(next);
                                                },
                                                span { class: "fx-icon fx-icon-chevron fx-icon-chevron-down" }
                                            }
                                        }
                                        }
                                        div { class: "fx-overflow-divider" }
                                        button {
                                            class: "fx-overflow-item",
                                            onclick: move |_| {
                                                add_tab_for_menu(None);
                                                menu_state.set(false);
                                            },
                                            span { class: "fx-overflow-item-title", "{t(lang_now, \"+ New tab\")}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    div { class: "fx-window-controls",
                        button { class: "fx-window-btn", title: "{t(lang_now, \"Minimize\")}", onmousedown: move |evt| evt.stop_propagation(), onclick: move |_| win_min_tabs.window.set_minimized(true), span { class: "fx-icon fx-icon-min" } }
                        button { class: "fx-window-btn", title: "{t(lang_now, \"Maximize / restore\")}", onmousedown: move |evt| evt.stop_propagation(), onclick: move |_| win_max_tabs.toggle_maximized(), span { class: "fx-icon fx-icon-max" } }
                        button { class: "fx-window-btn close", title: "{t(lang_now, \"Close\")}", onmousedown: move |evt| evt.stop_propagation(), onclick: move |_| win_close_tabs.close(), span { class: "fx-icon fx-icon-close" } }
                    }
                }
                div { class: "fx-nav-bar",
                    {
                        let wvs_back = webviews.clone();
                        let wvs_fwd = webviews.clone();
                        let wvs_ref = webviews.clone();
                        let mut add_tab_settings = add_tab.clone();
                        let mut nav_for_form = navigate_to.clone();
                        let dc_name_nav = settings.read().discord_name.clone();
                        let dc_status_nav = settings.read().discord_status.clone();
                        let dc_dot_nav = match dc_status_nav.as_str() {
                            "idle" => "fx-discord-dot idle",
                            "dnd" => "fx-discord-dot dnd",
                            "invisible" => "fx-discord-dot invisible",
                            _ => "fx-discord-dot online",
                        };
                        let mut add_dc_nav = add_tab.clone();
                        let mut sec_nav = settings_section;
                        // Experimental floating account button (boot-time
                        // snapshot; takes effect only after a reload).
                        let acc_mode_on = *account_mode_at_boot.read();
                        let mut acc_menu = show_account_menu;
                        let mut dl_panel_nav = show_downloads_panel;
                        let mut tab_ctx_nav = tab_context_tab;
                        // Floating overlay popups for the mini-profile /
                        // Downloads (OVER the page; the page WebView is
                        // never hidden or shrunk).
                        let open_panel_acc = open_child_panel.clone();
                        let close_panel_acc = close_child_panel.clone();
                        let open_panel_dl = open_child_panel.clone();
                        let close_panel_dl = close_child_panel.clone();
                        // Borrow the accounts store and copy only the four
                        // display strings of the ACTIVE account (a whole
                        // AccountsData clone also copied every account's
                        // avatar data URL on every render).
                        let (acc_name_now, acc_avatar_now) =
                            if acc_mode_on {
                                let accs_r = accounts_data.read();
                                match accs_r
                                    .accounts
                                    .iter()
                                    .find(|a| Some(a.id) == accs_r.active_account_id)
                                {
                                    Some(a) => (a.name.clone(), a.avatar_image.clone()),
                                    None => ("Void Browser".to_string(), String::new()),
                                }
                            } else {
                                ("Void Browser".to_string(), String::new())
                            };
                        let acc_initial_now = acc_name_now
                            .chars()
                            .next()
                            .map(|c| c.to_ascii_uppercase())
                            .unwrap_or('V');
                        let acc_avatar_now = if !acc_avatar_now.is_empty() {
                            acc_avatar_now
                        } else {
                            settings.read().avatar_image_url.clone()
                        };
                        // The mini-profile is the floating overlay popup
                        // (opened by the account button below) — no DOM
                        // menu in the nav bar anymore.
                        let downloading_count_now = downloads_list
                            .read()
                            .iter()
                            .filter(|r| r.status == "downloading")
                            .count();
                        // Address-results rows, built ONLY while the
                        // dropdown is open (typing in the address bar).
                        // Categories follow Settings -> General toggles.
                        let addr_rows: Vec<(String, String, String)> = if addr_drop_open {
                            let (eng, c_hist, c_book, c_tabs, c_short, c_recent, c_engines, c_quick, c_trend, before_hist, recent_qs) = {
                                let g = settings.read();
                                (
                                    g.search_engine.clone(),
                                    g.addr_cat_history,
                                    g.addr_cat_bookmarks,
                                    g.addr_cat_open_tabs,
                                    g.addr_cat_shortcuts,
                                    g.addr_cat_recent_searches,
                                    g.addr_cat_engines,
                                    g.addr_cat_quick_actions,
                                    g.addr_sugg_trending,
                                    g.addr_sugg_before_history,
                                    g.addr_recent_searches.clone(),
                                )
                            };
                            let q_raw = address_input.read().trim().to_string();
                            let q = q_raw.to_lowercase();
                            let contains = |s: &str| s.to_lowercase().contains(&q);
                            let mut sugg_rows: Vec<(String, String, String)> = Vec::new();
                            let mut hist_rows: Vec<(String, String, String)> = Vec::new();
                            let mut other_rows: Vec<(String, String, String)> = Vec::new();
                            if c_trend {
                                for t in addr_trending.read().iter().take(5) {
                                    sugg_rows.push(("Trending".to_string(), t.clone(), eng.query_url(t)));
                                }
                            }
                            if c_recent {
                                for s in recent_qs.iter().filter(|s| contains(s)).take(4) {
                                    sugg_rows.push(("Recent search".to_string(), s.clone(), eng.query_url(s)));
                                }
                            }
                            if c_engines {
                                for e in SearchEngine::all() {
                                    if contains(e.name()) {
                                        sugg_rows.push((e.name().to_string(), format!("Search {q_raw}"), e.query_url(&q_raw)));
                                    }
                                }
                            }
                            if c_quick {
                                for (label, url) in [("Settings", "about:settings"), ("Browser history", "about:history"), ("Cookies page", "about:cookies")] {
                                    if contains(label) {
                                        sugg_rows.push(("Quick action".to_string(), label.to_string(), url.to_string()));
                                    }
                                }
                            }
                            if c_hist {
                                let hist = history.read();
                                for item in hist.iter().filter(|i| contains(&i.title) || contains(&i.url)).take(5) {
                                    let label = if item.title.trim().is_empty() { item.url.clone() } else { item.title.clone() };
                                    hist_rows.push(("Visited".to_string(), label, item.url.clone()));
                                }
                                drop(hist);
                            }
                            if c_book {
                                for (t, u) in starter_bookmarks()
                                    .into_iter()
                                    .chain(bookmarks.read().iter().map(|b| (b.title.clone(), b.url.clone())))
                                {
                                    if contains(&t) || contains(&u) {
                                        other_rows.push(("Bookmarked".to_string(), t, u));
                                    }
                                }
                            }
                            if c_tabs {
                                for t in tabs_list.iter().filter(|t| t.id != current_active_id && (contains(&t.title) || contains(&t.url))).take(4) {
                                    other_rows.push(("Open tab".to_string(), t.title.clone(), t.url.clone()));
                                }
                            }
                            if c_short {
                                for (t, u) in starter_bookmarks()
                                    .into_iter()
                                    .chain(bookmarks.read().iter().map(|b| (b.title.clone(), b.url.clone())))
                                {
                                    if contains(&t) || contains(&u) {
                                        other_rows.push(("Shortcut".to_string(), t, u));
                                    }
                                }
                            }
                            let mut rows: Vec<(String, String, String)> = Vec::new();
                            if before_hist {
                                rows.extend(sugg_rows);
                                rows.extend(hist_rows);
                            } else {
                                rows.extend(hist_rows);
                                rows.extend(sugg_rows);
                            }
                            rows.extend(other_rows);
                            rows.truncate(14);
                            rows
                        } else {
                            Vec::new()
                        };
                        let wvs_addr_hide = webviews.clone();
                        let wvs_addr_hide2 = webviews.clone();
                        let wvs_addr_show = webviews.clone();
                        let wvs_addr_show2 = webviews.clone();
                        let cur_url_for_input = current_url.clone();
                        let mut addr_focus_sig = addr_focused;
                        let mut addr_focus_sig2 = addr_focused;
                        let mut addr_focus_sig3 = addr_focused;
                        rsx! {
                            button { class: "fx-nav-btn", onclick: move |_| { if let Some(wv) = wvs_back.borrow().get(&*active_tab_id.read()) { let _ = wv.evaluate_script("history.back()"); } }, span { class: "fx-icon fx-icon-chevron fx-icon-chevron-left" } }
                            button { class: "fx-nav-btn", onclick: move |_| { if let Some(wv) = wvs_fwd.borrow().get(&*active_tab_id.read()) { let _ = wv.evaluate_script("history.forward()"); } }, span { class: "fx-icon fx-icon-chevron fx-icon-chevron-right" } }
                            button { class: "fx-nav-btn", onclick: move |_| { if let Some(wv) = wvs_ref.borrow().get(&*active_tab_id.read()) { let _ = wv.evaluate_script("location.reload()"); } }, span { class: "fx-icon fx-icon-reload" } }
                            { let mut nav_home = navigate_to.clone(); let home_url = { let st_h = settings.read(); let h = if is_yandex_url(&st_h.homepage) { "https://www.google.com/".to_string() } else { st_h.homepage.clone() }; normalize_url_with_engine(&h, &st_h.search_engine) }; rsx! { button { class: "fx-nav-btn", title: "{t(lang_now, \"Home\")}", onclick: move |_| nav_home(home_url.clone()), span { class: "fx-icon fx-icon-home" } } } }
                            div { class: "fx-url-wrap",
                                form { class: "fx-url-form", onsubmit: move |evt| { evt.prevent_default(); addr_focus_sig3.set(false); let q = address_input.read().clone(); nav_for_form(q); },
                                    input { class: "fx-url-input", value: "{address_input}",
                                        oninput: move |evt| {
                                            address_input.set(evt.value());
                                            if addr_drop_open {
                                                if let Some(wv) = wvs_addr_hide.borrow().get(&*active_tab_id.read()) { let _ = wv.set_visible(false); }
                                            }
                                        },
                                        onfocus: move |_| {
                                            addr_focus_sig.set(true);
                                            let differs = *address_input.read() != cur_url_for_input;
                                            if differs {
                                                if let Some(wv) = wvs_addr_hide2.borrow().get(&*active_tab_id.read()) { let _ = wv.set_visible(false); }
                                            }
                                        },
                                        onblur: move |_| {
                                            addr_focus_sig2.set(false);
                                            if let Some(wv) = wvs_addr_show.borrow().get(&*active_tab_id.read()) { let _ = wv.set_visible(true); }
                                        },
                                        onkeydown: move |evt| {
                                            use dioxus::prelude::Key;
                                            let k = evt.key();
                                            let esc = matches!(k, Key::Escape);
                                            let tab = matches!(k, Key::Tab) && settings.read().addr_skip_results_tab;
                                            if esc || tab {
                                                if tab { evt.prevent_default(); }
                                                addr_focus_sig.set(false);
                                                if let Some(wv) = wvs_addr_show2.borrow().get(&*active_tab_id.read()) { let _ = wv.set_visible(true); }
                                            }
                                        },
                                        placeholder: "{t(lang_now, \"Search or enter address…\")}" }
                                }
                                if addr_drop_open {
                                    div { class: "fx-addr-drop",
                                        for (kind, text, target) in addr_rows.iter() {
                                            {
                                                let mut nav_row = navigate_to.clone();
                                                let mut foc_row = addr_focused;
                                                let target_c = target.clone();
                                                let kind_c = kind.clone();
                                                let text_c = text.clone();
                                                rsx! {
                                                    button { class: "fx-addr-item",
                                                        onmousedown: move |evt| {
                                                            evt.stop_propagation();
                                                            foc_row.set(false);
                                                            nav_row(target_c.clone());
                                                        },
                                                        span { class: "fx-check-box", span { class: "fx-check", "✓" } }
                                                        span { class: "fx-badge", "{kind_c}" }
                                                        span { class: "fx-addr-item-text", "{text_c}" }
                                                        span { class: "fx-small", "{target_c}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if !dc_name_nav.is_empty() {
                                button { class: "fx-discord-chip", title: "{t(lang_now, \"Discord — click to open Discord settings\")}", onclick: move |_| { sec_nav.set(3); add_dc_nav(Some("about:settings".to_string())); },
                                    span { class: "{dc_dot_nav}" }
                                    span { class: "fx-discord-chip-name", "{dc_name_nav}" }
                                }
                            }
                            if *downloads_btn_visible.read() {
                            button { class: "fx-nav-btn fx-downloads-btn", title: "{t(lang_now, \"Downloads\")}", onmousedown: move |evt| evt.stop_propagation(), onclick: move |_| { tab_ctx_nav.set(None); let now_open = !*dl_panel_nav.read(); if now_open { acc_menu.set(false); open_panel_dl("downloads"); dl_panel_nav.set(true); } else { dl_panel_nav.set(false); close_panel_dl(); } },
                                span { class: "fx-icon fx-icon-download" }
                                if downloading_count_now > 0 {
                                    span { class: "fx-download-badge", "{downloading_count_now}" }
                                }
                            }
                            }
                            if acc_mode_on {
                                div { class: "fx-account-wrap",
                                    button { class: "fx-account-btn", title: "{t(lang_now, \"Account\")}", onmousedown: move |evt| evt.stop_propagation(), onclick: move |_| {
                                        tab_ctx_nav.set(None);
                                        let now_open = !*acc_menu.read();
                                        if now_open {
                                            dl_panel_nav.set(false);
                                            open_panel_acc("account");
                                            acc_menu.set(true);
                                        } else {
                                            acc_menu.set(false);
                                            close_panel_acc();
                                        }
                                    },
                                        if !acc_avatar_now.is_empty() {
                                            img { src: "{acc_avatar_now}", alt: "", draggable: "false" }
                                        } else {
                                            "{acc_initial_now}"
                                        }
                                    }
                                }
                            } else {
                                button { class: "fx-gear-btn", title: "{t(lang_now, \"Settings\")}", onclick: move |_| add_tab_settings(Some("about:settings".to_string())), span { class: "fx-icon fx-icon-gear" } }
                            }
                        }
                    }
                }
            }
            div { class: "fx-viewport",
                if current_url == "about:home" || current_url == "about:newtab" {
                    {
                        let _now_tick = *home_now.read();
                        let (lang, show_logo, show_search, show_short, rows_n, show_widgets, w_clock, w_lists, w_pic, w_timer, w_weather) = {
                            let g = settings.read();
                            (
                                ui_lang(&g),
                                g.home_show_logo,
                                g.home_show_search,
                                g.home_show_shortcuts,
                                g.home_shortcut_rows.clamp(1, 4) as usize,
                                g.home_show_widgets,
                                g.widget_clock,
                                g.widget_lists,
                                g.widget_picture,
                                g.widget_timer,
                                g.widget_weather,
                            )
                        };
                        let wallpaper = {
                            let g = settings.read();
                            effective_home_wallpaper(&g)
                        };
                        let eng_home = settings.read().search_engine.clone();
                        let eng_weather = eng_home.clone();
                        let tiles: Vec<(String, String)> = {
                            let mut seen: Vec<String> = Vec::new();
                            let mut out: Vec<(String, String)> = Vec::new();
                            for item in history.read().iter() {
                                let d = extract_domain(&item.url);
                                if !seen.contains(&d) {
                                    seen.push(d);
                                    let label = if item.title.trim().is_empty() { extract_domain(&item.url) } else { item.title.clone() };
                                    out.push((label, item.url.clone()));
                                }
                                if out.len() >= rows_n * 8 {
                                    break;
                                }
                            }
                            if out.is_empty() {
                                out = starter_bookmarks()
                                    .into_iter()
                                    .chain(bookmarks.read().iter().map(|b| (b.title.clone(), b.url.clone())))
                                    .collect();
                            }
                            out
                        };
                        let home_lists_now = settings.read().home_lists.clone();
                        // World clocks (sketch layout): fixed standard
                        // offsets from UTC, computed from the same 1s
                        // home tick — no extra wakeups.
                        let world_clocks: Vec<(String, String, String)> = {
                            let now = time::OffsetDateTime::now_utc();
                            let base_min = (now.hour() as i32) * 60 + (now.minute() as i32);
                            let mut v: Vec<(String, String, String)> = Vec::new();
                            for (city, off_h, sub) in [
                                ("Kyiv", 2i32, "GMT+2"),
                                ("Berlin", 1i32, "GMT+1"),
                                ("Sydney", 11i32, "GMT+11"),
                                ("New York", -5i32, "EST"),
                            ] {
                                let m = (base_min + off_h * 60).rem_euclid(24 * 60);
                                let h24 = m / 60;
                                let mm = m % 60;
                                let (h12, ap) = if h24 == 0 {
                                    (12, "AM")
                                } else if h24 < 12 {
                                    (h24, "AM")
                                } else if h24 == 12 {
                                    (12, "PM")
                                } else {
                                    (h24 - 12, "PM")
                                };
                                v.push((city.to_string(), sub.to_string(), format!("{h12}:{mm:02} {ap}")));
                            }
                            v
                        };
                        let date_text = {
                            let now = time::OffsetDateTime::now_local()
                                .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
                            let fmt = time::format_description::parse_borrowed::<2>("[day].[month].[year]").ok();
                            match fmt {
                                Some(f) => now.format(&f).unwrap_or_default(),
                                None => String::new(),
                            }
                        };
                        let timer_left = *timer_remaining.read();
                        let timer_run_now = *timer_running.read();
                        let timer_total_now = (*timer_total.read()).max(60);
                        let timer_focus_now = *timer_focus.read();
                        let timer_text = format!("{:02}:{:02}", timer_left / 60, timer_left % 60);
                        let timer_circ = 339.292;
                        let timer_frac = if timer_total_now > 0 {
                            (timer_left as f64 / timer_total_now as f64).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let timer_dashoff = timer_circ * (1.0 - timer_frac);
                        let pic_idx = ((_now_tick / 86400) % 4) as usize;
                        let pic_grad = [
                            "linear-gradient(135deg,#065f46,#4c1d95 70%,#0ea5e9)",
                            "linear-gradient(135deg,#2b1055,#ff9a8b)",
                            "linear-gradient(135deg,#0f2027,#2c5364)",
                            "linear-gradient(135deg,#450a0a,#991b1b 60%,#111827)",
                        ][pic_idx];
                        let home_pic_now = home_pic_url.read().clone();
                        let weather_now = *home_weather.read();
                        let weather_icon = match weather_now {
                            Some((_, _, _, code)) => match code {
                                0 => "☀",
                                1 | 2 => "🌤",
                                3 => "☁",
                                45 | 48 => "🌫",
                                51 | 53 | 55 | 56 | 57 | 61 | 63 | 65 | 66 | 67 | 80 | 81 | 82 => "🌧",
                                71 | 73 | 75 | 77 | 85 | 86 => "🌨",
                                95 | 96 | 99 => "⛈",
                                _ => "☁",
                            },
                            None => "",
                        };
                        let mut nav_home_search = navigate_to.clone();
                        let nav_home_tile = navigate_to.clone();
                        let mut nav_home_weather = navigate_to.clone();
                        let mut nav_home_weather2 = navigate_to.clone();
                        let eng_weather2 = eng_home.clone();
                        let mut home_search_sig = home_search_draft;
                        let mut home_list_sig = home_list_draft;
                        let mut home_list_sig2 = home_list_draft;
                        let mut settings_home_lists = settings;
                        let settings_home_lists2 = settings;
                        let mut timer_run_sig = timer_running;
                        let mut timer_rem_sig = timer_remaining;
                        let mut timer_total_sig = timer_total;
                        let mut timer_focus_sig = timer_focus;
                        let home_style = if wallpaper.is_empty() {
                            String::new()
                        } else {
                            format!("background-image:url({wallpaper}); background-size:cover; background-position:center;")
                        };
                        // Home-search suggestions: the direct search plus
                        // predicted queries the engine suggests for the
                        // unfinished text (fetched in the background by
                        // the poll loop). Visited pages are deliberately
                        // NOT shown here.
                        let nav_home_sugg = navigate_to.clone();
                        let home_sugg_rows: Vec<(String, String, String)> = {
                            let q_raw = home_search_draft.read().trim().to_string();
                            let mut rows: Vec<(String, String, String)> = Vec::new();
                            if !q_raw.is_empty() {
                                let g = settings.read();
                                let sugg_on = g.addr_suggestions
                                    && (g.cookies_enabled || g.addr_sugg_private);
                                if sugg_on {
                                    rows.push((
                                        t(lang, "Search").to_string(),
                                        q_raw.clone(),
                                        eng_home.query_url(&q_raw),
                                    ));
                                    for s in home_remote_sugg.read().iter().take(8) {
                                        if !s.trim().is_empty() && s.trim() != q_raw {
                                            rows.push((
                                                t(lang, "Suggested").to_string(),
                                                s.clone(),
                                                eng_home.query_url(s),
                                            ));
                                        }
                                    }
                                    rows.truncate(9);
                                }
                            }
                            rows
                        };
                        rsx! {
                            div { class: "fx-page fx-home-page", style: "{home_style}",
                                if show_logo {
                                    div { class: "fx-home-logo",
                                        img { class: "fx-home-logo-img", src: "{app_icon_data_uri()}", alt: "", draggable: "false" }
                                        div { class: "fx-home-logo-text", "VOID BROWSER" }
                                    }
                                }
                                if show_search {
                                    div { class: "fx-home-search-wrap",
                                        form { class: "fx-home-search", onsubmit: move |evt| {
                                            evt.prevent_default();
                                            let q = home_search_sig.read().clone();
                                            if !q.trim().is_empty() {
                                                nav_home_search(eng_home.query_url(q.trim()));
                                            }
                                        },
                                            input { class: "fx-input fx-home-search-input", value: "{home_search_sig}", oninput: move |evt| home_search_sig.set(evt.value()), placeholder: "{tr(lang, \"Search the web…\", \"Шукати в мережі…\")}" }
                                        }
                                        if !home_sugg_rows.is_empty() {
                                            div { class: "fx-home-sugg",
                                                for (kind, text, target) in home_sugg_rows.iter() {
                                                    {
                                                        let mut nav_s = nav_home_sugg.clone();
                                                        let mut hs_sugg = home_search_sig;
                                                        let target_c = target.clone();
                                                        let kind_c = kind.clone();
                                                        let text_c = text.clone();
                                                        rsx! {
                                                            button { class: "fx-home-sugg-item",
                                                                onmousedown: move |evt| {
                                                                    evt.stop_propagation();
                                                                    hs_sugg.set(String::new());
                                                                    nav_s(target_c.clone());
                                                                },
                                                                span { class: "fx-check-box", span { class: "fx-check", "✓" } }
                                                                span { class: "fx-badge", "{kind_c}" }
                                                                span { class: "fx-addr-item-text", "{text_c}" }
                                                                span { class: "fx-small", "{target_c}" }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if show_short {
                                    div { class: "fx-home-section-title", "{tr(lang, \"Your shortcuts\", \"Ваші швидкі переходи\")}" }
                                    div { class: "fx-home-tiles",
                                        for (label, url) in tiles.iter() {
                                            {
                                                let mut nav_t = nav_home_tile.clone();
                                                let url_c = url.clone();
                                                let initial_c = label.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('V');
                                                rsx! {
                                                    button { class: "fx-home-tile", title: "{url_c}", onclick: move |_| nav_t(url_c.clone()),
                                                        span { class: "fx-home-tile-letter", "{initial_c}" }
                                                        span { class: "fx-home-tile-label", "{label}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if show_widgets {
                                    div { class: "fx-home-section-title", "{tr(lang, \"Widgets\", \"Віджети\")}" }
                                    div { class: "fx-home-widgets",
                                        if w_clock {
                                            div { class: "fx-home-widget fx-worldclock",
                                                for (city, sub, time_s) in world_clocks.iter() {
                                                    div { class: "fx-worldclock-row",
                                                        span { class: "fx-worldclock-city",
                                                            span { class: "fx-worldclock-name", "{city}" }
                                                            span { class: "fx-worldclock-sub", "{sub}" }
                                                        }
                                                        span { class: "fx-worldclock-time", "{time_s}" }
                                                    }
                                                }
                                            }
                                        }
                                        if w_timer {
                                            div { class: "fx-home-widget fx-timer-widget",
                                                div { class: "fx-timer-ring-wrap",
                                                    svg { class: "fx-timer-ring", view_box: "0 0 120 120",
                                                        circle { class: "fx-timer-ring-bg", cx: "60", cy: "60", r: "54" }
                                                        circle { class: "fx-timer-ring-fg", cx: "60", cy: "60", r: "54", stroke_dasharray: "{timer_circ}", stroke_dashoffset: "{timer_dashoff}" }
                                                    }
                                                    button { class: "fx-timer-play", onclick: move |_| { let r = *timer_run_sig.read(); timer_run_sig.set(!r); }, if timer_run_now { "❚❚" } else { "▶" } }
                                                }
                                                div { class: "fx-timer-controls",
                                                    button { class: "fx-timer-adj", onclick: move |_| { let nt = (*timer_total_sig.read()).saturating_sub(60).max(60); timer_total_sig.set(nt); let nr = (*timer_rem_sig.read()).saturating_sub(60).max(60); timer_rem_sig.set(nr); }, "−" }
                                                    span { class: "fx-timer-time", "{timer_text}" }
                                                    button { class: "fx-timer-adj", onclick: move |_| { let nt = (*timer_total_sig.read()) + 60; timer_total_sig.set(nt); let nr = (*timer_rem_sig.read()) + 60; timer_rem_sig.set(nr); }, "+" }
                                                }
                                                div { class: "fx-timer-mode",
                                                    button { class: if timer_focus_now { "fx-timer-mode-btn active" } else { "fx-timer-mode-btn" }, onclick: move |_| { timer_focus_sig.set(true); timer_total_sig.set(1500); timer_rem_sig.set(1500); timer_run_sig.set(false); }, "{t(lang, \"Focus\")}" }
                                                    button { class: if timer_focus_now { "fx-timer-mode-btn" } else { "fx-timer-mode-btn active" }, onclick: move |_| { timer_focus_sig.set(false); timer_total_sig.set(300); timer_rem_sig.set(300); timer_run_sig.set(false); }, "{t(lang, \"Break\")}" }
                                                }
                                            }
                                        }
                                        if w_lists {
                                            div { class: "fx-home-widget",
                                                div { class: "fx-home-widget-title", "{tr(lang, \"Lists\", \"Списки\")}" }
                                                div { class: "fx-row", style: "flex-wrap:nowrap;",
                                                    input { class: "fx-input", style: "flex:1; min-width:0;", value: "{home_list_sig}", oninput: move |evt| home_list_sig.set(evt.value()), placeholder: "{tr(lang, \"Add a line…\", \"Додати рядок…\")}" }
                                                    button { class: "fx-pill-btn", style: "flex:0 0 auto;", onclick: move |_| {
                                                        let v = home_list_sig2.read().clone();
                                                        let v = v.trim().to_string();
                                                        if !v.is_empty() {
                                                            let mut w = settings_home_lists.write();
                                                            if w.home_lists.len() < 50 {
                                                                w.home_lists.push(v);
                                                            }
                                                        }
                                                        home_list_sig2.set(String::new());
                                                    }, "+" }
                                                }
                                                div { class: "fx-list",
                                                    for (idx, line) in home_lists_now.iter().enumerate() {
                                                        {
                                                            let mut sdel = settings_home_lists2;
                                                            rsx! {
                                                                div { class: "fx-list-row",
                                                                    span { class: "fx-small", "{line}" }
                                                                    button { class: "fx-pill-btn", style: "height:26px; padding:0 8px;", onclick: move |_| { let mut w = sdel.write(); if idx < w.home_lists.len() { w.home_lists.remove(idx); } }, "×" }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if w_pic {
                                            div { class: "fx-home-widget fx-home-picture", style: if home_pic_now.is_empty() { format!("background:{pic_grad};") } else { format!("background-image:url({home_pic_now}); background-size:cover; background-position:center;") },
                                                div { class: "fx-home-widget-title", "{tr(lang, \"Picture of the day\", \"Картина дня\")}" }
                                                div { class: "fx-small", "{date_text}" }
                                                if !home_pic_now.is_empty() {
                                                    div { class: "fx-small", "Wikimedia Commons" }
                                                }
                                            }
                                        }
                                        if w_weather {
                                            div { class: "fx-home-widget fx-weather-widget",
                                                div { class: "fx-weather-head",
                                                    span { class: "fx-weather-city", "Stryi" }
                                                    button { class: "fx-weather-dots", title: "{tr(lang, \"Weather\", \"Погода\")}", onclick: move |_| nav_home_weather(eng_weather.query_url("Stryi weather")), "…" }
                                                }
                                                match weather_now {
                                                    Some((temp, hi, lo, _code)) => rsx! {
                                                        div { class: "fx-weather-main",
                                                            span { class: "fx-weather-icon", "{weather_icon}" }
                                                            div { class: "fx-weather-temps",
                                                                div { class: "fx-weather-temp", "{temp}°C" }
                                                                div { class: "fx-weather-hilo",
                                                                    span { "↑{hi}°" }
                                                                    span { "↓{lo}°" }
                                                                }
                                                            }
                                                        }
                                                        div { class: "fx-small fx-weather-src", "Open-Meteo" }
                                                    },
                                                    None => rsx! {
                                                        p { class: "fx-small", "{tr(lang, \"Loading weather…\", \"Завантаження погоди…\")}" }
                                                        button { class: "fx-pill-btn", onclick: move |_| nav_home_weather2(eng_weather2.query_url("weather Stryi")), "{tr(lang, \"Check weather\", \"Перевірити погоду\")}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if current_url == "about:settings" {
                    div { class: "fx-page",
                        onmousedown: move |_| {
                            // Any stuck drag/menu state from earlier
                            // manipulations is cleared here so Settings
                            // controls can never feel "dead" because of it.
                            debug_log("settings page mousedown (clear stuck drag/menu)");
                            drag_tab_id.set(None);
                            drag_start.set(None);
                            drag_offset.set((0.0, 0.0));
                            show_overflow_menu.set(false);
                            show_account_menu.set(false);
                            show_downloads_panel.set(false);
                        },
                        h1 { class: "fx-h1", "{t(lang_now, \"Settings\")}" }
                        {
                            let mut save_click = save_now_all;
                            let mut reload_click = reload_browser;
                            let note_now = save_note.read().clone();
                            rsx! {
                                div { class: "fx-row", style: "margin-bottom:14px;",
                                    button { class: "fx-pill-btn", onclick: move |_| save_click(), "{t(lang_now, \"Save settings\")}" }
                                    button { class: "fx-pill-btn fx-reload-btn", onclick: move |_| reload_click(), "{t(lang_now, \"Reload browser\")}" }
                                    span { class: "fx-small", "{note_now}" }
                                }
                            }
                        }
                        div { class: "fx-settings-layout",
                            div { class: "fx-settings-nav",
                                { let mut sec0 = settings_section; rsx! { button { class: if *sec0.read() == 0 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> General(0)"); sec0.set(0); }, "{tr(lang_now, \"General\", \"Загальне\")}" } } }
                                if *settings_section.read() == 0 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-gen-start"); jump_sub.set("g-gen-start".to_string()); }, "{t(lang_now, \"Start page\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-gen-search"); jump_sub.set("g-gen-search".to_string()); }, "{t(lang_now, \"Search engine\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-gen-home"); jump_sub.set("g-gen-home".to_string()); }, "{t(lang_now, \"Home page content\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-gen-addr"); jump_sub.set("g-gen-addr".to_string()); }, "{t(lang_now, \"Address results\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-gen-reset"); jump_sub.set("g-gen-reset".to_string()); }, "{t(lang_now, \"Reset defaults\")}" }
                                } } } }
                                { let mut sec1 = settings_section; rsx! { button { class: if *sec1.read() == 1 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Appearance(1)"); sec1.set(1); }, "{tr(lang_now, \"Appearance\", \"Вигляд\")}" } } }
                                if *settings_section.read() == 1 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-theme"); jump_sub.set("g-app-theme".to_string()); }, "{t(lang_now, \"Theme mode & presets\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-accent"); jump_sub.set("g-app-accent".to_string()); }, "{t(lang_now, \"Theme accent\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-topbar"); jump_sub.set("g-app-topbar".to_string()); }, "{t(lang_now, \"Top bar & background\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-preview"); jump_sub.set("g-app-preview".to_string()); }, "{t(lang_now, \"Live preview\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-density"); jump_sub.set("g-app-density".to_string()); }, "{t(lang_now, \"Window density\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-wallpapers"); jump_sub.set("g-app-wallpapers".to_string()); }, "{t(lang_now, \"Home backdrops\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-app-related"); jump_sub.set("g-app-related".to_string()); }, "{t(lang_now, \"Related settings\")}" }
                                } } } }
                                { let mut sec2 = settings_section; rsx! { button { class: if *sec2.read() == 2 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Interface(2)"); sec2.set(2); }, "{tr(lang_now, \"Interface\", \"Інтерфейс\")}" } } }
                                if *settings_section.read() == 2 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-int-tabs"); jump_sub.set("g-int-tabs".to_string()); }, "Tabs & sidebar" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-int-display"); jump_sub.set("g-int-display".to_string()); }, "{t(lang_now, \"Compact & animation\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-int-font"); jump_sub.set("g-int-font".to_string()); }, "{t(lang_now, \"Font scale\")}" }
                                } } } }
                                { let mut sec3 = settings_section; rsx! { button { class: if *sec3.read() == 3 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Integrations(3)"); sec3.set(3); }, "{tr(lang_now, \"Integrations\", \"Інтеграції\")}" } } }
                                if *settings_section.read() == 3 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-intgr-discord"); jump_sub.set("g-intgr-discord".to_string()); }, "{t(lang_now, \"Discord\")}" }
                                } } } }
                                { let mut sec4 = settings_section; rsx! { button { class: if *sec4.read() == 4 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Performance(4)"); sec4.set(4); }, "{tr(lang_now, \"Performance\", \"Продуктивність\")}" } } }
                                if *settings_section.read() == 4 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-perf-loading"); jump_sub.set("g-perf-loading".to_string()); }, "Page loading" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-perf-anim"); jump_sub.set("g-perf-anim".to_string()); }, "{t(lang_now, \"Animations\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-perf-recent"); jump_sub.set("g-perf-recent".to_string()); }, "{t(lang_now, \"Recent pages\")}" }
                                } } } }
                                { let mut sec5 = settings_section; rsx! { button { class: if *sec5.read() == 5 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Profile(5)"); sec5.set(5); }, "{tr(lang_now, \"Profile & security\", \"Профіль і безпека\")}" } } }
                                if *settings_section.read() == 5 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-prof-history"); jump_sub.set("g-prof-history".to_string()); }, "{t(lang_now, \"History in your profile\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-prof-cookies"); jump_sub.set("g-prof-cookies".to_string()); }, "{t(lang_now, \"Cookies & JavaScript\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-prof-downloads"); jump_sub.set("g-prof-downloads".to_string()); }, "{t(lang_now, \"Download behaviour\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-prof-passwords"); jump_sub.set("g-prof-passwords".to_string()); }, "{t(lang_now, \"Password manager\")}" }
                                } } } }
                                { let mut sec7 = settings_section; rsx! { button { class: if *sec7.read() == 7 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Accounts(7)"); sec7.set(7); }, "{tr(lang_now, \"Accounts\", \"Облікові записи\")}" } } }
                                if *settings_section.read() == 7 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-acc-active"); jump_sub.set("g-acc-active".to_string()); }, "{t(lang_now, \"Active account\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-acc-manager"); jump_sub.set("g-acc-manager".to_string()); }, "{t(lang_now, \"Accounts manager\")}" }
                                } } } }
                                { let mut sec6 = settings_section; rsx! { button { class: if *sec6.read() == 6 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Experimental(6)"); sec6.set(6); }, "{tr(lang_now, \"Experimental\", \"Експериментальне\")}" } } }
                                if *settings_section.read() == 6 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-exp-account"); jump_sub.set("g-exp-account".to_string()); }, "{t(lang_now, \"Account button\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-exp-provider"); jump_sub.set("g-exp-provider".to_string()); }, "{t(lang_now, \"Provider profile\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-exp-ai"); jump_sub.set("g-exp-ai".to_string()); }, "{t(lang_now, \"AI features\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-exp-notes"); jump_sub.set("g-exp-notes".to_string()); }, "{t(lang_now, \"Tab notes\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-exp-browsing"); jump_sub.set("g-exp-browsing".to_string()); }, "Browsing trials" }
                                } } } }
                                { let mut sec8 = settings_section; rsx! { button { class: if *sec8.read() == 8 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Accessibility(8)"); sec8.set(8); }, "{tr(lang_now, \"Accessibility\", \"Доступність\")}" } } }
                                if *settings_section.read() == 8 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-zoom"); jump_sub.set("g-a11y-zoom".to_string()); }, "{t(lang_now, \"Zoom & text size\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-fonts"); jump_sub.set("g-a11y-fonts".to_string()); }, "{t(lang_now, \"Fonts\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-colors"); jump_sub.set("g-a11y-colors".to_string()); }, "{t(lang_now, \"Website colours\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-motion"); jump_sub.set("g-a11y-motion".to_string()); }, "{t(lang_now, \"Motion & links\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-keys"); jump_sub.set("g-a11y-keys".to_string()); }, "{t(lang_now, \"Keyboard & scrolling\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-a11y-shortcuts"); jump_sub.set("g-a11y-shortcuts".to_string()); }, "{t(lang_now, \"Shortcuts list\")}" }
                                } } } }
                                { let mut sec9 = settings_section; rsx! { button { class: if *sec9.read() == 9 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> Launch(9)"); sec9.set(9); }, "{tr(lang_now, \"At launch\", \"При запуску\")}" } } }
                                if *settings_section.read() == 9 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-launch-restore"); jump_sub.set("g-launch-restore".to_string()); }, "{t(lang_now, \"Previous session\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-launch-auto"); jump_sub.set("g-launch-auto".to_string()); }, "{t(lang_now, \"Start with Windows\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-launch-default"); jump_sub.set("g-launch-default".to_string()); }, "{t(lang_now, \"Default browser\")}" }
                                } } } }
                                { let mut sec10 = settings_section; rsx! { button { class: if *sec10.read() == 10 { "fx-settings-nav-btn active" } else { "fx-settings-nav-btn" }, onclick: move |_| { debug_log("settings nav -> About(10)"); sec10.set(10); }, "{tr(lang_now, \"About Void\", \"Про Void\")}" } } }
                                if *settings_section.read() == 10 { { let mut closed_sub = settings_closed_groups; let mut jump_sub = settings_jump; rsx! { div { class: "fx-settings-subnav",
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-about-info"); jump_sub.set("g-about-info".to_string()); }, "{t(lang_now, \"This build\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-about-launcher"); jump_sub.set("g-about-launcher".to_string()); }, "{t(lang_now, \"Also from the makers\")}" }
                                    button { class: "fx-settings-subnav-btn", onclick: move |_| { let mut w = closed_sub.write(); w.retain(|g| g != "g-about-langs"); jump_sub.set("g-about-langs".to_string()); }, "{t(lang_now, \"Display language\")}" }
                                } } } }
                            }
                            div { class: "fx-settings-main",
                            if *settings_section.read() == 1 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Appearance\", \"Вигляд\")}" }
                                { settings_group_header(settings_closed_groups, "g-app-theme", "Theme mode & presets") }
                                if settings_group_open(settings_closed_groups, "g-app-theme") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Theme mode\")}" },
                                    { let mut smd = settings; rsx! {
                                        div { class: "fx-segmented",
                                            button { class: if smd.read().theme_mode == "system" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| { let mut w = smd.write(); w.theme_mode = "system".to_string(); w.dark_mode = os_dark_mode(); }, "{t(lang_now, \"Follow Windows\")}" }
                                            button { class: if smd.read().theme_mode == "light" || (smd.read().theme_mode.is_empty() && !smd.read().dark_mode) { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| { let mut w = smd.write(); w.theme_mode = "light".to_string(); w.dark_mode = false; }, "{t(lang_now, \"Always light\")}" }
                                            button { class: if smd.read().theme_mode == "dark" || (smd.read().theme_mode.is_empty() && smd.read().dark_mode) { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| { let mut w = smd.write(); w.theme_mode = "dark".to_string(); w.dark_mode = true; }, "{t(lang_now, \"Always dark\")}" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Theme presets\")}" },
                                    { let mut stp = settings; rsx! {
                                        div { class: "fx-accent-swatches",
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = stp.write(); w.dark_mode = true; w.theme_mode = "dark".to_string(); w.accent = "purple".to_string(); w.accent_rgb.clear(); w.plasma_base = true; w.bg_gradient.clear(); w.bg_color.clear(); }, "{t(lang_now, \"Midnight Plasma\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = stp.write(); w.dark_mode = false; w.theme_mode = "light".to_string(); w.accent = "blue".to_string(); w.accent_rgb.clear(); w.plasma_base = true; w.bg_gradient.clear(); w.bg_color.clear(); }, "{t(lang_now, \"Arctic Light\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = stp.write(); w.dark_mode = true; w.theme_mode = "dark".to_string(); w.accent = "orange".to_string(); w.accent_rgb.clear(); w.plasma_base = false; w.bg_gradient = "sunset".to_string(); w.bg_color.clear(); }, "{t(lang_now, \"Sunset Vibes\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = stp.write(); w.dark_mode = true; w.theme_mode = "dark".to_string(); w.accent = "green".to_string(); w.accent_rgb.clear(); w.plasma_base = false; w.bg_gradient = "forest".to_string(); w.bg_color.clear(); }, "Forest Mono" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = stp.write(); w.dark_mode = true; w.theme_mode = "dark".to_string(); w.accent = "teal".to_string(); w.accent_rgb.clear(); w.plasma_base = false; w.bg_gradient = "aurora".to_string(); w.bg_color.clear(); }, "{t(lang_now, \"Aurora Borealis\")}" }
                                        }
                                    } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-accent", "Theme accent") }
                                if settings_group_open(settings_closed_groups, "g-app-accent") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Preset\")}" },
                                    { let mut swa = settings; rsx! {
                                        div { class: "fx-accent-swatches",
                                            button { class: if swa.read().accent == "purple" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#7c5cff", title: "{t(lang_now, \"Purple\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "purple".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "blue" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#3b82f6", title: "{t(lang_now, \"Blue\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "blue".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "green" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#22c55e", title: "{t(lang_now, \"Green\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "green".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "orange" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#f97316", title: "{t(lang_now, \"Orange\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "orange".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "red" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#ef4444", title: "{t(lang_now, \"Red\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "red".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "pink" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#ec4899", title: "{t(lang_now, \"Pink\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "pink".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "cyan" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#06b6d4", title: "{t(lang_now, \"Cyan\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "cyan".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "amber" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#f59e0b", title: "{t(lang_now, \"Amber\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "amber".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "lime" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#84cc16", title: "{t(lang_now, \"Lime\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "lime".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "teal" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#14b8a6", title: "{t(lang_now, \"Teal\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "teal".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "indigo" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#6366f1", title: "{t(lang_now, \"Indigo\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "indigo".to_string(); w.accent_rgb.clear(); } }
                                            button { class: if swa.read().accent == "rose" && !is_valid_hex_color(&swa.read().accent_rgb) { "fx-swatch active" } else { "fx-swatch" }, style: "background:#f43f5e", title: "{t(lang_now, \"Rose\")}", onclick: move |_| { let mut w = swa.write(); w.accent = "rose".to_string(); w.accent_rgb.clear(); } }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Custom color\")}" },
                                    { let mut sap = settings; rsx! {
                                        div { class: "fx-accent-custom",
                                            input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&sap.read().accent_rgb) { sap.read().accent_rgb.clone() } else { "#7c5cff".to_string() }, oninput: move |evt| sap.write().accent_rgb = evt.value() }
                                            input { class: "fx-input fx-accent-hex", placeholder: "#7c5cff", value: "{sap.read().accent_rgb.clone()}", oninput: move |evt| sap.write().accent_rgb = evt.value() }
                                        }
                                    } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-topbar", "Top bar & background") }
                                if settings_group_open(settings_closed_groups, "g-app-topbar") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Top bar color\")}" },
                                    { let mut stc = settings; rsx! {
                                        div { class: "fx-accent-custom",
                                            input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&stc.read().chrome_color) { stc.read().chrome_color.clone() } else { "#232946".to_string() }, oninput: move |evt| stc.write().chrome_color = evt.value() }
                                            input { class: "fx-input fx-accent-hex", placeholder: "{t(lang_now, \"Theme\")}", value: "{stc.read().chrome_color.clone()}", oninput: move |evt| stc.write().chrome_color = evt.value() }
                                            button { class: "fx-pill-btn", onclick: move |_| stc.write().chrome_color.clear(), "{t(lang_now, \"Theme\")}" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Top bar opacity %\")}" },
                                    { let mut sco = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            input { r#type: "range", min: "10", max: "100", value: "{sco.read().chrome_opacity}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { sco.write().chrome_opacity = v.clamp(10, 100); } } }
                                            input { class: "fx-input", style: "max-width:64px;", r#type: "number", min: "10", max: "100", value: "{sco.read().chrome_opacity}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { sco.write().chrome_opacity = v.clamp(10, 100); } } }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Background color\")}" },
                                    { let mut sbg = settings; rsx! {
                                        div { class: "fx-accent-custom",
                                            input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&sbg.read().bg_color) { sbg.read().bg_color.clone() } else { "#0b1020".to_string() }, oninput: move |evt| { let mut w = sbg.write(); w.bg_color = evt.value(); w.bg_gradient.clear(); w.bg_image.clear(); } }
                                            input { class: "fx-input fx-accent-hex", placeholder: "{t(lang_now, \"Theme\")}", value: "{sbg.read().bg_color.clone()}", oninput: move |evt| { let mut w = sbg.write(); w.bg_color = evt.value(); w.bg_gradient.clear(); } }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = sbg.write(); w.bg_color.clear(); w.bg_gradient.clear(); w.bg_image.clear(); }, "{t(lang_now, \"Theme\")}" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Background gradient\")}" },
                                    { let mut sgr = settings; rsx! {
                                        div { class: "fx-accent-swatches",
                                            button { class: if sgr.read().bg_gradient == "sunset" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#2b1055,#ff9a8b)", title: "{t(lang_now, \"Sunset\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "sunset".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "ocean" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#0f2027,#2c5364)", title: "{t(lang_now, \"Ocean\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "ocean".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "forest" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#0b2618,#3f6212)", title: "{t(lang_now, \"Forest\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "forest".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "mono" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#18181b,#3f3f46)", title: "Mono", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "mono".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "dawn" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#fde68a,#fbcfe8 55%,#bfdbfe)", title: "{t(lang_now, \"Dawn\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "dawn".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "midnight" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#020617,#1e293b)", title: "{t(lang_now, \"Midnight\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "midnight".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "aurora" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#065f46,#4c1d95 70%,#0ea5e9)", title: "{t(lang_now, \"Aurora\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "aurora".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                            button { class: if sgr.read().bg_gradient == "crimson" { "fx-swatch active" } else { "fx-swatch" }, style: "background:linear-gradient(135deg,#450a0a,#991b1b 60%,#111827)", title: "{t(lang_now, \"Crimson\")}", onclick: move |_| { let mut w = sgr.write(); w.bg_gradient = "crimson".to_string(); w.bg_color.clear(); w.bg_image.clear(); } }
                                        }
                                    } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"The top bar color paints the window/tab/navigation strip. A background color or gradient replaces the app background behind the page area (background images were removed).\")}" }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"KDE Plasma base\")}" },
                                    { let mut spl = settings; rsx! { input { r#type: "checkbox", checked: spl.read().plasma_base, onchange: move |evt| spl.write().plasma_base = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"A valid custom #RRGGBB color overrides the preset; the second accent color is derived from it automatically.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-avatar", "Avatar") }
                                if settings_group_open(settings_closed_groups, "g-app-avatar") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Profile avatar\")}" },
                                    { let mut sav = settings; rsx! {
                                        div { class: "fx-accent-custom",
                                            span { class: "fx-avatar-preview",
                                                if !sav.read().avatar_image_url.is_empty() {
                                                    img { src: "{sav.read().avatar_image_url.clone()}", alt: "", draggable: "false" }
                                                } else {
                                                    "V"
                                                }
                                            }
                                            button { class: "fx-pill-btn", onclick: move |_| { if let Some(url) = pick_avatar_data_url() { sav.write().avatar_image_url = url; } }, "{t(lang_now, \"Upload your avatar\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sav.write().avatar_image_url.clear(), "{t(lang_now, \"Clear\")}" }
                                        }
                                    } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Shown instead of the letter in the account menu and nav bar. Empty = letter avatar. Per-account avatars take priority.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-preview", "Live preview") }
                                if settings_group_open(settings_closed_groups, "g-app-preview") {
                                div { class: "fx-theme-preview",
                                    div { class: "fx-preview-bar", span { "VOID BROWSER" }, span { class: "fx-preview-window-controls", span { class: "fx-icon fx-icon-min" } span { class: "fx-icon fx-icon-max" } span { class: "fx-icon fx-icon-close" } } }
                                    div { class: "fx-preview-tabs",
                                        span { class: "fx-preview-tab active", "{t(lang_now, \"Example tab\")}" }
                                        span { class: "fx-preview-tab", "{t(lang_now, \"Another tab\")}" }
                                    }
                                    div { class: "fx-preview-nav",
                                        span { class: "fx-preview-btn", span { class: "fx-icon fx-icon-chevron fx-icon-chevron-left" } }
                                        span { class: "fx-preview-btn", span { class: "fx-icon fx-icon-chevron fx-icon-chevron-right" } }
                                        span { class: "fx-preview-btn", span { class: "fx-icon fx-icon-reload" } }
                                        span { class: "fx-preview-url", "https://www.google.com/" }
                                        span { class: "fx-preview-btn", span { class: "fx-icon fx-icon-gear" } }
                                    }
                                    div { class: "fx-preview-page",
                                        span { class: "fx-preview-line", style: "width:64%" }
                                        span { class: "fx-preview-line", style: "width:41%; background:var(--accent2); opacity:.8" }
                                        span { class: "fx-preview-line", style: "width:52%" }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-density", "Window density") }
                                if settings_group_open(settings_closed_groups, "g-app-density") {
                                div { class: "fx-row", span { class: "fx-small", "Chrome density" },
                                    { let mut sdn = settings; rsx! {
                                        div { class: "fx-segmented",
                                            button { class: if sdn.read().window_density == "auto" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| sdn.write().window_density = "auto".to_string(), "{t(lang_now, \"Match window\")}" }
                                            button { class: if sdn.read().window_density.is_empty() || sdn.read().window_density == "standard" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| sdn.write().window_density = "standard".to_string(), "{t(lang_now, \"Standard spacing\")}" }
                                            button { class: if sdn.read().window_density == "compact" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| sdn.write().window_density = "compact".to_string(), "{t(lang_now, \"Compact spacing\")}" }
                                            button { class: if sdn.read().window_density == "touch" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| sdn.write().window_density = "touch".to_string(), "{t(lang_now, \"Roomy touch spacing\")}" }
                                        }
                                    } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Compact spacing shrinks the whole top chrome exactly like the manual Compact tabs toggle (Interface) — either one turns it on. Touch spacing enlarges tap targets. “Match window” currently follows the manual toggle; automatic shrinking by window width is not applied, to avoid surprise layout jumps.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-wallpapers", "Home backdrops") }
                                if settings_group_open(settings_closed_groups, "g-app-wallpapers") {
                                p { class: "fx-small", {t(lang_now, "Per-search-engine backdrops for the built-in home page (General → pick “Built-in home page” as start page). The picture for the currently selected search engine wins; the shared fallback below is used when an engine has none. Client-side only: the file is read once when you pick it (max 3 MB, stored in your profile settings) and decoded by the browser only while the home page is open — no network, no polling, no effect on other pages.")} }
                                {
                                    let global_wall = settings.read().home_wallpaper.clone();
                                    let mut swg = settings;
                                    let mut swg2 = settings;
                                    rsx! {
                                        div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Shared fallback backdrop\")}" },
                                            if !global_wall.is_empty() {
                                                img { class: "fx-wall-thumb", src: "{global_wall}", alt: "", draggable: "false" }
                                            } else {
                                                span { class: "fx-small", "{t(lang_now, \"(none)\")}" }
                                            }
                                            button { class: "fx-pill-btn", onclick: move |_| { if let Some(url) = pick_wallpaper_data_url() { swg.write().home_wallpaper = url; } }, "{t(lang_now, \"Choose image…\")}" }
                                            if !global_wall.is_empty() {
                                                button { class: "fx-pill-btn", onclick: move |_| swg2.write().home_wallpaper.clear(), "{t(lang_now, \"Clear\")}" }
                                            }
                                        }
                                    }
                                }
                                {
                                    let walls_now = settings.read().engine_wallpapers.clone();
                                    rsx! {
                                        for eng in SearchEngine::all().iter() {
                                            {
                                                let key = eng.key().to_string();
                                                let name_now = eng.name().to_string();
                                                let cur_wall = walls_now.get(eng.key()).cloned().unwrap_or_default();
                                                let mut swe = settings;
                                                let mut swe2 = settings;
                                                let key_c = key.clone();
                                                let key_c2 = key.clone();
                                                rsx! {
                                                    div { class: "fx-row", span { class: "fx-small", "{name_now} backdrop" },
                                                        if !cur_wall.is_empty() {
                                                            img { class: "fx-wall-thumb", src: "{cur_wall}", alt: "", draggable: "false" }
                                                        } else {
                                                            span { class: "fx-small", "{t(lang_now, \"(none — uses shared fallback)\")}" }
                                                        }
                                                        button { class: "fx-pill-btn", onclick: move |_| { if let Some(url) = pick_wallpaper_data_url() { swe.write().engine_wallpapers.insert(key_c.clone(), url); } }, "{t(lang_now, \"Choose image…\")}" }
                                                        if !cur_wall.is_empty() {
                                                            button { class: "fx-pill-btn", onclick: move |_| { swe2.write().engine_wallpapers.remove(&key_c2); }, "{t(lang_now, \"Clear\")}" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-app-related", "Related settings") }
                                if settings_group_open(settings_closed_groups, "g-app-related") {
                                { let mut sec_r1 = settings_section; let mut closed_r1 = settings_closed_groups; let mut jump_r1 = settings_jump; rsx! { div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Zoom, fonts & page colours\")}" } button { class: "fx-pill-btn", onclick: move |_| { sec_r1.set(8); let mut w = closed_r1.write(); w.retain(|g| g != "g-a11y-zoom"); jump_r1.set("g-a11y-zoom".to_string()); }, "{t(lang_now, \"Open Accessibility\")}" } } } }
                                { let mut sec_r2 = settings_section; let mut closed_r2 = settings_closed_groups; let mut jump_r2 = settings_jump; rsx! { div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Site appearance follows the mode above\")}" } button { class: "fx-pill-btn", onclick: move |_| { sec_r2.set(2); let mut w = closed_r2.write(); w.retain(|g| g != "g-int-font"); jump_r2.set("g-int-font".to_string()); }, "{t(lang_now, \"Open Interface fonts\")}" } } } }
                                { let mut sec_r3 = settings_section; let mut closed_r3 = settings_closed_groups; let mut jump_r3 = settings_jump; rsx! { div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Start page & built-in home\")}" } button { class: "fx-pill-btn", onclick: move |_| { sec_r3.set(0); let mut w = closed_r3.write(); w.retain(|g| g != "g-gen-start"); jump_r3.set("g-gen-start".to_string()); }, "{t(lang_now, \"Open General start page\")}" } } } }
                                { let mut closed_r4 = settings_closed_groups; let mut jump_r4 = settings_jump; rsx! { div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Theme gallery & presets\")}" } button { class: "fx-pill-btn", onclick: move |_| { let mut w = closed_r4.write(); w.retain(|g| g != "g-app-theme"); jump_r4.set("g-app-theme".to_string()); }, "{t(lang_now, \"Show theme presets\")}" } } } }
                                }
                            }
                            } else if *settings_section.read() == 2 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Interface\", \"Інтерфейс\")}" }
                                { settings_group_header(settings_closed_groups, "g-int-tabs", "Tabs & sidebar") }
                                if settings_group_open(settings_closed_groups, "g-int-tabs") {

                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Tabs position\")}" },
                                    { let mut stv = settings; rsx! {
                                        div { class: "fx-segmented",
                                            button { class: if !stv.read().tabs_vertical { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| stv.write().tabs_vertical = false, "{t(lang_now, \"Top (horizontal)\")}" }
                                            button { class: if stv.read().tabs_vertical { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| stv.write().tabs_vertical = true, "{t(lang_now, \"Left (vertical)\")}" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Sidebar width px\")}" },
                                    { let mut ssw = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            input { r#type: "range", min: "160", max: "360", value: "{ssw.read().sidebar_width}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u16>() { ssw.write().sidebar_width = v.clamp(160, 360); } } }
                                            input { class: "fx-input", style: "max-width:76px;", r#type: "number", min: "160", max: "360", value: "{ssw.read().sidebar_width}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u16>() { ssw.write().sidebar_width = v.clamp(160, 360); } } }
                                        }
                                    } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Vertical tabs live in a left sidebar that scrolls on its own; drag a tab down to reorder, drag right out of the sidebar to tear it into a window.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-int-display", "Compact & animation") }
                                if settings_group_open(settings_closed_groups, "g-int-display") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Compact tabs\")}" },
                                    { let mut s1 = settings; rsx! { input { r#type: "checkbox", checked: s1.read().compact_tabs, onchange: move |evt| s1.write().compact_tabs = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Animations\")}" },
                                    { let mut san = settings; rsx! { input { r#type: "checkbox", checked: san.read().animations, onchange: move |evt| san.write().animations = evt.checked() } } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-int-font", "Font scale") }
                                if settings_group_open(settings_closed_groups, "g-int-font") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Font scale (%, type a number)\")}" },
                                    { let mut sf = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = sf.write(); w.font_scale = w.font_scale.saturating_sub(5).clamp(50, 200); }, "−" }
                                            input { class: "fx-input", style: "max-width:84px; text-align:center;", r#type: "number", min: "50", max: "200", value: "{sf.read().font_scale}", onchange: move |evt| { if let Ok(v) = evt.value().parse::<u16>() { sf.write().font_scale = v.clamp(50, 200) as u8; } } }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = sf.write(); w.font_scale = (w.font_scale + 5).clamp(50, 200); }, "+" }
                                            button { class: "fx-pill-btn", onclick: move |_| sf.write().font_scale = 80, "80" }
                                            button { class: "fx-pill-btn", onclick: move |_| sf.write().font_scale = 100, "100" }
                                            button { class: "fx-pill-btn", onclick: move |_| sf.write().font_scale = 125, "125" }
                                            button { class: "fx-pill-btn", onclick: move |_| sf.write().font_scale = 150, "150" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "Auto scale by resolution" },
                                    { let mut sfa = settings; rsx! { input { r#type: "checkbox", checked: sfa.read().font_auto_scale, onchange: move |evt| sfa.write().font_auto_scale = evt.checked() } } }
                                }
                                p { class: "fx-small", "Default is 100. Type any value 50–200 (press Enter), or use −/+ and presets. Auto scale additionally multiplies by your window width relative to 1600px (clamped 85–120%), so text proportions survive small/large screens. Effective now: {((font_scale * 100.0).round() as u32)}%." }
                                p { class: "fx-small", {t(lang_now, "Compact tabs shrink the whole chrome: window bar, tab strip and navigation bar.")} }
                                }
                            }
                            } else if *settings_section.read() == 0 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"General\", \"Загальне\")}" }
                                { settings_group_header(settings_closed_groups, "g-gen-start", "Start page") }
                                if settings_group_open(settings_closed_groups, "g-gen-start") {
                                p { class: "fx-small", "{t(lang_now, \"Opens at browser start and in new tabs. Pick a preset or build your own list like a constructor — click a page in the list to make it the active start page.\")}" }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Browser start pages\")}" },
                                    { let mut spp = settings; rsx! {
                                        div { class: "fx-accent-swatches",
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "about:home"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "{t(lang_now, \"Built-in home page\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.google.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Google · Chrome" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.bing.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Bing" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://duckduckgo.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "DuckDuckGo" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://search.brave.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Brave" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.mozilla.org/firefox/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "{t(lang_now, \"Firefox\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.opera.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "{t(lang_now, \"Opera\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://vivaldi.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Vivaldi" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.yahoo.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Yahoo" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.aol.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "AOL" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.ecosia.org/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Ecosia" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.startpage.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Startpage" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.qwant.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Qwant" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.mojeek.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Mojeek" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.baidu.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Baidu" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.naver.com/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Naver" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let mut w = spp.write(); let url = "https://www.seznam.cz/"; let mut l = effective_start_pages(&w); if !l.iter().any(|x| x == url) { l.push(url.to_string()); } w.start_pages = l; w.homepage = url.to_string(); }, "Seznam" }
                                        }
                                    } }
                                }
                                {
                                    let list_now = effective_start_pages(&settings.read());
                                    let active_now = settings.read().homepage.clone();
                                    let list_len = list_now.len();
                                    rsx! {
                                        div { class: "fx-list",
                                            for (idx, url) in list_now.iter().enumerate() {
                                                {
                                                    let u = url.clone();
                                                    let is_active = u == active_now;
                                                    let domain_now = extract_domain(&u);
                                                    let mut sact = settings;
                                                    let mut sup = settings;
                                                    let mut sdown = settings;
                                                    let mut sdel = settings;
                                                    let u_del = u.clone();
                                                    rsx! {
                                                        div { class: "fx-list-row",
                                                            div { class: "fx-row", style: "flex-wrap:nowrap;",
                                                                if is_active { span { class: "fx-badge", "{t(lang_now, \"Active\")}" } }
                                                                button { class: "fx-linkbtn", style: "flex:1; min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap;", title: "{u}", onclick: move |_| sact.write().homepage = u.clone(), "{domain_now}" }
                                                                button { class: "fx-pill-btn", style: "height:30px; padding:0 9px; flex:0 0 auto; display:inline-flex; align-items:center; justify-content:center;", title: "Move up", onclick: move |_| { if idx > 0 { let mut w = sup.write(); let mut l = effective_start_pages(&w); if idx < l.len() { l.swap(idx, idx - 1); w.start_pages = l; } } }, span { class: "fx-icon fx-icon-chevron fx-icon-chevron-up" } }
                                                                button { class: "fx-pill-btn", style: "height:30px; padding:0 9px; flex:0 0 auto; display:inline-flex; align-items:center; justify-content:center;", title: "Move down", onclick: move |_| { if idx + 1 < list_len { let mut w = sdown.write(); let mut l = effective_start_pages(&w); if idx + 1 < l.len() { l.swap(idx, idx + 1); w.start_pages = l; } } }, span { class: "fx-icon fx-icon-chevron fx-icon-chevron-down" } }
                                                                button { class: "fx-pill-btn", style: "height:30px; padding:0 9px; flex:0 0 auto; display:inline-flex; align-items:center; justify-content:center;", title: "{t(lang_now, \"Remove\")}", onclick: move |_| { let mut w = sdel.write(); let mut l = effective_start_pages(&w); l.retain(|x| *x != u_del); if l.is_empty() { w.homepage = "https://www.google.com/".to_string(); } else if w.homepage == u_del { w.homepage = l[0].clone(); } w.start_pages = l; }, span { class: "fx-icon fx-icon-close" } }
                                                            }
                                                            span { class: "fx-small", style: "overflow:hidden; text-overflow:ellipsis; white-space:nowrap;", "{u}" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                {
                                    let mut draft = start_draft;
                                    let mut sadd = settings;
                                    rsx! {
                                        div { class: "fx-row", style: "flex-wrap:nowrap;",
                                            input { class: "fx-input", style: "flex:1; min-width:0;", placeholder: {t(lang_now, "Custom start page, e.g. my.site or https://example.com/")}, value: "{draft.read().clone()}", oninput: move |evt| draft.set(evt.value()) }
                                            button { class: "fx-pill-btn", style: "flex:0 0 auto;", onclick: move |_| {
                                                let raw = draft.read().clone();
                                                if !raw.trim().is_empty() {
                                                    let url = normalize_url_with_engine(&raw, &sadd.read().search_engine);
                                                    let mut w = sadd.write();
                                                    let mut l = effective_start_pages(&w);
                                                    if !l.iter().any(|x| *x == url) { l.push(url); }
                                                    w.start_pages = l;
                                                    draft.set(String::new());
                                                }
                                            }, "{t(lang_now, \"Add page\")}" }
                                        }
                                    }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Active start page (manual)\")}" },
                                    { let mut s4 = settings; rsx! { input { class: "fx-input", style: "flex:1; min-width:0;", value: "{s4.read().homepage}", oninput: move |evt| s4.write().homepage = evt.value() } } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-gen-home", "Home page content") }
                                if settings_group_open(settings_closed_groups, "g-gen-home") {
                                p { class: "fx-small", {t(lang_now, "What the built-in home page (about:home — pick “Built-in home page” above as your start page) shows. Backdrop pictures per search engine live in Appearance → Home backdrops.")} }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show the Void mark at the top\")}" },
                                    { let mut sh1 = settings; rsx! { input { r#type: "checkbox", checked: sh1.read().home_show_logo, onchange: move |evt| sh1.write().home_show_logo = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show the big search box in the middle\")}" },
                                    { let mut sh2 = settings; rsx! { input { r#type: "checkbox", checked: sh2.read().home_show_search, onchange: move |evt| sh2.write().home_show_search = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show shortcut tiles (your most visited places)\")}" },
                                    { let mut sh3 = settings; rsx! { input { r#type: "checkbox", checked: sh3.read().home_show_shortcuts, onchange: move |evt| sh3.write().home_show_shortcuts = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Shortcut tile rows\")}" },
                                    { let mut sh4 = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:150px;", value: "{sh4.read().home_shortcut_rows.clamp(1, 4)}",
                                            onchange: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { sh4.write().home_shortcut_rows = v.clamp(1, 4); } },
                                            option { value: "1", "{t(lang_now, \"1 row\")}" }
                                            option { value: "2", "{t(lang_now, \"2 rows\")}" }
                                            option { value: "3", "{t(lang_now, \"3 rows\")}" }
                                            option { value: "4", "{t(lang_now, \"4 rows\")}" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show home widgets\")}" },
                                    { let mut sh5 = settings; rsx! { input { r#type: "checkbox", checked: sh5.read().home_show_widgets, onchange: move |evt| sh5.write().home_show_widgets = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Clock widget\")}" },
                                    { let mut sh6 = settings; rsx! { input { r#type: "checkbox", checked: sh6.read().widget_clock, disabled: !sh6.read().home_show_widgets, onchange: move |evt| sh6.write().widget_clock = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Lists widget (your own lines, saved here)\")}" },
                                    { let mut sh8 = settings; rsx! { input { r#type: "checkbox", checked: sh8.read().widget_lists, disabled: !sh8.read().home_show_widgets, onchange: move |evt| sh8.write().widget_lists = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Picture-of-the-day widget\")}" },
                                    { let mut sh9 = settings; rsx! { input { r#type: "checkbox", checked: sh9.read().widget_picture, disabled: !sh9.read().home_show_widgets, onchange: move |evt| sh9.write().widget_picture = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Timer widget\")}" },
                                    { let mut sh10 = settings; rsx! { input { r#type: "checkbox", checked: sh10.read().widget_timer, disabled: !sh10.read().home_show_widgets, onchange: move |evt| sh10.write().widget_timer = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Weather widget\")}" },
                                    { let mut sh11 = settings; rsx! { input { r#type: "checkbox", checked: sh11.read().widget_weather, disabled: !sh11.read().home_show_widgets, onchange: move |evt| sh11.write().widget_weather = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Everything here is local: shortcuts and visited cards come from this device's history, lists are stored in your settings, and the clock/timer only tick while the home page itself is open.")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-gen-search", "Search engine") }
                                if settings_group_open(settings_closed_groups, "g-gen-search") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Search engine\")}" },
                                    { let mut se = settings; rsx! {
                                        select { class: "fx-select", value: match se.read().search_engine { SearchEngine::Google => "Google", SearchEngine::DuckDuckGo => "DuckDuckGo", SearchEngine::Bing => "Bing", SearchEngine::Brave => "Brave", SearchEngine::Ecosia => "Ecosia", SearchEngine::Startpage => "Startpage", SearchEngine::Qwant => "Qwant", SearchEngine::Mojeek => "Mojeek", SearchEngine::Yahoo => "Yahoo", SearchEngine::Aol => "Aol", SearchEngine::Baidu => "Baidu", SearchEngine::Naver => "Naver", SearchEngine::Seznam => "Seznam" },
                                            onchange: move |evt| { se.write().search_engine = match evt.value().as_str() { "DuckDuckGo" => SearchEngine::DuckDuckGo, "Bing" => SearchEngine::Bing, "Brave" => SearchEngine::Brave, "Ecosia" => SearchEngine::Ecosia, "Startpage" => SearchEngine::Startpage, "Qwant" => SearchEngine::Qwant, "Mojeek" => SearchEngine::Mojeek, "Yahoo" => SearchEngine::Yahoo, "Aol" => SearchEngine::Aol, "Baidu" => SearchEngine::Baidu, "Naver" => SearchEngine::Naver, "Seznam" => SearchEngine::Seznam, _ => SearchEngine::Google }; },
                                            option { value: "Google", "{t(lang_now, \"Google\")}" }
                                            option { value: "DuckDuckGo", "DuckDuckGo" }
                                            option { value: "Bing", "Bing" }
                                            option { value: "Brave", "Brave" }
                                            option { value: "Ecosia", "Ecosia" }
                                            option { value: "Startpage", "Startpage" }
                                            option { value: "Qwant", "Qwant" }
                                            option { value: "Mojeek", "Mojeek" }
                                            option { value: "Yahoo", "Yahoo" }
                                            option { value: "Aol", "AOL" }
                                            option { value: "Baidu", "Baidu" }
                                            option { value: "Naver", "Naver" }
                                            option { value: "Seznam", "Seznam" }
                                        }
                                    } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-gen-addr", "Address results") }
                                if settings_group_open(settings_closed_groups, "g-gen-addr") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show suggestions while typing an address or search\")}" },
                                    { let mut sa1 = settings; rsx! { input { r#type: "checkbox", checked: sa1.read().addr_suggestions, onchange: move |evt| sa1.write().addr_suggestions = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Place web suggestions above visited matches\")}" },
                                    { let mut sa2 = settings; rsx! { input { r#type: "checkbox", checked: sa2.read().addr_sugg_before_history, disabled: !sa2.read().addr_suggestions, onchange: move |evt| sa2.write().addr_sugg_before_history = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Allow suggestions in incognito tabs (cookies off)\")}" },
                                    { let mut sa3 = settings; rsx! { input { r#type: "checkbox", checked: sa3.read().addr_sugg_private, disabled: !sa3.read().addr_suggestions, onchange: move |evt| sa3.write().addr_sugg_private = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Include trending searches (background fetch, heavier — off by default)\")}" },
                                    { let mut sa4 = settings; rsx! { input { r#type: "checkbox", checked: sa4.read().addr_sugg_trending, disabled: !sa4.read().addr_suggestions, onchange: move |evt| sa4.write().addr_sugg_trending = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Which kinds of results may appear in the dropdown:")} }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Visited history matches\")}" },
                                    { let mut sa5 = settings; rsx! { input { r#type: "checkbox", checked: sa5.read().addr_cat_history, onchange: move |evt| sa5.write().addr_cat_history = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Bookmarked matches\")}" },
                                    { let mut sa6 = settings; rsx! { input { r#type: "checkbox", checked: sa6.read().addr_cat_bookmarks, onchange: move |evt| sa6.write().addr_cat_bookmarks = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Already-open tabs\")}" },
                                    { let mut sa7 = settings; rsx! { input { r#type: "checkbox", checked: sa7.read().addr_cat_open_tabs, onchange: move |evt| sa7.write().addr_cat_open_tabs = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Quick shortcuts\")}" },
                                    { let mut sa8 = settings; rsx! { input { r#type: "checkbox", checked: sa8.read().addr_cat_shortcuts, onchange: move |evt| sa8.write().addr_cat_shortcuts = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Your recent searches\")}" },
                                    { let mut sa9 = settings; rsx! { input { r#type: "checkbox", checked: sa9.read().addr_cat_recent_searches, onchange: move |evt| sa9.write().addr_cat_recent_searches = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Offer to search with another engine\")}" },
                                    { let mut sa10 = settings; rsx! { input { r#type: "checkbox", checked: sa10.read().addr_cat_engines, onchange: move |evt| sa10.write().addr_cat_engines = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Built-in quick actions (settings, history, cookies)\")}" },
                                    { let mut sa11 = settings; rsx! { input { r#type: "checkbox", checked: sa11.read().addr_cat_quick_actions, onchange: move |evt| sa11.write().addr_cat_quick_actions = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Skip the results list when Tab moves focus away\")}" },
                                    { let mut sa12 = settings; rsx! { input { r#type: "checkbox", checked: sa12.read().addr_skip_results_tab, onchange: move |evt| sa12.write().addr_skip_results_tab = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Queries you submit from the address bar are remembered on this device (newest 20) for the recent-searches row. Trending entries, when enabled, are fetched from your search engine's own suggestion endpoint in the background while you type — nothing is fetched while the dropdown is closed.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-gen-reset", "Reset defaults") }
                                if settings_group_open(settings_closed_groups, "g-gen-reset") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Reset all settings\")}" },
                                    { let mut sr = settings; rsx! { button { class: "fx-pill-btn", onclick: move |_| sr.set(BrowserSettings::default()), "{t(lang_now, \"Reset defaults\")}" } } }
                                }
                                }
                            }
                            } else if *settings_section.read() == 3 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Integrations\", \"Інтеграції\")}" }
                                { settings_group_header(settings_closed_groups, "g-intgr-discord", "Discord") }
                                if settings_group_open(settings_closed_groups, "g-intgr-discord") {
                                p { class: "fx-small", "{t(lang_now, \"Your Discord identity as shown in Void Browser — the chip in the navigation bar and the profile card below. Press Reload browser (top) after changing it to apply everywhere.\")}" }
                                { let mut sd = settings; rsx! { input { class: "fx-input", placeholder: "{t(lang_now, \"Discord name\")}", value: "{sd.read().discord_name.clone()}", oninput: move |evt| sd.write().discord_name = evt.value() } } }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Status\")}" },
                                    { let mut sds = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:180px;", value: "{sds.read().discord_status.clone()}",
                                            onchange: move |evt| sds.write().discord_status = evt.value(),
                                            option { value: "online", "{t(lang_now, \"Online\")}" }
                                            option { value: "idle", "{t(lang_now, \"Idle\")}" }
                                            option { value: "dnd", "Do not disturb" }
                                            option { value: "invisible", "Invisible" }
                                        }
                                    } }
                                }
                                { let mut sda = settings; rsx! { input { class: "fx-input", placeholder: "{t(lang_now, \"Activity (e.g. Browsing in Void Browser)\")}", value: "{sda.read().discord_activity.clone()}", oninput: move |evt| sda.write().discord_activity = evt.value() } } }
                                {
                                    let dc_name_now = settings.read().discord_name.clone();
                                    let dc_status_now = settings.read().discord_status.clone();
                                    let dc_activity_now = settings.read().discord_activity.clone();
                                    let dc_initial = dc_name_now.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('D');
                                    let dc_dot_class = match dc_status_now.as_str() {
                                        "idle" => "fx-discord-dot idle",
                                        "dnd" => "fx-discord-dot dnd",
                                        "invisible" => "fx-discord-dot invisible",
                                        _ => "fx-discord-dot online",
                                    };
                                    rsx! {
                                        div { class: "fx-discord-card",
                                            span { class: "fx-discord-avatar", "{dc_initial}" span { class: "{dc_dot_class}" } }
                                            div { class: "fx-discord-meta",
                                                span { class: "fx-discord-name", if dc_name_now.is_empty() { "Discord user" } else { "{dc_name_now}" } }
                                                span { class: "fx-small", "{dc_activity_now}" }
                                            }
                                        }
                                    }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Open Discord in a tab\")}" },
                                    { let mut add_dc = add_tab.clone(); rsx! { button { class: "fx-pill-btn", onclick: move |_| add_dc(Some("https://discord.com/app".to_string())), "{t(lang_now, \"Open Discord\")}" } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Note: this is the in-browser Discord presence (chip + card). Publishing Rich Presence into the Discord desktop app itself needs a Discord developer application ID, which is not wired up yet.")} }
                                }
                            }
                            } else if *settings_section.read() == 4 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Performance\", \"Продуктивність\")}" }
                                { settings_group_header(settings_closed_groups, "g-perf-loading", "Page loading") }
                                if settings_group_open(settings_closed_groups, "g-perf-loading") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Keep-alive pages\")}" },
                                    { let mut sk = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            input { r#type: "range", min: "1", max: "8", value: "{sk.read().keep_alive_tabs}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { sk.write().keep_alive_tabs = v.clamp(1, 8); } } }
                                            input { class: "fx-input", style: "max-width:64px;", value: "{sk.read().keep_alive_tabs}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { sk.write().keep_alive_tabs = v.clamp(1, 8); } } }
                                        }
                                    } }
                                }
                                p { class: "fx-small", {t(lang_now, "Recently used pages stay loaded, so switching back is instant. Beyond this limit, background tabs go to sleep: the tab stays (title + address), but nothing renders and it costs no RAM — it reloads from cache the moment you open it. The visible tab never sleeps.")} }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Loaded now\")}" },
                                    { let loaded_now = webviews.borrow().len(); let total_tabs = tabs.read().len(); let est_mb = loaded_now as u32 * EST_MB_PER_LIVE_TAB; let wvs_sleep = webviews.clone(); let order_sleep = recent_order.clone(); let active_sleep = active_tab_id; let mut tabs_sleep = tabs; rsx! { span { class: "fx-small", "{loaded_now} / {total_tabs} pages (≈{est_mb} MB est.)" } button { class: "fx-pill-btn", title: "{t(lang_now, \"Unload background pages (tabs stay, reload on open)\")}", onclick: move |_| { let act = *active_sleep.read(); let victims: Vec<usize> = { let mut map = wvs_sleep.borrow_mut(); let v: Vec<usize> = map.keys().filter(|id| **id != act).copied().collect(); for id in &v { map.remove(id); } v }; { let mut q = order_sleep.borrow_mut(); q.retain(|id| !victims.contains(id)); } for t in tabs_sleep.write().iter_mut() { if victims.contains(&t.id) { t.hibernated = true; } } debug_log(&format!("manual sleep: {} background tabs slept", victims.len())); }, "{t(lang_now, \"Sleep background tabs\")}" } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"RAM for tabs (MB, 0 = off)\")}" },
                                    { let mut sram = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            input { class: "fx-input", style: "max-width:90px;", value: "{sram.read().ram_budget_mb}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u32>() { sram.write().ram_budget_mb = v.min(65536); } } }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 0, "{t(lang_now, \"Keep-alive count\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 512, "{t(lang_now, \"512 MB\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 1024, "{t(lang_now, \"1 GB\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 2048, "{t(lang_now, \"2 GB\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 4096, "{t(lang_now, \"4 GB\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sram.write().ram_budget_mb = 8192, "{t(lang_now, \"8 GB\")}" }
                                        }
                                    } }
                                }
                                {
                                    let budget = settings.read().ram_budget_mb;
                                    let txt = if budget > 0 {
                                        format!("Budget {budget} MB ≈ {} loaded pages (standard estimate {} MB = 1 GB per page). Over budget, the longest-background tabs go to sleep first — tab stays open, no rendering or RAM while asleep, reloads from cache when you return. The visible page never sleeps.", (budget / EST_MB_PER_LIVE_TAB).max(1), EST_MB_PER_LIVE_TAB)
                                    } else {
                                        "Budget off — the keep-alive page count above decides how many pages stay loaded. Standard estimate: 1 GB (1024 MB) per page.".to_string()
                                    };
                                    rsx! { p { class: "fx-small", "{txt}" } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-perf-anim", "Animations") }
                                if settings_group_open(settings_closed_groups, "g-perf-anim") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Animations\")}" },
                                    { let mut san2 = settings; rsx! { input { r#type: "checkbox", checked: san2.read().animations, onchange: move |evt| san2.write().animations = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Turning animations off removes transition/paint work in the chrome. New pages also reuse the browser HTTP cache, so repeat visits load from disk instead of the network.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-perf-recent", "Recent pages") }
                                if settings_group_open(settings_closed_groups, "g-perf-recent") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Recent pages shown (profile/accounts)\")}" },
                                    { let mut shl = settings; rsx! {
                                        div { class: "fx-font-scale-control",
                                            input { class: "fx-input", style: "max-width:80px;", value: "{shl.read().history_show_limit}", oninput: move |evt| { if let Ok(v) = evt.value().parse::<u16>() { shl.write().history_show_limit = v.clamp(1, 500); } } }
                                            button { class: "fx-pill-btn", onclick: move |_| { let cur = shl.read().history_show_limit.clamp(1, 500); shl.write().history_show_limit = (cur - 1).max(1); }, "−" }
                                            button { class: "fx-pill-btn", onclick: move |_| { let cur = shl.read().history_show_limit.clamp(1, 500); shl.write().history_show_limit = (cur + 1).min(500); }, "+" }
                                        }
                                    } }
                                }
                                p { class: "fx-small", {t(lang_now, "How many of your most recently visited pages the profile/account previews list. Default 10. Disclaimer: a bigger number draws a longer list — more memory and slower rendering of those previews on very large histories (the stored history itself is capped at 500 entries, so 500 is the real ceiling).")} }
                                }
                            }
                            } else if *settings_section.read() == 5 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Profile & security\", \"Профіль і безпека\")}" }

                                { settings_group_header(settings_closed_groups, "g-prof-history", "History in your profile") }
                                if settings_group_open(settings_closed_groups, "g-prof-history") {
                                {
                                    let hist_count = history.read().len();
                                    let show_limit = settings.read().history_show_limit.clamp(1, 500) as usize;
                                    let recent: Vec<HistoryEntry> = history.read().iter().take(show_limit).cloned().collect();
                                    let nav_prof = navigate_to.clone();
                                    rsx! {
                                        if hist_count == 0 {
                                            p { class: "fx-muted", "{t(lang_now, \"No history yet.\")}" }
                                        } else {
                                            p { class: "fx-small", "{hist_count} entries — most recent:" }
                                            div { class: "fx-list",
                                                for item in recent.iter() {
                                                    {
                                                        let u = item.url.clone();
                                                        let t = item.title.clone();
                                                        let mut navh = nav_prof.clone();
                                                        rsx! {
                                                            div { class: "fx-list-row",
                                                                button { class: "fx-linkbtn", onclick: move |_| navh(u.clone()), "{t}" }
                                                                span { class: "fx-small", "{item.url}" }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-prof-cookies", "Cookies & JavaScript") }
                                if settings_group_open(settings_closed_groups, "g-prof-cookies") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Allow sites to save cookies & site data\")}" },
                                    { let mut ck1 = settings; rsx! { input { r#type: "checkbox", checked: ck1.read().cookies_enabled, onchange: move |evt| { ck1.write().cookies_enabled = evt.checked(); debug_log(&format!("cookies_enabled -> {}", evt.checked())); } } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", {t(lang_now, "Allow JavaScript in pages (off: most sites will look broken)")} },
                                    { let mut ck2 = settings; rsx! { input { r#type: "checkbox", checked: ck2.read().javascript_enabled, onchange: move |evt| { ck2.write().javascript_enabled = evt.checked(); debug_log(&format!("javascript_enabled -> {}", evt.checked())); } } } }
                                }
                                {
                                    let cookie_count = site_cookies.read().len();
                                    let show_n = settings.read().history_show_limit.clamp(1, 500) as usize;
                                    let preview: Vec<String> = site_cookies.read().iter().take(show_n.min(100)).cloned().collect();
                                    let dlnote = download_note.read().clone();
                                    let mut add_cookies_page = add_tab.clone();
                                    rsx! {
                                        div { class: "fx-row",
                                            button { class: "fx-pill-btn", onclick: move |_| add_cookies_page(Some("about:cookies".to_string())), "{t(lang_now, \"Open cookies page\")}" }
                                            span { class: "fx-small", "{cookie_count} cookies stored — from the pages you have opened" }
                                        }
                                        if !dlnote.is_empty() {
                                            p { class: "fx-small", "{dlnote}" }
                                        }
                                        if preview.is_empty() {
                                            p { class: "fx-muted", "{t(lang_now, \"No cookies seen yet — open any website first, then they show up here and on the cookies page.\")}" }
                                        } else {
                                            div { class: "fx-list",
                                                for line in preview.iter() {
                                                    div { class: "fx-list-row", span { class: "fx-small", "{line}" } }
                                                }
                                            }
                                        }
                                    }
                                }
                                p { class: "fx-small", "{t(lang_now, \"These toggles apply to pages created after the change; already-open pages keep their current mode (switching a tab away and back recreates it). With cookies off, new pages run incognito — cookies and site storage are discarded instead of saved.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-prof-downloads", "Download behaviour") }
                                if settings_group_open(settings_closed_groups, "g-prof-downloads") {
                                {
                                    let custom_folder = settings.read().download_folder.clone();
                                    let shown_folder = if custom_folder.trim().is_empty() {
                                        effective_download_dir().to_string_lossy().into_owned()
                                    } else {
                                        custom_folder.clone()
                                    };
                                    let mut set_folder = settings;
                                    let mut reset_folder = settings;
                                    let open_folder_path = shown_folder.clone();
                                    rsx! {
                                        p { class: "fx-small", "Files save to this folder (default: your system Downloads folder): " span { class: "fx-badge", "{shown_folder}" } }
                                        div { class: "fx-row",
                                            button { class: "fx-pill-btn", onclick: move |_| {
                                                if let Some(f) = pick_download_folder() {
                                                    set_download_folder_override(&f);
                                                    set_folder.write().download_folder = f;
                                                }
                                            }, "{t(lang_now, \"Choose folder…\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| {
                                                set_download_folder_override("");
                                                reset_folder.write().download_folder = String::new();
                                            }, "{t(lang_now, \"Use system Downloads\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| {
                                                let _ = std::fs::create_dir_all(&open_folder_path);
                                                reveal_in_explorer(&open_folder_path);
                                            }, "{t(lang_now, \"Open folder\")}" }
                                        }
                                    }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Ask where to save each file before downloading\")}" },
                                    { let mut sdk1 = settings; rsx! { input { r#type: "checkbox", checked: sdk1.read().ask_download_location, onchange: move |evt| sdk1.write().ask_download_location = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Remove downloads from incognito tabs when the tab closes\")}" },
                                    { let mut sdk2 = settings; rsx! { input { r#type: "checkbox", checked: sdk2.read().delete_private_downloads, onchange: move |evt| sdk2.write().delete_private_downloads = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Ask-before-saving applies to pages created after the change (each download then opens a save picker prefilled with the usual target name). Private downloads are files started from incognito tabs; normal downloads are never removed by this switch.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-prof-passwords", "Password manager") }
                                if settings_group_open(settings_closed_groups, "g-prof-passwords") {
                                p { class: "fx-small", "{t(lang_now, \"Coming soon — saved logins will live here. Nothing is stored yet, so there are no passwords to show.\")}" }
                                }
                            }
                            } else if *settings_section.read() == 6 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Experimental\", \"Експериментальне\")}" }
                                { settings_group_header(settings_closed_groups, "g-exp-account", "Account button") }
                                if settings_group_open(settings_closed_groups, "g-exp-account") {
                                p { class: "fx-small", {t(lang_now, "Experimental: show your account avatar instead of the Settings gear. Reload required.")} }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Account avatar button\")}" },
                                    { let mut e1 = settings; rsx! { input { r#type: "checkbox", checked: e1.read().experimental_account_button, onchange: move |evt| { let on = evt.checked(); let mut w = e1.write(); w.experimental_account_button = on; if !on { w.account_button_confirm = false; } debug_log(&format!("experimental account button -> {on}")); } } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Confirm (reload required)\")}" },
                                    { let mut e2 = settings; rsx! { input { r#type: "checkbox", checked: e2.read().account_button_confirm, disabled: !e2.read().experimental_account_button, onchange: move |evt| e2.write().account_button_confirm = evt.checked() } } }
                                }
                                {
                                    let st_now = settings.read().clone();
                                    let txt = if st_now.experimental_account_button && st_now.account_button_confirm {
                                        "On — press Reload browser to apply."
                                    } else if st_now.experimental_account_button {
                                        "Tick Confirm above to arm it."
                                    } else {
                                        "Off — the Settings gear stays."
                                    };
                                    let reload_rc = reload_browser_exp.clone();
                                    let mut sec_go = settings_section;
                                    rsx! {
                                        p { class: "fx-small", "{txt}" }
                                        div { class: "fx-row",
                                            button { class: "fx-pill-btn fx-reload-btn", onclick: move |_| reload_rc.borrow_mut()(), "{t(lang_now, \"Reload browser to apply\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| sec_go.set(7), "{t(lang_now, \"Open Accounts\")}" }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-exp-provider", "Provider profile info") }
                                if settings_group_open(settings_closed_groups, "g-exp-provider") {
                                p { class: "fx-small", "{t(lang_now, \"When you sign in with a provider account (official sign-in window), the profile shows that account's provider and email.\")}" }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show provider email in profile\")}" },
                                    { let mut e3 = settings; rsx! { input { r#type: "checkbox", checked: e3.read().show_provider_profile_info, onchange: move |evt| e3.write().show_provider_profile_info = evt.checked() } } }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-exp-ai", "AI features") }
                                if settings_group_open(settings_closed_groups, "g-exp-ai") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Block every AI enhancement in Void\")}" },
                                    { let mut e4 = settings; rsx! { input { r#type: "checkbox", checked: e4.read().ai_block_all, onchange: move |evt| e4.write().ai_block_all = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "When blocked, no AI surface or pop-up appears anywhere. Below each feature can instead be left reachable, switched on by you, or blocked on its own. Honest note: this build ships no AI features at all and downloads no models — these switches only record your preference for whenever such a feature lands, and they cost nothing at run time.")} }
                                {
                                    let block_all_now = settings.read().ai_block_all;
                                    let states_now = settings.read().ai_features.clone();
                                    rsx! {
                                        for (key, label) in [
                                            ("on_device_ai", "Small on-device models"),
                                            ("translations", "Page translation help"),
                                            ("speech_recognition", "Local speech-to-text"),
                                            ("pdf_image_alt", "Picture descriptions in the PDF reader"),
                                            ("tab_group_suggestions", "Help naming & grouping tabs"),
                                            ("link_preview_key_points", "Quick key points in link previews"),
                                            ("sidebar_chatbot", "Chat assistant in the side panel"),
                                        ].iter() {
                                            {
                                                let key_c = (*key).to_string();
                                                let label_c = (*label).to_string();
                                                let cur_state = states_now.get(*key).cloned().unwrap_or_else(|| "available".to_string());
                                                let mut sai = settings;
                                                rsx! {
                                                    div { class: "fx-row", span { class: "fx-small", "{label_c}" },
                                                        select { class: "fx-select", style: "max-width:190px;", value: "{cur_state}", disabled: block_all_now,
                                                            onchange: move |evt| { sai.write().ai_features.insert(key_c.clone(), evt.value()); },
                                                            option { value: "available", "Reachable" }
                                                            option { value: "enabled", "{t(lang_now, \"Switched on\")}" }
                                                            option { value: "blocked", "{t(lang_now, \"Blocked\")}" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-exp-notes", "Tab notes") }
                                if settings_group_open(settings_closed_groups, "g-exp-notes") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Keep a small note per page address\")}" },
                                    { let mut e5 = settings; rsx! { input { r#type: "checkbox", checked: e5.read().tab_notes_enabled, onchange: move |evt| e5.write().tab_notes_enabled = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Experimental and local only: notes are stored on this device keyed by page address — nothing is uploaded, and nothing runs in the background. Add or replace a note below, then it stays attached to that address in this list.")} }
                                {
                                    let mut note_url_sig = tab_note_url_draft;
                                    let mut note_text_sig = tab_note_text_draft;
                                    let mut note_save = settings;
                                    rsx! {
                                        div { class: "fx-row", style: "flex-wrap:nowrap;",
                                            input { class: "fx-input", style: "flex:1; min-width:0;", placeholder: {t(lang_now, "Page address, e.g. https://example.com/")}, value: "{note_url_sig.read().clone()}", oninput: move |evt| note_url_sig.set(evt.value()) }
                                        }
                                        div { class: "fx-row", style: "flex-wrap:nowrap;",
                                            input { class: "fx-input", style: "flex:1; min-width:0;", placeholder: "{t(lang_now, \"Your note (up to 500 characters)\")}", value: "{note_text_sig.read().clone()}", oninput: move |evt| note_text_sig.set(evt.value()) }
                                            button { class: "fx-pill-btn", style: "flex:0 0 auto;", onclick: move |_| {
                                                let u = note_url_sig.read().trim().to_string();
                                                let t: String = note_text_sig.read().chars().take(500).collect();
                                                let t = t.trim().to_string();
                                                if !u.is_empty() && !t.is_empty() {
                                                    let mut w = note_save.write();
                                                    if w.tab_notes.len() < 100 || w.tab_notes.contains_key(&u) {
                                                        w.tab_notes.insert(u, t);
                                                    }
                                                }
                                                note_url_sig.set(String::new());
                                                note_text_sig.set(String::new());
                                            }, "{t(lang_now, \"Save note\")}" }
                                        }
                                    }
                                }
                                {
                                    let notes_now = settings.read().tab_notes.clone();
                                    rsx! {
                                        if notes_now.is_empty() {
                                            p { class: "fx-muted", "{t(lang_now, \"No notes yet.\")}" }
                                        } else {
                                            div { class: "fx-list",
                                                for (url, text) in notes_now.iter() {
                                                    {
                                                        let url_c = url.clone();
                                                        let url_del = url.clone();
                                                        let text_c = text.clone();
                                                        let mut sdeln = settings;
                                                        rsx! {
                                                            div { class: "fx-list-row",
                                                                span { class: "fx-badge", "{url_c}" }
                                                                span { class: "fx-small", "{text_c}" }
                                                                button { class: "fx-pill-btn", style: "height:26px; padding:0 8px;", onclick: move |_| { sdeln.write().tab_notes.remove(&url_del); }, "×" }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-exp-browsing", "Browsing trials") }
                                if settings_group_open(settings_closed_groups, "g-exp-browsing") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Keep address results visible while composing text with an input method (IME)\")}" },
                                    { let mut e6 = settings; rsx! { input { r#type: "checkbox", checked: e6.read().ime_composition_results, onchange: move |evt| e6.write().ime_composition_results = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "For keyboards that compose complex symbols (East Asian / Indic input methods): some IMEs draw their own floating panel over the results, which this cannot override. The preference is remembered here; where the platform reports composition state, the list stays open instead of collapsing.")} }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Restore every setting to its factory state\")}" },
                                    { let mut e7 = settings; rsx! { button { class: "fx-pill-btn", onclick: move |_| e7.set(BrowserSettings::default()), "{t(lang_now, \"Reset defaults\")}" } } }
                                }
                                }
                            }
                            } else if *settings_section.read() == 7 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Accounts\", \"Облікові записи\")}" }
                                p { class: "fx-small", "{t(lang_now, \"Accounts are managed through the official provider windows only. Sign in with a provider below — its window opens, and after Done the account appears here.\")}" }
                                { settings_group_header(settings_closed_groups, "g-acc-active", "Active account") }
                                if settings_group_open(settings_closed_groups, "g-acc-active") {
                                {
                                    let accs_now2 = accounts_data.read().clone();
                                    let active_now2 = accs_now2.accounts.iter().find(|a| Some(a.id) == accs_now2.active_account_id).cloned();
                                    let show_provider_email = settings.read().show_provider_profile_info;
                                    let active_text = match &active_now2 {
                                        Some(a) if show_provider_email && !a.email.is_empty() => format!("Signed in: {} ({} · {})", a.name, a.provider, a.email),
                                        Some(a) => format!("Signed in: {} ({})", a.name, a.provider),
                                        None => "Not signed in — use a sign-in button in the Accounts manager below.".to_string(),
                                    };
                                    let has_active2 = active_now2.is_some();
                                    let mut accs_sign_out = accounts_data;
                                    let main_ok = is_main_window;
                                    rsx! {
                                        div { class: "fx-row",
                                            span { class: "fx-small", "{active_text}" }
                                            if has_active2 {
                                                button { class: "fx-pill-btn", onclick: move |_| { let mut w = accs_sign_out.write(); w.active_account_id = None; let snap = w.clone(); drop(w); if main_ok { crate::data::save_accounts(&snap); } }, "{t(lang_now, \"Sign out\")}" }
                                            }
                                        }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-acc-manager", "Accounts manager") }
                                if settings_group_open(settings_closed_groups, "g-acc-manager") {
                                {
                                    let accs_list = accounts_data.read().clone();
                                    let open_via_provider = open_provider_login.clone();
                                    let note_mgr = account_note;
                                    rsx! {
                                        div { class: "fx-row",
                                            for prov in ["Google", "Microsoft", "Apple", "Firefox", "Opera", "GitHub", "Discord", "Steam"].iter() {
                                                {
                                                    let mut open_p = open_via_provider.clone();
                                                    let prov_owned = (*prov).to_string();
                                                    let mut note_p = note_mgr;
                                                    let pending_id = provider_pending_tabs
                                                        .read()
                                                        .iter()
                                                        .find(|e| e.1 == prov_owned && e.3 == 0)
                                                        .map(|e| e.0);
                                                    rsx! {
                                                        button { class: "fx-pill-btn", style: "flex:0 0 auto;", onclick: move |_| { open_p(prov_owned.clone()); note_p.set(format!("Opening {prov_owned} sign-in tab — it closes automatically once you are signed in.")); }, "Sign in with {prov}" }
                                                        if let Some(pid) = pending_id {
                                                            button { class: "fx-pill-btn", style: "flex:0 0 auto;", title: "{t(lang_now, \"Fetch this account's profile (name, email, avatar) from the provider and link it\")}", onclick: move |_| queue_overlay_command(OverlayCommand::BeginExtract(pid)), "Link {prov} account" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        p { class: "fx-small", "{note_mgr.read().clone()}" }
                                        div { class: "fx-list",
                                            if accs_list.accounts.is_empty() {
                                                p { class: "fx-muted", "{t(lang_now, \"No accounts yet — sign in with a provider above.\")}" }
                                            }
                                            for acc in accs_list.accounts.iter() {
                                                {
                                                    let acc_id = acc.id;
                                                    let is_active_acc = accs_list.active_account_id == Some(acc_id);
                                                    let acc_name = acc.name.clone();
                                                    let acc_provider_str = acc.provider.clone();
                                                    let acc_provider_btn = acc.provider.clone();
                                                    let acc_avatar = acc.avatar_image.clone();
                                                    let acc_initial = acc_name.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('V');
                                                    let mut accs_del = accounts_data;
                                                    let mut accs_av = accounts_data;
                                                    let mut accs_sw = accounts_data;
                                                    let mut note_del = account_note;
                                                    let mut note_sw = account_note;
                                                    let mut open_row = open_via_provider.clone();
                                                    let main_ok3 = is_main_window;
                                                    rsx! {
                                                        div { class: "fx-list-row",
                                                            div { class: "fx-row", style: "flex-wrap:nowrap;",
                                                                span { class: "fx-avatar-preview", style: "flex:0 0 36px; width:36px; height:36px; font-size:calc(14px * var(--fx-font-scale, 1));",
                                                                    if !acc_avatar.is_empty() {
                                                                        img { src: "{acc_avatar}", alt: "", draggable: "false" }
                                                                    } else {
                                                                        "{acc_initial}"
                                                                    }
                                                                }
                                                                if is_active_acc { span { class: "fx-badge", "{t(lang_now, \"Signed in\")}" } }
                                                                span { class: "fx-small", "{acc.name}" }
                                                                span { class: "fx-badge", "{acc.provider}" }
                                                                button { class: "fx-pill-btn", style: "height:30px; padding:0 10px; flex:0 0 auto;", onclick: move |_| { let mut w = accs_del.write(); if w.active_account_id == Some(acc_id) { w.active_account_id = None; } w.accounts.retain(|a| a.id != acc_id); w.histories.remove(&acc_id); let snap = w.clone(); drop(w); if main_ok3 { crate::data::save_accounts(&snap); } note_del.set("Account deleted".to_string()); }, "{t(lang_now, \"Delete\")}" }
                                                            }
                                                            if !acc.email.is_empty() { span { class: "fx-small", "{acc.email}" } }
                                                            if !is_active_acc {
                                                                div { class: "fx-row", style: "flex-wrap:nowrap;",
                                                                    button { class: "fx-pill-btn", style: "height:30px; padding:0 12px; flex:0 0 auto;", title: "{t(lang_now, \"Make this the active account (profile shows it)\")}", onclick: move |_| { let mut w = accs_sw.write(); w.active_account_id = Some(acc_id); let snap = w.clone(); drop(w); if main_ok3 { crate::data::save_accounts(&snap); } note_sw.set(format!("Active account: {acc_name} ({acc_provider_str})")); }, "{t(lang_now, \"Switch\")}" }
                                                                    button { class: "fx-pill-btn", style: "height:30px; padding:0 12px; flex:0 0 auto;", onclick: move |_| { open_row(acc_provider_btn.clone()); note_del.set(format!("Opening {acc_provider_btn} sign-in tab — it closes automatically once you are signed in.")); }, "Sign in with {acc_provider_str}" }
                                                                }
                                                            }
                                                            div { class: "fx-row", style: "flex-wrap:nowrap;",
                                                                span { class: "fx-small", style: "flex:0 0 auto;", "{t(lang_now, \"Avatar\")}" }
                                                                button { class: "fx-pill-btn", style: "height:30px; padding:0 12px; flex:0 0 auto;", onclick: move |_| {
                                                                    match pick_avatar_data_url() {
                                                                        Some(url) => {
                                                                            let mut w = accs_av.write();
                                                                            if let Some(a) = w.accounts.iter_mut().find(|a| a.id == acc_id) { a.avatar_image = url; }
                                                                            let snap = w.clone(); drop(w);
                                                                            if main_ok3 { crate::data::save_accounts(&snap); }
                                                                            note_del.set("Avatar updated ✓".to_string());
                                                                        }
                                                                        None => note_del.set("No image chosen, or larger than 2 MB".to_string()),
                                                                    }
                                                                }, "{t(lang_now, \"Upload your avatar\")}" }
                                                                if !acc_avatar.is_empty() {
                                                                    button { class: "fx-pill-btn", style: "height:30px; padding:0 12px; flex:0 0 auto;", onclick: move |_| {
                                                                        let mut w = accs_av.write();
                                                                        if let Some(a) = w.accounts.iter_mut().find(|a| a.id == acc_id) { a.avatar_image = String::new(); }
                                                                        let snap = w.clone(); drop(w);
                                                                        if main_ok3 { crate::data::save_accounts(&snap); }
                                                                        note_del.set("Avatar cleared".to_string());
                                                                    }, "{t(lang_now, \"Clear\")}" }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                }
                                div { class: "fx-row",
                                    { let mut sec_link = settings_section; rsx! { button { class: "fx-pill-btn", onclick: move |_| sec_link.set(5), "{t(lang_now, \"Profile & security\")}" } } }
                                    { let mut add_hist_link = add_tab.clone(); rsx! { button { class: "fx-pill-btn", onclick: move |_| add_hist_link(Some("about:history".to_string())), "{t(lang_now, \"Browser history\")}" } } }
                                }
                            }
                            } else if *settings_section.read() == 8 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"Accessibility\", \"Доступність\")}" }
                                { settings_group_header(settings_closed_groups, "g-a11y-zoom", "Zoom & text size") }
                                if settings_group_open(settings_closed_groups, "g-a11y-zoom") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Default page zoom\")}" },
                                    { let mut s8z = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:190px;", value: "{s8z.read().page_zoom_pct}",
                                            onchange: move |evt| { if let Ok(v) = evt.value().parse::<u16>() { s8z.write().page_zoom_pct = v; } },
                                            option { value: "50", "50%" }
                                            option { value: "75", "75%" }
                                            option { value: "80", "80%" }
                                            option { value: "90", "90%" }
                                            option { value: "100", "100%" }
                                            option { value: "110", "110%" }
                                            option { value: "125", "125%" }
                                            option { value: "150", "150%" }
                                            option { value: "175", "175%" }
                                            option { value: "200", "200%" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Enlarge text only (not images/layout)\")}" },
                                    { let mut s8t = settings; rsx! { input { r#type: "checkbox", checked: s8t.read().page_zoom_text_only, onchange: move |evt| s8t.write().page_zoom_text_only = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Applies to web pages: full zoom goes through the page engine; text-only uses the text-size adjustment instead. Changes apply to the open page right away and to every page opened later. At 100% with everything else default there is no added cost.")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-a11y-fonts", "Fonts") }
                                if settings_group_open(settings_closed_groups, "g-a11y-fonts") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Page font family\")}" },
                                    { let mut s8f = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:230px;", value: "{s8f.read().page_font_family}",
                                            onchange: move |evt| s8f.write().page_font_family = evt.value(),
                                            option { value: "", "{t(lang_now, \"Site default\")}" }
                                            option { value: "Arial, sans-serif", "Arial" }
                                            option { value: "Georgia, serif", "Georgia" }
                                            option { value: "Verdana, sans-serif", "Verdana" }
                                            option { value: "Tahoma, sans-serif", "Tahoma" }
                                            option { value: "'Times New Roman', serif", "Times New Roman" }
                                            option { value: "'Courier New', monospace", "Courier New" }
                                            option { value: "'Segoe UI', sans-serif", "Segoe UI" }
                                        }
                                    } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Page font size\")}" },
                                    { let mut s8s = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:230px;", value: "{s8s.read().page_font_size}",
                                            onchange: move |evt| { if let Ok(v) = evt.value().parse::<u8>() { s8s.write().page_font_size = v; } },
                                            option { value: "0", "{t(lang_now, \"Site default\")}" }
                                            option { value: "12", "{t(lang_now, \"12 px — small\")}" }
                                            option { value: "14", "{t(lang_now, \"14 px\")}" }
                                            option { value: "16", "{t(lang_now, \"16 px — standard\")}" }
                                            option { value: "18", "{t(lang_now, \"18 px\")}" }
                                            option { value: "20", "{t(lang_now, \"20 px — large\")}" }
                                            option { value: "24", "{t(lang_now, \"24 px\")}" }
                                            option { value: "28", "{t(lang_now, \"28 px\")}" }
                                            option { value: "32", "{t(lang_now, \"32 px — very large\")}" }
                                        }
                                    } }
                                }
                                p { class: "fx-small", {t(lang_now, "Advanced: family + size are injected as one small stylesheet per page (only when changed from site defaults), so untouched browsing pays nothing.")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-a11y-colors", "Website colours") }
                                if settings_group_open(settings_closed_groups, "g-a11y-colors") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Override site colours\")}" },
                                    { let mut s8c = settings; rsx! {
                                        div { class: "fx-segmented",
                                            button { class: if s8c.read().contrast_mode != "off" && s8c.read().contrast_mode != "custom" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| s8c.write().contrast_mode = "auto".to_string(), "{t(lang_now, \"Site decides\")}" }
                                            button { class: if s8c.read().contrast_mode == "off" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| s8c.write().contrast_mode = "off".to_string(), "{t(lang_now, \"Leave untouched\")}" }
                                            button { class: if s8c.read().contrast_mode == "custom" { "fx-segmented-btn active" } else { "fx-segmented-btn" }, onclick: move |_| s8c.write().contrast_mode = "custom".to_string(), "{t(lang_now, \"Use my palette\")}" }
                                        }
                                    } }
                                }
                                {
                                    let is_custom = settings.read().contrast_mode == "custom";
                                    rsx! {
                                        div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Page background\")}" },
                                            { let mut s8b = settings; rsx! { input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&s8b.read().page_color_bg) { s8b.read().page_color_bg.clone() } else { "#111111".to_string() }, disabled: !is_custom, oninput: move |evt| s8b.write().page_color_bg = evt.value() } } }
                                        }
                                        div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Page text\")}" },
                                            { let mut s8x = settings; rsx! { input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&s8x.read().page_color_text) { s8x.read().page_color_text.clone() } else { "#f2f2f2".to_string() }, disabled: !is_custom, oninput: move |evt| s8x.write().page_color_text = evt.value() } } }
                                        }
                                        div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Link colour\")}" },
                                            { let mut s8l = settings; rsx! { input { class: "fx-color-input", r#type: "color", value: if is_valid_hex_color(&s8l.read().page_color_link) { s8l.read().page_color_link.clone() } else { "#7cc4ff".to_string() }, disabled: !is_custom, oninput: move |evt| s8l.write().page_color_link = evt.value() } } }
                                        }
                                    }
                                }
                                p { class: "fx-small", {t(lang_now, "Manage colours above: pick a background, text and link colour once; every web page then renders with that palette. “Leave untouched” never recolours anything (same as site decides, kept for clarity).")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-a11y-motion", "Motion & link styling") }
                                if settings_group_open(settings_closed_groups, "g-a11y-motion") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Always underline links\")}" },
                                    { let mut s8u = settings; rsx! { input { r#type: "checkbox", checked: s8u.read().underline_links, onchange: move |evt| s8u.write().underline_links = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Smooth scrolling\")}" },
                                    { let mut s8m = settings; rsx! { input { r#type: "checkbox", checked: s8m.read().smooth_scrolling, onchange: move |evt| s8m.write().smooth_scrolling = evt.checked() } } }
                                }
                                p { class: "fx-small", {t(lang_now, "Underline and motion choices apply to Void's own pages immediately and to web pages through the same tiny override stylesheet (turning smooth scrolling OFF injects scroll-behavior:auto; ON leaves sites to their own behaviour).")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-a11y-keys", "Keyboard, touch & scrolling") }
                                if settings_group_open(settings_closed_groups, "g-a11y-keys") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show the on-screen (touch) keyboard when a text field is focused\")}" },
                                    { let mut s8k = settings; rsx! { input { r#type: "checkbox", checked: s8k.read().touch_keyboard, onchange: move |evt| s8k.write().touch_keyboard = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Windows owns the touch keyboard itself — this preference is remembered here, but whether it actually appears is decided by the system touch-keyboard setting.\")}" }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Let media keys control playback in pages\")}" },
                                    { let mut s8y = settings; rsx! { input { r#type: "checkbox", checked: s8y.read().media_key_control, onchange: move |evt| s8y.write().media_key_control = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Middle-click autoscrolling on long pages\")}" },
                                    { let mut s8a = settings; rsx! { input { r#type: "checkbox", checked: s8a.read().autoscroll_middle, onchange: move |evt| s8a.write().autoscroll_middle = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Middle-click autoscroll itself is performed by the page engine where the site/platform supports it — this preference records your intent and changes no background behaviour either way.\")}" }
                                { let mut sec_go8 = settings_section; let mut closed_go8 = settings_closed_groups; let mut jump_go8 = settings_jump; rsx! { div { class: "fx-row", button { class: "fx-pill-btn", onclick: move |_| { sec_go8.set(0); let mut w = closed_go8.write(); w.retain(|g| g != "g-gen-addr"); jump_go8.set("g-gen-addr".to_string()); }, "{t(lang_now, \"Address bar results & shortcuts (General)\")}" } } } }
                                }
                                { settings_group_header(settings_closed_groups, "g-a11y-shortcuts", "Shortcuts list") }
                                if settings_group_open(settings_closed_groups, "g-a11y-shortcuts") {
                                div { class: "fx-list",
                                    div { class: "fx-list-row", span { class: "fx-small", "{t(lang_now, \"Ctrl+H — open browser history\")}" } }
                                    div { class: "fx-list-row", span { class: "fx-small", "{t(lang_now, \"Enter in the address bar — go to the address / run the search\")}" } }
                                    div { class: "fx-list-row", span { class: "fx-small", "{t(lang_now, \"Esc in the address bar — close the results list\")}" } }
                                    div { class: "fx-list-row", span { class: "fx-small", "{t(lang_now, \"Tab in the address bar — optionally skip the results list (General → Address results)\")}" } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Remapping these keys is not available yet; the list above is the current built-in set.\")}" }
                                }
                            }
                            } else if *settings_section.read() == 9 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"At launch\", \"При запуску\")}" }
                                { settings_group_header(settings_closed_groups, "g-launch-restore", "Previous session") }
                                if settings_group_open(settings_closed_groups, "g-launch-restore") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Reopen the previous session's windows and tabs at start\")}" },
                                    { let mut s9r = settings; rsx! { input { r#type: "checkbox", checked: s9r.read().restore_previous, onchange: move |evt| s9r.write().restore_previous = evt.checked() } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Off = every fresh launch opens just your start page. “Reload browser” (top of Settings) always restores the current window either way — it restarts with an explicit restore flag.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-launch-auto", "Start with Windows") }
                                if settings_group_open(settings_closed_groups, "g-launch-auto") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Open Void Browser automatically at Windows sign-in\")}" },
                                    { let mut s9a = settings; rsx! { input { r#type: "checkbox", checked: s9a.read().autostart, onchange: move |evt| { let on = evt.checked(); s9a.write().autostart = on; let ok = set_autostart(on); debug_log(&format!("autostart -> {on} (registry ok={ok})")); } } } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Writes/removes this app's entry in the current user's Windows start-up list (HKCU Run key) pointing at the running executable. Nothing is scheduled in the background.\")}" }
                                }
                                { settings_group_header(settings_closed_groups, "g-launch-default", "Default browser") }
                                if settings_group_open(settings_closed_groups, "g-launch-default") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Periodically verify Void is the system default browser\")}" },
                                    { let mut s9d = settings; rsx! { input { r#type: "checkbox", checked: s9d.read().check_default_browser, onchange: move |evt| s9d.write().check_default_browser = evt.checked() } } }
                                }
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Show the reminder prompt at launch when it is not\")}" },
                                    { let mut s9p = settings; rsx! { input { r#type: "checkbox", checked: s9p.read().default_browser_prompt, disabled: !s9p.read().check_default_browser, onchange: move |evt| s9p.write().default_browser_prompt = evt.checked() } } }
                                }
                                {
                                    let def_text_now = default_check_text.read().clone();
                                    let mut open_def8 = settings_section;
                                    rsx! {
                                        p { class: "fx-small", if def_text_now.is_empty() { "Not checked yet this launch — the check runs once, shortly after start." } else { "{def_text_now}" } }
                                        div { class: "fx-row",
                                            button { class: "fx-pill-btn", onclick: move |_| { open_default_apps_settings(); debug_log("opened Windows default-apps settings"); }, "{t(lang_now, \"Open Windows default-apps settings now\")}" }
                                            button { class: "fx-pill-btn", onclick: move |_| open_def8.set(1), "{t(lang_now, \"Appearance\")}" }
                                        }
                                    }
                                }
                                p { class: "fx-small", "{t(lang_now, \"The prompt at launch has its own “don't remind me again” checkbox — ticking it turns the periodic check off for good. Registering Void inside Windows' default-apps list is done by Windows itself on that settings page.\")}" }
                                }
                            }
                            } else if *settings_section.read() == 10 {
                            div { class: "fx-card",
                                div { class: "fx-section-title", "{tr(lang_now, \"About Void\", \"Про Void\")}" }
                                { settings_group_header(settings_closed_groups, "g-about-info", "This build") }
                                if settings_group_open(settings_closed_groups, "g-about-info") {
                                p { class: "fx-small", "Void Browser {env!(\"CARGO_PKG_VERSION\")} — an open-source web browser written mainly in Rust (Dioxus desktop shell, WebView2 pages). Local-only history, no telemetry about the pages you visit, and provider sign-ins happen only on the providers' own pages." }
                                p { class: "fx-small", {t(lang_now, "Heads up: the account hub is still rough and buggy — please hold off using it for now while it gets reworked.")} }
                                }
                                { settings_group_header(settings_closed_groups, "g-about-launcher", "Also from the makers") }
                                if settings_group_open(settings_closed_groups, "g-about-launcher") {
                                {
                                    let mut add_launcher = add_tab.clone();
                                    rsx! {
                                        p { class: "fx-small", "Our other open-source Rust project: a Minecraft launcher. It lives on GitHub under xrinbobra888 — tap below to open its page in a new tab." }
                                        div { class: "fx-row", button { class: "fx-pill-btn", onclick: move |_| add_launcher(Some("https://github.com/xrinbobra888/Rust-Minecraft-Launcher".to_string())), "{t(lang_now, \"Open the Void Launcher page\")}" } }
                                    }
                                }
                                }
                                { settings_group_header(settings_closed_groups, "g-about-langs", "Display language") }
                                if settings_group_open(settings_closed_groups, "g-about-langs") {
                                div { class: "fx-row", span { class: "fx-small", "{t(lang_now, \"Settings & home language\")}" },
                                    { let mut s10l = settings; rsx! {
                                        select { class: "fx-select", style: "max-width:220px;", value: "{s10l.read().ui_language}",
                                            onchange: move |evt| s10l.write().ui_language = evt.value(),
                                            option { value: "en", "{t(lang_now, \"English\")}" }
                                            option { value: "uk", "{t(lang_now, \"Українська\")}" }
                                        }
                                    } }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Applies to the Settings navigation, section titles and the built-in home page. Web-page content and a few deep labels remain English for now — full translation is still in progress.\")}" }
                                }
                            }
                            }
                            }
                        }
                        p { class: "fx-small", "Settings auto-save (debounced, only when changed) to %APPDATA%/VoidBrowser/data.json — fully encoded, unreadable at rest — or press Save settings. Reload browser saves everything first (settings, open tabs, active tab, history) and restarts, restoring the same window. Tip: keep-alive pages (Performance tab) make tab switching instant instead of reloading." }
                    }
                } else if current_url == "about:history" {
                    div { class: "fx-page",
                        div { class: "fx-row", style: "align-items:flex-end;", h1 { class: "fx-h1", style: "margin:0;", "{t(lang_now, \"Browser history\")}" }, span { class: "fx-badge", title: "{t(lang_now, \"Shortcut\")}", "{t(lang_now, \"Ctrl+H\")}" }, button { class: "fx-pill-btn", onclick: move |_| history.write().clear(), "{t(lang_now, \"Clear history\")}" } }
                        p { class: "fx-small", "{t(lang_now, \"History on this device only.\")}" }
                        if history.read().is_empty() {
                            p { class: "fx-muted", "{t(lang_now, \"No history yet.\")}" }
                        } else {
                            div { class: "fx-list",
                                for item in history.read().iter().take(300) {
                                    {
                                        let u = item.url.clone();
                                        let t = item.title.clone();
                                        let mut navh = navigate_to.clone();
                                        rsx! {
                                            div { class: "fx-list-row",
                                                button { class: "fx-linkbtn", onclick: move |_| navh(u.clone()), "{t}" }
                                                span { class: "fx-small", "{item.url}" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if current_url == "about:cookies" {
                    div { class: "fx-page",
                        {
                            let all_lines = site_cookies.read().clone();
                            let total = all_lines.len();
                            let q = cookies_query.read().to_lowercase();
                            let filtered: Vec<String> = all_lines
                                .into_iter()
                                .filter(|l| q.is_empty() || l.to_lowercase().contains(&q))
                                .collect();
                            let wvs_refresh = webviews.clone();
                            let wvs_clear = webviews.clone();
                            let mut cookies_sig = site_cookies;
                            let mut q_sig = cookies_query;
                            let has_wv = !webviews.borrow().is_empty();
                            rsx! {
                                div { class: "fx-row", style: "align-items:flex-end;",
                                    h1 { class: "fx-h1", style: "margin:0;", "{t(lang_now, \"Cookies\")}" }
                                    span { class: "fx-small", "{total} stored" }
                                    button { class: "fx-pill-btn", onclick: move |_| {
                                        let snap = cookie_snapshot_any(&wvs_refresh.borrow());
                                        cookies_sig.set(snap);
                                        debug_log("cookies page: refreshed snapshot");
                                    }, "{t(lang_now, \"Refresh\")}" }
                                    button { class: "fx-pill-btn", onclick: move |_| {
                                        let removed = delete_all_cookies(&wvs_clear.borrow());
                                        let snap = cookie_snapshot_any(&wvs_clear.borrow());
                                        cookies_sig.set(snap);
                                        debug_log(&format!("cookies page: deleted all ({removed})"));
                                    }, "{t(lang_now, \"Delete all\")}" }
                                }
                                div { class: "fx-row",
                                    input { class: "fx-input", style: "flex:1; min-width:200px;", placeholder: "{t(lang_now, \"Filter cookies…\")}", value: "{q_sig.read().clone()}", oninput: move |evt| q_sig.set(evt.value()) }
                                }
                                p { class: "fx-small", "{t(lang_now, \"Cookies saved by the websites you opened, in this browser profile. They refresh automatically while a page is open; Refresh re-reads the store now. To stop sites storing new ones, turn off Settings → Profile & security → Cookies.\")}" }
                                if !has_wv {
                                    p { class: "fx-muted", "{t(lang_now, \"No website is open right now, so there is no page to read cookies through. Open any website (e.g. your start page), then come back to this tab.\")}" }
                                } else if filtered.is_empty() {
                                    p { class: "fx-muted", "No cookies match — either no site has set any yet, or the filter hides them all." }
                                } else {
                                    div { class: "fx-list",
                                        for line in filtered.iter() {
                                            {
                                                let target = line.clone();
                                                let wvs_row = webviews.clone();
                                                let mut cookies_row = site_cookies;
                                                rsx! {
                                                    div { class: "fx-list-row",
                                                        span { class: "fx-small", "{target}" }
                                                        button { class: "fx-pill-btn", onclick: move |_| {
                                                            let removed = delete_cookie_line(&wvs_row.borrow(), &target);
                                                            let snap = cookie_snapshot_any(&wvs_row.borrow());
                                                            cookies_row.set(snap);
                                                            debug_log(&format!("cookies page: delete one removed={removed}"));
                                                        }, "{t(lang_now, \"Delete\")}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if *show_overflow_menu.read() || *show_account_menu.read() || addr_drop_open {
                    // Menu is open and the page WebView is hidden — show
                    // nothing behind it (no placeholder text).
                    div { class: "fx-page" }
                } else {
                    div { class: "fx-page fx-loading-page",
                        div { class: "fx-spinner" }
                    }
                }
            }
        }
    }
}
