//! The HTTP edge: what a caller sees, and what they are never allowed to see.
//!
//! Two invariants live here. Every data response carries its provenance in headers as well as the
//! body, so a consumer that only reads headers can still date the answer. And every failure is
//! told with a stable machine code and, where the nest gave one, the nest's own reason — never a
//! blank 500 and never another source's data wearing this route's name.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

pub mod discord;
pub mod extract;
pub mod handlers;
pub mod openapi;
pub mod telegram;

use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use extract::Json;
use governor::clock::{Clock, DefaultClock};
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use kittiwake_read::ReadCtx;
use kittiwake_types::{ApiError, Meta, NestId};

pub(crate) type Limiter = RateLimiter<IpAddr, DefaultKeyedStateStore<IpAddr>, DefaultClock>;

/// One budget class. Separate limiters rather than one shared: a crawler exhausting the public SQL
/// budget must not also lock the dashboard's own reads out.
pub struct Limits {
    pub sql: Limiter,
    pub read: Limiter,
    pub mutation: Limiter,
    /// Support reports land in a chat a person reads, so the read budget is far too generous.
    pub report: Limiter,
    /// graph-cli's IPFS uploads, per deploy key: one `add` per file, sent at once and never retried,
    /// so the burst holds a few hundred files and a runaway client then gets five a second.
    pub deploy: RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>,
    /// The Dock's mutation budget again, keyed by the session's address, so one wallet's budget
    /// does not grow with the addresses it calls from.
    pub session_mutation: RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>,
    pub exempt: Vec<IpAddr>,
}

impl Limits {
    pub fn new(
        sql_per_min: u32,
        read_per_min: u32,
        mutation_per_min: u32,
        exempt: Vec<IpAddr>,
    ) -> Self {
        // Burst is clamped to the per-minute budget. Left unclamped, a generous burst silently
        // overrides a tight quota - a 3/min limit with a burst of 40 admits 40 callers in one
        // second, which is not a limit at all, and reads as working right up until it matters.
        let q = |n: u32, burst: u32| {
            let n = n.max(1);
            Quota::per_minute(NonZeroU32::new(n).unwrap())
                .allow_burst(NonZeroU32::new(burst.clamp(1, n)).unwrap())
        };
        Self {
            sql: RateLimiter::keyed(q(sql_per_min, 5)),
            read: RateLimiter::keyed(q(read_per_min, 40)),
            mutation: RateLimiter::keyed(q(mutation_per_min, 10)),
            session_mutation: RateLimiter::keyed(q(mutation_per_min, 10)),
            report: RateLimiter::keyed(
                Quota::per_hour(NonZeroU32::new(6).unwrap())
                    .allow_burst(NonZeroU32::new(3).unwrap()),
            ),
            deploy: RateLimiter::keyed(
                Quota::per_minute(NonZeroU32::new(300).unwrap())
                    .allow_burst(NonZeroU32::new(300).unwrap()),
            ),
            exempt,
        }
    }

    /// Which of the budgets a limiter is, for the label on the refusal counter.
    fn budget_name(&self, limiter: &Limiter) -> &'static str {
        if std::ptr::eq(limiter, &self.sql) {
            "sql"
        } else if std::ptr::eq(limiter, &self.read) {
            "read"
        } else if std::ptr::eq(limiter, &self.mutation) {
            "mutation"
        } else if std::ptr::eq(limiter, &self.report) {
            "report"
        } else {
            "other"
        }
    }

    pub(crate) fn check(&self, limiter: &Limiter, ip: IpAddr) -> Result<(), ApiError> {
        if self.exempt.contains(&ip) {
            return Ok(());
        }
        limiter
            .check_key(&bucket(ip))
            .map_err(|n| refused(n, self.budget_name(limiter)))
    }

    /// As [`Self::check`], spending `n` from the budget at once, or nothing.
    pub(crate) fn check_n(&self, limiter: &Limiter, ip: IpAddr, n: u32) -> Result<(), ApiError> {
        if self.exempt.contains(&ip) {
            return Ok(());
        }
        let n = NonZeroU32::new(n.max(1)).expect("at least one");
        match limiter.check_key_n(&bucket(ip), n) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(not_until)) => Err(refused(not_until, self.budget_name(limiter))),
            // More than the budget's burst can ever hold: no wait would make room for it.
            Err(_) => Err(ApiError::BadRequest(
                "the request costs more than this budget allows at once".into(),
            )),
        }
    }

    /// Spend from a deploy key's upload budget, keyed by the key's hash.
    pub(crate) fn check_deploy_key(&self, key_hash: &str) -> Result<(), ApiError> {
        self.deploy
            .check_key(&key_hash.to_string())
            .map_err(|n| refused(n, "deploy"))
    }

    /// Spend from a signed-in address's mutation budget.
    pub(crate) fn check_session(&self, address: &str) -> Result<(), ApiError> {
        self.session_mutation
            .check_key(&address.to_string())
            .map_err(|n| refused(n, "session"))
    }

    /// Drop the state of callers who have not been seen recently, so a long uptime against a wide
    /// range of source addresses cannot grow the keyed state without bound.
    pub fn sweep(&self) {
        self.sql.retain_recent();
        self.read.retain_recent();
        self.mutation.retain_recent();
        self.report.retain_recent();
        self.deploy.retain_recent();
        self.session_mutation.retain_recent();
    }
}

fn refused(
    not_until: governor::NotUntil<<DefaultClock as Clock>::Instant>,
    budget: &'static str,
) -> ApiError {
    metrics::counter!("rate_limited_total", "budget" => budget).increment(1);
    ApiError::RateLimited {
        retry_after: not_until
            .wait_time_from(DefaultClock::default().now())
            .as_secs()
            .max(1),
    }
}

/// The key a caller is budgeted under. An IPv6 host is routinely handed a whole /64, so each of its
/// addresses is the same caller. An address that carries an IPv4 one (mapped, 6to4, Teredo, NAT64)
/// is that IPv4 caller, since a single IPv4 address owns the whole of its 6to4 /48.
fn bucket(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else {
        return ip;
    };
    let bits = u128::from(v6);
    let embedded = if let Some(v4) = v6.to_ipv4_mapped() {
        Some(v4)
    } else if bits >> 112 == 0x2002 {
        Some(Ipv4Addr::from((bits >> 80) as u32))
    } else if bits >> 96 == 0x2001_0000 {
        // Teredo carries the client's public address inverted in its last 32 bits.
        Some(Ipv4Addr::from(!(bits as u32)))
    } else if bits >> 32 == 0x0064_ff9b_0000_0000_0000_0000 {
        Some(Ipv4Addr::from(bits as u32))
    } else {
        None
    };
    match embedded {
        Some(v4) => IpAddr::V4(v4),
        None => IpAddr::V6((bits & !u128::from(u64::MAX)).into()),
    }
}

#[derive(Clone)]
pub struct AppState {
    pub read: ReadCtx,
    pub ext: kittiwake_ext::Ext,
    /// The last probe of each indexer's own status endpoint, for `/api/indexer-status`.
    pub probes: kittiwake_read::status_probe::StatusProbes,
    /// Deployment signal and stake, shared by every subgraph search.
    pub search_figures: kittiwake_read::search::Figures,
    pub ipfs: kittiwake_ext::Ipfs,
    /// Present only when the Dock has its independently managed session secret.
    pub studio: Option<Studio>,
    /// Foghorn's API base, for the QoS proxy. Absent means that route answers 503.
    pub foghorn_api_url: Option<Arc<str>>,
    /// Edge & Node's QoS oracle subgraph. Absent means `/api/qos/oracle` answers 503.
    pub network_subgraph: Option<Arc<kittiwake_config::SubgraphSettings>>,
    pub substreams_mainnet: Option<kittiwake_ext::substreams::Substreams>,
    pub indexer_agent: Option<kittiwake_config::IndexerAgentSettings>,
    /// The key SQL receipts are signed with. Absent means this deployment issues none.
    pub receipt_key: Option<Arc<ed25519_dalek::SigningKey>>,
    /// The escrow-funded payer a serving probe signs with. Absent means probes go out unpaid and
    /// an indexer that wants a receipt is reported as unverified rather than as broken.
    pub tap_payer: Option<Arc<kittiwake_chain::tap::Payer>>,
    /// The secret the edge proxy presents. Absent means no request is ever trusted to name a client
    /// other than the one that connected - safe, and wrong once traffic arrives through Vercel.
    pub edge_secret: Option<Arc<str>>,
    /// Absent when no Arbitrum RPC is configured; the routes that need it say so rather than
    /// silently returning nothing.
    pub chain: Option<kittiwake_chain::Chain>,
    /// Absent when no database is configured; the routes that need one say so.
    pub pool: Option<kittiwake_db::Pool>,
    /// Browser origins allowed to call this API directly. Absent means no CORS headers at all.
    pub cors_origins: Option<Arc<Vec<String>>>,
    /// `prefix|suffix` shapes, for hosts that cannot be named in advance. See `matches_pattern`.
    pub cors_patterns: Option<Arc<Vec<String>>>,
    pub limits: Arc<Limits>,
    pub started: std::time::Instant,
    pub telegram: Option<Arc<kittiwake_config::TelegramSettings>>,
    /// `(name, subgraph id)` for `/api/core-subgraphs`, in the order shown.
    pub core_subgraphs: Arc<Vec<(String, String)>>,
    health: Arc<HealthMemo<DbHealth>>,
}

#[derive(Clone)]
pub struct Studio {
    pub secret: kittiwake_dock::Secret,
    pub bounty_board_address: Option<String>,
    pub spent_nonces: kittiwake_dock::SpentNonces,
}

impl AppState {
    /// Allow these browser origins to call the API directly. Absent, or empty, means none may.
    pub fn with_cors(
        mut self,
        origins: Option<Vec<String>>,
        patterns: Option<Vec<String>>,
    ) -> Self {
        self.cors_origins = origins.filter(|o| !o.is_empty()).map(Arc::new);
        self.cors_patterns = patterns.filter(|p| !p.is_empty()).map(Arc::new);
        self
    }

    pub fn with_network_subgraph(mut self, s: Option<kittiwake_config::SubgraphSettings>) -> Self {
        self.network_subgraph = s.map(Arc::new);
        self
    }

    pub fn with_substreams_mainnet(
        mut self,
        settings: Option<&kittiwake_config::SubstreamsSettings>,
    ) -> Self {
        self.substreams_mainnet =
            settings.map(|s| kittiwake_ext::substreams::Substreams::new(&s.url, &s.api_key));
        self
    }

    pub fn with_github_token(mut self, token: Option<String>) -> Self {
        self.ext = self.ext.with_github_token(token);
        self
    }

    pub fn with_telegram(mut self, t: Option<kittiwake_config::TelegramSettings>) -> Self {
        self.telegram = t.map(Arc::new);
        self
    }

    pub fn with_core_subgraphs(mut self, list: &[kittiwake_config::CoreSubgraph]) -> Self {
        self.core_subgraphs = Arc::new(
            list.iter()
                .map(|c| (c.name.clone(), c.subgraph_id.clone()))
                .collect(),
        );
        self
    }
}

/// The client's address.
///
/// `X-Forwarded-For` is honoured **only** when the immediate peer is loopback, which is the only
/// case where the header was written by our own Caddy rather than by the caller. Trusting it
/// unconditionally would let anyone choose their own rate-limit bucket.
/// The header the edge proxy proves itself with.
pub const EDGE_HEADER: &str = "x-lodestar-edge";

/// The header the edge proxy names the real client in.
///
/// A header of our own rather than `X-Forwarded-For`, and the reason is Caddy. Caddy **replaces**
/// the forwarded chain with its own peer unless that peer is in `trusted_proxies`, which is correct
/// of it - preserving an arbitrary caller's chain is how spoofing works - but it means the browser
/// address the edge put there never survives the hop. The alternative was to maintain a list of
/// Vercel's egress ranges in the Caddyfile and keep it current, which is a list that goes stale
/// silently. A header Caddy does not manage is simply passed through untouched.
pub const CLIENT_HEADER: &str = "x-lodestar-client";

pub(crate) fn client_ip(
    peer: SocketAddr,
    headers: &HeaderMap,
    edge_secret: Option<&str>,
) -> IpAddr {
    let peer_ip = peer.ip();

    // A direct connection. Nothing in front, so the peer is the caller and no header is worth
    // reading.
    if !peer_ip.is_loopback() {
        return peer_ip;
    }

    // Behind Caddy. Two questions, and conflating them is what made every visitor share one
    // rate-limit bucket: *who connected to Caddy*, which Caddy tells us and nobody else can forge,
    // and *who the browser was*, which only something upstream of Caddy knows.
    let caddys_peer = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        // Caddy appends its own peer to the forwarded chain, so the rightmost entry says the same
        // thing. A fallback for a proxy that sets one and not the other.
        .or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit(',').next())
                .and_then(|v| v.trim().parse::<IpAddr>().ok())
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));

    // The edge names the real browser in `X-Lodestar-Client` - and so could anyone else, since it
    // is just a header. It is only worth reading when the request provably came through our own
    // edge, which is what the secret establishes. Without it, every visitor arrives wearing the
    // edge's address and 120 requests a minute is the whole world's budget.
    let Some(secret) = edge_secret else {
        return caddys_peer;
    };
    let presented = headers.get(EDGE_HEADER).and_then(|v| v.to_str().ok());
    let Some(presented) = presented else {
        return caddys_peer;
    };
    // Constant time. A byte-at-a-time comparison of a shared secret is a few thousand requests away
    // from being no secret at all.
    let ok: bool = <subtle::Choice as Into<bool>>::into(subtle::ConstantTimeEq::ct_eq(
        presented.as_bytes(),
        secret.as_bytes(),
    ));
    if presented.len() != secret.len() || !ok {
        return caddys_peer;
    }

    headers
        .get(CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        // The edge proved itself but named nobody. Its own address is the honest answer.
        .unwrap_or(caddys_peer)
}

impl IntoResponse for ErrorResponse {
    fn into_response(self) -> Response {
        let e = self.0;
        let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut body = serde_json::json!({ "error": e.code(), "message": e.to_string() });

        // The nest's own diagnosis travels to the caller: "delegation data is three weeks behind"
        // is a useful thing for a panel to render, where a bare 503 is not.
        if let ApiError::NestUnready {
            reason,
            lag_blocks,
            sealed_through,
        } = &e
        {
            body["reason"] = serde_json::json!(reason);
            body["lag_blocks"] = serde_json::json!(lag_blocks);
            body["sealed_through"] = serde_json::json!(sealed_through);
        }

        let mut resp = (status, axum::Json(body)).into_response();
        if let Some(secs) = e.retry_after()
            && let Ok(v) = HeaderValue::from_str(&secs.to_string())
        {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        no_store(resp.headers_mut());
        resp
    }
}

/// One log line and one histogram sample per request.
///
/// Labelled by the route template (`/api/indexer/{address}`), never the path asked, so the series
/// count is bounded by the router and no address reaches a label or a log line. A path the router
/// did not match is `unmatched`.
async fn observe(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("unmatched", |m| m.as_str())
        .to_string();
    let resp = next.run(req).await;
    let elapsed = started.elapsed();
    let status = resp.status().as_u16();
    metrics::histogram!(
        "http_request_duration_seconds",
        "route" => route.clone(),
        "method" => method.to_string(),
        "status" => status.to_string(),
    )
    .record(elapsed.as_secs_f64());
    // The probes run every few seconds and would drown the lines worth reading.
    if matches!(route.as_str(), "/health" | "/ready" | "/api/health") {
        return resp;
    }
    tracing::info!(
        %method,
        route = %route,
        status,
        latency_ms = elapsed.as_millis() as u64,
        "request"
    );
    resp
}

/// An unknown path, in the envelope every other error uses.
async fn not_found() -> ErrorResponse {
    ApiError::NotFound.into()
}

/// A known path asked with a method it does not bind. `Allow` is added by the router itself.
async fn method_not_allowed() -> Response {
    let mut resp = (
        StatusCode::METHOD_NOT_ALLOWED,
        axum::Json(serde_json::json!({
            "error": "method_not_allowed",
            "message": "method not allowed",
        })),
    )
        .into_response();
    no_store(resp.headers_mut());
    resp
}

/// Wrapper so `ApiError` can implement `IntoResponse` without owning an axum dependency in types.
pub struct ErrorResponse(pub ApiError);

impl From<ApiError> for ErrorResponse {
    fn from(e: ApiError) -> Self {
        ErrorResponse(e)
    }
}

/// Vercel's CDN caches rewritten external origins by upstream `Cache-Control` since April 2026.
/// Every data route must therefore say `no-store`, or the edge will hold protocol figures past
/// their freshness budget and our whole staleness model is decided by somebody else's cache.
pub(crate) fn no_store(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

pub(crate) fn provenance_headers(headers: &mut HeaderMap, meta: &Meta) {
    let set = |h: &mut HeaderMap, k: &'static str, v: String| {
        if let Ok(val) = HeaderValue::from_str(&v) {
            h.insert(k, val);
        }
    };
    set(
        headers,
        "x-kittiwake-served-from",
        meta.served_from.as_str().to_string(),
    );
    set(headers, "x-kittiwake-stale", meta.stale.to_string());
    set(headers, "x-kittiwake-age", meta.age_seconds.to_string());
    if let Some(as_of) = meta.provenance.as_of {
        set(headers, "x-kittiwake-as-of", as_of.to_string());
    }
    if let Some(sealed) = meta.provenance.sealed_through {
        set(headers, "x-kittiwake-sealed-through", sealed.to_string());
    }
    if meta.provenance.degraded {
        set(headers, "x-kittiwake-degraded", "true".to_string());
    }
}

/// Wrap a cached read as the response every data route returns.
pub(crate) fn envelope(read: kittiwake_read::Read) -> Response {
    let body = serde_json::json!({
        "data": &*read.entry.value,
        // The incumbent carries this and some consumers read it. Cheap, and true.
        "source": "nuthatch",
        "provenance": &read.meta,
    });
    let mut resp = axum::Json(body).into_response();
    provenance_headers(resp.headers_mut(), &read.meta);
    no_store(resp.headers_mut());
    resp
}

/// For the routes whose payload sits at the root rather than under `data`.
///
/// `/api/price` answers `{price, change24h}` and nothing else. Wrapping it would be tidier and
/// would break every caller, so the shape the callers already parse wins.
pub(crate) fn envelope_root(read: kittiwake_read::Read) -> Response {
    let mut body = match &*read.entry.value {
        serde_json::Value::Object(map) => map.clone(),
        other => {
            let mut m = serde_json::Map::new();
            m.insert("data".into(), other.clone());
            m
        }
    };
    body.insert(
        "provenance".into(),
        serde_json::to_value(&read.meta).unwrap_or_default(),
    );
    let mut resp = axum::Json(serde_json::Value::Object(body)).into_response();
    provenance_headers(resp.headers_mut(), &read.meta);
    no_store(resp.headers_mut());
    resp
}

/// The playground's catalogue: what may be asked, and what is actually there.
///
/// The labels, descriptions and samples are static and come straight from the source. Only the
/// schema is fetched, because only the schema can be out of date: baking the static half into a
/// cache means a deploy that fixes a wrong sample does not take effect for five minutes, and
/// nothing on the page says why.
///
/// A dataset whose nest cannot be reached stays in the list with `available: false` and no tables,
/// rather than vanishing. A dataset that disappears reads as one that never existed, and the
/// visitor goes looking for what they did wrong.
async fn get_sql_catalog(State(st): State<AppState>) -> Response {
    let fetched = futures::future::join_all(kittiwake_sqlplay::DATASETS.iter().map(|d| {
        let gate = st.read.gate.clone();
        async move { (d.id, gate.tables(d.nest).await) }
    }))
    .await;

    let datasets: Vec<serde_json::Value> = kittiwake_sqlplay::DATASETS
        .iter()
        .map(|d| {
            let tables = fetched
                .iter()
                .find(|(id, _)| *id == d.id)
                .and_then(|(_, r)| r.as_ref().ok());
            let tables: Vec<serde_json::Value> = tables
                .map(|ts| ts.iter().map(sql_table).collect())
                .unwrap_or_default();
            serde_json::json!({
                "id": d.id, "label": d.label, "chain": d.chain,
                "description": d.description, "archival": d.archival,
                "sample": d.sample,
                "available": !tables.is_empty(),
                "tableCount": tables.len(),
                "tables": tables,
            })
        })
        .collect();

    // The surface as a whole is available if anything on it is. All five dark means the origin is
    // gone rather than one nest being down, and the page should say so once instead of five times.
    let available = datasets
        .iter()
        .any(|d| d["available"].as_bool().unwrap_or(false));

    let mut resp = axum::Json(serde_json::json!({ "available": available, "datasets": datasets }))
        .into_response();
    no_store(resp.headers_mut());
    resp
}

/// One table as the catalogue lists it.
///
/// `sol_type` is the Solidity type where the nest decoded one and the literal string `implicit`
/// where it did not - a block number, a log index, the things the nest adds rather than decodes. In
/// that case the storage type is the honest answer, and printing "implicit" would tell a reader
/// nothing they can write a query against.
fn sql_table(t: &serde_json::Value) -> serde_json::Value {
    let columns: Vec<serde_json::Value> = t
        .get("columns")
        .and_then(|c| c.as_array())
        .map(|cs| {
            cs.iter()
                .map(|c| {
                    let sol = c.get("sol_type").and_then(|v| v.as_str()).unwrap_or("");
                    let ty = if sol == "implicit" {
                        c.get("storage").and_then(|v| v.as_str()).unwrap_or("")
                    } else {
                        sol
                    };
                    serde_json::json!({
                        "name": c.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        "type": ty,
                        "indexed": c.get("indexed").and_then(|v| v.as_bool()).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "name": t.get("table").and_then(|v| v.as_str()).unwrap_or(""),
        "alias": t.get("alias").and_then(|v| v.as_str()).unwrap_or(""),
        "event": t.get("event").and_then(|v| v.as_str()).unwrap_or(""),
        "columns": columns,
    })
}

#[derive(serde::Deserialize)]
pub struct SqlQuery {
    dataset: String,
    q: String,
}

async fn post_sql_query(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<SqlQuery>,
) -> Result<Response, ErrorResponse> {
    st.limits.check(
        &st.limits.sql,
        client_ip(peer, &headers, st.edge_secret.as_deref()),
    )?;

    let dataset = kittiwake_sqlplay::find_dataset(&body.dataset)
        .ok_or_else(|| ApiError::BadRequest(format!("unknown dataset {:?}", body.dataset)))?;
    kittiwake_sqlplay::screen(&body.q).map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // The caller is answered after six seconds; a query that cannot answer in six wants a WHERE
    // clause. The nest runs it for up to its own thirty regardless, and the gate holds its permit
    // for that long.
    let mut spec = kittiwake_nest::QuerySpec::read(dataset.nest, body.q.clone())
        .with_timeout(Duration::from_secs(6));
    spec.lane = kittiwake_nest::Lane::Public;
    let answer = st.read.gate.query(&spec).await.map_err(ApiError::from)?;

    let meta = Meta {
        provenance: answer.provenance.clone(),
        served_from: kittiwake_types::ServedFrom::Nest,
        stale: false,
        age_seconds: 0,
    };
    let mut resp = axum::Json(serde_json::json!({
        "data": { "rows": answer.rows, "count": answer.count },
        "provenance": &meta,
    }))
    .into_response();
    provenance_headers(resp.headers_mut(), &meta);
    no_store(resp.headers_mut());
    Ok(resp)
}

/// `GET /api/sql/named`: what may be asked.
///
/// The statement is returned beside the name, deliberately. A name is stable and a statement is
/// what the nest actually answered, and a receipt over an answer wants the second.
async fn get_sql_named() -> Response {
    axum::Json(serde_json::json!({
        "queries": kittiwake_sqlplay::named::NAMED_QUERIES,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct NamedCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: serde_json::Map<String, serde_json::Value>,
}

/// `POST /api/sql/named`: ask one of them.
///
/// The caller sends a name and typed arguments, never SQL. That is the whole difference between
/// this and `/api/sql/query`: the free-form tier bounds the cost of a question, and this one bounds
/// which questions exist. #19
async fn post_sql_named(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<NamedCall>,
) -> Result<Response, ErrorResponse> {
    st.limits.check(
        &st.limits.sql,
        client_ip(peer, &headers, st.edge_secret.as_deref()),
    )?;

    // Errors as prompts. A refusal that only says "no" leaves a caller guessing, and guessing at an
    // endpoint is how you get a thousand probing requests.
    let Some(query) = kittiwake_sqlplay::named::find_named_query(&body.name) else {
        let allowed: Vec<&str> = kittiwake_sqlplay::named::NAMED_QUERIES
            .iter()
            .map(|q| q.name)
            .collect();
        return Err(ApiError::BadRequest(format!(
            "no query named {:?}; allowed: {}",
            body.name,
            allowed.join(", ")
        ))
        .into());
    };

    let sql = kittiwake_sqlplay::named::render(query, &body.args)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // A declared query naming a dataset nobody exposes is our bug rather than the caller's, and a
    // test asserts it cannot happen - so this arm is a 500 and says so plainly.
    let dataset = kittiwake_sqlplay::find_dataset(query.dataset).ok_or_else(|| {
        tracing::error!(
            query = query.name,
            dataset = query.dataset,
            "named query targets an unknown dataset"
        );
        ApiError::Internal("this query is misconfigured".into())
    })?;

    let mut spec = kittiwake_nest::QuerySpec::read(dataset.nest, sql.clone())
        .with_timeout(Duration::from_secs(6));
    spec.lane = kittiwake_nest::Lane::Public;
    let answer = st.read.gate.query(&spec).await.map_err(ApiError::from)?;

    let meta = Meta {
        provenance: answer.provenance.clone(),
        served_from: kittiwake_types::ServedFrom::Nest,
        stale: false,
        age_seconds: 0,
    };
    let mut resp = axum::Json(serde_json::json!({
        "query": query.name,
        "dataset": dataset.id,
        // Returned so the caller can see exactly what was run, and so a receipt over this answer
        // can record the statement rather than only the name.
        "sql": sql,
        "count": answer.count,
        "rows": answer.rows,
        "provenance": &meta,
    }))
    .into_response();
    provenance_headers(resp.headers_mut(), &meta);
    no_store(resp.headers_mut());
    Ok(resp)
}

/// `POST /api/sql/receipt`: a declared query, answered and signed.
///
/// Named queries only. A receipt over arbitrary SQL attests to an answer nobody can agree the
/// question for; a declared one pinned to a block means the same thing to both parties next year,
/// which is the reason the named tier exists. #19
async fn post_sql_receipt(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<NamedCall>,
) -> Result<Response, ErrorResponse> {
    st.limits.check(
        &st.limits.sql,
        client_ip(peer, &headers, st.edge_secret.as_deref()),
    )?;

    let Some(key) = st.receipt_key.clone() else {
        return Err(ApiError::Unavailable(
            "this deployment does not issue receipts; sign the answer yourself with `tattler \
             attest-named` and your own key"
                .into(),
        )
        .into());
    };

    let Some(query) = kittiwake_sqlplay::named::find_named_query(&body.name) else {
        let allowed: Vec<&str> = kittiwake_sqlplay::named::NAMED_QUERIES
            .iter()
            .map(|q| q.name)
            .collect();
        return Err(ApiError::BadRequest(format!(
            "receipts are issued for declared queries only; allowed: {}",
            allowed.join(", ")
        ))
        .into());
    };

    let sql = kittiwake_sqlplay::named::render(query, &body.args)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let dataset = kittiwake_sqlplay::find_dataset(query.dataset).ok_or_else(|| {
        tracing::error!(
            query = query.name,
            dataset = query.dataset,
            "named query targets an unknown dataset"
        );
        ApiError::Internal("this query is misconfigured".into())
    })?;

    // The block the answer is pinned to has to come from the caller's own argument. Reading it off
    // the nest's tip instead would pin the receipt to whatever the tip happened to be, which is the
    // one thing a replaying verifier cannot reproduce.
    let as_of_block = receipt_pin(&body.args).ok_or_else(|| {
        ApiError::BadRequest(
            "this query has no `before_block` argument to pin the answer to".into(),
        )
    })?;

    let mut spec = kittiwake_nest::QuerySpec::read(dataset.nest, sql.clone())
        .with_timeout(Duration::from_secs(6));
    spec.lane = kittiwake_nest::Lane::Public;
    let answer = st.read.gate.query(&spec).await.map_err(ApiError::from)?;

    // A truncated or degraded answer is not the answer. Signing one puts our name on a partial
    // result presented as complete, which is the single thing a receipt must never do.
    if answer.provenance.truncated || answer.provenance.degraded {
        return Err(ApiError::BadRequest(
            "the answer was truncated or served from a degraded set of tables, so it will not be \
             signed; narrow the query"
                .into(),
        )
        .into());
    }
    let Some(sealed_through) = answer.provenance.sealed_through.filter(|s| *s >= 0) else {
        return Err(ApiError::Unavailable(
            "the nest reported no sealed_through, so reproducibility cannot be established".into(),
        )
        .into());
    };

    let rows = answer.rows.clone();
    let receipt_body = receipt_body(
        &rows,
        &answer.provenance,
        dataset.id,
        sql,
        as_of_block,
        sealed_through as u64,
        query.name,
        &body.args,
    )
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    // `issue` refuses rather than signs when the body and the rows disagree, or when the answer
    // leaned on unsealed tip data. Either is our fault and neither is the caller's.
    let receipt =
        tattler::issue(receipt_body, rows, &key).map_err(|e| ApiError::Internal(e.to_string()))?;

    let mut resp = axum::Json(receipt).into_response();
    no_store(resp.headers_mut());
    Ok(resp)
}

/// The receipt body, assembled from one answer.
///
/// Separated from the handler so a test can build the same body and hand it to tattler's own
/// verifier. A receipt this service issues that tattler will not verify is worse than no receipt,
/// and nothing about the handler's shape would reveal it.
#[allow(clippy::too_many_arguments)]
fn receipt_body(
    rows: &[serde_json::Value],
    provenance: &kittiwake_types::Provenance,
    dataset: &str,
    sql: String,
    as_of_block: u64,
    sealed_through: u64,
    query_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<tattler::Body> {
    Ok(tattler::Body {
        nid: provenance.nid.clone(),
        dataset: dataset.to_string(),
        query: sql,
        as_of_block,
        sealed_through,
        registry_hash: provenance.registry_hash.clone(),
        result_hash: tattler::result_hash(rows)?,
        row_count: rows.len(),
        issued_at: chrono::Utc::now().to_rfc3339(),
        query_name: Some(query_name.to_string()),
        query_args: Some(receipt_args(args)),
        merkle_root: None,
    })
}

/// The block a receipt is pinned to, from the argument that named it.
fn receipt_pin(args: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    match args.get("before_block")? {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The arguments as the receipt records them: every value as text, sorted by key, so two identical
/// questions serialise identically and therefore sign identically.
fn receipt_args(
    args: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, String> {
    args.iter()
        .map(|(k, v)| {
            let text = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), text)
        })
        .collect()
}

/// `GET /openapi.json`: the API described on its own terms.
///
/// Deliberately outside `/api/`, so it is not itself an entry in the document it serves and does
/// not need a summary describing the thing you are already reading.
async fn get_openapi() -> Response {
    let mut resp = axum::Json(openapi::document(env!("CARGO_PKG_VERSION"))).into_response();
    // Generated from the router at compile time, so it is exactly as fresh as the binary and there
    // is nothing for a cache to get wrong.
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("public, max-age=300"),
    );
    resp
}

/// Liveness: is this process answering. Deliberately says nothing about the nests, because a
/// process that is up and a service that is correct are different questions.
/// Whether this service is well, and if not, which part of it is not.
///
/// It used to answer `ok: true` unconditionally, which meant that on 2026-09-10 the only thing
/// able to notice five ingest jobs failing every run for six and a half hours was a staleness
/// threshold on the other side of the internet. A process that cannot report its own faults leaves
/// that job to whoever happens to read a graph.
///
/// Two faults it can now name. A schema gap is knowable at boot and in milliseconds: the binary
/// declares the columns it needs and the database either has them or does not. A job failing every
/// run is knowable from `cron_runs`, which has recorded every one of them all along.
///
/// `ok` is false when either is present, so anything already watching this endpoint inherits both
/// without being told about them.
/// What both health surfaces look at. Returns `ok`, the detail behind it, and the Postgres probe.
async fn assess_health(
    st: &AppState,
) -> (
    bool,
    serde_json::Map<String, serde_json::Value>,
    Option<PgProbe>,
) {
    let mut body = serde_json::Map::new();
    body.insert(
        "uptime_seconds".into(),
        st.started.elapsed().as_secs().into(),
    );
    body.insert("cached_entries".into(), st.read.store.entry_count().into());

    let Some(pool) = st.pool.as_ref() else {
        // Read-only against the nests, with no Postgres configured. Neither check applies, and
        // saying so is better than reporting a clean bill nothing looked for.
        body.insert("database".into(), serde_json::json!("not configured"));
        return (true, body, None);
    };
    let db = st
        .health
        .get_or_refresh(HEALTH_FRESH_FOR, || db_health(st, pool))
        .await;
    body.extend(db.detail);
    (db.ok, body, Some(db.postgres))
}

/// How long one assessment of Postgres answers every health probe. It is several queries, and the
/// endpoints are polled by anything that likes.
const HEALTH_FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
struct PgProbe {
    up: bool,
    latency_ms: u64,
    error: Option<String>,
}

#[derive(Clone)]
struct DbHealth {
    ok: bool,
    detail: serde_json::Map<String, serde_json::Value>,
    postgres: PgProbe,
}

/// The last health assessment and when it was made. Callers that arrive while one is being made
/// wait for it rather than starting their own.
struct HealthMemo<T>(tokio::sync::Mutex<Option<(std::time::Instant, T)>>);

impl<T: Clone> HealthMemo<T> {
    fn new() -> Self {
        Self(tokio::sync::Mutex::new(None))
    }

    async fn get_or_refresh<F: std::future::Future<Output = T>>(
        &self,
        fresh_for: std::time::Duration,
        refresh: impl FnOnce() -> F,
    ) -> T {
        let mut slot = self.0.lock().await;
        if let Some((at, value)) = slot.as_ref()
            && at.elapsed() < fresh_for
        {
            return value.clone();
        }
        let value = refresh().await;
        *slot = Some((std::time::Instant::now(), value.clone()));
        value
    }
}

/// The Postgres half of [`assess_health`].
async fn db_health(st: &AppState, pool: &kittiwake_db::Pool) -> DbHealth {
    let mut body = serde_json::Map::new();
    let mut ok = true;

    match kittiwake_db::schema_gaps(pool).await {
        Ok(gaps) => {
            if !gaps.is_empty() {
                ok = false;
            }
            body.insert("schema_gaps".into(), serde_json::json!(gaps));
        }
        Err(e) => {
            ok = false;
            body.insert(
                "schema_gaps".into(),
                serde_json::json!({ "error": e.to_string() }),
            );
        }
    }

    // A scheduled job that has stopped firing writes nothing, so `failing_jobs` cannot see
    // it. The periods come from the scheduler that is running in this process rather than
    // from a list kept beside it.
    let scheduled: Vec<(String, i64)> = kittiwake_sched::scheduled_jobs()
        .into_iter()
        .map(|j| (j.name.to_string(), j.period.as_secs() as i64))
        .collect();
    // Reported alongside the verdict, because an empty `silent_jobs` has two causes and
    // only one of them is good news: nothing is silent, or nothing is scheduled and there
    // was nothing to ask about. A process with no scheduler is a legitimate state, so this
    // cannot be an error - but it must not read as a clean bill of health either.
    body.insert("scheduled_jobs".into(), scheduled.len().into());

    match kittiwake_db::silent_jobs(pool, &scheduled, st.started.elapsed()).await {
        Ok(jobs) => {
            if !jobs.is_empty() {
                ok = false;
            }
            body.insert("silent_jobs".into(), serde_json::json!(jobs));
        }
        Err(e) => {
            ok = false;
            body.insert(
                "silent_jobs".into(),
                serde_json::json!({ "error": e.to_string() }),
            );
        }
    }

    // Three in a row rather than one: every job here is retried on a schedule, and a single
    // failure against a nest that blinked is not news.
    match kittiwake_db::failing_jobs(pool, 3).await {
        Ok(jobs) => {
            if !jobs.is_empty() {
                ok = false;
            }
            body.insert("failing_jobs".into(), serde_json::json!(jobs));
        }
        Err(e) => {
            ok = false;
            body.insert(
                "failing_jobs".into(),
                serde_json::json!({ "error": e.to_string() }),
            );
        }
    }

    // Postgres is the one dependency whose absence is fatal rather than degrading, so it is probed
    // separately and reported as a component rather than inferred from the checks above.
    let t = std::time::Instant::now();
    let error = kittiwake_db::ping(pool).await.err().map(|e| e.to_string());
    let postgres = PgProbe {
        up: error.is_none(),
        latency_ms: t.elapsed().as_millis() as u64,
        error,
    };

    DbHealth {
        ok,
        detail: body,
        postgres,
    }
}

async fn get_health(State(st): State<AppState>) -> Response {
    let (ok, mut body, _) = assess_health(&st).await;
    body.insert("ok".into(), ok.into());
    axum::Json(serde_json::Value::Object(body)).into_response()
}

/// The same assessment in the shape the platform's `/api/health` used, because that URL is what
/// anything watching this deployment already points at.
///
/// Only two things out there actually read a health endpoint: the `status` string and the status
/// code. Both are kept exactly. What is dropped is the Redis component, which described a
/// dependency this service does not have, and the per-feed ingestion ages, which were a way of
/// inferring that a job had stopped from the far side of a network - `silentJobs` answers that
/// question directly and from inside the scheduler that would know.
async fn get_api_health(State(st): State<AppState>) -> Response {
    let started = std::time::Instant::now();
    let (ok, detail, postgres) = assess_health(&st).await;
    let (pg_up, pg_latency, pg_error) = match postgres {
        None => (false, 0u64, Some("no database configured".to_string())),
        Some(p) => (p.up, p.latency_ms, p.error),
    };

    let status = if !pg_up {
        "unhealthy"
    } else if !ok {
        "degraded"
    } else {
        "healthy"
    };

    let mut components = serde_json::Map::new();
    components.insert(
        "postgres".into(),
        serde_json::json!({
            "status": if pg_up { "up" } else { "down" },
            "latency_ms": pg_latency,
            "error": pg_error,
        }),
    );

    let body = serde_json::json!({
        "status": status,
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "latency_ms": started.elapsed().as_millis() as u64,
        "uptime_seconds": st.started.elapsed().as_secs(),
        "components": components,
        "checks": detail,
    });

    let code = if pg_up {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, axum::Json(body)).into_response()
}

/// Readiness: what every nest says about itself. The archive is reported without judgement,
/// because it is stalled by design and alerting on it would cry wolf from day one.
///
/// A nest answering **410 Gone** is reported the same way, for the same reason. 410 is not a nest
/// having a bad morning; it is one that has been retired, and it will answer 410 tomorrow too. On
/// 2026-09-12 `dips-sepolia` was retired upstream and this endpoint went to 503 and stayed there,
/// which is a permanent alarm about a decision somebody made on purpose. That is the retired-cron
/// problem in a different costume, and this codebase has now had it three times: a surface that
/// cries wolf about something deliberate teaches people to stop reading it, and the next real
/// stoppage goes unread with it.
///
/// Still reported, and named `retired` rather than quietly dropped: a nest that has gone is worth
/// seeing, it is just not worth paging about.
async fn get_ready(State(st): State<AppState>) -> Response {
    let mut nests = serde_json::Map::new();
    let mut all_ready = true;

    for nest in NestId::ALL {
        let entry = match st.read.gate.ready(nest).await {
            Ok(body) => serde_json::json!({
                "ready": true,
                "archival": nest.is_archival(),
                "lag_blocks": body.lag_blocks,
                "sealed_through": body.sealed_through,
            }),
            Err(e) => {
                // The variant and the status, not the rendered sentence. Matching `"410"` in the
                // message would break the day anyone rewords it, and would match a nest whose
                // *lag* happened to contain those digits.
                let retired = matches!(e, kittiwake_nest::NestError::Http { status: 410, .. });
                let reason = e.to_string();
                if !nest.is_archival() && !retired {
                    all_ready = false;
                }
                serde_json::json!({
                    "ready": false,
                    "retired": retired,
                    "archival": nest.is_archival(),
                    "reason": reason,
                })
            }
        };
        nests.insert(nest.as_str().to_string(), entry);
    }

    let status = if all_ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        axum::Json(serde_json::json!({ "ready": all_ready, "nests": nests })),
    )
        .into_response()
}

/// `/metrics`, on its own listener. Caddy proxies every path of the public one, and these counters
/// are revenue and capacity figures, so they are kept off it rather than filtered at the proxy.
pub fn metrics_router(handle: kittiwake_obs::PrometheusHandle) -> Router {
    Router::new().route("/metrics", get(move || async move { handle.render() }))
}

/// The CORS layer, when browser origins are configured.
///
/// ## Why this is not on by default
///
/// Every browser request reaches this service through the Vercel edge today, on the dashboard's
/// own origin, so no preflight ever happens and no header is needed. That stops being true when
/// `src/proxy.ts` is deleted and the browser calls `api.lodestar-dashboard.com` itself.
///
/// ## The cookie, which is the part that is easy to get wrong
///
/// `Access-Control-Allow-Origin: *` and credentials are mutually exclusive by specification, and
/// the Dock's session is an httpOnly cookie, so a wildcard would leave every unauthenticated route
/// working and silently sign out anyone using the Dock. The configuration refuses `"*"` for that
/// reason rather than leaving it to be discovered.
///
/// The cookie itself travels, which is worth stating because it looks as though it should not:
/// `studio_session` is `SameSite=Lax`, and SameSite is about *site* rather than origin.
/// `www.lodestar-dashboard.com` and `api.lodestar-dashboard.com` share a registrable domain, so
/// they are the same site and Lax is satisfied. They are different origins, so CORS is still
/// required. Both are true at once and confusing the two is how this gets built twice.
/// Is this origin one of the patterns, rather than one of the names?
///
/// ## What a pattern is for, and what it costs
///
/// Vercel gives a preview deployment a generated host - `graph-dashboard-<hash>-nbgn.vercel.app`
/// or `graph-dashboard-git-<branch>-nbgn.vercel.app` - so it cannot be named in advance, and a
/// preview that cannot call the API is a preview nobody can review anything on.
///
/// **It widens a credentialed allowlist, which is why it is a separate setting and empty by
/// default.** With `allow_credentials`, anything matched can make requests carrying a signed-in
/// visitor's Dock cookie. The boundary that makes it defensible is that both halves are pinned:
/// `https://graph-dashboard-` and `.vercel.app` together mean *a deployment of this project under
/// this team*, and producing one of those hosts requires access to the team. It is not
/// `*.vercel.app`, which would be every site on the platform.
///
/// The configuration refuses a suffix that is not a whole label, because `vercel.app` without the
/// leading dot is also matched by `evilvercel.app`, which somebody else can register.
fn matches_pattern(origin: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        p.split_once('|').is_some_and(|(prefix, suffix)| {
            // Non-empty middle: the pattern must not admit the bare concatenation of its own ends,
            // which would be a host neither half was written to describe.
            origin.len() > prefix.len() + suffix.len()
                && origin.starts_with(prefix)
                && origin.ends_with(suffix)
        })
    })
}

fn cors_layer(origins: &[String], patterns: &[String]) -> Option<tower_http::cors::CorsLayer> {
    let parsed: Vec<axum::http::HeaderValue> = origins
        .iter()
        .filter_map(|o| o.parse::<axum::http::HeaderValue>().ok())
        .collect();
    if parsed.is_empty() && patterns.is_empty() {
        return None;
    }

    let owned: Vec<String> = patterns.to_vec();
    let allow = tower_http::cors::AllowOrigin::predicate(move |origin, _| {
        origin
            .to_str()
            .is_ok_and(|o| parsed.iter().any(|p| p == origin) || matches_pattern(o, &owned))
    });

    Some(
        tower_http::cors::CorsLayer::new()
            .allow_origin(allow)
            // The verbs this router actually binds. Listing them rather than `any()` means a new
            // method is a deliberate addition here as well as on the route.
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PATCH,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::CONTENT_TYPE,
                axum::http::header::ACCEPT,
                // The Dock's mutation header, and the moderation one's successor if it returns.
                axum::http::HeaderName::from_static("x-sb-admin"),
            ])
            .allow_credentials(true)
            // Provenance is the point of this API: a caller that cannot read the envelope's
            // headers cannot tell a sealed answer from a stale one.
            .expose_headers([
                axum::http::HeaderName::from_static("x-kittiwake-served-from"),
                axum::http::HeaderName::from_static("x-kittiwake-stale"),
                axum::http::HeaderName::from_static("x-kittiwake-age"),
                axum::http::HeaderName::from_static("x-kittiwake-as-of"),
                axum::http::HeaderName::from_static("x-kittiwake-sealed-through"),
                axum::http::HeaderName::from_static("x-kittiwake-degraded"),
                // Not CORS-safelisted, and the only way a browser learns how long to back off.
                header::RETRY_AFTER,
            ])
            .max_age(std::time::Duration::from_secs(600)),
    )
}

/// Reads spend the read budget and every other Dock request is a mutation. The IPFS proxy budgets
/// itself by deploy key, because only its handler knows whether the key is real.
async fn dock_budget(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, ErrorResponse> {
    if req.uri().path().starts_with("/api/studio/ipfs/") {
        return Ok(next.run(req).await);
    }
    let mutation = req.method() != axum::http::Method::GET;
    let limiter = if mutation {
        &st.limits.mutation
    } else {
        &st.limits.read
    };
    st.limits.check(
        limiter,
        client_ip(peer, req.headers(), st.edge_secret.as_deref()),
    )?;
    if mutation
        && let Some(studio) = &st.studio
        && let Some((address, _)) =
            handlers::session_claim(&studio.secret, req.headers(), handlers::now())
    {
        st.limits.check_session(&address)?;
    }
    Ok(next.run(req).await)
}

pub fn router(state: AppState) -> Router {
    use axum::routing::post;
    let directory = Router::new()
        // The directory
        .route("/api/indexers", get(handlers::indexers))
        .route("/api/indexer/{address}", get(handlers::indexer))
        .route(
            "/api/indexer-status/{address}",
            get(handlers::indexer_status),
        )
        .route("/api/subgraph-directory", get(handlers::subgraph_directory))
        .route(
            "/api/apr-provenance/{address}",
            get(handlers::apr_provenance),
        )
        .route(
            "/api/indexer-stake-history/{address}",
            get(handlers::indexer_stake_history),
        )
        .route("/api/curators", get(handlers::curators))
        // Positions
        .route("/api/portfolio", get(handlers::portfolio))
        .route("/api/rewards-history", get(handlers::rewards_history))
        .route("/api/provisions", get(handlers::provisions))
        .route("/api/provisions/detail", get(handlers::provision_detail))
        .route("/api/payments", get(handlers::payments))
        .route("/api/gateways", get(handlers::gateways))
        .route(
            "/api/indexer/{address}/gateways",
            get(handlers::indexer_gateways),
        )
        .route("/api/poi", get(handlers::poi))
        // Activity
        .route("/api/delegation-events", get(handlers::delegation_events))
        // Subgraphs
        .route(
            "/api/subgraph-deployments",
            get(handlers::subgraph_deployments),
        )
        .route(
            "/api/subgraph-curation/{hash}",
            get(handlers::subgraph_curation),
        )
        .route(
            "/api/subgraph-history/{hash}",
            get(handlers::subgraph_history),
        )
        .route(
            "/api/indexing-status/{hash}",
            get(handlers::indexing_status),
        )
        // Direct Indexer Payments
        .route("/api/dips", get(handlers::dips))
        // The public SQL surface
        .route("/api/indexers-enriched", get(handlers::indexers_enriched))
        .route(
            "/api/subgraph-deployment/{hash}",
            get(handlers::subgraph_deployment),
        )
        .route(
            "/api/indexer-node-health",
            get(handlers::indexer_node_health),
        )
        // The public SQL surface
        .route("/api/sql/catalog", get(get_sql_catalog))
        // 64 KiB: the 16,384-byte query cap, with room for JSON escaping, instead of axum's 2 MB.
        .route(
            "/api/sql/query",
            post(post_sql_query).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/api/sql/named", get(get_sql_named).post(post_sql_named))
        .route("/api/sql/receipt", post(post_sql_receipt))
        // The long tail's Postgres reads. #67
        .route(
            "/api/indexer-disputes/{address}",
            get(handlers::indexer_disputes),
        )
        .route(
            "/api/parameter-history/{address}",
            get(handlers::parameter_history),
        )
        .route("/api/indexer/{address}/qos", get(handlers::indexer_qos))
        .route(
            "/api/indexer/{address}/qos-score",
            get(handlers::indexer_qos_score),
        )
        .route(
            "/api/indexer/{address}/qos-deployments",
            get(handlers::indexer_qos_deployments),
        )
        .route(
            "/api/indexer/{address}/qos-qualifying-days",
            get(handlers::indexer_qos_qualifying_days),
        )
        .route(
            "/api/indexer/{address}/revenue",
            get(handlers::indexer_revenue),
        )
        .route("/api/indexer/{address}/pnl", get(handlers::indexer_pnl))
        .route(
            "/api/indexer/{address}/trends",
            get(handlers::indexer_trends),
        )
        .route(
            "/api/indexer/{address}/delegators",
            get(handlers::indexer_delegators),
        )
        .route(
            "/api/subgraph-schema/{hash}",
            get(handlers::subgraph_schema),
        )
        .route("/api/manifest", get(handlers::manifest))
        .route("/api/service-census", get(handlers::service_census))
        .route("/api/operator-preflight", get(handlers::operator_preflight))
        .route("/api/disassembly", get(handlers::disassembly))
        .route("/api/disassembly/diff", get(handlers::disassembly_diff))
        .route("/api/delegate/recommend", get(handlers::delegate_recommend))
        .route("/api/qos/capture", get(handlers::qos_capture))
        .route(
            "/api/network-stats/subgraph-check",
            get(handlers::network_subgraph_check),
        )
        .route(
            "/api/grt-flow/substreams",
            get(handlers::grt_flow_substreams),
        )
        .route(
            "/api/data-services/query",
            post(handlers::data_service_query),
        )
        .route("/api/indexer/present-poi", post(handlers::present_poi))
        .route(
            "/api/foghorn/{*path}",
            get(handlers::foghorn_get).post(handlers::foghorn_post),
        )
        .route(
            "/api/subgraph-versions/{hash}",
            get(handlers::subgraph_versions),
        )
        .route("/api/core-subgraphs", get(handlers::core_subgraphs))
        .route(
            "/api/subgraph-deployment/{hash}/graft-children",
            get(handlers::graft_children),
        );

    // The Dock. These are deliberately individual registrations: the parity extractor sees
    // the real public surface, and a new route cannot wander into a rewrite unchecked. Budgeted as
    // one router, so a new Dock route cannot be added without a budget.
    let dock = Router::new()
        .route(
            "/api/studio/auth",
            get(handlers::studio_auth_get)
                .post(handlers::studio_auth_post)
                .delete(handlers::studio_auth_delete),
        )
        .route(
            "/api/studio/subgraphs",
            get(handlers::studio_subgraphs_get).post(handlers::studio_subgraphs_post),
        )
        .route(
            "/api/studio/subgraphs/{id}",
            axum::routing::patch(handlers::studio_subgraph_patch)
                .delete(handlers::studio_subgraph_delete),
        )
        .route(
            "/api/studio/deploy-key",
            get(handlers::studio_deploy_key_get).post(handlers::studio_deploy_key_post),
        )
        .route("/api/studio/metadata", post(handlers::studio_metadata_post))
        .route("/api/studio/image", post(handlers::studio_image_post))
        .route("/api/studio/node", post(handlers::studio_node_post))
        .route(
            "/api/studio/ipfs/{*path}",
            post(handlers::studio_ipfs_proxy),
        )
        .route(
            "/api/studio/bounties",
            get(handlers::studio_bounties_get).post(handlers::studio_bounties_post),
        )
        .route(
            "/api/studio/bounties/{id}",
            axum::routing::patch(handlers::studio_bounty_patch),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            dock_budget,
        ));

    let routes = Router::new()
        .route("/whoami", get(get_whoami))
        // Also under /api, so it can be reached through the edge rewrite and the whole chain can be
        // checked from a browser rather than only from the box.
        .route("/api/whoami", get(get_whoami))
        .route("/health", get(get_health))
        // The URL anything watching this deployment already points at, answering in the shape it
        // has always answered in. See `get_api_health`.
        .route("/api/health", get(get_api_health))
        .route("/ready", get(get_ready))
        .route("/openapi.json", get(get_openapi))
        // The network
        .route("/api/support", get(handlers::support))
        .route("/api/support/templates", get(handlers::support_templates))
        .route("/api/issue-forms", get(handlers::issue_forms))
        .route("/api/file-issue", post(handlers::file_issue))
        .route("/api/support/{number}", get(handlers::support_issue))
        .route("/api/gateways/qos", get(handlers::gateways_qos))
        .route("/api/gateway-qos", get(handlers::gateway_qos_day))
        .route(
            "/api/indexer/{address}/gateway-qos",
            get(handlers::indexer_gateway_qos),
        )
        .route(
            "/api/indexer/{address}/gateway-qos/deployments",
            get(handlers::indexer_gateway_qos_deployments),
        )
        .route("/api/epochs", get(handlers::epochs))
        .route("/api/network-stats", get(handlers::network_stats))
        // Same fold, different panel: one cache entry serves both.
        .route("/api/grt-flow", get(handlers::grt_flow))
        .route("/api/token-metrics", get(handlers::token_metrics))
        .route("/api/subgraph-search", get(handlers::subgraph_search))
        .route("/api/subgraph-names", post(handlers::subgraph_names))
        .route("/api/chain-lag", get(handlers::chain_lag))
        .route("/api/dropped-chains", get(handlers::dropped_chains))
        .route("/api/reo", get(handlers::reo))
        .route("/api/price", get(handlers::price))
        .route("/api/tvl", get(handlers::tvl))
        .route("/api/ens", get(handlers::ens))
        // Network-wide totals on the free overview.
        .route("/api/dips/agreements", get(handlers::dips_agreements))
        .route("/api/horizon/activity", get(handlers::horizon_activity))
        .route("/api/subgraph-fees-30d", get(handlers::subgraph_fees_30d))
        .route("/api/delegation-flows", get(handlers::delegation_flows))
        .route("/api/developer-activity", get(handlers::developer_activity))
        .merge(directory)
        .merge(dock)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::from_fn(observe))
        // The default span records the whole URI, and every log line in the request carries it, so
        // a credential in a query string would be written to the journal. The template is enough.
        .layer(
            tower_http::trace::TraceLayer::new_for_http().make_span_with(
                |req: &axum::http::Request<axum::body::Body>| {
                    let route = req
                        .extensions()
                        .get::<axum::extract::MatchedPath>()
                        .map_or("unmatched", |m| m.as_str());
                    tracing::info_span!("request", method = %req.method(), route)
                },
            ),
        )
        .layer(tower_http::catch_panic::CatchPanicLayer::new());

    let cors = cors_layer(
        state
            .cors_origins
            .as_deref()
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        state
            .cors_patterns
            .as_deref()
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    );
    let routes = match cors {
        Some(layer) => routes.layer(layer),
        None => routes,
    };

    routes.with_state(state)
}

/// Build the state the router needs.
#[allow(clippy::too_many_arguments)]
pub fn state(
    limits: Limits,
    pool: Option<kittiwake_db::Pool>,
    read: ReadCtx,
    edge_secret: Option<String>,
    studio: Option<Studio>,
    ipfs: kittiwake_ext::Ipfs,
    foghorn_api_url: Option<String>,
    indexer_agent: Option<kittiwake_config::IndexerAgentSettings>,
    receipt_key: Option<Arc<ed25519_dalek::SigningKey>>,
    tap_payer: Option<Arc<kittiwake_chain::tap::Payer>>,
) -> AppState {
    let ext = kittiwake_ext::Ext::default();
    AppState {
        chain: read.chain.clone(),
        // Set afterwards with `with_cors`, rather than as a fourteenth positional argument to a
        // builder that already takes thirteen.
        cors_origins: None,
        cors_patterns: None,
        read,
        probes: kittiwake_read::status_probe::StatusProbes::new(ext.clone()),
        search_figures: kittiwake_read::search::Figures::default(),
        ext,
        ipfs,
        studio,
        foghorn_api_url: foghorn_api_url.map(|u| Arc::from(u.as_str())),
        network_subgraph: None,
        substreams_mainnet: None,
        indexer_agent,
        receipt_key,
        tap_payer,
        edge_secret: edge_secret.map(|s| Arc::from(s.as_str())),
        pool,
        limits: Arc::new(limits),
        started: std::time::Instant::now(),
        telegram: None,
        core_subgraphs: Arc::new(Vec::new()),
        health: Arc::new(HealthMemo::new()),
    }
}

/// Which address the rate limiter attributed this request to.
///
/// The caller's own, so nothing is disclosed that they did not already know. Behind a proxy it is
/// the one fact that is otherwise invisible, and getting it wrong puts every visitor in the world
/// into a single rate-limit bucket while every log and dashboard says the service is healthy.
///
/// This exists because diagnosing exactly that took an afternoon of firing three hundred requests
/// at the box and inferring the answer from how many came back 429. One request answers it now.
async fn get_whoami(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let client = client_ip(peer, &headers, st.edge_secret.as_deref());
    let mut resp = axum::Json(serde_json::json!({
        // What we rate-limit by.
        "client": client.to_string(),
        // Who actually opened the connection. Loopback means something is in front of us.
        "peer": peer.ip().to_string(),
        // Whether this request proved it came through our own edge. False here with a proxy in
        // front means the forwarded chain is not being believed, which is the failure above.
        "edge_trusted": st.edge_secret.as_deref().is_some_and(|secret| {
            headers
                .get(EDGE_HEADER)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|p| p.len() == secret.len() && p == secret)
        }),
        "named_client": headers
            .get(CLIENT_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "forwarded_for": headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "real_ip": headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    }))
    .into_response();
    no_store(resp.headers_mut());
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metrics_are_served_only_on_their_own_listener() {
        use tower::ServiceExt;
        let get = |path: &str| {
            axum::http::Request::get(path)
                .body(axum::body::Body::empty())
                .unwrap()
        };

        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            None,
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        );
        let public = router(st).oneshot(get("/metrics")).await.unwrap();
        assert_eq!(public.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(public.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("not_found") && !text.contains("# TYPE"),
            "{text}"
        );

        let handle = metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle();
        let private = metrics_router(handle)
            .oneshot(get("/metrics"))
            .await
            .unwrap();
        assert_eq!(private.status(), StatusCode::OK);
    }

    #[test]
    fn support_reports_get_a_few_and_then_wait() {
        let limits = Limits::new(1000, 1000, 1000, Vec::new());
        let ip: IpAddr = [203, 0, 113, 7].into();
        for _ in 0..3 {
            assert!(limits.check(&limits.report, ip).is_ok());
        }
        assert!(limits.check(&limits.report, ip).is_err());
        let other: IpAddr = [203, 0, 113, 8].into();
        assert!(limits.check(&limits.report, other).is_ok());
    }

    #[tokio::test]
    async fn every_dock_route_spends_a_budget() {
        use tower::ServiceExt;
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let app = router(state(
            Limits::new(1000, 1, 1, Vec::new()),
            None,
            read,
            None,
            None,
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        ));
        let routes = [
            ("GET", "/api/studio/auth"),
            ("POST", "/api/studio/auth"),
            ("DELETE", "/api/studio/auth"),
            ("GET", "/api/studio/subgraphs"),
            ("POST", "/api/studio/subgraphs"),
            ("PATCH", "/api/studio/subgraphs/1"),
            ("DELETE", "/api/studio/subgraphs/1"),
            ("GET", "/api/studio/deploy-key"),
            ("POST", "/api/studio/deploy-key"),
            ("POST", "/api/studio/metadata"),
            ("POST", "/api/studio/image"),
            ("POST", "/api/studio/node"),
            ("POST", "/api/studio/ipfs/api/v0/version"),
            ("POST", "/api/studio/ipfs/api/v0/add"),
            ("GET", "/api/studio/bounties"),
            ("POST", "/api/studio/bounties"),
            ("PATCH", "/api/studio/bounties/1"),
        ];
        for (i, (method, path)) in routes.into_iter().enumerate() {
            let peer: SocketAddr = ([203, 0, 113, i as u8 + 1], 1).into();
            let send = || {
                let mut req = axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap();
                req.extensions_mut().insert(ConnectInfo(peer));
                app.clone().oneshot(req)
            };
            assert_ne!(send().await.unwrap().status(), 429, "{method} {path}");
            assert_eq!(
                send().await.unwrap().status(),
                429,
                "{method} {path} is not budgeted"
            );
        }
    }

    #[tokio::test]
    async fn the_unused_clickthrough_write_is_not_served() {
        use tower::ServiceExt;
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let app = router(state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            None,
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        ));
        let mut req = axum::http::Request::post("/api/analytics/clickthrough")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"event_type":"trade_click","venue":"x","session_id":"x"}"#,
            ))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 1], 1))));
        assert_eq!(
            app.oneshot(req).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn one_ipv6_slash_64_shares_one_budget() {
        let limits = Limits::new(1000, 1000, 1000, Vec::new());
        let in_one_64 = |host: u16| -> IpAddr {
            std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, host, 0, 0, 1).into()
        };
        for host in 0..3 {
            assert!(limits.check(&limits.report, in_one_64(host)).is_ok());
        }
        assert!(limits.check(&limits.report, in_one_64(99)).is_err());
        let next_64: IpAddr = std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 3, 0, 0, 0, 1).into();
        assert!(limits.check(&limits.report, next_64).is_ok());

        let v4: IpAddr = [203, 0, 113, 9].into();
        for _ in 0..3 {
            assert!(limits.check(&limits.report, v4).is_ok());
        }
        let mapped: IpAddr = std::net::Ipv4Addr::new(203, 0, 113, 9)
            .to_ipv6_mapped()
            .into();
        assert!(
            limits.check(&limits.report, mapped).is_err(),
            "an IPv4-mapped address is the IPv4 caller"
        );
    }

    #[test]
    fn an_ipv6_address_carrying_an_ipv4_one_is_that_caller() {
        let v6 = |s: &str| -> IpAddr { s.parse().unwrap() };
        let cases = [
            // 6to4: every subnet and host under 2002:cb00:7109::/48 is 203.0.113.9.
            (
                "203.0.113.9",
                [
                    "2002:cb00:7109::1",
                    "2002:cb00:7109:ffff::2",
                    "2002:cb00:7109:1:2:3:4:5",
                ],
            ),
            // Teredo: the client's address is the last 32 bits, inverted. The server and port vary.
            (
                "198.51.100.7",
                [
                    "2001:0:4136:e378:8000:63bf:39cc:9bf8",
                    "2001:0:5ef5:79fd:0:ffff:39cc:9bf8",
                    "2001::1:2:39cc:9bf8",
                ],
            ),
            // NAT64's well-known prefix.
            (
                "192.0.2.33",
                [
                    "64:ff9b::c000:221",
                    "64:ff9b::192.0.2.33",
                    "::ffff:192.0.2.33",
                ],
            ),
        ];
        for (v4, forms) in cases {
            let limits = Limits::new(1000, 1000, 1000, Vec::new());
            for form in forms {
                assert!(limits.check(&limits.report, v6(form)).is_ok(), "{form}");
            }
            assert!(
                limits.check(&limits.report, v4.parse().unwrap()).is_err(),
                "{v4} had its own budget beside {forms:?}"
            );
        }
    }

    // ── Presenting a proof of indexing ───────────────────────────────────────

    /// Both identifiers are interpolated into a GraphQL mutation sent to somebody's indexer agent.
    /// A value that could carry a quote could close the string and queue actions of its own.
    #[test]
    fn nothing_that_could_close_a_graphql_string_is_an_identifier() {
        assert!(
            crate::handlers::allocation_id("0xB43b2CCcCEADa5292732a8c58Ae134ADEfcE09Bb").is_some()
        );
        assert!(
            crate::handlers::allocation_id("0xb43b2cccceada5292732a8c58ae134adefce09bb").is_some(),
            "either case, and neither is normalised"
        );
        for bad in [
            "",
            "0x",
            "b43b2cccceada5292732a8c58ae134adefce09bb",
            "0xb43b2cccceada5292732a8c58ae134adefce09b",
            "0xb43b2cccceada5292732a8c58ae134adefce09bbb",
            r#"0xb43b2cccceada5292732a8c58ae134adefce09bb", type: unallocate, x: ""#,
            "0xzzzz2cccceada5292732a8c58ae134adefce09bb",
        ] {
            assert!(
                crate::handlers::allocation_id(bad).is_none(),
                "{bad:?} must not reach the mutation"
            );
        }
        // The deployment side is the CIDv0 check, which refuses a quote for the same reason.
        assert!(crate::handlers::cid_v0(r#"Qm", type: unallocate"#).is_none());
    }

    /// The one that matters most here. The SSRF check refuses private addresses; it does not refuse
    /// an attacker's perfectly public one, so our own management credential must never follow a
    /// caller-nominated URL.
    #[test]
    fn this_boxs_agent_token_never_follows_a_caller_supplied_url() {
        let ours = Some("operator:hunter2");

        // No URL given: our agent, our token.
        assert_eq!(crate::handlers::agent_token(None, None, ours), ours);
        // Caller nominates a host: they bring their own, or none travels at all.
        assert_eq!(
            crate::handlers::agent_token(Some("https://evil.example"), None, ours),
            None,
            "our credential must not be sent to a host the caller chose"
        );
        assert_eq!(
            crate::handlers::agent_token(Some("https://mine.example"), Some("me:secret"), ours),
            Some("me:secret")
        );
        // And a caller's own token still wins for our agent, as the incumbent allows.
        assert_eq!(
            crate::handlers::agent_token(None, Some("me:secret"), ours),
            Some("me:secret")
        );
    }

    /// The bodies below are what lodestar's `usePresentPoi` sends, field for field.
    #[tokio::test]
    async fn present_poi_reads_the_body_the_frontend_sends() {
        use tower::ServiceExt;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let agent = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "queueActions": [{ "id": 1 }] }
            })))
            .mount(&agent)
            .await;
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let operator = "0x00000000000000000000000000000000000000aa";
        let app = router(state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            Some(Studio {
                secret: dock_secret(),
                bounty_board_address: None,
                spent_nonces: Default::default(),
            }),
            kittiwake_ext::Ipfs::default(),
            None,
            Some(kittiwake_config::IndexerAgentSettings {
                url: agent.uri(),
                token: None,
                operators: vec![operator.into()],
            }),
            None,
            None,
        ))
        .layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([203, 0, 113, 1], 1)),
        ));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let cookie = format!(
            "studio_session={}",
            kittiwake_dock::create_session(&dock_secret(), operator, now)
        );
        let post = |body: serde_json::Value| {
            axum::http::Request::post("/api/indexer/present-poi")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, cookie.as_str())
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        };
        let deployment = "QmStfa6zwPUzKHyGrgdNMh8rgbc91sgvmskidBSujG92FR";
        let allocation = "0xb43b2cccceada5292732a8c58ae134adefce09bb";

        let camel = app
            .clone()
            .oneshot(post(serde_json::json!({
                "deploymentId": deployment,
                "allocationId": allocation,
            })))
            .await
            .unwrap();
        assert_eq!(camel.status(), StatusCode::OK);
        let sent = agent.received_requests().await.unwrap();
        let query = String::from_utf8_lossy(&sent[0].body);
        assert!(
            query.contains(deployment) && query.contains(allocation),
            "{query}"
        );

        // `agentUrl` is read too: a private one is refused rather than ignored for this box's agent.
        let own_agent = app
            .clone()
            .oneshot(post(serde_json::json!({
                "deploymentId": deployment,
                "allocationId": allocation,
                "agentUrl": "http://127.0.0.1:18000/",
                "agentToken": "me:secret",
            })))
            .await
            .unwrap();
        assert_eq!(own_agent.status(), StatusCode::BAD_REQUEST);
        assert_eq!(agent.received_requests().await.unwrap().len(), 1);

        let snake = app
            .oneshot(post(serde_json::json!({
                "deployment_id": deployment,
                "allocation_id": allocation,
            })))
            .await
            .unwrap();
        assert_eq!(
            snake.status(),
            StatusCode::OK,
            "the old spelling still works"
        );
    }

    #[tokio::test]
    async fn this_boxs_agent_queues_only_for_a_signed_in_operator() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let agent = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "queueActions": [{ "id": 1 }] }
            })))
            .mount(&agent)
            .await;

        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            Some(Studio {
                secret: dock_secret(),
                bounty_board_address: None,
                spent_nonces: Default::default(),
            }),
            kittiwake_ext::Ipfs::default(),
            None,
            Some(kittiwake_config::IndexerAgentSettings {
                url: agent.uri(),
                token: Some("operator:hunter2".into()),
                operators: vec!["0x00000000000000000000000000000000000000AA".into()],
            }),
            None,
            None,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let signed_in = |address: &str| {
            dock_cookie(&format!(
                "studio_session={}",
                kittiwake_dock::create_session(&dock_secret(), address, now)
            ))
        };
        let present = |headers: HeaderMap| {
            crate::handlers::present_poi(
                State(st.clone()),
                ConnectInfo(([127, 0, 0, 1], 1).into()),
                headers,
                crate::extract::Json(crate::handlers::PresentPoi {
                    deployment_id: "QmStfa6zwPUzKHyGrgdNMh8rgbc91sgvmskidBSujG92FR".into(),
                    allocation_id: "0xb43b2cccceada5292732a8c58ae134adefce09bb".into(),
                    agent_url: None,
                    agent_token: None,
                }),
            )
        };
        let status = |r: Result<Response, ErrorResponse>| match r {
            Ok(r) => r.status(),
            Err(e) => e.into_response().status(),
        };

        assert_eq!(status(present(HeaderMap::new()).await), 401);
        assert_eq!(
            status(present(signed_in("0x00000000000000000000000000000000000000bb")).await),
            401,
            "a session that is not an operator's does not reach this box's agent"
        );
        assert!(agent.received_requests().await.unwrap().is_empty());

        assert_eq!(
            status(present(signed_in("0x00000000000000000000000000000000000000aa")).await),
            200
        );
        assert_eq!(agent.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_agent_is_reported_without_its_url() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private-path", closed.local_addr().unwrap());
        drop(closed);
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let operator = "0x00000000000000000000000000000000000000aa";
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            Some(Studio {
                secret: dock_secret(),
                bounty_board_address: None,
                spent_nonces: Default::default(),
            }),
            kittiwake_ext::Ipfs::default(),
            None,
            Some(kittiwake_config::IndexerAgentSettings {
                url,
                token: None,
                operators: vec![operator.into()],
            }),
            None,
            None,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let refused = crate::handlers::present_poi(
            State(st),
            ConnectInfo(([127, 0, 0, 1], 1).into()),
            dock_cookie(&format!(
                "studio_session={}",
                kittiwake_dock::create_session(&dock_secret(), operator, now)
            )),
            crate::extract::Json(crate::handlers::PresentPoi {
                deployment_id: "QmStfa6zwPUzKHyGrgdNMh8rgbc91sgvmskidBSujG92FR".into(),
                allocation_id: "0xb43b2cccceada5292732a8c58ae134adefce09bb".into(),
                agent_url: None,
                agent_token: None,
            }),
        )
        .await;
        let Err(e) = refused else {
            panic!("a closed port answered")
        };
        let body = axum::body::to_bytes(e.into_response().into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(!body.contains("private-path"), "{body}");
        assert!(!body.contains("127.0.0.1"), "{body}");
    }

    // ── Foghorn ──────────────────────────────────────────────────────────────

    /// The segments are pasted into an upstream URL and the client normalises `..` before sending,
    /// so a traversal has to be refused here rather than relied on to fail there.
    #[test]
    fn a_path_that_could_walk_out_of_the_prefix_is_refused() {
        for good in ["qos", "status", "buckets", "0x1234", "a.b_c-d", "v1.2"] {
            assert!(
                crate::handlers::safe_segment(good),
                "{good} is a fine segment"
            );
        }
        for bad in [
            "", ".", "..", "%2e%2e", "a/b", "a b", "a?b", "a#b", "a:b", "..%2f", "a\\b",
        ] {
            assert!(
                !crate::handlers::safe_segment(bad),
                "{bad:?} must not reach the upstream URL"
            );
        }
    }

    #[test]
    fn only_named_foghorn_paths_take_a_post() {
        for good in [
            "qos/graphql",
            "alerts/subscriptions",
            "alerts/subscriptions/0f8fad5b-d9cb-469f-a165-70867728950e/delete",
            "alerts/subscriptions/0f8fad5b-d9cb-469f-a165-70867728950e/read",
        ] {
            assert!(
                crate::handlers::foghorn_post_allowed(good),
                "{good} takes a POST"
            );
        }
        for bad in [
            "qos/buckets",
            "alerts",
            "alerts/subscriptions/0f8fad5b-d9cb-469f-a165-70867728950e",
            "alerts/subscriptions/not-a-uuid/delete",
            "alerts/subscriptions/not-a-uuid/read",
            "alerts/subscriptions/0f8fad5b-d9cb-469f-a165-70867728950e/read/x",
            "alerts/subscriptions/0f8fad5b-d9cb-469f-a165-70867728950e/delete/x",
        ] {
            assert!(
                !crate::handlers::foghorn_post_allowed(bad),
                "{bad} must not take a POST"
            );
        }
    }

    /// A 404 from Foghorn is Foghorn answering. Reporting it as unreachable sent an indexer
    /// chasing an outage on our side on 2026-08-15, which is why the status is kept.
    #[test]
    fn foghorns_own_status_survives_whatever_its_body_is() {
        let cases = [
            (200u16, r#"{"ok":true}"#, 200u16),
            (404, "", 404),
            (404, "not found", 404),
            (500, r#"{"error":"boom"}"#, 500),
            (200, "", 200),
        ];
        for (status, body, expected) in cases {
            let response = crate::handlers::foghorn_answer(status, body.to_string());
            assert_eq!(
                response.status().as_u16(),
                expected,
                "status {status} with body {body:?}"
            );
        }
    }

    // ── The long tail ────────────────────────────────────────────────────────

    const SCHEMA_CID: &str = "QmUxJ9QYbNbDTNkQPHzq4ivqzGyMbwZBvXhrQfPTLE1Pjq";
    const DEPLOYMENT_CID: &str = "Qmbsc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRsMB";

    /// Base58 has no `0`, `O`, `I` or `l`, and it is case-sensitive. Normalising a near-miss into
    /// something plausible is how a wrong document gets served confidently.
    #[test]
    fn only_a_real_cidv0_is_accepted() {
        assert_eq!(
            crate::handlers::cid_v0(DEPLOYMENT_CID),
            Some(DEPLOYMENT_CID)
        );
        assert_eq!(
            crate::handlers::cid_v0(&format!("  {DEPLOYMENT_CID}  ")),
            Some(DEPLOYMENT_CID),
            "surrounding space is not part of the hash"
        );
        for bad in [
            "",
            "Qm",
            &DEPLOYMENT_CID[..45],
            &format!("{DEPLOYMENT_CID}x"),
            // A bytes32 deployment id is the other spelling and is not a CID.
            "0xdb0c77a3184bf017abafb7606794d77ff53d9a59a0bc1dc23f1a762bd1e631ff",
            // `0`, `O`, `I` and `l` are not in the alphabet, so these are 46 characters of
            // something else.
            "Qm0sc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRsMB",
            "QmOsc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRsMB",
            "QmIsc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRsMB",
            "Qmlsc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRsMB",
            "Qm bsc6XQWbiv4DfLVfaNciScqYLyDWUYjWzrFBbzzmRs",
        ] {
            assert_eq!(crate::handlers::cid_v0(bad), None, "{bad:?} is not a CIDv0");
        }
    }

    fn manifest_with(schema: &str, source: &str) -> String {
        format!(
            "specVersion: 0.0.5\nschema:\n  file:\n    /: /ipfs/{schema}\ndataSources:\n  \
             - kind: ethereum\n    mapping:\n      file:\n        /: /ipfs/{source}\n"
        )
    }

    /// The schema reference sits above `dataSources`, and every mapping below it is also a CID.
    /// Searching the whole document would return whichever came first in the file.
    #[test]
    fn the_schema_hash_is_taken_from_above_the_data_sources() {
        let manifest = manifest_with(SCHEMA_CID, DEPLOYMENT_CID);
        assert_eq!(crate::handlers::schema_cid(&manifest), Some(SCHEMA_CID));
    }

    #[test]
    fn a_manifest_with_no_schema_reference_yields_nothing() {
        assert_eq!(
            crate::handlers::schema_cid("specVersion: 0.0.5\ndataSources: []\n"),
            None
        );
        assert_eq!(crate::handlers::schema_cid(""), None);
        // A truncated hash is not a hash, and half of one must not be returned as if it were.
        assert_eq!(
            crate::handlers::schema_cid("schema:\n  file:\n    /: /ipfs/Qmtooshort\n"),
            None
        );
    }
    // ── SQL receipts ─────────────────────────────────────────────────────────

    fn receipt_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn answer_rows() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"indexer": "0xaa", "tokens": "1000000000000000000"}),
            serde_json::json!({"indexer": "0xbb", "tokens": "2000000000000000000"}),
        ]
    }

    fn sealed_provenance() -> kittiwake_types::Provenance {
        kittiwake_types::Provenance {
            as_of: Some(497_000_000),
            sealed_through: Some(497_000_000),
            registry_hash: Some("0xreg".into()),
            nid: Some("protocol".into()),
            source: None,
            truncated: false,
            degraded: false,
            partial: false,
        }
    }

    fn issued() -> tattler::Receipt {
        let rows = answer_rows();
        let body = receipt_body(
            &rows,
            &sealed_provenance(),
            "protocol",
            "SELECT 1".into(),
            497_000_000,
            497_000_000,
            "delegations_to_indexer",
            &serde_json::Map::from_iter([
                ("before_block".to_string(), serde_json::json!(497_000_000)),
                ("indexer".to_string(), serde_json::json!("0xAA")),
            ]),
        )
        .unwrap();
        tattler::issue(body, rows, &receipt_key()).unwrap()
    }

    /// The only claim that matters. A receipt this service issues has to satisfy tattler's own
    /// verifier, because a reader checking one will use tattler and not us.
    #[test]
    fn a_receipt_we_issue_verifies_with_tattlers_own_verifier() {
        assert_eq!(tattler::verify(&issued()).unwrap(), tattler::Verdict::Ok);
    }

    #[test]
    fn a_row_edited_after_signing_is_caught() {
        let mut receipt = issued();
        receipt.rows[0]["tokens"] = serde_json::json!("9000000000000000000");
        assert!(matches!(
            tattler::verify(&receipt).unwrap(),
            tattler::Verdict::RowsAltered { .. }
        ));
    }

    /// The signature covers the body, so editing the question it claims to answer must not survive
    /// either. Rows alone would still hash correctly.
    #[test]
    fn a_body_edited_after_signing_is_caught() {
        let mut receipt = issued();
        receipt.body.query = "SELECT 2".into();
        assert_eq!(
            tattler::verify(&receipt).unwrap(),
            tattler::Verdict::BadSignature
        );
    }

    /// Row order is not part of the answer, and a nest is free to return the same set either way.
    /// A receipt that disagreed with itself over ordering would report a forgery that never was.
    #[test]
    fn the_same_rows_in_another_order_are_the_same_answer() {
        let mut reversed = answer_rows();
        reversed.reverse();
        assert_eq!(
            tattler::result_hash(&answer_rows()).unwrap(),
            tattler::result_hash(&reversed).unwrap()
        );
    }

    #[test]
    fn the_pin_comes_from_the_argument_and_nothing_else() {
        let pin = |v: serde_json::Value| {
            receipt_pin(&serde_json::Map::from_iter([(
                "before_block".to_string(),
                v,
            )]))
        };
        assert_eq!(pin(serde_json::json!(497_000_000)), Some(497_000_000));
        assert_eq!(pin(serde_json::json!(" 497000000 ")), Some(497_000_000));
        for refused in [
            serde_json::json!("latest"),
            serde_json::json!(-1),
            serde_json::json!(4.5),
            serde_json::Value::Null,
        ] {
            assert_eq!(pin(refused.clone()), None, "{refused} is not a block");
        }
        assert_eq!(receipt_pin(&serde_json::Map::new()), None);
    }

    /// Two identical questions have to serialise identically or they sign differently, so the
    /// arguments are sorted and every value is text whatever it arrived as.
    #[test]
    fn the_recorded_arguments_are_sorted_and_textual() {
        let args = receipt_args(&serde_json::Map::from_iter([
            ("indexer".to_string(), serde_json::json!("0xAA")),
            ("before_block".to_string(), serde_json::json!(497_000_000)),
        ]));
        assert_eq!(
            args.into_iter().collect::<Vec<_>>(),
            vec![
                ("before_block".to_string(), "497000000".to_string()),
                ("indexer".to_string(), "0xAA".to_string()),
            ]
        );
    }

    // ── The Dock ─────────────────────────────────────────────────────────────
    //
    // The nine Studio routes landed in #64 without coverage for the three things standing between
    // them and a bad request: the slug format, the bounty amount, and the session cookie.

    const DOCK_NOW: i64 = 1_760_000_000;

    fn dock_secret() -> kittiwake_dock::Secret {
        kittiwake_dock::Secret::new("a-studio-session-secret-of-adequate-length").unwrap()
    }

    fn dock_cookie(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_str(value).unwrap(),
        );
        h
    }

    /// A slug is the address the frontend routes on, so anything that is not exactly `org/name` in
    /// lowercase is refused rather than normalised into something plausible.
    #[test]
    fn a_slug_is_two_lowercase_parts_and_nothing_else() {
        for good in ["acme/uniswap-v3", "a/b", "org-1/name-2", "0x/9"] {
            assert!(crate::handlers::valid_slug(good), "{good} is a valid slug");
        }
        for bad in [
            "",
            "acme",
            "acme/",
            "/uniswap",
            "Acme/uniswap",
            "acme/Uniswap",
            "acme/uni swap",
            "acme/uni_swap",
            "acme/a/b",
            "../etc/passwd",
            "acme/uniswap!",
        ] {
            assert!(
                !crate::handlers::valid_slug(bad),
                "{bad:?} is not a valid slug"
            );
        }
    }

    #[test]
    fn a_bounty_is_recorded_only_as_the_board_holds_it() {
        const DEPLOYMENT: &str = "QmStfa6zwPUzKHyGrgdNMh8rgbc91sgvmskidBSujG92FR";
        let owner = "0x00000000000000000000000000000000000000aa";
        let posted = kittiwake_chain::PostedBounty {
            developer: owner.into(),
            deployment: kittiwake_read::shape::ipfs_hash_to_bytes32(DEPLOYMENT).unwrap(),
            amount_grt: "1500".into(),
            expires_at: 0,
        };
        assert!(crate::handlers::posted_by(&posted, owner, DEPLOYMENT).is_ok());
        assert!(
            crate::handlers::posted_by(
                &posted,
                "0x00000000000000000000000000000000000000bb",
                DEPLOYMENT
            )
            .is_err(),
            "another developer's bounty"
        );
        assert!(
            crate::handlers::posted_by(
                &posted,
                owner,
                "QmXZiV6S13ha6QXq4dmaM3TB4CHcDxBMvGexSNu9Kc28EH"
            )
            .is_err(),
            "another deployment's bounty"
        );
        let none = kittiwake_chain::PostedBounty {
            developer: "0x0000000000000000000000000000000000000000".into(),
            amount_grt: "0".into(),
            ..posted.clone()
        };
        assert!(crate::handlers::posted_by(&none, owner, DEPLOYMENT).is_err());
    }

    #[tokio::test]
    async fn a_bounty_without_an_on_chain_id_is_not_recorded() {
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            Some(Studio {
                secret: dock_secret(),
                bounty_board_address: None,
                spent_nonces: Default::default(),
            }),
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let headers = dock_cookie(&format!(
            "studio_session={}",
            kittiwake_dock::create_session(&dock_secret(), "0xaa", now)
        ));
        let refused = crate::handlers::studio_bounties_post(
            State(st),
            headers,
            crate::extract::Json(serde_json::json!({
                "deployment_id": "QmStfa6zwPUzKHyGrgdNMh8rgbc91sgvmskidBSujG92FR",
                "amount_grt": "1e300",
            })),
        )
        .await;
        let Err(e) = refused else {
            panic!("a self-declared bounty was accepted")
        };
        assert_eq!(e.into_response().status(), 400);
    }

    /// The regression this test exists for. `amount_grt` is text in the table and the public board
    /// orders by `amount_grt::numeric`; Postgres 16 parses Infinity, so `"inf"` from one signed-in
    /// caller would sit at the top of everyone's board permanently.
    #[test]
    fn an_infinite_bounty_is_not_a_positive_number() {
        for refused in ["inf", "-inf", "infinity", "Infinity", "1e400", "NaN", "nan"] {
            assert!(
                !crate::handlers::positive_amount(refused),
                "{refused:?} must not be accepted as an amount"
            );
        }
        for accepted in ["1", "0.5", "1000000", "1e6"] {
            assert!(
                crate::handlers::positive_amount(accepted),
                "{accepted:?} is a real amount"
            );
        }
        // And the boundary, which was already right and stays that way.
        for refused in ["0", "-1", "", "one", "1 GRT"] {
            assert!(!crate::handlers::positive_amount(refused), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn signing_out_clears_the_cookie_even_when_it_cannot_be_recorded() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let unreachable = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy(&format!("postgres://u:u@127.0.0.1:{port}/u"))
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        for pool in [None, Some(unreachable)] {
            let gate = kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new(
                "http://127.0.0.1:9",
            ))
            .unwrap();
            let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
            let st = state(
                Limits::new(1000, 1000, 1000, Vec::new()),
                pool,
                read,
                None,
                Some(Studio {
                    secret: dock_secret(),
                    bounty_board_address: None,
                    spent_nonces: Default::default(),
                }),
                kittiwake_ext::Ipfs::default(),
                None,
                None,
                None,
                None,
            );
            let r = crate::handlers::studio_auth_delete(
                State(st),
                dock_cookie(&format!(
                    "studio_session={}",
                    kittiwake_dock::create_session(&dock_secret(), "0xaa", now)
                )),
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
            let cookie = r
                .headers()
                .get(header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(cookie.contains("Max-Age=0"), "{cookie}");
        }
    }

    #[test]
    fn a_deploy_key_uploads_a_large_subgraph_in_one_go_and_no_more() {
        let limits = Limits::new(1000, 1000, 1000, Vec::new());
        for _ in 0..150 {
            assert!(limits.check_deploy_key("key-a").is_ok());
        }
        let refused = (0..1000).any(|_| limits.check_deploy_key("key-a").is_err());
        assert!(refused, "an unbounded stream from one key is refused");
        assert!(
            limits.check_deploy_key("key-b").is_ok(),
            "another key is unaffected"
        );
    }

    #[test]
    fn signing_out_ends_every_session_issued_before_it() {
        use crate::handlers::ended_by_sign_out;
        let token = kittiwake_dock::create_session(&dock_secret(), "0xAbCd", DOCK_NOW);
        let (address, issued_at) =
            kittiwake_dock::parse_session_issued(&dock_secret(), &token, DOCK_NOW + 60).unwrap();
        assert_eq!(address, "0xabcd");
        assert_eq!(issued_at, DOCK_NOW);

        assert!(ended_by_sign_out(issued_at, DOCK_NOW + 30));
        assert!(
            ended_by_sign_out(issued_at, DOCK_NOW),
            "signed out in the second it was issued"
        );
        assert!(
            !ended_by_sign_out(issued_at, DOCK_NOW - 1),
            "a sign-in after the last sign-out stands"
        );
    }

    /// The session cookie is the whole of the Dock's authorisation, so every owner-scoped route is
    /// exactly as strong as this is.
    #[test]
    fn a_studio_session_names_an_address_or_nobody() {
        let token = kittiwake_dock::create_session(&dock_secret(), "0xAbCd", DOCK_NOW);
        let other = kittiwake_dock::Secret::new("a-different-secret-of-adequate-length!!").unwrap();
        let named = |h: &HeaderMap| {
            crate::handlers::session_claim(&dock_secret(), h, DOCK_NOW).map(|(address, _)| address)
        };

        // Lowercased, because that is what every owner column stores.
        assert_eq!(
            named(&dock_cookie(&format!("studio_session={token}"))).as_deref(),
            Some("0xabcd")
        );
        // And found among its neighbours, which is the normal case in a browser.
        assert_eq!(
            named(&dock_cookie(&format!(
                "theme=dark; studio_session={token}; x=1"
            )))
            .as_deref(),
            Some("0xabcd")
        );

        assert_eq!(named(&HeaderMap::new()), None);
        assert_eq!(named(&dock_cookie("studio_session=")), None);
        assert_eq!(
            named(&dock_cookie(&format!(
                "studio_session={}",
                kittiwake_dock::create_session(&other, "0xAbCd", DOCK_NOW)
            ))),
            None,
            "a token signed with another secret is not a session"
        );
        assert_eq!(
            crate::handlers::session_claim(
                &dock_secret(),
                &dock_cookie(&format!("studio_session={token}")),
                DOCK_NOW + kittiwake_dock::SESSION_TTL_SECS + 1
            ),
            None,
            "an expired session stays expired"
        );
    }

    fn hdr(k: &str, v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
        h
    }

    const SECRET: &str = "an-edge-secret-nobody-else-has";

    // ── CORS ─────────────────────────────────────────────────────────────────
    //
    // The layer is built here rather than driven through a full request, because what matters is
    // which headers it is configured to send and a `CorsLayer` will not tell you that afterwards.
    // The assertions are on the decision - allowed or not - rather than on tower-http's output.

    #[test]
    fn no_origins_means_no_layer_at_all() {
        assert!(super::cors_layer(&[], &[]).is_none());
        // Not a blanket "then allow everything": absent must mean absent, which is what the
        // service does today and what makes adding this safe to deploy before anything uses it.
        assert!(super::cors_layer(&["not a header value\n".to_string()], &[]).is_none());
    }

    /// The preview pattern, and every host it must NOT admit.
    #[test]
    fn a_pattern_matches_this_project_and_nothing_else() {
        let p = ["https://graph-dashboard-|.vercel.app".to_string()];

        for allowed in [
            "https://graph-dashboard-83cavk4bw-nbgn.vercel.app",
            "https://graph-dashboard-git-pete-a-branch-nbgn.vercel.app",
        ] {
            assert!(
                super::matches_pattern(allowed, &p),
                "{allowed} should match"
            );
        }

        for refused in [
            // Somebody else's project on the same platform.
            "https://someone-elses-app-nbgn.vercel.app",
            // A host that ends with the suffix but is registered by someone else. This is why the
            // suffix must be a whole label.
            "https://graph-dashboard-x-nbgnvercel.app",
            // http, and a lookalike apex.
            "http://graph-dashboard-x-nbgn.vercel.app",
            "https://graph-dashboard-x-nbgn.vercel.app.evil.example",
            // The two halves with nothing between them: a host neither end was written to name.
            "https://graph-dashboard-.vercel.app",
        ] {
            assert!(
                !super::matches_pattern(refused, &p),
                "{refused} must not match"
            );
        }
    }

    #[test]
    fn no_patterns_matches_nothing() {
        assert!(!super::matches_pattern("https://anything.example", &[]));
    }

    #[test]
    fn a_configured_origin_produces_a_layer() {
        assert!(
            super::cors_layer(&["https://www.lodestar-dashboard.com".to_string()], &[]).is_some()
        );
    }

    /// One unparseable entry must not take the valid ones down with it, and must not silently
    /// produce a layer allowing nobody either - which would read as CORS being on.
    #[test]
    fn a_bad_entry_beside_a_good_one_keeps_the_good_one() {
        assert!(
            super::cors_layer(
                &[
                    "https://www.lodestar-dashboard.com".to_string(),
                    "not a header value\n".to_string(),
                ],
                &[],
            )
            .is_some()
        );
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// The regression that 400'd three routes in production for twenty minutes.
    ///
    /// Base58 is case-sensitive, so a normaliser that lowercases turns a valid CID into rubbish.
    /// Both spellings must reach the same id, because the frontend sends one and the nest stores
    /// the other.
    #[test]
    fn both_spellings_of_a_deployment_reach_the_same_id() {
        let cid = "Qmd5j2CeMs5NBUASQWjGbFmFpxGWhwKbgrTBZwV8hj65QJ";
        let hex = "0xdb0c77a3184bf017abafb7606794d77ff53d9a59a0bc1dc23f1a762bd1e631ff";
        assert_eq!(crate::handlers::deployment_id(cid), hex);
        assert_eq!(crate::handlers::deployment_id(hex), hex);
        // Mixed case hex is still hex; only the CID form is case-sensitive.
        assert_eq!(crate::handlers::deployment_id(&hex.to_uppercase()), hex);
        assert_eq!(crate::handlers::deployment_id(&format!("  {cid}  ")), hex);
    }

    /// Anything that is neither is passed through for the SQL builder to refuse, rather than being
    /// mangled into something that looks plausible.
    #[test]
    fn nonsense_is_left_for_the_validator_to_refuse() {
        assert_eq!(crate::handlers::deployment_id("' OR 1=1 --"), "' or 1=1 --");
        assert_eq!(crate::handlers::deployment_id(""), "");
    }

    #[test]
    fn a_forwarded_header_from_a_stranger_is_ignored() {
        let peer: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let h = hdr("x-forwarded-for", "1.2.3.4");
        assert_eq!(
            client_ip(peer, &h, Some(SECRET)),
            ip("203.0.113.9"),
            "a direct caller is its own address, whatever it claims"
        );
    }

    /// The one that made this whole change necessary. Behind the proxy, `X-Forwarded-For` alone is
    /// not evidence: anyone can send one. Without the edge secret the caller is Caddy's peer, which
    /// Caddy names and nobody can forge.
    #[test]
    fn a_forwarded_header_without_the_edge_secret_names_nobody() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let h = headers(&[(CLIENT_HEADER, "1.2.3.4"), ("x-real-ip", "198.51.100.7")]);
        assert_eq!(client_ip(peer, &h, Some(SECRET)), ip("198.51.100.7"));
        assert_eq!(client_ip(peer, &h, None), ip("198.51.100.7"));
    }

    /// And with it, the browser at the far end gets its own bucket - which is the entire point.
    #[test]
    fn the_edge_secret_makes_the_real_client_visible() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let h = headers(&[
            (CLIENT_HEADER, "1.2.3.4"),
            ("x-real-ip", "198.51.100.7"),
            (EDGE_HEADER, SECRET),
        ]);
        assert_eq!(client_ip(peer, &h, Some(SECRET)), ip("1.2.3.4"));
    }

    /// A wrong secret must be worth exactly as much as no secret. Anything else and guessing is
    /// cheaper than not guessing.
    #[test]
    fn a_wrong_or_truncated_secret_earns_nothing() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        for attempt in [
            "",
            "wrong",
            &SECRET[..SECRET.len() - 1],
            "an-edge-secret-nobody-else-hasX",
        ] {
            let h = headers(&[
                (CLIENT_HEADER, "1.2.3.4"),
                ("x-real-ip", "198.51.100.7"),
                (EDGE_HEADER, attempt),
            ]);
            assert_eq!(
                client_ip(peer, &h, Some(SECRET)),
                ip("198.51.100.7"),
                "{attempt:?} must not buy the right to name a client"
            );
        }
    }

    /// If the service has no secret configured, a caller presenting one must not be able to invent
    /// the comparison. Absent means absent.
    #[test]
    fn an_unconfigured_secret_cannot_be_satisfied() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let h = headers(&[
            (CLIENT_HEADER, "1.2.3.4"),
            ("x-real-ip", "198.51.100.7"),
            (EDGE_HEADER, ""),
        ]);
        assert_eq!(client_ip(peer, &h, None), ip("198.51.100.7"));
    }

    /// A proxy that sets the forwarded chain but not `X-Real-IP`: the rightmost entry is the hop
    /// nearest us, which is the same fact under a different name.
    #[test]
    fn the_rightmost_forwarded_entry_stands_in_for_a_missing_real_ip() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let h = hdr("x-forwarded-for", "1.2.3.4, 198.51.100.7");
        assert_eq!(client_ip(peer, &h, Some(SECRET)), ip("198.51.100.7"));
    }

    /// Nothing usable at all is loopback rather than a guess - one shared bucket, which is the
    /// conservative direction to fail in.
    #[test]
    fn no_usable_header_falls_back_rather_than_inventing() {
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(
            client_ip(peer, &HeaderMap::new(), Some(SECRET)),
            ip("127.0.0.1")
        );
        let h = headers(&[("x-real-ip", "not an address"), (EDGE_HEADER, SECRET)]);
        assert_eq!(client_ip(peer, &h, Some(SECRET)), ip("127.0.0.1"));
    }

    #[test]
    fn the_budget_is_per_caller_and_exact() {
        let limits = Limits::new(10, 3, 5, vec![]);
        let a: IpAddr = "1.1.1.1".parse().unwrap();
        let b: IpAddr = "2.2.2.2".parse().unwrap();

        // Burst of 3 on the read budget, then refusal.
        for i in 0..3 {
            assert!(
                limits.check(&limits.read, a).is_ok(),
                "call {i} should pass"
            );
        }
        let err = limits.check(&limits.read, a).unwrap_err();
        assert_eq!(err.code(), "rate_limited");
        assert!(err.retry_after().is_some());

        // A different caller is unaffected: the limit is per key, not global.
        assert!(limits.check(&limits.read, b).is_ok());
    }

    #[test]
    fn exhausting_the_sql_budget_does_not_lock_out_the_dashboard() {
        let limits = Limits::new(1, 5, 5, vec![]);
        let ip: IpAddr = "1.1.1.1".parse().unwrap();
        while limits.check(&limits.sql, ip).is_ok() {}
        assert!(
            limits.check(&limits.read, ip).is_ok(),
            "budgets must be separate"
        );
    }

    /// The bug this guards: a burst larger than the budget makes the budget decorative.
    #[test]
    fn a_burst_can_never_exceed_the_budget_it_belongs_to() {
        let limits = Limits::new(2, 2, 2, vec![]);
        let ip: IpAddr = "9.9.9.9".parse().unwrap();
        let mut admitted = 0;
        while limits.check(&limits.read, ip).is_ok() {
            admitted += 1;
            assert!(admitted <= 2, "admitted {admitted} against a budget of 2");
        }
        assert_eq!(admitted, 2);
    }

    #[test]
    fn an_exempt_caller_is_never_refused() {
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let limits = Limits::new(1, 1, 1, vec![ip]);
        for _ in 0..50 {
            assert!(limits.check(&limits.sql, ip).is_ok());
        }
    }

    #[test]
    fn every_error_says_no_store_so_an_edge_cannot_cache_a_failure() {
        let resp = ErrorResponse(ApiError::NestBusy { retry_after: 2 }).into_response();
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "2");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn a_clock_is_available_for_the_retry_hint() {
        // Guards the governor API used above; a version bump that changes it fails here loudly.
        let _ = DefaultClock::default().now();
    }
}

#[cfg(test)]
mod readiness_tests {
    /// **410 Gone is a decision, not an outage.**
    ///
    /// `dips-sepolia` was retired upstream on 2026-09-12 and `/ready` went to 503 and stayed
    /// there. Nothing gates on that endpoint today, which is the only reason it was merely noise
    /// rather than an outage of our own making, and a permanent alarm about somebody's deliberate
    /// decision is the thing that teaches people to stop reading an alarm at all.
    ///
    /// This pins the discrimination itself rather than the handler, which needs a live gate: a
    /// retired nest is matched on its error variant, and every other failure still counts.
    #[test]
    fn a_retired_nest_is_told_apart_from_a_broken_one() {
        use kittiwake_nest::NestError;
        let retired = |e: &NestError| matches!(e, NestError::Http { status: 410, .. });

        assert!(retired(&NestError::Http {
            status: 410,
            reason: String::new()
        }));

        // Everything else is a nest that should still hold readiness down.
        assert!(!retired(&NestError::Http {
            status: 500,
            reason: String::new()
        }));
        assert!(!retired(&NestError::Http {
            status: 503,
            reason: String::new()
        }));
        assert!(!retired(&NestError::Timeout));
        assert!(!retired(&NestError::Transport("connection refused".into())));
        assert!(!retired(&NestError::Decode("not json".into())));

        // And the message is not what decides it: this one says 410 and is not a retirement.
        assert!(!retired(&NestError::Transport("410 blocks behind".into())));
    }
}

#[cfg(test)]
mod envelope_tests {
    use super::*;
    use tower::ServiceExt;

    pub(super) fn app(cors: bool) -> Router {
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            None,
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        );
        let st = if cors {
            st.with_cors(
                Some(vec!["https://www.lodestar-dashboard.com".into()]),
                None,
            )
        } else {
            st
        };
        let peer: SocketAddr = "203.0.113.9:4000".parse().unwrap();
        router(st).layer(axum::extract::connect_info::MockConnectInfo(peer))
    }

    async fn send(app: Router, req: axum::http::Request<axum::body::Body>) -> Response {
        app.oneshot(req).await.unwrap()
    }

    /// Status, and the `error` code of a body that must be the JSON envelope.
    async fn envelope_of(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(ct.starts_with("application/json"), "{status} had {ct:?}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("a JSON body");
        assert!(body["message"].is_string(), "{body}");
        (status, body["error"].as_str().unwrap().to_string())
    }

    fn req(
        method: &str,
        uri: &str,
        ct: Option<&str>,
        body: &str,
    ) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(ct) = ct {
            b = b.header(header::CONTENT_TYPE, ct);
        }
        b.body(axum::body::Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn a_malformed_query_string_is_a_json_bad_request() {
        let resp = send(app(false), req("GET", "/api/indexers?first=abc", None, "")).await;
        assert_eq!(
            envelope_of(resp).await,
            (StatusCode::BAD_REQUEST, "bad_request".into())
        );
    }

    #[tokio::test]
    async fn a_malformed_path_parameter_is_a_json_bad_request() {
        let resp = send(app(false), req("GET", "/api/support/abc", None, "")).await;
        assert_eq!(
            envelope_of(resp).await,
            (StatusCode::BAD_REQUEST, "bad_request".into())
        );
    }

    #[tokio::test]
    async fn gateway_qos_refuses_a_bad_request_before_it_needs_the_database() {
        for uri in [
            "/api/indexer/not-an-address/gateway-qos",
            "/api/gateway-qos?day=2001-01-01",
            "/api/gateway-qos?day=2999-01-01",
            "/api/gateway-qos?day=yesterday",
            "/api/indexer/0x0000000000000000000000000000000000000001/gateway-qos/deployments?day=2001-01-01",
        ] {
            let resp = send(app(false), req("GET", uri, None, "")).await;
            assert_eq!(
                envelope_of(resp).await,
                (StatusCode::BAD_REQUEST, "bad_request".into()),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn gateway_qos_without_a_database_is_unavailable_not_empty() {
        for uri in [
            "/api/gateways/qos",
            "/api/gateway-qos",
            "/api/indexer/0x0000000000000000000000000000000000000001/gateway-qos",
            "/api/indexer/0x0000000000000000000000000000000000000001/gateway-qos/deployments",
        ] {
            let resp = send(app(false), req("GET", uri, None, "")).await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_body_of_the_wrong_type_or_shape_is_a_json_bad_request() {
        for (ct, body) in [
            ("text/plain", "hello"),
            ("application/json", r#"{"dataset":1}"#),
        ] {
            let resp = send(app(false), req("POST", "/api/sql/query", Some(ct), body)).await;
            assert_eq!(
                envelope_of(resp).await,
                (StatusCode::BAD_REQUEST, "bad_request".into()),
                "{ct} {body}"
            );
        }
    }

    async fn message_of(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn an_oversized_sql_query_is_refused_without_reaching_the_parser() {
        let ct = Some("application/json");
        // Over the 16,384-byte query cap, under the body limit: screen() refuses it, naming the limit.
        let long = format!("SELECT 1{}", " + 1".repeat(5000));
        let body = serde_json::json!({"dataset": "staking", "q": long}).to_string();
        let resp = send(app(false), req("POST", "/api/sql/query", ct, &body)).await;
        let (status, msg) = message_of(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("16384"), "{msg}");

        // Over the 64 KiB body limit: the JSON extractor refuses it before any handler code runs.
        let pad = "x".repeat(100 * 1024);
        let body =
            serde_json::json!({"dataset": "staking", "q": "SELECT 1", "pad": pad}).to_string();
        let resp = send(app(false), req("POST", "/api/sql/query", ct, &body)).await;
        let (status, msg) = message_of(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!msg.contains("16384"), "{msg}");
        assert!(
            msg.to_lowercase().contains("length") || msg.to_lowercase().contains("limit"),
            "{msg}"
        );
    }

    /// The two seeded addresses are answered from the cache the single form fills; the third has
    /// to ask mainnet, which here refuses every connection.
    #[tokio::test]
    async fn a_batch_of_ens_lookups_answers_a_map_from_the_shared_cache() {
        let named = "0xd8da6bf26964af9d7eed9e03e53415d37aa96045";
        let nameless = "0x000000000000000000000000000000000000dead";
        let unknown = "0x00000000000000000000000000000000000000aa";
        let store = kittiwake_cache::Store::new(64);
        for (address, name) in [
            (named, serde_json::json!("vitalik.eth")),
            (nameless, serde_json::Value::Null),
        ] {
            let key =
                kittiwake_cache::key(1, "ext", "ens", &serde_json::json!({ "subject": address }));
            let entry = kittiwake_cache::Entry::new(
                serde_json::json!({ "ensName": name }),
                Default::default(),
            );
            store.insert(key, entry).await;
        }
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mainnet = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, store, 1).with_chain(Some(
            kittiwake_chain::Chain::new("http://127.0.0.1:9", Some(mainnet)),
        ));
        let app = |limits: Limits| {
            router(state(
                limits,
                None,
                read.clone(),
                None,
                None,
                kittiwake_ext::Ipfs::default(),
                None,
                None,
                None,
                None,
            ))
            .layer(axum::extract::connect_info::MockConnectInfo(
                SocketAddr::from(([203, 0, 113, 9], 1)),
            ))
        };
        let json = |resp: Response| async move {
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        };
        let generous = || Limits::new(1000, 1000, 1000, Vec::new());

        let uri = format!(
            "/api/ens?addresses={},{nameless},%20{unknown},not-an-address",
            named.to_uppercase().replace("0X", "0x")
        );
        let (status, body) = json(send(app(generous()), req("GET", &uri, None, "")).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["ensNames"],
            serde_json::json!({ named: "vitalik.eth", nameless: null, "not-an-address": null })
        );
        assert_eq!(body["unresolved"], serde_json::json!([unknown]));
        assert_eq!(body["provenance"]["served_from"], "cache");

        // The single form reads the same entries.
        let (_, one) = json(
            send(
                app(generous()),
                req("GET", &format!("/api/ens?address={named}"), None, ""),
            )
            .await,
        )
        .await;
        assert_eq!(one["ensName"], "vitalik.eth");

        // Every lookup failing is a failure, not a map of nothing.
        let resp = send(
            app(generous()),
            req("GET", &format!("/api/ens?addresses={unknown}"), None, ""),
        )
        .await;
        assert_eq!(
            envelope_of(resp).await,
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable".into())
        );

        let too_many = (0..101)
            .map(|i| format!("0x{i:040x}"))
            .collect::<Vec<_>>()
            .join(",");
        for bad in [too_many.as_str(), "", "%20,%20"] {
            let resp = send(
                app(generous()),
                req("GET", &format!("/api/ens?addresses={bad}"), None, ""),
            )
            .await;
            assert_eq!(
                envelope_of(resp).await,
                (StatusCode::BAD_REQUEST, "bad_request".into()),
                "{bad}"
            );
        }

        // A hundred addresses spend ten read tokens, so fifteen admit one batch and not two.
        let hundred = (0..100)
            .map(|i| format!("0x{i:040x}"))
            .collect::<Vec<_>>()
            .join(",");
        let tight = app(Limits::new(1000, 15, 1000, Vec::new()));
        let batch = || req("GET", &format!("/api/ens?addresses={hundred}"), None, "");
        assert_ne!(
            send(tight.clone(), batch()).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            send(tight, batch()).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    /// The chart reads the last week as the one in progress and labels its window in months.
    #[tokio::test]
    async fn developer_activity_ends_on_the_current_week_of_its_own_window() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let nest = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |req: &wiremock::Request| {
                if req.url.path().ends_with("/ready") {
                    return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "ready": true, "lag_blocks": 0, "tip": 1, "last_block": 1,
                        "sealed_through": 1, "stalled": false
                    }));
                }
                let rows: Vec<_> = [200, 20, 0]
                    .into_iter()
                    .map(|d| serde_json::json!({ "createdAt": now - d * 86_400 }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "count": rows.len(), "rows": rows,
                    "provenance": {"as_of": 1, "sealed_through": 1, "source": "mock"}
                }))
            })
            .mount(&nest)
            .await;
        let mut cfg = kittiwake_nest::NestConfig::new(nest.uri());
        for n in NestId::ALL {
            cfg.base_paths.insert(n, format!("/{}", n.as_str()));
        }
        let read = kittiwake_read::ReadCtx::new(
            kittiwake_nest::NestGate::new(cfg).unwrap(),
            kittiwake_cache::Store::new(64),
            1,
        );
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            None,
            read,
            None,
            None,
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        );
        let app = router(st).layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([203, 0, 113, 9], 1)),
        ));
        let data = |uri: &'static str| {
            let app = app.clone();
            async move {
                let resp = send(app, req("GET", uri, None, "")).await;
                assert_eq!(resp.status(), StatusCode::OK, "{uri}");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["data"].clone()
            }
        };

        for (uri, months) in [
            ("/api/developer-activity", 12),
            ("/api/developer-activity?days=30", 1),
        ] {
            let d = data(uri).await;
            assert_eq!(d["windowMonths"], months, "{uri}");
            let weeks = d["weeks"].as_array().unwrap();
            assert_eq!(weeks.last().unwrap()["partial"], true, "{uri}: {d}");
            assert_eq!(
                weeks.iter().filter(|w| w["partial"] == true).count(),
                1,
                "{uri}"
            );
        }
    }

    /// Declared query structs must still take what the free-form maps took.
    #[tokio::test]
    async fn the_directory_and_pnl_still_read_their_query_strings() {
        let status = |uri: &str| {
            let uri = uri.to_string();
            async move { send(app(false), req("GET", &uri, None, "")).await.status() }
        };
        let pnl = "/api/indexer/0x00000000000000000000000000000000000000aa/pnl";
        for uri in [
            format!(
                "{pnl}?window=7&chains=mainnet,xdai&cost_mainnet=1800&overhead=300&grtPrice=0.1"
            ),
            format!("{pnl}?window=nonsense&cost_xdai=lots"),
            "/api/subgraph-directory?first=&signalMin=%205%20&sort=ratio&unknown=1".to_string(),
        ] {
            let got = status(&uri).await;
            assert!(
                got.is_server_error(),
                "{uri} answered {got}, not the nest's absence"
            );
        }
        assert_eq!(
            status("/api/subgraph-directory?first=abc").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn the_ipfs_proxy_forwards_only_what_graph_cli_calls() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let ipfs = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&ipfs)
            .await;
        // A database that counts who connects, so an admitted request is seen reaching the key
        // lookup that stands before the upstream.
        let postgres = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = postgres.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = postgres.accept().await {
                seen.fetch_add(1, SeqCst);
                drop(socket);
            }
        });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy(&format!("postgres://unused:unused@127.0.0.1:{port}/unused"))
            .unwrap();
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        let st = state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            Some(pool),
            read,
            None,
            None,
            kittiwake_ext::Ipfs::new(&ipfs.uri()),
            None,
            None,
            None,
            None,
        );
        let peer: SocketAddr = "203.0.113.9:4000".parse().unwrap();
        let app = router(st).layer(axum::extract::connect_info::MockConnectInfo(peer));
        let call = |method: &str, path: &str| {
            axum::http::Request::builder()
                .method(method)
                .uri(format!("/api/studio/ipfs/{path}"))
                .header(header::AUTHORIZATION, "Bearer a-deploy-key")
                .body(axum::body::Body::empty())
                .unwrap()
        };

        let missing = (StatusCode::NOT_FOUND, "not_found");
        let wrong_method = (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
        for (method, path, want) in [
            ("POST", "api/v0/pin/rm?arg=Qm", missing),
            ("POST", "api/v0/config?arg=Addresses", missing),
            ("POST", "api/v0/add/../pin/rm", missing),
            ("POST", "api/v0/version", missing),
            ("GET", "api/v0/add", wrong_method),
            ("DELETE", "api/v0/pin/add", wrong_method),
        ] {
            let resp = send(app.clone(), call(method, path)).await;
            if want == wrong_method {
                assert_eq!(resp.headers()[header::ALLOW], "POST", "{method} {path}");
            }
            assert_eq!(
                envelope_of(resp).await,
                (want.0, want.1.to_string()),
                "{method} {path}"
            );
        }
        assert_eq!(connections.load(SeqCst), 0);
        assert!(ipfs.received_requests().await.unwrap().is_empty());

        for path in [
            "api/v0/add?stream-channels=true&progress=false",
            "api/v0/pin/add?arg=QmTz",
            "api/v0/cat?arg=QmTz",
        ] {
            let before = connections.load(SeqCst);
            let resp = send(app.clone(), call("POST", path)).await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(
                connections.load(SeqCst) > before,
                "{path} never reached the deploy key check"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_route_is_a_json_not_found() {
        let resp = send(app(false), req("GET", "/api/no-such-route", None, "")).await;
        assert_eq!(
            envelope_of(resp).await,
            (StatusCode::NOT_FOUND, "not_found".into())
        );
    }

    #[tokio::test]
    async fn the_wrong_method_is_a_json_405_that_still_says_what_is_allowed() {
        let resp = send(app(false), req("GET", "/api/subgraph-names", None, "")).await;
        assert!(
            resp.headers().contains_key(header::ALLOW),
            "{:?}",
            resp.headers()
        );
        assert_eq!(
            envelope_of(resp).await,
            (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed".into())
        );
    }

    /// A browser hides every response header outside this list from the page's script.
    #[tokio::test]
    async fn cors_exposes_the_headers_the_service_actually_sets() {
        let request = axum::http::Request::builder()
            .uri("/api/no-such-route")
            .header(header::ORIGIN, "https://www.lodestar-dashboard.com")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = send(app(true), request).await;
        let exposed = resp.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        for name in [
            "x-kittiwake-served-from",
            "x-kittiwake-stale",
            "x-kittiwake-age",
            "x-kittiwake-as-of",
            "x-kittiwake-sealed-through",
            "x-kittiwake-degraded",
            "retry-after",
        ] {
            assert!(
                exposed.split(',').any(|h| h.trim() == name),
                "{name} in {exposed}"
            );
        }
        assert!(
            !exposed.contains("x-kittiwake-source"),
            "never set: {exposed}"
        );
    }
}

#[cfg(test)]
mod observability_tests {
    use super::*;
    use tower::ServiceExt;

    fn recorder() -> metrics_exporter_prometheus::PrometheusRecorder {
        metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder()
    }

    #[tokio::test]
    async fn a_request_is_timed_under_its_route_template_and_status() {
        let rec = recorder();
        let _guard = metrics::set_default_local_recorder(&rec);
        let app = envelope_tests::app(false);
        for uri in ["/api/support/abc", "/api/support/def", "/api/no-such-route"] {
            let req = axum::http::Request::get(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            app.clone().oneshot(req).await.unwrap();
        }
        let text = rec.handle().render();
        let line = |needle: &str| {
            text.lines()
                .any(|l| l.starts_with("http_request_duration_seconds_count") && l.contains(needle))
        };
        assert!(
            line(r#"route="/api/support/{number}""#) && line(r#"status="400""#),
            "{text}"
        );
        assert!(
            line(r#"route="unmatched""#) && line(r#"status="404""#),
            "{text}"
        );
        assert!(
            !text.contains("abc") && !text.contains("def"),
            "a raw path reached a label: {text}"
        );
    }

    #[test]
    fn a_refusal_says_which_budget_refused() {
        let rec = recorder();
        let _guard = metrics::set_default_local_recorder(&rec);
        let limits = Limits::new(1, 1, 1, Vec::new());
        let ip: IpAddr = [203, 0, 113, 7].into();
        for _ in 0..50 {
            let _ = limits.check(&limits.sql, ip);
            let _ = limits.check(&limits.read, ip);
        }
        let text = rec.handle().render();
        assert!(
            text.contains(r#"rate_limited_total{budget="sql"}"#),
            "{text}"
        );
        assert!(
            text.contains(r#"rate_limited_total{budget="read"}"#),
            "{text}"
        );
    }
}

#[cfg(test)]
mod health_memo_tests {
    use super::HealthMemo;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A burst of health probes costs one assessment, and the next one comes only once it is old.
    #[tokio::test]
    async fn a_burst_of_probes_costs_one_assessment() {
        let memo = Arc::new(HealthMemo::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let probe = |fresh_for: Duration| {
            let (memo, runs) = (memo.clone(), runs.clone());
            async move {
                memo.get_or_refresh(fresh_for, || async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    runs.fetch_add(1, Ordering::SeqCst)
                })
                .await
            }
        };

        let burst =
            futures::future::join_all((0..50).map(|_| probe(Duration::from_secs(60)))).await;
        assert!(burst.iter().all(|n| *n == 0));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        probe(Duration::ZERO).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod dock_session_tests {
    use super::*;
    use tower::ServiceExt;

    fn secret() -> kittiwake_dock::Secret {
        kittiwake_dock::Secret::new("a-studio-session-secret-of-adequate-length").unwrap()
    }

    fn dock_state(limits: Limits, pool: Option<kittiwake_db::Pool>) -> AppState {
        let gate =
            kittiwake_nest::NestGate::new(kittiwake_nest::NestConfig::new("http://127.0.0.1:9"))
                .unwrap();
        let read = kittiwake_read::ReadCtx::new(gate, kittiwake_cache::Store::new(64), 1);
        state(
            limits,
            pool,
            read,
            None,
            Some(Studio {
                secret: secret(),
                bounty_board_address: Some("0x0000000000000000000000000000000000000001".into()),
                spent_nonces: Default::default(),
            }),
            kittiwake_ext::Ipfs::default(),
            None,
            None,
            None,
            None,
        )
    }

    fn call(
        method: &str,
        uri: &str,
        from: [u8; 4],
        cookie: Option<&str>,
        body: &str,
    ) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        let mut req = b.body(axum::body::Body::from(body.to_string())).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((from, 1))));
        req
    }

    fn cookie_for(address: &str, issued_at: i64) -> String {
        format!(
            "studio_session={}",
            kittiwake_dock::create_session(&secret(), address, issued_at)
        )
    }

    /// The cookie a response sets, as a request would send it back.
    fn set_cookie(resp: &Response) -> Option<String> {
        let v = resp.headers().get(header::SET_COOKIE)?.to_str().ok()?;
        Some(v.split(';').next()?.to_string())
    }

    #[tokio::test]
    async fn one_session_spends_one_mutation_budget_from_any_address() {
        let app = router(dock_state(Limits::new(1000, 1000, 1, Vec::new()), None));
        let cookie = cookie_for(
            "0x00000000000000000000000000000000000000aa",
            handlers::now(),
        );
        let first = app
            .clone()
            .oneshot(call(
                "DELETE",
                "/api/studio/subgraphs/1",
                [203, 0, 113, 1],
                Some(&cookie),
                "",
            ))
            .await
            .unwrap();
        assert_ne!(first.status(), StatusCode::TOO_MANY_REQUESTS);
        let elsewhere = app
            .clone()
            .oneshot(call(
                "DELETE",
                "/api/studio/subgraphs/1",
                [198, 51, 100, 7],
                Some(&cookie),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(elsewhere.status(), StatusCode::TOO_MANY_REQUESTS);

        // Without a session the second address still has its own budget.
        let anonymous = app
            .oneshot(call(
                "DELETE",
                "/api/studio/subgraphs/1",
                [192, 0, 2, 9],
                None,
                "",
            ))
            .await
            .unwrap();
        assert_ne!(anonymous.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn reconciling_a_bounty_needs_a_session() {
        let app = router(dock_state(Limits::new(1000, 1000, 1000, Vec::new()), None));
        let resp = app
            .oneshot(call(
                "PATCH",
                "/api/studio/bounties/1",
                [203, 0, 113, 1],
                None,
                "{}",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    async fn test_pool() -> kittiwake_db::Pool {
        let url =
            std::env::var("KITTIWAKE_TEST_DATABASE_URL").expect("KITTIWAKE_TEST_DATABASE_URL");
        let pool = kittiwake_db::connect(&url, 2).await.unwrap();
        kittiwake_db::ensure_studio_sign_outs_table(&pool)
            .await
            .unwrap();
        pool
    }

    async fn status_of(app: &Router, cookie: &str) -> StatusCode {
        app.clone()
            .oneshot(call(
                "GET",
                "/api/studio/deploy-key",
                [203, 0, 113, 1],
                Some(cookie),
                "",
            ))
            .await
            .unwrap()
            .status()
    }

    /// `KITTIWAKE_TEST_DATABASE_URL=postgres://… cargo test -p kittiwake-edge -- --ignored dock_`,
    /// against a database with `db/schema.sql` applied.
    #[tokio::test]
    #[ignore = "needs a Postgres"]
    async fn dock_rotating_a_deploy_key_ends_every_other_session_and_keeps_this_one() {
        let pool = test_pool().await;
        let app = router(dock_state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            Some(pool),
        ));
        let address = format!("0x{:040x}", rand_suffix());
        let now = handlers::now();
        let this = cookie_for(&address, now - 20);
        let other = cookie_for(&address, now - 10);

        let first = app
            .clone()
            .oneshot(call(
                "POST",
                "/api/studio/deploy-key",
                [203, 0, 113, 1],
                Some(&this),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert!(set_cookie(&first).is_none(), "a first key ends nothing");
        assert_eq!(status_of(&app, &other).await, StatusCode::OK);

        let rotated = app
            .clone()
            .oneshot(call(
                "POST",
                "/api/studio/deploy-key",
                [203, 0, 113, 1],
                Some(&this),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(rotated.status(), StatusCode::OK);
        let reissued = set_cookie(&rotated).expect("the rotating session is reissued");
        assert_eq!(status_of(&app, &other).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status_of(&app, &this).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status_of(&app, &reissued).await, StatusCode::OK);
    }

    #[tokio::test]
    #[ignore = "needs a Postgres"]
    async fn dock_a_sign_in_in_the_second_of_a_sign_out_is_a_live_session() {
        use alloy::signers::SignerSync;
        let pool = test_pool().await;
        let app = router(dock_state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            Some(pool.clone()),
        ));
        let wallet = alloy::signers::local::PrivateKeySigner::random();
        let address = wallet.address().to_checksum(None);
        // A sign-out stamped a moment ahead stands in for one in the same second, without
        // depending on where the second boundary falls.
        kittiwake_db::record_sign_out(&pool, &address, handlers::now() + 2)
            .await
            .unwrap();

        let challenge = app
            .clone()
            .oneshot(call("GET", "/api/studio/auth", [203, 0, 113, 1], None, ""))
            .await
            .unwrap();
        let challenge: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(challenge.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let message = kittiwake_dock::sign_in_message(
            "www.lodestar-dashboard.com",
            &address,
            challenge["nonce"].as_str().unwrap(),
            challenge["issuedAt"].as_i64().unwrap(),
        )
        .unwrap();
        let signature = wallet.sign_message_sync(message.as_bytes()).unwrap();
        let body = serde_json::json!({
            "address": address,
            "message": message,
            "signature": format!("0x{}", alloy::hex::encode(signature.as_bytes())),
        });
        let signed_in = app
            .clone()
            .oneshot(call(
                "POST",
                "/api/studio/auth",
                [203, 0, 113, 1],
                None,
                &body.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(signed_in.status(), StatusCode::OK);
        let cookie = set_cookie(&signed_in).unwrap();
        assert_eq!(status_of(&app, &cookie).await, StatusCode::OK);
    }

    /// `KITTIWAKE_TEST_DATABASE_URL=postgres://… cargo test -p kittiwake-edge -- --ignored gateway_`
    #[tokio::test]
    #[ignore = "needs a Postgres"]
    async fn gateway_qos_reads_back_what_the_ingest_wrote() {
        let pool = test_pool().await;
        kittiwake_db::ensure_gateway_qos_tables(&pool)
            .await
            .unwrap();
        let app = router(dock_state(
            Limits::new(1000, 1000, 1000, Vec::new()),
            Some(pool.clone()),
        ));
        let indexer = format!("0x{:040x}", rand_suffix());
        let yesterday = handlers::now().div_euclid(86_400) - 1;
        let row = kittiwake_db::GatewayIndexerDay {
            indexer: indexer.clone(),
            day: yesterday,
            attempts: 40.0,
            failed: Some(4.0),
            latency_p95_ms: Some(300.0),
            ..Default::default()
        };
        let meta = kittiwake_db::GatewayDayMeta {
            source: "test".into(),
            coverage_state: Some("partial".into()),
            final_: true,
            ..Default::default()
        };
        let dep = kittiwake_db::GatewayIndexerDay {
            deployment: "QmTest".into(),
            ..row.clone()
        };
        kittiwake_db::write_gateway_day(&pool, "graphops", yesterday, &meta, &[row], Some(&[dep]))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(call(
                "GET",
                &format!("/api/indexer/{indexer}/gateway-qos?days=3"),
                [203, 0, 113, 1],
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-kittiwake-served-from"], "postgres");
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let g = body["gateways"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["gateway"] == "graphops")
            .unwrap();
        assert_eq!(g["stale"], serde_json::json!(false));
        assert_eq!(g["totals"]["acceptance_rate"], serde_json::json!(0.9));
        assert_eq!(g["days"][0]["latency_p95_ms"], serde_json::json!(300.0));
        // The source said the day had gaps: served, and named as partial.
        assert_eq!(g["partial_days"].as_array().unwrap().len(), 1);

        let day = chrono::DateTime::from_timestamp(yesterday * 86_400, 0)
            .unwrap()
            .date_naive();
        let resp = app
            .clone()
            .oneshot(call(
                "GET",
                &format!("/api/indexer/{indexer}/gateway-qos/deployments?day={day}"),
                [203, 0, 113, 1],
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let g = body["gateways"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["gateway"] == "graphops")
            .unwrap();
        assert_eq!(g["deployments_read"], serde_json::json!(true));
        assert_eq!(g["deployments"][0]["deployment"], "QmTest");
    }

    fn rand_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}
