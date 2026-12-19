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

/// Check whether extracted hits have basic lexical relevance against the query tokens.
/// Returns `true` if at least one non-trivial query term appears in the top 5 hits.
pub fn has_basic_relevance(query: &str, results: &[TextResult]) -> bool {
    if results.is_empty() {
        return false;
    }
    let tokens: Vec<String> = query
        .split(|c: char| c.is_whitespace() || matches!(c, ':' | '/' | '-' | '_' | '，' | '。'))
        .map(|t| t.trim().to_lowercase())
        .filter(|t| t.chars().count() >= 2 && !t.starts_with("site:"))
        .collect();
    if tokens.is_empty() {
        return true;
    }
    let top = &results[..results.len().min(5)];
    top.iter().any(|r| {
        let hay = format!("{} {} {}", r.title, r.body, r.href).to_lowercase();
        tokens.iter().any(|tok| hay.contains(tok))
    })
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
}
