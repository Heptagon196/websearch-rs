//! Pure-Rust portable HTTP client backed by `reqwest` (`default-tls` on desktop,
//! `rustls-tls` on Android/iOS). Used when the `portable` feature is enabled without
//! `wreq-client`, avoiding BoringSSL/NASM cross-compilation dependencies.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use encoding_rs::Encoding;
use reqwest::cookie::Jar;
use reqwest::redirect::Policy;
use reqwest::{Client, Method};
use url::Url;

use crate::{Result, WebSearchError};

/// The proxy URL that the `"tb"` alias expands to (Tor Browser's SOCKS port).
pub const TOR_BROWSER_PROXY: &str = "socks5h://127.0.0.1:9150";

/// Environment variable read when no proxy is given (upstream `DDGS_PROXY`).
pub const PROXY_ENV_VAR: &str = "DDGS_PROXY";

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub fn resolve_proxy(proxy: Option<&str>) -> Option<String> {
    let explicit = proxy.map(|value| {
        if value == "tb" {
            TOR_BROWSER_PROXY.to_owned()
        } else {
            value.to_owned()
        }
    });
    explicit
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var(PROXY_ENV_VAR).ok())
        .filter(|value| !value.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Verify {
    #[default]
    Enabled,
    Disabled,
    CaFile(PathBuf),
}

#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub timeout: Option<Duration>,
    pub proxy: Option<String>,
    pub verify: Verify,
    pub max_retries: usize,
    pub retry_delay: Duration,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Some(Duration::from_secs(5)),
            proxy: None,
            verify: Verify::Enabled,
            max_retries: 0,
            retry_delay: Duration::from_millis(500),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub url: String,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn landing_domain(&self) -> Option<String> {
        Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
    }

    pub fn decode_text(&self) -> String {
        decode_bytes_with_charset(&self.body, self.header("content-type"))
    }
}

/// Decode raw HTML/text bytes respecting HTTP `Content-Type` charset, HTML `<meta charset>`,
/// and UTF-8 / GB18030 fallback so Chinese search & wiki pages never garble.
pub fn decode_bytes_with_charset(bytes: &[u8], content_type: Option<&str>) -> String {
    if let Some(ct) = content_type {
        if let Some(charset) = extract_charset_param(ct) {
            if let Some(enc) = Encoding::for_label(charset.as_bytes()) {
                let (decoded, _, _) = enc.decode(bytes);
                return decoded.into_owned();
            }
        }
    }

    // Sniff <meta charset="..."> or <meta http-equiv="Content-Type" content="...charset=..."> in first 4 KB
    let head_len = bytes.len().min(4096);
    let head_lossy = String::from_utf8_lossy(&bytes[..head_len]);
    if let Some(charset) = sniff_meta_charset(&head_lossy) {
        if let Some(enc) = Encoding::for_label(charset.as_bytes()) {
            let (decoded, _, _) = enc.decode(bytes);
            return decoded.into_owned();
        }
    }

    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }

    // Fallback to GB18030 for legacy Chinese pages without charset declaration
    let (decoded, _, _) = encoding_rs::GB18030.decode(bytes);
    decoded.into_owned()
}

fn extract_charset_param(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let idx = lower.find("charset=")?;
    let rest = &value[idx + "charset=".len()..];
    let token = rest
        .trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
        .split(|c: char| c == ';' || c == '"' || c == '\'' || c.is_whitespace() || c == '>')
        .next()?
        .trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

fn sniff_meta_charset(head: &str) -> Option<String> {
    let lower = head.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let end = match lower[start..].find('>') {
            Some(e) => start + e + 1,
            None => break,
        };
        let tag = &head[start..end];
        if let Some(cs) = extract_charset_param(tag) {
            return Some(cs);
        }
        pos = end;
    }
    None
}

#[derive(Clone)]
pub struct HttpClient {
    inner: Client,
    cookies: Arc<Jar>,
    max_retries: usize,
    retry_delay: Duration,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("max_retries", &self.max_retries)
            .field("retry_delay", &self.retry_delay)
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    pub fn new(config: &HttpConfig) -> Result<Self> {
        let cookies = Arc::new(Jar::default());
        let mut builder = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .cookie_provider(cookies.clone())
            .redirect(Policy::limited(20));

        if let Some(timeout) = config.timeout {
            builder = builder.timeout(timeout);
        }

        match &config.verify {
            Verify::Enabled => {}
            Verify::Disabled => {
                builder = builder.danger_accept_invalid_certs(true);
            }
            Verify::CaFile(path) => {
                let pem = std::fs::read(path)?;
                let cert = reqwest::Certificate::from_pem(&pem)
                    .map_err(WebSearchError::from_reqwest)?;
                builder = builder.add_root_certificate(cert);
            }
        }

        if let Some(proxy) = &config.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(WebSearchError::from_reqwest)?);
        }

        let inner = builder.build().map_err(WebSearchError::from_reqwest)?;

        Ok(Self {
            inner,
            cookies,
            max_retries: config.max_retries,
            retry_delay: config.retry_delay,
        })
    }

    pub fn set_cookies(&self, url: &str, cookies: &[(String, String)]) {
        if let Ok(parsed) = Url::parse(url) {
            for (name, value) in cookies {
                self.cookies.add_cookie_str(&format!("{name}={value}"), &parsed);
            }
        }
    }

    pub async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse> {
        self.send(Method::GET, url, headers, None).await
    }

    pub async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse> {
        self.send(Method::POST, url, headers, Some(form)).await
    }

    pub async fn fetch_raw(&self, url: &str, headers: &[(&str, &str)]) -> Result<RawResponse> {
        let mut builder = self.inner.request(Method::GET, url);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let response = builder.send().await.map_err(WebSearchError::from_reqwest)?;
        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let response_headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = response
            .bytes()
            .await
            .map_err(WebSearchError::from_reqwest)?
            .to_vec();
        Ok(RawResponse {
            status,
            headers: response_headers,
            url: final_url,
            body,
        })
    }

    pub async fn get_text(&self, url: &str, headers: &[(&str, &str)]) -> Result<Option<String>> {
        Ok(only_200(self.get(url, headers).await?))
    }

    pub async fn post_form_text(
        &self,
        url: &str,
        form: &[(String, String)],
        headers: &[(&str, &str)],
    ) -> Result<Option<String>> {
        Ok(only_200(self.post_form(url, form, headers).await?))
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        form: Option<&[(String, String)]>,
    ) -> Result<HttpResponse> {
        let mut attempt = 0;
        loop {
            let mut builder = self.inner.request(method.clone(), url);
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            if let Some(form) = form {
                builder = builder.form(form);
            }

            let result = match builder.send().await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_owned());
                    match response.bytes().await {
                        Ok(bytes) => {
                            let text =
                                decode_bytes_with_charset(&bytes, content_type.as_deref());
                            Ok(HttpResponse { status, text })
                        }
                        Err(error) => Err(WebSearchError::from_reqwest(error)),
                    }
                }
                Err(error) => Err(WebSearchError::from_reqwest(error)),
            };

            let retry = attempt < self.max_retries
                && match &result {
                    Ok(response) => is_retryable_status(response.status),
                    Err(error) => is_retryable(error),
                };
            if !retry {
                return result;
            }
            let backoff = self.retry_delay * (attempt as u32 + 1);
            tokio::time::sleep(backoff).await;
            attempt += 1;
        }
    }
}

fn only_200(response: HttpResponse) -> Option<String> {
    (response.status == 200).then_some(response.text)
}

fn is_retryable_status(status: u16) -> bool {
    status == 429 || status >= 500
}

fn is_retryable(error: &WebSearchError) -> bool {
    match error {
        WebSearchError::Timeout(_) => true,
        WebSearchError::Http(message) => {
            let lower = message.to_lowercase();
            lower.contains("connect") || lower.contains("connection")
        }
        _ => false,
    }
}
