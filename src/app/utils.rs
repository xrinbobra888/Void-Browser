//! Pure utility helpers -> colors, encoding, URL parsing, layout math
//! No Dioxus component state here; these are testable free functions.

use dioxus::desktop::tao::dpi::{LogicalPosition, LogicalSize};
use dioxus::desktop::wry::Rect;

use crate::settings::BrowserSettings;

/// Chrome heights must match theme.css .fx-chrome measurements.
/// No separate title row: window controls live in the tab row, so these
/// are just padding + tab row + nav row (+ border).
/// Normal: 8+36+8+40+10+1 = 103. Compact: 6+30+6+34+8+1 = 85.
pub const TOP_BAR_HEIGHT: f64 = 103.0;
pub const TOP_BAR_HEIGHT_COMPACT: f64 = 85.0;

/// Named accent presets: (accent, accent2) -> Settings swatches source of truth.
pub fn preset_colors(name: &str) -> (&'static str, &'static str) {
    match name {
        "blue" => ("#3b82f6", "#22d3ee"),
        "green" => ("#22c55e", "#86efac"),
        "orange" => ("#f97316", "#fdba74"),
        "red" => ("#ef4444", "#fca5a5"),
        "pink" => ("#ec4899", "#f9a8d4"),
        "cyan" => ("#06b6d4", "#67e8f9"),
        "amber" => ("#f59e0b", "#fbbf24"),
        "lime" => ("#84cc16", "#bef264"),
        "teal" => ("#14b8a6", "#5eead4"),
        "indigo" => ("#6366f1", "#818cf8"),
        "rose" => ("#f43f5e", "#fb7185"),
        _ => ("#7c5cff", "#2dd4bf"),
    }
}

/// Parse "#RRGGBB" -> (r,g,b) in 0.0..1.0 -> None if invalid.
pub fn hex_to_rgb(hex: &str) -> Option<(f64, f64, f64)> {
    if hex.len() != 7 || !hex.starts_with('#') {
        return None;
    }
    let r = u8::from_str_radix(&hex[1..3], 16).ok()? as f64 / 255.0;
    let g = u8::from_str_radix(&hex[3..5], 16).ok()? as f64 / 255.0;
    let b = u8::from_str_radix(&hex[5..7], 16).ok()? as f64 / 255.0;
    Some((r, g, b))
}

/// Derive matching accent2 -> hue shift +24°, lighten -> harmonious gradient.
pub fn derive_accent2(hex: &str) -> String {
    let Some((r, g, b)) = hex_to_rgb(hex) else {
        return "#2dd4bf".to_string();
    };
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    let (mut h, mut s) = (0.0f64, 0.0f64);
    if d > 0.0 {
        s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        h = if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } * 60.0;
    }
    h = (h + 24.0).rem_euclid(360.0);
    s = (s * 0.9).clamp(0.35, 0.9);
    let l2 = (l.max(0.38) + 0.24).min(0.82);
    let c = (1.0 - (2.0 * l2 - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l2 - c / 2.0;
    let (r2, g2, b2) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let enc = |v: f64| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", enc(r2), enc(g2), enc(b2))
}

/// "#RRGGBB" + opacity% -> "rgba(r,g,b,a)" -> for CSS alpha backgrounds.
pub fn hex_alpha(hex: &str, opacity_pct: u8) -> String {
    match hex_to_rgb(hex) {
        Some((r, g, b)) => format!(
            "rgba({},{},{},{:.2})",
            (r * 255.0).round() as u8,
            (g * 255.0).round() as u8,
            (b * 255.0).round() as u8,
            (opacity_pct.clamp(10, 100) as f64) / 100.0
        ),
        None => hex.to_string(),
    }
}

/// Named background gradients -> CSS linear-gradient string or None.
pub fn bg_gradient_css(name: &str) -> Option<&'static str> {
    match name {
        "sunset" => Some("linear-gradient(135deg,#2b1055 0%,#7597de 55%,#ff9a8b 130%)"),
        "ocean" => Some("linear-gradient(160deg,#0f2027 0%,#203a43 45%,#2c5364 100%)"),
        "forest" => Some("linear-gradient(150deg,#0b2618 0%,#14532d 55%,#3f6212 120%)"),
        "mono" => Some("linear-gradient(180deg,#18181b 0%,#27272a 60%,#09090b 100%)"),
        "dawn" => Some("linear-gradient(160deg,#fde68a 0%,#fbcfe8 55%,#bfdbfe 120%)"),
        "midnight" => Some("linear-gradient(180deg,#020617 0%,#0f172a 60%,#000000 100%)"),
        "aurora" => Some("linear-gradient(135deg,#052e16 0%,#065f46 35%,#4c1d95 75%,#0ea5e9 120%)"),
        "crimson" => Some("linear-gradient(150deg,#450a0a 0%,#991b1b 55%,#111827 120%)"),
        _ => None,
    }
}

/// Base64 encode -> standard alphabet with padding -> for data URIs.
pub fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((data.len() + 2) / 3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// URL -> host part (no scheme/port/path) -> for favicon lookup.
pub fn url_host(url: &str) -> String {
    let s = url.split("://").nth(1).unwrap_or(url);
    let s = s.split('/').next().unwrap_or(s);
    let s = s
        .split(|c| c == ':' || c == '?' || c == '#')
        .next()
        .unwrap_or(s);
    s.trim().to_string()
}

/// Site -> Google favicons URL or None for about:/empty -> tab icon source.
pub fn favicon_url(url: &str) -> Option<String> {
    if url.starts_with("about:") || url.is_empty() {
        return None;
    }
    let host = url_host(url);
    if host.is_empty() {
        None
    } else {
        Some(format!(
            "https://www.google.com/s2/favicons?domain={}&sz=64",
            host
        ))
    }
}

/// Which tab indices render directly -> rest behind "..." -> pinned: active + dragging.
/// Tabs shrink first, then overflow. Single source for renderer + drag logic.
pub fn compute_visible_indices(
    total: usize,
    active_idx: usize,
    drag_idx: Option<usize>,
    win_w: f64,
) -> Vec<usize> {
    if total == 0 {
        return Vec::new();
    }
    let avail = (win_w - 84.0).max(160.0);
    if (total as f64) * 70.0 <= avail {
        return (0..total).collect();
    }
    let avail2 = (avail - 42.0).max(70.0);
    let mut count = (avail2 / 70.0).floor() as usize;
    if count == 0 {
        count = 1;
    }
    if count >= total {
        count = total.saturating_sub(1).max(1);
    }
    let mut idx: Vec<usize> = (0..count).collect();
    if active_idx >= count {
        idx[count - 1] = active_idx;
        idx.sort_unstable();
    }
    if let Some(didx) = drag_idx {
        if didx < total && !idx.contains(&didx) {
            if let Some(slot) = idx.iter().rposition(|&i| i != active_idx) {
                idx[slot] = didx;
            } else {
                idx[0] = didx;
            }
            idx.sort_unstable();
        }
    }
    idx
}

/// Pixel width of one tab slot -> mirrors theme.css flex rules -> drag swap threshold.
pub fn estimate_slot_width(win_w: f64, visible_count: usize, has_overflow: bool, compact: bool) -> f64 {
    let count = visible_count.max(1);
    let padding = if compact { 20.0 } else { 24.0 };
    let controls_w = if has_overflow { 82.0 } else { 38.0 };
    let inner_w = (win_w - padding - 6.0 - controls_w).max(120.0);
    let raw = (inner_w - ((count - 1) as f64) * 6.0) / count as f64;
    let tab_w = if raw < 72.0 {
        raw.clamp(44.0, 52.0)
    } else if raw < 118.0 {
        raw.clamp(56.0, 150.0)
    } else {
        raw.clamp(56.0, 220.0)
    };
    tab_w + 6.0
}

// ---------- Layout geometry -> shared by renderer + WebView bounds ----------
// --- DOM chrome ends —> native page starts (must never disagree) ---

/// Top chrome height -> compact/vertical variants -> WebView top offset.
pub fn chrome_height(compact: bool, vertical: bool) -> f64 {
    match (vertical, compact) {
        (false, false) => TOP_BAR_HEIGHT,
        (false, true) => TOP_BAR_HEIGHT_COMPACT,
        // Vertical: tab strip is a fixed sidebar (out of flow), so the
        // chrome is only the nav row: 8+40+10+1 = 59 / 6+34+8+1 = 49.
        (true, false) => 59.0,
        (true, true) => 49.0,
    }
}

/// Sidebar width clamp -> 160..360px -> vertical tabs page offset.
pub fn sidebar_width(st: &BrowserSettings) -> f64 {
    st.sidebar_width.clamp(160, 360) as f64
}

/// Est. RAM per live WebView2 page -> budget math (WebView2 hides per-tab RAM).
/// Standard: 1 GB per tab (1024 MB) by default.
pub const EST_MB_PER_LIVE_TAB: u32 = 1024;

/// Live-tab limit -> budget MB/estimate OR keep-alive count -> LRU eviction bound.
pub fn effective_live_limit(st: &BrowserSettings) -> usize {
    if st.ram_budget_mb > 0 {
        (st.ram_budget_mb / EST_MB_PER_LIVE_TAB).max(1) as usize
    } else {
        st.keep_alive_tabs.clamp(1, 8) as usize
    }
}

/// Compact chrome effective value: manual flag OR density=compact.
pub fn compact_effective(st: &BrowserSettings) -> bool {
    st.compact_tabs || st.window_density == "compact"
}

/// Page WebView bounds -> chrome top + sidebar left -> full-size content area.
pub fn content_bounds(st: &BrowserSettings, inner_w: f64, inner_h: f64) -> Rect {
    let top = chrome_height(compact_effective(st), st.tabs_vertical);
    let left = if st.tabs_vertical { sidebar_width(st) } else { 0.0 };
    Rect {
        position: LogicalPosition::new(left, top).into(),
        size: LogicalSize::new(
            (inner_w - left).max(100.0),
            (inner_h - top).max(100.0),
        )
        .into(),
    }
}

/// Menu-open page bounds -> shrink sideways to free menu strip (legacy path;
/// overlay windows now float OVER page, so this is mostly unused).
pub fn menu_bounds_tuple(
    st: &BrowserSettings,
    inner_w: f64,
    inner_h: f64,
    account_open: bool,
    overflow_open: bool,
) -> (f64, f64, f64, f64) {
    let top = chrome_height(compact_effective(st), st.tabs_vertical);
    let left = if st.tabs_vertical { sidebar_width(st) } else { 0.0 };
    let mut x = left;
    let mut w = (inner_w - left).max(100.0);
    let h = (inner_h - top).max(100.0);
    if account_open {
        w = (w - 324.0).max(220.0);
    }
    if overflow_open {
        if st.tabs_vertical {
            let shift = 308.0f64.min((w - 220.0).max(0.0));
            x += shift;
            w -= shift;
        } else if !account_open {
            w = (w - 324.0).max(220.0);
        }
    }
    (x, top, w.max(100.0), h)
}

/// Provider sign-up/sign-in page -> opened in its own small official
/// window ("Sign in with…"). The provider owns that page (Void never
/// sees the provider password and ships no OAuth secrets); pressing
/// Done there links/signs-in the account in the Accounts manager.
/// All URLs are the providers' official login pages:
/// Google, Microsoft, Apple, Firefox/Mozilla, Opera, GitHub, Discord,
/// Steam.
pub fn provider_signin_url(provider: &str) -> Option<&'static str> {
    match provider {
        "Google" => Some("https://accounts.google.com/signin"),
        "Microsoft" => Some("https://login.live.com/"),
        "Apple" => Some("https://appleid.apple.com/signin"),
        "Firefox" => Some("https://accounts.firefox.com/signin"),
        "Opera" => Some("https://auth.opera.com/account/login"),
        "GitHub" => Some("https://github.com/login"),
        "Discord" => Some("https://discord.com/login"),
        "Steam" => Some("https://store.steampowered.com/login/"),
        _ => None,
    }
}

/// Effective font scale -> user % × auto-scale factor (1600px reference).
pub fn effective_font_scale(st: &BrowserSettings, win_w: f64) -> f64 {
    let base = st.font_scale.clamp(50, 200) as f64 / 100.0;
    if st.font_auto_scale {
        let factor = (win_w.max(480.0) / 1600.0).clamp(0.85, 1.20);
        base * factor
    } else {
        base
    }
}
