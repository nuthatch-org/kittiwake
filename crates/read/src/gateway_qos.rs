//! Gateway QoS, shaped for the dashboard: every gateway's account of an indexer side by side.
//!
//! Each gateway keeps the statistics it publishes and nothing is converted into another's. The
//! Foundation oracle gives means and blocks behind, GraphOps gives p95s and seconds of lag; a
//! column a gateway does not publish is null, never a guess.
//!
//! A gateway whose newest stored day is older than the day before yesterday is labelled `stale`,
//! with that day named, rather than served as though it were current. A day its source said has
//! gaps is listed under `partial_days`, and one the source may still change under
//! `provisional_days`: served, never passed off as complete.

use kittiwake_db::{GatewayDay, GatewayDocument, GatewayIndexerDay};
use serde_json::{Value, json};

/// The newest day a source may be on and still be current. Yesterday lands late on both sources.
const STALE_AFTER_DAYS: i64 = 2;

fn num(x: Option<f64>) -> Value {
    x.and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn date(day: i64) -> String {
    chrono::DateTime::from_timestamp(day * 86_400, 0)
        .map(|d| d.date_naive().to_string())
        .unwrap_or_default()
}

fn row(r: &GatewayIndexerDay) -> Value {
    json!({
        "day": date(r.day),
        "attempts": num(Some(r.attempts)),
        "failed": num(r.failed),
        "acceptance_rate": num(r.acceptance_rate),
        "latency_p95_ms": num(r.latency_p95_ms),
        "latency_mean_ms": num(r.latency_mean_ms),
        "lag_p95_seconds": num(r.lag_p95_seconds),
        "blocks_behind_mean": num(r.blocks_behind_mean),
        "blocks_behind_median": num(r.blocks_behind_median),
        "fees_grt": num(r.fees_grt),
        "failure_counts": r.failure_counts,
    })
}

/// Attempts and failures summed, and the acceptance rate those sums give. Averaging the daily rates
/// would weigh a day of three queries the same as a day of three thousand.
fn totals<'a>(rows: impl Iterator<Item = &'a GatewayIndexerDay>) -> Value {
    let (mut attempts, mut failed, mut fees, mut any_failed, mut any_fees) =
        (0.0, 0.0, 0.0, false, false);
    for r in rows {
        attempts += r.attempts;
        if let Some(f) = r.failed {
            failed += f;
            any_failed = true;
        }
        if let Some(f) = r.fees_grt {
            fees += f;
            any_fees = true;
        }
    }
    let rate = (any_failed && attempts > 0.0).then(|| (attempts - failed) / attempts);
    json!({
        "attempts": num(Some(attempts)),
        "failed": num(any_failed.then_some(failed)),
        "acceptance_rate": num(rate),
        "fees_grt": num(any_fees.then_some(fees)),
    })
}

/// What is known about each gateway's coverage: where it reads from, which days are stored, and
/// whether it is current.
fn coverage(gateway: &str, days: &[GatewayDay], today: i64) -> Value {
    let mine: Vec<&GatewayDay> = days.iter().filter(|d| d.gateway == gateway).collect();
    let newest = mine.iter().map(|d| d.day).max();
    let days_where = |f: &dyn Fn(&GatewayDay) -> bool| {
        mine.iter()
            .filter(|d| f(d))
            .map(|d| date(d.day))
            .collect::<Vec<_>>()
    };
    json!({
        "source": mine.last().map(|d| d.meta.source.clone()),
        "stored_days": days_where(&|_| true),
        "partial_days": days_where(&|d| {
            d.meta.coverage_state.as_deref().is_some_and(|c| c != "no_known_gaps")
        }),
        "provisional_days": days_where(&|d| !d.meta.final_),
        "newest_day": newest.map(date),
        "fetched_at": mine.iter().map(|d| d.fetched_at).max(),
        "stale": newest.is_none_or(|n| n < today - STALE_AFTER_DAYS),
    })
}

/// Every gateway the table keeps QoS for, in table order, stored or not: one never read is shown
/// stale with no days rather than left out. A stored key the table no longer names still shows.
fn gateways_in(days: &[GatewayDay]) -> Vec<String> {
    let mut g: Vec<String> = crate::gateways::GATEWAYS
        .iter()
        .filter(|g| g.qos.is_some())
        .map(|g| g.id.to_string())
        .collect();
    for d in days {
        if !g.contains(&d.gateway) {
            g.push(d.gateway.clone());
        }
    }
    g
}

fn named(g: &str, mut v: Value) -> Value {
    v["gateway"] = json!(g);
    v["name"] = json!(crate::gateways::by_id(g).map(|x| x.name));
    v
}

/// `/api/indexer/{address}/gateway-qos`: one indexer's days on every gateway.
///
/// A stored day with no row for the indexer means the gateway measured no attempts to it; a day
/// not stored means nobody knows. The two are kept apart by `stored_days`.
pub fn indexer_answer(
    indexer: &str,
    from: i64,
    to: i64,
    today: i64,
    days: &[GatewayDay],
    rows: &[GatewayIndexerDay],
) -> Value {
    let gateways: Vec<Value> = gateways_in(days)
        .iter()
        .map(|g| {
            let mine: Vec<&GatewayIndexerDay> = rows.iter().filter(|r| &r.gateway == g).collect();
            let mut v = named(g, coverage(g, days, today));
            v["days"] = mine.iter().map(|r| row(r)).collect();
            v["totals"] = totals(mine.into_iter());
            v
        })
        .collect();
    json!({
        "indexer": indexer,
        "from": date(from),
        "to": date(to),
        "gateways": gateways,
    })
}

/// `/api/gateway-qos`: every indexer on one day, per gateway, with each gateway's totals.
pub fn day_answer(day: i64, today: i64, days: &[GatewayDay], rows: &[GatewayIndexerDay]) -> Value {
    let gateways: Vec<Value> = gateways_in(days)
        .iter()
        .map(|g| {
            let mine: Vec<&GatewayIndexerDay> = rows.iter().filter(|r| &r.gateway == g).collect();
            let this = days.iter().find(|d| &d.gateway == g && d.day == day);
            let mut v = named(g, coverage(g, days, today));
            v["stored"] = json!(this.is_some());
            v["day_coverage"] = json!(this.map(|d| &d.meta));
            v["indexers"] = mine
                .iter()
                .map(|r| {
                    let mut x = row(r);
                    x["indexer"] = json!(r.indexer);
                    x
                })
                .collect();
            v["totals"] = totals(mine.into_iter());
            v
        })
        .collect();
    json!({"day": date(day), "gateways": gateways})
}

/// `/api/indexer/{address}/gateway-qos/deployments?day=`: one indexer's deployments on one day,
/// per gateway. A gateway that did not read deployments for the day says so with
/// `deployments_read: false` rather than showing none.
pub fn deployments_answer(
    indexer: &str,
    day: i64,
    today: i64,
    days: &[GatewayDay],
    rows: &[GatewayIndexerDay],
) -> Value {
    let gateways: Vec<Value> = gateways_in(days)
        .iter()
        .map(|g| {
            let this = days.iter().find(|d| &d.gateway == g && d.day == day);
            let mine: Vec<&GatewayIndexerDay> = rows.iter().filter(|r| &r.gateway == g).collect();
            let mut v = named(g, coverage(g, days, today));
            v["deployments_read"] = json!(this.is_some_and(|d| d.deployments_read));
            v["day_coverage"] = json!(this.map(|d| &d.meta));
            v["deployments"] = mine
                .iter()
                .map(|r| {
                    let mut x = row(r);
                    x["deployment"] = json!(r.deployment);
                    x["chain"] = json!((!r.chain.is_empty()).then_some(&r.chain));
                    x
                })
                .collect();
            v["totals"] = totals(mine.into_iter());
            v
        })
        .collect();
    json!({"indexer": indexer, "day": date(day), "gateways": gateways})
}

/// `/api/gateways/qos`: each gateway, its coverage and what it publishes beside its QoS.
pub fn gateways_answer(today: i64, days: &[GatewayDay], docs: &[GatewayDocument]) -> Value {
    let mut names = gateways_in(days);
    for d in docs {
        if !names.contains(&d.gateway) {
            names.push(d.gateway.clone());
        }
    }
    let gateways: Vec<Value> = names
        .iter()
        .map(|g| {
            let mut v = named(g, coverage(g, days, today));
            v["documents"] = docs
                .iter()
                .filter(|d| &d.gateway == g)
                .map(|d| {
                    (
                        d.kind.clone(),
                        json!({"source": d.source, "fetched_at": d.fetched_at, "document": d.document}),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
                .into();
            v
        })
        .collect();
    json!({"gateways": gateways})
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn of<'a>(v: &'a Value, gateway: &str) -> &'a Value {
        v["gateways"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["gateway"] == gateway)
            .unwrap()
    }

    fn day(gateway: &str, d: i64) -> GatewayDay {
        GatewayDay {
            gateway: gateway.into(),
            day: d,
            indexers: 1,
            deployments_read: false,
            meta: kittiwake_db::GatewayDayMeta {
                source: format!("{gateway}-source"),
                coverage_state: Some("no_known_gaps".into()),
                final_: true,
                ..Default::default()
            },
            fetched_at: Utc.timestamp_opt(d * 86_400 + 3_600, 0).unwrap(),
        }
    }

    fn r(gateway: &str, d: i64, attempts: f64, failed: Option<f64>) -> GatewayIndexerDay {
        GatewayIndexerDay {
            gateway: gateway.into(),
            indexer: "0xa".into(),
            day: d,
            attempts,
            failed,
            ..Default::default()
        }
    }

    #[test]
    fn totals_weigh_days_by_attempts_not_by_count() {
        // 3 attempts all failed, then 3000 with none failed: 0.999, not the 0.5 averaging gives.
        let rows = [
            r("graphops", 10, 3.0, Some(3.0)),
            r("graphops", 11, 3000.0, Some(0.0)),
        ];
        let t = totals(rows.iter());
        assert_eq!(t["acceptance_rate"], json!(3000.0 / 3003.0));
    }

    #[test]
    fn a_gateway_without_failure_counts_has_no_rate_rather_than_a_perfect_one() {
        let t = totals([r("x", 10, 50.0, None)].iter());
        assert_eq!(t["acceptance_rate"], Value::Null);
        assert_eq!(t["failed"], Value::Null);
    }

    #[test]
    fn a_source_behind_by_more_than_two_days_is_stale() {
        let today = 100;
        let days = [day("graphops", 98), day("foundation", 97)];
        let v = gateways_answer(today, &days, &[]);
        let g = |name: &str| {
            v["gateways"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["gateway"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(g("graphops")["stale"], json!(false));
        assert_eq!(g("foundation")["stale"], json!(true));
        assert_eq!(g("foundation")["newest_day"], json!(date(97)));
    }

    #[test]
    fn an_unmeasured_day_and_an_unknown_day_stay_apart() {
        let days = [
            day("graphops", 10),
            day("graphops", 11),
            day("foundation", 10),
        ];
        let rows = [
            r("graphops", 10, 5.0, Some(0.0)),
            r("foundation", 10, 7.0, Some(1.0)),
        ];
        let v = indexer_answer("0xa", 10, 11, 12, &days, &rows);
        let gw = v["gateways"].as_array().unwrap();
        let graphops = gw.iter().find(|x| x["gateway"] == "graphops").unwrap();
        // Day 11 is stored with no row for 0xa: measured, zero attempts.
        assert_eq!(graphops["stored_days"].as_array().unwrap().len(), 2);
        assert_eq!(graphops["days"].as_array().unwrap().len(), 1);
        let foundation = gw.iter().find(|x| x["gateway"] == "foundation").unwrap();
        // Day 11 is not stored for the oracle at all: unknown.
        assert_eq!(foundation["stored_days"], json!([date(10)]));
    }

    #[test]
    fn the_day_table_says_whether_each_gateway_has_the_day() {
        let days = [day("graphops", 10), day("foundation", 9)];
        let v = day_answer(10, 11, &days, &[r("graphops", 10, 5.0, Some(1.0))]);
        let gw = v["gateways"].as_array().unwrap();
        assert_eq!(gw[0]["gateway"], "foundation");
        assert_eq!(gw[0]["stored"], json!(false));
        assert_eq!(gw[1]["stored"], json!(true));
        assert_eq!(gw[1]["indexers"][0]["indexer"], "0xa");
    }

    #[test]
    fn documents_hang_off_their_gateway_by_kind() {
        let doc = GatewayDocument {
            gateway: "graphops".into(),
            kind: "constraints".into(),
            source: "portal".into(),
            document: json!({"gateway_version": "27.8.0"}),
            fetched_at: Utc.timestamp_opt(0, 0).unwrap(),
        };
        let v = gateways_answer(1, &[], &[doc]);
        let g = of(&v, "graphops");
        assert_eq!(
            g["documents"]["constraints"]["document"]["gateway_version"],
            "27.8.0"
        );
        assert_eq!(g["stale"], json!(true));
    }

    #[test]
    fn a_gateway_never_read_is_listed_stale_by_name() {
        let v = gateways_answer(12, &[day("graphops", 11)], &[]);
        let f = of(&v, "foundation");
        assert_eq!(f["name"], "The Graph Foundation");
        assert_eq!(f["stale"], json!(true));
        assert_eq!(f["stored_days"], json!([]));
        assert_eq!(of(&v, "graphops")["name"], "GraphOps");
    }

    #[test]
    fn a_gap_and_a_day_still_settling_are_named() {
        let mut gap = day("graphops", 10);
        gap.meta.coverage_state = Some("partial".into());
        let mut settling = day("graphops", 11);
        settling.meta.final_ = false;
        let v = gateways_answer(12, &[gap, settling], &[]);
        assert_eq!(of(&v, "graphops")["partial_days"], json!([date(10)]));
        assert_eq!(of(&v, "graphops")["provisional_days"], json!([date(11)]));
    }

    #[test]
    fn deployments_not_read_are_not_shown_as_none() {
        let mut read = day("foundation", 10);
        read.deployments_read = true;
        let dep = GatewayIndexerDay {
            deployment: "QmD".into(),
            chain: "mainnet".into(),
            ..r("foundation", 10, 4.0, Some(0.0))
        };
        let v = deployments_answer("0xa", 10, 11, &[read, day("graphops", 10)], &[dep]);
        let gw = v["gateways"].as_array().unwrap();
        assert_eq!(gw[0]["deployments_read"], json!(true));
        assert_eq!(gw[0]["deployments"][0]["deployment"], "QmD");
        assert_eq!(gw[1]["deployments_read"], json!(false));
    }
}
