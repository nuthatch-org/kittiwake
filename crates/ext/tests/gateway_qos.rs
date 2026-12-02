//! The GraphOps reads, pinned against answers saved from the live API and portal on 2026-12-02.

use chrono::{NaiveDate, TimeZone, Utc};
use kittiwake_ext::Ext;
use kittiwake_ext::gateway_qos::{GraphOpsError, IndexerPage, decode, parse_changelog};
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const INDEXERS: &str = include_str!("fixtures/graphops-api-indexers-2026-12-01.json");
const DEPLOYMENTS: &str = include_str!("fixtures/graphops-api-deployments-2026-12-01.json");
const VERSION: &str = include_str!("fixtures/graphops-api-version.json");
const BLOCKLIST: &str = include_str!("fixtures/graphops-api-blocklist.json");
const RANGE: &str = include_str!("fixtures/graphops-api-problem-range.json");
const CHANGELOG: &str = include_str!("fixtures/graphops-changelog.rsc");

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
}

fn ext(server: &MockServer) -> Ext {
    Ext::default().with_graphops_urls(server.uri(), server.uri())
}

#[test]
fn a_day_reads_every_indexer_with_its_coverage() {
    let page: IndexerPage = decode("indexers", INDEXERS).unwrap();
    assert_eq!(page.items.len(), 34);
    assert!(page.next_cursor.is_none());
    assert_eq!(
        page.items.iter().map(|i| i.stats.attempts.0).sum::<i64>(),
        57_277
    );
    assert!(page.meta.clean());
    assert_eq!(page.meta.coverage.state, "no_known_gaps");
    assert_eq!(page.meta.metrics_version, "qos-metrics-v1");

    let dark = &page.items[0];
    assert_eq!(dark.indexer, "0x089f78d8cf0a5ae1b7a581b1910a73f8cb3e4774");
    assert_eq!((dark.stats.attempts.0, dark.stats.failed.0), (1303, 1303));
    // Every attempt failed on HTTP status: latency exists over all attempts, none over accepted.
    assert_eq!(dark.stats.failure_counts["http_status"], "1303");
    assert_eq!(
        dark.stats.latency_ms.all_attempts.quantiles.p95,
        Some(123.0)
    );
    assert_eq!(dark.stats.latency_ms.accepted_attempts.quantiles.p95, None);
}

#[test]
fn a_gap_or_a_delayed_collection_is_not_clean() {
    let gap = INDEXERS.replacen("\"no_known_gaps\"", "\"partial\"", 1);
    assert!(
        !decode::<IndexerPage>("indexers", &gap)
            .unwrap()
            .meta
            .clean()
    );
    let late = INDEXERS.replacen("\"up_to_date\"", "\"delayed\"", 1);
    assert!(
        !decode::<IndexerPage>("indexers", &late)
            .unwrap()
            .meta
            .clean()
    );
}

#[test]
fn a_count_that_is_not_a_count_is_an_error_not_zero() {
    let bad = INDEXERS.replacen("\"attempts\":\"1303\"", "\"attempts\":\"lots\"", 1);
    assert!(matches!(
        decode::<IndexerPage>("indexers", &bad),
        Err(GraphOpsError::Decode("indexers", _))
    ));
}

#[tokio::test]
async fn a_day_is_asked_for_aligned_and_every_page_is_read() {
    let server = MockServer::start().await;
    let page = |cursor: Option<&str>, items: &str| {
        let mut v: serde_json::Value = serde_json::from_str(INDEXERS).unwrap();
        v["next_cursor"] = cursor.map_or(serde_json::Value::Null, |c| c.into());
        v["items"] = serde_json::from_str(items).unwrap();
        v.to_string()
    };
    let all: serde_json::Value = serde_json::from_str(INDEXERS).unwrap();
    let (a, b) = all["items"].as_array().unwrap().split_at(20);
    Mock::given(method("GET"))
        .and(path("/v1/indexers"))
        .and(query_param("environment", "production"))
        .and(query_param("resolution", "1h"))
        .and(query_param("from", "2026-12-01T00:00:00.000Z"))
        .and(query_param("to", "2026-12-02T00:00:00.000Z"))
        .and(query_param_is_missing("cursor"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(page(Some("next"), &serde_json::to_string(a).unwrap())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/indexers"))
        .and(query_param("cursor", "next"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(page(None, &serde_json::to_string(b).unwrap())),
        )
        .mount(&server)
        .await;
    let d = ext(&server).graphops_indexer_day(day()).await.unwrap();
    assert_eq!(d.indexers.len(), 34);
}

#[tokio::test]
async fn an_answer_for_another_window_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(INDEXERS))
        .mount(&server)
        .await;
    let other = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    assert!(matches!(
        ext(&server).graphops_indexer_day(other).await,
        Err(GraphOpsError::Decode("indexers", _))
    ));
}

#[tokio::test]
async fn history_past_retention_is_the_apis_own_refusal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(422).set_body_string(RANGE))
        .mount(&server)
        .await;
    assert_eq!(
        ext(&server).graphops_indexer_day(day()).await,
        Err(GraphOpsError::Problem {
            status: 422,
            code: "range_not_retained".into()
        })
    );
}

#[tokio::test]
async fn deployments_are_read_in_the_indexer_lists_view() {
    let server = MockServer::start().await;
    let indexer = "0xf92f430dd8567b0d466358c79594ab58d919a6d4";
    Mock::given(method("GET"))
        .and(path(format!("/v1/indexers/{indexer}/deployments")))
        .and(query_param("view_token", "pinned"))
        .respond_with(ResponseTemplate::new(200).set_body_string(DEPLOYMENTS))
        .mount(&server)
        .await;
    let d = ext(&server)
        .graphops_deployment_day(indexer, day(), "pinned")
        .await
        .unwrap();
    assert_eq!(d.len(), 6);
    assert_eq!(d[0].chain.as_deref(), Some("mainnet"));
    assert!(d[0].deployment.starts_with("Qm"));
}

#[tokio::test]
async fn constraints_come_from_version_and_blocklist() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string(VERSION))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/blocklist"))
        .respond_with(ResponseTemplate::new(200).set_body_string(BLOCKLIST))
        .mount(&server)
        .await;
    let c = ext(&server).graphops_constraints().await.unwrap();
    assert_eq!(c.version.version, "27.8.0");
    assert_eq!(
        c.version.indexer_requirements["min_indexer_service_version"],
        "1.7.0"
    );
    assert!(c.blocklist.is_empty());
}

#[tokio::test]
async fn the_changelog_is_read_from_the_portal_over_rsc() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/changelog"))
        .and(header("RSC", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(CHANGELOG))
        .mount(&server)
        .await;
    let e = ext(&server).graphops_changelog().await.unwrap();
    assert_eq!(e[0].id, "upstream-v27-8-0");
    assert_eq!(
        e[0].effective_at,
        Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap()
    );
}

#[test]
fn a_portal_page_without_the_changelog_is_a_shape_error() {
    assert_eq!(
        parse_changelog("<html>maintenance</html>"),
        Err(GraphOpsError::Shape("the changelog entries"))
    );
    let empty = CHANGELOG.replacen("{\"entries\":[{", "{\"entries\":[],\"was\":[{", 1);
    assert_eq!(
        parse_changelog(&empty),
        Err(GraphOpsError::Shape("any changelog entries"))
    );
}
