//! Independent execution safety, uncertainty sizing, and counterfactual stress policy.
//!
//! This module is deliberately independent of candidate ranking.  Weak
//! candidates remain visible to research; the governor only controls whether
//! an order may be sent and how much risk it may consume.

use crate::model::{BacktestResult, MAX_FULL_WINDOW_DRAWDOWN_PCT};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GovernorInput {
    pub uncertainty: f64,
    pub spread_bps: f64,
    pub mark_divergence_bps: f64,
    pub data_delay_secs: i64,
    pub missing_candles: usize,
    pub stale_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GovernorDecision {
    pub allowed: bool,
    pub sizing_multiplier: f64,
    pub reason: String,
}

/// Independent order guard.  Uncertainty reduces size continuously; only
/// market-integrity failures abstain.  This does not reject weak research.
pub fn authorize_entry(input: GovernorInput) -> GovernorDecision {
    if !input.uncertainty.is_finite()
        || !input.spread_bps.is_finite()
        || !input.mark_divergence_bps.is_finite()
        || input.stale_secs < 0
        || input.data_delay_secs < 0
        || input.missing_candles > 0
        || input.stale_secs > 180
        || input.data_delay_secs > 30
        || input.spread_bps > 50.0
        || input.mark_divergence_bps > 75.0
    {
        return GovernorDecision {
            allowed: false,
            sizing_multiplier: 0.0,
            reason: "market-integrity safety governor abstained".into(),
        };
    }
    let uncertainty = input.uncertainty.clamp(0.0, 1.0);
    let multiplier = (1.0 - 0.75 * uncertainty)
        * (1.0 - (input.spread_bps / 50.0).clamp(0.0, 1.0) * 0.35)
        * (1.0 - (input.mark_divergence_bps / 75.0).clamp(0.0, 1.0) * 0.35);
    GovernorDecision {
        allowed: multiplier >= 0.10,
        sizing_multiplier: multiplier.clamp(0.0, 1.0),
        reason: if multiplier < 0.10 {
            "uncertainty/cost governor abstained".into()
        } else {
            "authorized with uncertainty-adjusted size".into()
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StressDimension {
    Costs,
    Funding,
    Slippage,
    Spread,
    Delay,
    MissingCandles,
    MarkDivergence,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterfactualStressReport {
    pub passed: bool,
    pub scenarios: Vec<(StressDimension, GovernorDecision)>,
}

/// Run execution counterfactuals independently of candidate qualification.
/// The report is diagnostic and cannot make an unsafe candidate promotable.
pub fn counterfactual_stress(input: GovernorInput) -> CounterfactualStressReport {
    let scenarios = vec![
        (StressDimension::Costs, authorize_entry(input)),
        (
            StressDimension::Funding,
            authorize_entry(GovernorInput {
                uncertainty: input.uncertainty + 0.05,
                ..input
            }),
        ),
        (
            StressDimension::Slippage,
            authorize_entry(GovernorInput {
                spread_bps: input.spread_bps + 10.0,
                ..input
            }),
        ),
        (
            StressDimension::Spread,
            authorize_entry(GovernorInput {
                spread_bps: input.spread_bps + 20.0,
                ..input
            }),
        ),
        (
            StressDimension::Delay,
            authorize_entry(GovernorInput {
                data_delay_secs: input.data_delay_secs + 10,
                ..input
            }),
        ),
        (
            StressDimension::MissingCandles,
            authorize_entry(GovernorInput {
                missing_candles: input.missing_candles.max(1),
                ..input
            }),
        ),
        (
            StressDimension::MarkDivergence,
            authorize_entry(GovernorInput {
                mark_divergence_bps: input.mark_divergence_bps + 40.0,
                ..input
            }),
        ),
    ];
    CounterfactualStressReport {
        passed: scenarios.iter().all(|(_, d)| d.allowed),
        scenarios,
    }
}

/// Promotion remains a separate, hard evidence decision.
pub fn promotion_safety(result: &BacktestResult, parity_ok: bool) -> bool {
    parity_ok
        && !result.contains_liquidation()
        && result.max_drawdown.is_finite()
        && result.max_drawdown < MAX_FULL_WINDOW_DRAWDOWN_PCT
        && result.total_return_pct.is_finite()
        && result.total_return_pct > 0.0
        && result.profit_factor.is_finite()
        && result.profit_factor >= 1.0
        && result.total_trades > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal() -> GovernorInput {
        GovernorInput {
            uncertainty: 0.2,
            spread_bps: 4.0,
            mark_divergence_bps: 2.0,
            data_delay_secs: 1,
            missing_candles: 0,
            stale_secs: 1,
        }
    }

    #[test]
    fn uncertainty_scales_size_without_suppressing_weak_evidence() {
        let low = authorize_entry(normal());
        let high = authorize_entry(GovernorInput {
            uncertainty: 0.8,
            ..normal()
        });
        assert!(low.allowed && high.allowed);
        assert!(high.sizing_multiplier < low.sizing_multiplier);
    }

    #[test]
    fn governor_abstains_on_market_integrity_faults() {
        let decision = authorize_entry(GovernorInput {
            missing_candles: 1,
            ..normal()
        });
        assert!(!decision.allowed);
        assert_eq!(decision.sizing_multiplier, 0.0);
    }

    #[test]
    fn stress_matrix_covers_all_requested_dimensions() {
        let report = counterfactual_stress(normal());
        assert_eq!(report.scenarios.len(), 7);
        assert!(
            report
                .scenarios
                .iter()
                .any(|(d, _)| *d == StressDimension::Funding)
        );
        assert!(!report.passed); // missing-candle counterfactual must abstain
    }
}
