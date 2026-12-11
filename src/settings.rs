use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct BrowserSettings {
    #[serde(default = "default_true")]
    pub dark_mode: bool,
    #[serde(default = "default_true")]
    pub show_bookmarks_bar: bool,
    #[serde(default)]
    pub search_engine: SearchEngine,
    #[serde(default = "default_true")]
    pub animations: bool,
    #[serde(default)]
    pub compact_tabs: bool,
    #[serde(default = "default_homepage")]
    pub homepage: String,
    /// Constructor list of start-page presets (URLs). Empty = just the
    /// homepage. The active start page is `homepage` itself.
    #[serde(default)]
    pub start_pages: Vec<String>,
    #[serde(default = "default_true")]
    pub plasma_base: bool,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default)]
    pub accent_rgb: String,
    #[serde(default = "default_font_scale")]
    pub font_scale: u8,
    #[serde(default)]
    pub discord_name: String,
    /// Discord presence status shown next to the name in the nav bar:
    /// "online" | "idle" | "dnd" | "invisible".
    #[serde(default = "default_discord_status")]
    pub discord_status: String,
    /// Free-form activity line for the Discord presence ("Browsing…").
    #[serde(default = "default_discord_activity")]
    pub discord_activity: String,
    /// How many recently used pages keep a live WebView (LRU). Higher =
    /// instant tab switching without reload, more RAM. Clamped 1..=8.
    #[serde(default = "default_keep_alive")]
    pub keep_alive_tabs: u8,
    /// RAM budget for live tabs, in MB. 0 = off (the keep-alive count
    /// above decides). When over budget, the page that has been in the
    /// background the longest hibernates first (Firefox-style lazy tab
    /// discarding); the visible page is never hibernated. Per-page cost
    /// is estimated (WebView2 exposes no per-tab RAM figures), see
    /// EST_MB_PER_LIVE_TAB in app helpers.
    #[serde(default)]
    pub ram_budget_mb: u32,
    /// Tabs on the left sidebar (vertical) instead of the top strip.
    #[serde(default)]
    pub tabs_vertical: bool,
    /// Sidebar width in px when tabs are vertical. Clamped 160..=360.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u16,
    /// Scale the font by the window resolution on top of font_scale.
    #[serde(default = "default_true")]
    pub font_auto_scale: bool,
    /// Custom top-chrome (window/tab/nav bars) color, "" = theme.
    #[serde(default)]
    pub chrome_color: String,
    /// Opacity of the custom chrome color, %. Clamped 10..=100.
    #[serde(default = "default_chrome_opacity")]
    pub chrome_opacity: u8,
    /// Custom app background color, "" = theme gradient.
    #[serde(default)]
    pub bg_color: String,
    /// Named gradient preset for the app background, "" = none.
    #[serde(default)]
    pub bg_gradient: String,
    /// Custom background image URL (http/https), "" = none.
    #[serde(default)]
    pub bg_image: String,
    /// Custom avatar image picked from a local file (stored as a data: URL), "" = none. Shows as avatar icon in menus.
    #[serde(default)]
    pub avatar_image_url: String,
    /// Experimental (Settings → Experimental): replace the Settings
    /// gear in the nav bar with an account/profile button.
    /// Only takes effect after a browser reload, and only together with
    /// the second confirmation checkbox (double-check).
    #[serde(default)]
    pub experimental_account_button: bool,
    #[serde(default)]
    pub account_button_confirm: bool,
    /// Experimental: when signed in with a provider account, also show
    /// the provider email in the profile (account menu / Active account).
    #[serde(default)]
    pub show_provider_profile_info: bool,
    /// How many of the most recently visited pages the profile/account
    /// previews show. Default 10; the input allows 1..=500. Larger values
    /// cost more memory/DOM in those lists (see the disclaimer in
    /// Settings → Performance).
    #[serde(default = "default_history_show_limit")]
    pub history_show_limit: u16,
    /// Allow sites to store cookies and site data. When off, new pages
    /// run in incognito (ephemeral) mode: cookies/storage are discarded
    /// instead of written to the profile. Applies to pages created
    /// after the change; already-open pages keep their current mode.
    #[serde(default = "default_true")]
    pub cookies_enabled: bool,
    /// Allow JavaScript in pages. Off = newly created pages run with
    /// JavaScript disabled (most modern sites will look broken).
    #[serde(default = "default_true")]
    pub javascript_enabled: bool,
    /// Legacy flag, kept for settings-file compatibility (superseded by
    /// download_folder below; downloads default to %USERPROFILE%\Downloads).
    #[serde(default = "default_true")]
    pub downloads_to_folder: bool,
    /// Custom downloads folder. "" = %USERPROFILE%\Downloads (the system
    /// folder). The file picker in Profile & security sets this; the
    /// download handlers read it via the app's folder override.
    #[serde(default)]
    pub download_folder: String,
    // ---- Launch behaviour (Settings -> At launch) ----
    /// Reopen the previous session's windows/tabs at start.
    #[serde(default = "default_true")]
    pub restore_previous: bool,
    /// Start Void with Windows sign-in (HKCU Run key, written on toggle).
    #[serde(default)]
    pub autostart: bool,
    /// Periodically verify Void is the system default browser.
    #[serde(default)]
    pub check_default_browser: bool,
    /// Show the default-browser reminder prompt at launch (needs the
    /// check above; the prompt's own "don't remind me" turns check off).
    #[serde(default = "default_true")]
    pub default_browser_prompt: bool,
    // ---- Theme mode / density / language ----
    /// "system" | "light" | "dark"; "" = derive from legacy dark_mode.
    #[serde(default)]
    pub theme_mode: String,
    /// "auto" | "standard" | "compact" | "touch"; "" = standard.
    #[serde(default)]
    pub window_density: String,
    /// UI language code for Settings/Home headings: en | uk.
    #[serde(default = "default_language")]
    pub ui_language: String,
    // ---- Built-in home page (about:home) ----
    /// Fallback backdrop image (data URL) for the built-in home page.
    #[serde(default)]
    pub home_wallpaper: String,
    /// Per-search-engine backdrop images (data URLs), keyed by engine
    /// name ("Google", "Bing", ...). Wins over home_wallpaper when the
    /// current search engine has one. Client-side only: files are read
    /// once when picked and decoded by the home page <img> only while
    /// that page is open — no polling, no network.
    #[serde(default)]
    pub engine_wallpapers: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub home_show_logo: bool,
    #[serde(default = "default_true")]
    pub home_show_search: bool,
    #[serde(default = "default_true")]
    pub home_show_shortcuts: bool,
    /// Shortcut tile rows on the home page, clamped 1..=4.
    #[serde(default = "default_home_rows")]
    pub home_shortcut_rows: u8,
    #[serde(default = "default_true")]
    pub home_show_widgets: bool,
    #[serde(default = "default_true")]
    pub widget_clock: bool,
    #[serde(default = "default_true")]
    pub widget_crossword: bool,
    #[serde(default = "default_true")]
    pub widget_lists: bool,
    #[serde(default = "default_true")]
    pub widget_picture: bool,
    #[serde(default = "default_true")]
    pub widget_timer: bool,
    #[serde(default = "default_true")]
    pub widget_weather: bool,
    /// User list widget entries (plain lines, capped in the UI).
    #[serde(default)]
    pub home_lists: Vec<String>,
    #[serde(default = "default_true")]
    pub recent_activity: bool,
    #[serde(default = "default_true")]
    pub recent_visited: bool,
    #[serde(default = "default_true")]
    pub recent_bookmarks: bool,
    #[serde(default = "default_true")]
    pub recent_downloaded: bool,
    /// Items shown per recent-activity card on the home page, clamped
    /// 1..=4 in the UI (1 row ~ a compact feed, 4 rows ~ up to 12 nudges).
    #[serde(default = "default_recent_rows")]
    pub recent_activity_rows: u8,
    // ---- Address bar results study (Settings -> General) ----
    #[serde(default = "default_true")]
    pub addr_suggestions: bool,
    #[serde(default = "default_true")]
    pub addr_sugg_before_history: bool,
    #[serde(default)]
    pub addr_sugg_private: bool,
    #[serde(default)]
    pub addr_sugg_trending: bool,
    #[serde(default = "default_true")]
    pub addr_cat_history: bool,
    #[serde(default = "default_true")]
    pub addr_cat_bookmarks: bool,
    #[serde(default = "default_true")]
    pub addr_cat_open_tabs: bool,
    #[serde(default = "default_true")]
    pub addr_cat_shortcuts: bool,
    #[serde(default = "default_true")]
    pub addr_cat_recent_searches: bool,
    #[serde(default)]
    pub addr_cat_engines: bool,
    #[serde(default = "default_true")]
    pub addr_cat_quick_actions: bool,
    /// Skip the results list when Tab moves focus out of the address bar.
    #[serde(default)]
    pub addr_skip_results_tab: bool,
    /// Recent submitted queries (newest first, capped in code).
    #[serde(default)]
    pub addr_recent_searches: Vec<String>,
    // ---- Accessibility (Settings -> Accessibility) ----
    /// Default page zoom percent (50..=200), applied via the WebView.
    #[serde(default = "default_page_zoom")]
    pub page_zoom_pct: u16,
    /// Zoom text only (injected text-size-adjust instead of full zoom).
    #[serde(default)]
    pub page_zoom_text_only: bool,
    /// Page font family override; "" = site default.
    #[serde(default)]
    pub page_font_family: String,
    /// Page base font size px; 0 = site default.
    #[serde(default)]
    pub page_font_size: u8,
    /// Website colour override: "auto" | "off" | "custom"; "" = auto.
    #[serde(default)]
    pub contrast_mode: String,
    #[serde(default)]
    pub page_color_bg: String,
    #[serde(default)]
    pub page_color_text: String,
    #[serde(default)]
    pub page_color_link: String,
    #[serde(default)]
    pub touch_keyboard: bool,
    #[serde(default = "default_true")]
    pub media_key_control: bool,
    #[serde(default = "default_true")]
    pub autoscroll_middle: bool,
    #[serde(default)]
    pub underline_links: bool,
    #[serde(default = "default_true")]
    pub smooth_scrolling: bool,
    // ---- Downloads behaviour ----
    /// Ask where to save each file before downloading.
    #[serde(default)]
    pub ask_download_location: bool,
    /// Delete downloads made from incognito (private) tabs when that
    /// tab is closed.
    #[serde(default = "default_true")]
    pub delete_private_downloads: bool,
    // ---- Experimental: AI posture, IME, tab notes ----
    /// Master switch: block every AI enhancement surface in the UI.
    #[serde(default = "default_true")]
    pub ai_block_all: bool,
    /// Per-feature AI state: "available" | "enabled" | "blocked".
    #[serde(default)]
    pub ai_features: std::collections::BTreeMap<String, String>,
    /// Show address results while IME composition is in progress.
    #[serde(default)]
    pub ime_composition_results: bool,
    #[serde(default)]
    pub tab_notes_enabled: bool,
    /// Sticky notes keyed by page URL (experimental feature).
    #[serde(default)]
    pub tab_notes: std::collections::BTreeMap<String, String>,
}

fn default_language() -> String { "en".to_string() }
fn default_home_rows() -> u8 { 2 }
fn default_recent_rows() -> u8 { 2 }
fn default_page_zoom() -> u16 { 100 }

fn default_discord_status() -> String { "online".to_string() }
fn default_discord_activity() -> String { "Browsing in Void Browser".to_string() }
fn default_keep_alive() -> u8 { 5 }
fn default_sidebar_width() -> u16 { 224 }
fn default_chrome_opacity() -> u8 { 100 }
fn default_true() -> bool { true }
fn default_font_scale() -> u8 { 100 }
fn default_history_show_limit() -> u16 { 10 }
fn default_homepage() -> String { "https://www.google.com/".to_string() }
fn default_accent() -> String { "purple".to_string() }

pub fn is_valid_hex_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, PartialEq, Debug, Serialize)]
pub enum SearchEngine {
    Google,
    DuckDuckGo,
    Bing,
    Brave,
    Ecosia,
    Startpage,
    Qwant,
    Mojeek,
    Yahoo,
    Aol,
    Baidu,
    Naver,
    Seznam,
}

// Custom Deserialize (instead of derive) so config files saved with the
// removed Yandex engine still load: the Russian-origin engine is gone
// from the UI, and old configs transparently fall back to DuckDuckGo
// (unknown values fall back to Google) instead of failing the whole
// settings file.
impl<'de> Deserialize<'de> for SearchEngine {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "DuckDuckGo" => SearchEngine::DuckDuckGo,
            "Bing" => SearchEngine::Bing,
            "Brave" => SearchEngine::Brave,
            "Ecosia" => SearchEngine::Ecosia,
            "Startpage" => SearchEngine::Startpage,
            "Qwant" => SearchEngine::Qwant,
            "Mojeek" => SearchEngine::Mojeek,
            "Yahoo" => SearchEngine::Yahoo,
            "Aol" | "AOL" => SearchEngine::Aol,
            "Baidu" => SearchEngine::Baidu,
            "Naver" => SearchEngine::Naver,
            "Seznam" => SearchEngine::Seznam,
            // Removed Russian-origin engine -> neutral fallback.
            "Yandex" => SearchEngine::DuckDuckGo,
            _ => SearchEngine::Google,
        })
    }
}

impl Default for SearchEngine {
    fn default() -> Self { SearchEngine::Google }
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            dark_mode: true,
            show_bookmarks_bar: true,
            search_engine: SearchEngine::Google,
            animations: true,
            compact_tabs: false,
            homepage: default_homepage(),
            start_pages: Vec::new(),
            plasma_base: true,
            accent: default_accent(),
            accent_rgb: String::new(),
            font_scale: 100,
            discord_name: String::new(),
            discord_status: default_discord_status(),
            discord_activity: default_discord_activity(),
            keep_alive_tabs: default_keep_alive(),
            ram_budget_mb: 0,
            tabs_vertical: false,
            sidebar_width: default_sidebar_width(),
            font_auto_scale: true,
            chrome_color: String::new(),
            chrome_opacity: default_chrome_opacity(),
            bg_color: String::new(),
            bg_gradient: String::new(),
            bg_image: String::new(),
            avatar_image_url: String::new(),
            experimental_account_button: false,
            account_button_confirm: false,
            show_provider_profile_info: false,
            history_show_limit: default_history_show_limit(),
            cookies_enabled: true,
            javascript_enabled: true,
            downloads_to_folder: true,
            download_folder: String::new(),
            restore_previous: true,
            autostart: false,
            check_default_browser: false,
            default_browser_prompt: true,
            theme_mode: String::new(),
            window_density: String::new(),
            ui_language: default_language(),
            home_wallpaper: String::new(),
            engine_wallpapers: std::collections::BTreeMap::new(),
            home_show_logo: true,
            home_show_search: true,
            home_show_shortcuts: true,
            home_shortcut_rows: default_home_rows(),
            home_show_widgets: true,
            widget_clock: true,
            widget_crossword: true,
            widget_lists: true,
            widget_picture: true,
            widget_timer: true,
            widget_weather: true,
            home_lists: Vec::new(),
            recent_activity: true,
            recent_visited: true,
            recent_bookmarks: true,
            recent_downloaded: true,
            recent_activity_rows: default_recent_rows(),
            addr_suggestions: true,
            addr_sugg_before_history: true,
            addr_sugg_private: false,
            addr_sugg_trending: false,
            addr_cat_history: true,
            addr_cat_bookmarks: true,
            addr_cat_open_tabs: true,
            addr_cat_shortcuts: true,
            addr_cat_recent_searches: true,
            addr_cat_engines: false,
            addr_cat_quick_actions: true,
            addr_skip_results_tab: false,
            addr_recent_searches: Vec::new(),
            page_zoom_pct: default_page_zoom(),
            page_zoom_text_only: false,
            page_font_family: String::new(),
            page_font_size: 0,
            contrast_mode: String::new(),
            page_color_bg: String::new(),
            page_color_text: String::new(),
            page_color_link: String::new(),
            touch_keyboard: false,
            media_key_control: true,
            autoscroll_middle: true,
            underline_links: false,
            smooth_scrolling: true,
            ask_download_location: false,
            delete_private_downloads: true,
            ai_block_all: true,
            ai_features: std::collections::BTreeMap::new(),
            ime_composition_results: false,
            tab_notes_enabled: false,
            tab_notes: std::collections::BTreeMap::new(),
        }
    }
}

impl SearchEngine {
    pub fn query_url(&self, q: &str) -> String {
        // Real form-encoding (&, #, %, non-ASCII, ...): the old
        // space->"+" replace broke queries containing those characters.
        let encoded: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
        match self {
            SearchEngine::Google => format!("https://www.google.com/search?q={encoded}"),
            SearchEngine::DuckDuckGo => format!("https://duckduckgo.com/?q={encoded}"),
            SearchEngine::Bing => format!("https://www.bing.com/search?q={encoded}"),
            SearchEngine::Brave => format!("https://search.brave.com/search?q={encoded}"),
            SearchEngine::Ecosia => format!("https://www.ecosia.org/search?q={encoded}"),
            SearchEngine::Startpage => {
                format!("https://www.startpage.com/sp/search?query={encoded}")
            }
            SearchEngine::Qwant => format!("https://www.qwant.com/?q={encoded}&t=web"),
            SearchEngine::Mojeek => format!("https://www.mojeek.com/search?q={encoded}"),
            SearchEngine::Yahoo => format!("https://search.yahoo.com/search?p={encoded}"),
            SearchEngine::Aol => format!("https://search.aol.com/aol/search?q={encoded}"),
            SearchEngine::Baidu => format!("https://www.baidu.com/s?wd={encoded}"),
            SearchEngine::Naver => {
                format!("https://search.naver.com/search.naver?query={encoded}")
            }
            SearchEngine::Seznam => format!("https://search.seznam.cz/?q={encoded}"),
        }
    }
    /// Every engine in UI order (wallpaper gallery, engine suggestions).
    pub fn all() -> Vec<SearchEngine> {
        vec![
            SearchEngine::Google,
            SearchEngine::DuckDuckGo,
            SearchEngine::Bing,
            SearchEngine::Brave,
            SearchEngine::Ecosia,
            SearchEngine::Startpage,
            SearchEngine::Qwant,
            SearchEngine::Mojeek,
            SearchEngine::Yahoo,
            SearchEngine::Aol,
            SearchEngine::Baidu,
            SearchEngine::Naver,
            SearchEngine::Seznam,
        ]
    }

    /// Stable string key (serde variant name / wallpaper map key).
    pub fn key(&self) -> &'static str {
        match self {
            SearchEngine::Google => "Google",
            SearchEngine::DuckDuckGo => "DuckDuckGo",
            SearchEngine::Bing => "Bing",
            SearchEngine::Brave => "Brave",
            SearchEngine::Ecosia => "Ecosia",
            SearchEngine::Startpage => "Startpage",
            SearchEngine::Qwant => "Qwant",
            SearchEngine::Mojeek => "Mojeek",
            SearchEngine::Yahoo => "Yahoo",
            SearchEngine::Aol => "Aol",
            SearchEngine::Baidu => "Baidu",
            SearchEngine::Naver => "Naver",
            SearchEngine::Seznam => "Seznam",
        }
    }

    #[allow(dead_code)]
    pub fn name(&self) -> &'static str {
        match self {
            SearchEngine::Google => "Google",
            SearchEngine::DuckDuckGo => "DuckDuckGo",
            SearchEngine::Bing => "Bing",
            SearchEngine::Brave => "Brave",
            SearchEngine::Ecosia => "Ecosia",
            SearchEngine::Startpage => "Startpage",
            SearchEngine::Qwant => "Qwant",
            SearchEngine::Mojeek => "Mojeek",
            SearchEngine::Yahoo => "Yahoo",
            SearchEngine::Aol => "AOL",
            SearchEngine::Baidu => "Baidu",
            SearchEngine::Naver => "Naver",
            SearchEngine::Seznam => "Seznam",
        }
    }
}
