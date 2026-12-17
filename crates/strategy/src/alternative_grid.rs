//! Bounded alternative grid construction, activation, sizing, and exit families.
//!
//! This module is deliberately separate from `ema_grid_optimizer`.  It is a
//! research harness for comparing grid geometry, not a promotion decision.
//! Signals are formed from completed 35-minute candles and are executed at the
//! following candle's open.  Every grid and exit choice is therefore causal
//! and includes the same fee/slippage model used by the paper order engine.

use crate::exits::{
    PaperOrderEngine, exit_fill_accounting, long_stop_fill_price, long_trigger_fill_price,
};
use crate::model::{BacktestResult, StrategyParams, Trade};
use serde::{Deserialize, Serialize, de::Deserializer};
use tr_core::Bar;

pub const ALT_GRID_LEVEL_BOUNDS: (usize, usize) = (1, 12);
pub const ALT_GRID_PERCENT_SPACING_BOUNDS: (f64, f64) = (0.0005, 0.10);
pub const ALT_GRID_ATR_PERIOD_BOUNDS: (usize, usize) = (4, 64);
pub const ALT_GRID_ATR_MULTIPLIER_BOUNDS: (f64, f64) = (0.25, 5.0);
pub const ALT_GRID_VOL_LOOKBACK_BOUNDS: (usize, usize) = (8, 96);
pub const ALT_GRID_VOL_FACTOR_BOUNDS: (f64, f64) = (0.25, 4.0);
pub const ALT_GRID_ENTRY_LOOKBACK_BOUNDS: (usize, usize) = (4, 96);
pub const ALT_GRID_CONFIRMATION_BOUNDS: (usize, usize) = (1, 8);
pub const ALT_GRID_HOLD_BARS_BOUNDS: (usize, usize) = (1, 2_880);
/// Production and promotable candidates are strictly multi-entry stacks
/// (`3..=6` distinct strategies spanning at least 2 regime scenarios) to
/// ensure coverage across BTC 35-minute market regimes.
// Sparse markets may legitimately produce a single useful entry family. The
// hard gates are profitability, finite metrics, parity, liquidation, and DD.
pub const ALT_GRID_ENTRY_STACK_BOUNDS: (usize, usize) = (1, 6);
pub const ALT_GRID_ENTRY_ATR_PERIOD_BOUNDS: (usize, usize) = (4, 64);
/// Mandatory safety-exit EMA search space. These are candidate-owned fields,
/// independent of whichever entry families happen to be selected.
pub const ALT_GRID_SAFETY_EMA_FAST_BOUNDS: (usize, usize) = (2, 7);
pub const ALT_GRID_SAFETY_EMA_SLOW_BOUNDS: (usize, usize) = (8, 14);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum AlternativeEntry {
    /// Legacy persisted entry only. New JEPA populations must not generate or
    /// promote EMA-cross entries; EMA cross-down is reserved for exits.
    EmaCross {
        fast_period: usize,
        slow_period: usize,
    },
    /// Long-term or shorter-range breakout, depending on the sampled lookback.
    Breakout { lookback: usize, buffer_pct: f64 },
    /// Trend continuation based on slope, explicitly not an EMA cross-up.
    EmaSlope {
        ema_period: usize,
        slope_bars: usize,
        min_slope_pct: f64,
    },
    /// Causal bullish range expansion. This catches internal-range V-shaped
    /// recoveries without requiring a new multi-bar high or a moving-average
    /// cross. The signal is evaluated only after the candle is complete.
    VolatilityExpansion {
        atr_period: usize,
        min_range_atr: f64,
        min_close_change_pct: f64,
    },
    /// Causal normalized EMA-spread expression:
    /// `(ema(fast_period) - ema(slow_period)) / atr(atr_period) > threshold`.
    CustomExpression {
        fast_period: usize,
        slow_period: usize,
        atr_period: usize,
        threshold: f64,
    },
    /// Causal RSI pullback/reclaim entry.
    RsiPullback { period: usize, oversold: f64 },
    /// Causal Bollinger lower-band reclaim entry.
    BollingerReclaim { period: usize, std_mult: f64 },
    /// Causal Keltner lower-band reclaim entry.
    KeltnerReclaim { period: usize, atr_mult: f64 },
    /// Causal Supertrend bullish flip entry.
    SupertrendFlip { atr_period: usize, multiplier: f64 },
    /// Causal ADX + DI trend continuation entry.
    AdxTrend { period: usize, min_adx: f64 },
    /// Causal MACD bullish signal-line cross entry.
    MacdCross {
        fast: usize,
        slow: usize,
        signal: usize,
    },
    /// Causal session-VWAP reclaim with volume confirmation.
    VwapReclaim { min_volume_mult: f64 },
    /// Causal OBV breakout over prior `lookback` bars.
    ObvBreakout { lookback: usize },
    /// Causal swing-failure-pattern sweep below prior `lookback` low with reclaim and volume.
    SfpSweep { lookback: usize, min_vol_mult: f64 },
    /// Causal Choppiness Index compression + prior `lookback` high breakout.
    ChoppinessBreakout {
        period: usize,
        max_chop: f64,
        lookback: usize,
    },
    /// Causal Ichimoku cloud breakout with Tenkan > Kijun.
    IchimokuBreakout {
        conversion: usize,
        base: usize,
        span_b: usize,
    },
    /// Causal classic pivot-point reclaim with volume confirmation.
    PivotReclaim { min_vol_mult: f64 },
    /// Causal Money Flow Index oversold reclaim.
    MfiReclaim { period: usize, oversold: f64 },
    /// Causal Stochastic RSI bullish %K/%D cross from oversold.
    StochRsiPop { period: usize, threshold: f64 },
    /// Causal CCI oversold reclaim above `-threshold`.
    CciReclaim { period: usize, threshold: f64 },
    /// Causal Kaufman Efficiency Ratio trend-efficiency breakout.
    EfficiencyBreakout { period: usize, min_efficiency: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridConstruction {
    /// Equal percentage distance from the entry price at each level.
    Percentage { spacing_pct: f64 },
    /// Equal absolute distance in ATR units at the signal candle.
    AtrSpaced { atr_period: usize, multiplier: f64 },
    /// Percentage distance expands/contracts with causal ATR percentage
    /// relative to its own prior rolling ATR baseline.
    VolatilityAdaptive {
        atr_period: usize,
        baseline_period: usize,
        base_spacing_pct: f64,
        min_factor: f64,
        max_factor: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrancheSizing {
    EqualQuantity,
    /// Each exit tranche targets the same quote-currency notional.  Quantity
    /// is calculated from that tranche's target price and is capped by the
    /// remaining position.
    EqualDollar,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridActivation {
    Always,
    /// Only permit new grids while ATR/close remains inside a causal band.
    AtrBand {
        atr_period: usize,
        min_atr_pct: f64,
        max_atr_pct: f64,
    },
    /// Only permit new grids while the recent range and ATR are compressed.
    RangeCompression {
        lookback: usize,
        max_range_pct: f64,
        max_atr_pct: f64,
        confirmations: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridExitFamily {
    /// Take equal tranches at grid targets and reduce equal tranches at stops.
    Ladder,
    /// Grid ladder plus bearish-cross full exit when profitable; a losing
    /// bearish cross consumes the first stop tranche.
    CrossDownFull { min_profit_pct: f64 },
    /// Grid ladder plus a causal ATR trailing stop based on the prior bar.
    AtrTrailing { atr_period: usize, multiplier: f64 },
    /// Grid ladder plus a time-based full exit once the trade is profitable.
    TimedProfit {
        max_hold_bars: usize,
        min_profit_pct: f64,
    },
    /// A causal ratchet that never loosens. The stop activates after the
    /// configured profit threshold, then advances only when the new stop is
    /// at least `step` beyond the prior stop. Percentage mode interprets
    /// `step` and `offset` as fractions of entry price; ATR mode interprets
    /// them as ATR multiples using the prior completed candle's ATR.
    Ratchet {
        activation_pct: f64,
        step: f64,
        offset: f64,
        atr_period: usize,
        mode: RatchetMode,
        cross_down_override: CrossDownOverride,
    },
    /// Causal breakeven/profit-lock stop armed once peak close reaches `arm_atr_multiple * ATR`.
    SmartBreakeven {
        atr_period: usize,
        arm_atr_multiple: f64,
        lock_atr_multiple: f64,
    },
    /// Causal Supertrend bearish flip exit.
    SupertrendTrail { atr_period: usize, multiplier: f64 },
    /// Causal Donchian lower-channel breakdown exit.
    DonchianLowTrail { lookback: usize },
    /// Causal RSI overbought roll-over exit.
    RsiOverboughtExit { period: usize, threshold: f64 },
    /// Causal Bollinger upper-band rejection exit.
    BollingerUpperExit { period: usize, std_mult: f64 },
    /// Causal stagnation exit when hold duration exceeds `max_hold_bars` without `min_atr_progress`.
    StagnationExit {
        max_hold_bars: usize,
        min_atr_progress: f64,
        atr_period: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RatchetMode {
    Percentage,
    Atr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrossDownOverride {
    None,
    FullTakeProfit,
    FirstStopTranche,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridParams {
    /// Fraction of available cash allocated to entry margin. Legacy strategies inherit the caller's allocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation: Option<f64>,
    /// Optimized fast EMA used by the mandatory fixed second exit.
    #[serde(default = "default_safety_ema_fast")]
    pub safety_ema_fast: usize,
    /// Optimized slow EMA used by the mandatory fixed second exit.
    #[serde(default = "default_safety_ema_slow")]
    pub safety_ema_slow: usize,
    /// Exactly one long-entry family for production and promotable candidates.
    /// Legacy serialized stacks remain readable, but cannot be promoted or
    /// executed as a multi-entry strategy.
    #[serde(
        rename = "entries",
        alias = "entry",
        deserialize_with = "deserialize_entry_stack"
    )]
    pub entries: Vec<AlternativeEntry>,
    pub construction: GridConstruction,
    pub levels: usize,
    pub sizing: TrancheSizing,
    pub activation: GridActivation,
    #[serde(
        default = "default_exit_stack",
        deserialize_with = "deserialize_exit_stack"
    )]
    pub exits: Vec<GridExitFamily>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EntryStackWire {
    Stack(Vec<AlternativeEntry>),
    Legacy(AlternativeEntry),
}

fn deserialize_entry_stack<'de, D>(deserializer: D) -> Result<Vec<AlternativeEntry>, D::Error>
where
    D: Deserializer<'de>,
{
    match EntryStackWire::deserialize(deserializer)? {
        EntryStackWire::Stack(entries) => Ok(entries),
        EntryStackWire::Legacy(entry) => Ok(vec![entry]),
    }
}

fn default_exit_stack() -> Vec<GridExitFamily> {
    fixed_ema_exit_stack()
}

fn default_safety_ema_fast() -> usize {
    ALT_GRID_SAFETY_EMA_FAST_BOUNDS.0
}

fn default_safety_ema_slow() -> usize {
    ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.0
}

/// The second logical exit is deliberately not tunable: it is the EMA
/// fast/slow cross-down using the candidate-owned optimized safety EMA periods.
/// The exit family remains fixed; only these candidate parameters are searched.
pub fn fixed_ema_exit() -> GridExitFamily {
    GridExitFamily::CrossDownFull {
        min_profit_pct: 0.0,
    }
}

/// Canonicalize the bounded exit contract. Up to four selected exit families
/// are retained in deterministic order, followed by the mandatory fixed EMA
/// cross-down safety exit, for a maximum of five exits.
pub fn canonical_exit_stack(exits: &[GridExitFamily]) -> Vec<GridExitFamily> {
    let fixed = fixed_ema_exit();
    if !exits.is_empty()
        && exits
            .iter()
            .all(|exit| matches!(exit, GridExitFamily::CrossDownFull { .. }))
    {
        return vec![fixed];
    }
    let mut selected = Vec::new();
    for exit in exits.iter().copied() {
        if matches!(exit, GridExitFamily::CrossDownFull { .. }) || selected.contains(&exit) {
            continue;
        }
        selected.push(exit);
        if selected.len() == 4 {
            break;
        }
    }
    if selected.is_empty() {
        selected.push(GridExitFamily::Ladder);
    }
    selected.push(fixed);
    selected
}

fn fixed_ema_exit_stack() -> Vec<GridExitFamily> {
    vec![fixed_ema_exit()]
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExitStackWire {
    Stack(Vec<GridExitFamily>),
    Legacy(GridExitFamily),
}

fn deserialize_exit_stack<'de, D>(deserializer: D) -> Result<Vec<GridExitFamily>, D::Error>
where
    D: Deserializer<'de>,
{
    match ExitStackWire::deserialize(deserializer)? {
        ExitStackWire::Stack(stack) => Ok(canonical_exit_stack(&stack)),
        ExitStackWire::Legacy(exit) => Ok(canonical_exit_stack(&[exit])),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlternativeGridCandidateEvaluation {
    pub params: AlternativeGridParams,
    pub result: BacktestResult,
}

/// Returns a deterministic, bounded research set covering each alternative
/// family. It is small enough for a five-day sweep while varying entry,
/// geometry, activation, sizing, and exit independently.
pub fn bounded_alternative_grid_candidates() -> Vec<AlternativeGridParams> {
    let entries = [
        AlternativeEntry::Breakout {
            lookback: 24,
            buffer_pct: 0.001,
        },
        AlternativeEntry::EmaSlope {
            ema_period: 21,
            slope_bars: 4,
            min_slope_pct: 0.001,
        },
        AlternativeEntry::VolatilityExpansion {
            atr_period: 14,
            min_range_atr: 1.5,
            min_close_change_pct: 0.001,
        },
        AlternativeEntry::EmaSlope {
            ema_period: 34,
            slope_bars: 8,
            min_slope_pct: 0.0005,
        },
    ];
    let constructions = [
        GridConstruction::Percentage { spacing_pct: 0.005 },
        GridConstruction::Percentage { spacing_pct: 0.01 },
        GridConstruction::AtrSpaced {
            atr_period: 14,
            multiplier: 1.0,
        },
        GridConstruction::VolatilityAdaptive {
            atr_period: 14,
            baseline_period: 48,
            base_spacing_pct: 0.0075,
            min_factor: 0.75,
            max_factor: 1.5,
        },
    ];
    let activations = [
        GridActivation::Always,
        GridActivation::RangeCompression {
            lookback: 48,
            max_range_pct: 0.08,
            max_atr_pct: 0.02,
            confirmations: 2,
        },
    ];
    let exits = [
        GridExitFamily::Ladder,
        GridExitFamily::CrossDownFull {
            min_profit_pct: 0.0,
        },
        GridExitFamily::AtrTrailing {
            atr_period: 14,
            multiplier: 1.5,
        },
        GridExitFamily::TimedProfit {
            max_hold_bars: 180,
            min_profit_pct: 0.0,
        },
    ];
    let safety_emas = [(2, 8), (3, 10), (5, 12), (7, 14)];
    let entry_stacks = [
        vec![entries[0], entries[1], entries[2]],
        vec![entries[0], entries[3], entries[2]],
        vec![entries[0], entries[1], entries[3]],
        vec![entries[1], entries[2], entries[3]],
    ];
    let mut candidates = Vec::with_capacity(
        entry_stacks.len()
            * constructions.len()
            * 2
            * 2
            * activations.len()
            * exits.len()
            * safety_emas.len(),
    );
    for entry_stack in &entry_stacks {
        for construction in constructions {
            for levels in [2, 3] {
                for sizing in [TrancheSizing::EqualQuantity, TrancheSizing::EqualDollar] {
                    for activation in activations {
                        for exits in exits {
                            for (safety_ema_fast, safety_ema_slow) in safety_emas {
                                let params = AlternativeGridParams {
                                    allocation: None,
                                    safety_ema_fast,
                                    safety_ema_slow,
                                    entries: entry_stack.clone(),
                                    construction,
                                    levels,
                                    sizing,
                                    activation,
                                    exits: canonical_exit_stack(&[exits]),
                                };
                                debug_assert!(params.validate_for_promotion().is_ok());
                                candidates.push(params);
                            }
                        }
                    }
                }
            }
        }
    }
    candidates
}

/// Replays every supplied candidate independently. No candidate is selected
/// or promoted here; callers must rank results on the canonical full window
/// and apply the shared campaign, return, profit-factor, drawdown-cap, and
/// parity rules. Over-cap results are retained only for audit telemetry.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_alternative_grid_candidates(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    candidates: &[AlternativeGridParams],
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<Vec<AlternativeGridCandidateEvaluation>, String> {
    let mut evaluations = Vec::with_capacity(candidates.len());
    for params in candidates {
        let result = run_alternative_grid_backtest(
            symbol,
            interval,
            candles,
            params.clone(),
            capital,
            allocation,
            slippage_bps,
            commission,
        )?;
        evaluations.push(AlternativeGridCandidateEvaluation {
            params: params.clone(),
            result,
        });
    }
    Ok(evaluations)
}

impl Default for AlternativeGridParams {
    fn default() -> Self {
        Self {
            allocation: None,
            safety_ema_fast: 5,
            safety_ema_slow: 12,
            entries: vec![
                AlternativeEntry::Breakout {
                    lookback: 24,
                    buffer_pct: 0.001,
                },
                AlternativeEntry::EmaSlope {
                    ema_period: 21,
                    slope_bars: 4,
                    min_slope_pct: 0.001,
                },
                AlternativeEntry::VolatilityExpansion {
                    atr_period: 14,
                    min_range_atr: 1.5,
                    min_close_change_pct: 0.001,
                },
            ],
            construction: GridConstruction::Percentage { spacing_pct: 0.006 },
            levels: 4,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: default_exit_stack(),
        }
    }
}

impl AlternativeGridParams {
    /// Validate a persisted/replayable configuration. This intentionally keeps
    /// legacy one-entry records readable; promotion uses
    /// [`Self::validate_for_promotion`] instead.
    pub fn validate(&self) -> Result<Self, String> {
        if !(ALT_GRID_LEVEL_BOUNDS.0..=ALT_GRID_LEVEL_BOUNDS.1).contains(&self.levels) {
            return Err(format!("levels outside {:?}", ALT_GRID_LEVEL_BOUNDS));
        }
        if self
            .allocation
            .is_some_and(|fraction| !(0.0..=1.0).contains(&fraction))
        {
            return Err("candidate allocation must be finite and in [0,1]".into());
        }
        if !(ALT_GRID_SAFETY_EMA_FAST_BOUNDS.0..=ALT_GRID_SAFETY_EMA_FAST_BOUNDS.1)
            .contains(&self.safety_ema_fast)
            || !(ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.0..=ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.1)
                .contains(&self.safety_ema_slow)
        {
            return Err("safety EMA periods are outside the declared search bounds".into());
        }
        if self.safety_ema_fast >= self.safety_ema_slow {
            return Err("safety EMA fast period must be less than slow period".into());
        }
        if self.entries.is_empty() {
            return Err("entry stack must not be empty".into());
        }
        for entry in &self.entries {
            validate_entry(*entry)?;
        }
        validate_construction(self.construction)?;
        validate_activation(self.activation)?;
        if self.exits.is_empty() {
            return Err("exit stack must not be empty".into());
        }
        let mut distinct_exits = std::collections::HashSet::new();
        for exit in &self.exits {
            if !distinct_exits.insert(serde_json::to_string(exit).expect("exit is serializable")) {
                return Err("exit stack must contain distinct families".into());
            }
        }
        if self.exits != canonical_exit_stack(&self.exits) {
            return Err("exit stack must be [selected_exit, fixed EMA cross-down] with no duplicate EMA exit".into());
        }
        for exit in &self.exits {
            validate_exit(*exit)?;
        }
        Ok(self.clone())
    }

    /// Validate a newly generated or active/promotable candidate. A
    /// promotable candidate may be sparse (`1..=6` distinct entries) when the
    /// market only provides one useful entry family. EMA/SMA-cross
    /// entries are legacy-readable only; EMA cross-down remains exit-only.
    pub fn validate_for_promotion(&self) -> Result<Self, String> {
        self.validate()?;
        let (minimum, maximum) = ALT_GRID_ENTRY_STACK_BOUNDS;
        if !(minimum..=maximum).contains(&self.entries.len()) {
            return Err(format!(
                "promotable entry stack must contain {minimum}..={maximum} distinct strategies (found {})",
                self.entries.len()
            ));
        }
        let mut distinct = std::collections::HashSet::new();
        let mut scenarios = std::collections::HashSet::new();
        for entry in &self.entries {
            if matches!(entry, AlternativeEntry::EmaCross { .. }) {
                return Err("EMA/SMA-cross entries are legacy-readable only; new promotable candidates must use non-cross entries".into());
            }
            let key = serde_json::to_string(entry)
                .map_err(|error| format!("entry identity serialization failed: {error}"))?;
            if !distinct.insert(key) {
                return Err("promotable entry stack must contain distinct strategies".into());
            }
            let scenario = match entry {
                AlternativeEntry::Breakout { .. } => "breakout",
                AlternativeEntry::EmaSlope { .. } => "ema_slope",
                AlternativeEntry::VolatilityExpansion { .. } => "volatility_expansion",
                AlternativeEntry::CustomExpression { .. } => "custom_expression",
                AlternativeEntry::RsiPullback { .. } => "rsi_pullback",
                AlternativeEntry::BollingerReclaim { .. } => "bollinger_reclaim",
                AlternativeEntry::KeltnerReclaim { .. } => "keltner_reclaim",
                AlternativeEntry::SupertrendFlip { .. } => "supertrend_flip",
                AlternativeEntry::AdxTrend { .. } => "adx_trend",
                AlternativeEntry::MacdCross { .. } => "macd_cross",
                AlternativeEntry::VwapReclaim { .. } => "vwap_reclaim",
                AlternativeEntry::ObvBreakout { .. } => "obv_breakout",
                AlternativeEntry::SfpSweep { .. } => "sfp_sweep",
                AlternativeEntry::ChoppinessBreakout { .. } => "choppiness_breakout",
                AlternativeEntry::IchimokuBreakout { .. } => "ichimoku_breakout",
                AlternativeEntry::PivotReclaim { .. } => "pivot_reclaim",
                AlternativeEntry::MfiReclaim { .. } => "mfi_reclaim",
                AlternativeEntry::StochRsiPop { .. } => "stoch_rsi_pop",
                AlternativeEntry::CciReclaim { .. } => "cci_reclaim",
                AlternativeEntry::EfficiencyBreakout { .. } => "efficiency_breakout",
                AlternativeEntry::EmaCross { .. } => "legacy_cross",
            };
            scenarios.insert(scenario);
        }
        if self.entries.len() > 1 && scenarios.len() < 2 {
            return Err(
                "promotable multi-entry stack must cover at least 2 distinct regime scenarios"
                    .into(),
            );
        }
        Ok(self.clone())
    }

    fn minimum_history(&self) -> usize {
        let entry = self
            .entries
            .iter()
            .map(|entry| match *entry {
                AlternativeEntry::EmaCross { slow_period, .. } => slow_period + 2,
                AlternativeEntry::Breakout { lookback, .. } => lookback + 1,
                AlternativeEntry::EmaSlope {
                    ema_period,
                    slope_bars,
                    ..
                } => ema_period + slope_bars + 1,
                AlternativeEntry::VolatilityExpansion { atr_period, .. } => atr_period + 1,
                AlternativeEntry::CustomExpression {
                    fast_period,
                    slow_period,
                    atr_period,
                    ..
                } => fast_period.max(slow_period).max(atr_period) + 2,
                AlternativeEntry::RsiPullback { period, .. } => period + 2,
                AlternativeEntry::BollingerReclaim { period, .. }
                | AlternativeEntry::KeltnerReclaim { period, .. } => period + 1,
                AlternativeEntry::SupertrendFlip { atr_period, .. } => atr_period + 2,
                AlternativeEntry::AdxTrend { period, .. } => period * 2 + 1,
                AlternativeEntry::MacdCross { slow, signal, .. } => slow + signal + 2,
                AlternativeEntry::VwapReclaim { .. } => 21,
                AlternativeEntry::ObvBreakout { lookback } => lookback + 1,
                AlternativeEntry::SfpSweep { lookback, .. } => lookback.max(20) + 1,
                AlternativeEntry::ChoppinessBreakout {
                    period, lookback, ..
                } => period.max(lookback) + 1,
                AlternativeEntry::IchimokuBreakout { base, span_b, .. } => span_b + base + 1,
                AlternativeEntry::PivotReclaim { .. } => 21,
                AlternativeEntry::MfiReclaim { period, .. }
                | AlternativeEntry::CciReclaim { period, .. }
                | AlternativeEntry::EfficiencyBreakout { period, .. } => period + 2,
                AlternativeEntry::StochRsiPop { period, .. } => period * 2 + 4,
            })
            .max()
            .unwrap_or(0);
        let construction = match self.construction {
            GridConstruction::Percentage { .. } => 0,
            GridConstruction::AtrSpaced { atr_period, .. } => atr_period + 1,
            GridConstruction::VolatilityAdaptive {
                atr_period,
                baseline_period,
                ..
            } => atr_period + baseline_period + 1,
        };
        let activation = match self.activation {
            GridActivation::Always => 0,
            GridActivation::AtrBand { atr_period, .. } => atr_period + 1,
            GridActivation::RangeCompression {
                lookback,
                confirmations,
                ..
            } => lookback + confirmations,
        };
        let exit = self
            .exits
            .iter()
            .map(|exit| match *exit {
                GridExitFamily::AtrTrailing { atr_period, .. }
                | GridExitFamily::SmartBreakeven { atr_period, .. }
                | GridExitFamily::StagnationExit { atr_period, .. }
                | GridExitFamily::Ratchet {
                    atr_period,
                    mode: RatchetMode::Atr,
                    ..
                } => atr_period + 1,
                GridExitFamily::SupertrendTrail { atr_period, .. }
                | GridExitFamily::RsiOverboughtExit {
                    period: atr_period, ..
                } => atr_period + 2,
                GridExitFamily::DonchianLowTrail { lookback }
                | GridExitFamily::BollingerUpperExit {
                    period: lookback, ..
                } => lookback + 1,
                _ => 0,
            })
            .max()
            .unwrap_or(0);
        entry.max(construction).max(activation).max(exit) + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpacingSnapshot {
    absolute: f64,
}

#[derive(Debug, Clone)]
struct OpenPosition {
    entry_ts: i64,
    strategy_snapshot: crate::model::TradeStrategySnapshot,
    entry_price: f64,
    initial_qty: f64,
    qty: f64,
    entry_fee: f64,
    tp_levels: Vec<f64>,
    sl_levels: Vec<f64>,
    next_tp: usize,
    next_sl: usize,
    peak_close: f64,
    hold_bars: usize,
    ratchet_stop: Option<f64>,
}

/// A causal fill/state transition emitted by the alternative-grid replay.
///
/// The event stream is produced by the same replay loop as
/// [`run_alternative_grid_backtest_range`]. `position_qty` is the quantity
/// remaining immediately after the event, making the stream suitable for
/// paper-account reconstruction and restart snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridEvent {
    pub timestamp: i64,
    pub kind: AlternativeGridEventKind,
    pub price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub slippage: f64,
    pub position_qty: f64,
    pub position_entry_price: Option<f64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlternativeGridEventKind {
    Entry,
    PartialExit,
    FullExit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlternativeGridReplay {
    pub result: BacktestResult,
    pub events: Vec<AlternativeGridEvent>,
    pub open_position: Option<AlternativeGridOpenPosition>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridOpenPosition {
    pub entry_timestamp: i64,
    pub entry_price: f64,
    pub initial_quantity: f64,
    pub remaining_quantity: f64,
    pub entry_fee: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PendingAction {
    Entry {
        spacing: SpacingSnapshot,
        signal_time: i64,
    },
    Partial {
        start: usize,
        count: usize,
        stop: bool,
    },
    Full {
        reason: &'static str,
    },
}

/// Causally replays one alternative grid configuration on completed 35-minute
/// candles.  Activation gates new entries; an already-open grid is left under
/// its original geometry and protective exits rather than being rewritten from
/// future information.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_backtest(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<BacktestResult, String> {
    run_alternative_grid_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        1,
        candles.len(),
    )
}

/// Replays a candidate while retaining the complete candle history for
/// indicator warm-up but scoring/executing only in `score_start..score_end`.
/// This is the range primitive used by staged research: earlier candles can
/// warm indicators, but cannot create trades, and candles after `score_end`
/// are never inspected by the execution loop.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_backtest_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<BacktestResult, String> {
    Ok(run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
        true,
        None,
    )?
    .result)
}

/// Offline-safe replay variant. Funding events are supplied by the caller's
/// immutable market-data snapshot; this function never consults runtime DBs.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_backtest_range_with_funding(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
    funding_events: &[tr_data::FundingEvent],
) -> Result<BacktestResult, String> {
    Ok(run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
        true,
        Some(funding_events),
    )?
    .result)
}

/// Runs the exact same causal replay as `run_alternative_grid_backtest_range`
/// and exposes every account-relevant transition. No second signal or fill
/// implementation exists: the ordinary backtest is a projection of this
/// replay's result.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_event_stream_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<AlternativeGridReplay, String> {
    run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
        true,
        None,
    )
}

/// Incremental event replay. Unlike a final report, an open position remains
/// open at the end of the supplied candle slice.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_event_stream_range_incremental(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<AlternativeGridReplay, String> {
    run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_alternative_grid_replay_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
    finalize_open_position: bool,
    funding_override: Option<&[tr_data::FundingEvent]>,
) -> Result<AlternativeGridReplay, String> {
    let params = params.validate()?;
    if interval != 35 {
        return Err("alternative grids require completed 35-minute candles".into());
    }
    if score_start < 1 || score_start >= score_end || score_end > candles.len() {
        return Err("invalid causal score range".into());
    }
    if candles.len() < params.minimum_history() {
        return Err("insufficient completed 35-minute history for alternative grid".into());
    }
    if !capital.is_finite()
        || capital <= 0.0
        || !allocation.is_finite()
        || !(0.0..=1.0).contains(&allocation)
    {
        return Err("capital and allocation must be finite and allocation must be in [0,1]".into());
    }
    if !slippage_bps.is_finite()
        || slippage_bps < 0.0
        || !commission.is_finite()
        || commission < 0.0
    {
        return Err("slippage_bps and commission must be finite and non-negative".into());
    }
    let allocation = params.allocation.unwrap_or(allocation);
    if candles.windows(2).any(|pair| pair[1].ts <= pair[0].ts) {
        return Err("candles must be strictly chronological".into());
    }
    // The staged campaign and paper consumer must see the same completed
    // 35-minute timeline.  A missing bar would otherwise silently change EMA,
    // ATR, cross, hold-bar, and ratchet state while still passing the weaker
    // chronological check.
    let interval_seconds = interval as i64 * 60;
    if candles
        .windows(2)
        .any(|pair| pair[1].ts - pair[0].ts != interval_seconds)
    {
        return Err("candles contain a missing or non-35-minute bar".into());
    }
    if candles.iter().any(|bar| {
        !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || bar.open <= 0.0
            || bar.high <= 0.0
            || bar.low <= 0.0
            || bar.close <= 0.0
            || bar.high < bar.low
            || bar.high < bar.open
            || bar.high < bar.close
            || bar.low > bar.open
            || bar.low > bar.close
            || !bar.volume.is_finite()
            || bar.volume < 0.0
    }) {
        return Err("candles contain invalid OHLCV values".into());
    }

    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    type EmaSeriesPair = (Option<Vec<f64>>, Option<Vec<f64>>);
    let ema_series_by_entry: Vec<EmaSeriesPair> = params
        .entries
        .iter()
        .map(|entry| {
            let fast = entry_fast_period(*entry).map(|period| ema_series(&closes, period));
            let slow = entry_slow_period(*entry).map(|period| ema_series(&closes, period));
            (fast, slow)
        })
        .collect();
    // VolatilityExpansion used to rebuild its entire ATR history from inside
    // the per-candle signal loop.  That made an incremental paper update
    // repeatedly do quadratic work (and multiplied that cost by the ATR
    // period).  Keep the exact same causal series, but compute it once per
    // entry before replay starts.
    let atr_series_by_entry: Vec<Option<Vec<f64>>> = params
        .entries
        .iter()
        .map(|entry| match *entry {
            AlternativeEntry::VolatilityExpansion { atr_period, .. }
            | AlternativeEntry::CustomExpression { atr_period, .. } => {
                Some(atr_series(candles, atr_period))
            }
            _ => None,
        })
        .collect();
    let ema_fast = Some(ema_series(&closes, params.safety_ema_fast));
    let ema_slow = Some(ema_series(&closes, params.safety_ema_slow));
    let construction_atrs = match params.construction {
        GridConstruction::AtrSpaced { atr_period, .. }
        | GridConstruction::VolatilityAdaptive { atr_period, .. } => {
            Some(atrs_for(candles, atr_period))
        }
        GridConstruction::Percentage { .. } => None,
    };
    let baseline_atrs = match params.construction {
        GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            ..
        } => Some(rolling_mean_atr_pct(
            candles,
            &atrs_for(candles, atr_period),
            baseline_period,
        )),
        _ => None,
    };
    let activation_atrs = activation_atr_series(candles, params.activation);
    let trailing_atrs = params.exits.iter().find_map(|exit| match *exit {
        GridExitFamily::AtrTrailing { atr_period, .. }
        | GridExitFamily::SmartBreakeven { atr_period, .. }
        | GridExitFamily::StagnationExit { atr_period, .. }
        | GridExitFamily::Ratchet {
            mode: RatchetMode::Atr,
            atr_period,
            ..
        } => Some(atrs_for(candles, atr_period)),
        _ => None,
    });
    let supertrend_trail = params.exits.iter().find_map(|exit| match *exit {
        GridExitFamily::SupertrendTrail {
            atr_period,
            multiplier,
        } => {
            let ohlcv = tr_core::indicators::Ohlcv::new(candles);
            Some(tr_core::indicators::supertrend(
                &ohlcv, atr_period, multiplier,
            ))
        }
        _ => None,
    });
    let rsi_overbought_series = params.exits.iter().find_map(|exit| match *exit {
        GridExitFamily::RsiOverboughtExit { period, .. } => {
            let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
            Some(tr_core::indicators::rsi(&closes, period))
        }
        _ => None,
    });
    let bollinger_upper_series = params.exits.iter().find_map(|exit| match *exit {
        GridExitFamily::BollingerUpperExit { period, std_mult } => {
            let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
            Some(tr_core::indicators::bollinger(&closes, period, std_mult))
        }
        _ => None,
    });
    let slip = slippage_bps / 10_000.0;
    let fee_rate = commission;
    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
    let mut cash = capital;
    let mut position: Option<OpenPosition> = None;
    let mut pending = None;
    let mut engine = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let mut events = Vec::new();
    let mut peak_equity = capital;
    let mut max_drawdown = 0.0;
    let first_ts = candles.get(score_start).map(|bar| bar.ts).unwrap_or(0);
    let last_ts = candles
        .get(score_end.saturating_sub(1))
        .map(|bar| bar.ts)
        .unwrap_or(first_ts);
    let mut funding_events = funding_override.map_or_else(
        || {
            tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
                .ok()
                .and_then(|cache| cache.load_funding_events(first_ts, last_ts).ok())
                .unwrap_or_default()
        },
        |events| {
            events
                .iter()
                .copied()
                .filter(|event| event.ts >= first_ts && event.ts <= last_ts)
                .collect()
        },
    );
    // Funding is an accounting input, so malformed overrides must fail closed
    // rather than silently creating NaN equity or charging the same settlement
    // more than once. The cache loader already applies these checks; mirror
    // them here for offline/integration callers.
    if funding_events
        .iter()
        .any(|event| !event.rate.is_finite() || event.rate.abs() >= 0.1)
    {
        return Err("funding events contain an invalid rate".into());
    }
    funding_events.sort_unstable_by_key(|event| event.ts);
    if funding_events
        .windows(2)
        .any(|pair| pair[0].ts == pair[1].ts)
    {
        return Err("funding events contain duplicate timestamps".into());
    }
    let mut funding_index = 0usize;
    let mut funding_pnl = 0.0;
    let mut opportunity_count = 0usize;

    for i in 0..score_end {
        while funding_index < funding_events.len()
            && funding_events[funding_index].ts <= candles[i].ts
        {
            if let Some(open) = position.as_ref() {
                let cashflow = crate::model::funding_cashflow(
                    candles[i].open * open.qty,
                    funding_events[funding_index].rate,
                );
                cash += cashflow;
                funding_pnl += cashflow;
            }
            funding_index += 1;
        }
        if let Some(action) = pending.take() {
            execute_pending(
                action,
                candles[i].open,
                candles[i].ts,
                symbol,
                params.clone(),
                allocation,
                slip,
                fee_rate,
                leverage,
                &mut cash,
                &mut position,
                &mut engine,
                &mut trades,
                &mut events,
            );
        }
        if let Some(open) = position.as_mut() {
            open.hold_bars += 1;
            let bybit_liq_price = crate::isolated_margin::liquidation_price(
                crate::isolated_margin::IsolatedPosition {
                    side: crate::isolated_margin::PositionSide::Long,
                    quantity: open.qty,
                    entry_price: open.entry_price,
                    mark_price: candles[i].low.max(1e-9),
                    leverage,
                    extra_margin: 0.0,
                    risk_tier: crate::isolated_margin::RiskTier {
                        risk_limit: 2_000_000.0,
                        maintenance_margin_rate: 0.005,
                        maintenance_margin_deduction: 0.0,
                    },
                },
                tr_data::TAKER_FEE_RATE,
            )
            .ok();
            if bybit_liq_price.is_some_and(|liq| candles[i].low <= liq) {
                let liq = bybit_liq_price.expect("checked liquidation price");
                execute_pending(
                    PendingAction::Full {
                        reason: "LIQUIDATION",
                    },
                    liq,
                    candles[i].ts,
                    symbol,
                    params.clone(),
                    allocation,
                    slip,
                    // Forced liquidation is charged at Bybit's taker close
                    // fee, regardless of the replay's ordinary-fill fee
                    // override.  Using `fee_rate` here could make a zero-fee
                    // replay understate the liquidation loss.
                    tr_data::TAKER_FEE_RATE,
                    leverage,
                    &mut cash,
                    &mut position,
                    &mut engine,
                    &mut trades,
                    &mut events,
                );
                // The liquidation candle is still part of the equity curve.
                // Do not `continue` before recording the realized post-
                // liquidation equity, or DD can be understated when the
                // position is liquidated on the final scored candle.
                mark_drawdown(&mut peak_equity, &mut max_drawdown, cash);
                continue;
            }
            let prior_peak = open.peak_close;
            open.peak_close = open.peak_close.max(candles[i].close);
            let stop_hits = open.sl_levels[open.next_sl..]
                .iter()
                .take_while(|level| candles[i].low <= **level)
                .count();
            let tp_hits = open.tp_levels[open.next_tp..]
                .iter()
                .take_while(|level| candles[i].high >= **level)
                .count();
            let cross_down =
                ema_fast
                    .as_ref()
                    .zip(ema_slow.as_ref())
                    .is_some_and(|(fast, slow)| {
                        i > 0 && fast[i] < slow[i] && fast[i - 1] >= slow[i - 1]
                    });
            let profit_pct = candles[i].close / open.entry_price - 1.0;
            // Thresholds belong to the family owning the trigger. Ladder has
            // no threshold and must not disable another configured exit.
            let cross_down_profitable = params.exits.iter().any(|exit| {
                matches!(exit, GridExitFamily::CrossDownFull { min_profit_pct } if profit_pct >= *min_profit_pct)
            });
            let timed_profitable = params.exits.iter().any(|exit| {
                matches!(exit, GridExitFamily::TimedProfit { min_profit_pct, .. } if profit_pct >= *min_profit_pct)
            });
            let trail_hit = params
                .exits
                .iter()
                .filter_map(|exit| match *exit {
                    GridExitFamily::AtrTrailing { multiplier, .. } if i > 0 => Some(multiplier),
                    _ => None,
                })
                .any(|multiplier| {
                    let prior_atr = trailing_atrs
                        .as_ref()
                        .and_then(|values| values.get(i - 1))
                        .copied()
                        .unwrap_or(0.0);
                    prior_atr > 0.0
                        && prior_peak > open.entry_price
                        && candles[i].close <= prior_peak - multiplier * prior_atr
                });
            let timed_hit = params.exits.iter().any(|exit| matches!(*exit, GridExitFamily::TimedProfit { max_hold_bars, .. } if open.hold_bars >= max_hold_bars));
            let ratchet_hit = params
                .exits
                .iter()
                .any(|exit| update_ratchet_stop(open, *exit, i, candles, trailing_atrs.as_deref()));
            let smart_breakeven_hit = params.exits.iter().any(|exit| match *exit {
                GridExitFamily::SmartBreakeven {
                    arm_atr_multiple,
                    lock_atr_multiple,
                    ..
                } if i > 0 => {
                    let prior_atr = trailing_atrs
                        .as_ref()
                        .and_then(|values| values.get(i - 1))
                        .copied()
                        .unwrap_or(0.0);
                    if prior_atr <= 0.0
                        || open.peak_close < open.entry_price + arm_atr_multiple * prior_atr
                    {
                        return false;
                    }
                    let breakeven_stop = (open.entry_price
                        * (1.0 + 2.0 * fee_rate + 2.0 * slip + 0.0002))
                        .max(open.entry_price + lock_atr_multiple * prior_atr);
                    candles[i].low <= breakeven_stop || candles[i].close <= breakeven_stop
                }
                _ => false,
            });
            let supertrend_trail_hit = params.exits.iter().any(|exit| {
                matches!(*exit, GridExitFamily::SupertrendTrail { .. })
                    && i > 0
                    && supertrend_trail
                        .as_ref()
                        .is_some_and(|st| st.up[i - 1] && !st.up[i])
            });
            let donchian_low_hit = params.exits.iter().any(|exit| match *exit {
                GridExitFamily::DonchianLowTrail { lookback } if i >= lookback => {
                    let min_low = candles[i - lookback..i]
                        .iter()
                        .map(|bar| bar.low)
                        .fold(f64::INFINITY, f64::min);
                    min_low.is_finite() && candles[i].close < min_low
                }
                _ => false,
            });
            let rsi_overbought_hit = params.exits.iter().any(|exit| match *exit {
                GridExitFamily::RsiOverboughtExit { threshold, .. } if i > 0 => {
                    rsi_overbought_series.as_ref().is_some_and(|r| {
                        r[i - 1].is_finite()
                            && r[i].is_finite()
                            && r[i - 1] >= threshold
                            && r[i] < r[i - 1]
                    })
                }
                _ => false,
            });
            let bollinger_upper_hit = params.exits.iter().any(|exit| {
                matches!(*exit, GridExitFamily::BollingerUpperExit { .. })
                    && i > 0
                    && bollinger_upper_series.as_ref().is_some_and(|bb| {
                        bb.upper[i - 1].is_finite()
                            && bb.upper[i].is_finite()
                            && candles[i - 1].close >= bb.upper[i - 1]
                            && candles[i].close < bb.upper[i]
                    })
            });
            let stagnation_hit = params.exits.iter().any(|exit| match *exit {
                GridExitFamily::StagnationExit {
                    max_hold_bars,
                    min_atr_progress,
                    ..
                } if i > 0 && open.hold_bars >= max_hold_bars => {
                    let prior_atr = trailing_atrs
                        .as_ref()
                        .and_then(|values| values.get(i - 1))
                        .copied()
                        .unwrap_or(0.0);
                    prior_atr > 0.0
                        && open.peak_close < open.entry_price + min_atr_progress * prior_atr
                }
                _ => false,
            });

            // STOP_LOSS forbidden: rely on strategy exits and Safety EMA cross-down.
            if false && pending.is_none() && stop_hits > 0 {
                let start = open.next_sl;
                open.next_sl += stop_hits;
                pending = Some(if open.next_sl >= params.levels {
                    PendingAction::Full {
                        reason: "STOP_LOSS",
                    }
                } else {
                    PendingAction::Partial {
                        start,
                        count: stop_hits,
                        stop: true,
                    }
                });
            } else if pending.is_none() && trail_hit {
                pending = Some(PendingAction::Full {
                    reason: "TRAILING_STOP",
                });
            } else if pending.is_none() && ratchet_hit {
                pending = Some(PendingAction::Full {
                    reason: "RATCHET_STOP",
                });
            } else if pending.is_none() && smart_breakeven_hit {
                pending = Some(PendingAction::Full {
                    reason: "SMART_BREAKEVEN",
                });
            } else if pending.is_none() && supertrend_trail_hit {
                pending = Some(PendingAction::Full {
                    reason: "SUPERTREND_TRAIL",
                });
            } else if pending.is_none() && donchian_low_hit {
                pending = Some(PendingAction::Full {
                    reason: "DONCHIAN_LOW_TRAIL",
                });
            } else if pending.is_none() && rsi_overbought_hit {
                pending = Some(PendingAction::Full {
                    reason: "RSI_OVERBOUGHT_EXIT",
                });
            } else if pending.is_none() && bollinger_upper_hit {
                pending = Some(PendingAction::Full {
                    reason: "BOLLINGER_UPPER_EXIT",
                });
            } else if pending.is_none() && stagnation_hit {
                pending = Some(PendingAction::Full {
                    reason: "STAGNATION_EXIT",
                });
            } else if pending.is_none()
                && cross_down
                && params
                    .exits
                    .iter()
                    .any(|exit| matches!(exit, GridExitFamily::CrossDownFull { .. }))
            {
                if cross_down_profitable {
                    pending = Some(PendingAction::Full {
                        reason: "TAKE_PROFIT",
                    });
                } else {
                    pending = Some(PendingAction::Full {
                        reason: "STOP_LOSS",
                    });
                }
            } else if pending.is_none()
                && cross_down
                && let Some(cross_down_override) =
                    params.exits.iter().find_map(|exit| match *exit {
                        GridExitFamily::Ratchet {
                            cross_down_override,
                            ..
                        } => Some(cross_down_override),
                        _ => None,
                    })
            {
                match cross_down_override {
                    CrossDownOverride::FullTakeProfit if profit_pct >= 0.0 => {
                        pending = Some(PendingAction::Full {
                            reason: "TAKE_PROFIT",
                        });
                    }
                    CrossDownOverride::FirstStopTranche if open.next_sl == 0 => {
                        open.next_sl = 1;
                        pending = Some(if open.next_sl >= params.levels {
                            PendingAction::Full {
                                reason: "STOP_LOSS",
                            }
                        } else {
                            PendingAction::Partial {
                                start: 0,
                                count: 1,
                                stop: true,
                            }
                        });
                    }
                    _ => {}
                }
            } else if pending.is_none() && timed_hit && timed_profitable {
                pending = Some(PendingAction::Full {
                    reason: "TIME_PROFIT",
                });
            } else if pending.is_none() && tp_hits > 0 {
                let start = open.next_tp;
                open.next_tp += tp_hits;
                pending = Some(if open.next_tp >= params.levels {
                    PendingAction::Full {
                        reason: "TAKE_PROFIT",
                    }
                } else {
                    PendingAction::Partial {
                        start,
                        count: tp_hits,
                        stop: false,
                    }
                });
            }
        } else if pending.is_none()
            && i >= score_start
            && i + 1 < score_end
            && {
                let opportunity = params
                    .entries
                    .iter()
                    .zip(ema_series_by_entry.iter().zip(atr_series_by_entry.iter()))
                    .any(|(entry, ((fast, slow), atrs))| {
                        entry_signal(
                            *entry,
                            i,
                            candles,
                            fast.as_deref(),
                            slow.as_deref(),
                            atrs.as_deref(),
                        )
                    });
                if opportunity
                    && activation_active(params.activation, i, candles, activation_atrs.as_deref())
                {
                    opportunity_count = opportunity_count.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            && let Some(spacing) = spacing_at_signal(
                params.construction,
                i,
                candles,
                construction_atrs.as_deref(),
                baseline_atrs.as_deref(),
            )
        {
            pending = Some(PendingAction::Entry {
                spacing,
                signal_time: candles[i].ts,
            });
        }
        mark_drawdown(
            &mut peak_equity,
            &mut max_drawdown,
            equity(cash, position.as_ref(), candles[i].close, leverage),
        );
    }

    if finalize_open_position && let Some(mut open) = position.take() {
        let last = candles[score_end - 1];
        let price = last.close * (1.0 - slip);
        engine.end_of_data(open.qty, price, last.ts);
        let qty = open.qty;
        record_exit(
            &mut open,
            qty,
            price,
            last.ts,
            "END_OF_DATA",
            fee_rate,
            leverage,
            &mut cash,
            &mut trades,
            &mut events,
            slip,
        );
        // Include final execution fees/slippage in the reported equity curve.
        mark_drawdown(&mut peak_equity, &mut max_drawdown, cash);
    }
    // End-of-data is a real liquidation fill, so the persisted final state is
    // flat and cannot ask a restarted paper adapter to replay an already
    // realized position.
    let open_position = position.as_ref().map(|open| AlternativeGridOpenPosition {
        entry_timestamp: open.entry_ts,
        entry_price: open.entry_price,
        initial_quantity: open.initial_qty,
        remaining_quantity: open.qty,
        entry_fee: open.entry_fee,
    });
    let ending_equity = cash;
    let wins = trades.iter().filter(|trade| trade.net_pnl > 0.0).count();
    let gross_profit: f64 = trades
        .iter()
        .filter(|trade| trade.net_pnl > 0.0)
        .map(|trade| trade.net_pnl)
        .sum();
    let gross_loss: f64 = trades
        .iter()
        .filter(|trade| trade.net_pnl < 0.0)
        .map(|trade| -trade.net_pnl)
        .sum();
    let total_trades = trades.len();
    let strategy_params = StrategyParams {
        entry_ema_fast: params.safety_ema_fast,
        entry_ema_slow: params.safety_ema_slow,
        ..Default::default()
    };
    let result = BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: strategy_params,
        trades,
        total_return_pct: (ending_equity / capital - 1.0) * 100.0,
        win_rate: if total_trades == 0 {
            0.0
        } else {
            wins as f64 / total_trades as f64 * 100.0
        },
        profit_factor: if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else if gross_profit > 0.0 {
            99.9
        } else {
            0.0
        },
        max_drawdown,
        total_trades,
        sharpe: 0.0,
        ending_equity,
        funding_pnl,
        opportunity_count,
    };
    Ok(AlternativeGridReplay {
        result,
        events,
        open_position,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_pending(
    action: PendingAction,
    open_price: f64,
    ts: i64,
    symbol: &str,
    params: AlternativeGridParams,
    allocation: f64,
    slip: f64,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    position: &mut Option<OpenPosition>,
    engine: &mut PaperOrderEngine,
    trades: &mut Vec<Trade>,
    events: &mut Vec<AlternativeGridEvent>,
) {
    match action {
        PendingAction::Entry {
            spacing,
            signal_time,
        } => {
            if position.is_some() {
                return;
            }
            let fill = open_price * (1.0 + slip);
            let unit_margin = fill / leverage + fill * fee_rate;
            let qty = (cash.max(0.0) * allocation / unit_margin / tr_data::EXECUTION_QTY_STEP)
                .floor()
                * tr_data::EXECUTION_QTY_STEP;
            if qty <= 0.0 {
                return;
            }
            let entry_fee = fill * qty * fee_rate;
            *cash -= fill * qty / leverage + entry_fee;
            let tp_levels: Vec<f64> = (1..=params.levels)
                .map(|level| fill + spacing.absolute * level as f64)
                .collect();
            let sl_levels: Vec<f64> = (1..=params.levels)
                .map(|level| fill - spacing.absolute * level as f64)
                .collect();
            engine.place_long_grid(symbol, qty, sl_levels[0], tp_levels[0], ts);
            *position = Some(OpenPosition {
                entry_ts: ts,
                strategy_snapshot: crate::model::TradeStrategySnapshot {
                    symbol: symbol.to_string(),
                    interval: 35,
                    params: crate::model::StrategyParams {
                        entry_ema_fast: params.safety_ema_fast,
                        entry_ema_slow: params.safety_ema_slow,
                        ..Default::default()
                    },
                    target_cap_pct: 0.0,
                    stop_cap_pct: 0.0,
                    signal_time: Some(signal_time),
                },
                entry_price: fill,
                initial_qty: qty,
                qty,
                entry_fee,
                tp_levels,
                sl_levels,
                next_tp: 0,
                next_sl: 0,
                peak_close: fill,
                hold_bars: 0,
                ratchet_stop: None,
            });
            events.push(AlternativeGridEvent {
                timestamp: ts,
                kind: AlternativeGridEventKind::Entry,
                price: fill,
                quantity: qty,
                fee: entry_fee,
                slippage: fill - open_price,
                position_qty: qty,
                position_entry_price: Some(fill),
                reason: None,
            });
        }
        PendingAction::Partial { start, count, stop } => {
            if let Some(open) = position.as_mut() {
                let mut qty = (start..start + count)
                    .map(|index| tranche_qty(params.sizing, open, index, stop))
                    .sum::<f64>()
                    .min(open.qty);
                if open.qty - qty < tr_data::EXECUTION_QTY_STEP {
                    qty = open.qty;
                }
                if qty > 0.0 {
                    let trigger_price = if stop {
                        open.sl_levels[start + count - 1]
                    } else {
                        open.tp_levels[start + count - 1]
                    };
                    let exit_price = if stop {
                        long_stop_fill_price(trigger_price, open_price, slip * 10_000.0)
                    } else {
                        long_trigger_fill_price(trigger_price.max(open_price), slip * 10_000.0)
                    };
                    engine.fill_grid_partial(qty, exit_price, ts);
                    record_exit(
                        open,
                        qty,
                        exit_price,
                        ts,
                        if stop { "STOP_LOSS" } else { "TAKE_PROFIT" },
                        fee_rate,
                        leverage,
                        cash,
                        trades,
                        events,
                        slip,
                    );
                }
            }
            if position
                .as_ref()
                .is_some_and(|open| open.qty <= 0.0 || open.qty < tr_data::EXECUTION_QTY_STEP)
            {
                *position = None;
            }
        }
        PendingAction::Full { reason } => {
            if let Some(mut open) = position.take() {
                let exit_price = if reason == "STOP_LOSS" {
                    let trigger = open.sl_levels[open.next_sl.saturating_sub(1)];
                    long_stop_fill_price(trigger, open_price, slip * 10_000.0)
                } else {
                    long_trigger_fill_price(open_price, slip * 10_000.0)
                };
                if reason == "STOP_LOSS" || reason == "TRAILING_STOP" || reason == "LIQUIDATION" {
                    // Liquidation is a forced reduce-only close.  Do not
                    // report it as a filled take-profit order in the paper
                    // order state, which leaves stale TP state behind and
                    // makes restart/event reconstruction incorrect.
                    engine.fill_stop(open.qty, exit_price, ts);
                } else {
                    engine.fill_tp1_signed(
                        crate::model::TradeDirection::Long,
                        open.qty,
                        exit_price,
                        open.entry_price,
                        ts,
                    );
                }
                let qty = open.qty;
                record_exit(
                    &mut open, qty, exit_price, ts, reason, fee_rate, leverage, cash, trades,
                    events, slip,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_exit(
    open: &mut OpenPosition,
    qty: f64,
    exit_price: f64,
    ts: i64,
    reason: &str,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    trades: &mut Vec<Trade>,
    events: &mut Vec<AlternativeGridEvent>,
    slip: f64,
) {
    let exit_fee = exit_price * qty * fee_rate;
    let gross = (exit_price - open.entry_price) * qty;
    let (_, costs, net, released, _) = exit_fill_accounting(
        open.entry_price,
        exit_price,
        qty,
        open.initial_qty,
        open.entry_fee,
        exit_fee,
        leverage,
    );
    *cash += released + gross - exit_fee;
    trades.push(Trade {
        entry_time: open.entry_ts.to_string(),
        exit_time: ts.to_string(),
        entry_price: open.entry_price,
        exit_price,
        qty,
        gross_pnl: gross,
        costs,
        net_pnl: net,
        return_pct: if released > 0.0 {
            net / released * 100.0
        } else {
            0.0
        },
        reason: reason.to_string(),
        strategy_snapshot: Some(open.strategy_snapshot.clone()),
    });
    open.qty = (open.qty - qty).max(0.0);
    events.push(AlternativeGridEvent {
        timestamp: ts,
        kind: if open.qty == 0.0 {
            AlternativeGridEventKind::FullExit
        } else {
            AlternativeGridEventKind::PartialExit
        },
        price: exit_price,
        quantity: qty,
        fee: exit_fee,
        // Telemetry is reported in quote currency, matching the actual
        // adverse slippage cost charged by the fill model.
        slippage: (exit_price * slip * qty).abs(),
        position_qty: open.qty,
        position_entry_price: (open.qty > 0.0).then_some(open.entry_price),
        reason: Some(reason.to_string()),
    });
}

fn tranche_qty(sizing: TrancheSizing, open: &OpenPosition, index: usize, stop: bool) -> f64 {
    let raw = match sizing {
        TrancheSizing::EqualQuantity => open.initial_qty / open.tp_levels.len() as f64,
        TrancheSizing::EqualDollar => {
            let target = if stop {
                open.sl_levels[index]
            } else {
                open.tp_levels[index]
            };
            (open.entry_price * open.initial_qty / open.tp_levels.len() as f64 / target).max(0.0)
        }
    };
    let step = tr_data::EXECUTION_QTY_STEP;
    if index + 1 >= open.tp_levels.len() {
        // The final tranche owns the quantized remainder, avoiding exchange
        // rejection from accumulated floating-point/rounding residue.
        (open.qty / step).floor() * step
    } else {
        (raw / step).floor() * step
    }
}

fn validate_entry(entry: AlternativeEntry) -> Result<(), String> {
    match entry {
        AlternativeEntry::EmaCross {
            fast_period,
            slow_period,
        } => {
            if !(2..=64).contains(&fast_period)
                || !(3..=256).contains(&slow_period)
                || slow_period <= fast_period
            {
                return Err("EMA entry periods are outside bounded ranges".into());
            }
        }
        AlternativeEntry::Breakout {
            lookback,
            buffer_pct,
        } => {
            if !(ALT_GRID_ENTRY_LOOKBACK_BOUNDS.0..=ALT_GRID_ENTRY_LOOKBACK_BOUNDS.1)
                .contains(&lookback)
                || !buffer_pct.is_finite()
                || !(0.0..=0.05).contains(&buffer_pct)
            {
                return Err("breakout entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::EmaSlope {
            ema_period,
            slope_bars,
            min_slope_pct,
        } => {
            if !(3..=256).contains(&ema_period)
                || !(ALT_GRID_ENTRY_LOOKBACK_BOUNDS.0..=ALT_GRID_ENTRY_LOOKBACK_BOUNDS.1)
                    .contains(&slope_bars)
                || !min_slope_pct.is_finite()
                || !(0.0..=0.05).contains(&min_slope_pct)
            {
                return Err("EMA slope entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::VolatilityExpansion {
            atr_period,
            min_range_atr,
            min_close_change_pct,
        } => {
            if !(ALT_GRID_ENTRY_ATR_PERIOD_BOUNDS.0..=ALT_GRID_ENTRY_ATR_PERIOD_BOUNDS.1)
                .contains(&atr_period)
                || !min_range_atr.is_finite()
                || !(1.0..=8.0).contains(&min_range_atr)
                || !min_close_change_pct.is_finite()
                || !(0.0..=0.05).contains(&min_close_change_pct)
            {
                return Err(
                    "volatility-expansion entry parameters are outside bounded ranges".into(),
                );
            }
        }
        AlternativeEntry::CustomExpression {
            fast_period,
            slow_period,
            atr_period,
            threshold,
        } => {
            if fast_period < 2
                || slow_period <= fast_period
                || atr_period < 2
                || !threshold.is_finite()
                || threshold <= 0.0
            {
                return Err("custom-expression entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::RsiPullback { period, oversold } => {
            if !(2..=64).contains(&period)
                || !oversold.is_finite()
                || !(5.0..=50.0).contains(&oversold)
            {
                return Err("RSI pullback entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::BollingerReclaim { period, std_mult } => {
            if !(5..=128).contains(&period)
                || !std_mult.is_finite()
                || !(0.5..=4.0).contains(&std_mult)
            {
                return Err("Bollinger reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::KeltnerReclaim { period, atr_mult } => {
            if !(5..=128).contains(&period)
                || !atr_mult.is_finite()
                || !(0.5..=4.0).contains(&atr_mult)
            {
                return Err("Keltner reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::SupertrendFlip {
            atr_period,
            multiplier,
        } => {
            if !(2..=64).contains(&atr_period)
                || !multiplier.is_finite()
                || !(0.5..=6.0).contains(&multiplier)
            {
                return Err("Supertrend flip entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::AdxTrend { period, min_adx } => {
            if !(5..=64).contains(&period)
                || !min_adx.is_finite()
                || !(5.0..=60.0).contains(&min_adx)
            {
                return Err("ADX trend entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::MacdCross { fast, slow, signal } => {
            if !(2..=64).contains(&fast)
                || !(3..=128).contains(&slow)
                || !(2..=64).contains(&signal)
                || slow <= fast
            {
                return Err("MACD cross entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::VwapReclaim { min_volume_mult } => {
            if !min_volume_mult.is_finite() || !(0.5..=5.0).contains(&min_volume_mult) {
                return Err("VWAP reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::ObvBreakout { lookback } => {
            if !(ALT_GRID_ENTRY_LOOKBACK_BOUNDS.0..=ALT_GRID_ENTRY_LOOKBACK_BOUNDS.1)
                .contains(&lookback)
            {
                return Err("OBV breakout entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::SfpSweep {
            lookback,
            min_vol_mult,
        } => {
            if lookback < 2 || !min_vol_mult.is_finite() || min_vol_mult < 0.0 {
                return Err("SFP sweep entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::ChoppinessBreakout {
            period,
            max_chop,
            lookback,
        } => {
            if period < 2
                || !max_chop.is_finite()
                || !(0.0..=100.0).contains(&max_chop)
                || lookback < 2
            {
                return Err(
                    "choppiness breakout entry parameters are outside bounded ranges".into(),
                );
            }
        }
        AlternativeEntry::IchimokuBreakout {
            conversion,
            base,
            span_b,
        } => {
            if conversion < 2 || base <= conversion || span_b <= base {
                return Err("Ichimoku breakout entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::PivotReclaim { min_vol_mult } => {
            if !min_vol_mult.is_finite() || min_vol_mult < 0.0 {
                return Err("pivot reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::MfiReclaim { period, oversold } => {
            if period < 2 || !oversold.is_finite() || !(5.0..=50.0).contains(&oversold) {
                return Err("MFI reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::StochRsiPop { period, threshold } => {
            if period < 2 || !threshold.is_finite() || !(0.0..=50.0).contains(&threshold) {
                return Err("StochRSI pop entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::CciReclaim { period, threshold } => {
            if period < 2 || !threshold.is_finite() || threshold <= 0.0 {
                return Err("CCI reclaim entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::EfficiencyBreakout {
            period,
            min_efficiency,
        } => {
            if period < 2 || !min_efficiency.is_finite() || !(0.0..=1.0).contains(&min_efficiency) {
                return Err(
                    "efficiency breakout entry parameters are outside bounded ranges".into(),
                );
            }
        }
    }
    Ok(())
}

fn validate_construction(construction: GridConstruction) -> Result<(), String> {
    match construction {
        GridConstruction::Percentage { spacing_pct } => validate_range(
            "percentage spacing",
            spacing_pct,
            ALT_GRID_PERCENT_SPACING_BOUNDS,
        ),
        GridConstruction::AtrSpaced {
            atr_period,
            multiplier,
        } => {
            validate_usize("ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_range("ATR multiplier", multiplier, ALT_GRID_ATR_MULTIPLIER_BOUNDS)
        }
        GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct,
            min_factor,
            max_factor,
        } => {
            validate_usize("ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_usize(
                "baseline period",
                baseline_period,
                ALT_GRID_VOL_LOOKBACK_BOUNDS,
            )?;
            validate_range(
                "base spacing",
                base_spacing_pct,
                ALT_GRID_PERCENT_SPACING_BOUNDS,
            )?;
            validate_range(
                "minimum volatility factor",
                min_factor,
                ALT_GRID_VOL_FACTOR_BOUNDS,
            )?;
            validate_range(
                "maximum volatility factor",
                max_factor,
                ALT_GRID_VOL_FACTOR_BOUNDS,
            )?;
            if min_factor > max_factor {
                return Err("minimum volatility factor cannot exceed maximum".into());
            }
            Ok(())
        }
    }
}

fn validate_activation(activation: GridActivation) -> Result<(), String> {
    match activation {
        GridActivation::Always => Ok(()),
        GridActivation::AtrBand {
            atr_period,
            min_atr_pct,
            max_atr_pct,
        } => {
            validate_usize(
                "activation ATR period",
                atr_period,
                ALT_GRID_ATR_PERIOD_BOUNDS,
            )?;
            validate_range("minimum activation ATR", min_atr_pct, (0.0, 0.25))?;
            validate_range("maximum activation ATR", max_atr_pct, (0.0001, 0.50))?;
            if min_atr_pct > max_atr_pct {
                return Err("minimum activation ATR cannot exceed maximum".into());
            }
            Ok(())
        }
        GridActivation::RangeCompression {
            lookback,
            max_range_pct,
            max_atr_pct,
            confirmations,
        } => {
            validate_usize(
                "activation lookback",
                lookback,
                ALT_GRID_VOL_LOOKBACK_BOUNDS,
            )?;
            validate_usize(
                "activation confirmations",
                confirmations,
                ALT_GRID_CONFIRMATION_BOUNDS,
            )?;
            validate_range("maximum activation range", max_range_pct, (0.0001, 1.0))?;
            validate_range("maximum activation ATR", max_atr_pct, (0.0001, 0.50))
        }
    }
}

fn validate_exit(exit: GridExitFamily) -> Result<(), String> {
    match exit {
        GridExitFamily::Ladder => Ok(()),
        GridExitFamily::CrossDownFull { min_profit_pct } => {
            validate_range("cross-down profit", min_profit_pct, (0.0, 0.50))
        }
        GridExitFamily::AtrTrailing {
            atr_period,
            multiplier,
        } => {
            validate_usize(
                "trailing ATR period",
                atr_period,
                ALT_GRID_ATR_PERIOD_BOUNDS,
            )?;
            validate_range(
                "trailing ATR multiplier",
                multiplier,
                ALT_GRID_ATR_MULTIPLIER_BOUNDS,
            )
        }
        GridExitFamily::TimedProfit {
            max_hold_bars,
            min_profit_pct,
        } => {
            validate_usize(
                "maximum hold bars",
                max_hold_bars,
                ALT_GRID_HOLD_BARS_BOUNDS,
            )?;
            validate_range("timed profit", min_profit_pct, (0.0, 0.50))
        }
        GridExitFamily::Ratchet {
            activation_pct,
            step,
            offset,
            atr_period,
            mode,
            ..
        } => {
            validate_range("ratchet activation", activation_pct, (0.0, 0.50))?;
            validate_range("ratchet step", step, (0.0001, 0.50))?;
            validate_range("ratchet offset", offset, (0.0001, 0.50))?;
            if matches!(mode, RatchetMode::Atr) {
                validate_usize("ratchet ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            }
            Ok(())
        }
        GridExitFamily::SmartBreakeven {
            atr_period,
            arm_atr_multiple,
            lock_atr_multiple,
        } => {
            if atr_period < 2 {
                return Err(format!(
                    "smart breakeven ATR period must be at least 2 (got {atr_period})"
                ));
            }
            if !arm_atr_multiple.is_finite() || arm_atr_multiple <= 0.0 {
                return Err(format!(
                    "smart breakeven arm ATR multiple must be finite and > 0.0 (got {arm_atr_multiple})"
                ));
            }
            if !lock_atr_multiple.is_finite() || lock_atr_multiple < 0.0 {
                return Err(format!(
                    "smart breakeven lock ATR multiple must be finite and >= 0.0 (got {lock_atr_multiple})"
                ));
            }
            Ok(())
        }
        GridExitFamily::SupertrendTrail {
            atr_period,
            multiplier,
        } => {
            if atr_period < 2 || !multiplier.is_finite() || multiplier <= 0.0 {
                return Err("supertrend trail exit parameters are outside bounded ranges".into());
            }
            Ok(())
        }
        GridExitFamily::DonchianLowTrail { lookback } => {
            if lookback < 2 {
                return Err("donchian low trail lookback must be at least 2".into());
            }
            Ok(())
        }
        GridExitFamily::RsiOverboughtExit { period, threshold } => {
            if period < 2 || !threshold.is_finite() || !(50.0..=95.0).contains(&threshold) {
                return Err("RSI overbought exit parameters are outside bounded ranges".into());
            }
            Ok(())
        }
        GridExitFamily::BollingerUpperExit { period, std_mult } => {
            if period < 2 || !std_mult.is_finite() || std_mult <= 0.0 {
                return Err("bollinger upper exit parameters are outside bounded ranges".into());
            }
            Ok(())
        }
        GridExitFamily::StagnationExit {
            max_hold_bars,
            min_atr_progress,
            atr_period,
        } => {
            if max_hold_bars < 2
                || !min_atr_progress.is_finite()
                || min_atr_progress < 0.0
                || atr_period < 2
            {
                return Err("stagnation exit parameters are outside bounded ranges".into());
            }
            Ok(())
        }
    }
}

fn update_ratchet_stop(
    open: &mut OpenPosition,
    exit: GridExitFamily,
    index: usize,
    candles: &[Bar],
    atrs: Option<&[f64]>,
) -> bool {
    let GridExitFamily::Ratchet {
        activation_pct,
        step,
        offset,
        mode,
        ..
    } = exit
    else {
        return false;
    };
    if open.peak_close / open.entry_price - 1.0 < activation_pct {
        return false;
    }
    let candidate = match mode {
        RatchetMode::Percentage => open.peak_close * (1.0 - offset),
        RatchetMode::Atr => {
            let prior_atr = index
                .checked_sub(1)
                .and_then(|prior| atrs.and_then(|values| values.get(prior)))
                .copied()
                .unwrap_or(0.0);
            if prior_atr <= 0.0 {
                return false;
            }
            open.peak_close - offset * prior_atr
        }
    }
    .max(open.entry_price);
    let minimum_advance = match mode {
        RatchetMode::Percentage => step * open.entry_price,
        RatchetMode::Atr => {
            index
                .checked_sub(1)
                .and_then(|prior| atrs.and_then(|values| values.get(prior)))
                .copied()
                .unwrap_or(0.0)
                * step
        }
    };
    if minimum_advance <= 0.0 {
        return false;
    }
    if open.ratchet_stop.is_none() || candidate >= open.ratchet_stop.unwrap() + minimum_advance {
        open.ratchet_stop = Some(candidate);
    }
    open.ratchet_stop
        .is_some_and(|stop| candles[index].low <= stop)
}

fn validate_usize(name: &str, value: usize, bounds: (usize, usize)) -> Result<(), String> {
    if !(bounds.0..=bounds.1).contains(&value) {
        Err(format!("{name} outside {bounds:?}"))
    } else {
        Ok(())
    }
}

fn validate_range(name: &str, value: f64, bounds: (f64, f64)) -> Result<(), String> {
    if !value.is_finite() || !(bounds.0..=bounds.1).contains(&value) {
        Err(format!("{name} outside {bounds:?}"))
    } else {
        Ok(())
    }
}

fn entry_fast_period(entry: AlternativeEntry) -> Option<usize> {
    match entry {
        AlternativeEntry::EmaCross { fast_period, .. }
        | AlternativeEntry::CustomExpression { fast_period, .. } => Some(fast_period),
        _ => None,
    }
}

fn entry_slow_period(entry: AlternativeEntry) -> Option<usize> {
    match entry {
        AlternativeEntry::EmaCross { slow_period, .. }
        | AlternativeEntry::CustomExpression { slow_period, .. } => Some(slow_period),
        AlternativeEntry::EmaSlope { ema_period, .. } => Some(ema_period),
        AlternativeEntry::Breakout { .. }
        | AlternativeEntry::VolatilityExpansion { .. }
        | AlternativeEntry::RsiPullback { .. }
        | AlternativeEntry::BollingerReclaim { .. }
        | AlternativeEntry::KeltnerReclaim { .. }
        | AlternativeEntry::SupertrendFlip { .. }
        | AlternativeEntry::AdxTrend { .. }
        | AlternativeEntry::MacdCross { .. }
        | AlternativeEntry::VwapReclaim { .. }
        | AlternativeEntry::ObvBreakout { .. }
        | AlternativeEntry::SfpSweep { .. }
        | AlternativeEntry::ChoppinessBreakout { .. }
        | AlternativeEntry::IchimokuBreakout { .. }
        | AlternativeEntry::PivotReclaim { .. }
        | AlternativeEntry::MfiReclaim { .. }
        | AlternativeEntry::StochRsiPop { .. }
        | AlternativeEntry::CciReclaim { .. }
        | AlternativeEntry::EfficiencyBreakout { .. } => None,
    }
}

fn entry_signal(
    entry: AlternativeEntry,
    i: usize,
    candles: &[Bar],
    fast: Option<&[f64]>,
    slow: Option<&[f64]>,
    volatility_atrs: Option<&[f64]>,
) -> bool {
    match entry {
        AlternativeEntry::EmaCross { .. } => fast
            .zip(slow)
            .is_some_and(|(fast, slow)| i > 0 && fast[i] > slow[i] && fast[i - 1] <= slow[i - 1]),
        AlternativeEntry::Breakout {
            lookback,
            buffer_pct,
        } => {
            i >= lookback
                && candles[i].close
                    > candles[i - lookback..i]
                        .iter()
                        .map(|bar| bar.high)
                        .fold(f64::NEG_INFINITY, f64::max)
                        * (1.0 + buffer_pct)
        }
        AlternativeEntry::EmaSlope {
            slope_bars,
            min_slope_pct,
            ..
        } => {
            let Some(ema) = slow else { return false };
            i >= slope_bars
                && candles[i].close > ema[i]
                && ema[i] / ema[i - slope_bars] - 1.0 >= min_slope_pct
        }
        AlternativeEntry::VolatilityExpansion {
            atr_period,
            min_range_atr,
            min_close_change_pct,
        } => {
            if i == 0 || i <= atr_period {
                return false;
            }
            let Some(atrs) = volatility_atrs else {
                return false;
            };
            let prior_atr = atrs[i - 1];
            let bar = candles[i];
            prior_atr > 0.0
                && bar.close > bar.open
                && bar.high - bar.low >= prior_atr * min_range_atr
                && bar.close / candles[i - 1].close - 1.0 >= min_close_change_pct
        }
        AlternativeEntry::CustomExpression {
            fast_period,
            slow_period,
            atr_period,
            threshold,
        } => {
            if i < fast_period.max(slow_period).max(atr_period) {
                return false;
            }
            let (Some(fast), Some(slow), Some(atrs)) = (fast, slow, volatility_atrs) else {
                return false;
            };
            let atr = atrs[i];
            atr.is_finite() && atr > 0.0 && (fast[i] - slow[i]) / atr > threshold
        }
        AlternativeEntry::RsiPullback { period, oversold } => {
            if i < period + 1 || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let r = tr_core::indicators::rsi(&closes, period);
            let curr = r[i];
            let prev = r[i - 1];
            curr.is_finite()
                && prev.is_finite()
                && ((prev <= oversold && curr > oversold)
                    || (curr <= oversold && candles[i].close > candles[i - 1].close))
        }
        AlternativeEntry::BollingerReclaim { period, std_mult } => {
            if i < period || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let bands = tr_core::indicators::bollinger(&closes, period, std_mult);
            bands.lower[i - 1].is_finite()
                && bands.lower[i].is_finite()
                && candles[i - 1].close <= bands.lower[i - 1]
                && candles[i].close > bands.lower[i]
        }
        AlternativeEntry::KeltnerReclaim { period, atr_mult } => {
            if i < period || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let bands = tr_core::indicators::keltner(&ohlcv, period, atr_mult, period);
            bands.lower[i - 1].is_finite()
                && bands.lower[i].is_finite()
                && candles[i - 1].close <= bands.lower[i - 1]
                && candles[i].close > bands.lower[i]
        }
        AlternativeEntry::SupertrendFlip {
            atr_period,
            multiplier,
        } => {
            if i < atr_period + 1 || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let st = tr_core::indicators::supertrend(&ohlcv, atr_period, multiplier);
            st.up[i] && !st.up[i - 1]
        }
        AlternativeEntry::AdxTrend { period, min_adx } => {
            if i < period * 2 || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let d = tr_core::indicators::dmi(&ohlcv, period, period);
            d.adx[i].is_finite()
                && d.plus[i].is_finite()
                && d.minus[i].is_finite()
                && d.adx[i] >= min_adx
                && d.plus[i] > d.minus[i]
                && candles[i].close > candles[i - 1].close
        }
        AlternativeEntry::MacdCross { fast, slow, signal } => {
            if i < slow + signal || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let m = tr_core::indicators::macd(&closes, fast, slow, signal);
            m.macd[i].is_finite()
                && m.signal[i].is_finite()
                && m.macd[i - 1].is_finite()
                && m.signal[i - 1].is_finite()
                && m.macd[i] > m.signal[i]
                && m.macd[i - 1] <= m.signal[i - 1]
        }
        AlternativeEntry::VwapReclaim { min_volume_mult } => {
            if i < 20 || i >= candles.len() {
                return false;
            }
            let v = tr_core::indicators::vwap(&candles[..=i]);
            let avg_vol = candles[i - 20..i].iter().map(|bar| bar.volume).sum::<f64>() / 20.0;
            v[i - 1].is_finite()
                && v[i].is_finite()
                && avg_vol > 0.0
                && candles[i - 1].close <= v[i - 1]
                && candles[i].close > v[i]
                && candles[i].volume >= min_volume_mult * avg_vol
        }
        AlternativeEntry::ObvBreakout { lookback } => {
            if i < lookback || lookback == 0 || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let o = tr_core::indicators::obv(&ohlcv);
            let max_prior = o[i - lookback..i]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            o[i].is_finite() && max_prior.is_finite() && o[i] > max_prior
        }
        AlternativeEntry::SfpSweep {
            lookback,
            min_vol_mult,
        } => {
            if i < lookback.max(20) || lookback == 0 || i >= candles.len() {
                return false;
            }
            let prior_low = candles[i - lookback..i]
                .iter()
                .map(|bar| bar.low)
                .fold(f64::INFINITY, f64::min);
            let avg_vol = candles[i - 20..i].iter().map(|bar| bar.volume).sum::<f64>() / 20.0;
            avg_vol > 0.0
                && prior_low.is_finite()
                && candles[i].low < prior_low
                && candles[i].close > prior_low
                && candles[i].volume >= min_vol_mult * avg_vol
        }
        AlternativeEntry::ChoppinessBreakout {
            period,
            max_chop,
            lookback,
        } => {
            if i < period.max(lookback) || lookback == 0 || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let chop = tr_core::indicators::choppiness(&ohlcv, period);
            let prior_high = candles[i - lookback..i]
                .iter()
                .map(|bar| bar.high)
                .fold(f64::NEG_INFINITY, f64::max);
            chop[i].is_finite()
                && prior_high.is_finite()
                && chop[i] <= max_chop
                && candles[i].close > prior_high
        }
        AlternativeEntry::IchimokuBreakout {
            conversion,
            base,
            span_b,
        } => {
            if i < span_b + base || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let ichi = tr_core::indicators::ichimoku(&ohlcv, conversion, base, span_b, base);
            ichi.conversion[i].is_finite()
                && ichi.base[i].is_finite()
                && ichi.span_a[i].is_finite()
                && ichi.span_b[i].is_finite()
                && candles[i].close > ichi.span_a[i].max(ichi.span_b[i])
                && ichi.conversion[i] > ichi.base[i]
        }
        AlternativeEntry::PivotReclaim { min_vol_mult } => {
            if i < 20 || i >= candles.len() {
                return false;
            }
            let prev = candles[i - 1];
            let pp = (prev.high + prev.low + prev.close) / 3.0;
            let avg_vol = candles[i - 20..i].iter().map(|bar| bar.volume).sum::<f64>() / 20.0;
            avg_vol > 0.0
                && pp.is_finite()
                && prev.close <= pp
                && candles[i].close > pp
                && candles[i].volume >= min_vol_mult * avg_vol
        }
        AlternativeEntry::MfiReclaim { period, oversold } => {
            if i < period + 1 || i >= candles.len() {
                return false;
            }
            let ohlcv = tr_core::indicators::Ohlcv::new(&candles[..=i]);
            let m = tr_core::indicators::mfi(&ohlcv, period);
            m[i - 1].is_finite() && m[i].is_finite() && m[i - 1] <= oversold && m[i] > oversold
        }
        AlternativeEntry::StochRsiPop { period, threshold } => {
            if i < period * 2 + 3 || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let s = tr_core::indicators::stoch_rsi(&closes, period, period, 3, 3);
            s.k[i - 1].is_finite()
                && s.k[i].is_finite()
                && s.d[i].is_finite()
                && s.k[i - 1] <= threshold
                && s.k[i] > s.d[i]
        }
        AlternativeEntry::CciReclaim { period, threshold } => {
            if i < period + 1 || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let c = tr_core::indicators::cci(&closes, period);
            c[i - 1].is_finite() && c[i].is_finite() && c[i - 1] <= -threshold && c[i] > -threshold
        }
        AlternativeEntry::EfficiencyBreakout {
            period,
            min_efficiency,
        } => {
            if i < period + 1 || i >= candles.len() {
                return false;
            }
            let closes: Vec<f64> = candles[..=i].iter().map(|bar| bar.close).collect();
            let er = tr_core::indicators::efficiency_ratio(&closes, period);
            er[i].is_finite() && er[i] >= min_efficiency && candles[i].close > candles[i - 1].close
        }
    }
}

/// Causal entry decision shared by the staged replay and paper tick loop.
/// `i` is a completed candle; callers execute on the following candle.
pub fn alternative_entry_signal_at(entry: AlternativeEntry, i: usize, candles: &[Bar]) -> bool {
    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    let fast = entry_fast_period(entry).map(|period| ema_series(&closes, period));
    let slow = entry_slow_period(entry).map(|period| ema_series(&closes, period));
    let volatility_atrs = match entry {
        AlternativeEntry::VolatilityExpansion { atr_period, .. }
        | AlternativeEntry::CustomExpression { atr_period, .. } => {
            Some(atr_series(candles, atr_period))
        }
        _ => None,
    };
    entry_signal(
        entry,
        i,
        candles,
        fast.as_deref(),
        slow.as_deref(),
        volatility_atrs.as_deref(),
    )
}

/// OR-composes entry families while preserving the single-position invariant.
pub fn alternative_entry_stack_signal_at(
    entries: &[AlternativeEntry],
    i: usize,
    candles: &[Bar],
) -> bool {
    entries
        .iter()
        .copied()
        .any(|entry| alternative_entry_signal_at(entry, i, candles))
}

fn spacing_at_signal(
    construction: GridConstruction,
    i: usize,
    candles: &[Bar],
    construction_atrs: Option<&[f64]>,
    baseline_atrs: Option<&[f64]>,
) -> Option<SpacingSnapshot> {
    let close = candles[i].close;
    let absolute = match construction {
        GridConstruction::Percentage { spacing_pct } => close * spacing_pct,
        GridConstruction::AtrSpaced { multiplier, .. } => {
            construction_atrs?.get(i).copied().unwrap_or(0.0) * multiplier
        }
        GridConstruction::VolatilityAdaptive {
            base_spacing_pct,
            min_factor,
            max_factor,
            ..
        } => {
            let atr_pct = construction_atrs?.get(i).copied().unwrap_or(0.0) / close;
            let baseline = baseline_atrs?.get(i).copied().unwrap_or(0.0);
            if baseline <= 0.0 {
                return None;
            }
            close * base_spacing_pct * (atr_pct / baseline).clamp(min_factor, max_factor)
        }
    };
    (absolute.is_finite() && absolute > 0.0).then_some(SpacingSnapshot { absolute })
}

fn activation_active(
    activation: GridActivation,
    i: usize,
    candles: &[Bar],
    atrs: Option<&[f64]>,
) -> bool {
    match activation {
        GridActivation::Always => true,
        GridActivation::AtrBand {
            min_atr_pct,
            max_atr_pct,
            ..
        } => atrs.and_then(|xs| xs.get(i)).is_some_and(|atr| {
            let pct = *atr / candles[i].close;
            pct.is_finite() && (min_atr_pct..=max_atr_pct).contains(&pct)
        }),
        GridActivation::RangeCompression {
            lookback,
            max_range_pct,
            max_atr_pct,
            confirmations,
        } => {
            if i + 1 < lookback + confirmations {
                return false;
            }
            (0..confirmations).all(|offset| {
                let end = i - offset;
                let start = end + 1 - lookback;
                let range = candles[start..=end]
                    .iter()
                    .map(|bar| bar.high)
                    .fold(f64::NEG_INFINITY, f64::max)
                    - candles[start..=end]
                        .iter()
                        .map(|bar| bar.low)
                        .fold(f64::INFINITY, f64::min);
                let range_pct = range / candles[end].close;
                let atr_pct = atrs
                    .and_then(|xs| xs.get(end))
                    .copied()
                    .unwrap_or(f64::INFINITY)
                    / candles[end].close;
                range_pct <= max_range_pct && atr_pct <= max_atr_pct
            })
        }
    }
}

fn activation_atr_series(candles: &[Bar], activation: GridActivation) -> Option<Vec<f64>> {
    match activation {
        GridActivation::AtrBand { atr_period, .. } => Some(atrs_for(candles, atr_period)),
        GridActivation::RangeCompression { .. } => Some(atrs_for(
            candles,
            14.min(candles.len().saturating_sub(1).max(1)),
        )),
        GridActivation::Always => None,
    }
}

fn atrs_for(candles: &[Bar], period: usize) -> Vec<f64> {
    atr_series(candles, period)
}

#[allow(clippy::needless_range_loop)]
fn atr_series(candles: &[Bar], period: usize) -> Vec<f64> {
    let mut values = vec![0.0; candles.len()];
    for i in 1..candles.len() {
        let start = (i + 1).saturating_sub(period).max(1);
        let count = i - start + 1;
        if count < period {
            continue;
        }
        let total: f64 = (start..=i)
            .map(|j| true_range(&candles[j], candles[j - 1].close))
            .sum();
        values[i] = total / count as f64;
    }
    values
}

#[allow(clippy::needless_range_loop)]
fn rolling_mean_atr_pct(candles: &[Bar], atrs: &[f64], period: usize) -> Vec<f64> {
    let mut out = vec![0.0; candles.len()];
    for i in 0..candles.len() {
        if i + 1 < period {
            continue;
        }
        let start = i + 1 - period;
        let values: Vec<f64> = (start..=i)
            .filter_map(|j| (atrs[j] > 0.0).then_some(atrs[j] / candles[j].close))
            .collect();
        if values.len() == period {
            out[i] = values.iter().sum::<f64>() / period as f64;
        }
    }
    out
}

fn true_range(bar: &Bar, prior_close: f64) -> f64 {
    (bar.high - bar.low)
        .max((bar.high - prior_close).abs())
        .max((bar.low - prior_close).abs())
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut out = Vec::with_capacity(values.len());
    let mut state = values[0];
    for value in values {
        state = alpha * value + (1.0 - alpha) * state;
        out.push(state);
    }
    out
}

fn equity(cash: f64, position: Option<&OpenPosition>, close: f64, leverage: f64) -> f64 {
    position.map_or(cash, |open| {
        cash + open.qty * open.entry_price / leverage + open.qty * (close - open.entry_price)
    })
}

fn mark_drawdown(peak: &mut f64, max_drawdown: &mut f64, current: f64) {
    *peak = peak.max(current);
    if *peak > 0.0 {
        *max_drawdown = (*max_drawdown).max((*peak - current) / *peak * 100.0);
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn test_snapshot(signal_time: i64) -> crate::model::TradeStrategySnapshot {
        crate::model::TradeStrategySnapshot {
            symbol: "BTCUSDT".to_string(),
            interval: 35,
            params: crate::model::StrategyParams::default(),
            target_cap_pct: 0.0,
            stop_cap_pct: 0.0,
            signal_time: Some(signal_time),
        }
    }

    #[test]
    fn legacy_single_entry_and_multi_entry_stack_deserialize() {
        let legacy = serde_json::json!({
            "entry": {"EmaSlope": {"ema_period": 21, "slope_bars": 4, "min_slope_pct": 0.0}},
            "construction": {"Percentage": {"spacing_pct": 0.01}},
            "levels": 2,
            "sizing": "EqualQuantity",
            "activation": "Always",
            "exits": ["Ladder", {"CrossDownFull": {"min_profit_pct": 0.0}}]
        });
        let parsed: AlternativeGridParams = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        let multi = AlternativeGridParams {
            entries: [
                AlternativeEntry::Breakout {
                    lookback: 24,
                    buffer_pct: 0.001,
                },
                AlternativeEntry::EmaSlope {
                    ema_period: 21,
                    slope_bars: 4,
                    min_slope_pct: 0.0,
                },
            ]
            .to_vec(),
            ..parsed.clone()
        };
        assert!(multi.validate().is_ok());
        assert!(multi.validate_for_promotion().is_ok());
        assert!(parsed.validate().is_ok());
        assert!(parsed.validate_for_promotion().is_ok());
        assert!(
            AlternativeGridParams::default()
                .validate_for_promotion()
                .is_ok()
        );
    }

    #[test]
    fn promotion_validation_rejects_duplicate_or_cross_entries() {
        let base = AlternativeGridParams::default();
        let duplicate = AlternativeGridParams {
            entries: vec![base.entries[0], base.entries[0]],
            ..base.clone()
        };
        assert!(
            duplicate
                .validate_for_promotion()
                .unwrap_err()
                .contains("distinct")
        );
        let cross = AlternativeGridParams {
            entries: vec![
                AlternativeEntry::EmaCross {
                    fast_period: 8,
                    slow_period: 21,
                },
                AlternativeEntry::Breakout {
                    lookback: 24,
                    buffer_pct: 0.001,
                },
            ],
            ..base
        };
        assert!(cross.validate_for_promotion().is_err());
    }

    #[test]
    fn safety_ema_periods_are_candidate_owned_and_ordered() {
        let mut params = base();
        params.safety_ema_fast = 7;
        params.safety_ema_slow = 14;
        assert!(params.validate().is_ok());
        params.safety_ema_fast = 8;
        params.safety_ema_slow = 14;
        assert!(
            params
                .validate()
                .unwrap_err()
                .contains("outside the declared search bounds")
        );
        params.safety_ema_fast = 7;
        params.safety_ema_slow = 7;
        assert!(
            params
                .validate()
                .unwrap_err()
                .contains("outside the declared search bounds")
        );
    }

    #[test]
    fn serialized_candidate_round_trip_preserves_bounds_and_rejects_legacy_ema_values() {
        let params = AlternativeGridParams {
            safety_ema_fast: 7,
            safety_ema_slow: 14,
            ..base()
        };
        let encoded = serde_json::to_string(&params).unwrap();
        let decoded: AlternativeGridParams = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, params);
        assert!(decoded.validate().is_ok());

        let mut legacy_value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        legacy_value["safety_ema_fast"] = serde_json::json!(11);
        legacy_value["safety_ema_slow"] = serde_json::json!(23);
        let rejected: AlternativeGridParams = serde_json::from_value(legacy_value).unwrap();
        assert!(rejected.validate().is_err());
    }

    #[test]
    fn generated_candidates_exclude_cross_entries_and_include_non_cross_entries() {
        let candidates = bounded_alternative_grid_candidates();
        assert!(candidates.iter().all(|candidate| {
            candidate
                .entries
                .iter()
                .all(|entry| !matches!(entry, AlternativeEntry::EmaCross { .. }))
        }));
        assert!(
            candidates
                .iter()
                .all(|candidate| { (1..=6).contains(&candidate.entries.len()) })
        );
        assert!(candidates.iter().any(|candidate| {
            candidate
                .entries
                .iter()
                .any(|entry| matches!(entry, AlternativeEntry::Breakout { .. }))
        }));
    }

    #[test]
    fn volatility_expansion_catches_causal_internal_range_pump() {
        let mut candles = bars(&[100.0; 20]);
        // A V-shaped recovery remains below the prior 8/16-bar highs, so a
        // breakout family must not fire. The completed bullish expansion does.
        candles[18] = Bar::new(1_700_000_000 + 18 * 2100, 96.0, 96.5, 95.0, 95.5, 1.0);
        candles[19] = Bar::new(1_700_000_000 + 19 * 2100, 95.5, 100.0, 95.0, 99.0, 1.0);
        let breakout = AlternativeEntry::Breakout {
            lookback: 8,
            buffer_pct: 0.0,
        };
        let expansion = AlternativeEntry::VolatilityExpansion {
            atr_period: 4,
            min_range_atr: 1.8,
            min_close_change_pct: 0.01,
        };
        assert!(!alternative_entry_signal_at(breakout, 19, &candles));
        assert!(alternative_entry_signal_at(expansion, 19, &candles));
        assert!(!alternative_entry_signal_at(expansion, 18, &candles));
    }

    fn bars(closes: &[f64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, close)| {
                Bar::new(
                    1_700_000_000 + i as i64 * 2100,
                    *close,
                    close + 1.0,
                    close - 1.0,
                    *close,
                    1.0,
                )
            })
            .collect()
    }

    fn base() -> AlternativeGridParams {
        AlternativeGridParams {
            allocation: None,
            safety_ema_fast: 5,
            safety_ema_slow: 12,
            entries: vec![AlternativeEntry::Breakout {
                lookback: 4,
                buffer_pct: 0.0,
            }],
            construction: GridConstruction::Percentage { spacing_pct: 0.01 },
            levels: 3,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: canonical_exit_stack(&[GridExitFamily::CrossDownFull {
                min_profit_pct: 0.0,
            }]),
        }
    }

    #[test]
    fn all_grid_families_validate_with_bounded_parameters() {
        for construction in [
            GridConstruction::Percentage { spacing_pct: 0.01 },
            GridConstruction::AtrSpaced {
                atr_period: 4,
                multiplier: 1.0,
            },
            GridConstruction::VolatilityAdaptive {
                atr_period: 4,
                baseline_period: 8,
                base_spacing_pct: 0.01,
                min_factor: 0.5,
                max_factor: 2.0,
            },
        ] {
            let mut params = base();
            params.construction = construction;
            assert!(params.validate().is_ok());
        }
    }

    #[test]
    fn equal_dollar_tranches_use_different_quantities() {
        let mut position = OpenPosition {
            entry_ts: 0,
            strategy_snapshot: test_snapshot(0),
            entry_price: 100.0,
            initial_qty: 3.0,
            qty: 3.0,
            entry_fee: 0.0,
            tp_levels: vec![101.0, 102.0, 103.0],
            sl_levels: vec![99.0, 98.0, 97.0],
            next_tp: 0,
            next_sl: 0,
            peak_close: 100.0,
            hold_bars: 0,
            ratchet_stop: None,
        };
        let first = tranche_qty(TrancheSizing::EqualDollar, &position, 0, false);
        let second = tranche_qty(TrancheSizing::EqualDollar, &position, 1, false);
        assert!(first > second);
        position.qty -= first;
        assert!(position.qty > 0.0);
    }

    #[test]
    fn atr_spacing_is_based_only_on_completed_history() {
        let source = bars(&[
            100.0, 101.0, 100.0, 102.0, 103.0, 104.0, 103.0, 105.0, 106.0, 107.0,
        ]);
        let mut changed = source.clone();
        changed[9].high = 1_000.0;
        changed[9].low = 1.0;
        let a_atr = atrs_for(&source, 4);
        let b_atr = atrs_for(&changed, 4);
        let a = spacing_at_signal(
            GridConstruction::AtrSpaced {
                atr_period: 4,
                multiplier: 1.0,
            },
            7,
            &source,
            Some(&a_atr),
            None,
        )
        .unwrap();
        let b = spacing_at_signal(
            GridConstruction::AtrSpaced {
                atr_period: 4,
                multiplier: 1.0,
            },
            7,
            &changed,
            Some(&b_atr),
            None,
        )
        .unwrap();
        assert_eq!(a.absolute.to_bits(), b.absolute.to_bits());
    }

    #[test]
    fn entry_executes_on_following_candle_and_includes_costs() {
        let mut params = base();
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let mut source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        source[5].open = 77.0;
        source[5].high = 104.0;
        source[5].low = 77.0;
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            params.clone(),
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        assert!(!result.trades.is_empty());
        assert_eq!(result.trades[0].entry_price, 77.0154);
        assert!(result.trades[0].costs > 0.0);
    }

    #[test]
    fn partial_grid_exit_uses_trigger_price_and_gap_price() {
        let params = base();
        let mut position = Some(OpenPosition {
            entry_ts: 1,
            strategy_snapshot: test_snapshot(0),
            entry_price: 100.0,
            initial_qty: 2.0,
            qty: 2.0,
            entry_fee: 0.0,
            tp_levels: vec![101.0, 102.0],
            sl_levels: vec![99.0, 98.0],
            next_tp: 0,
            next_sl: 0,
            peak_close: 100.0,
            hold_bars: 0,
            ratchet_stop: None,
        });
        let mut cash = 0.0;
        let mut engine = PaperOrderEngine::default();
        let mut trades = Vec::new();
        let mut events = Vec::new();
        execute_pending(
            PendingAction::Partial {
                start: 0,
                count: 1,
                stop: false,
            },
            105.0,
            2,
            "BTCUSDT",
            params.clone(),
            1.0,
            0.0,
            0.0,
            1.0,
            &mut cash,
            &mut position,
            &mut engine,
            &mut trades,
            &mut events,
        );
        assert_eq!(trades[0].exit_price, 105.0);

        execute_pending(
            PendingAction::Partial {
                start: 0,
                count: 1,
                stop: true,
            },
            95.0,
            3,
            "BTCUSDT",
            params,
            1.0,
            0.0,
            0.0,
            1.0,
            &mut cash,
            &mut position,
            &mut engine,
            &mut trades,
            &mut events,
        );
        assert_eq!(trades[1].exit_price, 95.0);
    }

    #[test]
    fn replay_persists_flat_state_after_synthetic_end_of_data_close() {
        let mut params = base();
        params.entries = vec![AlternativeEntry::EmaSlope {
            ema_period: 3,
            slope_bars: 4,
            min_slope_pct: 0.0,
        }];
        params.levels = 12;
        params.construction = GridConstruction::Percentage { spacing_pct: 0.1 };
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            35,
            &source,
            params,
            10_000.0,
            0.5,
            0.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        let entry = replay
            .events
            .iter()
            .find(|event| matches!(event.kind, AlternativeGridEventKind::Entry));
        assert!(entry.is_some());
        assert!(
            replay.open_position.is_none(),
            "end-of-data liquidation must not restore a closed position"
        );
        assert!(replay.events.iter().any(|event| {
            matches!(event.kind, AlternativeGridEventKind::FullExit)
                && event.reason.as_deref() == Some("END_OF_DATA")
        }));
    }

    #[test]
    fn isolated_leverage_drawdown_math_is_explicit_and_not_spot_sized() {
        // With 95% allocation and 11x isolated leverage, a $100 account has
        // about $1,045 of underlying exposure. An 8% adverse move therefore
        // marks roughly $83.60 against the account, or 83.6% DD.
        // The replay's equity function must add margin back before marking
        // unrealised PnL; otherwise leverage would be applied twice.
        let capital = 100.0;
        let leverage = tr_data::ISOLATED_LEVERAGE as f64;
        let allocation = 0.95;
        let entry = 100.0;
        let qty = capital * allocation * leverage / entry;
        let marked = equity(
            capital - entry * qty / leverage,
            Some(&OpenPosition {
                entry_ts: 0,
                strategy_snapshot: test_snapshot(0),
                entry_price: entry,
                initial_qty: qty,
                qty,
                entry_fee: 0.0,
                tp_levels: vec![],
                sl_levels: vec![],
                next_tp: 0,
                next_sl: 0,
                peak_close: entry,
                hold_bars: 0,
                ratchet_stop: None,
            }),
            92.0,
            leverage,
        );
        let expected = capital * (1.0 - allocation * leverage * 0.08);
        assert!(
            (marked - expected).abs() < 1e-9,
            "marked={marked} expected={expected}"
        );
        let dd = (capital - marked) / capital * 100.0;
        assert!((dd - 83.6).abs() < 1e-9, "dd={dd}");
    }

    #[test]
    fn event_stream_reconstructs_trade_results() {
        let mut params = base();
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            params.clone(),
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            35,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        assert_eq!(result.trades.len(), replay.result.trades.len());
        for (left, right) in result.trades.iter().zip(&replay.result.trades) {
            assert_eq!(left.entry_time, right.entry_time);
            assert_eq!(left.exit_time, right.exit_time);
            assert_eq!(left.entry_price, right.entry_price);
            assert_eq!(left.exit_price, right.exit_price);
            assert_eq!(left.qty, right.qty);
            assert_eq!(left.net_pnl, right.net_pnl);
        }
        let exits: Vec<_> = replay
            .events
            .iter()
            .filter(|event| !matches!(event.kind, AlternativeGridEventKind::Entry))
            .collect();
        assert_eq!(exits.len(), result.trades.len());
        for (event, trade) in exits.iter().zip(&result.trades) {
            assert_eq!(event.timestamp.to_string(), trade.exit_time);
            assert_eq!(event.price, trade.exit_price);
            assert_eq!(event.quantity, trade.qty);
            assert_eq!(event.reason.as_deref(), Some(trade.reason.as_str()));
            assert!(event.fee.is_finite() && event.slippage.is_finite());
        }
    }

    #[test]
    fn event_state_is_restart_safe_after_partial_exit() {
        let mut params = base();
        params.levels = 3;
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            35,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        let mut restored_qty = 0.0;
        let mut restored_entry = None;
        for event in &replay.events {
            match event.kind {
                AlternativeGridEventKind::Entry => {
                    restored_qty = event.position_qty;
                    restored_entry = event.position_entry_price;
                }
                AlternativeGridEventKind::PartialExit | AlternativeGridEventKind::FullExit => {
                    assert!(event.position_qty <= restored_qty + f64::EPSILON);
                    restored_qty = event.position_qty;
                    if restored_qty > 0.0 {
                        assert_eq!(event.position_entry_price, restored_entry);
                    } else {
                        restored_entry = None;
                    }
                }
            }
        }
        assert_eq!(restored_qty, 0.0);
        assert!(restored_entry.is_none());
        assert!(
            replay
                .events
                .windows(2)
                .all(|pair| pair[0].timestamp <= pair[1].timestamp)
        );
    }

    #[test]
    fn replay_rejects_missing_completed_thirty_five_minute_bar() {
        let params = base();
        let mut source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        source[6].ts += 240;
        let error = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            35,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .expect_err("gapped campaign history must fail closed");
        assert!(
            error.contains("missing")
                || error.contains("35-minute")
                || error.contains("chronological")
        );
    }

    #[test]
    fn activation_gate_can_block_entries() {
        let mut params = base();
        params.activation = GridActivation::RangeCompression {
            lookback: 8,
            max_range_pct: 0.001,
            max_atr_pct: 0.001,
            confirmations: 2,
        };
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &bars(&[
                100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
            ]),
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        assert!(result.trades.is_empty());
    }

    #[test]
    fn malformed_parameters_fail_closed() {
        let mut params = base();
        params.levels = 0;
        assert!(params.validate().is_err());
        params.levels = 3;
        params.construction = GridConstruction::VolatilityAdaptive {
            atr_period: 4,
            baseline_period: 8,
            base_spacing_pct: 0.01,
            min_factor: 2.0,
            max_factor: 1.0,
        };
        assert!(params.validate().is_err());
    }

    #[test]
    fn empty_custom_exit_stack_keeps_ladder_and_safety_exit() {
        assert_eq!(
            canonical_exit_stack(&[]),
            vec![GridExitFamily::Ladder, fixed_ema_exit()]
        );
    }

    #[test]
    fn malformed_funding_override_fails_closed() {
        let params = base();
        let source = bars(&[100.0; 40]);
        let duplicate = [
            tr_data::FundingEvent {
                ts: source[2].ts,
                rate: 0.001,
            },
            tr_data::FundingEvent {
                ts: source[2].ts,
                rate: 0.001,
            },
        ];
        assert!(
            run_alternative_grid_backtest_range_with_funding(
                "BTCUSDT",
                35,
                &source,
                params.clone(),
                10_000.0,
                0.5,
                0.0,
                0.00055,
                1,
                source.len(),
                &duplicate
            )
            .is_err()
        );

        let non_finite = [tr_data::FundingEvent {
            ts: source[2].ts,
            rate: f64::NAN,
        }];
        assert!(
            run_alternative_grid_backtest_range_with_funding(
                "BTCUSDT",
                35,
                &source,
                params,
                10_000.0,
                0.5,
                0.0,
                0.00055,
                1,
                source.len(),
                &non_finite
            )
            .is_err()
        );
    }

    #[test]
    fn bounded_candidate_set_covers_all_families() {
        let candidates = bounded_alternative_grid_candidates();
        assert_eq!(candidates.len(), 4 * 4 * 2 * 2 * 2 * 4 * 4);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.validate().is_ok())
        );
        assert!(
            candidates.iter().any(|candidate| matches!(
                candidate.construction,
                GridConstruction::AtrSpaced { .. }
            ))
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| matches!(candidate.sizing, TrancheSizing::EqualDollar))
        );
        assert!(candidates.iter().any(|candidate| matches!(
            candidate.activation,
            GridActivation::RangeCompression { .. }
        )));
        assert!(candidates.iter().any(|candidate| {
            candidate
                .exits
                .iter()
                .any(|exit| matches!(exit, GridExitFamily::AtrTrailing { .. }))
        }));
    }

    #[test]
    fn exit_stack_serializes_as_vec_and_reads_legacy_single_exit() {
        let mut params = base();
        params.exits = canonical_exit_stack(&[GridExitFamily::Ladder]);
        let encoded = serde_json::to_value(&params).unwrap();
        assert!(encoded["exits"].is_array());
        let decoded: AlternativeGridParams = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            decoded.exits,
            canonical_exit_stack(&[GridExitFamily::Ladder])
        );

        let mut legacy = serde_json::to_value(&params).unwrap();
        legacy["exits"] = serde_json::json!({ "CrossDownFull": { "min_profit_pct": 0.0 } });
        let decoded: AlternativeGridParams = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            decoded.exits,
            vec![GridExitFamily::CrossDownFull {
                min_profit_pct: 0.0
            }]
        );
    }

    #[test]
    fn exit_stack_keeps_selected_exit_then_one_fixed_ema_exit() {
        let stack = canonical_exit_stack(&[GridExitFamily::Ladder]);
        assert_eq!(stack.len(), 2);
        assert!(matches!(stack[0], GridExitFamily::Ladder));
        assert_eq!(stack[1], fixed_ema_exit());

        let ema = canonical_exit_stack(&[GridExitFamily::CrossDownFull {
            min_profit_pct: 0.25,
        }]);
        assert_eq!(ema, vec![fixed_ema_exit()]);
        assert_eq!(
            ema.iter().filter(|exit| **exit == fixed_ema_exit()).count(),
            1
        );

        let multi = canonical_exit_stack(&[
            GridExitFamily::Ladder,
            GridExitFamily::AtrTrailing {
                atr_period: 14,
                multiplier: 2.0,
            },
            GridExitFamily::TimedProfit {
                max_hold_bars: 24,
                min_profit_pct: 0.001,
            },
            GridExitFamily::Ratchet {
                activation_pct: 0.002,
                step: 0.001,
                offset: 0.001,
                atr_period: 14,
                mode: RatchetMode::Percentage,
                cross_down_override: CrossDownOverride::FirstStopTranche,
            },
        ]);
        assert_eq!(multi.len(), 5);
        assert_eq!(multi.last(), Some(&fixed_ema_exit()));
        assert_eq!(multi, canonical_exit_stack(&multi));

        let optimized = AlternativeGridParams {
            entries: vec![AlternativeEntry::Breakout {
                lookback: 8,
                buffer_pct: 0.0,
            }],
            exits: stack,
            ..base()
        };
        assert!(optimized.validate().is_ok());
    }

    #[test]
    fn multi_exit_stack_does_not_double_fill_same_or_adjacent_candle() {
        let mut params = base();
        params.levels = 3;
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        params.exits = canonical_exit_stack(&[GridExitFamily::Ladder]);
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            35,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        let entries: Vec<_> = replay
            .events
            .iter()
            .filter(|e| matches!(e.kind, AlternativeGridEventKind::Entry))
            .collect();
        let exits: Vec<_> = replay
            .events
            .iter()
            .filter(|e| !matches!(e.kind, AlternativeGridEventKind::Entry))
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(
            exits
                .windows(2)
                .all(|pair| pair[0].timestamp < pair[1].timestamp || pair[0].position_qty > 0.0)
        );
        let exited: f64 = exits.iter().map(|event| event.quantity).sum();
        assert!(exited <= entries[0].quantity + 1e-9);
        assert!(exits.iter().all(|event| event.quantity > 0.0));
    }

    #[test]
    fn completed_signal_time_is_persisted_on_causal_trade_and_json() {
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            base(),
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        let trade = result
            .trades
            .first()
            .expect("fixture should create a trade");
        let snapshot = trade.strategy_snapshot.as_ref().expect("trade snapshot");
        let signal_time = snapshot.signal_time.expect("persisted signal time");
        assert!(signal_time < trade.entry_time.parse::<i64>().unwrap());
        assert_eq!(
            signal_time,
            source
                .iter()
                .map(|bar| bar.ts)
                .find(|ts| *ts == signal_time)
                .unwrap()
        );

        let encoded = serde_json::to_value(trade).unwrap();
        assert_eq!(encoded["strategy_snapshot"]["signal_time"], signal_time);
        let decoded: Trade = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            decoded.strategy_snapshot.unwrap().signal_time,
            Some(signal_time)
        );
    }

    #[test]
    fn levels_one_cross_down_and_first_stop_tranche_emit_full_exit() {
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 103.5, 101.0, 99.0, 98.0, 97.0,
        ]);

        let mut cross_down_params = base();
        cross_down_params.levels = 1;
        cross_down_params.exits = canonical_exit_stack(&[GridExitFamily::CrossDownFull {
            min_profit_pct: 5.0,
        }]);
        let cross_down_result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            cross_down_params,
            10_000.0,
            0.5,
            0.0,
            0.00055,
        )
        .unwrap();
        assert!(!cross_down_result.trades.is_empty());

        let mut ratchet_params = base();
        ratchet_params.levels = 1;
        ratchet_params.exits = canonical_exit_stack(&[GridExitFamily::Ratchet {
            mode: RatchetMode::Percentage,
            atr_period: 4,
            activation_pct: 0.002,
            step: 0.001,
            offset: 0.001,
            cross_down_override: CrossDownOverride::FirstStopTranche,
        }]);
        let ratchet_result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            ratchet_params,
            10_000.0,
            0.5,
            0.0,
            0.00055,
        )
        .unwrap();
        assert!(!ratchet_result.trades.is_empty());
    }

    #[test]
    fn partial_exit_clears_position_when_remaining_qty_below_step() {
        let params = base();
        let mut cash = 10_000.0;
        let mut position = Some(OpenPosition {
            entry_ts: 0,
            strategy_snapshot: test_snapshot(0),
            entry_price: 100.0,
            initial_qty: 1.0005,
            qty: 0.3335,
            entry_fee: 0.0,
            tp_levels: vec![101.0, 102.0, 103.0],
            sl_levels: vec![99.0, 98.0, 97.0],
            next_tp: 2,
            next_sl: 0,
            peak_close: 102.0,
            hold_bars: 1,
            ratchet_stop: None,
        });
        let mut engine = PaperOrderEngine::default();
        let mut trades = Vec::new();
        let mut events = Vec::new();

        execute_pending(
            PendingAction::Partial {
                start: 0,
                count: 1,
                stop: false,
            },
            101.0,
            2_100,
            "BTCUSDT",
            params,
            0.5,
            0.0,
            0.0,
            tr_data::ISOLATED_LEVERAGE as f64,
            &mut cash,
            &mut position,
            &mut engine,
            &mut trades,
            &mut events,
        );

        assert!(
            position.is_none(),
            "position with dust remainder below EXECUTION_QTY_STEP should be cleared"
        );
        assert_eq!(trades.len(), 1);
        assert!((trades[0].qty - 0.3335).abs() < 1e-12);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AlternativeGridEventKind::FullExit);
        assert_eq!(events[0].position_qty, 0.0);
        assert_eq!(events[0].position_entry_price, None);
        let expected_released = 0.3335 * 100.0 / tr_data::ISOLATED_LEVERAGE as f64;
        let expected_gross = (101.0 - 100.0) * 0.3335;
        assert!((cash - (10_000.0 + expected_released + expected_gross)).abs() < 1e-9);
    }

    #[test]
    fn entry_snapshot_copies_safety_emas_and_all_win_profit_factor_is_99_9() {
        let mut params = base();
        params.safety_ema_fast = 4;
        params.safety_ema_slow = 11;
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 105.0, 107.0, 109.0, 111.0, 113.0, 115.0,
        ]);
        let result =
            run_alternative_grid_backtest("BTCUSDT", 35, &source, params, 10_000.0, 0.5, 0.0, 0.0)
                .unwrap();
        assert!(!result.trades.is_empty());
        assert!(result.trades.iter().all(|t| t.net_pnl > 0.0));
        assert_eq!(result.profit_factor, 99.9);
        let snap = result.trades[0].strategy_snapshot.as_ref().unwrap();
        assert_eq!(snap.params.entry_ema_fast, 4);
        assert_eq!(snap.params.entry_ema_slow, 11);
    }

    #[test]
    fn explicit_zero_commission_is_respected_and_negative_is_rejected() {
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0,
        ]);
        let result =
            run_alternative_grid_backtest("BTCUSDT", 35, &source, base(), 10_000.0, 0.5, 0.0, 0.0)
                .unwrap();
        assert!(!result.trades.is_empty());
        assert!(result.trades.iter().all(|trade| trade.costs == 0.0));

        assert!(
            run_alternative_grid_backtest(
                "BTCUSDT",
                35,
                &source,
                base(),
                10_000.0,
                0.5,
                0.0,
                -0.001,
            )
            .is_err()
        );
        assert!(
            run_alternative_grid_backtest(
                "BTCUSDT",
                35,
                &source,
                base(),
                10_000.0,
                0.5,
                -1.0,
                0.0,
            )
            .is_err()
        );
    }

    #[test]
    fn custom_expression_fires_causally_and_validates_for_promotion() {
        let custom = AlternativeEntry::CustomExpression {
            fast_period: 3,
            slow_period: 8,
            atr_period: 5,
            threshold: 0.5,
        };

        #[allow(clippy::field_reassign_with_default)]
        let mut candidate = AlternativeGridParams::default();
        candidate.entries = vec![
            custom,
            AlternativeEntry::Breakout {
                lookback: 12,
                buffer_pct: 0.001,
            },
            AlternativeEntry::EmaSlope {
                ema_period: 21,
                slope_bars: 4,
                min_slope_pct: 0.001,
            },
        ];
        assert!(candidate.validate_for_promotion().is_ok());
        assert_eq!(candidate.minimum_history(), 27);

        let mut bars = Vec::new();
        for i in 0..12 {
            let close = 100.0 + i as f64 * 0.1;
            bars.push(Bar {
                ts: i as i64 * 60_000,
                open: close - 0.1,
                high: close + 0.5,
                low: close - 0.5,
                close,
                volume: 100.0,
            });
        }
        // Strong upward impulse so fast EMA pulls well above slow EMA relative to ATR.
        for i in 12..18 {
            let close = 101.2 + (i - 11) as f64 * 2.5;
            bars.push(Bar {
                ts: i as i64 * 60_000,
                open: close - 1.0,
                high: close + 0.5,
                low: close - 1.2,
                close,
                volume: 100.0,
            });
        }

        // Before minimum period (index < 8), must not fire.
        assert!(!alternative_entry_signal_at(custom, 4, &bars));

        let signal_idx = (8..bars.len())
            .find(|&i| alternative_entry_signal_at(custom, i, &bars))
            .expect("CustomExpression should fire on strong upward impulse");

        // Causality: mutating future bars after signal_idx must not change signal at signal_idx.
        let mut mutated = bars.clone();
        for b in &mut mutated[signal_idx + 1..] {
            b.open = 1.0;
            b.high = 1.0;
            b.low = 1.0;
            b.close = 1.0;
        }
        assert!(alternative_entry_signal_at(custom, signal_idx, &mutated));
    }

    #[test]
    fn smart_breakeven_arms_after_threshold_and_exits_with_positive_net_pnl() {
        #[allow(clippy::field_reassign_with_default)]
        let mut params = AlternativeGridParams::default();
        params.entries = vec![AlternativeEntry::Breakout {
            lookback: 5,
            buffer_pct: 0.0,
        }];
        params.construction = GridConstruction::Percentage { spacing_pct: 0.05 };
        params.levels = 1;
        params.exits = canonical_exit_stack(&[GridExitFamily::SmartBreakeven {
            atr_period: 3,
            arm_atr_multiple: 2.0,
            lock_atr_multiple: 0.5,
        }]);
        params.validate().unwrap();
        let mut promo = params.clone();
        promo.entries = vec![
            AlternativeEntry::Breakout {
                lookback: 5,
                buffer_pct: 0.0,
            },
            AlternativeEntry::Breakout {
                lookback: 6,
                buffer_pct: 0.0,
            },
            AlternativeEntry::VolatilityExpansion {
                atr_period: 14,
                min_range_atr: 1.5,
                min_close_change_pct: 0.005,
            },
        ];
        promo.validate_for_promotion().unwrap();

        let mut invalid = params.clone();
        invalid.exits = canonical_exit_stack(&[GridExitFamily::SmartBreakeven {
            atr_period: 1,
            arm_atr_multiple: 2.0,
            lock_atr_multiple: 0.5,
        }]);
        assert!(invalid.validate().is_err());
        assert!(invalid.validate_for_promotion().is_err());

        // Build 35m candles: flat base around 100.0 (ATR ~ 2.0), breakout at bar 5,
        // then small pullback (before arming: peak_close < entry + 2 * ATR),
        // then rally to 110.0 (arms SmartBreakeven), then pullback to trigger exit.
        let mut bars = Vec::new();
        let prices = [
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 101.0, 99.0, 100.0),
            (100.0, 103.0, 99.5, 102.5),  // breakout signal
            (102.5, 103.5, 102.0, 103.0), // entry at open=102.5; peak_close=103.0 (< 102.5 + 2*ATR)
            (103.0, 103.2, 101.0, 102.0), // dip below entry+fees, must NOT arm/exit SmartBreakeven
            (102.0, 110.5, 102.0, 110.0), // arms SmartBreakeven (peak_close=110.0 >= 102.5 + 2*ATR)
            (110.0, 110.0, 102.6, 103.0), // low <= breakeven_stop -> triggers SMART_BREAKEVEN
            (104.0, 104.5, 103.5, 104.0), // next bar open=104.0 executes PendingAction::Full
            (104.0, 105.0, 103.5, 104.5),
        ];
        for (i, &(o, h, l, c)) in prices.iter().enumerate() {
            bars.push(Bar {
                ts: (i as i64 + 1) * 35 * 60,
                open: o,
                high: h,
                low: l,
                close: c,
                volume: 1_000.0,
            });
        }

        let slippage_bps = 5.0;
        let fee_rate = 0.001;
        let slip = slippage_bps / 10_000.0;
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &bars,
            params,
            10_000.0,
            0.5,
            slippage_bps,
            fee_rate,
        )
        .unwrap();

        let exit_trade = result
            .trades
            .iter()
            .find(|t| t.reason == "SMART_BREAKEVEN")
            .expect("expected SMART_BREAKEVEN exit");
        assert!(
            exit_trade.exit_price > exit_trade.entry_price * (1.0 + 2.0 * fee_rate + 2.0 * slip),
            "exit_price {} should exceed entry_price {} + round-trip costs",
            exit_trade.exit_price,
            exit_trade.entry_price
        );
        assert!(
            exit_trade.net_pnl > 0.0,
            "SmartBreakeven exit should have positive net PnL, got {}",
            exit_trade.net_pnl
        );
    }

    #[test]
    fn new_causal_entry_variants_validate_and_evaluate_without_panics() {
        let new_entries = [
            AlternativeEntry::RsiPullback {
                period: 14,
                oversold: 30.0,
            },
            AlternativeEntry::BollingerReclaim {
                period: 20,
                std_mult: 2.0,
            },
            AlternativeEntry::KeltnerReclaim {
                period: 20,
                atr_mult: 1.5,
            },
            AlternativeEntry::SupertrendFlip {
                atr_period: 10,
                multiplier: 3.0,
            },
            AlternativeEntry::AdxTrend {
                period: 14,
                min_adx: 20.0,
            },
            AlternativeEntry::MacdCross {
                fast: 12,
                slow: 26,
                signal: 9,
            },
            AlternativeEntry::VwapReclaim {
                min_volume_mult: 1.2,
            },
            AlternativeEntry::ObvBreakout { lookback: 20 },
        ];

        for entry in new_entries {
            validate_entry(entry).expect("new entry variant should validate");
        }

        // Verify distinct scenario names in validate_for_promotion by pairing each with Breakout.
        for entry in new_entries {
            #[allow(clippy::field_reassign_with_default)]
            let mut params = AlternativeGridParams::default();
            params.entries = vec![
                AlternativeEntry::Breakout {
                    lookback: 20,
                    buffer_pct: 0.002,
                },
                AlternativeEntry::EmaSlope {
                    ema_period: 20,
                    slope_bars: 5,
                    min_slope_pct: 0.001,
                },
                entry,
            ];
            params
                .validate_for_promotion()
                .expect("new entry paired with Breakout should validate for promotion");
            assert!(params.minimum_history() >= 21);
        }

        // Build 60 synthetic bars and evaluate causally at every index without panicking.
        let bars: Vec<Bar> = (0..60)
            .map(|i| {
                let wave = ((i as f64) * 0.25).sin() * 200.0;
                let close = 50_000.0 + (i as f64) * 15.0 + wave;
                Bar {
                    ts: 1_700_000_000 + (i as i64) * 35 * 60,
                    open: close - 20.0,
                    high: close + 50.0,
                    low: close - 50.0,
                    close,
                    volume: 1_000.0 + (i as f64) * 10.0,
                }
            })
            .collect();

        for entry in new_entries {
            for i in 0..bars.len() {
                let full_sig = alternative_entry_signal_at(entry, i, &bars);
                let prefix_sig = alternative_entry_signal_at(entry, i, &bars[..=i]);
                assert_eq!(
                    full_sig, prefix_sig,
                    "entry {:?} must be strictly causal at bar {}",
                    entry, i
                );
            }
        }
    }

    #[test]
    fn new_5_exits_and_8_entries_validate_and_evaluate_causally() {
        let new_entries = [
            AlternativeEntry::SfpSweep {
                lookback: 20,
                min_vol_mult: 1.2,
            },
            AlternativeEntry::ChoppinessBreakout {
                period: 14,
                max_chop: 50.0,
                lookback: 20,
            },
            AlternativeEntry::IchimokuBreakout {
                conversion: 9,
                base: 26,
                span_b: 52,
            },
            AlternativeEntry::PivotReclaim { min_vol_mult: 1.1 },
            AlternativeEntry::MfiReclaim {
                period: 14,
                oversold: 25.0,
            },
            AlternativeEntry::StochRsiPop {
                period: 14,
                threshold: 20.0,
            },
            AlternativeEntry::CciReclaim {
                period: 20,
                threshold: 100.0,
            },
            AlternativeEntry::EfficiencyBreakout {
                period: 14,
                min_efficiency: 0.4,
            },
        ];

        let new_exits = [
            GridExitFamily::SupertrendTrail {
                atr_period: 10,
                multiplier: 2.5,
            },
            GridExitFamily::DonchianLowTrail { lookback: 20 },
            GridExitFamily::RsiOverboughtExit {
                period: 14,
                threshold: 70.0,
            },
            GridExitFamily::BollingerUpperExit {
                period: 20,
                std_mult: 2.0,
            },
            GridExitFamily::StagnationExit {
                max_hold_bars: 24,
                min_atr_progress: 0.5,
                atr_period: 14,
            },
        ];

        let bars: Vec<Bar> = (0..120)
            .map(|i| {
                let wave = ((i as f64) * 0.25).sin() * 200.0;
                let close = 50_000.0 + (i as f64) * 15.0 + wave;
                Bar {
                    ts: 1_700_000_000 + (i as i64) * 35 * 60,
                    open: close - 20.0,
                    high: close + 50.0,
                    low: close - 50.0,
                    close,
                    volume: 1_000.0 + (i as f64) * 10.0,
                }
            })
            .collect();

        for entry in new_entries {
            #[allow(clippy::field_reassign_with_default)]
            let mut params = AlternativeGridParams::default();
            params.entries = vec![
                AlternativeEntry::Breakout {
                    lookback: 20,
                    buffer_pct: 0.002,
                },
                AlternativeEntry::EmaSlope {
                    ema_period: 20,
                    slope_bars: 5,
                    min_slope_pct: 0.001,
                },
                entry,
            ];
            params
                .validate_for_promotion()
                .expect("new entry should validate for promotion");
            assert!(params.minimum_history() >= 21);

            for i in 0..bars.len() {
                let full_sig = alternative_entry_signal_at(entry, i, &bars);
                let prefix_sig = alternative_entry_signal_at(entry, i, &bars[..=i]);
                assert_eq!(
                    full_sig, prefix_sig,
                    "entry {:?} must be strictly causal at bar {}",
                    entry, i
                );
            }
        }

        for exit in new_exits {
            #[allow(clippy::field_reassign_with_default)]
            let mut params = AlternativeGridParams::default();
            params.exits = canonical_exit_stack(&[exit]);
            params.validate().expect("new exit should validate");
            assert!(params.exits.contains(&exit));
            let score_start = params.minimum_history();
            let _ = run_alternative_grid_replay_range(
                "BTCUSDT",
                35,
                &bars,
                params,
                10_000.0,
                0.0005,
                2.0,
                0.0,
                score_start,
                bars.len(),
                true,
                None,
            )
            .expect("replay with new exit should succeed");
        }
    }
}
