#[derive(Clone, PartialEq, Debug)]
pub struct TabInfo {
    pub id: usize,
    pub title: String,
    pub url: String,
    pub hibernated: bool,
}
