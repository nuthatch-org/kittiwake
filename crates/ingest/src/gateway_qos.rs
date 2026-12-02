//! Each gateway's own account of the indexers it routes to, one UTC day at a time.
//!
//! The Foundation's endorsed-gateway terms make every gateway publish per-indexer QoS, so this is
//! shaped for several: a source per gateway, all writing `gateway_indexer_qos_day` (and, where it
//! has them, `gateway_deployment_qos_day`) under their own key, so the dashboard can put them side
//! by side. GraphOps reads its public QoS API. The Foundation's figures are the oracle days
//! `ingest-qos-days` already keeps, relabelled rather than fetched a second time, and the QoS score
//! built on them is untouched.

use std::time::Duration;

use futures::future::BoxFuture;
use kittiwake_db::{GatewayDay, GatewayDayMeta, GatewayIndexerDay, Pool};
use kittiwake_ext::Ext;
use kittiwake_ext::gateway_qos::{GraphOpsError, Meta, Stats};

use crate::{IngestError, Ingested};

// The keys are the gateway table's ids, so a QoS row and a fee row name the same gateway.
pub use kittiwake_read::gateways::{FOUNDATION, GRAPHOPS};

/// One day as a source read it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceDay {
    pub meta: GatewayDayMeta,
    pub indexers: Vec<GatewayIndexerDay>,
    /// `None` when they were not read for this day.
    pub deployments: Option<Vec<GatewayIndexerDay>>,
}

/// `(kind, source, document)`: something a gateway publishes beside its QoS.
pub type Document = (&'static str, &'static str, serde_json::Value);

pub trait GatewayQosSource: Send + Sync {
    /// The key its rows are stored under.
    fn gateway(&self) -> &'static str;
    /// How far back it can answer. Asking past that is a refusal every run, so it is never asked.
    fn history_days(&self) -> i64;
    /// How far back per-deployment rows are read, which can cost a request per indexer per day.
    fn deployment_days(&self) -> i64;
    /// How this source computes its figures. A stored day with a different one is read again, so a
    /// change of method replaces days already marked final.
    fn metrics_version(&self) -> Option<&'static str> {
        None
    }
    /// The pause between two reads, for a source that is somebody else's service.
    fn pace(&self) -> Duration {
        Duration::ZERO
    }
    /// Every indexer on one unix day. Never empty: a source with nothing for a day says why.
    fn day(&self, day: i64, deployments: bool) -> BoxFuture<'_, Result<SourceDay, IngestError>>;
    /// What it publishes beside its QoS.
    fn documents(&self) -> BoxFuture<'_, Result<Vec<Document>, IngestError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The days to read, each with whether its deployments are wanted: a day not stored, one its source
/// may still change, one computed by an older method, and one inside the deployment window stored
/// without them.
pub fn days_to_read(
    today: i64,
    history_days: i64,
    deployment_days: i64,
    version: Option<&str>,
    stored: &[GatewayDay],
) -> Vec<(i64, bool)> {
    (today - history_days..today)
        .filter_map(|d| {
            let deployments = d >= today - deployment_days;
            match stored.iter().find(|s| s.day == d) {
                None => Some((d, deployments)),
                Some(s)
                    if !s.meta.final_
                        || (deployments && !s.deployments_read)
                        || (version.is_some() && s.meta.metrics_version.as_deref() != version) =>
                {
                    Some((d, deployments))
                }
                Some(_) => None,
            }
        })
        .collect()
}

/// Read one source and store what it returned. Stops at its first failure, keeping the days
/// already written, so a source that breaks mid-backfill resumes where it stopped.
pub async fn ingest_source(
    pool: &Pool,
    src: &dyn GatewayQosSource,
    today: i64,
) -> Result<Ingested, IngestError> {
    let gateway = src.gateway();
    let stored: Vec<GatewayDay> =
        kittiwake_db::gateway_days(pool, today - src.history_days(), today)
            .await?
            .into_iter()
            .filter(|d| d.gateway == gateway)
            .collect();
    let mut rows = 0;
    for (n, (day, deployments)) in days_to_read(
        today,
        src.history_days(),
        src.deployment_days(),
        src.metrics_version(),
        &stored,
    )
    .into_iter()
    .enumerate()
    {
        if n > 0 {
            tokio::time::sleep(src.pace()).await;
        }
        let read = src.day(day, deployments).await?;
        if read.indexers.is_empty() {
            return Err(IngestError::Refused(format!(
                "{gateway} returned no indexers for day {day}; refusing to store an empty day"
            )));
        }
        rows += kittiwake_db::write_gateway_day(
            pool,
            gateway,
            day,
            &read.meta,
            &read.indexers,
            read.deployments.as_deref(),
        )
        .await?;
    }
    for (kind, source, doc) in src.documents().await? {
        kittiwake_db::write_gateway_document(pool, gateway, kind, source, &doc).await?;
        rows += 1;
    }
    Ok(Ingested { rows })
}

/// Every source in turn. One failing does not stop the next; the run fails if any did.
pub async fn ingest(
    pool: &Pool,
    sources: &[&dyn GatewayQosSource],
    today: i64,
) -> Result<Ingested, IngestError> {
    let mut rows = 0;
    let mut failed = Vec::new();
    for src in sources {
        match ingest_source(pool, *src, today).await {
            Ok(i) => rows += i.rows,
            Err(e) => {
                tracing::warn!(gateway = src.gateway(), error = %e, "gateway QoS read failed");
                failed.push(format!("{}: {e}", src.gateway()));
            }
        }
    }
    if failed.is_empty() {
        Ok(Ingested { rows })
    } else {
        Err(IngestError::Refused(failed.join("; ")))
    }
}

fn date(day: i64) -> chrono::NaiveDate {
    chrono::DateTime::from_timestamp(day * 86_400, 0)
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

/// The GraphOps gateway, from its public QoS API.
pub struct GraphOps {
    pub ext: Ext,
}

/// The API keeps hourly history for about thirty days; a little inside that, so the oldest day
/// asked for is never the one it has just dropped.
const GRAPHOPS_HISTORY_DAYS: i64 = 28;
/// A request per indexer per day, so a week rather than the whole history.
const GRAPHOPS_DEPLOYMENT_DAYS: i64 = 7;
/// Reports land after the hour they describe; a day read sooner than this after it ended is read
/// again even when the API calls it clean.
const SETTLE: chrono::Duration = chrono::Duration::hours(2);

fn refused(e: GraphOpsError) -> IngestError {
    IngestError::Refused(e.to_string())
}

/// The API's statistics in our columns. Latency is over accepted attempts, as the portal shows it:
/// a failed attempt's latency is how long it took to fail. Lag is the p95 over every attempt.
fn graphops_row(indexer: &str, day: i64, s: &Stats) -> GatewayIndexerDay {
    GatewayIndexerDay {
        gateway: GRAPHOPS.into(),
        indexer: indexer.to_ascii_lowercase(),
        day,
        attempts: s.attempts.0 as f64,
        failed: Some(s.failed.0 as f64),
        acceptance_rate: s.acceptance_rate,
        latency_p95_ms: s.latency_ms.accepted_attempts.quantiles.p95,
        lag_p95_seconds: s.reported_lag_seconds.distribution.quantiles.p95,
        fees_grt: s.estimated_receipt_fees_grt.sum,
        failure_counts: Some(s.failure_counts.clone()),
        ..Default::default()
    }
}

/// A day is final once it has no known gaps, nothing was waiting to be collected, and it was read
/// long enough after it ended for late reports to have landed.
pub fn graphops_meta(meta: &Meta, day: i64) -> GatewayDayMeta {
    let end = chrono::DateTime::from_timestamp((day + 1) * 86_400, 0).unwrap_or_default();
    GatewayDayMeta {
        source: kittiwake_ext::gateway_qos::GRAPHOPS_QOS_API.into(),
        coverage_state: Some(meta.coverage.state.clone()),
        coverage_issues: meta.coverage.issues.clone(),
        collection_status: Some(meta.collection.status.clone()),
        metrics_version: Some(meta.metrics_version.clone()),
        final_: meta.clean() && meta.generated_at >= end + SETTLE,
    }
}

impl GatewayQosSource for GraphOps {
    fn gateway(&self) -> &'static str {
        GRAPHOPS
    }
    fn history_days(&self) -> i64 {
        GRAPHOPS_HISTORY_DAYS
    }
    fn deployment_days(&self) -> i64 {
        GRAPHOPS_DEPLOYMENT_DAYS
    }
    fn pace(&self) -> Duration {
        Duration::from_millis(500)
    }
    fn day(&self, day: i64, deployments: bool) -> BoxFuture<'_, Result<SourceDay, IngestError>> {
        Box::pin(async move {
            let d = self
                .ext
                .graphops_indexer_day(date(day))
                .await
                .map_err(refused)?;
            let indexers: Vec<GatewayIndexerDay> = d
                .indexers
                .iter()
                .map(|i| graphops_row(&i.indexer, day, &i.stats))
                .collect();
            let deployments = if deployments {
                let mut all = Vec::new();
                // In the indexer list's view, so the day's two grains describe one snapshot. The
                // view lasts five minutes, far longer than a request per indexer at this pace.
                for i in &d.indexers {
                    tokio::time::sleep(self.pace()).await;
                    let deps = self
                        .ext
                        .graphops_deployment_day(&i.indexer, date(day), &d.meta.view_token)
                        .await
                        .map_err(refused)?;
                    all.extend(deps.iter().map(|e| GatewayIndexerDay {
                        deployment: e.deployment.clone(),
                        chain: e.chain.clone().unwrap_or_default(),
                        ..graphops_row(&i.indexer, day, &e.stats)
                    }));
                }
                Some(all)
            } else {
                None
            };
            Ok(SourceDay {
                meta: graphops_meta(&d.meta, day),
                indexers,
                deployments,
            })
        })
    }
    fn documents(&self) -> BoxFuture<'_, Result<Vec<Document>, IngestError>> {
        Box::pin(async move {
            let constraints = self.ext.graphops_constraints().await.map_err(refused)?;
            let changelog = self.ext.graphops_changelog().await.map_err(refused)?;
            let json = |e: serde_json::Error| IngestError::Refused(e.to_string());
            Ok(vec![
                (
                    "constraints",
                    kittiwake_ext::gateway_qos::GRAPHOPS_QOS_API,
                    serde_json::to_value(constraints).map_err(json)?,
                ),
                (
                    "changelog",
                    kittiwake_ext::gateway_qos::GRAPHOPS_PORTAL,
                    serde_json::to_value(changelog).map_err(json)?,
                ),
            ])
        })
    }
}

/// Bumped when the Foundation figures are computed differently, to recompute the stored days.
const FOUNDATION_METRICS: &str = "oracle-lag-median-1";

/// The Foundation's gateway, from the oracle days already stored.
pub struct FoundationOracle {
    pub pool: Pool,
}

impl GatewayQosSource for FoundationOracle {
    fn gateway(&self) -> &'static str {
        FOUNDATION
    }
    fn history_days(&self) -> i64 {
        // As far back as GraphOps: the point is the comparison.
        GRAPHOPS_HISTORY_DAYS
    }
    fn deployment_days(&self) -> i64 {
        // Local rows, no requests: every day.
        GRAPHOPS_HISTORY_DAYS
    }
    fn metrics_version(&self) -> Option<&'static str> {
        Some(FOUNDATION_METRICS)
    }
    fn day(&self, day: i64, deployments: bool) -> BoxFuture<'_, Result<SourceDay, IngestError>> {
        Box::pin(async move {
            let label = |mut rows: Vec<GatewayIndexerDay>| {
                for r in &mut rows {
                    r.gateway = FOUNDATION.into();
                }
                rows
            };
            let indexers = label(kittiwake_db::foundation_oracle_day(&self.pool, day).await?);
            if indexers.is_empty() {
                return Err(IngestError::Refused(format!(
                    "no oracle day {day} in qos_indexer_day yet; ingest-qos-days writes it"
                )));
            }
            let deployments = if deployments {
                Some(label(
                    kittiwake_db::foundation_oracle_deployments(&self.pool, day).await?,
                ))
            } else {
                None
            };
            let settled = kittiwake_db::qos_day_settled(&self.pool, day).await?;
            Ok(SourceDay {
                meta: GatewayDayMeta {
                    source: "qos_indexer_day".into(),
                    metrics_version: Some(FOUNDATION_METRICS.into()),
                    // The oracle's own completeness lives in `qos_day`, as whether it settled.
                    final_: settled == Some(true),
                    ..Default::default()
                },
                indexers,
                deployments,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kittiwake_ext::gateway_qos::{IndexerPage, decode};

    const INDEXERS: &str =
        include_str!("../../ext/tests/fixtures/graphops-api-indexers-2026-12-01.json");

    fn stored(day: i64, final_: bool, deployments_read: bool) -> GatewayDay {
        GatewayDay {
            gateway: GRAPHOPS.into(),
            day,
            indexers: 1,
            deployments_read,
            meta: GatewayDayMeta {
                final_,
                ..Default::default()
            },
            fetched_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    #[test]
    fn the_gateway_table_names_exactly_the_gateways_with_a_qos_source() {
        // The job runs these two sources; a row given `qos` without one would be shown stale forever.
        let with_qos: Vec<&str> = kittiwake_read::gateways::GATEWAYS
            .iter()
            .filter(|g| g.qos.is_some())
            .map(|g| g.id)
            .collect();
        assert_eq!(with_qos, [FOUNDATION, GRAPHOPS]);
    }

    #[test]
    fn missing_and_unfinished_days_are_read_and_final_ones_are_not() {
        let today = 100;
        let days: Vec<i64> = days_to_read(today, 5, 0, None, &[])
            .into_iter()
            .map(|(d, _)| d)
            .collect();
        assert_eq!(days, vec![95, 96, 97, 98, 99]);
        let have = [
            stored(95, true, false),
            stored(96, false, false),
            stored(97, true, false),
            stored(98, true, false),
            stored(99, false, false),
        ];
        assert_eq!(
            days_to_read(today, 5, 0, None, &have),
            vec![(96, false), (99, false)]
        );
    }

    #[test]
    fn a_final_day_inside_the_deployment_window_is_read_once_more_for_its_deployments() {
        let have = [stored(98, true, false), stored(99, true, true)];
        assert_eq!(days_to_read(100, 2, 2, None, &have), vec![(98, true)]);
    }

    #[test]
    fn today_is_never_read_because_it_is_not_a_whole_day() {
        assert!(
            !days_to_read(100, 28, 7, None, &[])
                .iter()
                .any(|(d, _)| *d == 100)
        );
    }

    #[test]
    fn graphops_rows_keep_its_statistics_in_their_own_columns() {
        let page: IndexerPage = decode("indexers", INDEXERS).unwrap();
        let r = graphops_row(&page.items[0].indexer, 20_788, &page.items[0].stats);
        assert_eq!((r.attempts, r.failed), (1303.0, Some(1303.0)));
        // Nothing accepted, so no latency to show, though every failure took some time.
        assert_eq!((r.latency_p95_ms, r.latency_mean_ms), (None, None));
        assert_eq!((r.lag_p95_seconds, r.blocks_behind_mean), (Some(0.0), None));
        assert_eq!(r.failure_counts.unwrap()["http_status"], "1303");
        assert!(r.deployment.is_empty());
    }

    #[test]
    fn a_final_day_from_an_older_method_is_read_again() {
        let mut old = stored(98, true, true);
        old.meta.metrics_version = Some("before".into());
        let mut current = stored(99, true, true);
        current.meta.metrics_version = Some("now".into());
        assert_eq!(
            days_to_read(100, 2, 2, Some("now"), &[old, current]),
            vec![(98, true)]
        );
    }

    #[test]
    fn a_day_is_final_only_when_clean_and_read_after_it_settled() {
        let page: IndexerPage = decode("indexers", INDEXERS).unwrap();
        // Generated 2026-12-02 14:31, fourteen hours after 2026-12-01 ended, and clean.
        assert!(graphops_meta(&page.meta, 20_788).final_);
        // The same answer for the day it was generated in is not final.
        assert!(!graphops_meta(&page.meta, 20_789).final_);
        let mut gap = page.meta.clone();
        gap.coverage.state = "partial".into();
        let m = graphops_meta(&gap, 20_788);
        assert!(!m.final_);
        assert_eq!(m.coverage_state.as_deref(), Some("partial"));
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const INDEXERS: &str =
        include_str!("../../ext/tests/fixtures/graphops-api-indexers-2026-12-01.json");
    const DEPLOYMENTS: &str =
        include_str!("../../ext/tests/fixtures/graphops-api-deployments-2026-12-01.json");

    /// `KITTIWAKE_TEST_DATABASE_URL=postgres://… cargo test -p kittiwake-ingest -- --ignored pg_`
    #[tokio::test]
    #[ignore = "needs a Postgres"]
    async fn pg_a_failing_source_does_not_stop_the_next_and_the_run_still_fails() {
        let url =
            std::env::var("KITTIWAKE_TEST_DATABASE_URL").expect("KITTIWAKE_TEST_DATABASE_URL");
        let pool = kittiwake_db::connect(&url, 2).await.unwrap();
        kittiwake_db::ensure_gateway_qos_tables(&pool)
            .await
            .unwrap();
        kittiwake_db::ensure_qos_day_tables(&pool).await.unwrap();

        // 2026-12-01 is unix day 20788; with today the 2nd only that day is in a one-day history.
        struct OneDay(GraphOps);
        impl GatewayQosSource for OneDay {
            fn gateway(&self) -> &'static str {
                "graphops-test"
            }
            fn history_days(&self) -> i64 {
                1
            }
            fn deployment_days(&self) -> i64 {
                1
            }
            fn day(&self, day: i64, d: bool) -> BoxFuture<'_, Result<SourceDay, IngestError>> {
                self.0.day(day, d)
            }
        }
        struct Broken;
        impl GatewayQosSource for Broken {
            fn gateway(&self) -> &'static str {
                "broken-test"
            }
            fn history_days(&self) -> i64 {
                1
            }
            fn deployment_days(&self) -> i64 {
                0
            }
            fn day(&self, _: i64, _: bool) -> BoxFuture<'_, Result<SourceDay, IngestError>> {
                Box::pin(async {
                    Ok(SourceDay {
                        meta: GatewayDayMeta::default(),
                        indexers: Vec::new(),
                        deployments: None,
                    })
                })
            }
        }

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/indexers"))
            .respond_with(ResponseTemplate::new(200).set_body_string(INDEXERS))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("^/v1/indexers/0x[0-9a-f]{40}/deployments$"))
            .respond_with(ResponseTemplate::new(200).set_body_string(DEPLOYMENTS))
            .mount(&server)
            .await;
        let one = OneDay(GraphOps {
            ext: Ext::default().with_graphops_urls(server.uri(), server.uri()),
        });

        let err = ingest(&pool, &[&Broken, &one], 20_789).await.err().unwrap();
        assert!(err.to_string().contains("broken-test"), "{err}");
        assert!(!err.to_string().contains("graphops-test"), "{err}");
        let stored = kittiwake_db::gateway_network_day(&pool, 20_788)
            .await
            .unwrap();
        assert_eq!(
            stored
                .iter()
                .filter(|r| r.gateway == "graphops-test")
                .count(),
            34
        );
        assert!(!stored.iter().any(|r| r.gateway == "broken-test"));
        // The stand-in answers every indexer with the same six deployments.
        let deps = kittiwake_db::gateway_deployment_day(
            &pool,
            "0x089f78d8cf0a5ae1b7a581b1910a73f8cb3e4774",
            20_788,
        )
        .await
        .unwrap();
        assert_eq!(
            deps.iter().filter(|r| r.gateway == "graphops-test").count(),
            6
        );
        let day = kittiwake_db::gateway_days(&pool, 20_788, 20_788)
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.gateway == "graphops-test")
            .unwrap();
        assert!(day.meta.final_ && day.deployments_read);
        assert_eq!(day.meta.coverage_state.as_deref(), Some("no_known_gaps"));
    }
}
