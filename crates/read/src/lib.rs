//! The read layer: cached, coalesced, provenance-bearing reads of the nests.
//!
//! One function does the thinking ([`ReadCtx::cached`]) and the routes are thin descriptions of a
//! query and a shape. That is deliberate: freshness, readiness, coalescing and staleness labelling
//! are properties of *reading a nest*, not of any particular panel, and the previous service put
//! them at each call site where they drifted.

pub mod census;
pub mod concentration;
pub mod dips_agreements;
pub mod directory;
pub mod gateway_qos;
pub mod gateways;
pub mod graft;
pub mod grt_substreams;
pub mod indexing_status;
pub mod manifest;
pub mod naming;
pub mod network_subgraph;
pub mod preflight;
pub mod qos;
pub mod recommend;
pub mod sql;
pub mod status_probe;
pub mod sync_speed;

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use kittiwake_cache::{CachePolicy, Entry, Freshness, Store, classify};
use kittiwake_nest::{Lane, NestGate, QuerySpec};
use kittiwake_types::{ApiError, Meta, NestId, Provenance, ServedFrom};

/// What a route hands the read layer: a way to go and get the answer, once.
pub type Fetcher = Arc<
    dyn Fn(NestGate, Lane) -> BoxFuture<'static, Result<(serde_json::Value, Provenance), ApiError>>
        + Send
        + Sync,
>;

/// Everything a read needs. Cheap to clone.
#[derive(Clone)]
pub struct ReadCtx {
    pub gate: NestGate,
    pub store: Store,
    pub schema_version: u32,
    /// Absent when no database is configured, and the indexer page is then served without names.
    pub naming: Option<naming::Naming>,
    /// Absent when no Arbitrum RPC is configured. The routes that need a contract read say so
    /// rather than quietly omitting the part they could not compute.
    pub chain: Option<kittiwake_chain::Chain>,
    /// Set on the warmer's copy. See [`ReadCtx::warming`].
    warm_ahead: Option<Duration>,
    external: Arc<ExternalFlights>,
}

type ExternalFlight = Shared<BoxFuture<'static, Result<Arc<Entry>, ApiError>>>;

/// The external path's single flight and short memory of failure, as the gate keeps for a nest.
struct ExternalFlights {
    /// Each flight with its id, so a finished one clears only its own slot.
    inflight: tokio::sync::Mutex<std::collections::HashMap<String, (u64, ExternalFlight)>>,
    next_id: std::sync::atomic::AtomicU64,
    failed: moka::future::Cache<String, ApiError>,
}

impl Default for ExternalFlights {
    fn default() -> Self {
        Self::new(Duration::from_secs(5))
    }
}

impl ExternalFlights {
    fn new(failed_for: Duration) -> Self {
        Self {
            inflight: Default::default(),
            next_id: Default::default(),
            failed: moka::future::Cache::builder()
                .max_capacity(4096)
                .time_to_live(failed_for)
                .build(),
        }
    }
}

/// A source that is not a nest: it has no provenance of its own, so the age of the cache entry is
/// the whole of what we can say about how current it is. A fetch that also asks a nest runs its
/// queries on the lane it is handed: `Read` while a reader waits on a miss, `Cron` behind a stale
/// answer, as the nest path does.
pub type ExternalFetcher =
    Arc<dyn Fn(Lane) -> BoxFuture<'static, Result<serde_json::Value, ApiError>> + Send + Sync>;

/// A cached answer and the record of how it was delivered.
pub struct Read {
    pub entry: Arc<Entry>,
    pub meta: Meta,
}

impl ReadCtx {
    pub fn new(gate: NestGate, store: Store, schema_version: u32) -> Self {
        Self {
            gate,
            store,
            schema_version,
            naming: None,
            chain: None,
            warm_ahead: None,
            external: Default::default(),
        }
    }

    pub fn with_naming(mut self, naming: Option<naming::Naming>) -> Self {
        self.naming = naming;
        self
    }

    pub fn with_chain(mut self, chain: Option<kittiwake_chain::Chain>) -> Self {
        self.chain = chain;
        self
    }

    /// The warmer's copy. An entry that would expire within `ahead` is refreshed on the cron lane
    /// and waited for, so the warmer's pace is the load it adds; a younger entry is left alone.
    pub fn warming(&self, ahead: Duration) -> Self {
        Self {
            warm_ahead: Some(ahead),
            ..self.clone()
        }
    }

    /// Read one route's answer, honouring its freshness policy.
    ///
    /// The three outcomes, in the order they are checked:
    ///
    /// - **fresh in cache** — served, and the nest is not troubled at all;
    /// - **stale in cache** — served immediately *labelled stale*, with a refresh running behind
    ///   the response, because a reader who is told the age of a number can decide for themselves,
    ///   whereas one who is not has been misled;
    /// - **absent or expired** — the nest is asked, coalesced with everyone else waiting for the
    ///   same thing, after checking the nest says it is ready.
    pub async fn cached(
        &self,
        route: &'static str,
        nest: NestId,
        params: serde_json::Value,
        policy: CachePolicy,
        fetch: Fetcher,
    ) -> Result<Read, ApiError> {
        let key = kittiwake_cache::key(self.schema_version, nest.as_str(), route, &params);

        if let Some(ahead) = self.warm_ahead {
            return self.warm(key, route, nest, policy, fetch, ahead).await;
        }

        if let Some(entry) = self.store.get(&key).await {
            match classify(entry.age(), &policy) {
                Freshness::Fresh => {
                    metrics::counter!("read_cache_total", "route" => route, "outcome" => "fresh")
                        .increment(1);
                    let meta = entry.meta(ServedFrom::Cache, false);
                    return Ok(Read { entry, meta });
                }
                Freshness::Stale => {
                    metrics::counter!("read_cache_total", "route" => route, "outcome" => "stale")
                        .increment(1);
                    // Refresh behind the response, on the background lane so a revalidation can
                    // never take the permit a waiting reader needs.
                    self.spawn_refresh(key.clone(), route, nest, fetch.clone());
                    let meta = entry.meta(ServedFrom::Cache, true);
                    return Ok(Read { entry, meta });
                }
                Freshness::Expired => {
                    metrics::counter!("read_cache_total", "route" => route, "outcome" => "expired")
                        .increment(1);
                }
            }
        } else {
            metrics::counter!("read_cache_total", "route" => route, "outcome" => "miss")
                .increment(1);
        }

        let entry = self.fetch_and_store(&key, nest, fetch, Lane::Read).await?;
        let meta = entry.meta(ServedFrom::Nest, false);
        Ok(Read { entry, meta })
    }

    /// Read something that is not a nest: a price, a TVL figure.
    ///
    /// No readiness check, because there is nothing to ask; no nest provenance, because there is
    /// none to carry. The freshness rules are otherwise identical, including that a failure is
    /// reported rather than papered over with the last known value.
    pub async fn cached_external(
        &self,
        route: &'static str,
        poll: Duration,
        fresh_from: ServedFrom,
        fetch: ExternalFetcher,
    ) -> Result<Read, ApiError> {
        self.cached_external_keyed(route, route, poll, fresh_from, fetch)
            .await
    }

    /// As [`Self::cached_external`], but with a per-subject key: one entry per indexer rather than
    /// one for the whole route.
    /// `fresh_from` is where a *miss* gets its answer. A hit reports `Cache`, because it came from
    /// the cache: this path used to answer `Chain` in all three branches, so `/api/price` claimed
    /// to have just read the chain while serving a value minutes old.
    pub async fn cached_external_keyed(
        &self,
        route: &'static str,
        subject: &str,
        poll: Duration,
        fresh_from: ServedFrom,
        fetch: ExternalFetcher,
    ) -> Result<Read, ApiError> {
        let policy = CachePolicy::from_poll_interval(poll);
        let key = kittiwake_cache::key(
            self.schema_version,
            "ext",
            route,
            &serde_json::json!({ "subject": subject }),
        );

        if let Some(entry) = self.store.get(&key).await {
            match classify(entry.age(), &policy) {
                Freshness::Fresh => {
                    let meta = entry.meta(ServedFrom::Cache, false);
                    return Ok(Read { entry, meta });
                }
                Freshness::Stale => {
                    if self.external.failed.get(&key).await.is_none() {
                        drop(self.external_flight(key, fetch, Lane::Cron).await);
                    }
                    let meta = entry.meta(ServedFrom::Cache, true);
                    return Ok(Read { entry, meta });
                }
                Freshness::Expired => {}
            }
        }

        if let Some(e) = self.external.failed.get(&key).await {
            return Err(e);
        }
        let entry = self.external_flight(key, fetch, Lane::Read).await.await?;
        let meta = entry.meta(fresh_from, false);
        Ok(Read { entry, meta })
    }

    /// The one fetch in flight for `key`, started if there is none. Spawned, so it finishes and
    /// stores its answer whether or not anyone is still waiting for it.
    async fn external_flight(
        &self,
        key: String,
        fetch: ExternalFetcher,
        lane: Lane,
    ) -> ExternalFlight {
        let mut map = self.external.inflight.lock().await;
        if let Some((_, flight)) = map.get(&key) {
            return flight.clone();
        }
        let id = self
            .external
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let store = self.store.clone();
        let k = key.clone();
        // Its own task, so a panicking fetch becomes an error here rather than a dead flight.
        let handle = tokio::spawn(async move {
            let v = fetch(lane).await?;
            Ok(store.insert(k, Entry::new(v, Provenance::default())).await)
        });
        let ctx = self.clone();
        let k = key.clone();
        let flight = async move {
            let result = handle
                .await
                .unwrap_or_else(|e| Err(ApiError::Unavailable(format!("fetch task failed: {e}"))));
            if let Err(e) = &result {
                ctx.external.failed.insert(k.clone(), e.clone()).await;
            }
            let mut map = ctx.external.inflight.lock().await;
            if map.get(&k).is_some_and(|(slot, _)| *slot == id) {
                map.remove(&k);
            }
            result
        }
        .boxed()
        .shared();
        // Driven to the end by its own task, so the slot is cleared even if every caller goes away.
        tokio::spawn(flight.clone());
        map.insert(key, (id, flight.clone()));
        flight
    }

    /// The warmer's path. See [`ReadCtx::warming`].
    async fn warm(
        &self,
        key: String,
        route: &'static str,
        nest: NestId,
        policy: CachePolicy,
        fetch: Fetcher,
        ahead: Duration,
    ) -> Result<Read, ApiError> {
        if let Some(entry) = self.store.get(&key).await
            && entry.age() + ahead < policy.hard_ttl
        {
            let stale = classify(entry.age(), &policy) != Freshness::Fresh;
            let meta = entry.meta(ServedFrom::Cache, stale);
            return Ok(Read { entry, meta });
        }
        metrics::counter!("read_cache_total", "route" => route, "outcome" => "warmed").increment(1);
        let entry = self.fetch_and_store(&key, nest, fetch, Lane::Cron).await?;
        let meta = entry.meta(ServedFrom::Nest, false);
        Ok(Read { entry, meta })
    }

    fn spawn_refresh(&self, key: String, route: &'static str, nest: NestId, fetch: Fetcher) {
        let ctx = self.clone();
        tokio::spawn(async move {
            if let Err(e) = ctx.fetch_and_store(&key, nest, fetch, Lane::Cron).await {
                // A failed revalidation is not a failed request: the reader already has the stale
                // answer and was told it was stale. Worth a line, not an alarm.
                tracing::debug!(route, error = %e, "background revalidation failed");
                metrics::counter!("read_revalidate_failed_total", "route" => route).increment(1);
            }
        });
    }

    async fn fetch_and_store(
        &self,
        key: &str,
        nest: NestId,
        fetch: Fetcher,
        lane: Lane,
    ) -> Result<Arc<Entry>, ApiError> {
        // A serving route consults the nest's own judgement before answering. An archive is
        // exempt: it is stalled by construction and its provenance says where its data ends.
        if !nest.is_archival() {
            self.gate.ready(nest).await.map_err(ApiError::from)?;
        }
        let (value, provenance) = fetch(self.gate.clone(), lane).await?;
        Ok(self
            .store
            .insert(key.to_string(), Entry::new(value, provenance))
            .await)
    }
}

/// Build a fetcher that runs one query and shapes its rows.
pub fn one_query(
    nest: NestId,
    sql: String,
    timeout: Duration,
    shape: fn(&[serde_json::Value]) -> serde_json::Value,
) -> Fetcher {
    Arc::new(move |gate: NestGate, lane: Lane| {
        let sql = sql.clone();
        Box::pin(async move {
            let mut spec = QuerySpec::read(nest, sql).with_timeout(timeout);
            spec.lane = lane;
            // Coalesce on the statement itself: two routes that happen to ask the same question
            // should cost the nest one fold, not two.
            let key = format!(
                "{}:{}",
                nest.as_str(),
                blake3::hash(spec.sql.as_bytes()).to_hex()
            );
            let answer = gate
                .query_coalesced(&key, spec)
                .await
                .map_err(ApiError::from)?;
            Ok((shape(&answer.rows), answer.provenance.clone()))
        })
    })
}

pub mod disassembly;
pub mod routes;
pub mod search;
pub mod shape;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const AHEAD: Duration = Duration::from_secs(60);

    async fn ctx() -> (ReadCtx, MockServer) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ready": true, "lag_blocks": 0, "tip": 1, "last_block": 1,
                "sealed_through": 1, "stalled": false
            })))
            .mount(&server)
            .await;
        let gate = NestGate::new(kittiwake_nest::NestConfig::new(server.uri())).unwrap();
        (ReadCtx::new(gate, Store::new(64), 1), server)
    }

    /// Thirty seconds fresh and five minutes stale: five and a half minutes from fetch to expiry.
    fn policy() -> CachePolicy {
        CachePolicy::from_poll_interval(Duration::from_secs(30))
    }

    fn key() -> String {
        kittiwake_cache::key(1, NestId::Alloc.as_str(), "r", &serde_json::json!({}))
    }

    /// A read whose fetch asks nothing and records the lane it was handed.
    async fn read(ctx: &ReadCtx, lanes: &Arc<Mutex<Vec<Lane>>>) -> Read {
        let lanes = lanes.clone();
        let fetch: Fetcher = Arc::new(move |_gate, lane| {
            lanes.lock().unwrap().push(lane);
            Box::pin(async { Ok((serde_json::json!({}), Provenance::default())) })
        });
        ctx.cached("r", NestId::Alloc, serde_json::json!({}), policy(), fetch)
            .await
            .unwrap()
    }

    async fn aged(ctx: &ReadCtx, age: Duration) {
        let entry = Entry {
            fetched_at: Instant::now() - age,
            ..Entry::new(serde_json::json!({}), Provenance::default())
        };
        ctx.store.insert(key(), entry).await;
    }

    /// A fetch that panics is a failure like any other: remembered briefly, then asked again.
    #[tokio::test]
    async fn a_panicked_external_fetch_is_retried_once_its_failure_expires() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (mut ctx, _server) = ctx().await;
        ctx.external = Arc::new(ExternalFlights::new(Duration::from_millis(200)));
        let starts = Arc::new(AtomicUsize::new(0));
        let s = starts.clone();
        let fetch: ExternalFetcher = Arc::new(move |_| {
            let first = s.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                assert!(!first, "the first fetch panics");
                Ok(serde_json::json!({ "ok": true }))
            })
        });
        let ask = || {
            ctx.cached_external_keyed(
                "r",
                "s",
                Duration::from_secs(30),
                ServedFrom::Chain,
                fetch.clone(),
            )
        };

        assert!(ask().await.is_err(), "the panic is reported as a failure");
        assert!(ask().await.is_err(), "and remembered");
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(300)).await;
        let read = ask().await.expect("asked again once the failure expired");
        assert_eq!(*read.entry.value, serde_json::json!({ "ok": true }));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    /// A slow external fetch that counts how often it is started, failing while `fail` is set.
    fn counting_fetch(
        starts: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    ) -> ExternalFetcher {
        use std::sync::atomic::Ordering;
        Arc::new(move |_| {
            starts.fetch_add(1, Ordering::SeqCst);
            let fail = fail.load(Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if fail {
                    Err(ApiError::Unavailable("down".into()))
                } else {
                    Ok(serde_json::json!({}))
                }
            })
        })
    }

    #[tokio::test]
    async fn an_external_refresh_behind_a_stale_answer_runs_on_the_cron_lane() {
        let (ctx, _server) = ctx().await;
        let lanes = Arc::new(Mutex::new(Vec::new()));
        let seen = lanes.clone();
        let fetch: ExternalFetcher = Arc::new(move |lane| {
            seen.lock().unwrap().push(lane);
            Box::pin(async { Ok(serde_json::json!({})) })
        });
        let ask = || {
            ctx.cached_external_keyed(
                "r",
                "s",
                Duration::from_secs(30),
                ServedFrom::Nest,
                fetch.clone(),
            )
        };

        ask().await.unwrap();
        let key = kittiwake_cache::key(1, "ext", "r", &serde_json::json!({ "subject": "s" }));
        let entry = ctx.store.get(&key).await.unwrap();
        let stale = Entry {
            fetched_at: Instant::now() - Duration::from_secs(60),
            ..(*entry).clone()
        };
        ctx.store.insert(key, stale).await;
        assert!(ask().await.unwrap().meta.stale);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*lanes.lock().unwrap(), [Lane::Read, Lane::Cron]);
    }

    #[tokio::test]
    async fn an_external_read_is_fetched_once_however_many_ask() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (ctx, _server) = ctx().await;
        let starts = Arc::new(AtomicUsize::new(0));
        let fetch = counting_fetch(starts.clone(), Arc::new(AtomicBool::new(false)));
        let ask = || {
            ctx.cached_external_keyed(
                "r",
                "s",
                Duration::from_secs(30),
                ServedFrom::Chain,
                fetch.clone(),
            )
        };

        let cold = futures::future::join_all((0..20).map(|_| ask())).await;
        assert!(cold.iter().all(Result::is_ok));
        assert_eq!(starts.load(Ordering::SeqCst), 1, "cold");

        let key = kittiwake_cache::key(1, "ext", "r", &serde_json::json!({ "subject": "s" }));
        let entry = Entry {
            fetched_at: Instant::now() - Duration::from_secs(40),
            ..Entry::new(serde_json::json!({}), Provenance::default())
        };
        ctx.store.insert(key, entry).await;
        let stale = futures::future::join_all((0..20).map(|_| ask())).await;
        assert!(stale.iter().all(|r| r.as_ref().is_ok_and(|r| r.meta.stale)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(starts.load(Ordering::SeqCst), 2, "stale");
    }

    #[tokio::test]
    async fn a_failed_external_read_is_not_asked_again_at_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (ctx, _server) = ctx().await;
        let starts = Arc::new(AtomicUsize::new(0));
        let fetch = counting_fetch(starts.clone(), Arc::new(AtomicBool::new(true)));
        for _ in 0..3 {
            let r = ctx
                .cached_external_keyed(
                    "r",
                    "s",
                    Duration::from_secs(30),
                    ServedFrom::Chain,
                    fetch.clone(),
                )
                .await;
            assert!(r.is_err());
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_warmer_fills_a_miss_on_the_cron_lane() {
        let (ctx, _server) = ctx().await;
        let lanes = Arc::new(Mutex::new(Vec::new()));
        let warmed = read(&ctx.warming(AHEAD), &lanes).await;
        assert_eq!(warmed.meta.served_from, ServedFrom::Nest);
        assert_eq!(
            *lanes.lock().unwrap(),
            vec![Lane::Cron],
            "never the lane a reader waits in"
        );
        assert_eq!(read(&ctx, &lanes).await.meta.served_from, ServedFrom::Cache);
    }

    #[tokio::test]
    async fn the_warmer_leaves_an_entry_that_outlives_its_next_visit() {
        let (ctx, _server) = ctx().await;
        aged(&ctx, Duration::from_secs(40)).await;
        let lanes = Arc::new(Mutex::new(Vec::new()));
        let kept = read(&ctx.warming(AHEAD), &lanes).await;
        assert!(lanes.lock().unwrap().is_empty());
        assert!(kept.meta.stale, "and labels it stale");
    }

    #[tokio::test]
    async fn the_warmer_refreshes_an_entry_that_would_expire_first_and_waits_for_it() {
        let (ctx, _server) = ctx().await;
        aged(&ctx, Duration::from_secs(40)).await;
        let lanes = Arc::new(Mutex::new(Vec::new()));
        let refreshed = read(&ctx.warming(Duration::from_secs(300)), &lanes).await;
        assert_eq!(*lanes.lock().unwrap(), vec![Lane::Cron]);
        assert_eq!(refreshed.meta.served_from, ServedFrom::Nest);
        let stored = ctx.store.get(&key()).await.unwrap();
        assert!(
            stored.age() < Duration::from_secs(5),
            "refreshed before it returned"
        );
    }
}
