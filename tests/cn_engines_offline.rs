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

    // 6. Modern Baidu DOM: summary-text / cu-line-clamp / cos-row snippets, result-op c-container dedup,
    //    first @href only, tn param, and lightapp.baidu.com noise filtering when >=3 organic results exist.
    let url_tn = Baidu::build_url(&TextSearchRequest::new("FGO 山南敬助 技能")).unwrap();
    assert!(url_tn.as_str().contains("tn=88093251_62_hao_pg"));

    let modern_html = r#"<html><body>
        <div class="result-op c-container" mu="https://fgo.wiki/w/山南敬助">
            <h3><a href="/link?url=first">山南敬助 - Mooncell</a><a href="/link?url=second"> 官网</a></h3>
            <span class="summary-text_560AW">山南敬助技能组与宝具详细评测，FGO新选组从者。</span>
        </div>
        <div class="c-container" mu="https://baike.baidu.com/item/山南敬助">
            <h3><a href="/link?url=bk">山南敬助_百度百科</a></h3>
            <div class="cu-line-clamp-2">FGO四星Saber山南敬助技能与强化本详情。</div>
        </div>
        <div class="c-container" mu="https://nga.178.com/read.php?tid=12345">
            <h3><a href="/link?url=nga">FGO 山南敬助配队攻略</a></h3>
            <div class="cos-row">NGA玩家整理的山南敬助蓝卡周回配队评测。</div>
        </div>
        <div class="result-op c-container" mu="https://3108.lightapp.baidu.com/video/999">
            <h3><a href="/link?url=vid">山南敬助视频合集</a></h3>
            <span class="c-font-normal c-color-text">短视频聚合卡片</span>
        </div>
    </body></html>"#;
    let (modern_hits, modern_rep) = Baidu::parse_html_with_report(
        modern_html,
        "FGO 山南敬助 技能",
        Some(200),
        Some("www.baidu.com".into()),
        35,
    );
    assert_eq!(modern_rep.outcome, EngineOutcome::Success);
    assert_eq!(modern_hits.len(), 3, "must dedup result-op+c-container and filter lightapp noise when >=3 organic hits exist");
    assert_eq!(modern_hits[0].href, "https://fgo.wiki/w/山南敬助");
    assert!(
        modern_hits[0].body.contains("山南敬助技能组"),
        "hit[0]={:?}",
        modern_hits[0]
    );
    assert!(
        modern_hits[1].body.contains("四星Saber"),
        "hit[1]={:?}, all={:?}",
        modern_hits[1],
        modern_hits
    );
    assert!(
        modern_hits[2].body.contains("NGA玩家整理"),
        "hit[2]={:?}",
        modern_hits[2]
    );
    assert!(modern_hits.iter().all(|h| !h.href.contains("lightapp.baidu.com")));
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

#[tokio::test]
#[ignore = "hits live Baidu and Bing (read-only)"]
async fn live_fgo_five_queries_baidu_and_bing_relevance() {
    use std::time::Duration;
    use websearch_rs::http::{HttpClient, HttpConfig};

    let queries = [
        "FGO 山南敬助 技能",
        "FGO 剑美杜莎 宝具 技能",
        "FGO 国服 活动 排期",
        "FGO 90++ 周回 配队 Mooncell",
        "FGO 阿尔托莉雅 技能强化",
    ];
    let cfg = HttpConfig {
        timeout: Some(Duration::from_secs(10)),
        max_retries: 0,
        ..HttpConfig::default()
    };
    let baidu = Baidu::new();
    let bing = Bing::new();

    let mut baidu_ok = 0usize;
    let mut baidu_total_hits = 0usize;
    let mut baidu_non_empty_bodies = 0usize;
    let mut baidu_captcha = 0usize;
    let mut bing_false_success = 0usize;
    let mut bing_captcha = 0usize;

    for q in queries {
        let http = HttpClient::new(&cfg).unwrap();
        let req = TextSearchRequest::new(q).region("CN-zh".parse().unwrap());
        let (b_hits, b_rep) = baidu.search_detailed(&http, &req).await;
        let non_empty = b_hits.iter().filter(|h| !h.body.trim().is_empty()).count();
        println!(
            "[BAIDU] q={q:?} outcome={:?} status={:?} hits={} non_empty_body={} ms={} top={:?}",
            b_rep.outcome,
            b_rep.http_status,
            b_hits.len(),
            non_empty,
            b_rep.elapsed_ms,
            b_hits.first().map(|h| (&h.title, &h.href, &h.body))
        );
        if b_rep.outcome == EngineOutcome::Success {
            baidu_ok += 1;
        }
        if b_rep.outcome == EngineOutcome::AccessRestricted {
            baidu_captcha += 1;
        }
        baidu_total_hits += b_hits.len();
        baidu_non_empty_bodies += non_empty;

        let http2 = HttpClient::new(&cfg).unwrap();
        let (bi_hits, bi_rep) = bing.search_detailed(&http2, &req).await;
        println!(
            "[BING ] q={q:?} outcome={:?} status={:?} hits={} ms={} top={:?}",
            bi_rep.outcome,
            bi_rep.http_status,
            bi_hits.len(),
            bi_rep.elapsed_ms,
            bi_hits.first().map(|h| (&h.title, &h.href))
        );
        if bi_rep.outcome == EngineOutcome::AccessRestricted {
            bing_captcha += 1;
        }
        if bi_rep.outcome == EngineOutcome::Success
            && bi_hits
                .iter()
                .all(|h| !h.title.contains("山南") && !h.title.contains("美杜莎") && !h.title.contains("排期") && !h.title.contains("90++") && !h.title.contains("阿尔托莉雅"))
        {
            bing_false_success += 1;
        }
    }

    println!(
        "SUMMARY: baidu_ok={baidu_ok}/5 baidu_total_hits={baidu_total_hits} baidu_non_empty_bodies={baidu_non_empty_bodies} baidu_captcha={baidu_captcha} bing_false_success={bing_false_success} bing_captcha={bing_captcha}"
    );
    assert!(baidu_ok >= 4, "expected >=4/5 Baidu Success, got {baidu_ok}");
    assert_eq!(baidu_captcha, 0, "expected 0% Baidu false CAPTCHA");
    assert_eq!(bing_captcha, 0, "expected 0% Bing false CAPTCHA");
    assert_eq!(
        bing_false_success, 0,
        "degraded Bing SERP must be classified as LowRelevance, never Success"
    );
    assert!(
        baidu_non_empty_bodies * 2 >= baidu_total_hits,
        "expected >=50% non-empty Baidu snippets, got {baidu_non_empty_bodies}/{baidu_total_hits}"
    );
}
