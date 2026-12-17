//! Equation-rewrite optimization and promotion lifecycle.
//!
//! This module is deliberately separate from the bot.  JEPA can submit a
//! bounded [`EquationSearchSpace`], but only this lifecycle may rank a replay,
//! compare it with the active baseline, and persist a promotion.  The input
//! candles supplied to the optimizer are the canonical full-window replay:
//! 256 warm-up candles followed by exactly five calendar days of scored
//! completed 35-minute candles.

use crate::agents::EquationRewrite;
use crate::equation_backtest::{
    EquationSearchSpace, equation_parameter_paths, evaluate_equation_rewrites_range,
};
use crate::model::{BacktestResult, PromotionGate};
use std::collections::BTreeSet;
use std::path::Path;
use tr_core::Bar;

/// Historical evidence threshold used for diagnostics only.
pub const MIN_FULL_WINDOW_CAMPAIGNS: usize = crate::model::MIN_BACKTEST_TRADES;
/// Compatibility export retained for callers; promotion applies the shared
/// hard drawdown ceiling.
pub use crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EquationSearchEvidence {
    pub candidate_count: usize,
    pub evaluated_count: usize,
    pub required_parameter_count: usize,
    pub supplied_parameter_bounds: usize,
    pub warmup_candles: usize,
    pub scored_candles: usize,
}

impl EquationSearchEvidence {
    pub fn from_search(
        search: &EquationSearchSpace,
        evaluated_count: usize,
    ) -> Result<Self, String> {
        Self::build_evidence(
            search,
            evaluated_count,
            crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS,
            crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS,
        )
    }

    pub fn from_search_window(
        search: &EquationSearchSpace,
        evaluated_count: usize,
        full_window_candles: &[Bar],
    ) -> Result<Self, String> {
        validate_full_window_35m_candles(full_window_candles)?;
        let warmup_candles = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS;
        let scored_candles = full_window_candles.len().saturating_sub(warmup_candles);
        Self::build_evidence(search, evaluated_count, warmup_candles, scored_candles)
    }

    fn build_evidence(
        search: &EquationSearchSpace,
        evaluated_count: usize,
        warmup_candles: usize,
        scored_candles: usize,
    ) -> Result<Self, String> {
        search.validate()?;
        let mut required = BTreeSet::new();
        for rewrite in &search.candidates {
            required.extend(equation_parameter_paths(rewrite));
        }
        let supplied = search
            .bounds
            .iter()
            .map(|bound| bound.path.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        Ok(Self {
            candidate_count: search.candidates.len(),
            evaluated_count,
            required_parameter_count: required.len(),
            supplied_parameter_bounds: supplied,
            warmup_candles,
            scored_candles,
        })
    }

    pub fn is_complete(&self) -> bool {
        self.candidate_count > 0
            && self.evaluated_count == self.candidate_count
            && self.required_parameter_count == self.supplied_parameter_bounds
            && self.warmup_candles == crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS
            && self.scored_candles == crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS
    }
}

#[derive(Debug, Clone)]
pub struct EquationCandidateEvaluation {
    pub rewrite: EquationRewrite,
    pub result: BacktestResult,
    pub gate: PromotionGate,
    pub full_window_campaign_count: usize,
    pub rank_score: f64,
}

#[derive(Debug, Clone)]
pub struct EquationOptimizationResult {
    pub evidence: EquationSearchEvidence,
    pub ranked: Vec<EquationCandidateEvaluation>,
    pub selected: Option<EquationCandidateEvaluation>,
}

/// Applies the canonical full-window promotion gate while returning the
/// existing model type so all callers can consume the same `PromotionGate`.
pub fn evaluate_equation_promotion_gate(
    candidate: &BacktestResult,
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> PromotionGate {
    let (campaigns, _, campaign_profit_factor) = candidate.campaign_metrics();
    let beats_baseline = candidate.total_return_pct > baseline.total_return_pct;
    let mut failures = Vec::new();

    if !evidence.is_complete() {
        failures.push("parameter search evidence is incomplete".to_string());
    }
    if campaigns < MIN_FULL_WINDOW_CAMPAIGNS {
        failures.push(format!(
            "SOFT_EVIDENCE: full-window campaign count {campaigns} is below {MIN_FULL_WINDOW_CAMPAIGNS}"
        ));
    }
    if candidate.trades.is_empty() {
        failures.push("full-window completed campaign ledger is empty".to_string());
    }
    if candidate.contains_liquidation() {
        failures.push("candidate contains a forced liquidation".to_string());
    }
    if !candidate.total_return_pct.is_finite() || candidate.total_return_pct <= 0.0 {
        failures.push("candidate net return is not positive".to_string());
    }
    // Baseline comparison is reported for ranking/audit only. The hard
    // promotion contract is defined by the full-window result itself.
    if !candidate.max_drawdown.is_finite()
        || !(0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&candidate.max_drawdown)
    {
        failures.push(format!(
            "full-window drawdown {:.2}% is not finite and non-negative",
            candidate.max_drawdown
        ));
    }
    if !campaign_profit_factor.is_finite() || campaign_profit_factor < 1.0 {
        failures.push("full-window profit factor is below 1.0".to_string());
    }

    let hard_failures = failures
        .iter()
        .any(|failure| !failure.starts_with("SOFT_EVIDENCE:"));
    if !hard_failures {
        PromotionGate {
            allowed: true,
            reason: if failures.is_empty() {
                format!(
                    "equation rewrite passed full-window gate: {campaigns} campaigns, +{:.2}% vs baseline, DD {:.2}%",
                    candidate.total_return_pct - baseline.total_return_pct,
                    candidate.max_drawdown
                )
            } else {
                format!(
                    "equation rewrite passed hard safety; {}",
                    failures.join("; ")
                )
            },
            beats_baseline,
        }
    } else {
        PromotionGate {
            allowed: false,
            reason: failures.join("; "),
            beats_baseline,
        }
    }
}

/// Ranks every replayed rewrite.  Rejected candidates remain in the returned
/// audit list, but can never sort ahead of a gate-passing candidate.
pub fn rank_equation_rewrites(
    evaluations: &[(EquationRewrite, BacktestResult)],
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> Vec<EquationCandidateEvaluation> {
    let mut ranked = evaluations
        .iter()
        .map(|(rewrite, result)| {
            let gate = evaluate_equation_promotion_gate(result, baseline, evidence);
            // Once the evidence and drawdown gates are applied, improvement
            // over the active baseline is the primary objective. This avoids
            // selecting a high-return rewrite that is actually worse than the
            // strategy already running in the same scored window.
            let score = crate::optimizer::profit_improvement_pct(result, baseline);
            EquationCandidateEvaluation {
                rewrite: rewrite.clone(),
                result: result.clone(),
                gate,
                full_window_campaign_count: result.entry_campaign_count(),
                rank_score: score,
            }
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| {
        b.gate
            .allowed
            .cmp(&a.gate.allowed)
            .then_with(|| b.rank_score.total_cmp(&a.rank_score))
            .then_with(|| a.result.max_drawdown.total_cmp(&b.result.max_drawdown))
            .then_with(|| {
                b.full_window_campaign_count
                    .cmp(&a.full_window_campaign_count)
            })
            .then_with(|| a.rewrite.strategy_id.cmp(&b.rewrite.strategy_id))
    });
    ranked
}

pub fn select_equation_rewrite(
    evaluations: &[(EquationRewrite, BacktestResult)],
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> Option<EquationCandidateEvaluation> {
    rank_equation_rewrites(evaluations, baseline, evidence)
        .into_iter()
        .find(|candidate| candidate.gate.allowed)
}

fn validate_full_window_35m_candles(full_window_candles: &[Bar]) -> Result<(), String> {
    let expected = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS
        + crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
    if full_window_candles.len() != expected {
        return Err(format!(
            "equation optimizer requires {expected} completed 35m candles (256 warm-up + five calendar days scored), got {}",
            full_window_candles.len()
        ));
    }
    if full_window_candles
        .windows(2)
        .any(|w| w[1].ts - w[0].ts != 35 * 60)
    {
        return Err("equation optimizer requires strictly chronological 35-minute candles".into());
    }
    Ok(())
}

/// Replays, ranks, and selects JEPA rewrites against the canonical full
/// window. Every candidate in `search` is evaluated before selection.
#[allow(clippy::too_many_arguments)]
pub fn optimize_select_equation_rewrite(
    search: &EquationSearchSpace,
    symbol: &str,
    interval: usize,
    full_window_candles: &[Bar],
    params: &crate::model::StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    baseline: &BacktestResult,
) -> Result<EquationOptimizationResult, String> {
    if interval != 35 {
        return Err(format!(
            "equation optimizer requires 35-minute interval, got {interval}"
        ));
    }
    validate_full_window_35m_candles(full_window_candles)?;
    let evaluations = evaluate_equation_rewrites_range(
        search,
        symbol,
        interval,
        full_window_candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS,
    )?;
    let evidence =
        EquationSearchEvidence::from_search_window(search, evaluations.len(), full_window_candles)?;
    let ranked = rank_equation_rewrites(&evaluations, baseline, &evidence);
    let selected = ranked
        .iter()
        .find(|candidate| candidate.gate.allowed)
        .cloned();
    Ok(EquationOptimizationResult {
        evidence,
        ranked,
        selected,
    })
}

/// Persists only an already gate-approved rewrite using the same append-only
/// winner storage convention as ordinary optimizer winners.
pub fn promote_equation_rewrite(
    root: &Path,
    symbol: &str,
    selected: &EquationCandidateEvaluation,
    evidence: &EquationSearchEvidence,
    rank: usize,
    source: &str,
) -> anyhow::Result<()> {
    if !selected.gate.allowed {
        anyhow::bail!(
            "equation rewrite is not promotion eligible: {}",
            selected.gate.reason
        );
    }
    crate::storage::save_equation_winning_strategy(
        root,
        symbol,
        &selected.rewrite,
        &selected.result,
        &serde_json::to_string(evidence)?,
        rank,
        source,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::EquationExpr;
    use crate::model::{StrategyParams, Trade};

    fn rewrite(id: &str) -> EquationRewrite {
        EquationRewrite {
            strategy_id: id.into(),
            entry_long: EquationExpr::Constant(1.0),
            entry_short: None,
            exit: EquationExpr::Constant(-1.0),
            rationale: "bounded test rewrite".into(),
            parent_commit: "test".into(),
            data_manifest: "full-window-five-day".into(),
        }
    }

    fn result(return_pct: f64, drawdown: f64, profit_factor: f64) -> BacktestResult {
        let trades = (0..MIN_FULL_WINDOW_CAMPAIGNS)
            .map(|i| {
                let entry = 1_000 + i as i64 * 10;
                Trade {
                    entry_time: entry.to_string(),
                    exit_time: (entry + 5).to_string(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                }
            })
            .collect::<Vec<_>>();
        BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            total_return_pct: return_pct,
            win_rate: 100.0,
            profit_factor,
            max_drawdown: drawdown,
            total_trades: trades.len(),
            sharpe: 1.0,
            ending_equity: 100.0 + return_pct,
            funding_pnl: 0.0,
            opportunity_count: 0,
            trades,
        }
    }

    fn evidence(candidate_count: usize, evaluated_count: usize) -> EquationSearchEvidence {
        EquationSearchEvidence {
            candidate_count,
            evaluated_count,
            required_parameter_count: 2,
            supplied_parameter_bounds: 2,
            warmup_candles: crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS,
            scored_candles: crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS,
        }
    }

    #[test]
    fn losing_rewrite_is_rejected_by_full_window_promotion_gate() {
        let candidate = result(-2.0, 5.0, 0.5);
        let baseline = result(1.0, 5.0, 1.2);
        let gate = evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(1, 1));
        assert!(!gate.allowed);
        assert!(gate.reason.contains("not positive") || gate.reason.contains("improve"));
    }

    #[test]
    fn profitable_rewrite_is_selected_and_can_be_promoted() {
        let baseline = result(1.0, 5.0, 1.2);
        let evaluations = vec![
            (rewrite("loser"), result(0.5, 4.0, 1.1)),
            (rewrite("winner"), result(4.0, 3.0, 1.8)),
        ];
        let selected =
            select_equation_rewrite(&evaluations, &baseline, &evidence(2, 2)).expect("winner");
        assert_eq!(selected.rewrite.strategy_id, "winner");
        assert!(selected.gate.allowed);
        assert_eq!(
            selected.full_window_campaign_count,
            MIN_FULL_WINDOW_CAMPAIGNS
        );

        let root = std::env::temp_dir().join(format!(
            "tr_equation_promotion_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        promote_equation_rewrite(&root, "BTCUSDT", &selected, &evidence(2, 2), 0, "test").unwrap();
        let connection = rusqlite::Connection::open(root.join("bars.sqlite3")).unwrap();
        let persisted: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM equation_winning_strategies WHERE strategy_id='winner'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(persisted, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn incomplete_search_cannot_promote_even_within_the_drawdown_cap() {
        let candidate = result(5.0, 4.01, 2.0);
        let baseline = result(1.0, 5.0, 1.2);
        assert!(!evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(2, 1)).allowed);
        assert!(!evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(0, 0)).allowed);
        assert!(evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(2, 2)).allowed);
    }

    #[test]
    fn equation_promotion_retains_low_campaign_candidates_as_weak_evidence() {
        let mut candidate = result(5.0, 4.0, 2.0);
        let baseline = result(1.0, 1.0, 1.2);
        candidate
            .trades
            .truncate(crate::model::MIN_BACKTEST_TRADES - 1);
        candidate.total_trades = candidate.trades.len();
        assert_eq!(
            candidate.entry_campaign_count(),
            crate::model::MIN_BACKTEST_TRADES - 1
        );
        let gate = evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(2, 2));
        assert!(gate.allowed);
        assert!(gate.reason.contains("SOFT_EVIDENCE"));
    }
}
