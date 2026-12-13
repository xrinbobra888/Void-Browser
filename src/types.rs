#[derive(Clone, PartialEq, Debug)]
pub struct TabInfo {
    pub id: usize,
    pub title: String,
    pub url: String,
    pub hibernated: bool,
    /// Pinned tab: parked at the front of the strip as a favicon-only
    /// chip; survives "Close other tabs" / "Close tabs to the right".
    pub pinned: bool,
    /// Muted tab: media elements in its page are muted (enforced by the
    /// page-state script via a per-URL localStorage flag).
    pub muted: bool,
}
