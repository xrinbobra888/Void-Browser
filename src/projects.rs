#[derive(Clone, PartialEq)]
pub struct ProjectEntry {
    pub name: String,
    pub desc: String,
    pub url: String,
    pub tags: Vec<String>,
}

pub fn default_projects() -> Vec<ProjectEntry> {
    vec![
        ProjectEntry {
            name: "Rust Minecraft Launcher".to_string(),
            desc: "A Rust-based Minecraft launcher project (from GitHub).".to_string(),
            url: "https://github.com/xrinbobra888/Rust-Minecraft-Launcher".to_string(),
            tags: vec!["Rust".into(), "Minecraft".into(), "Launcher".into()],
        },
        ProjectEntry {
            name: "Browser (this app)".to_string(),
            desc: "Your custom Rust browser workspace.".to_string(),
            url: "about:projects".to_string(),
            tags: vec!["Rust".into(), "Dioxus".into(), "Browser".into()],
        },
    ]
}
