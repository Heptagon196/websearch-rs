use encoding_rs::GB18030;
use websearch_rs::diagnostics::{EngineOutcome, merge_engine_results};
use websearch_rs::engines::text::{Baidu, Bing, Sogou};
use websearch_rs::engines::{Backend, EngineRegistry};
use websearch_rs::TextSearchRequest;

#[test]
fn baidu_offline_fixtures_cover_normal_ads_gbk_empty_captcha_and_drift() {
    // 1. Normal + ads + relative link + canonical mu
    let html = include_str!("../fixtures/cn_engines/baidu_normal_with_ads.html");
    let (hits, report) = Baidu::parse_html_with_report(
        html,
        "FGO 春季活动 兑换",
        Some(200),
        Some("www.baidu.com".into()),
        42,
    );
    assert_eq!(report.outcome, EngineOutcome::Success);
    assert_eq!(report.http_status, Some(200));
    assert_eq!(report.landing_domain.as_deref(), Some("www.baidu.com"));
    assert_eq!(hits.len(), 2, "ad container must be filtered out");
    assert!(hits.iter().all(|h| !h.title.contains("代练广告")));
    assert_eq!(
        hits[0].href,
        "https://game.bilibili.com/fgo/news/2026-spring?utm_source=baidu"
    );
    assert_eq!(
        hits[1].href,
        "https://www.baidu.com/link?url=opaque_baidu_redirect_2",
        "relative redirect href must resolve against Baidu origin"
    );

    // 2. Pagination URL
    let url_p2 = Baidu::build_url(&TextSearchRequest::new("FGO 山南敬助").page(2)).unwrap();
    assert!(url_p2.as_str().contains("pn=10"));
    assert!(url_p2.as_str().contains("ie=utf-8"));

    // 3. GBK/GB18030 Chinese decoding roundtrip
    let gbk_html = "<html><head><meta charset=\"gbk\"></head><body><div class=\"c-container\" mu=\"https://fgo.wiki/w/gbk\"><h3><a href=\"/link?url=x\">山南敬助技能测评</a></h3><div class=\"c-abstract\">中文GBK编码正常解析。</div></div></body></html>";
    let (encoded, _, _) = GB18030.encode(gbk_html);
    #[cfg(all(feature = "portable", not(feature = "wreq-client")))]
    let decoded = websearch_rs::http::decode_bytes_with_charset(&encoded, Some("text/html; charset=gbk"));
    #[cfg(feature = "wreq-client")]
    let decoded = GB18030.decode(&encoded).0.into_owned();
    let (gbk_hits, gbk_rep) = Baidu::parse_html_with_report(
        &decoded,
        "山南敬助",
        Some(200),
        Some("www.baidu.com".into()),
        10,
    );
    assert_eq!(gbk_rep.outcome, EngineOutcome::Success);
    assert_eq!(gbk_hits.len(), 1);
    assert!(gbk_hits[0].title.contains("山南敬助"));

    // 4. Valid empty vs verification captcha vs structure change (never confused!)
    let (empty_hits, empty_rep) = Baidu::parse_html_with_report(
        "<html><body><div class=\"nors\">很抱歉，没有找到与 \"xyz999\" 相关的网页。</div></body></html>",
        "xyz999",
        Some(200),
        Some("www.baidu.com".into()),
        12,
    );
    assert!(empty_hits.is_empty());
    assert_eq!(empty_rep.outcome, EngineOutcome::ValidEmpty);

    let (cap_hits, cap_rep) = Baidu::parse_html_with_report(
        "<html><head><title>百度安全验证</title></head><body>请完成安全验证</body></html>",
        "FGO",
        Some(200),
        Some("wappass.baidu.com".into()),
        15,
    );
    assert!(cap_hits.is_empty());
    assert_eq!(cap_rep.outcome, EngineOutcome::AccessRestricted);

    let (drift_hits, drift_rep) = Baidu::parse_html_with_report(
        "<html><body><section class=\"new-layout-2027\">changed dom</section></body></html>",
        "FGO",
        Some(200),
        Some("www.baidu.com".into()),
        18,
    );
    assert!(drift_hits.is_empty());
    assert_eq!(drift_rep.outcome, EngineOutcome::StructureChanged);

    // 5. Low relevance
    let (_, low_rep) = Baidu::parse_html_with_report(
        html,
        "完全无关的量子计算论文",
        Some(200),
        Some("www.baidu.com".into()),
        20,
    );
    assert_eq!(low_rep.outcome, EngineOutcome::LowRelevance);
}

#[test]
fn sogou_offline_fixtures_cover_normal_ads_empty_antispider_and_drift() {
    let html = include_str!("../fixtures/cn_engines/sogou_normal_with_ads.html");
    let (hits, report) = Sogou::parse_html_with_report(
        html,
        "FGO 春季活动 兰陵王",
        Some(200),
        Some("www.sogou.com".into()),
        33,
    );
    assert_eq!(report.outcome, EngineOutcome::Success);
    assert_eq!(hits.len(), 2, "sponsored ad must be removed");
    assert_eq!(hits[0].href, "https://game.bilibili.com/fgo/news/2026-spring");
    assert_eq!(hits[1].href, "https://www.sogou.com/link?url=sogou_redir_2");

    let url_p2 = Sogou::build_url(&TextSearchRequest::new("FGO 兰陵王").page(2)).unwrap();
    assert!(url_p2.as_str().contains("page=2"));

    let (_, empty_rep) = Sogou::parse_html_with_report(
        "<html><body>没有找到与“abc123”相关的网页</body></html>",
        "abc123",
        Some(200),
        Some("www.sogou.com".into()),
        10,
    );
    assert_eq!(empty_rep.outcome, EngineOutcome::ValidEmpty);

    let (_, cap_rep) = Sogou::parse_html_with_report(
        "<html><body>您的访问过于频繁，请输入验证码 (antispider)</body></html>",
        "FGO",
        Some(200),
        Some("www.sogou.com".into()),
        11,
    );
    assert_eq!(cap_rep.outcome, EngineOutcome::AccessRestricted);

    let (_, drift_rep) = Sogou::parse_html_with_report(
        "<html><body><main>completely redesigned sogou</main></body></html>",
        "FGO",
        Some(200),
        Some("www.sogou.com".into()),
        11,
    );
    assert_eq!(drift_rep.outcome, EngineOutcome::StructureChanged);
}

#[test]
fn bing_cn_fixtures_registration_switch_and_cross_engine_merge() {
    // 1. Explicit registration + independent auto switch
    let reg_off = EngineRegistry::with_bing_auto(false);
    assert!(reg_off.text().names().contains(&"baidu"));
    assert!(reg_off.text().names().contains(&"sogou"));
    assert!(reg_off.text().names().contains(&"bing"));
    let auto_without_bing = reg_off.text().select(&Backend::Auto);
    assert!(!auto_without_bing.iter().any(|e| e.name() == "bing"));
    let explicit_bing = reg_off.text().select(&Backend::parse("bing"));
    assert_eq!(explicit_bing.len(), 1);
    assert_eq!(explicit_bing[0].name(), "bing");

    let reg_on = EngineRegistry::with_bing_auto(true);
    let auto_with_bing = reg_on.text().select(&Backend::Auto);
    assert!(auto_with_bing.iter().any(|e| e.name() == "bing"));

    // 2. Bing CN parsing: ad stripped, /ck/a unwrapped, captcha & empty classified
    let bing_html = include_str!("../fixtures/cn_engines/bing_cn_normal_with_ads.html");
    let (bing_hits, bing_rep) = Bing::parse_html_with_report(
        bing_html,
        "FGO 春季活动 山南敬助",
        Some(200),
        Some("cn.bing.com".into()),
        28,
    );
    assert_eq!(bing_rep.outcome, EngineOutcome::Success);
    assert_eq!(bing_rep.landing_domain.as_deref(), Some("cn.bing.com"));
    assert_eq!(bing_hits.len(), 2, "Bing aclick ad must be stripped");
    assert_eq!(
        bing_hits[0].href,
        "https://game.bilibili.com/fgo/news/2026-spring",
        "/ck/a base64url redirect must unwrap cleanly"
    );

    let (_, bing_cap) = Bing::parse_html_with_report(
        "<html><body>Please verify you are human (Turnstile challenge)</body></html>",
        "FGO",
        Some(200),
        Some("cn.bing.com".into()),
        10,
    );
    assert_eq!(bing_cap.outcome, EngineOutcome::AccessRestricted);

    let (_, bing_empty) = Bing::parse_html_with_report(
        "<html><body>没有与此相关的结果</body></html>",
        "xyz",
        Some(200),
        Some("cn.bing.com".into()),
        10,
    );
    assert_eq!(bing_empty.outcome, EngineOutcome::ValidEmpty);

    // 3. Cross-engine URL dedupe across Baidu + Sogou + Bing preserves all 3 ranks!
    let (baidu_hits, _) = Baidu::parse_html_with_report(
        include_str!("../fixtures/cn_engines/baidu_normal_with_ads.html"),
        "FGO 春季活动",
        Some(200),
        Some("www.baidu.com".into()),
        20,
    );
    let (sogou_hits, _) = Sogou::parse_html_with_report(
        include_str!("../fixtures/cn_engines/sogou_normal_with_ads.html"),
        "FGO 春季活动",
        Some(200),
        Some("www.sogou.com".into()),
        20,
    );
    let merged = merge_engine_results(&[
        ("baidu", baidu_hits.as_slice()),
        ("sogou", sogou_hits.as_slice()),
        ("bing", bing_hits.as_slice()),
    ]);
    let shared = merged
        .iter()
        .find(|h| h.canonical_url == "https://game.bilibili.com/fgo/news/2026-spring")
        .expect("canonical Bilibili announcement must be deduplicated across all 3 engines");
    assert_eq!(shared.engine_ranks.len(), 3);
    assert_eq!(shared.engine_ranks[0].engine, "baidu");
    assert_eq!(shared.engine_ranks[1].engine, "sogou");
    assert_eq!(shared.engine_ranks[2].engine, "bing");
}
