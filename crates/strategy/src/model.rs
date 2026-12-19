use crate::optimizer::STRATEGY_INTERVALS;
use serde::{Deserialize, Serialize};

/// Single source of truth for the original long-entry contract.
pub const DONCHIAN_LOOKBACK_BOUNDS: (usize, usize) = (22, 45);
pub const ENTRY_DONCHIAN_LOOKBACK_BOUNDS: (usize, usize) = (2, 45);
pub const ENTRY_EMA_FAST_BOUNDS: (usize, usize) = (2, 8);
pub const ENTRY_EMA_SLOW_BOUNDS: (usize, usize) = (3, 89);
pub const ATR_PERIOD_BOUNDS: (usize, usize) = (4, 14);
pub const ATR_REGIME_PERIOD_BOUNDS: (usize, usize) = (20, 50);
pub const EFFICIENCY_PERIOD_BOUNDS: (usize, usize) = (10, 20);
pub const EMA_PERIOD_BOUNDS: (usize, usize) = (10, 100);
pub const VWAP_WINDOW_BOUNDS: (usize, usize) = (44, 96);
pub const VOLATILITY_BAND_PERIOD_BOUNDS: (usize, usize) = (2, 14);
pub const VOLUME_MULTIPLIER_BOUNDS: (f64, f64) = (0.9, 1.5);
pub const MIN_REL_VOLUME_BOUNDS: (f64, f64) = (0.1, 2.0);

/// Direction is retained as an explicit model invariant while the long and
/// short applications migrate their shared callers to direction-specific
/// projects. It is not an entry trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TradeDirection {
    #[default]
    Long,
    Short,
}

/// Cash impact of one Bybit funding settlement for the long position.
pub fn funding_cashflow(notional: f64, rate: f64) -> f64 {
    -(notional.max(0.0) * rate)
}

/// Market session lifecycle phase:
/// - IdleOffSession: 17:00 ET to 08:30 ET (and weekends) -> Completely idle outside open session.
/// - WakingPreSession: 08:30 ET to 09:30 ET (1 hour before session open) -> Wakes up, pre-market quote/candle prep, flat.
/// - OpenSessionActive: 09:30 ET to 16:00 ET -> Active open session trading (with open delay if configured).
/// - PostSessionWindDown: 16:00 ET to 17:00 ET (1 hour after session close) -> Post-market settlement, closes open positions, idles at 17:00.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MarketSessionPhase {
    #[default]
    IdleOffSession,
    WakingPreSession,
    OpenSessionActive,
    PostSessionWindDown,
}

impl MarketSessionPhase {
    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::IdleOffSession => "🌙 IDLE (OFF-SESSION)",
            Self::WakingPreSession => "🌅 WAKING UP (PRE-SESSION)",
            Self::OpenSessionActive => "⚡ OPEN SESSION (ACTIVE)",
            Self::PostSessionWindDown => "🌆 POST-SESSION (WIND-DOWN)",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::IdleOffSession => "Off-session idle state.",
            Self::WakingPreSession => {
                "Pre-session warm-up: ingesting quotes and calculating risk state."
            }
            Self::OpenSessionActive => {
                "Bybit BTCUSDT linear perpetual session active (11x isolated paper mode; fixed 35m candles)."
            }
            Self::PostSessionWindDown => "Post-session wind-down state.",
        }
    }

    pub fn is_active_trading(&self) -> bool {
        matches!(self, Self::OpenSessionActive)
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Self::IdleOffSession)
    }
}

fn default_stop_loss() -> f64 {
    0.1324
}
fn default_take_profit() -> f64 {
    0.0274
}
fn default_active_symbol() -> String {
    "BTCUSDT".to_string()
}
fn default_mode() -> String {
    "PAPER".to_string()
}
fn default_allocation() -> f64 {
    tr_data::EXECUTION_ALLOCATION
}
fn default_workers() -> usize {
    crate::governor::preferred_research_workers()
}
fn default_max_cpu() -> f64 {
    78.0
}
fn default_interval() -> usize {
    35
}
fn default_min_rel_volume() -> f64 {
    0.25
}
fn default_initial_qty() -> f64 {
    0.0
}
fn default_trailing_activation() -> f64 {
    // The fixed trailing protection is armed immediately at entry.
    0.0
}
fn default_trailing_stop() -> f64 {
    0.003
}
fn default_donchian_lookback() -> usize {
    45
}
fn default_entry_ema_fast() -> usize {
    8
}
fn default_entry_ema_slow() -> usize {
    89
}
fn default_atr_period() -> usize {
    14
}
fn default_atr_regime_period() -> usize {
    50
}
fn default_efficiency_period() -> usize {
    20
}
fn default_ema_period() -> usize {
    100
}
fn default_vwap_window() -> usize {
    96
}
fn default_volatility_band_period() -> usize {
    14
}
fn default_volume_multiplier() -> f64 {
    1.5
}

fn default_entry_family() -> crate::hypotheses::EntryFamily {
    crate::hypotheses::EntryFamily::DonchianEma
}
fn default_exit_model() -> crate::hypotheses::ExitModel {
    crate::hypotheses::ExitModel::AtrBracket
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyParams {
    #[serde(default = "default_entry_family")]
    pub entry_family: crate::hypotheses::EntryFamily,
    #[serde(default = "default_exit_model")]
    pub exit_model: crate::hypotheses::ExitModel,
    #[serde(default)]
    pub direction: TradeDirection,
    #[serde(default = "default_stop_loss")]
    pub stop_loss_pct: f64,
    #[serde(default = "default_take_profit")]
    pub take_profit_pct: f64,
    #[serde(default = "default_trailing_activation")]
    pub trailing_activation_pct: f64,
    #[serde(default = "default_trailing_stop")]
    pub trailing_stop_pct: f64,
    #[serde(default = "default_min_rel_volume")]
    pub min_rel_volume: f64,
    #[serde(default = "default_donchian_lookback")]
    pub donchian_lookback: usize,
    #[serde(default = "default_entry_ema_fast")]
    pub entry_ema_fast: usize,
    #[serde(default = "default_entry_ema_slow")]
    pub entry_ema_slow: usize,
    #[serde(default = "default_atr_period")]
    pub atr_period: usize,
    #[serde(default = "default_atr_regime_period")]
    pub atr_regime_period: usize,
    #[serde(default = "default_efficiency_period")]
    pub efficiency_period: usize,
    #[serde(default = "default_ema_period")]
    pub ema_period: usize,
    #[serde(default = "default_vwap_window")]
    pub vwap_window: usize,
    #[serde(default = "default_volatility_band_period")]
    pub volatility_band_period: usize,
    #[serde(default = "default_volume_multiplier")]
    pub volume_multiplier: f64,
}

impl Default for StrategyParams {
    fn default() -> Self {
        Self {
            entry_family: default_entry_family(),
            exit_model: default_exit_model(),
            direction: TradeDirection::Long,
            stop_loss_pct: 0.02,
            take_profit_pct: 0.03,
            trailing_activation_pct: default_trailing_activation(),
            trailing_stop_pct: default_trailing_stop(),
            min_rel_volume: default_min_rel_volume(),
            donchian_lookback: default_donchian_lookback(),
            entry_ema_fast: default_entry_ema_fast(),
            entry_ema_slow: default_entry_ema_slow(),
            atr_period: default_atr_period(),
            atr_regime_period: default_atr_regime_period(),
            efficiency_period: default_efficiency_period(),
            ema_period: default_ema_period(),
            vwap_window: default_vwap_window(),
            volatility_band_period: default_volatility_band_period(),
            volume_multiplier: default_volume_multiplier(),
        }
    }
}

impl StrategyParams {}

impl StrategyParams {
    /// Strict execution-boundary validation. Unlike `validated_for_entry`, this
    /// never repairs or clamps data: persisted/API state must already be a
    /// member of the typed search space before it can reach a paper runner.
    pub fn validate_for_execution(&self) -> Result<(), String> {
        let floats = [
            ("stop_loss_pct", self.stop_loss_pct),
            ("take_profit_pct", self.take_profit_pct),
            ("trailing_activation_pct", self.trailing_activation_pct),
            ("trailing_stop_pct", self.trailing_stop_pct),
            ("min_rel_volume", self.min_rel_volume),
            ("volume_multiplier", self.volume_multiplier),
        ];
        for (name, value) in floats {
            if !value.is_finite() {
                return Err(format!("{name} is not finite"));
            }
        }
        let normalized = self.validated_for_entry();
        if normalized != *self {
            return Err("strategy parameters are outside the typed execution bounds".into());
        }
        Ok(())
    }

    /// Clamp persisted or generated parameters to the one supported search space.
    /// This is deliberately shared by optimizer and signal evaluation callers.
    pub fn validated_for_entry(&self) -> Self {
        let mut out = self.clone();
        out.donchian_lookback = out.donchian_lookback.clamp(
            ENTRY_DONCHIAN_LOOKBACK_BOUNDS.0,
            ENTRY_DONCHIAN_LOOKBACK_BOUNDS.1,
        );
        out.entry_ema_fast = out
            .entry_ema_fast
            .clamp(ENTRY_EMA_FAST_BOUNDS.0, ENTRY_EMA_FAST_BOUNDS.1);
        out.entry_ema_slow = out
            .entry_ema_slow
            .clamp(ENTRY_EMA_SLOW_BOUNDS.0, ENTRY_EMA_SLOW_BOUNDS.1);
        if out.entry_ema_slow <= out.entry_ema_fast {
            out.entry_ema_slow = (out.entry_ema_fast + 1).min(ENTRY_EMA_SLOW_BOUNDS.1);
        }
        out.atr_period = out
            .atr_period
            .clamp(ATR_PERIOD_BOUNDS.0, ATR_PERIOD_BOUNDS.1);
        out.atr_regime_period = out
            .atr_regime_period
            .clamp(ATR_REGIME_PERIOD_BOUNDS.0, ATR_REGIME_PERIOD_BOUNDS.1);
        out.efficiency_period = out
            .efficiency_period
            .clamp(EFFICIENCY_PERIOD_BOUNDS.0, EFFICIENCY_PERIOD_BOUNDS.1);
        out.ema_period = out
            .ema_period
            .clamp(EMA_PERIOD_BOUNDS.0, EMA_PERIOD_BOUNDS.1);
        out.vwap_window = out
            .vwap_window
            .clamp(VWAP_WINDOW_BOUNDS.0, VWAP_WINDOW_BOUNDS.1);
        out.volatility_band_period = out.volatility_band_period.clamp(
            VOLATILITY_BAND_PERIOD_BOUNDS.0,
            VOLATILITY_BAND_PERIOD_BOUNDS.1,
        );
        out.volume_multiplier = out
            .volume_multiplier
            .clamp(VOLUME_MULTIPLIER_BOUNDS.0, VOLUME_MULTIPLIER_BOUNDS.1);
        out.min_rel_volume = out
            .min_rel_volume
            .clamp(MIN_REL_VOLUME_BOUNDS.0, MIN_REL_VOLUME_BOUNDS.1);
        out
    }
}
#[cfg(test)]
mod tests {
    use super::{PendingPaperEntry, StrategyParams, StrategySignal, funding_cashflow};

    #[test]
    fn funding_cashflow_has_exchange_sign_parity() {
        assert!((funding_cashflow(10_000.0, 0.001) + 10.0).abs() < f64::EPSILON);
        assert!((funding_cashflow(10_000.0, -0.001) - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn execution_validation_rejects_nonfinite_and_out_of_bounds_persisted_params() {
        let nonfinite = StrategyParams {
            take_profit_pct: f64::NAN,
            ..StrategyParams::default()
        };
        assert!(nonfinite.validate_for_execution().is_err());

        let out_of_bounds = StrategyParams {
            entry_ema_fast: 1,
            ..StrategyParams::default()
        };
        assert!(out_of_bounds.validate_for_execution().is_err());
    }

    #[test]
    fn default_typed_params_are_execution_valid() {
        assert!(StrategyParams::default().validate_for_execution().is_ok());
    }

    #[test]
    fn pending_long_entry_round_trips_with_next_bucket_identity() {
        let signal = StrategySignal {
            bar_time: 1_700_000_160,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            buy_signal: true,
            close_signal: false,
            long_signal: true,
            short_signal: false,
            reverse_signal: false,
            exit_signal: false,
            entry_strategy: "OriginalBreakout".to_string(),
            exit_mode: "ATR14_STATE_MACHINE".to_string(),
        };
        let pending = PendingPaperEntry {
            symbol: "BTCUSDT".to_string(),
            signal_bar_time: signal.bar_time,
            execution_bucket: signal.bar_time + 2100,
            params: StrategyParams::default(),
            signal,
        };
        let restored: PendingPaperEntry =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(restored, pending);
        assert!(restored.execution_bucket > restored.signal_bar_time);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradingSystemConfig {
    #[serde(default = "default_active_symbol")]
    pub active_symbol: String,
    #[serde(default)]
    pub active_symbols: Vec<String>,
    #[serde(default)]
    pub market: String,
    #[serde(default)]
    pub minute_intervals: Vec<usize>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_allocation")]
    pub portfolio_allocation: f64,
    #[serde(default = "default_workers")]
    pub research_workers: usize,
    #[serde(default = "default_max_cpu")]
    pub max_cpu_percent: f64,
}

impl Default for TradingSystemConfig {
    fn default() -> Self {
        Self {
            active_symbol: "BTCUSDT".to_string(),
            active_symbols: vec!["BTCUSDT".into()],
            market: "BYBIT_LINEAR".to_string(),
            minute_intervals: STRATEGY_INTERVALS.to_vec(),
            mode: "PAPER".to_string(),
            portfolio_allocation: tr_data::EXECUTION_ALLOCATION,
            research_workers: crate::governor::preferred_research_workers(),
            max_cpu_percent: 78.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolPaperConfig {
    pub symbol: String,
    #[serde(default = "default_interval")]
    pub interval: usize,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub params: StrategyParams,
    /// Exact staged JEPA winner used by the paper executor.  This is kept
    /// alongside the legacy projection for backward-compatible state files;
    /// new paper entries must prefer this field when present.
    #[serde(default)]
    pub alternative_params: Option<crate::alternative_grid::AlternativeGridParams>,
    #[serde(default)]
    pub campaign_replay_origin_ts: Option<i64>,
    #[serde(default)]
    pub campaign_replay_activation_ts: Option<i64>,
    /// Deterministic staged-JEPA evidence identity. Legacy configs without
    /// this value are diagnostic-only and cannot activate paper trading.
    #[serde(default)]
    pub staged_evidence_hash: Option<String>,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Active paper position for a single symbol.
/// Hard rule: At most one position can exist per symbol at any time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaperPosition {
    pub symbol: String,
    pub qty: f64,
    #[serde(default = "default_initial_qty")]
    pub initial_qty: f64,
    pub entry_price: f64,
    #[serde(default)]
    pub entry_fee: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
    #[serde(default)]
    pub trailing_stop_price: Option<f64>,
    pub entry_time: String,
    #[serde(default)]
    pub strategy_snapshot: Option<TradeStrategySnapshot>,
    /// Number of adaptive exit tranches already executed for this position.
    #[serde(default)]
    pub exit_stage: u8,
    /// Prevents repeated adaptive exits on repeated quotes for one completed candle.
    #[serde(default)]
    pub last_exit_bar_time: Option<i64>,
    /// Realized values from prior partial fills, persisted for restart/audit parity.
    #[serde(default)]
    pub realized_gross_pnl: f64,
    #[serde(default)]
    pub realized_costs: f64,
    /// Funding settlements already applied to this position. Persisted so a
    /// restart cannot charge the same Bybit event twice.
    #[serde(default)]
    pub applied_funding_ts: Vec<i64>,
    #[serde(default)]
    pub funding_pnl: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum PaperOrderKind {
    StopMarket,
    Tp1Limit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum PaperOrderStatus {
    Open,
    Filled,
    Amended,
    Cancelled,
}

/// Local paper equivalent of a Bybit reduce-only protective order. These are
/// persisted deliberately: paper mode must survive restart like the exchange
/// order state it emulates, while never submitting a live order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaperOrder {
    pub order_id: String,
    pub symbol: String,
    pub kind: PaperOrderKind,
    pub qty: f64,
    pub remaining_qty: f64,
    pub trigger_or_limit_price: f64,
    pub post_only: bool,
    pub reduce_only: bool,
    pub status: PaperOrderStatus,
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaperOrderEvent {
    pub event_id: String,
    pub order_id: String,
    pub event: String,
    pub ts: i64,
    pub qty: f64,
    pub price: f64,
}

/// A completed-candle entry signal waiting for the first quote in the next
/// aggregate bucket. Persisting the complete signal makes restart behavior
/// deterministic and prevents a historical signal from being re-derived at a
/// later price.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingPaperEntry {
    pub symbol: String,
    pub signal_bar_time: i64,
    pub execution_bucket: i64,
    pub params: StrategyParams,
    pub signal: StrategySignal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StrategySignal {
    pub bar_time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    #[serde(default)]
    pub buy_signal: bool,
    pub close_signal: bool,
    pub long_signal: bool,
    #[serde(default)]
    pub short_signal: bool,
    #[serde(default)]
    pub reverse_signal: bool,
    pub exit_signal: bool,
    pub entry_strategy: String,
    pub exit_mode: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    pub entry_time: String,
    pub exit_time: String,
    pub entry_price: f64,
    pub exit_price: f64,
    pub qty: f64,
    pub gross_pnl: f64,
    pub costs: f64,
    pub net_pnl: f64,
    pub return_pct: f64,
    pub reason: String,
    #[serde(default)]
    pub strategy_snapshot: Option<TradeStrategySnapshot>,
}

/// Immutable strategy configuration and causal exit inputs used for one trade.
/// This is stored with the trade so chart markers and paper results remain auditable
/// after the active strategy is later changed by optimization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeStrategySnapshot {
    pub symbol: String,
    pub interval: usize,
    pub params: StrategyParams,
    /// Optimized TP ceiling captured at entry. Adaptive management can move
    /// the active target with market evidence, but cannot ratchet its own
    /// previous target into a permanently lower ceiling.
    #[serde(default)]
    pub target_cap_pct: f64,
    /// Optimized SL ceiling captured at entry for the same reason as TP.
    #[serde(default)]
    pub stop_cap_pct: f64,
    /// Completed candle that produced the signal.  This is persisted rather
    /// than reconstructed from the fill time so paper/replay reconciliation
    /// compares the actual causal event.
    #[serde(default)]
    pub signal_time: Option<i64>,
}

/// Historical evidence threshold. Campaign count is soft evidence, not a hard
/// promotion blocker: a market may produce only one or two valid trades.
pub const MIN_BACKTEST_TRADES: usize = 3;
/// Shared hard ceiling for candidate drawdown. The strict inequality is used
/// by every promotion and ranking path, so a result at 5% is rejected.
pub const MAX_FULL_WINDOW_DRAWDOWN_PCT: f64 = 4.99;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BacktestResult {
    pub symbol: String,
    pub interval: usize,
    pub params: StrategyParams,
    pub trades: Vec<Trade>,
    pub total_return_pct: f64,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub max_drawdown: f64,
    pub total_trades: usize,
    pub sharpe: f64,
    pub ending_equity: f64,
    #[serde(default)]
    pub funding_pnl: f64,
    /// Number of causal strategy signals observed in the scored window before
    /// position, sizing, and fill filters. This is opportunity telemetry only.
    #[serde(default)]
    pub opportunity_count: usize,
}

impl BacktestResult {
    /// Gross trading PnL, execution costs, and funding carry. Telemetry only;
    /// this deliberately does not alter candidate eligibility or promotion.
    pub fn pnl_decomposition(&self) -> crate::derivatives::PnlDecomposition {
        crate::derivatives::PnlDecomposition::from_result(self)
    }
}

impl BacktestResult {
    /// Forced liquidation is a hard replay failure. A result that contains a
    /// liquidation must never be promoted, even if later trades recover its
    /// net return or reported drawdown.
    pub fn contains_liquidation(&self) -> bool {
        self.trades
            .iter()
            .any(|trade| trade.reason == "LIQUIDATION")
    }

    /// Number of distinct entry campaigns. Partial exits are fills belonging
    /// to the same campaign and must not be reported as separate trades.
    pub fn entry_campaign_count(&self) -> usize {
        // Older persisted summaries may not contain the trade ledger. Preserve
        // their recorded count for compatibility; new backtests always carry
        // the ledger and therefore use distinct entry campaigns below.
        if self.trades.is_empty() {
            return self.total_trades;
        }
        let mut campaigns: Vec<(&str, u64)> = Vec::new();
        for trade in self
            .trades
            .iter()
            // A tail liquidation is valuation/accounting, not a completed
            // strategy campaign.  Keeping it in the ledger is useful for
            // P&L parity, but it must not satisfy the evidence threshold.
            .filter(|trade| trade.reason != "END_OF_DATA")
        {
            let key = (trade.entry_time.as_str(), trade.entry_price.to_bits());
            if !campaigns.contains(&key) {
                campaigns.push(key);
            }
        }
        campaigns.len()
    }

    /// Number of persisted execution fills.
    pub fn exit_fill_count(&self) -> usize {
        self.trades.len()
    }

    /// Campaign-level performance. All fills sharing an entry timestamp and
    /// entry price belong to one position campaign, even when the exit is
    /// split into multiple fills.
    pub fn campaign_metrics(&self) -> (usize, f64, f64) {
        let mut campaigns: Vec<(String, u64, f64)> = Vec::new();
        for trade in self
            .trades
            .iter()
            // See `entry_campaign_count`: synthetic end-of-data closes are
            // retained for accounting but excluded from validation evidence.
            .filter(|trade| trade.reason != "END_OF_DATA")
        {
            let key = (trade.entry_time.clone(), trade.entry_price.to_bits());
            if let Some(campaign) = campaigns
                .iter_mut()
                .find(|(time, price, _)| *time == key.0 && *price == key.1)
            {
                campaign.2 += trade.net_pnl;
            } else {
                campaigns.push((key.0, key.1, trade.net_pnl));
            }
        }
        let count = campaigns.len();
        let wins = campaigns.iter().filter(|(_, _, pnl)| *pnl > 0.0).count();
        let gross_profit: f64 = campaigns
            .iter()
            .filter(|(_, _, pnl)| *pnl > 0.0)
            .map(|(_, _, pnl)| *pnl)
            .sum();
        let gross_loss: f64 = campaigns
            .iter()
            .filter(|(_, _, pnl)| *pnl < 0.0)
            .map(|(_, _, pnl)| pnl.abs())
            .sum();
        let win_rate = if count > 0 {
            wins as f64 * 100.0 / count as f64
        } else {
            0.0
        };
        let profit_factor = if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else if gross_profit > 0.0 {
            99.9
        } else {
            0.0
        };
        (count, win_rate, profit_factor)
    }
}

#[cfg(test)]
mod backtest_result_tests {
    use super::*;

    #[test]
    fn partial_fills_are_one_campaign_for_metrics() {
        let mut result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: vec![],
            total_return_pct: 0.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 0.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        for (qty, pnl) in [(0.5, 2.0), (0.5, -0.5)] {
            result.trades.push(Trade {
                entry_time: "100".into(),
                exit_time: "200".into(),
                entry_price: 100.0,
                exit_price: 101.0,
                qty,
                gross_pnl: pnl,
                costs: 0.0,
                net_pnl: pnl,
                return_pct: pnl,
                reason: "TP".into(),
                strategy_snapshot: None,
            });
        }
        let (campaigns, win_rate, pf) = result.campaign_metrics();
        assert_eq!(campaigns, 1);
        assert_eq!(win_rate, 100.0);
        assert!(pf > 1.0);
        assert_eq!(result.exit_fill_count(), 2);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromotionGate {
    pub allowed: bool,
    pub reason: String,
    pub beats_baseline: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyMarker {
    pub ts: i64,
    pub price: f64,
    pub is_buy: bool,
    pub label: String,
    pub pnl_pct: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SignalAlertType {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalAlert {
    pub id: String,
    pub timestamp: i64,
    pub time_str: String,
    pub symbol: String,
    pub alert_type: SignalAlertType,
    pub entry_price: f64,
    pub exit_price: Option<f64>,
    pub qty: f64,
    pub pnl_aud: Option<f64>,
    pub return_pct: Option<f64>,
    pub reason: String,
}

/// Audit-only record for a paper execution decision that was blocked or
/// abstained. It never represents a fill and is bounded by the bot runtime.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutionAuditEvent {
    pub timestamp: i64,
    pub symbol: String,
    pub side: String,
    pub action: String,
    pub category: String,
    pub strategy: Option<String>,
    pub regime: Option<String>,
    pub reason: String,
}

/// Bybit BTCUSDT 24x7 isolated-margin paper portfolio constants ($100.00 USD starting balance).
pub const DEFAULT_MEMBER_DIRECT_BALANCE: f64 = 100.0;
pub const DEFAULT_SUPER_BALANCE: f64 = 100.0;
pub const DEFAULT_CORE_SUPER_BALANCE: f64 = 0.0;
pub const DEFAULT_TESTING_BALANCE: f64 = 100.0;

/// Returns configured interval and persisted BTCUSDT backtest statistics.
/// (interval_min, return_pct, win_rate, profit_factor, total_trades, cumulative_pnl_usd)
pub fn symbol_promoted_stats(_ticker: &str) -> (usize, f64, f64, f64, usize, f64) {
    let root = tr_data::runtime_dir();
    if let Some(stats) = crate::storage::load_promoted_stats(&root, tr_data::BYBIT_SYMBOL) {
        return (
            stats.interval,
            stats.return_pct,
            stats.win_rate,
            stats.profit_factor,
            stats.total_trades,
            stats.cum_pnl_usd,
        );
    }
    (35, 0.0, 0.0, 0.0, 0, 0.0)
}
