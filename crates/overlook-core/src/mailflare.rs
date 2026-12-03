//! Settings of a Mailflare account (a self-hosted Cloudflare Worker mail server reached
//! through its REST API). The API key lives in the keyring, never here.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailflareSettings {
    /// The server's base URL without a trailing slash, e.g. `https://mail.example.com`.
    pub base_url: String,
    /// The remote mailbox this account mirrors (`mbx_…`).
    pub mailbox_id: String,
    /// Addresses the server lets this mailbox send as.
    #[serde(default)]
    pub send_as: Vec<String>,
}

impl MailflareSettings {
    /// Trims whitespace and trailing slashes, and adds `https://` when no scheme is given.
    pub fn normalize_base_url(input: &str) -> String {
        let trimmed = input.trim().trim_end_matches('/');
        let with_scheme = if trimmed.contains("://") { trimmed.to_owned() } else { format!("https://{trimmed}") };
        // Users often paste the API root or a page of the web app.
        let lower = with_scheme.to_ascii_lowercase();
        for suffix in ["/api/v1", "/api", "/api-keys"] {
            if lower.ends_with(suffix) {
                return with_scheme[..with_scheme.len() - suffix.len()].to_owned();
            }
        }
        with_scheme
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_are_normalized() {
        assert_eq!(MailflareSettings::normalize_base_url(" mail.example.com/ "), "https://mail.example.com");
        assert_eq!(MailflareSettings::normalize_base_url("https://mail.example.com/api/v1/"), "https://mail.example.com");
        assert_eq!(MailflareSettings::normalize_base_url("http://127.0.0.1:8787"), "http://127.0.0.1:8787");
    }
}
