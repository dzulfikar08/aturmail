//! A small blocking client for Mailflare's REST API (`/api/v1`). Call from a background
//! thread. Every request carries the API key as a bearer token; redirects are refused so the
//! key never follows one to another host.

use crate::ProviderError;
use serde_json::Value;
use std::time::Duration;

/// Capabilities the provider relies on. Older servers lack the change feed, raw messages,
/// stars, folders or draft updates, and are refused at setup.
pub const REQUIRED_CAPABILITIES: &[&str] = &["changes", "raw", "star", "folders", "draft-update"];

/// Largest response read into memory: raw messages and attachments.
const MAX_BODY: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 400: the request was malformed (for `/changes`, an unknown cursor).
    BadRequest(String),
    /// 401: a bad key, or one without the scope the call needs.
    Unauthorized,
    /// 403: the key's owner may not do this.
    Forbidden(String),
    /// 404: the resource is gone, or the key's owner cannot see it.
    NotFound,
    /// 409: a name already in use.
    Conflict(String),
    RateLimited(String),
    Server(String),
    Client(u16, String),
    /// The server could not be reached, or the connection dropped.
    Transport(String),
}

impl From<ApiError> for ProviderError {
    fn from(e: ApiError) -> Self {
        match e {
            ApiError::Transport(_) => ProviderError::Offline,
            ApiError::Unauthorized => ProviderError::SignInRequired,
            ApiError::Forbidden(m) => ProviderError::Rejected(if m.is_empty() { "Mailflare refused this change for your mailbox".into() } else { format!("Mailflare refused this: {m}") }),
            ApiError::RateLimited(m) => ProviderError::RateLimited(m),
            ApiError::Server(m) => ProviderError::Temporary(m),
            ApiError::NotFound => ProviderError::Rejected("not found on the Mailflare server".into()),
            ApiError::BadRequest(m) | ApiError::Conflict(m) => ProviderError::Rejected(m),
            ApiError::Client(code, m) => ProviderError::Rejected(format!("Mailflare returned {code}: {m}")),
        }
    }
}

/// The text of a Mailflare error body: `{"error": "…"}`, or a validation error
/// `{"error": {"formErrors": [...], "fieldErrors": {field: [...]}}}`.
pub fn error_message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.chars().take(200).collect::<String>().trim().to_owned();
    };
    match v.get("error") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) => {
            let mut parts: Vec<String> = o.get("formErrors").and_then(Value::as_array).into_iter().flatten().filter_map(|e| e.as_str().map(str::to_owned)).collect();
            if let Some(fields) = o.get("fieldErrors").and_then(Value::as_object) {
                for (field, errors) in fields {
                    for e in errors.as_array().into_iter().flatten().filter_map(Value::as_str) {
                        parts.push(format!("{field}: {e}"));
                    }
                }
            }
            if parts.is_empty() { "the server refused the request".into() } else { parts.join("; ") }
        }
        _ => String::new(),
    }
}

/// Maps a non-success status and its body.
pub fn status_error(status: u16, body: &str) -> ApiError {
    let message = error_message(body);
    match status {
        400 => ApiError::BadRequest(message),
        401 => ApiError::Unauthorized,
        403 => ApiError::Forbidden(message),
        404 | 410 => ApiError::NotFound,
        409 => ApiError::Conflict(message),
        429 => ApiError::RateLimited(if message.is_empty() { "Mailflare asked to slow down".into() } else { message }),
        500..=599 => ApiError::Server(if message.is_empty() { format!("Mailflare server error {status}") } else { message }),
        _ => ApiError::Client(status, message),
    }
}

/// Whether `base_url` may be used: HTTPS, or plain HTTP to this computer (a development
/// server). The key would otherwise cross the network in the clear.
pub fn check_base_url(base_url: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(base_url).map_err(|_| "Enter the server's address, like https://mail.example.com".to_owned())?;
    let host = url.host_str().unwrap_or("");
    match url.scheme() {
        "https" if !host.is_empty() => Ok(url),
        "http" if matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1") => Ok(url),
        "http" => Err("Use an https:// address: the API key must not cross the network unencrypted.".into()),
        _ => Err("Enter the server's address, like https://mail.example.com".into()),
    }
}

pub struct MailflareClient {
    base_url: String,
    api_key: String,
    agent: ureq::Agent,
}

impl std::fmt::Debug for MailflareClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailflareClient").field("base_url", &self.base_url).finish_non_exhaustive()
    }
}

impl MailflareClient {
    /// `base_url` is the server root (`https://mail.example.com`), without `/api/v1`.
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, String> {
        let url = check_base_url(base_url)?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(url.scheme() == "https")
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        Ok(Self { base_url: base_url.trim_end_matches('/').to_owned(), api_key: api_key.trim().to_owned(), agent })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> String {
        let mut url = format!("{}/api/v1/{}", self.base_url, path.trim_start_matches('/'));
        if !query.is_empty() {
            let mut q = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in query {
                q.append_pair(k, v);
            }
            url.push('?');
            url.push_str(&q.finish());
        }
        url
    }

    fn transport(e: ureq::Error) -> ApiError {
        ApiError::Transport(crate::secure_error::ureq("Mailflare request", e).into())
    }

    fn finish(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, ApiError> {
        let status = response.status().as_u16();
        let bytes = response.body_mut().with_config().limit(MAX_BODY).read_to_vec().map_err(Self::transport)?;
        if (200..300).contains(&status) {
            Ok(bytes)
        } else {
            Err(status_error(status, &String::from_utf8_lossy(&bytes)))
        }
    }

    fn json(bytes: Vec<u8>) -> Result<Value, ApiError> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| ApiError::Server("Mailflare sent a reply that isn't JSON".into()))
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.api_key)
    }

    pub fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ApiError> {
        Self::json(self.get_bytes(path, query)?)
    }

    pub fn get_bytes(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<u8>, ApiError> {
        let response = self.agent.get(&self.url(path, query)).header("Authorization", &self.bearer()).header("Accept", "application/json").call().map_err(Self::transport)?;
        Self::finish(response)
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        let response = self.agent.post(&self.url(path, &[])).header("Authorization", &self.bearer()).send_json(body).map_err(Self::transport)?;
        Self::json(Self::finish(response)?)
    }

    pub fn patch(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        let response = self.agent.patch(&self.url(path, &[])).header("Authorization", &self.bearer()).send_json(body).map_err(Self::transport)?;
        Self::json(Self::finish(response)?)
    }

    pub fn delete(&self, path: &str) -> Result<Value, ApiError> {
        let response = self.agent.delete(&self.url(path, &[])).header("Authorization", &self.bearer()).call().map_err(Self::transport)?;
        Self::json(Self::finish(response)?)
    }

    /// `GET /me`: who the key belongs to and what the server can do. Fails with a readable
    /// message when the server is too old for Aturmail.
    pub fn me(&self) -> Result<ServerInfo, ProviderError> {
        let v = self.get("me", &[]).map_err(|e| match e {
            ApiError::NotFound => ProviderError::Rejected("This doesn't look like a Mailflare server: it has no /api/v1/me.".into()),
            ApiError::Unauthorized => ProviderError::Rejected("The server refused this API key. Check that it was copied whole and has the read, write and send scopes.".into()),
            other => other.into(),
        })?;
        let info = ServerInfo::from_json(&v);
        if let Some(missing) = info.missing_capabilities().first() {
            return Err(ProviderError::Rejected(format!(
                "This Mailflare server is too old for Aturmail (it lacks “{missing}”). Update your Mailflare server to API version 1.1 or later."
            )));
        }
        Ok(info)
    }

    /// `GET /mailboxes`: every mailbox the key's owner can read.
    pub fn mailboxes(&self) -> Result<Vec<RemoteMailbox>, ProviderError> {
        let v = self.get("mailboxes", &[])?;
        Ok(v.get("mailboxes").and_then(Value::as_array).into_iter().flatten().filter_map(RemoteMailbox::from_json).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerInfo {
    pub email: String,
    pub scopes: Vec<String>,
    pub api_version: Option<String>,
    pub capabilities: Vec<String>,
}

impl ServerInfo {
    pub fn from_json(v: &Value) -> Self {
        let strings = |key: &str| v.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect::<Vec<_>>();
        Self {
            email: v.get("email").and_then(Value::as_str).unwrap_or_default().to_owned(),
            scopes: strings("scopes"),
            api_version: v.get("apiVersion").and_then(Value::as_str).map(str::to_owned),
            capabilities: strings("capabilities"),
        }
    }

    pub fn missing_capabilities(&self) -> Vec<&'static str> {
        REQUIRED_CAPABILITIES.iter().copied().filter(|c| !self.capabilities.iter().any(|have| have == c)).collect()
    }

    /// Scopes the key lacks for full use (reading, changing and sending).
    pub fn missing_scopes(&self) -> Vec<&'static str> {
        ["read", "write", "send"].into_iter().filter(|s| !self.scopes.iter().any(|have| have == s)).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMailbox {
    pub id: String,
    pub address: String,
    pub display_name: Option<String>,
    pub permission: String,
    pub send_as: Vec<String>,
    pub unread: u64,
    pub total: u64,
}

impl RemoteMailbox {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_str()?.to_owned(),
            address: v.get("address")?.as_str()?.to_owned(),
            display_name: v.get("displayName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            permission: v.get("permission").and_then(Value::as_str).unwrap_or_default().to_owned(),
            send_as: v.get("sendAs").and_then(Value::as_array).into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
            unread: v.get("unread").and_then(Value::as_u64).unwrap_or(0),
            total: v.get("total").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    /// Whether Aturmail can send from this mailbox as its own address.
    pub fn can_send(&self) -> bool {
        self.send_as.iter().any(|a| a.eq_ignore_ascii_case(&self.address))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_provider_errors() {
        assert_eq!(ProviderError::from(status_error(401, r#"{"error":"Unauthorized"}"#)), ProviderError::SignInRequired);
        assert!(matches!(ProviderError::from(status_error(403, r#"{"error":"Forbidden"}"#)), ProviderError::Rejected(m) if m.contains("Forbidden")));
        assert!(matches!(ProviderError::from(status_error(429, "")), ProviderError::RateLimited(_)));
        assert!(matches!(ProviderError::from(status_error(503, "<html>")), ProviderError::Temporary(_)));
        assert_eq!(status_error(404, r#"{"error":"Message not found"}"#), ApiError::NotFound);
        assert_eq!(status_error(409, r#"{"error":"A folder with that name already exists"}"#), ApiError::Conflict("A folder with that name already exists".into()));
        assert_eq!(ProviderError::from(ApiError::Transport("x".into())), ProviderError::Offline);
    }

    #[test]
    fn validation_errors_are_flattened() {
        let body = r#"{"error":{"formErrors":["Bad"],"fieldErrors":{"to":["Required"]}}}"#;
        assert_eq!(error_message(body), "Bad; to: Required");
    }

    #[test]
    fn only_https_or_loopback_http_is_accepted() {
        assert!(check_base_url("https://mail.example.com").is_ok());
        assert!(check_base_url("http://127.0.0.1:8787").is_ok());
        assert!(check_base_url("http://mail.example.com").is_err());
        assert!(check_base_url("ftp://x").is_err());
    }

    #[test]
    fn old_servers_are_refused_by_capability() {
        let info = ServerInfo::from_json(&serde_json::json!({"email":"a@b.c","scopes":["read"],"apiVersion":"1.1","capabilities":["changes","raw","star"]}));
        assert_eq!(info.missing_capabilities(), vec!["folders", "draft-update"]);
        assert_eq!(info.missing_scopes(), vec!["write", "send"]);
    }

    #[test]
    fn debug_output_never_contains_the_key() {
        let client = MailflareClient::new("https://mail.example.com", "ep_synthetic_secret").unwrap();
        assert!(!format!("{client:?}").contains("ep_synthetic_secret"));
    }
}
