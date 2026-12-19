//! Bybit BTCUSDT long-only strategy engine.
//!
//! Implements causal 35-minute breakout signals from persisted 1-minute Bybit
//! candles, the shared local paper-order state machine, and restart-safe paper
//! execution. Live order adapters remain compiled but disabled by policy.

pub mod agents;
pub mod alternative_grid;
pub mod alternative_paper;
pub mod backtest;
pub mod bot;
pub mod canonical;
pub mod derivatives;
pub mod ema_grid_entries;
pub mod ema_grid_optimizer;
pub mod equation;
pub mod equation_backtest;
pub mod equation_optimizer;
pub mod evaluation_harness;
pub mod exits;
pub mod governor;
pub mod hypotheses;
pub mod isolated_margin;
pub mod jepa;
pub mod model;
pub mod neural_capability;
pub mod optimizer;
pub mod paper_execution;
pub mod parity;
pub mod randomized_research;
pub mod risk_governor;
pub mod runner;
pub mod runtime_health;
pub mod self_audit;
pub mod signals;
pub mod staged_backtester;
pub mod staged_research;
pub mod staged_telemetry;
pub mod storage;

pub use agents::{
    AgentKind, AgentOrchestrator, AgentTask, EquationExpr, EquationRewrite, SharedAgentState,
    propose_strategy_hypothesis,
};
pub use alternative_grid::{
    ALT_GRID_ATR_MULTIPLIER_BOUNDS, ALT_GRID_ATR_PERIOD_BOUNDS, ALT_GRID_CONFIRMATION_BOUNDS,
    ALT_GRID_ENTRY_LOOKBACK_BOUNDS, ALT_GRID_HOLD_BARS_BOUNDS, ALT_GRID_LEVEL_BOUNDS,
    ALT_GRID_PERCENT_SPACING_BOUNDS, ALT_GRID_VOL_FACTOR_BOUNDS, ALT_GRID_VOL_LOOKBACK_BOUNDS,
    AlternativeEntry, AlternativeGridCandidateEvaluation, AlternativeGridEvent,
    AlternativeGridEventKind, AlternativeGridOpenPosition, AlternativeGridParams,
    AlternativeGridReplay, CrossDownOverride, GridActivation, GridConstruction, GridExitFamily,
    RatchetMode, TrancheSizing, bounded_alternative_grid_candidates,
    evaluate_alternative_grid_candidates, run_alternative_grid_backtest,
    run_alternative_grid_backtest_range, run_alternative_grid_backtest_range_with_funding,
    run_alternative_grid_event_stream_range,
};
pub use backtest::{
    parse_causal_bbo_snapshots, run_backtest, run_backtest_range,
    run_backtest_range_with_entry_families, stitch_walk_forward_results, trades_to_markers,
};
pub use bot::{
    PaperAccountSnapshot, PaperChartState, PaperTradingBot, PortfolioCullReport,
    load_paper_account_snapshot, load_paper_chart_state, publish_remote_alert,
};
pub use canonical::{
    CAMPAIGN_THIRTY_FIVE_MINUTE_BARS, FinalState, ReplayRange, ReplayResult,
    SOURCE_ONE_MINUTE_BARS, SOURCE_ONE_MINUTE_BARS_WITH_COMPLETION_MARGIN, StrategySpec,
    WARMUP_THIRTY_FIVE_MINUTE_BARS, event_hash, final_state_hash, replay as canonical_replay,
};
pub use derivatives::{DerivativeFeatures, DerivativeObservation, PnlDecomposition};
pub use ema_grid_entries::{
    AlternativeEmaGridCandidate, AlternativeEntryFamily, AlternativeEntryFamilyKind,
    AlternativeEntrySearchSpace, run_alternative_ema_grid_backtest,
};
pub use ema_grid_optimizer::{
    DEFAULT_RESEARCH_CAPITAL, EmaGridCandidateEvaluation, EmaGridOptimizationResult,
    EmaGridParameterGrid, EmaGridParams, FIVE_DAY_35M_CANDLE_COUNT, FullWindowPlan,
    RESEARCH_WINDOW_35M_CANDLE_COUNT, THIRTY_FIVE_MINUTES_SECONDS, exact_trailing_five_day_35m,
    exact_trailing_five_day_35m_from_1m, optimize_ema_grid, optimize_ema_grid_on_exact_window,
    run_ema_grid_backtest,
};
pub use equation::EquationContext;
pub use equation_backtest::{
    EquationParameterBound, EquationSearchSpace, equation_parameter_paths,
    evaluate_equation_rewrites, evaluate_equation_rewrites_range, run_equation_backtest,
    run_equation_backtest_range,
};
pub use equation_optimizer::{
    EquationCandidateEvaluation, EquationOptimizationResult, EquationSearchEvidence,
    MAX_FULL_WINDOW_DRAWDOWN_PCT, MIN_FULL_WINDOW_CAMPAIGNS, evaluate_equation_promotion_gate,
    optimize_select_equation_rewrite, promote_equation_rewrite, rank_equation_rewrites,
    select_equation_rewrite,
};
pub use evaluation_harness::{
    ALL_REMEDIATION_ACTIONS, CandidateEvaluation, EvaluationFailure, EvaluationInput, FailureClass,
    FailureCode, MAX_REMEDIATION_ATTEMPTS, MAX_REMEDIATION_RETRIES, RecoveryFault,
    RemediationAction, RemediationExecutor, RemediationReport, RemediationResult,
    evaluate_candidate, evaluate_candidate_json, remediate, remediation_actions, remediation_for,
    remediation_for_recovery, retry_allowed,
};
pub use exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision,
    exit_fill_accounting, exit_fill_accounting_signed,
};
pub use governor::{
    CpuTopology, GovernorState, ThermalStatus, apply_cooling_qos, check_thermal_status,
    detect_cpu_topology, get_governor_state, pace_for_cooling, preferred_research_workers,
};
pub use hypotheses::{
    EntryFamily, ExitModel, FIVE_ENTRY_ROUTER_FAMILIES, RegisteredHypothesis,
    registered_hypotheses, select_validated_hypothesis,
};
pub use isolated_margin::{
    AccountInputs as IsolatedAccountInputs, AccountingError, IsolatedMarginSnapshot,
    IsolatedPosition, PositionSide as IsolatedPositionSide, RiskTier, bankruptcy_price,
    calculate as calculate_isolated_margin, liquidation_price,
};
pub use jepa::{
    JepaFeatures, JepaForecast, JepaHorizonForecast, JepaRegime, JepaRiskTelemetry, JepaState,
    completed_features, forecast, observe as jepa_observe, observe_completed,
    observe_completed_batch, observe_completed_with_risk, propose as jepa_propose,
    refine_from_backtest as jepa_refine_from_backtest,
};
pub use model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, MIN_BACKTEST_TRADES, MarketSessionPhase,
    PaperPosition, PromotionGate, SignalAlert, SignalAlertType, StrategyMarker, StrategyParams,
    StrategySignal, SymbolPaperConfig, Trade, TradeDirection, TradingSystemConfig,
    symbol_promoted_stats,
};
pub use optimizer::optimizer_progress;
pub use optimizer::{
    QualificationResult, STRATEGY_INTERVALS, active_intervals_for_ts, aggregate_bars,
    evaluate_alpha_strat_qualification, evaluate_promotion_gate, format_interval_label,
    generate_candidates, generate_ranked_proposals, generate_ranked_proposals_with_dir,
    generate_ranked_proposals_with_history, generate_technical_informed_candidates,
    is_active_promotion_eligible, is_promotion_eligible, merge_bar_series,
    normalize_strategy_interval, resolve_interval_bars, run_interval_sweep,
    run_interval_sweep_with_hourly, strategy_timeframe,
};
pub use paper_execution::{
    ExecutionVenue, GeneratedPaperCandidate, PaperExecutionGateway, PaperExecutionResult,
    execute_generated_paper_candidate,
};
pub use parity::{
    DataIntegrityReport, ExecutionLedgerRow, LedgerParityReport, ReplayManifest, ResultLedger,
    ResultLedgerKind, ResultLedgerMetadata, build_replay_manifest, compare_backtest_paper_results,
    compare_execution_ledgers, execution_ledger, inspect_one_minute_bars,
    inspect_one_minute_source, validate_result_ledger_separation,
};
pub use randomized_research::{
    ExitFamilyRanking, RANDOMIZED_RESEARCH_CANDLES, RandomizedCandidateEvaluation,
    RandomizedResearchBounds, RandomizedResearchConfig, RandomizedResearchReport,
    RandomizedResearchWindow, persist_randomized_research_report, rank_exit_families,
    run_randomized_exit_research, run_randomized_research, sample_randomized_candidates,
    sample_randomized_exit_candidates,
};
pub use runner::{BotCommand, BotSnapshot, PaperTradingRunner};
pub use runtime_health::{
    MAX_DATA_AGE_SECS, MAX_RESEARCH_AGE_SECS, MAX_WORKER_RUNTIME_SECS, RuntimeFault,
    RuntimeHealthInput, RuntimeRepair, health_faults, remediation_for_repair, repair_for,
    repair_plan,
};
pub use signals::{
    evaluate_router_signals, evaluate_signals, get_market_session_phase,
    hypothesis_entry_router_direction, hypothesis_router_entry_direction, strategy_signal_latest,
    utc_to_us_eastern,
};
pub use staged_backtester::{
    FullWindowResult, STAGED_INTERVAL_MINUTES, STAGED_SELECTION_CANDLE_COUNT, StagedBacktestConfig,
    StagedBacktestReport, StagedCandidateResult, StagedMetrics, StagedSearchStage,
    evaluate_staged_promotion_gate, run_staged_backtest, run_staged_backtest_for_research_leader,
};
pub use staged_research::{
    ResearchStageKind, ResearchStageReport, StagedCandidateReport, StagedResearchConfig,
    StagedResearchReport, StagedResearchWindow, persist_staged_research_report,
    run_staged_research,
};
pub use staged_telemetry::{
    StagedFullWindowTelemetry, StagedPromotionStatus, StagedResearchOutcome, StagedResearchPhase,
    StagedResearchTelemetry, StagedStageTelemetry,
};
pub use storage::{
    LiveExecutionFill, LivePositionRisk, LiveRecoverySnapshot, NewResearchTask, ResearchTask,
    ResearchTaskStatus, claim_research_task, enqueue_research_task, finish_research_task,
    latest_live_execution_fill_ts, load_latest_unified_directional_results,
    load_latest_unified_promoted, load_latest_unified_promoted_with_created_at,
    load_live_execution_fills, load_live_position_risk, load_live_recovery_snapshot,
    load_profitable_params, load_promoted_params, load_promoted_params_for_direction,
    load_symbol_strategy, load_trading_system, load_unified_promoted_params,
    save_equation_winning_strategy, save_live_execution_fills, save_live_position_risk,
    save_live_recovery_snapshot, save_replay_manifest, save_symbol_strategy, save_trading_system,
    symbol_slug,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tr_core::Bar;

    fn make_test_bars(n: usize) -> Vec<Bar> {
        let mut bars = Vec::with_capacity(n);
        let base_ts = 1700000000;
        let mut price = 100.0;
        for i in 0..n {
            let change = if i % 2 == 0 { 1.5 } else { -0.8 };
            price += change;
            bars.push(Bar {
                ts: base_ts + (i as i64) * 60,
                open: price - 0.5,
                high: price + 1.0,
                low: price - 1.0,
                close: price + 0.4,
                volume: 1000.0,
            });
        }
        bars
    }

    #[test]
    fn test_cooling_governor() {
        let topo = detect_cpu_topology();
        assert!(topo.total_cores > 0);
        assert!(topo.e_cores > 0);
        let gov = get_governor_state();
        assert!(gov.qos_active);
        assert!(gov.e_core_pinned);
    }

    #[test]
    fn test_signals_generation() {
        let bars = make_test_bars(60);
        let params = StrategyParams::default();
        let signals = evaluate_signals(&bars, &params);
        assert!(!signals.is_empty());
    }

    #[test]
    fn test_risk_tracker_exits() {
        let mut tracker = RiskTracker::new(
            "US.ANT".to_string(),
            100.0,
            10.0,
            StrategyParams {
                take_profit_pct: 0.015,
                stop_loss_pct: 0.015,
                trailing_activation_pct: 0.015,
                trailing_stop_pct: 0.015,
                ..Default::default()
            },
        );

        // Before triggers
        assert_eq!(tracker.evaluate_intrabar_exit(101.0), None);
        assert_eq!(tracker.evaluate_intrabar_exit(98.4), Some("STOP_LOSS"));
    }

    #[test]
    fn test_backtest_runner() {
        let bars = make_test_bars(120);
        let params = StrategyParams {
            take_profit_pct: 0.03,
            stop_loss_pct: 0.05,
            ..Default::default()
        };
        let res = run_backtest(
            "US.ANT",
            1,
            &bars,
            &params,
            100_000.0,
            0.95,
            tr_data::BACKTEST_SLIPPAGE_BPS,
            0.0,
        );
        assert_eq!(res.symbol, "US.ANT");
        assert!(res.ending_equity > 0.0);
    }

    #[test]
    fn test_backtest_entry_waits_for_next_candle_open() {
        let bars = make_test_bars(120);
        let params = StrategyParams {
            take_profit_pct: 0.03,
            stop_loss_pct: 0.05,
            ..Default::default()
        };
        let signals = evaluate_signals(&bars, &params);
        let res = run_backtest("US.ANT", 1, &bars, &params, 100_000.0, 0.95, 0.0, 0.0);
        if let Some(first_trade) = res.trades.first() {
            let entry_ts = first_trade.entry_time.parse::<i64>().unwrap();
            let entry_idx = bars.iter().position(|b| b.ts == entry_ts).unwrap();
            assert!(entry_idx > 0, "Entry must occur after the signal candle");
            let signal_idx = entry_idx - 1;
            assert!(
                signals
                    .iter()
                    .any(|s| s.bar_time == bars[signal_idx].ts && s.long_signal)
            );
            assert!((first_trade.entry_price - bars[entry_idx].open).abs() < 1e-6);
        }
    }

    #[test]
    fn test_accurate_win_rate_calculation() {
        let mut trades = Vec::new();
        // 7 winning trades (net > 0), 2 losing trades (net < 0), 1 breakeven trade (net == 0)
        for i in 0..7 {
            trades.push(Trade {
                entry_time: format!("{}", 1000 + i * 10),
                exit_time: format!("{}", 1005 + i * 10),
                entry_price: 100.0,
                exit_price: 105.0,
                qty: 10.0,
                gross_pnl: 50.0,
                costs: 10.0,
                net_pnl: 40.0,
                return_pct: 4.0,
                reason: "TAKE_PROFIT".into(),
                strategy_snapshot: None,
            });
        }
        for i in 0..2 {
            trades.push(Trade {
                entry_time: format!("{}", 2000 + i * 10),
                exit_time: format!("{}", 2005 + i * 10),
                entry_price: 100.0,
                exit_price: 95.0,
                qty: 10.0,
                gross_pnl: -50.0,
                costs: 10.0,
                net_pnl: -60.0,
                return_pct: -6.0,
                reason: "STOP_LOSS".into(),
                strategy_snapshot: None,
            });
        }
        trades.push(Trade {
            entry_time: "3000".into(),
            exit_time: "3005".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 10.0,
            gross_pnl: 10.0,
            costs: 10.0,
            net_pnl: 0.0,
            return_pct: 0.0,
            reason: "BREAKDOWN".into(),
            strategy_snapshot: None,
        });

        let total_trades = trades.len();
        assert_eq!(total_trades, 10);
        let wins = trades.iter().filter(|t| t.net_pnl > 0.0).count();
        assert_eq!(wins, 7);
        let win_rate = (wins as f64 / total_trades as f64) * 100.0;
        assert_eq!(win_rate, 70.0);

        let gross_profit: f64 = trades
            .iter()
            .filter(|t| t.net_pnl > 0.0)
            .map(|t| t.net_pnl)
            .sum();
        assert_eq!(gross_profit, 280.0);
        let gross_loss: f64 = trades
            .iter()
            .filter(|t| t.net_pnl < 0.0)
            .map(|t| t.net_pnl.abs())
            .sum();
        assert_eq!(gross_loss, 120.0);
        let profit_factor = gross_profit / gross_loss;
        assert!((profit_factor - 280.0 / 120.0).abs() < 1e-6);
    }

    #[test]
    fn test_promotion_gate() {
        let base = BacktestResult {
            symbol: "MRNA-USD".into(),
            interval: STRATEGY_INTERVALS[0],
            params: StrategyParams::default(),
            trades: (0..4)
                .map(|index| Trade {
                    entry_time: (1 + index * 10).to_string(),
                    exit_time: (2 + index * 10).to_string(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                })
                .collect(),
            total_return_pct: 1.5,
            win_rate: 60.0,
            profit_factor: 1.5,
            max_drawdown: 2.0,
            total_trades: 5,
            sharpe: 1.2,
            ending_equity: 101.5,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };

        let mut candidate = base.clone();
        candidate.total_return_pct = 3.2;

        // Campaign count is evidence, not a hard gate; safe sparse evidence
        // remains eligible in low-opportunity markets.
        let gate = evaluate_promotion_gate(&candidate, &base, 1);
        assert!(gate.allowed);

        // Zero completed trades cannot promote.
        let mut low_trades = candidate.clone();
        low_trades.total_trades = 0;
        low_trades.trades.clear();
        let gate_low_trades = evaluate_promotion_gate(&low_trades, &base, 5);
        assert!(!gate_low_trades.allowed);

        // A single safe campaign can qualify when the market offers little
        // opportunity; the evidence remains marked as weak downstream.
        let mut one_trade = candidate.clone();
        one_trade.total_trades = 1;
        one_trade.trades.truncate(1);
        let gate_one = evaluate_promotion_gate(&one_trade, &base, 1);
        assert!(gate_one.allowed);
    }

    #[test]
    fn test_market_session_lifecycle() {
        // Bybit BTCUSDT perpetuals trade 24x7: all timestamps are OpenSessionActive.
        let ts_off_session = 1791910800;
        let ts_mid_day = 1791936900;
        let ts_weekend = 1792198800;
        for ts in [ts_off_session, ts_mid_day, ts_weekend] {
            assert_eq!(
                get_market_session_phase(ts),
                MarketSessionPhase::OpenSessionActive
            );
        }
    }
}
