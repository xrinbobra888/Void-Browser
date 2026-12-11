use crate::settings::SearchEngine;
use url::Url;

pub fn normalize_url_with_engine(input: &str, engine: &SearchEngine) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return "about:blank".to_string();
    }
    if trimmed.starts_with("about:") || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    if trimmed.contains('.') && !trimmed.contains(' ') && !trimmed.contains(" ") {
        let with_scheme = format!("https://{trimmed}");
        if Url::parse(&with_scheme).is_ok() {
            return with_scheme;
        }
    }
    engine.query_url(trimmed)
}

/// Form-encode a query value (address-bar trending suggestions).
pub fn form_encode_pub(q: &str) -> String {
    url::form_urlencoded::byte_serialize(q.as_bytes()).collect()
}

pub fn extract_domain(raw_url: &str) -> String {
    if raw_url == "about:home" || raw_url == "about:newtab" {
        return "New Page".to_string();
    }
    if raw_url.starts_with("about:") {
        return "Void Browser".to_string();
    }
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "Tab".to_string())
}

