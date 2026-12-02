//! The composite indexer score: twelve dimensions, transparent weights, no black boxes.
//!
//! Ported from `src/lib/risk-score.ts` with the anchors unchanged, because the weights and
//! thresholds are published on the dashboard and a silent drift between the two would make the
//! published table a lie.
//!
//! Two design decisions worth keeping in view, both of which look like bugs until you know why:
//!
//! - **Self-stake is scored on the absolute amount, not as a ratio of total stake.** Attracting
//!   delegation is a sign of trust; scoring the ratio would punish an indexer for being popular.
//! - **Taking everything is a deduction, not a disqualification.** A hundred-percent reward cut
//!   zeroes delegatorCut (4) and delegatorAPY (3) and caps cutStability (2) at five. That is 9
//!   points, so a flawless indexer taking the lot goes from 100 to 91. The score is operator-first
//!   since 2026-12-02: delegator economics carry 12 of the 100 points, because the network no
//!   longer centres on delegation. See kittiwake#14. The hard exclusion
//!   at a cut of 90% or more lives in the one-click delegation filter, which is a different
//!   instrument from this one.
//! - **serviceQuality is the only dimension that measures serving.** It is the QoS job's
//!   peer-relative `q_score`, and the heaviest weight.

use serde::{Deserialize, Serialize};

/// Oracle-sourced eligibility under GIP-0079.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reo {
    Eligible,
    Ineligible,
    /// The oracle could not be read. Neither reward nor punish: a score is a claim about the
    /// indexer, and "we could not check" is a claim about us.
    Unknown,
}

/// The QoS job's peer-relative quality score, as the refresh job found it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ServiceQuality {
    /// `q_score`, 0 to 100.
    Measured(f64),
    /// The QoS data is fresh and this indexer served no measured queries.
    Unmeasured,
    /// The QoS data is missing or stale for everyone, so neutral, as with an unreadable oracle.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grade {
    A,
    B,
    C,
    D,
    F,
}

impl Grade {
    pub fn as_str(self) -> &'static str {
        match self {
            Grade::A => "A",
            Grade::B => "B",
            Grade::C => "C",
            Grade::D => "D",
            Grade::F => "F",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Breakdown {
    pub reo: i32,
    pub allocation_efficiency: i32,
    pub self_stake: i32,
    pub delegator_cut: i32,
    pub over_delegation: i32,
    pub transparency: i32,
    pub delegator_apy: i32,
    pub query_volume: i32,
    pub cut_stability: i32,
    pub delegation_trend: i32,
    pub data_service_diversity: i32,
    /// Breakdowns stored before this dimension existed did not check it, so they read as neutral.
    #[serde(default = "neutral")]
    pub service_quality: i32,
}

fn neutral() -> i32 {
    50
}

impl Breakdown {
    /// A dimension by the name it is published under, or `None` for a name that is not one.
    ///
    /// The names are the wire names rather than the field names, because they are the keys in
    /// `WEIGHTS`, in the JSON the dashboard renders, and in the preference map that
    /// `/api/delegate/recommend` weights. A misspelling that returned zero rather than `None`
    /// would drop a dimension out of the composite without changing anything visible.
    pub fn dimension(&self, name: &str) -> Option<i32> {
        Some(match name {
            "reo" => self.reo,
            "allocationEfficiency" => self.allocation_efficiency,
            "selfStake" => self.self_stake,
            "delegatorCut" => self.delegator_cut,
            "overDelegation" => self.over_delegation,
            "transparency" => self.transparency,
            "delegatorAPY" => self.delegator_apy,
            "queryVolume" => self.query_volume,
            "cutStability" => self.cut_stability,
            "dataServiceDiversity" => self.data_service_diversity,
            "delegationTrend" => self.delegation_trend,
            "serviceQuality" => self.service_quality,
            _ => return None,
        })
    }
}

/// The published weights. They must sum to 100; a test below enforces it, because a weight added
/// without adjusting the others would quietly rescale every score on the site.
pub const WEIGHTS: [(&str, i32); 12] = [
    ("reo", 16),
    ("allocationEfficiency", 12),
    ("selfStake", 12),
    ("delegatorCut", 4),
    ("overDelegation", 2),
    ("transparency", 4),
    ("delegatorAPY", 3),
    ("queryVolume", 8),
    ("cutStability", 2),
    ("dataServiceDiversity", 6),
    ("delegationTrend", 1),
    ("serviceQuality", 30),
];

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub composite: i32,
    pub breakdown: Breakdown,
    pub grade: Grade,
}

/// Everything the score is computed from. All of it comes from the nest or the chain; none of it
/// is opinion.
#[derive(Debug, Clone)]
pub struct Input {
    pub reo: Reo,
    pub self_stake_grt: f64,
    pub last_delegation_parameter_update: i64,
    pub delegator_parameter_cooldown: i64,
    pub allocation_count: i64,
    pub allocated_grt: f64,
    pub provisioned_grt: Option<f64>,
    /// Percent of delegation capacity used. At or above 100 there is no room for a new delegator
    /// without diluting the existing ones.
    pub delegation_utilization: f64,
    pub has_ens: bool,
    pub has_url: bool,
    pub has_display_name: bool,
    pub reward_cut_ppm: f64,
    pub query_fee_cut_ppm: f64,
    /// What delegators actually experience, accounting for the indexer's own stake ratio. Preferred
    /// over the raw cut when it can be computed.
    pub effective_cut_percent: Option<f64>,
    pub query_fees_collected_grt: f64,
    /// Allocation share minus served share, when known. A better signal than fees: it says whether
    /// the indexer serves what it allocates to.
    pub served_gap: Option<f64>,
    pub net_flow_grt_7d: f64,
    pub delegated_grt: f64,
    pub rolling_apy_30d: Option<f64>,
    pub delegator_apr: f64,
    pub distinct_data_services: i64,
    pub service_quality: ServiceQuality,
    /// Seconds since the epoch. Passed in rather than read, so the score is a pure function and a
    /// test can pin the clock.
    pub now: i64,
}

/// Linear interpolation between anchors given highest-first, returning the top score at or above
/// the first anchor and the bottom score below the last.
fn interpolate(value: f64, anchors: &[(f64, f64)], below_last: f64) -> i32 {
    if value >= anchors[0].0 {
        return anchors[0].1.round() as i32;
    }
    for w in anchors.windows(2) {
        let (hi, hi_score) = w[0];
        let (lo, lo_score) = w[1];
        if value >= lo {
            let t = if (hi - lo).abs() < f64::EPSILON {
                0.0
            } else {
                (value - lo) / (hi - lo)
            };
            return (lo_score + t * (hi_score - lo_score)).round() as i32;
        }
    }
    below_last.round() as i32
}

fn score_reo(reo: Reo) -> i32 {
    match reo {
        Reo::Eligible => 100,
        Reo::Ineligible => 0,
        Reo::Unknown => 50,
    }
}

/// Absolute GRT, deliberately. Anchored at the protocol minimum of 100k.
fn score_self_stake(grt: f64) -> i32 {
    if grt <= 0.0 {
        return 0;
    }
    interpolate(
        grt,
        &[
            (10_000_000.0, 100.0),
            (5_000_000.0, 95.0),
            (1_000_000.0, 80.0),
            (500_000.0, 65.0),
            (200_000.0, 50.0),
            (100_000.0, 35.0),
            (0.0, 5.0),
        ],
        5.0,
    )
}

/// `cut_percent` is the effective cut where known, as for Delegator Cut. On the raw figure, an
/// indexer whose own stake dwarfs its delegation was capped for a cut its delegators do not pay.
fn score_cut_stability(last_update: i64, cooldown: i64, cut_percent: f64, now: i64) -> i32 {
    let inner = || -> i32 {
        let days = (now - last_update) as f64 / 86_400.0;
        let mut s = if days >= 180.0 {
            100
        } else if days >= 90.0 {
            85
        } else if days >= 30.0 {
            65
        } else if days >= 7.0 {
            45
        } else {
            30
        };
        // A cooldown is a promise not to change the parameters without notice, which is worth
        // something on its own.
        if cooldown > 0 {
            s = (s + 10).min(100);
        }
        s
    };

    // A hundred-percent reward cut is perfectly stable and perfectly useless to a delegator. Hard
    // cap it, or "never changes" becomes a way to score well while paying nothing.
    if cut_percent >= 100.0 {
        return 5;
    }
    if cut_percent >= 90.0 {
        return inner().min(30);
    }
    inner()
}

fn score_allocation_efficiency(
    count: i64,
    allocated_grt: f64,
    provisioned_grt: Option<f64>,
) -> i32 {
    if count == 0 {
        return 0;
    }
    let Some(provisioned) = provisioned_grt.filter(|p| *p > 0.0) else {
        // Allocating, but we cannot see what against. Partial credit rather than a zero, because
        // the missing figure is ours, not theirs.
        return 40;
    };
    let ratio = (allocated_grt / provisioned).min(1.0);
    if ratio >= 0.8 {
        100
    } else if ratio >= 0.6 {
        80
    } else if ratio >= 0.4 {
        60
    } else if ratio >= 0.2 {
        40
    } else {
        20
    }
}

fn score_over_delegation(utilization_percent: f64) -> i32 {
    if utilization_percent >= 100.0 {
        0
    } else if utilization_percent >= 95.0 {
        15
    } else if utilization_percent >= 85.0 {
        35
    } else if utilization_percent >= 70.0 {
        55
    } else if utilization_percent >= 50.0 {
        75
    } else {
        100
    }
}

fn score_transparency(ens: bool, url: bool, display_name: bool) -> i32 {
    (if ens { 40 } else { 0 }) + (if url { 30 } else { 0 }) + (if display_name { 30 } else { 0 })
}

fn score_query_volume(fees_grt: f64) -> i32 {
    if fees_grt <= 0.0 {
        return 0;
    }
    interpolate(
        fees_grt,
        &[
            (100_000.0, 100.0),
            (50_000.0, 90.0),
            (10_000.0, 70.0),
            (1_000.0, 50.0),
            (100.0, 30.0),
            (0.0, 15.0),
        ],
        0.0,
    )
}

/// Allocation share minus served share, with a five-point tolerance before it counts against.
fn score_served_gap(gap: f64) -> i32 {
    const TOLERANCE: f64 = 0.05;
    let over = ((gap - TOLERANCE) / (1.0 - TOLERANCE)).clamp(0.0, 1.0);
    (100.0 * (1.0 - over)).round() as i32
}

fn score_delegator_cut(reward_ppm: f64, query_fee_ppm: f64, effective_percent: Option<f64>) -> i32 {
    let cut = match effective_percent {
        Some(e) => e.clamp(0.0, 100.0),
        None => (reward_ppm / 10_000.0).min(100.0),
    };
    // Anchors ascend by cut here, so they are walked lowest-first rather than through `interpolate`.
    let anchors: [(f64, f64); 9] = [
        (0.0, 100.0),
        (5.0, 95.0),
        (10.0, 85.0),
        (15.0, 75.0),
        (20.0, 68.0),
        (25.0, 60.0),
        (50.0, 35.0),
        (75.0, 15.0),
        (100.0, 0.0),
    ];
    let reward_score = if cut <= anchors[0].0 {
        anchors[0].1
    } else if cut >= anchors[anchors.len() - 1].0 {
        anchors[anchors.len() - 1].1
    } else {
        let mut found = anchors[0].1;
        for w in anchors.windows(2) {
            let (lo, lo_s) = w[0];
            let (hi, hi_s) = w[1];
            if cut >= lo && cut <= hi {
                let t = (cut - lo) / (hi - lo);
                found = (lo_s + t * (hi_s - lo_s)).round();
                break;
            }
        }
        found
    };

    // Taking every query fee costs up to fifteen points on top.
    let query_percent = (query_fee_ppm / 10_000.0).min(100.0);
    let penalty = ((query_percent / 100.0) * 15.0).round();
    ((reward_score - penalty).max(0.0)).round() as i32
}

fn score_delegator_apy(rolling_30d: Option<f64>, apr: f64) -> i32 {
    let apy = match rolling_30d {
        Some(r) if r > 0.0 => r,
        _ => apr,
    };
    if apy <= 0.0 {
        return 0;
    }
    interpolate(
        apy,
        &[
            (20.0, 100.0),
            (15.0, 90.0),
            (10.0, 75.0),
            (7.0, 60.0),
            (5.0, 50.0),
            (3.0, 35.0),
            (1.0, 20.0),
            (0.0, 0.0),
        ],
        0.0,
    )
}

fn score_data_services(n: i64) -> i32 {
    match n {
        0 => 0,
        1 => 40,
        2 => 75,
        _ => 100,
    }
}

fn score_delegation_trend(net_flow_grt: f64, delegated_grt: f64) -> i32 {
    // No delegation history is not a warning; it is an absence. Neutral.
    if delegated_grt == 0.0 {
        return 50;
    }
    let pct = (net_flow_grt / delegated_grt) * 100.0;
    if pct >= 2.0 {
        100
    } else if pct >= 0.5 {
        80
    } else if pct >= 0.0 {
        60
    } else if pct >= -1.0 {
        40
    } else if pct >= -3.0 {
        20
    } else {
        0
    }
}

fn score_service_quality(q: ServiceQuality) -> i32 {
    match q {
        // NaN casts to 0.
        ServiceQuality::Measured(q) => q.clamp(0.0, 100.0).round() as i32,
        ServiceQuality::Unmeasured => 0,
        ServiceQuality::Unknown => 50,
    }
}

fn grade_from(score: i32) -> Grade {
    if score >= 80 {
        Grade::A
    } else if score >= 65 {
        Grade::B
    } else if score >= 50 {
        Grade::C
    } else if score >= 35 {
        Grade::D
    } else {
        Grade::F
    }
}

pub fn calculate(input: &Input) -> Score {
    let breakdown = Breakdown {
        reo: score_reo(input.reo),
        self_stake: score_self_stake(input.self_stake_grt),
        // The served gap is the better signal when we have it: fees say an indexer was paid, the
        // gap says whether it serves what it allocated to.
        query_volume: match input.served_gap {
            Some(gap) => score_served_gap(gap),
            None => score_query_volume(input.query_fees_collected_grt),
        },
        delegator_cut: score_delegator_cut(
            input.reward_cut_ppm,
            input.query_fee_cut_ppm,
            input.effective_cut_percent,
        ),
        cut_stability: score_cut_stability(
            input.last_delegation_parameter_update,
            input.delegator_parameter_cooldown,
            input
                .effective_cut_percent
                .unwrap_or(input.reward_cut_ppm / 10_000.0),
            input.now,
        ),
        allocation_efficiency: score_allocation_efficiency(
            input.allocation_count,
            input.allocated_grt,
            input.provisioned_grt,
        ),
        over_delegation: score_over_delegation(input.delegation_utilization),
        transparency: score_transparency(input.has_ens, input.has_url, input.has_display_name),
        delegation_trend: score_delegation_trend(input.net_flow_grt_7d, input.delegated_grt),
        delegator_apy: score_delegator_apy(input.rolling_apy_30d, input.delegator_apr),
        data_service_diversity: score_data_services(input.distinct_data_services),
        service_quality: score_service_quality(input.service_quality),
    };

    let composite = weighted(&breakdown);
    Score {
        composite,
        breakdown,
        grade: grade_from(composite),
    }
}

fn weighted(b: &Breakdown) -> i32 {
    let sum: f64 = WEIGHTS
        .iter()
        .map(|(k, w)| b.dimension(k).unwrap_or(0) as f64 * (*w as f64 / 100.0))
        .sum();
    sum.round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_788_000_000;

    fn base() -> Input {
        Input {
            reo: Reo::Unknown,
            self_stake_grt: 100_000.0,
            last_delegation_parameter_update: NOW - 200 * 86_400,
            delegator_parameter_cooldown: 0,
            allocation_count: 10,
            allocated_grt: 800_000.0,
            provisioned_grt: Some(1_000_000.0),
            delegation_utilization: 40.0,
            has_ens: true,
            has_url: true,
            has_display_name: true,
            reward_cut_ppm: 100_000.0,
            query_fee_cut_ppm: 0.0,
            effective_cut_percent: None,
            query_fees_collected_grt: 10_000.0,
            served_gap: None,
            net_flow_grt_7d: 0.0,
            delegated_grt: 1_000_000.0,
            rolling_apy_30d: None,
            delegator_apr: 7.0,
            distinct_data_services: 1,
            service_quality: ServiceQuality::Unknown,
            now: NOW,
        }
    }

    /// The published weights sum to a hundred. A weight added without adjusting the others would
    /// silently rescale every score on the site.
    #[test]
    fn the_weights_sum_to_one_hundred() {
        assert_eq!(WEIGHTS.iter().map(|(_, w)| w).sum::<i32>(), 100);
        assert_eq!(WEIGHTS.len(), 12);
    }

    /// Every published weight names a dimension that exists. A key that resolved to nothing would
    /// contribute zero to every composite score, which looks exactly like a dimension nobody
    /// scores well on.
    #[test]
    fn every_weight_names_a_dimension() {
        let b = Breakdown {
            reo: 1,
            allocation_efficiency: 2,
            self_stake: 3,
            delegator_cut: 4,
            over_delegation: 5,
            transparency: 6,
            delegator_apy: 7,
            query_volume: 8,
            cut_stability: 9,
            delegation_trend: 10,
            data_service_diversity: 11,
            service_quality: 12,
        };
        for (key, _) in WEIGHTS {
            assert!(b.dimension(key).is_some(), "{key} names no dimension");
        }
        assert_eq!(b.dimension("selfStake"), Some(3));
        assert_eq!(b.dimension("self_stake"), None);
        assert_eq!(b.dimension("serviceQuality"), Some(12));
    }

    #[test]
    fn a_perfect_indexer_scores_a_hundred() {
        let input = Input {
            reo: Reo::Eligible,
            self_stake_grt: 20_000_000.0,
            allocated_grt: 1_000_000.0,
            delegation_utilization: 10.0,
            reward_cut_ppm: 0.0,
            query_fees_collected_grt: 200_000.0,
            net_flow_grt_7d: 100_000.0,
            delegator_apr: 25.0,
            distinct_data_services: 3,
            delegator_parameter_cooldown: 86_400,
            service_quality: ServiceQuality::Measured(100.0),
            ..base()
        };
        let s = calculate(&input);
        assert_eq!(s.composite, 100, "{:?}", s.breakdown);
        assert_eq!(s.grade, Grade::A);
    }

    /// What taking everything actually costs, which is less than the published design principle
    /// used to claim.
    ///
    /// The dashboard said "an operationally excellent indexer that takes 100% of rewards still
    /// scores poorly because delegators earn nothing". The arithmetic disagrees: cut is weighted
    /// at eight and stability at five, so taking everything is a deduction rather than a
    /// disqualification. See kittiwake#14.
    ///
    /// This case is the `base()` fixture with the cut turned up, so it is a *good* indexer rather
    /// than a flawless one: it also carries queryVolume 70, dataServiceDiversity 40, a flat
    /// delegationTrend 60 and a neutral serviceQuality 50. It lands on **70, a B**. For what a
    /// genuinely flawless indexer scores see
    /// `taking_everything_costs_a_flawless_indexer_nine_points`.
    #[test]
    fn taking_everything_costs_a_good_indexer_the_grade_but_not_the_pass() {
        let greedy = Input {
            reo: Reo::Eligible,
            self_stake_grt: 20_000_000.0,
            reward_cut_ppm: 1_000_000.0,
            query_fee_cut_ppm: 1_000_000.0,
            delegator_apr: 0.0,
            ..base()
        };
        let s = calculate(&greedy);
        assert_eq!(s.breakdown.delegator_cut, 0);
        assert_eq!(
            s.breakdown.cut_stability, 5,
            "a total cut caps stability rather than rewarding it"
        );
        assert_eq!(s.breakdown.delegator_apy, 0);
        assert_eq!(s.composite, 70, "breakdown {:?}", s.breakdown);
        assert_eq!(
            s.grade,
            Grade::B,
            "the published claim would need this to be D or F"
        );
    }

    /// What a 100% cut costs an indexer that is otherwise perfect. Same inputs as
    /// `a_perfect_indexer_scores_a_hundred`, cut turned up.
    ///
    /// A flawless indexer scores 100 (A). Taking everything zeroes delegatorCut (4) and
    /// delegatorAPY (3) and caps cutStability (2) at 5, which is 9 points (8.9 before rounding),
    /// landing on **91, an A**. The dashboard's README and the Score tooltip quote this
    /// number; if this test moves, that copy is wrong until it moves with it.
    #[test]
    fn taking_everything_costs_a_flawless_indexer_nine_points() {
        let flawless = Input {
            reo: Reo::Eligible,
            self_stake_grt: 20_000_000.0,
            allocated_grt: 1_000_000.0,
            delegation_utilization: 10.0,
            reward_cut_ppm: 0.0,
            query_fees_collected_grt: 200_000.0,
            net_flow_grt_7d: 100_000.0,
            delegator_apr: 25.0,
            distinct_data_services: 3,
            delegator_parameter_cooldown: 86_400,
            service_quality: ServiceQuality::Measured(100.0),
            ..base()
        };
        let greedy = Input {
            reward_cut_ppm: 1_000_000.0,
            query_fee_cut_ppm: 1_000_000.0,
            delegator_apr: 0.0,
            ..flawless.clone()
        };

        let good = calculate(&flawless);
        let bad = calculate(&greedy);

        assert_eq!(good.composite, 100);
        assert_eq!(good.grade, Grade::A);
        assert_eq!(bad.composite, 91, "breakdown {:?}", bad.breakdown);
        assert_eq!(bad.grade, Grade::A);
        assert_eq!(good.composite - bad.composite, 9);
    }

    /// Attracting delegation must not lower the self-stake score. Scoring the ratio would punish
    /// an indexer for being trusted.
    #[test]
    fn delegation_does_not_dilute_the_self_stake_score() {
        let lonely = Input {
            delegated_grt: 0.0,
            ..base()
        };
        let popular = Input {
            delegated_grt: 50_000_000.0,
            ..base()
        };
        assert_eq!(
            calculate(&lonely).breakdown.self_stake,
            calculate(&popular).breakdown.self_stake
        );
    }

    #[test]
    fn the_protocol_minimum_self_stake_scores_thirty_five() {
        assert_eq!(score_self_stake(100_000.0), 35);
        assert_eq!(score_self_stake(500_000.0), 65);
        assert_eq!(score_self_stake(1_000_000.0), 80);
        assert_eq!(score_self_stake(10_000_000.0), 100);
        assert_eq!(score_self_stake(0.0), 0);
    }

    #[test]
    fn an_unreadable_oracle_neither_rewards_nor_punishes() {
        assert_eq!(score_reo(Reo::Unknown), 50);
        assert_eq!(score_reo(Reo::Eligible), 100);
        assert_eq!(score_reo(Reo::Ineligible), 0);
    }

    #[test]
    fn service_quality_is_the_q_score_rounded_and_clamped() {
        assert_eq!(score_service_quality(ServiceQuality::Measured(87.4)), 87);
        assert_eq!(score_service_quality(ServiceQuality::Measured(87.5)), 88);
        assert_eq!(score_service_quality(ServiceQuality::Measured(140.0)), 100);
        assert_eq!(score_service_quality(ServiceQuality::Measured(-3.0)), 0);
        assert_eq!(score_service_quality(ServiceQuality::Measured(f64::NAN)), 0);
    }

    #[test]
    fn unreadable_qos_data_neither_rewards_nor_punishes() {
        assert_eq!(score_service_quality(ServiceQuality::Unknown), 50);
    }

    /// Fresh data with no score for this indexer means it served nothing anyone measured.
    #[test]
    fn serving_no_measured_queries_scores_zero() {
        assert_eq!(score_service_quality(ServiceQuality::Unmeasured), 0);
        let served = calculate(&Input {
            service_quality: ServiceQuality::Measured(100.0),
            ..base()
        });
        let unknown = calculate(&Input {
            service_quality: ServiceQuality::Unknown,
            ..base()
        });
        let silent = calculate(&Input {
            service_quality: ServiceQuality::Unmeasured,
            ..base()
        });
        assert_eq!(served.composite - silent.composite, 30);
        assert_eq!(served.composite - unknown.composite, 15);
    }

    /// A breakdown stored before serviceQuality existed reads back neutral, not as a zero.
    #[test]
    fn an_old_breakdown_reads_service_quality_as_neutral() {
        let mut v = serde_json::to_value(Breakdown::default()).unwrap();
        v.as_object_mut().unwrap().remove("service_quality");
        let b: Breakdown = serde_json::from_value(v).unwrap();
        assert_eq!(b.service_quality, 50);
    }

    #[test]
    fn a_full_delegation_pool_scores_zero_for_safety() {
        assert_eq!(score_over_delegation(100.0), 0);
        assert_eq!(score_over_delegation(99.0), 15);
        assert_eq!(score_over_delegation(49.0), 100);
    }

    #[test]
    fn no_delegation_history_is_neutral_rather_than_a_warning() {
        assert_eq!(score_delegation_trend(0.0, 0.0), 50);
        assert_eq!(score_delegation_trend(-100.0, 0.0), 50);
    }

    #[test]
    fn the_effective_cut_beats_the_raw_one_when_it_is_known() {
        let raw = score_delegator_cut(500_000.0, 0.0, None);
        let effective = score_delegator_cut(500_000.0, 0.0, Some(10.0));
        assert_eq!(raw, 35, "50% raw cut");
        assert_eq!(effective, 85, "10% effective cut");
    }

    #[test]
    fn taking_every_query_fee_costs_fifteen_points() {
        assert_eq!(
            score_delegator_cut(0.0, 1_000_000.0, None),
            score_delegator_cut(0.0, 0.0, None) - 15
        );
    }

    #[test]
    fn allocating_without_visible_provision_gets_partial_credit_not_zero() {
        assert_eq!(score_allocation_efficiency(5, 100.0, None), 40);
        assert_eq!(score_allocation_efficiency(0, 100.0, Some(100.0)), 0);
        assert_eq!(score_allocation_efficiency(5, 800.0, Some(1000.0)), 100);
    }

    #[test]
    fn the_served_gap_replaces_query_fees_when_it_is_known() {
        let with_gap = Input {
            served_gap: Some(0.0),
            query_fees_collected_grt: 0.0,
            ..base()
        };
        assert_eq!(
            calculate(&with_gap).breakdown.query_volume,
            100,
            "no gap is a perfect score"
        );
        let bad_gap = Input {
            served_gap: Some(1.0),
            ..base()
        };
        assert_eq!(calculate(&bad_gap).breakdown.query_volume, 0);
    }

    #[test]
    fn grades_fall_on_the_published_boundaries() {
        assert_eq!(grade_from(80), Grade::A);
        assert_eq!(grade_from(79), Grade::B);
        assert_eq!(grade_from(65), Grade::B);
        assert_eq!(grade_from(64), Grade::C);
        assert_eq!(grade_from(50), Grade::C);
        assert_eq!(grade_from(49), Grade::D);
        assert_eq!(grade_from(35), Grade::D);
        assert_eq!(grade_from(34), Grade::F);
    }

    #[test]
    fn a_score_is_always_in_range() {
        for stake in [0.0, 1.0, 1e6, 1e9] {
            for cut in [0.0, 500_000.0, 1_000_000.0] {
                for util in [0.0, 50.0, 100.0, 150.0] {
                    let s = calculate(&Input {
                        self_stake_grt: stake,
                        reward_cut_ppm: cut,
                        delegation_utilization: util,
                        ..base()
                    });
                    assert!(
                        (0..=100).contains(&s.composite),
                        "composite {}",
                        s.composite
                    );
                }
            }
        }
    }

    #[test]
    fn the_greedy_cut_cap_reads_the_effective_cut() {
        let mut i = base();
        i.reward_cut_ppm = 900_000.0;
        assert_eq!(calculate(&i).breakdown.cut_stability, 30);

        i.effective_cut_percent = Some(9.45);
        assert_eq!(calculate(&i).breakdown.cut_stability, 100);

        i.reward_cut_ppm = 1_000_000.0;
        i.effective_cut_percent = Some(100.0);
        assert_eq!(calculate(&i).breakdown.cut_stability, 5);
    }
}
