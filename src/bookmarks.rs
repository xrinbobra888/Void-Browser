#[derive(Clone, PartialEq, Debug)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
}

pub fn default_bookmarks() -> Vec<Bookmark> {
    vec![
        Bookmark { title: "Google".into(), url: "https://www.google.com".into() },
        Bookmark { title: "GitHub".into(), url: "https://github.com".into() },
        Bookmark { title: "Rust MC Launcher".into(), url: "https://github.com/xrinbobra888/Rust-Minecraft-Launcher".into() },
    ]
}
