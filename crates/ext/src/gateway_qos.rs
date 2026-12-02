//! What the GraphOps gateway publishes about the indexers it routes to.
//!
//! The Foundation's endorsed-gateway terms require per-indexer QoS, a deploy changelog and a
//! blocklist in public. GraphOps serves the QoS, its version floor and its blocklist from a public,
//! unauthenticated JSON API (OpenAPI at `/openapi.json`). The changelog is only on its Indexer
//! Portal, a Next.js app, whose page asked for with `RSC: 1` carries the entries as JSON props; a
//! framework detail rather than a contract, so a change of shape there is an error, never an empty
//! changelog.
//!
//! Every response says how far it can be trusted: `coverage.state` (`no_known_gaps`, `partial`,
//! `unknown`) and the collection's status at its last check. Both are kept with what is stored,
//! and only a day with no known gaps and an up-to-date collection counts as final.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

pub const GRAPHOPS_QOS_API: &str = "https://subgraph-gateway-indexer-qos.graphops.xyz";
pub const GRAPHOPS_PORTAL: &str = "https://indexer-portal.graphops.xyz";
pub const ENVIRONMENT: &str = "production";
/// The API's own ceiling on a page.
pub const PAGE_SIZE: u32 = 1000;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GraphOpsError {
    /// The API answered with a problem document: `range_not_retained`, `invalid_view_token`, ...
    #[error("the GraphOps QoS API refused: {code} ({status})")]
    Problem { status: u16, code: String },
    #[error("the GraphOps {0} answer does not decode: {1}")]
    Decode(&'static str, String),
    #[error("the GraphOps portal page no longer has {0}; its shape has changed")]
    Shape(&'static str),
    #[error("GraphOps: {0}")]
    Http(String),
}

/// Counts arrive as decimal text so they survive JavaScript; a bare number must not break the read.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(try_from = "CountRepr")]
pub struct Count(pub i64);

#[derive(Deserialize)]
#[serde(untagged)]
enum CountRepr {
    S(String),
    N(i64),
}

impl TryFrom<CountRepr> for Count {
    type Error = String;
    fn try_from(c: CountRepr) -> Result<Self, String> {
        match c {
            CountRepr::N(n) => Ok(Count(n)),
            CountRepr::S(s) => s.parse().map(Count).map_err(|_| format!("count {s:?}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Quantiles {
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Distribution {
    pub count: Count,
    pub mean: Option<f64>,
    pub quantiles: Quantiles,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Latency {
    pub all_attempts: Distribution,
    pub accepted_attempts: Distribution,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Lag {
    pub distribution: Distribution,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Fees {
    pub sum: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Stats {
    pub attempts: Count,
    pub accepted: Count,
    pub failed: Count,
    pub acceptance_rate: Option<f64>,
    /// Kept as published: the keys are the API's failure classes.
    pub failure_counts: serde_json::Value,
    pub latency_ms: Latency,
    pub reported_lag_seconds: Lag,
    pub estimated_receipt_fees_grt: Fees,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Coverage {
    pub state: String,
    #[serde(default)]
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Collection {
    pub status: String,
    pub checked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Meta {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub generated_at: DateTime<Utc>,
    pub metrics_version: String,
    pub view_token: String,
    pub coverage: Coverage,
    pub collection: Collection,
}

impl Meta {
    /// Nothing known to be missing, and nothing waiting to be collected when it was checked.
    pub fn clean(&self) -> bool {
        self.coverage.state == "no_known_gaps" && self.collection.status == "up_to_date"
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct IndexerEntry {
    pub indexer: String,
    pub ens_name: Option<String>,
    pub stats: Stats,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeploymentEntry {
    pub deployment: String,
    /// Null when the observations report more than one chain label.
    pub chain: Option<String>,
    pub stats: Stats,
}

#[derive(Deserialize)]
pub struct IndexerPage {
    pub meta: Meta,
    pub items: Vec<IndexerEntry>,
    pub next_cursor: Option<String>,
}

#[derive(Deserialize)]
pub struct DeploymentPage {
    pub meta: Meta,
    pub items: Vec<DeploymentEntry>,
    pub next_cursor: Option<String>,
}

/// Every indexer over one whole UTC day, with the first page's meta.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexerDay {
    pub meta: Meta,
    pub indexers: Vec<IndexerEntry>,
}

/// What the gateway requires of an indexer now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub version: String,
    pub indexer_requirements: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Constraints {
    pub version: Version,
    /// Kept as published: the gateway has never listed a rule, so there is no shape to type yet.
    pub blocklist: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangelogEntry {
    pub id: String,
    pub effective_at: DateTime<Utc>,
    pub title: String,
    #[serde(default)]
    pub areas: Vec<String>,
    #[serde(default)]
    pub description: Vec<String>,
}

#[derive(Deserialize)]
struct ProblemDoc {
    code: String,
}

pub fn decode<T: serde::de::DeserializeOwned>(
    what: &'static str,
    body: &str,
) -> Result<T, GraphOpsError> {
    serde_json::from_str(body).map_err(|e| GraphOpsError::Decode(what, e.to_string()))
}

/// A non-2xx answer, read as the problem document the API sends.
pub fn problem(status: u16, body: &str) -> GraphOpsError {
    let code = serde_json::from_str::<ProblemDoc>(body)
        .map(|p| p.code)
        .unwrap_or_else(|_| "no problem document".into());
    GraphOpsError::Problem { status, code }
}

/// The query for one whole UTC day: aligned, `to` exclusive.
pub fn day_query(day: NaiveDate) -> Vec<(&'static str, String)> {
    let from = day.and_time(chrono::NaiveTime::MIN).and_utc();
    let to = from + chrono::Duration::days(1);
    let iso = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    vec![
        ("environment", ENVIRONMENT.into()),
        ("resolution", "1h".into()),
        ("from", iso(from)),
        ("to", iso(to)),
        ("limit", PAGE_SIZE.to_string()),
        ("sort", "id".into()),
    ]
}

#[derive(Deserialize)]
struct RawEntries {
    entries: Vec<ChangelogEntry>,
}

/// The changelog from the portal's RSC payload: the one JSON value at its only `{"entries":`.
pub fn parse_changelog(payload: &str) -> Result<Vec<ChangelogEntry>, GraphOpsError> {
    const MARKER: &str = "{\"entries\":";
    let mut hits = payload.match_indices(MARKER);
    let (at, _) = hits
        .next()
        .ok_or(GraphOpsError::Shape("the changelog entries"))?;
    if hits.next().is_some() {
        return Err(GraphOpsError::Shape("a single changelog"));
    }
    let raw: RawEntries = serde_json::Deserializer::from_str(&payload[at..])
        .into_iter()
        .next()
        .ok_or(GraphOpsError::Shape("the changelog entries"))?
        .map_err(|e| GraphOpsError::Decode("changelog", e.to_string()))?;
    if raw.entries.is_empty() {
        return Err(GraphOpsError::Shape("any changelog entries"));
    }
    Ok(raw.entries)
}
