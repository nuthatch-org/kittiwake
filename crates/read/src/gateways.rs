//! Subgraph gateways, told apart by the Graph Tally senders that pay for their queries.
//!
//! The chain records a payer, never a gateway, so the table below is the only place a payer
//! becomes a name. Adding a gateway is one row. A payer missing from it is counted as `other`,
//! not dropped, so the totals still add up to what the chain says.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub struct Gateway {
    pub id: &'static str,
    pub name: &'static str,
    /// Lowercase, as the nest returns payers.
    pub senders: &'static [&'static str],
    /// `None` where the operator has not published one.
    pub aggregator: Option<&'static str>,
    /// The gateway's own page for one indexer, `{indexer}` standing for the address.
    pub indexer_page: Option<&'static str>,
    /// The selection rules the gateway publishes, in its words.
    pub requirements: &'static [&'static str],
    pub source: &'static str,
    /// Where its per-indexer QoS is read from by `ingest-gateway-qos`; `None` where none is kept.
    pub qos: Option<&'static str>,
}

pub const FOUNDATION: &str = "foundation";
pub const GRAPHOPS: &str = "graphops";
pub const LODESTAR: &str = "lodestar";

pub const GATEWAYS: &[Gateway] = &[
    Gateway {
        id: FOUNDATION,
        name: "The Graph Foundation",
        senders: &[
            "0x6aa2ace7ec77c06c1dab1b0afac9d56d9c9d0e50",
            "0xdde4cffd3d9052a9cb618fc05a1cd02be1f2f467",
        ],
        aggregator: Some("https://tap-aggregator.network.thegraph.com"),
        indexer_page: None,
        requirements: &[],
        source: "https://thegraph.com/docs/en/gateways/subgraphs/supply-side/overview/",
        qos: Some("the QoS oracle's DataEdge on Gnosis, through the qos nest"),
    },
    Gateway {
        id: GRAPHOPS,
        name: "GraphOps",
        senders: &[
            "0xdd6a6f76eb36b873c1c184e8b9b9e762fe216490",
            "0xd46b87020ab3e8b4e5a64ec7c0e3496142c5ca1b",
            "0x382411de4eaed896e289e6b57b3f48a766980e1f",
        ],
        aggregator: Some("https://tap-aggregator-arbitrum-one.graphops.xyz"),
        indexer_page: Some("https://indexer-portal.graphops.xyz/indexers/{indexer}"),
        requirements: &[
            "indexer-service 1.7.0 or newer, with /version and /status reachable",
            "an active allocation among the deployment's 100 largest",
            "no more than 30 minutes behind chain head for latest-data queries",
        ],
        source: "https://indexer-portal.graphops.xyz/setup",
        qos: Some(kittiwake_ext::gateway_qos::GRAPHOPS_QOS_API),
    },
    Gateway {
        id: LODESTAR,
        name: "Lodestar",
        senders: &[
            "0x7d14ae5f20cc2f6421317386aa8e79e8728353d9",
            "0xb70781305939a39e74aa918416df1b893e1bd904",
        ],
        aggregator: None,
        indexer_page: None,
        requirements: &[],
        source: "https://github.com/nuthatch-org/gib",
        qos: None,
    },
];

pub const OTHER: &str = "other";

/// No collection from a funding gateway in this long is worth a second look; RAVs are redeemed
/// periodically, so a shorter window flags indexers that are merely between collections.
pub const QUIET_AFTER_SECS: i64 = 30 * 86_400;

pub fn gateway_of(payer: &str) -> Option<&'static Gateway> {
    let payer = payer.to_ascii_lowercase();
    GATEWAYS
        .iter()
        .find(|g| g.senders.contains(&payer.as_str()))
}

pub fn by_id(id: &str) -> Option<&'static Gateway> {
    GATEWAYS.iter().find(|g| g.id == id)
}

fn id_of(payer: &str) -> &'static str {
    gateway_of(payer).map_or(OTHER, |g| g.id)
}

fn wei(r: &Value, key: &str) -> i128 {
    match r.get(key) {
        Some(Value::String(x)) => x.parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_i64().map(i128::from).unwrap_or(0),
        _ => 0,
    }
}

fn int(r: &Value, key: &str) -> i64 {
    match r.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(x)) => x.parse().unwrap_or(0),
        _ => 0,
    }
}

fn text<'a>(r: &'a Value, key: &str) -> &'a str {
    r.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

fn iso_date(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn describe(g: &Gateway) -> Value {
    json!({
        "id": g.id,
        "name": g.name,
        "senders": g.senders,
        "aggregator": g.aggregator,
        "requirements": g.requirements,
        "source": g.source,
        "qos": g.qos,
    })
}

/// Registry order, then `other` last and only if something landed there.
fn ordered_ids(seen: &BTreeSet<&'static str>) -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = GATEWAYS.iter().map(|g| g.id).collect();
    if seen.contains(OTHER) {
        ids.push(OTHER);
    }
    ids
}

fn describe_id(id: &str) -> Value {
    match GATEWAYS.iter().find(|g| g.id == id) {
        Some(g) => describe(g),
        None => json!({
            "id": OTHER,
            "name": "Other payers",
            "senders": [],
            "aggregator": null,
            "requirements": [],
            "source": null,
            "qos": null,
        }),
    }
}

#[derive(Default)]
struct Tally {
    fees: i128,
    collections: i64,
    indexers_paid: BTreeSet<String>,
    indexers_funded: BTreeSet<String>,
    escrow: i128,
    deposited: i128,
    last_collected: i64,
}

/// `/api/gateways`: query fees, collections, indexers paid and escrow per gateway, and the daily
/// series over the last `days`.
pub fn network(
    collections: &[Value],
    daily: &[Value],
    escrow: &[Value],
    now: i64,
    days: i64,
) -> Value {
    let mut t: BTreeMap<&'static str, Tally> = BTreeMap::new();
    for r in collections {
        let e = t.entry(id_of(text(r, "payer"))).or_default();
        e.fees += wei(r, "tokens");
        e.collections += int(r, "collections");
        e.indexers_paid.insert(text(r, "receiver").to_string());
        e.last_collected = e.last_collected.max(int(r, "last_collected"));
    }
    for r in escrow {
        let balance = wei(r, "balance");
        let e = t.entry(id_of(text(r, "payer"))).or_default();
        e.escrow += balance.max(0);
        e.deposited += wei(r, "deposited");
        if balance > 0 {
            e.indexers_funded.insert(text(r, "receiver").to_string());
        }
    }
    let seen: BTreeSet<&'static str> = t.keys().copied().collect();
    let ids = ordered_ids(&seen);

    let gateways: Vec<Value> = ids
        .iter()
        .map(|id| {
            let e = t.remove(id).unwrap_or_default();
            let mut g = describe_id(id);
            let o = g.as_object_mut().expect("describe returns an object");
            o.insert("feesWei".into(), json!(e.fees.to_string()));
            o.insert("collections".into(), json!(e.collections));
            o.insert("indexersPaid".into(), json!(e.indexers_paid.len()));
            o.insert("indexersFunded".into(), json!(e.indexers_funded.len()));
            o.insert("escrowWei".into(), json!(e.escrow.to_string()));
            o.insert("depositedWei".into(), json!(e.deposited.to_string()));
            o.insert(
                "lastCollected".into(),
                if e.last_collected > 0 {
                    json!(e.last_collected)
                } else {
                    Value::Null
                },
            );
            g
        })
        .collect();

    let today = now.div_euclid(86_400);
    let first = today - (days.max(1) - 1);
    let mut by_day: BTreeMap<i64, BTreeMap<&'static str, (i128, i64)>> =
        (first..=today).map(|d| (d, BTreeMap::new())).collect();
    for r in daily {
        let day = int(r, "unix_day");
        if let Some(slot) = by_day.get_mut(&day) {
            let e = slot.entry(id_of(text(r, "payer"))).or_default();
            e.0 += wei(r, "tokens");
            e.1 += int(r, "collections");
        }
    }
    let series: Vec<Value> = by_day
        .into_iter()
        .map(|(day, slot)| {
            let mut fees = serde_json::Map::new();
            let mut cols = serde_json::Map::new();
            for id in &ids {
                let (f, c) = slot.get(id).copied().unwrap_or_default();
                fees.insert((*id).into(), json!(f.to_string()));
                cols.insert((*id).into(), json!(c));
            }
            json!({ "date": iso_date(day * 86_400), "feesWei": fees, "collections": cols })
        })
        .collect();

    json!({ "gateways": gateways, "daily": series, "windowDays": days.max(1) })
}

/// Where this indexer stands with one gateway, as the chain shows it.
fn status(escrow: i128, last_collected: i64, now: i64) -> &'static str {
    if last_collected > 0 && now - last_collected <= QUIET_AFTER_SECS {
        "collecting"
    } else if escrow > 0 {
        "funded_not_collected"
    } else {
        "idle"
    }
}

/// `/api/indexer/{address}/gateways`: one row per gateway, every gateway in the table present
/// whether or not it has touched this indexer.
pub fn indexer(address: &str, collections: &[Value], escrow: &[Value], now: i64) -> Value {
    let mut t: BTreeMap<&'static str, Tally> = BTreeMap::new();
    for r in collections {
        let e = t.entry(id_of(text(r, "payer"))).or_default();
        e.fees += wei(r, "tokens");
        e.collections += int(r, "collections");
        e.last_collected = e.last_collected.max(int(r, "last_collected"));
    }
    for r in escrow {
        let e = t.entry(id_of(text(r, "payer"))).or_default();
        e.escrow += wei(r, "balance").max(0);
        e.deposited += wei(r, "deposited");
    }
    let seen: BTreeSet<&'static str> = t.keys().copied().collect();
    let gateways: Vec<Value> = ordered_ids(&seen)
        .into_iter()
        .map(|id| {
            let e = t.remove(id).unwrap_or_default();
            let mut g = describe_id(id);
            let page = GATEWAYS
                .iter()
                .find(|x| x.id == id)
                .and_then(|x| x.indexer_page)
                .map(|p| p.replace("{indexer}", address));
            let o = g.as_object_mut().expect("describe returns an object");
            o.insert("indexerPage".into(), json!(page));
            o.insert("feesWei".into(), json!(e.fees.to_string()));
            o.insert("collections".into(), json!(e.collections));
            o.insert(
                "lastCollected".into(),
                if e.last_collected > 0 {
                    json!(e.last_collected)
                } else {
                    Value::Null
                },
            );
            o.insert("escrowWei".into(), json!(e.escrow.to_string()));
            o.insert("depositedWei".into(), json!(e.deposited.to_string()));
            o.insert(
                "status".into(),
                json!(status(e.escrow, e.last_collected, now)),
            );
            g
        })
        .collect();

    json!({
        "indexer": address,
        "quietAfterDays": QUIET_AFTER_SECS / 86_400,
        "gateways": gateways,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_169_600; // 2026-12-02T00:00:00Z
    const IX: &str = "0xb43b2cccceada5292732a8c58ae134adefce09bb";
    const FOUNDATION_A: &str = "0x6aa2ace7ec77c06c1dab1b0afac9d56d9c9d0e50";
    const FOUNDATION_B: &str = "0xdde4cffd3d9052a9cb618fc05a1cd02be1f2f467";
    const GRAPHOPS: &str = "0xdd6a6f76eb36b873c1c184e8b9b9e762fe216490";
    const STRANGER: &str = "0x1111111111111111111111111111111111111111";

    fn col(payer: &str, receiver: &str, n: i64, tokens: &str, last: i64) -> Value {
        json!({ "payer": payer, "receiver": receiver, "collections": n, "tokens": tokens, "last_collected": last })
    }

    fn esc(payer: &str, receiver: &str, balance: &str, deposited: &str) -> Value {
        json!({ "payer": payer, "receiver": receiver, "balance": balance, "deposited": deposited })
    }

    fn gw<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["gateways"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("no {id} in {v}"))
    }

    #[test]
    fn every_sender_is_lowercase_and_belongs_to_one_gateway() {
        let mut seen = BTreeSet::new();
        for g in GATEWAYS {
            for s in g.senders {
                assert_eq!(*s, s.to_ascii_lowercase());
                assert!(s.len() == 42 && s.starts_with("0x"), "{s}");
                assert!(seen.insert(*s), "{s} is listed twice");
            }
        }
    }

    #[test]
    fn a_payer_is_matched_whatever_its_case() {
        assert_eq!(
            gateway_of("0xDD6a6f76eb36B873C1C184e8b9b9e762FE216490").map(|g| g.id),
            Some("graphops")
        );
        assert!(gateway_of(STRANGER).is_none());
    }

    /// An indexer paid by both Foundation senders is one indexer, not two.
    #[test]
    fn indexers_paid_is_distinct_across_a_gateways_senders() {
        let rows = [
            col(FOUNDATION_A, IX, 3, "1000", NOW - 10),
            col(FOUNDATION_B, IX, 2, "500", NOW - 20),
            col(GRAPHOPS, IX, 1, "7", NOW - 30),
        ];
        let v = network(&rows, &[], &[], NOW, 7);
        let f = gw(&v, "foundation");
        assert_eq!(f["indexersPaid"], 1);
        assert_eq!(f["collections"], 5);
        assert_eq!(f["feesWei"], "1500");
        assert_eq!(f["lastCollected"], NOW - 10);
        assert_eq!(gw(&v, "graphops")["feesWei"], "7");
    }

    #[test]
    fn wei_is_summed_exactly() {
        let rows = [
            col(GRAPHOPS, IX, 1, "1000159447397253197725", NOW),
            col(GRAPHOPS, STRANGER, 1, "1", NOW),
        ];
        assert_eq!(
            gw(&network(&rows, &[], &[], NOW, 1), "graphops")["feesWei"],
            "1000159447397253197726"
        );
    }

    /// The table's gateways always appear; an unknown payer is kept as `other` so nothing is lost.
    #[test]
    fn an_unknown_payer_is_other_and_listed_last() {
        let v = network(&[col(STRANGER, IX, 1, "9", NOW)], &[], &[], NOW, 1);
        let ids: Vec<&str> = v["gateways"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["foundation", "graphops", "lodestar", "other"]);
        assert_eq!(gw(&v, "other")["feesWei"], "9");
        assert_eq!(gw(&v, "graphops")["feesWei"], "0");
        let quiet = network(&[], &[], &[], NOW, 1);
        assert_eq!(quiet["gateways"].as_array().unwrap().len(), GATEWAYS.len());
    }

    #[test]
    fn only_a_positive_balance_counts_as_funded() {
        let rows = [
            esc(GRAPHOPS, IX, "5", "10"),
            esc(GRAPHOPS, STRANGER, "0", "4"),
            esc(GRAPHOPS, FOUNDATION_A, "-3", "1"),
        ];
        let g = network(&[], &[], &rows, NOW, 1);
        let g = gw(&g, "graphops");
        assert_eq!(g["indexersFunded"], 1);
        assert_eq!(g["escrowWei"], "5");
        assert_eq!(g["depositedWei"], "15");
    }

    /// Every day in the window is present for every gateway, zero where nothing was collected.
    #[test]
    fn the_daily_series_is_dense_and_windowed() {
        let today = NOW / 86_400;
        let daily = [
            json!({ "payer": FOUNDATION_A, "unix_day": today, "collections": 2, "tokens": "10" }),
            json!({ "payer": FOUNDATION_B, "unix_day": today, "collections": 1, "tokens": "5" }),
            json!({ "payer": GRAPHOPS, "unix_day": today - 1, "collections": 4, "tokens": "3" }),
            json!({ "payer": GRAPHOPS, "unix_day": today - 30, "collections": 9, "tokens": "99" }),
        ];
        let v = network(&[], &daily, &[], NOW, 3);
        let s = v["daily"].as_array().unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0]["date"], "2026-11-30");
        assert_eq!(s[2]["date"], "2026-12-02");
        assert_eq!(s[2]["feesWei"]["foundation"], "15");
        assert_eq!(s[2]["collections"]["foundation"], 3);
        assert_eq!(s[1]["feesWei"]["graphops"], "3");
        assert_eq!(s[0]["feesWei"]["graphops"], "0");
    }

    #[test]
    fn the_status_turns_on_a_recent_collection_then_on_escrow() {
        assert_eq!(status(0, NOW - 86_400, NOW), "collecting");
        assert_eq!(
            status(5, NOW - QUIET_AFTER_SECS - 1, NOW),
            "funded_not_collected"
        );
        assert_eq!(status(5, 0, NOW), "funded_not_collected");
        assert_eq!(status(0, NOW - QUIET_AFTER_SECS - 1, NOW), "idle");
        assert_eq!(status(0, 0, NOW), "idle");
    }

    #[test]
    fn an_indexer_sees_every_gateway_with_its_own_page_filled_in() {
        let v = indexer(
            IX,
            &[col(FOUNDATION_A, IX, 4, "100", NOW - 3_600)],
            &[esc(
                GRAPHOPS,
                IX,
                "2000000000000000000",
                "3000000000000000000",
            )],
            NOW,
        );
        let f = gw(&v, "foundation");
        assert_eq!(f["status"], "collecting");
        assert_eq!(f["indexerPage"], Value::Null);
        let g = gw(&v, "graphops");
        assert_eq!(g["status"], "funded_not_collected");
        assert_eq!(g["escrowWei"], "2000000000000000000");
        assert_eq!(
            g["indexerPage"],
            format!("https://indexer-portal.graphops.xyz/indexers/{IX}")
        );
        assert_eq!(g["lastCollected"], Value::Null);
        assert_eq!(g["senders"].as_array().unwrap().len(), 3);
        assert!(
            v["gateways"]
                .as_array()
                .unwrap()
                .iter()
                .all(|g| g["id"] != OTHER)
        );
        assert_eq!(v["quietAfterDays"], 30);
    }
}
