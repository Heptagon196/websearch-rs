//! Baidu text search engine.
//!
//! Structure and ad-filtering heuristics informed by Open-WebSearch
//! (`src/engines/baidu/baidu.ts`, Apache-2.0 / MIT attribution preserved),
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

const NAME: &str = "baidu";
const BASE_ORIGIN: &str = "https://www.baidu.com";
const SEARCH_ENDPOINT: &str = "https://www.baidu.com/s";

const CAPTCHA_MARKERS: &[&str] = &[
    "wappass.baidu.com",
    "verify.baidu.com",
    "bioc-static.cdn.bcebos.com",
    "ds_svcp.html",
    "百度安全验证",
    "安全验证",
    "网络不给力，请稍后重试",
    "请输入验证码",
];

const EMPTY_MARKERS: &[&str] = &[
    "很抱歉，没有找到与",
    "没有找到该URL",
    "抱歉没有找到与",
    "没有找到相关结果",
];

const AD_HOSTS: &[&str] = &[
    "e.baidu.com",
    "pos.baidu.com",
    "fengchao.baidu.com",
];

const AD_PATH_PATTERNS: &[&str] = &[
    "baidu.com/baidu.php",
];

#[derive(Clone, Debug, Default)]
pub struct Baidu;

impl Baidu {
    pub fn new() -> Self {
        Self
    }

    pub fn build_url(request: &TextSearchRequest) -> Result<Url> {
        let mut url = Url::parse(SEARCH_ENDPOINT)?;
        let pn = request.page.saturating_sub(1) * 10;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("wd", &request.query);
            q.append_pair("rn", "10");
            q.append_pair("ie", "utf-8");
            q.append_pair("tn", "88093251_62_hao_pg");
            if pn > 0 {
                q.append_pair("pn", &pn.to_string());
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
            || landing_domain.as_deref().is_some_and(|d| {
                d.contains("wappass.baidu.com")
                    || d.contains("verify.baidu.com")
                    || d.contains("bioc-static.cdn.bcebos.com")
            })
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
                    reason: Some("Baidu returned verification/captcha page; stopped without bypass".into()),
                },
            );
        }

        let parsed = match parse_baidu_items(html_text) {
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
                    reason: Some("Baidu returned verification/captcha page; stopped without bypass".into()),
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
                    reason: Some("Baidu explicitly reported no results".into()),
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
                reason: Some("Baidu page had neither results nor empty-result marker".into()),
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
            ("Referer", "https://www.baidu.com/"),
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
                let html_text = decode_baidu_bytes(&raw.body, raw.header("content-type"));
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
impl SearchEngine<TextSearchRequest, TextResult> for Baidu {
    fn name(&self) -> &'static str {
        NAME
    }

    fn provider(&self) -> &'static str {
        "baidu"
    }

    async fn search(
        &self,
        http: &HttpClient,
        request: &TextSearchRequest,
    ) -> Result<Vec<TextResult>> {
        let (results, report) = self.search_detailed(http, request).await;
        if report.outcome == EngineOutcome::AccessRestricted {
            return Err(crate::WebSearchError::EngineBlocked(
                report.reason.unwrap_or_else(|| "baidu access restricted".into()),
            ));
        }
        Ok(results)
    }
}

fn decode_baidu_bytes(bytes: &[u8], content_type: Option<&str>) -> String {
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

fn is_ad_container(class_attr: &str, has_placeid: bool, href: &str, badge_text: &str) -> bool {
    let lower_class = class_attr.to_ascii_lowercase();
    if has_placeid
        || lower_class.contains("ec_wise_ad")
        || lower_class.contains("ec_tuiguang")
        || lower_class.contains("ec_result")
        || lower_class.contains("cm-result")
        || lower_class.contains("ad-block")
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
    badge_text.contains("广告") || badge_text.contains("商业推广")
}

fn is_lightapp_video_noise(href: &str) -> bool {
    Url::parse(href.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|host| host == "lightapp.baidu.com" || host.ends_with(".lightapp.baidu.com"))
}

fn parse_baidu_items(html_text: &str) -> Result<Vec<TextResult>> {
    let doc = html::Document::fromstring(html_text)?;
    let root = doc.root();
    let containers = root.xpath_nodes(
        "//div[contains(@class, 'c-container') or contains(@class, 'result-op')]",
    )?;
    let mut seen_hrefs = std::collections::HashSet::<String>::new();
    let mut organic = Vec::new();
    let mut lightapp_fallback = Vec::new();
    for item in containers {
        let class_attr = item.xpath_joined("./@class").unwrap_or_default();
        let has_placeid = !item.xpath_joined("./@data-placeid").unwrap_or_default().is_empty();
        let badge = item
            .xpath_joined(".//span[contains(@class, 'ec-tuiguang')]//text() | .//a[contains(@class, 'm')]//text()")
            .unwrap_or_default();

        let title = normalize_text(&item.xpath_joined(".//h3//a//text()").unwrap_or_default());
        let raw_href = item
            .xpath_strings(".//h3//a/@href")
            .ok()
            .and_then(|list| list.into_iter().find(|s| !s.trim().is_empty()))
            .unwrap_or_default();
        let mu_attr = item
            .xpath_strings("./@mu")
            .ok()
            .and_then(|list| list.into_iter().find(|s| !s.trim().is_empty()))
            .unwrap_or_default();

        let chosen_href = if mu_attr.starts_with("http://") || mu_attr.starts_with("https://") {
            mu_attr
        } else {
            resolve_href(BASE_ORIGIN, &raw_href)
        };

        if title.is_empty() || chosen_href.is_empty() {
            continue;
        }
        if is_ad_container(&class_attr, has_placeid, &chosen_href, &badge) {
            continue;
        }

        let normalized_href = normalize_url(&chosen_href);
        let safe_href = if normalized_href.contains('\u{FFFD}') {
            chosen_href.trim().replace(' ', "+")
        } else {
            normalized_href
        };

        if !seen_hrefs.insert(safe_href.clone()) {
            continue;
        }

        let body_raw = [
            ".//span[contains(@class, 'content-right')]//text()",
            ".//span[contains(@class, 'summary-text')]//text()",
            ".//div[contains(@class, 'summary-text')]//text()",
            ".//span[contains(@class, 'cu-line-clamp')]//text()",
            ".//div[contains(@class, 'cu-line-clamp')]//text()",
            ".//div[contains(@class, 'c-abstract')]//text()",
            ".//div[contains(@class, 'c-span-last')]//text()",
            ".//span[contains(@class, 'c-font-normal') and contains(@class, 'c-color-text')]//text()",
            ".//div[contains(@class, 'cos-row')]//text()",
            ".//p//text()",
        ]
        .iter()
        .find_map(|xp| {
            let s = item.xpath_joined(xp).unwrap_or_default();
            let clean = collapse_whitespace(&s);
            (!clean.is_empty() && clean != title).then_some(clean)
        })
        .unwrap_or_default();

        let entry = TextResult {
            title,
            href: safe_href,
            body: normalize_text(&body_raw),
        };
        if is_lightapp_video_noise(&entry.href) {
            lightapp_fallback.push(entry);
        } else {
            organic.push(entry);
        }
    }

    if organic.len() >= 3 {
        Ok(organic)
    } else {
        organic.extend(lightapp_fallback);
        Ok(organic)
    }
}
