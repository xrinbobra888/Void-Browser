mod app;
mod data;
mod settings;
mod theme;
mod types;
mod url;

use app::App;

fn main() {
    use dioxus::desktop::{Config, WindowBuilder};

    app::reset_debug_log();
    app::debug_log("process start");

    let config = Config::new().with_window(
        WindowBuilder::new()
            .with_title("Void Browser")
            .with_decorations(false)
            // Same icon on Windows/macOS/Linux (taskbar/Dock/dash): one
            // master PNG decoded to a tao window icon, see app_window_icon.
            .with_window_icon(app::app_window_icon()),
    );

    dioxus::LaunchBuilder::desktop()
        .with_cfg(config)
        .launch(App);
}

