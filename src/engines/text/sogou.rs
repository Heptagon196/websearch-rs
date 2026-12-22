//! Sogou text search engine.
//!
//! Structure and ad-filtering heuristics informed by Open-WebSearch
//! (`src/engines/sogou/sogou.ts`, Apache-2.0 / MIT attribution preserved),
//! implemented natively in Rust with zero Node.js runtime dependency.

use std::time::Instant;

use async_trait::async_trait;
use url::Url;

use crate::diagnostics::{
    EngineOutcome, EngineReport, has_basic_relevance, resolve_href,
};
use crate::engines::SearchEngine;
use crate::html;
use crate::http::HttpClient;
use crate::normalize::{collapse_whitespace, normalize_text, normalize_url};
use crate::{Result, TextResult, TextSearchRequest};

const NAME: &str = "sogou";
const BASE_ORIGIN: &str = "https://www.sogou.com";
const SEARCH_ENDPOINT: &str = "https://www.sogou.com/web";

const CAPTCHA_MARKERS: &[&str] = &[
    "antispider",
    "您的访问过于频繁",
    "请输入验证码",
    "搜狗验证",
    "seccode",
];

const EMPTY_MARKERS: &[&str] = &[
    "没有找到与",
    "未找到相关网页",
    "抱歉，没有找到",
    "找不到和您的查询",
];

const AD_HOSTS: &[&str] = &["e.sogou.com"];

const AD_PATH_PATTERNS: &[&str] = &[
    "sogou.com/bill_cpc",
    "sogou.com/cpc",
];

#[derive(Clone, Debug, Default)]
pub struct Sogou;

impl Sogou {
    pub fn new() -> Self {
        Self
    }

    pub fn build_url(request: &TextSearchRequest) -> Result<Url> {
        let mut url = Url::parse(SEARCH_ENDPOINT)?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("query", &request.query);
            q.append_pair("ie", "utf8");
            if request.page > 1 {
                q.append_pair("page", &request.page.to_string());
            }
        }
        Ok(url)
    }

    pub fn parse_html_with_report(
        html_text: &str,
        query: &str,
        http_status: Option<u16>,
        landing_domain: Option<String>,
        elapsed_ms: u64,
    ) -> (Vec<TextResult>, EngineReport) {
        if matches!(http_status, Some(403 | 429))
            || landing_domain
                .as_deref()
                .is_some_and(|d| d.contains("antispider"))
        {
            return (
                Vec::new(),
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome: EngineOutcome::AccessRestricted,
                    http_status,
                    landing_domain,
                    result_count: 0,
                    elapsed_ms,
                    reason: Some("Sogou returned antispider/captcha page; stopped without bypass".into()),
                },
            );
        }

        let parsed = match parse_sogou_items(html_text) {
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
                        reason: Some(format!("HTML parse error: {e}")),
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

        if CAPTCHA_MARKERS.iter().any(|m| html_text.contains(m)) {
            return (
                Vec::new(),
                EngineReport {
                    engine: NAME.to_owned(),
                    outcome: EngineOutcome::AccessRestricted,
                    http_status,
                    landing_domain,
                    result_count: 0,
                    elapsed_ms,
                    reason: Some("Sogou returned antispider/captcha page; stopped without bypass".into()),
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
                    reason: Some("Sogou explicitly reported no results".into()),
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
                reason: Some("Sogou page had neither results nor empty-result marker".into()),
            },
        )
    }

    pub async fn search_detailed(
        &self,
        http: &HttpClient,
        request: &TextSearchRequest,
    ) -> (Vec<TextResult>, EngineReport) {
        let started = Instant::now();
        let url = match Self::build_url(request) {
            Ok(u) => u,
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

        let headers = [
            ("Accept-Language", "zh-CN,zh;q=0.9"),
            ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
            ("Referer", "https://www.sogou.com/"),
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
                let html_text = decode_sogou_bytes(&raw.body, raw.header("content-type"));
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
                    crate::WebSearchError::Timeout(_) => EngineOutcome::Timeout,
                    crate::WebSearchError::EngineBlocked(_) => EngineOutcome::AccessRestricted,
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
impl SearchEngine<TextSearchRequest, TextResult> for Sogou {
    fn name(&self) -> &'static str {
        NAME
    }

    fn provider(&self) -> &'static str {
        "sogou"
    }

    async fn search(
        &self,
        http: &HttpClient,
        request: &TextSearchRequest,
    ) -> Result<Vec<TextResult>> {
        let (results, report) = self.search_detailed(http, request).await;
        if report.outcome == EngineOutcome::AccessRestricted {
            return Err(crate::WebSearchError::EngineBlocked(
                report.reason.unwrap_or_else(|| "sogou access restricted".into()),
            ));
        }
        Ok(results)
    }
}

fn decode_sogou_bytes(bytes: &[u8], content_type: Option<&str>) -> String {
    #[cfg(all(feature = "portable", not(feature = "wreq-client")))]
    {
        crate::http::decode_bytes_with_charset(bytes, content_type)
    }
    #[cfg(feature = "wreq-client")]
    {
        if let Some(ct) = content_type {
            if ct.to_ascii_lowercase().contains("gb") {
                let (decoded, _, _) = encoding_rs::GB18030.decode(bytes);
                return decoded.into_owned();
            }
        }
        String::from_utf8(bytes.to_vec()).unwrap_or_else(|_| {
            let (decoded, _, _) = encoding_rs::GB18030.decode(bytes);
            decoded.into_owned()
        })
    }
}

fn is_ad_item(class_attr: &str, data_ad: &str, href: &str, badge: &str) -> bool {
    let lower_class = class_attr.to_ascii_lowercase();
    if !data_ad.is_empty()
        || lower_class.contains("sponsored")
        || lower_class.contains("ad-box")
        || lower_class.contains("biz_")
    {
        return true;
    }
    let lower_href = href.to_ascii_lowercase();
    if AD_PATH_PATTERNS.iter().any(|p| lower_href.contains(p)) {
        return true;
    }
    if let Ok(parsed) = Url::parse(href.trim()) {
        if let Some(host) = parsed.host_str() {
            let h = host.to_ascii_lowercase();
            if AD_HOSTS
                .iter()
                .any(|ad| h == *ad || h.ends_with(&format!(".{ad}")))
            {
                return true;
            }
        }
    }
    badge.contains("广告") || badge.contains("商业推广")
}

fn parse_sogou_items(html_text: &str) -> Result<Vec<TextResult>> {
    let doc = html::Document::fromstring(html_text)?;
    let root = doc.root();
    let containers = root.xpath_nodes(
        "//div[contains(@class, 'vrwrap')] | //div[contains(@class, 'rb')]",
    )?;
    let mut results = Vec::new();
    for item in containers {
        let class_attr = item.xpath_joined("./@class").unwrap_or_default();
        let data_ad = item.xpath_joined("./@data-ad").unwrap_or_default();
        let badge = item
            .xpath_joined(".//span[contains(@class, 'ad-tag')]//text() | .//span[contains(@class, 'biz-tag')]//text()")
            .unwrap_or_default();

        let title = normalize_text(
            &item
                .xpath_joined(".//h3//a//text() | .//a[contains(@class, 'vr-title')]//text()")
                .unwrap_or_default(),
        );
        let raw_href = item
            .xpath_joined(".//h3//a/@href | .//a[contains(@class, 'vr-title')]/@href")
            .unwrap_or_default();
        let data_url = item
            .xpath_joined(".//h3//a/@data-url | ./@data-url")
            .unwrap_or_default();

        let chosen_href = if data_url.starts_with("http://") || data_url.starts_with("https://") {
            data_url
        } else {
            resolve_href(BASE_ORIGIN, &raw_href)
        };

        if title.is_empty() || chosen_href.is_empty() {
            continue;
        }
        if is_ad_item(&class_attr, &data_ad, &chosen_href, &badge) {
            continue;
        }

        let body_raw = [
            ".//div[contains(@class, 'str_info')]//text()",
            ".//p[contains(@class, 'star-wiki')]//text()",
            ".//div[contains(@class, 'space-txt')]//text()",
            ".//div[contains(@class, 'ft')]//text()",
            ".//p//text()",
        ]
        .iter()
        .find_map(|xp| {
            let s = item.xpath_joined(xp).unwrap_or_default();
            let clean = collapse_whitespace(&s);
            (!clean.is_empty()).then_some(clean)
        })
        .unwrap_or_default();

        results.push(TextResult {
            title,
            href: normalize_url(&chosen_href),
            body: normalize_text(&body_raw),
        });
    }
    Ok(results)
}
