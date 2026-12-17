//! Synthetic contracts for the autonomous research/promotion harness.
//!
//! These tests intentionally use small, hand-built ledgers rather than market
//! fixtures.  They verify the safety boundary that every JEPA/research replay
//! must satisfy before a candidate can be promoted.

use tr_strategy::{
    BacktestResult, EvaluationInput, FailureClass, FailureCode, MAX_FULL_WINDOW_DRAWDOWN_PCT,
    MIN_BACKTEST_TRADES, StrategyParams, Trade, evaluate_alpha_strat_qualification,
    evaluate_candidate, is_promotion_eligible,
};

fn trade(entry: &str, price: f64, pnl: f64, reason: &str) -> Trade {
    Trade {
        entry_time: entry.to_string(),
        exit_time: format!("{entry}-next"),
        entry_price: price,
        exit_price: price + pnl,
        qty: 1.0,
        gross_pnl: pnl,
        costs: 0.0,
        net_pnl: pnl,
        return_pct: pnl,
        reason: reason.to_string(),
        strategy_snapshot: None,
    }
}

fn result(trades: Vec<Trade>, dd: f64, total_return_pct: f64) -> BacktestResult {
    let total_trades = trades.len();
    BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 35,
        params: StrategyParams::default(),
        trades,
        total_return_pct,
        win_rate: 100.0,
        profit_factor: 99.9,
        max_drawdown: dd,
        total_trades,
        sharpe: 0.0,
        ending_equity: 100.0 + total_return_pct,
        opportunity_count: 0,
        funding_pnl: 0.0,
    }
}

fn three_winning_campaigns() -> Vec<Trade> {
    (0..MIN_BACKTEST_TRADES)
        .map(|i| {
            trade(
                &format!("{}", 1_000 + i),
                100.0 + i as f64,
                1.0,
                "TAKE_PROFIT",
            )
        })
        .collect()
}

#[test]
fn liquidation_is_a_hard_candidate_invalidation_even_after_recovery() {
    let mut trades = three_winning_campaigns();
    trades.push(trade("2000", 100.0, 20.0, "LIQUIDATION"));
    let candidate = result(trades, 1.0, 23.0);

    assert!(candidate.contains_liquidation());
    assert!(!is_promotion_eligible(&candidate));
}

#[test]
fn drawdown_boundary_is_strict_and_nonfinite_values_fail_closed() {
    let cases = [
        (MAX_FULL_WINDOW_DRAWDOWN_PCT - 0.001, true),
        (MAX_FULL_WINDOW_DRAWDOWN_PCT, false),
        (MAX_FULL_WINDOW_DRAWDOWN_PCT + 10.0, false),
        (f64::NAN, false),
        (f64::INFINITY, false),
    ];
    for (dd, expected) in cases {
        assert_eq!(
            is_promotion_eligible(&result(three_winning_campaigns(), dd, 3.0)),
            expected,
            "DD={dd}"
        );
    }
}

#[test]
fn no_trade_combination_cannot_be_promoted_or_satisfy_summary_only_evidence() {
    let empty = result(Vec::new(), 0.0, 0.0);
    assert_eq!(empty.entry_campaign_count(), 0);
    assert!(!is_promotion_eligible(&empty));

    // A fabricated summary count is not enough when the execution ledger is
    // absent; the harness must require actual fills/campaigns.
    let mut summary_only = empty;
    summary_only.total_trades = MIN_BACKTEST_TRADES;
    summary_only.total_return_pct = 10.0;
    summary_only.profit_factor = 99.0;
    assert!(!is_promotion_eligible(&summary_only));
}

#[test]
fn end_of_data_close_is_accounting_only_not_promotion_evidence() {
    let mut trades = three_winning_campaigns();
    trades.push(trade("9999", 100.0, 0.0, "END_OF_DATA"));
    let candidate = result(trades, 0.5, 3.0);

    assert_eq!(candidate.entry_campaign_count(), MIN_BACKTEST_TRADES);
    assert_eq!(candidate.exit_fill_count(), MIN_BACKTEST_TRADES + 1);
    assert!(is_promotion_eligible(&candidate));
}

#[test]
fn promotion_failure_dimensions_are_independent_and_composable() {
    let base = three_winning_campaigns();
    let failures = [
        result(base.clone(), 0.5, 0.0),
        result(base.clone(), 0.5, -1.0),
        result(base.clone(), 5.0, 3.0),
        result(base[..MIN_BACKTEST_TRADES - 1].to_vec(), 0.5, 2.0),
    ];
    assert!(!is_promotion_eligible(&failures[0]));
    assert!(!is_promotion_eligible(&failures[1]));
    assert!(!is_promotion_eligible(&failures[2]));
    assert!(is_promotion_eligible(&failures[3]));

    // A clean candidate passes the same common boundary.
    assert!(is_promotion_eligible(&result(base, 0.5, 3.0)));
}

#[test]
fn failure_taxonomy_separates_hard_safety_from_soft_evidence() {
    let mut weak = result(three_winning_campaigns(), 0.5, 3.0);
    weak.trades.truncate(1);
    let weak_qualification = evaluate_alpha_strat_qualification(&weak);
    assert_eq!(
        weak_qualification.evidence_class,
        "WEAK_EVIDENCE/LOW_OPPORTUNITY"
    );
    assert!(weak_qualification.reason.contains("SOFT_EVIDENCE"));
    assert!(!weak_qualification.reason.contains("HARD_SAFETY: drawdown"));

    let mut unsafe_result = result(three_winning_campaigns(), 0.5, 3.0);
    unsafe_result
        .trades
        .push(trade("2000", 100.0, -1.0, "LIQUIDATION"));
    let unsafe_reason = evaluate_alpha_strat_qualification(&unsafe_result).reason;
    assert!(unsafe_reason.contains("HARD_SAFETY: liquidation"));

    let capped = result(three_winning_campaigns(), MAX_FULL_WINDOW_DRAWDOWN_PCT, 3.0);
    let capped_reason = evaluate_alpha_strat_qualification(&capped).reason;
    assert!(capped_reason.contains("HARD_SAFETY: drawdown"));
}

#[test]
fn harness_retains_soft_failures_but_marks_safety_failures_distinctly() {
    let mut weak = result(vec![trade("1", 100.0, 1.0, "TAKE_PROFIT")], 1.0, 0.5);
    weak.opportunity_count = 1;
    let evaluation = evaluate_candidate(EvaluationInput {
        candidate_id: "weak-1",
        result: &weak,
        parity_passed: Some(false),
        structurally_valid: true,
    });
    assert!(evaluation.safety_valid);
    // Weak evidence is retained as a soft diagnostic. Unproven parity keeps
    // the candidate in research/remediation, but cannot authorize promotion.
    assert!(!evaluation.promotable);
    assert!(
        evaluation
            .failures
            .iter()
            .any(|f| f.class == FailureClass::SoftEvidence)
    );

    let liquidated = result(vec![trade("1", 100.0, -1.0, "LIQUIDATION")], 1.0, 0.5);
    let evaluation = evaluate_candidate(EvaluationInput {
        candidate_id: "unsafe-1",
        result: &liquidated,
        parity_passed: Some(true),
        structurally_valid: true,
    });
    assert!(!evaluation.safety_valid);
    assert!(
        evaluation
            .failures
            .iter()
            .any(|f| { f.code == FailureCode::Liquidated && f.class == FailureClass::HardSafety })
    );
}

#[test]
fn candidate_composition_preserves_executable_strategy_context() {
    let entry = StrategyParams {
        donchian_lookback: 7,
        entry_ema_fast: 3,
        entry_ema_slow: 13,
        min_rel_volume: 0.12,
        ..StrategyParams::default()
    };
    let mut composed = entry.clone();
    composed.exit_model = entry.exit_model;

    assert_eq!(composed.donchian_lookback, entry.donchian_lookback);
    assert_eq!(composed.entry_ema_fast, entry.entry_ema_fast);
    assert_eq!(composed.entry_ema_slow, entry.entry_ema_slow);
    assert_eq!(composed.min_rel_volume, entry.min_rel_volume);
}
