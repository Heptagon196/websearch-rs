//! Structured per-engine search diagnostics and cross-engine URL deduplication.
//!
//! Each engine explicitly distinguishes success, valid empty results, low relevance,
//! page structure changes, access restriction (captcha/verification), timeout, and
//! transport/server unavailability so a fetch or parse failure is never misreported
//! as "no information available".

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::TextResult;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineOutcome {
    Success,
    ValidEmpty,
    LowRelevance,
    StructureChanged,
    AccessRestricted,
    Timeout,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineReport {
    pub engine: String,
    pub outcome: EngineOutcome,
    pub http_status: Option<u16>,
    pub landing_domain: Option<String>,
    pub result_count: usize,
    pub elapsed_ms: u64,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineRank {
    pub engine: String,
    pub rank: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergedSearchHit {
    pub title: String,
    pub href: String,
    pub canonical_url: String,
    pub body: String,
    pub primary_engine: String,
    pub engine_ranks: Vec<EngineRank>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiEngineSearchReport {
    pub query: String,
    pub region: String,
    pub queried_at: String,
    pub hits: Vec<MergedSearchHit>,
    pub engine_reports: Vec<EngineReport>,
}

const TRACKING_PARAMS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "spm",
    "fbclid",
    "gclid",
    "msclkid",
    "share_source",
    "vd_source",
];

/// Normalize a URL for cross-engine deduplication: lowercase scheme/host,
/// strip common tracking query parameters, remove fragment, and trim trailing slash.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    parsed.set_fragment(None);
    let kept_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            !TRACKING_PARAMS.iter().any(|t| *t == lower)
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in kept_pairs {
            qp.append_pair(&k, &v);
        }
    }
    let mut s = parsed.to_string();
    if s.ends_with('/') && parsed.path().len() > 1 {
        s.pop();
    }
    s
}

/// Merge per-engine ranked results by canonical URL while preserving every engine's
/// original 1-based rank.
pub fn merge_engine_results(per_engine: &[(&str, &[TextResult])]) -> Vec<MergedSearchHit> {
    let mut index_by_url: HashMap<String, usize> = HashMap::new();
    let mut hits: Vec<MergedSearchHit> = Vec::new();

    for (engine_name, results) in per_engine {
        for (idx, item) in results.iter().enumerate() {
            let rank = idx + 1;
            let canonical = canonicalize_url(&item.href);
            if let Some(&existing_idx) = index_by_url.get(&canonical) {
                let hit = &mut hits[existing_idx];
                if !hit
                    .engine_ranks
                    .iter()
                    .any(|r| r.engine == *engine_name && r.rank == rank)
                {
                    hit.engine_ranks.push(EngineRank {
                        engine: (*engine_name).to_owned(),
                        rank,
                    });
                }
                if hit.body.len() < item.body.len() {
                    hit.body = item.body.clone();
                }
            } else {
                index_by_url.insert(canonical.clone(), hits.len());
                hits.push(MergedSearchHit {
                    title: item.title.clone(),
                    href: item.href.clone(),
                    canonical_url: canonical,
                    body: item.body.clone(),
                    primary_engine: (*engine_name).to_owned(),
                    engine_ranks: vec![EngineRank {
                        engine: (*engine_name).to_owned(),
                        rank,
                    }],
                });
            }
        }
    }

    hits
}

const GENERIC_QUERY_TOKENS: &[&str] = &[
    "fgo",
    "攻略",
    "wiki",
    "mooncell",
    "国服",
    "日服",
    "活动",
    "指南",
    "教程",
    "大全",
];

fn host_matches_site(href: &str, required_site: &str) -> bool {
    let target = required_site.trim().trim_start_matches('.').to_ascii_lowercase();
    if target.is_empty() {
        return true;
    }
    if let Ok(parsed) = Url::parse(href.trim()) {
        if let Some(host) = parsed.host_str() {
            let h = host.to_ascii_lowercase();
            return h == target || h.ends_with(&format!(".{target}"));
        }
    }
    href.to_ascii_lowercase().contains(&target)
}

/// Check whether extracted hits have basic lexical relevance against the query tokens.
///
/// - When `site:<domain>` is present in `query`, at least one of the top 5 hits must match that host.
/// - For single-token queries, that token must appear in the top 5 hits.
/// - For multi-token queries (`>= 2` tokens), at least 2 distinct query tokens must appear in the
///   top 5 hits, AND if the query contains non-generic distinctive tokens (i.e. beyond generic
///   boilerplate like `fgo` / `攻略` / `wiki`), at least one distinctive token must match.
///   This prevents degraded single-keyword SERPs (e.g. generic FGO homepages matching only `"fgo"`)
///   from falsely passing as `EngineOutcome::Success` and halting auto-fallback.
pub fn has_basic_relevance(query: &str, results: &[TextResult]) -> bool {
    if results.is_empty() {
        return false;
    }

    let mut required_sites: Vec<String> = Vec::new();
    let mut non_site_parts: Vec<&str> = Vec::new();
    for raw_part in query.split_whitespace() {
        let trimmed = raw_part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(site_val) = lower.strip_prefix("site:") {
            let domain = site_val
                .trim_matches(|c: char| matches!(c, '/' | '"' | '\'' | '，' | '。'))
                .split('/')
                .next()
                .unwrap_or("")
                .trim();
            if !domain.is_empty() {
                required_sites.push(domain.to_owned());
            }
        } else if !trimmed.is_empty() {
            non_site_parts.push(trimmed);
        }
    }

    let top = &results[..results.len().min(5)];

    if !required_sites.is_empty() {
        let site_hit = top.iter().any(|r| {
            required_sites
                .iter()
                .any(|site| host_matches_site(&r.href, site))
        });
        if !site_hit {
            return false;
        }
    }

    let mut all_tokens: Vec<String> = Vec::new();
    for part in non_site_parts {
        for piece in part.split(|c: char| {
            matches!(
                c,
                ':' | '/' | '-' | '_' | '，' | '。' | '、' | '(' | ')' | '（' | '）' | '〔' | '〕' | '【' | '】' | '"' | '\''
            )
        }) {
            let tok = piece.trim().to_lowercase();
            if tok.chars().count() >= 2 && !all_tokens.contains(&tok) {
                all_tokens.push(tok);
            }
        }
    }

    if all_tokens.is_empty() {
        return true;
    }

    let hays: Vec<String> = top
        .iter()
        .map(|r| format!("{} {} {}", r.title, r.body, r.href).to_lowercase())
        .collect();

    let token_matched = |tok: &str| hays.iter().any(|h| h.contains(tok));
    let matched_all_count = all_tokens.iter().filter(|t| token_matched(t)).count();

    if all_tokens.len() == 1 {
        return matched_all_count >= 1;
    }

    let distinctive_tokens: Vec<&String> = all_tokens
        .iter()
        .filter(|t| !GENERIC_QUERY_TOKENS.contains(&t.as_str()))
        .collect();

    if distinctive_tokens.is_empty() {
        return matched_all_count >= 2;
    }

    let matched_distinctive_count = distinctive_tokens
        .iter()
        .filter(|t| token_matched(t))
        .count();

    matched_all_count >= 2 && matched_distinctive_count >= 1
}

/// Resolve relative search hrefs safely against the engine origin.
pub fn resolve_href(base: &str, raw_href: &str) -> String {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_owned();
    }
    if trimmed.starts_with("//") {
        return format!("https:{trimmed}");
    }
    Url::parse(base)
        .ok()
        .and_then(|u| u.join(trimmed).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_and_merges_duplicate_urls_preserving_ranks() {
        let baidu = vec![
            TextResult {
                title: "FGO 活动公告".into(),
                href: "https://game.bilibili.com/fgo/news/123?utm_source=baidu".into(),
                body: "短摘要".into(),
            },
            TextResult {
                title: "Mooncell 活动页".into(),
                href: "https://fgo.wiki/w/Event/".into(),
                body: "Mooncell 摘要".into(),
            },
        ];
        let sogou = vec![TextResult {
            title: "FGO 活动公告 - 官网".into(),
            href: "https://game.bilibili.com/fgo/news/123".into(),
            body: "更完整的活动兑换截止日期说明".into(),
        }];
        let bing = vec![TextResult {
            title: "FGO 活动公告".into(),
            href: "https://game.bilibili.com/fgo/news/123?spm=bing#top".into(),
            body: "Bing 摘要".into(),
        }];

        let merged = merge_engine_results(&[
            ("baidu", baidu.as_slice()),
            ("sogou", sogou.as_slice()),
            ("bing", bing.as_slice()),
        ]);

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].canonical_url, "https://game.bilibili.com/fgo/news/123");
        assert_eq!(merged[0].engine_ranks.len(), 3);
        assert_eq!(merged[0].engine_ranks[0], EngineRank { engine: "baidu".into(), rank: 1 });
        assert_eq!(merged[0].engine_ranks[1], EngineRank { engine: "sogou".into(), rank: 1 });
        assert_eq!(merged[0].engine_ranks[2], EngineRank { engine: "bing".into(), rank: 1 });
        assert_eq!(merged[0].body, "更完整的活动兑换截止日期说明");
    }

    #[test]
    fn basic_relevance_rejects_degraded_single_token_serps_and_enforces_site_filter() {
        // Generic FGO homepages matching only "fgo" must be LowRelevance for multi-token FGO queries
        let degraded_bing = vec![
            TextResult {
                title: "英灵图鉴 - FGO官网".into(),
                href: "https://game.bilibili.com/fgo/".into(),
                body: "命运冠位指定国服官网新人入门攻略".into(),
            },
            TextResult {
                title: "FGO 活动公告汇总".into(),
                href: "https://game.bilibili.com/fgo/news".into(),
                body: "FGO 国服活动与更新汇总".into(),
            },
        ];
        assert!(!has_basic_relevance("FGO 山南敬助 技能", &degraded_bing));
        assert!(!has_basic_relevance("FGO 国服 活动 排期", &degraded_bing));
        assert!(!has_basic_relevance("FGO 90++ 周回 配队 Mooncell", &degraded_bing));

        // Real relevant hits pass
        let relevant_baidu = vec![TextResult {
            title: "山南敬助 - 百度百科".into(),
            href: "https://baike.baidu.com/item/山南敬助".into(),
            body: "FGO 山南敬助从者技能与宝具详情".into(),
        }];
        assert!(has_basic_relevance("FGO 山南敬助 技能", &relevant_baidu));

        // site:<domain> must match at least one hit on that host
        assert!(!has_basic_relevance("site:fgo.wiki 山南敬助", &relevant_baidu));
        let mooncell_hit = vec![TextResult {
            title: "山南敬助 - Mooncell".into(),
            href: "https://fgo.wiki/w/山南敬助".into(),
            body: "从者数据".into(),
        }];
        assert!(has_basic_relevance("site:fgo.wiki 山南敬助", &mooncell_hit));

        // Multi-token non-FGO query rejects single-token generic hit
        let generic_rust = vec![TextResult {
            title: "Rust Programming Language".into(),
            href: "https://www.rust-lang.org/".into(),
            body: "A language empowering everyone to build reliable software.".into(),
        }];
        assert!(!has_basic_relevance("rust tokio tutorial", &generic_rust));
    }
}
