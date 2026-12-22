//! Bing text engine — port of `ddgs/engines/bing.py` (v9.16.1).
//!
//! **DISABLED to match upstream ddgs v9.16.1** (irrelevant results, since ddgs
//! v9.9.2, commit 17d51cd): upstream sets `disabled = True` and skips the
//! engine in its registry, so it is not registered in
//! [`crate::engines::registry::EngineRegistry`] and cannot be selected by
//! `auto` or by name. The code is kept 1:1 with upstream; to re-enable,
//! register `Bing` in `registry.rs` once upstream does.
//!
//! `GET https://www.bing.com/search` with `q`, `pq`, `cc` (the region's
//! language), `filters` (time limit), and `first`/`FORM` for later pages.
//! `build_payload` also sets the `_EDGE_CD`/`_EDGE_S` cookies on the engine's
//! persistent cookie store. Parsing is the generic `BaseSearchEngine` loop
//! with upstream's XPaths; `post_extract_results` drops `aclick` ads and
//! unwraps `/ck/a?...&u=a1<base64url>` redirects.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use url::Url;

use crate::diagnostics::{
    EngineOutcome, EngineReport, has_basic_relevance, resolve_href,
};
use crate::engines::SearchEngine;
use crate::engines::util::text_result;
use crate::html;
use crate::http::HttpClient;
use crate::normalize::{normalize_url, unquote_plus};
use crate::{Result, TextResult, TextSearchRequest, TimeLimit, WebSearchError};

const NAME: &str = "bing";
const SEARCH_ENDPOINT: &str = "https://www.bing.com/search";

const CAPTCHA_MARKERS: &[&str] = &[
    "verify you are human",
    "turnstile",
    "cf-challenge",
    "captcha",
    "zh-cn/challenge",
    "请完成安全验证",
];

const EMPTY_MARKERS: &[&str] = &[
    "There are no results for",
    "没有与此相关的结果",
    "找不到任何与",
    "No results found for",
];

/// Upstream `items_xpath`.
const ITEMS_XPATH: &str = "//li[contains(@class, 'b_algo')]";
/// Upstream `elements_xpath` (dict order), extended with Chinese Bing snippet selectors.
const ELEMENTS_XPATH: &[(&str, &str)] = &[
    ("title", ".//h2/a//text()"),
    ("href", ".//h2/a/@href"),
    ("body", ".//p//text()"),
];

/// Bing HTML text engine.
#[derive(Clone, Debug, Default)]
pub struct Bing;

impl Bing {
    /// Construct the engine.
    pub fn new() -> Self {
        Self
    }

    pub fn build_request_for_test(
        request: &TextSearchRequest,
        days: u64,
    ) -> Result<(Url, Vec<(String, String)>)> {
        build_request(request, days)
    }

    pub fn parse_html_with_report(
        html_text: &str,
        query: &str,
        http_status: Option<u16>,
        landing_domain: Option<String>,
        elapsed_ms: u64,
    ) -> (Vec<TextResult>, EngineReport) {
        if matches!(http_status, Some(403 | 429)) {
            return (
                Vec::new(),
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome: EngineOutcome::AccessRestricted,
                    http_status,
                    landing_domain,
                    result_count: 0,
                    elapsed_ms,
                    reason: Some("Bing returned HTTP 403/429 challenge/rate limit; stopped without bypass".into()),
                },
            );
        }

        let parsed = match parse_text(html_text).and_then(post_extract_results) {
            Ok(v) => v,
            Err(e) => {
                return (
                    Vec::new(),
                    EngineReport {
                        engine: NAME.to_owned(),
                        outcome: EngineOutcome::StructureChanged,
                        http_status,
                        landing_domain,
                        result_count: 0,
                        elapsed_ms,
                        reason: Some(format!("Bing parse error: {e}")),
                    },
                );
            }
        };

        if !parsed.is_empty() {
            let outcome = if has_basic_relevance(query, &parsed) {
                EngineOutcome::Success
            } else {
                EngineOutcome::LowRelevance
            };
            let count = parsed.len();
            return (
                parsed,
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome,
                    http_status,
                    landing_domain,
                    result_count: count,
                    elapsed_ms,
                    reason: None,
                },
            );
        }

        let lower_html = html_text.to_ascii_lowercase();
        let matched_captcha_signals = CAPTCHA_MARKERS
            .iter()
            .filter(|m| lower_html.contains(&m.to_ascii_lowercase()) || html_text.contains(*m))
            .count();
        let has_structured_challenge = landing_domain
            .as_deref()
            .is_some_and(|d| d.contains("challenge") || d.contains("captcha"))
            || lower_html.contains("<title>verify")
            || lower_html.contains("<title>just a moment")
            || (lower_html.contains("<form")
                && (lower_html.contains("cf-turnstile")
                    || lower_html.contains("g-recaptcha")
                    || lower_html.contains("h-captcha")));
        if has_structured_challenge || matched_captcha_signals >= 2 {
            return (
                Vec::new(),
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome: EngineOutcome::AccessRestricted,
                    http_status,
                    landing_domain,
                    result_count: 0,
                    elapsed_ms,
                    reason: Some("Bing returned challenge/verification page; stopped without bypass".into()),
                },
            );
        }

        if EMPTY_MARKERS.iter().any(|m| html_text.contains(m)) {
            return (
                Vec::new(),
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome: EngineOutcome::ValidEmpty,
                    http_status,
                    landing_domain,
                    result_count: 0,
                    elapsed_ms,
                    reason: Some("Bing explicitly reported no results".into()),
                },
            );
        }

        (
            Vec::new(),
            EngineReport {
                engine: NAME.to_owned(),
                outcome: EngineOutcome::StructureChanged,
                http_status,
                landing_domain,
                result_count: 0,
                elapsed_ms,
                reason: Some("Bing page had neither results nor empty-result marker".into()),
            },
        )
    }

    pub async fn search_detailed(
        &self,
        http: &HttpClient,
        request: &TextSearchRequest,
    ) -> (Vec<TextResult>, EngineReport) {
        let started = Instant::now();
        let (url, cookies) = match build_request(request, unix_days()) {
            Ok(v) => v,
            Err(e) => {
                return (
                    Vec::new(),
                    EngineReport {
                        engine: NAME.to_owned(),
                        outcome: EngineOutcome::Unavailable,
                        http_status: None,
                        landing_domain: None,
                        result_count: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        reason: Some(e.to_string()),
                    },
                );
            }
        };
        http.set_cookies("https://www.bing.com", &cookies);
        let accept_lang = bing_accept_language(request.region.as_str());
        let headers = [
            ("Accept-Language", accept_lang),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        ];
        match http.fetch_raw(url.as_str(), &headers).await {
            Ok(raw) => {
                let elapsed = started.elapsed().as_millis() as u64;
                let landing = Url::parse(&raw.url)
                    .ok()
                    .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
                if raw.status != 200 && !matches!(raw.status, 403 | 429) {
                    return (
                        Vec::new(),
                        EngineReport {
                            engine: NAME.to_owned(),
                            outcome: EngineOutcome::Unavailable,
                            http_status: Some(raw.status),
                            landing_domain: landing,
                            result_count: 0,
                            elapsed_ms: elapsed,
                            reason: Some(format!("HTTP {}", raw.status)),
                        },
                    );
                }
                let html_text = String::from_utf8_lossy(&raw.body).into_owned();
                Self::parse_html_with_report(
                    &html_text,
                    &request.query,
                    Some(raw.status),
                    landing,
                    elapsed,
                )
            }
            Err(err) => {
                let outcome = match err {
                    WebSearchError::Timeout(_) => EngineOutcome::Timeout,
                    WebSearchError::EngineBlocked(_) => EngineOutcome::AccessRestricted,
                    _ => EngineOutcome::Unavailable,
                };
                (
                    Vec::new(),
                    EngineReport {
                        engine: NAME.to_owned(),
                        outcome,
                        http_status: None,
                        landing_domain: None,
                        result_count: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        reason: Some(err.to_string()),
                    },
                )
            }
        }
    }
}

#[async_trait]
impl SearchEngine<TextSearchRequest, TextResult> for Bing {
    fn name(&self) -> &'static str {
        NAME
    }

    /// Upstream `provider = "bing"`.
    fn provider(&self) -> &'static str {
        "bing"
    }

    async fn search(
        &self,
        http: &HttpClient,
        request: &TextSearchRequest,
    ) -> Result<Vec<TextResult>> {
        let (url, cookies) = build_request(request, unix_days())?;
        http.set_cookies("https://www.bing.com", &cookies);
        let Some(body) = http.get_text(url.as_str(), &[]).await? else {
            // Upstream `BaseSearchEngine.request`: non-200 → `None` → no results.
            return Ok(Vec::new());
        };
        post_extract_results(parse_text(&body)?)
    }
}

/// `int(time() // 86400)`.
fn unix_days() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// Upstream `build_payload`: the params (dict order) and the cookies it sets
/// for `https://www.bing.com`. `region.lower().split("-")` must give exactly
/// two parts, else upstream raises `ValueError`.
fn build_request(request: &TextSearchRequest, days: u64) -> Result<(Url, Vec<(String, String)>)> {
    let lowered = request.region.as_str().to_lowercase();
    let parts: Vec<&str> = lowered.split('-').collect();
    let [country, lang] = parts.as_slice() else {
        return Err(WebSearchError::InvalidConfig(format!(
            "too many values to unpack (expected 2): region `{}`",
            request.region.as_str()
        )));
    };
    let market_upper = format!("{lang}-{}", country.to_ascii_uppercase());
    let setlang = format!("{lang}-{country}");
    let cookies = vec![
        (
            "_EDGE_CD".to_owned(),
            format!("m={lang}-{country}&u={lang}-{country}"),
        ),
        (
            "_EDGE_S".to_owned(),
            format!("mkt={lang}-{country}&ui={lang}-{country}"),
        ),
    ];
    let mut url = Url::parse(SEARCH_ENDPOINT)?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("q", &request.query);
        query.append_pair("pq", &request.query);
        // Fixed upstream bug: `cc` is the country code (cn/jp/us), NOT language (zh/ja/en).
        query.append_pair("cc", country);
        query.append_pair("setlang", &setlang);
        query.append_pair("mkt", &market_upper);
        if let Some(limit) = &request.time_limit {
            let code = match limit {
                TimeLimit::Year => format!("ez5_{}_{}", days.saturating_sub(365), days),
                TimeLimit::Day => "ez1".to_owned(),
                TimeLimit::Week => "ez2".to_owned(),
                TimeLimit::Month => "ez3".to_owned(),
                // `{"d": "1", "w": "2", "m": "3"}[timelimit]` raises KeyError.
                TimeLimit::Custom(_) => return Err(limit.key_error()),
            };
            query.append_pair("filters", &format!("ex1:\"{code}\""));
        }
        if request.page > 1 {
            query.append_pair("first", &((request.page - 1) * 10).to_string());
            let form = if request.page > 2 {
                format!("PERE{}", request.page - 2)
            } else {
                "PERE".to_owned()
            };
            query.append_pair("FORM", &form);
        }
    }
    Ok((url, cookies))
}

fn bing_accept_language(region: &str) -> &'static str {
    let lower = region.to_ascii_lowercase();
    if lower.ends_with("-zh") || lower.starts_with("cn-") || lower.starts_with("zh-") {
        "zh-CN,zh;q=0.9,en;q=0.5"
    } else if lower.ends_with("-ja") || lower.starts_with("jp-") || lower.starts_with("ja-") {
        "ja-JP,ja;q=0.9,en;q=0.5"
    } else if lower.ends_with("-ko") || lower.starts_with("kr-") || lower.starts_with("ko-") {
        "ko-KR,ko;q=0.9,en;q=0.5"
    } else {
        "en-US,en;q=0.9"
    }
}

fn safe_normalize_href(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let normalized = normalize_url(raw);
    if normalized.contains('\u{FFFD}') {
        raw.trim().replace(' ', "+")
    } else {
        normalized
    }
}

/// Upstream `BaseSearchEngine.extract_results` with Bing's XPaths, evaluated
/// by libxml2 exactly like lxml. Preserves non-UTF-8 (e.g. GBK) percent-encoded
/// hrefs without `\u{FFFD}` corruption.
fn parse_text(body: &str) -> Result<Vec<TextResult>> {
    Ok(html::extract_results(body, ITEMS_XPATH, ELEMENTS_XPATH)?
        .into_iter()
        .map(|fields| {
            let mut result = text_result(&fields);
            if result.href.contains('\u{FFFD}') {
                let raw_href = crate::engines::util::field(&fields, "href");
                result.href = safe_normalize_href(&raw_href);
            }
            result
        })
        .collect())
}

/// Post-process Bing results: strip `aclick` ads and unwrap `/ck/a?...&u=a1<b64>`
/// redirects. A decode failure on a single item falls back to keeping its raw
/// URL rather than failing the entire page, and non-UTF-8 percent-encoded URLs
/// (e.g. GBK paths) are preserved without `\u{FFFD}` corruption.
fn post_extract_results(results: Vec<TextResult>) -> Result<Vec<TextResult>> {
    let mut post = Vec::with_capacity(results.len());
    for mut result in results {
        let resolved = resolve_href("https://www.bing.com", &result.href);
        if resolved.contains("bing.com/aclick?") || result.title.trim().is_empty() {
            continue;
        }
        result.href = resolved;
        if result.href.contains("bing.com/ck/a?") {
            if let Ok(Some(unwrapped)) = unwrap_bing_url(&result.href) {
                result.href = safe_normalize_href(&unwrapped);
            }
        }
        post.push(result);
    }
    Ok(post)
}

/// Upstream `unwrap_bing_url`: the first non-blank `u` query value (`parse_qs`),
/// minus its first two characters, padded and decoded with
/// `base64.urlsafe_b64decode`, then UTF-8 decoded. `None` when there is no `u`
/// or it has at most two characters.
fn unwrap_bing_url(raw_url: &str) -> Result<Option<String>> {
    // urlparse(raw_url).query: after the first '?', before the first '#'.
    let query = raw_url
        .split_once('?')
        .map(|(_, rest)| rest.split('#').next().unwrap_or(""))
        .unwrap_or("");
    // parse_qs: split on '&', drop pairs without '=' and blank values.
    let u = query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        let value = unquote_plus(value);
        (unquote_plus(name) == "u" && !value.is_empty()).then_some(value)
    });
    let Some(u) = u else {
        return Ok(None);
    };
    let chars: Vec<char> = u.chars().collect();
    if chars.len() <= 2 {
        return Ok(None);
    }
    let b64_part: String = chars[2..].iter().collect();
    let padding = "=".repeat((4 - b64_part.chars().count() % 4) % 4);
    let decoded = urlsafe_b64decode(&format!("{b64_part}{padding}"))?;
    String::from_utf8(decoded).map(Some).map_err(|error| {
        WebSearchError::Internal(format!("'utf-8' codec can't decode bytes: {error}"))
    })
}

/// Python `base64.urlsafe_b64decode` = `binascii.a2b_base64` in non-strict
/// mode after mapping `-_` to `+/`: invalid characters are skipped, decoding
/// stops once padding completes a quad, and a dangling quad raises.
fn urlsafe_b64decode(input: &str) -> Result<Vec<u8>> {
    if !input.is_ascii() {
        return Err(WebSearchError::Internal(
            "string argument should contain only ASCII characters".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut quad_pos = 0u8;
    let mut left = 0u8;
    let mut pads = 0u8;
    let mut data_chars = 0usize;
    for byte in input.bytes() {
        if byte == b'=' {
            pads += 1;
            if quad_pos >= 2 && quad_pos + pads >= 4 {
                return Ok(out);
            }
            continue;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => continue,
        };
        pads = 0;
        data_chars += 1;
        match quad_pos {
            0 => {
                quad_pos = 1;
                left = value;
            }
            1 => {
                quad_pos = 2;
                out.push((left << 2) | (value >> 4));
                left = value & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((left << 4) | (value >> 2));
                left = value & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((left << 6) | value);
                left = 0;
            }
        }
    }
    match quad_pos {
        0 => Ok(out),
        1 => Err(WebSearchError::Internal(format!(
            "Invalid base64-encoded string: number of data characters ({data_chars}) cannot be 1 more than a multiple of 4"
        ))),
        _ => Err(WebSearchError::Internal("Incorrect padding".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_upstream_output() {
        // Expected output was produced by ddgs 9.16.1's own Bing
        // `extract_results` + `post_extract_results` on the same fixture.
        let expected: Vec<TextResult> =
            serde_json::from_str(include_str!("../../../fixtures/bing_text_expected.json"))
                .expect("expected json");
        let results = post_extract_results(
            parse_text(include_str!("../../../fixtures/bing_text_page.html")).unwrap(),
        )
        .unwrap();
        assert_eq!(results, expected);
    }

    #[test]
    fn request_params_distinguish_country_language_and_market() {
        // CN-zh regression: cc=cn (country), setlang=zh-cn, mkt=zh-CN
        let cn = TextSearchRequest::new("FGO 山南敬助 技能")
            .region("CN-zh".parse().unwrap());
        let (url, cookies) = build_request(&cn, 20_000).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("cc").map(String::as_str), Some("cn"));
        assert_eq!(pairs.get("setlang").map(String::as_str), Some("zh-cn"));
        assert_eq!(pairs.get("mkt").map(String::as_str), Some("zh-CN"));
        assert_eq!(cookies[0], ("_EDGE_CD".to_owned(), "m=zh-cn&u=zh-cn".to_owned()));
        assert_eq!(cookies[1], ("_EDGE_S".to_owned(), "mkt=zh-cn&ui=zh-cn".to_owned()));

        // JP-ja regression: cc=jp, setlang=ja-jp, mkt=ja-JP
        let jp = TextSearchRequest::new("FGO 奏章")
            .region("JP-ja".parse().unwrap());
        let (url, _) = build_request(&jp, 20_000).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("cc").map(String::as_str), Some("jp"));
        assert_eq!(pairs.get("setlang").map(String::as_str), Some("ja-jp"));
        assert_eq!(pairs.get("mkt").map(String::as_str), Some("ja-JP"));

        // US-en regression: cc=us, setlang=en-us, mkt=en-US
        let us = TextSearchRequest::new("FGO NA event")
            .region("US-en".parse().unwrap())
            .time_limit(Some(TimeLimit::Week))
            .page(2);
        let (url, _) = build_request(&us, 1).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("cc").map(String::as_str), Some("us"));
        assert_eq!(pairs.get("setlang").map(String::as_str), Some("en-us"));
        assert_eq!(pairs.get("mkt").map(String::as_str), Some("en-US"));
        assert_eq!(pairs.get("first").map(String::as_str), Some("10"));
        assert_eq!(pairs.get("FORM").map(String::as_str), Some("PERE"));

        assert!(
            build_request(
                &TextSearchRequest::new("q").region("wt".parse().unwrap()),
                1
            )
            .is_err()
        );
    }

    #[test]
    fn unwrap_bing_url_like_python() {
        // base64url("https://example.com/a") = aHR0cHM6Ly9leGFtcGxlLmNvbS9h
        assert_eq!(
            unwrap_bing_url(
                "https://www.bing.com/ck/a?!&&p=x&u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9h&ntb=1"
            )
            .unwrap()
            .as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            unwrap_bing_url("https://www.bing.com/ck/a?p=x").unwrap(),
            None
        );
        assert_eq!(
            unwrap_bing_url("https://www.bing.com/ck/a?u=a1").unwrap(),
            None
        );
        // One data character more than a multiple of 4 raises.
        assert!(unwrap_bing_url("https://www.bing.com/ck/a?u=a1aHR0c").is_err());
    }

    #[test]
    fn b64decode_skips_invalid_and_stops_at_padding() {
        // Python: base64.urlsafe_b64decode("aG*k=") == b"hi" (invalid chars skipped).
        assert_eq!(urlsafe_b64decode("aG*k=").unwrap(), b"hi");
        assert!(
            urlsafe_b64decode("aGk")
                .unwrap_err()
                .to_string()
                .contains("Incorrect padding")
        );
        assert_eq!(urlsafe_b64decode("aGk=").unwrap(), b"hi");
        assert_eq!(urlsafe_b64decode("a!G!k=").unwrap(), b"hi");
        assert_eq!(urlsafe_b64decode("aGk=garbage").unwrap(), b"hi");
    }

    #[test]
    fn bing_results_with_turnstile_css_token_not_false_positive_captcha() {
        let html = r#"<html><body>
            <script>var allowlist = ["focus-container", "cf-turnstile-wrapper", "rd_tb_cnt"];</script>
            <ol id="b_results">
              <li class="b_algo">
                <h2><a href="https://fgo.wiki/w/%E9%98%BF%E5%B0%94%E6%89%98%E8%8E%89%E9%9B%85">阿尔托莉雅·潘德拉贡 - Mooncell FGO Wiki</a></h2>
                <p>FGO 阿尔托莉雅技能与宝具详情攻略。</p>
              </li>
            </ol>
        </body></html>"#;
        let (results, report) = Bing::parse_html_with_report(
            html,
            "FGO 阿尔托莉雅 技能",
            Some(200),
            Some("cn.bing.com".to_owned()),
            120,
        );
        assert_eq!(report.outcome, EngineOutcome::Success);
        assert_eq!(results.len(), 1);
        assert!(results[0].title.contains("阿尔托莉雅"));

        let challenge_html = r#"<html><body><div class="cf-turnstile-wrapper">Verify you are human</div></body></html>"#;
        let (empty_res, challenge_rep) = Bing::parse_html_with_report(
            challenge_html,
            "FGO 阿尔托莉雅 技能",
            Some(200),
            Some("cn.bing.com".to_owned()),
            90,
        );
        assert!(empty_res.is_empty());
        assert_eq!(challenge_rep.outcome, EngineOutcome::AccessRestricted);

        // Single stray "captcha" string without structured challenge or >=2 indicators must NOT trip cooldown
        let stray_html = r#"<html><body><script>var cfg = { captchaEndpoint: "/none" };</script><div>empty</div></body></html>"#;
        let (_, stray_rep) = Bing::parse_html_with_report(
            stray_html,
            "FGO 阿尔托莉雅 技能",
            Some(200),
            Some("cn.bing.com".to_owned()),
            80,
        );
        assert_eq!(stray_rep.outcome, EngineOutcome::StructureChanged);
    }

    #[test]
    fn bing_preserves_gbk_urls_and_survives_single_malformed_redirect() {
        let html = r#"<html><body>
            <ol id="b_results">
              <li class="b_algo">
                <h2><a href="https://fgo.wiki/w/%D0%C2%C8%CB%C8%EB%C3%C5">FGO 新人入门攻略</a></h2>
                <p>山南敬助与新人入门指南</p>
              </li>
              <li class="b_algo">
                <h2><a href="https://www.bing.com/ck/a?u=a1aHR0c">FGO 山南敬助技能测评</a></h2>
                <p>畸形跳转链接不应导致整页失败</p>
              </li>
            </ol>
        </body></html>"#;
        let (results, report) = Bing::parse_html_with_report(
            html,
            "FGO 山南敬助 技能",
            Some(200),
            Some("cn.bing.com".to_owned()),
            50,
        );
        assert_eq!(report.outcome, EngineOutcome::Success);
        assert_eq!(results.len(), 2);
        assert!(
            !results[0].href.contains('\u{FFFD}'),
            "GBK percent-encoded URL must not corrupt into U+FFFD: {}",
            results[0].href
        );
        assert_eq!(results[0].href, "https://fgo.wiki/w/%D0%C2%C8%CB%C8%EB%C3%C5");
        assert_eq!(results[1].href, "https://www.bing.com/ck/a?u=a1aHR0c");
    }

    /// Verifies the XPaths on Bing's live markup.
    #[tokio::test]
    #[ignore = "hits live Bing"]
    async fn live_bing_returns_results() {
        let http = HttpClient::new(&crate::http::HttpConfig::default()).expect("client");
        let results = Bing::new()
            .search(&http, &TextSearchRequest::new("rust programming language"))
            .await
            .expect("search");
        assert!(!results.is_empty(), "bing returned no results");
    }
}
