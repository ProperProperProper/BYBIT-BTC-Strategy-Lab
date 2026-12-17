//! Deterministic, machine-readable candidate evaluation.
//!
//! This module is deliberately an adapter around the existing replay and
//! promotion APIs. It does not create a second promotion policy: it explains
//! the first failed hard condition using the same result fields and shared
//! drawdown ceiling used by production promotion.

use crate::model::{BacktestResult, MAX_FULL_WINDOW_DRAWDOWN_PCT, MIN_BACKTEST_TRADES};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureCode {
    NoTrades,
    Liquidated,
    DdOverCap,
    NegativeReturn,
    InsufficientCampaigns,
    PfTooLow,
    ParityFailure,
    NonfiniteMetrics,
    StructuralInvalid,
    DataCorruption,
    JepaFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureClass {
    HardSafety,
    SoftEvidence,
}

/// Recovery decisions not caused by a candidate evaluation result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryFault {
    UncleanData,
    JepaStateCorrupt,
    PersistedStateCorrupt,
    RetryExhausted,
}

pub const fn remediation_for_recovery(fault: RecoveryFault) -> RemediationAction {
    match fault {
        RecoveryFault::UncleanData => RemediationAction::QuarantineAndRebuildData,
        RecoveryFault::JepaStateCorrupt => RemediationAction::RebuildJepaFromCompletedCandles,
        RecoveryFault::PersistedStateCorrupt => RemediationAction::QuarantineAndRegenerateCandidate,
        // Exhaustion means the runtime could not establish a trustworthy
        // state. Do not keep generating candidates while recovery is unknown.
        RecoveryFault::RetryExhausted => RemediationAction::PauseFailClosed,
    }
}

impl FailureCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoTrades => "NO_TRADES",
            Self::Liquidated => "LIQUIDATED",
            Self::DdOverCap => "DD_OVER_CAP",
            Self::NegativeReturn => "NEGATIVE_RETURN",
            Self::InsufficientCampaigns => "INSUFFICIENT_CAMPAIGNS",
            Self::PfTooLow => "PF_TOO_LOW",
            Self::ParityFailure => "PARITY_FAILURE",
            Self::NonfiniteMetrics => "NONFINITE_METRICS",
            Self::StructuralInvalid => "STRUCTURAL_INVALID",
            Self::DataCorruption => "DATA_CORRUPTION",
            Self::JepaFailure => "JEPA_FAILURE",
        }
    }
}

/// A bounded, auditable recovery operation.  Actions never mutate a failed
/// trading result into a passing one: unsafe results are quarantined and a new
/// candidate must be produced and replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemediationAction {
    // Compatibility names used by the original harness contract.
    RepairDataAndRetry,
    RebuildJepaAndRetry,
    RestorePersistedState,
    PauseFailClosed,
    QuarantineCandidate,
    RegenerateCandidate,
    RetainAndMutate,
    RetryParity,
    // Explicit runtime actions for the autonomous executor.
    QuarantineAndRebuildData,
    QuarantineAndRegenerateCandidate,
    RetainTelemetryAndMutateCandidate,
    ReplayAndReconcileParity,
    RebuildJepaFromCompletedCandles,
    MarkUnsafeAndRegenerateCandidate,
}

/// Exhaustive inventory used by integration tests and runtime audits. Keep
/// this next to the enum so adding an action cannot silently omit it from the
/// PaperTradingBot execution contract.
pub const ALL_REMEDIATION_ACTIONS: &[RemediationAction] = &[
    RemediationAction::RepairDataAndRetry,
    RemediationAction::RebuildJepaAndRetry,
    RemediationAction::RestorePersistedState,
    RemediationAction::PauseFailClosed,
    RemediationAction::QuarantineCandidate,
    RemediationAction::RegenerateCandidate,
    RemediationAction::RetainAndMutate,
    RemediationAction::RetryParity,
    RemediationAction::QuarantineAndRebuildData,
    RemediationAction::QuarantineAndRegenerateCandidate,
    RemediationAction::RetainTelemetryAndMutateCandidate,
    RemediationAction::ReplayAndReconcileParity,
    RemediationAction::RebuildJepaFromCompletedCandles,
    RemediationAction::MarkUnsafeAndRegenerateCandidate,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationResult {
    pub attempt: u8,
    pub action: RemediationAction,
    pub applied: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationReport {
    pub attempts: u8,
    pub exhausted: bool,
    pub results: Vec<RemediationResult>,
}

/// Implemented by the runtime that owns data, candidate generation, replay,
/// and JEPA state.  Keeping this trait here makes the safety policy testable
/// without starting a paper bot or touching exchange state.
pub trait RemediationExecutor {
    fn execute_remediation(&mut self, action: RemediationAction) -> Result<String, String>;
    fn reevaluate(&mut self) -> Result<CandidateEvaluation, String>;
}

pub const MAX_REMEDIATION_ATTEMPTS: u8 = 3;
pub const MAX_REMEDIATION_RETRIES: u8 = MAX_REMEDIATION_ATTEMPTS;

pub const fn retry_allowed(attempt: u8) -> bool {
    attempt < MAX_REMEDIATION_RETRIES
}

pub const fn remediation_for(code: FailureCode) -> RemediationAction {
    match code {
        FailureCode::NoTrades
        | FailureCode::NegativeReturn
        | FailureCode::InsufficientCampaigns
        | FailureCode::PfTooLow => RemediationAction::RetainTelemetryAndMutateCandidate,
        FailureCode::ParityFailure => RemediationAction::ReplayAndReconcileParity,
        FailureCode::Liquidated | FailureCode::DdOverCap => {
            RemediationAction::MarkUnsafeAndRegenerateCandidate
        }
        FailureCode::NonfiniteMetrics => RemediationAction::MarkUnsafeAndRegenerateCandidate,
        FailureCode::StructuralInvalid => RemediationAction::QuarantineAndRegenerateCandidate,
        FailureCode::DataCorruption => RemediationAction::QuarantineAndRebuildData,
        FailureCode::JepaFailure => RemediationAction::RebuildJepaFromCompletedCandles,
    }
}

pub fn remediation_actions(evaluation: &CandidateEvaluation) -> Vec<RemediationAction> {
    let mut actions = Vec::new();
    for failure in &evaluation.failures {
        let action = match failure.code {
            FailureCode::DataCorruption => RemediationAction::QuarantineAndRebuildData,
            FailureCode::StructuralInvalid => RemediationAction::QuarantineAndRegenerateCandidate,
            FailureCode::NoTrades
            | FailureCode::NegativeReturn
            | FailureCode::InsufficientCampaigns
            | FailureCode::PfTooLow => RemediationAction::RetainTelemetryAndMutateCandidate,
            FailureCode::ParityFailure => RemediationAction::ReplayAndReconcileParity,
            FailureCode::JepaFailure => RemediationAction::RebuildJepaFromCompletedCandles,
            // These are observations of an unsafe financial result. They must
            // never be cosmetically repaired or clipped.
            FailureCode::Liquidated | FailureCode::DdOverCap | FailureCode::NonfiniteMetrics => {
                RemediationAction::MarkUnsafeAndRegenerateCandidate
            }
        };
        if !actions.contains(&action) {
            actions.push(action);
        }
    }
    actions
}

pub fn remediate<E: RemediationExecutor>(
    executor: &mut E,
    mut evaluation: CandidateEvaluation,
) -> RemediationReport {
    let mut report = RemediationReport {
        attempts: 0,
        exhausted: false,
        results: Vec::new(),
    };
    while !evaluation.promotable && report.attempts < MAX_REMEDIATION_ATTEMPTS {
        let actions = remediation_actions(&evaluation);
        if actions.is_empty() {
            break;
        }
        report.attempts += 1;
        for action in actions {
            let outcome = executor.execute_remediation(action);
            report.results.push(RemediationResult {
                attempt: report.attempts,
                action,
                applied: outcome.is_ok(),
                detail: outcome.unwrap_or_else(|e| e),
            });
        }
        match executor.reevaluate() {
            Ok(next) => evaluation = next,
            Err(error) => {
                report.results.push(RemediationResult {
                    attempt: report.attempts,
                    action: RemediationAction::MarkUnsafeAndRegenerateCandidate,
                    applied: false,
                    detail: format!("re-evaluation failed: {error}"),
                });
            }
        }
    }
    report.exhausted = !evaluation.promotable && report.attempts >= MAX_REMEDIATION_ATTEMPTS;
    report
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluationFailure {
    pub code: FailureCode,
    pub class: FailureClass,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateEvaluation {
    pub candidate_id: String,
    pub safety_valid: bool,
    pub promotable: bool,
    pub failures: Vec<EvaluationFailure>,
    pub total_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub profit_factor: f64,
    pub campaign_count: usize,
    pub trade_count: usize,
    pub opportunity_count: usize,
    pub evidence_class: String,
}

#[derive(Debug, Clone)]
pub struct EvaluationInput<'a> {
    pub candidate_id: &'a str,
    pub result: &'a BacktestResult,
    /// `None` means parity was not proven; the candidate may be retained for
    /// research, but it cannot be promoted.
    pub parity_passed: Option<bool>,
    /// Caller-provided structural validation from the candidate constructor.
    pub structurally_valid: bool,
}

pub fn evaluate_candidate(input: EvaluationInput<'_>) -> CandidateEvaluation {
    let result = input.result;
    let (campaign_count, _, profit_factor) = result.campaign_metrics();
    let mut failures = Vec::new();

    if !input.structurally_valid {
        failures.push(failure(
            FailureCode::StructuralInvalid,
            "candidate construction failed validation",
        ));
    }
    if !metrics_are_finite(result, profit_factor) {
        failures.push(failure(
            FailureCode::NonfiniteMetrics,
            "one or more replay metrics are non-finite",
        ));
    }
    if result.trades.is_empty() || result.total_trades == 0 {
        failures.push(failure(
            FailureCode::NoTrades,
            "replay produced no completed trades",
        ));
    }
    if result.contains_liquidation() {
        failures.push(failure(
            FailureCode::Liquidated,
            "replay contains a forced liquidation",
        ));
    }
    if result.max_drawdown.is_finite()
        && (result.max_drawdown < 0.0 || result.max_drawdown >= MAX_FULL_WINDOW_DRAWDOWN_PCT)
    {
        failures.push(failure(
            FailureCode::DdOverCap,
            format!(
                "drawdown {:.4}% is at or above {:.2}%",
                result.max_drawdown, MAX_FULL_WINDOW_DRAWDOWN_PCT
            ),
        ));
    }
    if result.total_return_pct <= 0.0 {
        failures.push(failure(
            FailureCode::NegativeReturn,
            format!("return {:.4}% is not positive", result.total_return_pct),
        ));
    }
    if result.opportunity_count < MIN_BACKTEST_TRADES {
        failures.push(failure(
            FailureCode::InsufficientCampaigns,
            format!(
                "{} observed opportunities; {} is the evidence reference (not a hard gate)",
                result.opportunity_count, MIN_BACKTEST_TRADES
            ),
        ));
    }
    if profit_factor < 1.0 {
        failures.push(failure(
            FailureCode::PfTooLow,
            format!("profit factor {:.4} is below 1.0", profit_factor),
        ));
    }
    if input.parity_passed != Some(true) {
        failures.push(failure(
            FailureCode::ParityFailure,
            "causal replay/paper parity was not proven",
        ));
    }

    let safety_valid = failures.iter().all(|f| f.class != FailureClass::HardSafety);
    // Soft evidence is retained and reported, but does not block promotion.
    // Only hard safety failures (or the ordinary economic gates) do.
    let promotable = safety_valid
        && failures.iter().all(|failure| {
            failure.class == FailureClass::SoftEvidence
                && failure.code != FailureCode::ParityFailure
        })
        && result.total_return_pct > 0.0
        && profit_factor >= 1.0;
    CandidateEvaluation {
        candidate_id: input.candidate_id.to_owned(),
        safety_valid,
        promotable,
        failures,
        total_return_pct: result.total_return_pct,
        max_drawdown_pct: result.max_drawdown,
        profit_factor,
        campaign_count,
        trade_count: result.trades.len(),
        opportunity_count: result.opportunity_count,
        evidence_class: if result.opportunity_count < MIN_BACKTEST_TRADES {
            "WEAK_EVIDENCE/LOW_OPPORTUNITY".to_string()
        } else {
            "SUFFICIENT_OPPORTUNITY".to_string()
        },
    }
}

pub fn evaluate_candidate_json(input: EvaluationInput<'_>) -> Result<String, serde_json::Error> {
    serde_json::to_string(&evaluate_candidate(input))
}

fn failure(code: FailureCode, detail: impl Into<String>) -> EvaluationFailure {
    let class = match code {
        FailureCode::Liquidated
        | FailureCode::DdOverCap
        | FailureCode::NoTrades
        | FailureCode::NonfiniteMetrics
        | FailureCode::StructuralInvalid
        | FailureCode::DataCorruption
        | FailureCode::JepaFailure => FailureClass::HardSafety,
        _ => FailureClass::SoftEvidence,
    };
    EvaluationFailure {
        code,
        class,
        detail: detail.into(),
    }
}

fn metrics_are_finite(result: &BacktestResult, profit_factor: f64) -> bool {
    result.total_return_pct.is_finite()
        && result.max_drawdown.is_finite()
        && result.ending_equity.is_finite()
        && result.win_rate.is_finite()
        && result.sharpe.is_finite()
        && profit_factor.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{StrategyParams, Trade};

    fn result(trades: Vec<Trade>, total_return_pct: f64, max_drawdown: f64) -> BacktestResult {
        let (_, _, pf) = {
            let r = BacktestResult {
                symbol: "BTCUSDT".into(),
                interval: 35,
                params: StrategyParams::default(),
                trades: trades.clone(),
                total_return_pct,
                win_rate: 50.0,
                profit_factor: 1.0,
                max_drawdown,
                total_trades: trades.len(),
                sharpe: 1.0,
                ending_equity: 100.0,
                funding_pnl: 0.0,
                opportunity_count: 0,
            };
            r.campaign_metrics()
        };
        BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades,
            total_return_pct,
            win_rate: 50.0,
            profit_factor: pf,
            max_drawdown,
            total_trades: 3,
            sharpe: 1.0,
            ending_equity: 100.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        }
    }

    fn trade(pnl: f64, reason: &str, n: usize) -> Trade {
        Trade {
            entry_time: format!("2026-01-01T00:{n:02}:00Z"),
            exit_time: format!("2026-01-01T01:{n:02}:00Z"),
            entry_price: 100.0 + n as f64,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: pnl,
            costs: 0.0,
            net_pnl: pnl,
            return_pct: pnl,
            reason: reason.into(),
            strategy_snapshot: None,
        }
    }

    #[test]
    fn valid_candidate_is_eligible_and_json_is_machine_readable() {
        let r = result(
            vec![
                trade(1.0, "TAKE_PROFIT", 1),
                trade(1.0, "TAKE_PROFIT", 2),
                trade(1.0, "TAKE_PROFIT", 3),
            ],
            3.0,
            1.0,
        );
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "c-1",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(evaluation.safety_valid);
        assert!(evaluation.promotable);
        let json = evaluate_candidate_json(EvaluationInput {
            candidate_id: "c-1",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        })
        .unwrap();
        assert!(json.contains("\"promotable\":true"));
    }

    #[test]
    fn emits_all_relevant_safety_failures() {
        let r = result(vec![trade(-1.0, "LIQUIDATION", 1)], -1.0, 5.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "bad",
            result: &r,
            parity_passed: Some(false),
            structurally_valid: false,
        });
        let codes: Vec<_> = evaluation
            .failures
            .iter()
            .map(|f| f.code.as_str())
            .collect();
        assert!(codes.contains(&"STRUCTURAL_INVALID"));
        assert!(codes.contains(&"LIQUIDATED"));
        assert!(codes.contains(&"DD_OVER_CAP"));
        assert!(codes.contains(&"NEGATIVE_RETURN"));
        assert!(codes.contains(&"INSUFFICIENT_CAMPAIGNS"));
        assert!(codes.contains(&"PF_TOO_LOW"));
        assert!(codes.contains(&"PARITY_FAILURE"));
        assert!(!evaluation.safety_valid);
    }

    #[test]
    fn nonfinite_metrics_fail_closed() {
        let r = result(vec![trade(1.0, "TAKE_PROFIT", 1)], f64::NAN, 1.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "nan",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(
            evaluation
                .failures
                .iter()
                .any(|f| f.code == FailureCode::NonfiniteMetrics)
        );
        assert!(!evaluation.safety_valid);
    }
    #[test]
    fn weak_evidence_is_retained_as_soft_evidence() {
        let r = result(vec![trade(1.0, "TAKE_PROFIT", 1)], 1.0, 1.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "weak",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(evaluation.safety_valid);
        assert!(evaluation.promotable);
        assert!(
            evaluation
                .failures
                .iter()
                .any(|f| f.code == FailureCode::InsufficientCampaigns
                    && f.class == FailureClass::SoftEvidence)
        );
    }

    #[test]
    fn opportunity_count_is_soft_and_distinct_from_executed_campaigns() {
        let mut r = result(vec![trade(1.0, "TAKE_PROFIT", 1)], 1.0, 1.0);
        r.opportunity_count = 1;
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "sparse-opportunity",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert_eq!(evaluation.campaign_count, 1);
        assert_eq!(evaluation.opportunity_count, 1);
        assert!(evaluation.promotable);
        assert!(
            evaluation
                .failures
                .iter()
                .any(|f| f.code == FailureCode::InsufficientCampaigns)
        );
    }

    #[test]
    fn no_executed_campaign_cannot_promote_from_summary_metrics() {
        let r = result(Vec::new(), 10.0, 1.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "empty-ledger",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(!evaluation.safety_valid);
        assert!(!evaluation.promotable);
        assert!(
            evaluation
                .failures
                .iter()
                .any(|f| f.code == FailureCode::NoTrades && f.class == FailureClass::HardSafety)
        );
    }

    #[test]
    fn every_failure_code_has_an_explicit_remediation_contract() {
        let cases = [
            (
                FailureCode::NoTrades,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::Liquidated,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::DdOverCap,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::NegativeReturn,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::InsufficientCampaigns,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::PfTooLow,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::ParityFailure,
                RemediationAction::ReplayAndReconcileParity,
            ),
            (
                FailureCode::NonfiniteMetrics,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::StructuralInvalid,
                RemediationAction::QuarantineAndRegenerateCandidate,
            ),
            (
                FailureCode::DataCorruption,
                RemediationAction::QuarantineAndRebuildData,
            ),
            (
                FailureCode::JepaFailure,
                RemediationAction::RebuildJepaFromCompletedCandles,
            ),
        ];
        for (code, expected) in cases {
            let evaluation = CandidateEvaluation {
                candidate_id: "contract".into(),
                safety_valid: false,
                promotable: false,
                failures: vec![EvaluationFailure {
                    code,
                    class: FailureClass::SoftEvidence,
                    detail: "test".into(),
                }],
                total_return_pct: 0.0,
                max_drawdown_pct: 0.0,
                profit_factor: 0.0,
                campaign_count: 0,
                trade_count: 0,
                opportunity_count: 0,
                evidence_class: "WEAK_EVIDENCE/LOW_OPPORTUNITY".into(),
            };
            assert_eq!(remediation_actions(&evaluation), vec![expected]);
        }
    }

    #[test]
    fn recovery_faults_have_explicit_actions() {
        assert_eq!(
            remediation_for_recovery(RecoveryFault::UncleanData),
            RemediationAction::QuarantineAndRebuildData
        );
        assert_eq!(
            remediation_for_recovery(RecoveryFault::JepaStateCorrupt),
            RemediationAction::RebuildJepaFromCompletedCandles
        );
        assert_eq!(
            remediation_for_recovery(RecoveryFault::PersistedStateCorrupt),
            RemediationAction::QuarantineAndRegenerateCandidate
        );
        assert_eq!(
            remediation_for_recovery(RecoveryFault::RetryExhausted),
            RemediationAction::PauseFailClosed
        );
    }

    #[test]
    fn retry_exhaustion_is_bounded_and_fail_closed() {
        assert_eq!(MAX_REMEDIATION_ATTEMPTS, 3);
        assert_eq!(
            remediation_for_recovery(RecoveryFault::RetryExhausted),
            RemediationAction::PauseFailClosed
        );
    }

    #[test]
    fn legacy_failure_mapper_matches_live_runtime_actions() {
        let cases = [
            (
                FailureCode::NoTrades,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::Liquidated,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::DdOverCap,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::NegativeReturn,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::InsufficientCampaigns,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::PfTooLow,
                RemediationAction::RetainTelemetryAndMutateCandidate,
            ),
            (
                FailureCode::ParityFailure,
                RemediationAction::ReplayAndReconcileParity,
            ),
            (
                FailureCode::NonfiniteMetrics,
                RemediationAction::MarkUnsafeAndRegenerateCandidate,
            ),
            (
                FailureCode::StructuralInvalid,
                RemediationAction::QuarantineAndRegenerateCandidate,
            ),
            (
                FailureCode::DataCorruption,
                RemediationAction::QuarantineAndRebuildData,
            ),
            (
                FailureCode::JepaFailure,
                RemediationAction::RebuildJepaFromCompletedCandles,
            ),
        ];
        for (code, expected) in cases {
            assert_eq!(
                remediation_for(code),
                expected,
                "stale mapping for {code:?}"
            );
        }
    }

    #[test]
    fn unsafe_results_are_regenerated_not_repaired_or_retained_for_promotion() {
        for code in [FailureCode::Liquidated, FailureCode::DdOverCap] {
            assert_eq!(
                remediation_actions(&CandidateEvaluation {
                    candidate_id: "unsafe".into(),
                    safety_valid: false,
                    promotable: false,
                    failures: vec![EvaluationFailure {
                        code,
                        class: FailureClass::HardSafety,
                        detail: "unsafe".into()
                    }],
                    total_return_pct: -1.0,
                    max_drawdown_pct: 6.0,
                    profit_factor: 0.0,
                    campaign_count: 1,
                    trade_count: 1,
                    opportunity_count: 1,
                    evidence_class: "WEAK_EVIDENCE/LOW_OPPORTUNITY".into()
                }),
                vec![RemediationAction::MarkUnsafeAndRegenerateCandidate]
            );
        }
        let r = result(vec![trade(-1.0, "LIQUIDATION", 1)], -1.0, 6.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "unsafe",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(!evaluation.safety_valid);
        assert!(!evaluation.promotable);
    }

    #[test]
    fn weak_evidence_is_retained_while_remediation_mutates_it() {
        let r = result(vec![trade(1.0, "TAKE_PROFIT", 1)], 1.0, 1.0);
        let evaluation = evaluate_candidate(EvaluationInput {
            candidate_id: "weak-retained",
            result: &r,
            parity_passed: Some(true),
            structurally_valid: true,
        });
        assert!(evaluation.safety_valid);
        assert!(evaluation.promotable);
        assert!(
            evaluation
                .failures
                .iter()
                .all(|failure| remediation_actions(&CandidateEvaluation {
                    failures: vec![failure.clone()],
                    ..evaluation.clone()
                }) == vec![RemediationAction::RetainTelemetryAndMutateCandidate])
        );
    }

    #[test]
    fn remediation_contract_is_restart_safe_and_quarantines_corrupt_candidates() {
        assert_eq!(
            remediation_for_recovery(RecoveryFault::PersistedStateCorrupt),
            RemediationAction::QuarantineAndRegenerateCandidate
        );
        assert_eq!(
            remediation_actions(&CandidateEvaluation {
                candidate_id: "corrupt".into(),
                safety_valid: false,
                promotable: false,
                failures: vec![EvaluationFailure {
                    code: FailureCode::StructuralInvalid,
                    class: FailureClass::HardSafety,
                    detail: "bad".into()
                }],
                total_return_pct: 0.0,
                max_drawdown_pct: 0.0,
                profit_factor: 0.0,
                campaign_count: 0,
                trade_count: 0,
                opportunity_count: 0,
                evidence_class: "WEAK_EVIDENCE/LOW_OPPORTUNITY".into(),
            }),
            vec![RemediationAction::QuarantineAndRegenerateCandidate]
        );
        assert_eq!(
            remediation_actions(&CandidateEvaluation {
                candidate_id: "nan".into(),
                safety_valid: false,
                promotable: false,
                failures: vec![EvaluationFailure {
                    code: FailureCode::NonfiniteMetrics,
                    class: FailureClass::HardSafety,
                    detail: "bad".into()
                }],
                total_return_pct: 0.0,
                max_drawdown_pct: 0.0,
                profit_factor: 0.0,
                campaign_count: 0,
                trade_count: 0,
                opportunity_count: 0,
                evidence_class: "WEAK_EVIDENCE/LOW_OPPORTUNITY".into(),
            }),
            vec![RemediationAction::MarkUnsafeAndRegenerateCandidate]
        );
    }
}
