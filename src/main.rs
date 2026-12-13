#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod data;
mod settings;
mod theme;
mod types;
mod url;

use app::App;

fn main() {
    use dioxus::desktop::tao::dpi::LogicalSize;
    use dioxus::desktop::{Config, WindowBuilder};

    // Pre-launch WebView2 check (a few registry opens, <<1ms): without
    // the runtime the Dioxus UI webview cannot even be created, so
    // fail with a clear system dialog (OK / Download) instead of
    // crashing silently inside the framework.
    if !app::webview2_runtime_present() {
        app::show_missing_webview2_dialog();
        return;
    }

    app::reset_debug_log();
    app::debug_log("process start");

    let config = Config::new()
        .with_disable_context_menu(true)
        // Belt and suspenders for the grey WebView2/Edge menu over the
        // browser UI (tabs/nav): a capture-phase listener in <head>
        // prevents the default on every contextmenu, even if an
        // element handler stops propagation. Right-clicks on tabs are
        // handled via mousedown -> our own in-window menu.
        .with_custom_head(app::NO_CONTEXT_MENU_HEAD.to_string())
        .with_window(
            WindowBuilder::new()
                .with_title("Void Browser")
                .with_decorations(false)
                // Explicit initial size: with none specified, a launch
                // while a fullscreen-exclusive app owns the display
                // can park the window off-screen at a tiny size
                // (observed (-25600,-25600), ~170px) — on the taskbar
                // but on no monitor. BrowserApp's startup guard
                // additionally recenters any parked/off-screen window.
                .with_inner_size(LogicalSize::new(1280.0, 800.0))
                // Same icon on Windows/macOS/Linux (taskbar/Dock/dash): one
                // master PNG decoded to a tao window icon, see app_window_icon.
                .with_window_icon(app::app_window_icon()),
        );

    dioxus::LaunchBuilder::desktop()
        .with_cfg(config)
        .launch(App);
}

