//! Bounded alternative entries for the legacy EMA/grid research harness.
//!
//! Every family uses completed candles only and emits an entry signal for the
//! following candle.  The grid itself continues to use [`EmaGridParams`]:
//! equal-size targets are placed from the filled entry price, while the
//! existing stop and EMA-cross-down rules remain unchanged.  Keeping the
//! grid constant makes comparisons attribute differences to entry logic. This
//! module is not part of the app scheduler; the staged app path uses the
//! broader `alternative_grid` model and persists this harness only when an
//! explicit research caller requests it.

use crate::ema_grid_optimizer::EmaGridParams;
use crate::exits::PaperOrderEngine;
use crate::model::{BacktestResult, StrategyParams, Trade};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tr_core::Bar;

pub const CONFIRM_BARS_BOUNDS: (usize, usize) = (1, 8);
pub const SPREAD_PCT_BOUNDS: (f64, f64) = (0.0, 0.10);
pub const SLOPE_LOOKBACK_BOUNDS: (usize, usize) = (1, 64);
pub const ROC_LOOKBACK_BOUNDS: (usize, usize) = (1, 64);
pub const MIN_SLOPE_PCT_BOUNDS: (f64, f64) = (0.0, 0.10);
pub const MIN_ROC_PCT_BOUNDS: (f64, f64) = (0.0, 0.25);
pub const ATR_PERIOD_BOUNDS: (usize, usize) = (2, 64);
pub const ATR_PCT_BOUNDS: (f64, f64) = (0.0, 0.25);
pub const BREAKOUT_LOOKBACK_BOUNDS: (usize, usize) = (2, 128);
pub const BREAKOUT_BUFFER_ATR_BOUNDS: (f64, f64) = (0.0, 3.0);
pub const PULLBACK_WAIT_BOUNDS: (usize, usize) = (1, 32);
pub const RETEST_TOLERANCE_PCT_BOUNDS: (f64, f64) = (0.0005, 0.05);
pub const RETEST_CONFIRM_BARS_BOUNDS: (usize, usize) = (1, 35);

/// Legacy entry families for migration-compatible research records. Active
/// JEPA populations use non-cross families and evaluate them individually and
/// as an OR-composed stack; one-position/exposure controls still apply when
/// multiple families signal on the same candle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlternativeEntryFamilyKind {
    EmaCrossConfirmation,
    SlopeRocConfirmation,
    VolatilityAtrFilter,
    BreakoutConfirmation,
    PullbackRetest,
}

/// One fully specified, bounded alternative entry rule.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum AlternativeEntryFamily {
    /// Enter after an EMA cross-up remains positive for `confirm_bars` bars
    /// and the EMA spread is at least `min_spread_pct`.
    EmaCrossConfirmation {
        confirm_bars: usize,
        min_spread_pct: f64,
    },
    /// Enter after an EMA cross-up when EMA slope and price ROC both confirm.
    SlopeRocConfirmation {
        slope_lookback: usize,
        min_slope_pct: f64,
        roc_lookback: usize,
        min_roc_pct: f64,
    },
    /// Enter after an EMA cross-up only in a bounded ATR-percent regime.
    VolatilityAtrFilter {
        atr_period: usize,
        min_atr_pct: f64,
        max_atr_pct: f64,
    },
    /// Enter when the EMA trend is up and the completed candle breaks the
    /// preceding range by a bounded multiple of ATR.
    BreakoutConfirmation { lookback: usize, buffer_atr: f64 },
    /// Arm on an EMA cross-up, then enter only after a causal pullback to the
    /// fast EMA followed by `confirmation_bars` closes back above it.
    PullbackRetest {
        max_wait_bars: usize,
        tolerance_pct: f64,
        confirmation_bars: usize,
    },
}

impl AlternativeEntryFamily {
    pub fn kind(self) -> AlternativeEntryFamilyKind {
        match self {
            Self::EmaCrossConfirmation { .. } => AlternativeEntryFamilyKind::EmaCrossConfirmation,
            Self::SlopeRocConfirmation { .. } => AlternativeEntryFamilyKind::SlopeRocConfirmation,
            Self::VolatilityAtrFilter { .. } => AlternativeEntryFamilyKind::VolatilityAtrFilter,
            Self::BreakoutConfirmation { .. } => AlternativeEntryFamilyKind::BreakoutConfirmation,
            Self::PullbackRetest { .. } => AlternativeEntryFamilyKind::PullbackRetest,
        }
    }

    pub fn validate(self) -> Result<Self, String> {
        let valid_usize = |name: &str, value: usize, bounds: (usize, usize)| {
            if bounds.0 <= value && value <= bounds.1 {
                Ok(())
            } else {
                Err(format!("{name} outside {bounds:?}"))
            }
        };
        let valid_float = |name: &str, value: f64, bounds: (f64, f64)| {
            if value.is_finite() && bounds.0 <= value && value <= bounds.1 {
                Ok(())
            } else {
                Err(format!("{name} outside {bounds:?}"))
            }
        };
        match self {
            Self::EmaCrossConfirmation {
                confirm_bars,
                min_spread_pct,
            } => {
                valid_usize("confirm_bars", confirm_bars, CONFIRM_BARS_BOUNDS)?;
                valid_float("min_spread_pct", min_spread_pct, SPREAD_PCT_BOUNDS)?;
            }
            Self::SlopeRocConfirmation {
                slope_lookback,
                min_slope_pct,
                roc_lookback,
                min_roc_pct,
            } => {
                valid_usize("slope_lookback", slope_lookback, SLOPE_LOOKBACK_BOUNDS)?;
                valid_float("min_slope_pct", min_slope_pct, MIN_SLOPE_PCT_BOUNDS)?;
                valid_usize("roc_lookback", roc_lookback, ROC_LOOKBACK_BOUNDS)?;
                valid_float("min_roc_pct", min_roc_pct, MIN_ROC_PCT_BOUNDS)?;
            }
            Self::VolatilityAtrFilter {
                atr_period,
                min_atr_pct,
                max_atr_pct,
            } => {
                valid_usize("atr_period", atr_period, ATR_PERIOD_BOUNDS)?;
                valid_float("min_atr_pct", min_atr_pct, ATR_PCT_BOUNDS)?;
                valid_float("max_atr_pct", max_atr_pct, ATR_PCT_BOUNDS)?;
                if min_atr_pct > max_atr_pct {
                    return Err("min_atr_pct must not exceed max_atr_pct".into());
                }
            }
            Self::BreakoutConfirmation {
                lookback,
                buffer_atr,
            } => {
                valid_usize("lookback", lookback, BREAKOUT_LOOKBACK_BOUNDS)?;
                valid_float("buffer_atr", buffer_atr, BREAKOUT_BUFFER_ATR_BOUNDS)?;
            }
            Self::PullbackRetest {
                max_wait_bars,
                tolerance_pct,
                confirmation_bars,
            } => {
                valid_usize("max_wait_bars", max_wait_bars, PULLBACK_WAIT_BOUNDS)?;
                valid_float("tolerance_pct", tolerance_pct, RETEST_TOLERANCE_PCT_BOUNDS)?;
                valid_usize(
                    "confirmation_bars",
                    confirmation_bars,
                    RETEST_CONFIRM_BARS_BOUNDS,
                )?;
            }
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlternativeEmaGridCandidate {
    pub grid: EmaGridParams,
    pub entry: AlternativeEntryFamily,
}

/// Bounded search dimensions for the five alternative entry families.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeEntrySearchSpace {
    pub families: Vec<AlternativeEntryFamilyKind>,
    pub confirm_bars: Vec<usize>,
    pub min_spread_pct: Vec<f64>,
    pub slope_lookback: Vec<usize>,
    pub min_slope_pct: Vec<f64>,
    pub roc_lookback: Vec<usize>,
    pub min_roc_pct: Vec<f64>,
    pub atr_period: Vec<usize>,
    pub min_atr_pct: Vec<f64>,
    pub max_atr_pct: Vec<f64>,
    pub breakout_lookback: Vec<usize>,
    pub breakout_buffer_atr: Vec<f64>,
    pub pullback_wait_bars: Vec<usize>,
    pub retest_tolerance_pct: Vec<f64>,
    pub retest_confirmation_bars: Vec<usize>,
}

impl AlternativeEntrySearchSpace {
    pub fn default_bounded() -> Self {
        Self {
            families: vec![
                AlternativeEntryFamilyKind::EmaCrossConfirmation,
                AlternativeEntryFamilyKind::SlopeRocConfirmation,
                AlternativeEntryFamilyKind::VolatilityAtrFilter,
                AlternativeEntryFamilyKind::BreakoutConfirmation,
                AlternativeEntryFamilyKind::PullbackRetest,
            ],
            confirm_bars: vec![1, 2, 3],
            min_spread_pct: vec![0.0, 0.001, 0.003],
            slope_lookback: vec![2, 4, 8],
            min_slope_pct: vec![0.0, 0.001, 0.003],
            roc_lookback: vec![2, 4, 8],
            min_roc_pct: vec![0.0, 0.002, 0.005],
            atr_period: vec![8, 14, 21],
            min_atr_pct: vec![0.0, 0.002],
            max_atr_pct: vec![0.05, 0.10],
            breakout_lookback: vec![8, 16, 32],
            breakout_buffer_atr: vec![0.0, 0.25, 0.5],
            pullback_wait_bars: vec![2, 4, 8],
            retest_tolerance_pct: vec![0.002, 0.005, 0.01],
            retest_confirmation_bars: vec![1, 2],
        }
    }

    pub fn candidates(
        self,
        grid: EmaGridParams,
    ) -> Result<Vec<AlternativeEmaGridCandidate>, String> {
        grid.validate()?;
        let dimensions = [
            self.confirm_bars.len(),
            self.min_spread_pct.len(),
            self.slope_lookback.len(),
            self.min_slope_pct.len(),
            self.roc_lookback.len(),
            self.min_roc_pct.len(),
            self.atr_period.len(),
            self.min_atr_pct.len(),
            self.max_atr_pct.len(),
            self.breakout_lookback.len(),
            self.breakout_buffer_atr.len(),
            self.pullback_wait_bars.len(),
            self.retest_tolerance_pct.len(),
            self.retest_confirmation_bars.len(),
        ];
        if self.families.is_empty() || dimensions.contains(&0) {
            return Err("alternative entry search dimensions cannot be empty".into());
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for family in self.families {
            let mut entries = Vec::new();
            match family {
                AlternativeEntryFamilyKind::EmaCrossConfirmation => {
                    for &confirm_bars in &self.confirm_bars {
                        for &min_spread_pct in &self.min_spread_pct {
                            entries.push(AlternativeEntryFamily::EmaCrossConfirmation {
                                confirm_bars,
                                min_spread_pct,
                            });
                        }
                    }
                }
                AlternativeEntryFamilyKind::SlopeRocConfirmation => {
                    for &slope_lookback in &self.slope_lookback {
                        for &min_slope_pct in &self.min_slope_pct {
                            for &roc_lookback in &self.roc_lookback {
                                for &min_roc_pct in &self.min_roc_pct {
                                    entries.push(AlternativeEntryFamily::SlopeRocConfirmation {
                                        slope_lookback,
                                        min_slope_pct,
                                        roc_lookback,
                                        min_roc_pct,
                                    });
                                }
                            }
                        }
                    }
                }
                AlternativeEntryFamilyKind::VolatilityAtrFilter => {
                    for &atr_period in &self.atr_period {
                        for &min_atr_pct in &self.min_atr_pct {
                            for &max_atr_pct in &self.max_atr_pct {
                                entries.push(AlternativeEntryFamily::VolatilityAtrFilter {
                                    atr_period,
                                    min_atr_pct,
                                    max_atr_pct,
                                });
                            }
                        }
                    }
                }
                AlternativeEntryFamilyKind::BreakoutConfirmation => {
                    for &lookback in &self.breakout_lookback {
                        for &buffer_atr in &self.breakout_buffer_atr {
                            entries.push(AlternativeEntryFamily::BreakoutConfirmation {
                                lookback,
                                buffer_atr,
                            });
                        }
                    }
                }
                AlternativeEntryFamilyKind::PullbackRetest => {
                    for &max_wait_bars in &self.pullback_wait_bars {
                        for &tolerance_pct in &self.retest_tolerance_pct {
                            for &confirmation_bars in &self.retest_confirmation_bars {
                                entries.push(AlternativeEntryFamily::PullbackRetest {
                                    max_wait_bars,
                                    tolerance_pct,
                                    confirmation_bars,
                                });
                            }
                        }
                    }
                }
            }
            for entry in entries {
                entry.validate()?;
                let candidate = AlternativeEmaGridCandidate { grid, entry };
                let key = format!("{candidate:?}");
                if seen.insert(key) {
                    out.push(candidate);
                }
            }
        }
        if out.is_empty() {
            return Err("alternative entry search produced no valid candidates".into());
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
struct OpenGrid {
    entry_ts: i64,
    entry_price: f64,
    initial_qty: f64,
    qty: f64,
    entry_fee: f64,
    next_grid: usize,
    cross_down_handled: bool,
}

/// Causal replay of one alternative entry candidate over `score_start..end`.
/// The grid mechanics and costs match the existing EMA/grid research model.
pub fn run_alternative_ema_grid_backtest(
    candles: &[Bar],
    candidate: &AlternativeEmaGridCandidate,
    capital: f64,
    score_start: usize,
    score_end: usize,
) -> Result<BacktestResult, String> {
    candidate.grid.validate()?;
    candidate.entry.validate()?;
    if score_start < 1 || score_start >= score_end || score_end > candles.len() {
        return Err("invalid causal score range".into());
    }
    if !capital.is_finite() || capital <= 0.0 {
        return Err("capital must be finite and positive".into());
    }
    if candles
        .windows(2)
        .any(|pair| pair[1].ts <= pair[0].ts || !valid_completed_bar(&pair[0]))
        || candles.last().is_some_and(|bar| !valid_completed_bar(bar))
    {
        return Err("candles must be finite, valid OHLCV, and strictly chronological".into());
    }

    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    let fast = ema_series(&closes, candidate.grid.ema_fast);
    let slow = ema_series(&closes, candidate.grid.ema_slow);
    let atr_period = candidate_atr_period(candidate.entry);
    let atr = atr_series(candles, atr_period);
    let mut entry_state = EntryState::default();
    let mut pending_entry = false;
    let mut position: Option<OpenGrid> = None;
    let mut cash = capital;
    let mut trades = Vec::new();
    let mut engine = PaperOrderEngine::default();
    let slip = tr_data::BACKTEST_SLIPPAGE_BPS / 10_000.0;
    let fee_rate = tr_data::TAKER_FEE_RATE;
    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
    let mut peak_equity = capital;
    let mut max_drawdown: f64 = 0.0;

    for i in 0..score_end {
        let mut exit_occurred = false;
        if pending_entry && i >= score_start && position.is_none() {
            let fill = candles[i].open * (1.0 + slip);
            let unit_margin = fill * (1.0 / leverage + fee_rate);
            let qty =
                (cash * candidate.grid.allocation / unit_margin / tr_data::EXECUTION_QTY_STEP)
                    .floor()
                    * tr_data::EXECUTION_QTY_STEP;
            if qty > 0.0 {
                let entry_fee = fill * qty * fee_rate;
                cash -= fill * qty / leverage + entry_fee;
                engine.place_long_grid(
                    "BTCUSDT",
                    qty,
                    fill * (1.0 - candidate.grid.stop_loss_pct),
                    fill * (1.0 + candidate.grid.grid_spacing_pct),
                    candles[i].ts,
                );
                position = Some(OpenGrid {
                    entry_ts: candles[i].ts,
                    entry_price: fill,
                    initial_qty: qty,
                    qty,
                    entry_fee,
                    next_grid: 1,
                    cross_down_handled: false,
                });
            }
        }
        pending_entry = false;

        if let Some(open) = position.as_mut() {
            let stop = open.entry_price * (1.0 - candidate.grid.stop_loss_pct);
            if candles[i].low <= stop {
                let qty = open.qty;
                close_tranche(
                    open,
                    qty,
                    stop * (1.0 - slip),
                    candles[i].ts,
                    "STOP_LOSS",
                    fee_rate,
                    leverage,
                    &mut cash,
                    &mut trades,
                );
                engine.fill_stop(qty, stop * (1.0 - slip), candles[i].ts);
                exit_occurred = true;
            } else {
                while open.qty > 0.0 && open.next_grid <= candidate.grid.grid_count {
                    let target = open.entry_price
                        * (1.0 + candidate.grid.grid_spacing_pct * open.next_grid as f64);
                    if candles[i].high < target {
                        break;
                    }
                    let tranche = grid_tranche_qty(
                        open.initial_qty,
                        open.qty,
                        candidate.grid.grid_count,
                        open.next_grid == candidate.grid.grid_count,
                    );
                    if tranche <= 0.0 {
                        break;
                    }
                    close_tranche(
                        open,
                        tranche,
                        target * (1.0 - slip),
                        candles[i].ts,
                        "GRID_TP",
                        fee_rate,
                        leverage,
                        &mut cash,
                        &mut trades,
                    );
                    engine.fill_grid_partial(tranche, target * (1.0 - slip), candles[i].ts);
                    open.next_grid += 1;
                    exit_occurred = true;
                }

                if open.qty > 0.0 && ema_cross_down(&fast, &slow, i) && !open.cross_down_handled {
                    open.cross_down_handled = true;
                    let profitable = candles[i].close / open.entry_price - 1.0
                        >= candidate.grid.cross_down_take_profit_pct;
                    let qty = if profitable {
                        open.qty
                    } else {
                        grid_tranche_qty(
                            open.initial_qty,
                            open.qty,
                            candidate.grid.grid_count,
                            false,
                        )
                    };
                    if qty > 0.0 {
                        close_tranche(
                            open,
                            qty,
                            candles[i].close * (1.0 - slip),
                            candles[i].ts,
                            if profitable {
                                "EMA_CROSS_DOWN_TP"
                            } else {
                                "EMA_CROSS_DOWN_SL"
                            },
                            fee_rate,
                            leverage,
                            &mut cash,
                            &mut trades,
                        );
                        if profitable {
                            engine.fill_tp1(
                                qty,
                                candles[i].close * (1.0 - slip),
                                open.entry_price,
                                candles[i].ts,
                            );
                        } else {
                            engine.fill_grid_partial(
                                qty,
                                candles[i].close * (1.0 - slip),
                                candles[i].ts,
                            );
                        }
                        exit_occurred = true;
                    }
                }
            }
            if open.qty <= 0.0 {
                position = None;
            }
        }

        let current_equity = position.as_ref().map_or(cash, |open| {
            cash + open.qty * open.entry_price / leverage
                + open.qty * (candles[i].close - open.entry_price)
        });
        peak_equity = peak_equity.max(current_equity);
        if peak_equity > 0.0 {
            max_drawdown = max_drawdown.max((peak_equity - current_equity) / peak_equity * 100.0);
        }

        if !exit_occurred && position.is_none() && i >= score_start && i + 1 < score_end {
            pending_entry = entry_signal(
                &candidate.entry,
                i,
                candles,
                &fast,
                &slow,
                &atr,
                &mut entry_state,
            );
        }
    }

    if let Some(mut open) = position.take() {
        let last = candles[score_end - 1];
        let qty = open.qty;
        close_tranche(
            &mut open,
            qty,
            last.close * (1.0 - slip),
            last.ts,
            "END_OF_DATA",
            fee_rate,
            leverage,
            &mut cash,
            &mut trades,
        );
        engine.end_of_data(qty, last.close * (1.0 - slip), last.ts);
        peak_equity = peak_equity.max(cash);
        if peak_equity > 0.0 {
            max_drawdown = max_drawdown.max((peak_equity - cash) / peak_equity * 100.0);
        }
    }

    let wins = trades
        .iter()
        .filter(|trade: &&Trade| trade.net_pnl > 0.0)
        .count();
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
    Ok(BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 35,
        params: StrategyParams {
            entry_ema_fast: candidate.grid.ema_fast,
            entry_ema_slow: candidate.grid.ema_slow,
            ..Default::default()
        },
        total_return_pct: (cash / capital - 1.0) * 100.0,
        win_rate: if trades.is_empty() {
            0.0
        } else {
            wins as f64 / trades.len() as f64 * 100.0
        },
        profit_factor: if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else if gross_profit > 0.0 {
            99.9
        } else {
            0.0
        },
        max_drawdown,
        total_trades: trades.len(),
        sharpe: crate::backtest::sharpe_from_returns(&crate::backtest::campaign_returns(&trades)),
        ending_equity: cash,
        funding_pnl: 0.0,
        opportunity_count: 0,
        trades,
    })
}

#[derive(Debug, Default, Clone, Copy)]
struct EntryState {
    armed_at: Option<usize>,
    retest_at: Option<usize>,
}

fn candidate_atr_period(entry: AlternativeEntryFamily) -> usize {
    match entry {
        AlternativeEntryFamily::VolatilityAtrFilter { atr_period, .. } => atr_period,
        _ => 14,
    }
}

fn entry_signal(
    entry: &AlternativeEntryFamily,
    i: usize,
    candles: &[Bar],
    fast: &[f64],
    slow: &[f64],
    atr: &[f64],
    state: &mut EntryState,
) -> bool {
    let cross_up = ema_cross_up(fast, slow, i);
    match *entry {
        AlternativeEntryFamily::EmaCrossConfirmation {
            confirm_bars,
            min_spread_pct,
        } => {
            if confirm_bars == 0 || i + 1 < confirm_bars {
                return false;
            }
            if !ema_cross_up(fast, slow, i + 1 - confirm_bars) {
                return false;
            }
            let spread = fast[i] / slow[i] - 1.0;
            spread >= min_spread_pct
                && (0..confirm_bars).all(|offset| fast[i - offset] > slow[i - offset])
        }
        AlternativeEntryFamily::SlopeRocConfirmation {
            slope_lookback,
            min_slope_pct,
            roc_lookback,
            min_roc_pct,
        } => {
            if !cross_up || i < slope_lookback.max(roc_lookback) {
                return false;
            }
            let slope = fast[i] / fast[i - slope_lookback] - 1.0;
            let roc = candles[i].close / candles[i - roc_lookback].close - 1.0;
            slope >= min_slope_pct && roc >= min_roc_pct
        }
        AlternativeEntryFamily::VolatilityAtrFilter {
            atr_period,
            min_atr_pct,
            max_atr_pct,
        } => {
            cross_up
                && i + 1 >= atr_period
                && atr[i].is_finite()
                && candles[i].close > 0.0
                && (min_atr_pct..=max_atr_pct).contains(&(atr[i] / candles[i].close))
        }
        AlternativeEntryFamily::BreakoutConfirmation {
            lookback,
            buffer_atr,
        } => {
            if !fast[i].is_finite() || !slow[i].is_finite() || i < lookback || fast[i] <= slow[i] {
                return false;
            }
            let prior_high = candles[i - lookback..i]
                .iter()
                .map(|bar| bar.high)
                .fold(f64::NEG_INFINITY, f64::max);
            candles[i].close > prior_high + buffer_atr * atr[i]
        }
        AlternativeEntryFamily::PullbackRetest {
            max_wait_bars,
            tolerance_pct,
            confirmation_bars,
        } => {
            if cross_up {
                state.armed_at = Some(i);
                state.retest_at = None;
                return false;
            }
            let Some(armed_at) = state.armed_at else {
                return false;
            };
            if i.saturating_sub(armed_at) > max_wait_bars || fast[i] <= slow[i] {
                state.armed_at = None;
                state.retest_at = None;
                return false;
            }
            let touched_fast = candles[i].low <= fast[i] * (1.0 + tolerance_pct)
                && candles[i].low >= fast[i] * (1.0 - tolerance_pct);
            if touched_fast {
                state.retest_at = Some(i);
            }
            let Some(retest_at) = state.retest_at else {
                return false;
            };
            let confirmed = i >= retest_at + confirmation_bars - 1
                && (0..confirmation_bars)
                    .all(|offset| candles[i - offset].close > fast[i - offset]);
            if confirmed {
                state.armed_at = None;
                state.retest_at = None;
                return true;
            }
            false
        }
    }
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut output = Vec::with_capacity(values.len());
    let mut value = values[0];
    for &current in values {
        value = alpha * current + (1.0 - alpha) * value;
        output.push(value);
    }
    output
}

fn atr_series(candles: &[Bar], period: usize) -> Vec<f64> {
    let mut output = Vec::with_capacity(candles.len());
    let mut rolling = Vec::with_capacity(period);
    for (i, candle) in candles.iter().enumerate() {
        let previous_close = i
            .checked_sub(1)
            .map_or(candle.close, |index| candles[index].close);
        let true_range = (candle.high - candle.low)
            .max((candle.high - previous_close).abs())
            .max((candle.low - previous_close).abs());
        rolling.push(true_range);
        if rolling.len() > period {
            rolling.remove(0);
        }
        output.push(rolling.iter().sum::<f64>() / rolling.len() as f64);
    }
    output
}

fn ema_cross_up(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] <= slow[i - 1] && fast[i] > slow[i]
}

fn ema_cross_down(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] >= slow[i - 1] && fast[i] < slow[i]
}

#[allow(clippy::too_many_arguments)]
fn valid_completed_bar(bar: &Bar) -> bool {
    bar.open.is_finite()
        && bar.high.is_finite()
        && bar.low.is_finite()
        && bar.close.is_finite()
        && bar.volume.is_finite()
        && bar.open > 0.0
        && bar.high > 0.0
        && bar.low > 0.0
        && bar.close > 0.0
        && bar.volume >= 0.0
        && bar.high >= bar.low
        && bar.high >= bar.open
        && bar.high >= bar.close
        && bar.low <= bar.open
        && bar.low <= bar.close
}

fn grid_tranche_qty(
    initial_qty: f64,
    remaining_qty: f64,
    grid_count: usize,
    is_final_level: bool,
) -> f64 {
    if remaining_qty <= 0.0 || !remaining_qty.is_finite() {
        return 0.0;
    }
    if is_final_level {
        return remaining_qty;
    }
    let raw = (initial_qty / grid_count.max(1) as f64 / tr_data::EXECUTION_QTY_STEP).floor()
        * tr_data::EXECUTION_QTY_STEP;
    if raw <= 0.0 {
        tr_data::EXECUTION_QTY_STEP.min(remaining_qty)
    } else {
        raw.min(remaining_qty)
    }
}

#[allow(clippy::too_many_arguments)]
fn close_tranche(
    open: &mut OpenGrid,
    qty: f64,
    exit_price: f64,
    exit_ts: i64,
    reason: &str,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    trades: &mut Vec<Trade>,
) {
    let actual_qty = qty.min(open.qty);
    if actual_qty <= 0.0 {
        return;
    }
    let entry_fee = open.entry_fee * actual_qty / open.initial_qty;
    let exit_fee = exit_price * actual_qty * fee_rate;
    let gross = (exit_price - open.entry_price) * actual_qty;
    let released = open.entry_price * actual_qty / leverage;
    *cash += released + gross - exit_fee;
    open.qty -= actual_qty;
    trades.push(Trade {
        entry_time: open.entry_ts.to_string(),
        exit_time: exit_ts.to_string(),
        entry_price: open.entry_price,
        exit_price,
        qty: actual_qty,
        gross_pnl: gross,
        costs: entry_fee + exit_fee,
        net_pnl: gross - entry_fee - exit_fee,
        return_pct: if released > 0.0 {
            (gross - entry_fee - exit_fee) / released * 100.0
        } else {
            0.0
        },
        reason: reason.into(),
        strategy_snapshot: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(closes: &[f64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, close)| {
                Bar::new(
                    1_700_000_000 + i as i64 * 2100,
                    *close,
                    *close + 0.5,
                    *close - 0.5,
                    *close,
                    1.0,
                )
            })
            .collect()
    }

    fn grid() -> EmaGridParams {
        EmaGridParams {
            ema_fast: 2,
            ema_slow: 5,
            grid_count: 2,
            grid_spacing_pct: 0.01,
            allocation: 0.5,
            stop_loss_pct: 0.02,
            cross_down_take_profit_pct: 0.0,
        }
    }

    #[test]
    fn candidate_generation_is_bounded_and_covers_all_families() {
        let space = AlternativeEntrySearchSpace {
            families: vec![
                AlternativeEntryFamilyKind::EmaCrossConfirmation,
                AlternativeEntryFamilyKind::SlopeRocConfirmation,
                AlternativeEntryFamilyKind::VolatilityAtrFilter,
                AlternativeEntryFamilyKind::BreakoutConfirmation,
                AlternativeEntryFamilyKind::PullbackRetest,
            ],
            confirm_bars: vec![1],
            min_spread_pct: vec![0.0],
            slope_lookback: vec![2],
            min_slope_pct: vec![0.0],
            roc_lookback: vec![2],
            min_roc_pct: vec![0.0],
            atr_period: vec![3],
            min_atr_pct: vec![0.0],
            max_atr_pct: vec![0.1],
            breakout_lookback: vec![3],
            breakout_buffer_atr: vec![0.0],
            pullback_wait_bars: vec![3],
            retest_tolerance_pct: vec![0.01],
            retest_confirmation_bars: vec![1],
        };
        let candidates = space.candidates(grid()).unwrap();
        assert_eq!(candidates.len(), 5);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.entry.validate().is_ok())
        );
        assert!(
            candidates
                .iter()
                .map(|candidate| candidate.entry.kind())
                .collect::<HashSet<_>>()
                .len()
                == 5
        );
    }

    #[test]
    fn alternative_replay_is_causal_and_uses_next_candle_open() {
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 105.0, 104.0, 106.0, 107.0,
        ]);
        let candidate = AlternativeEmaGridCandidate {
            grid: grid(),
            entry: AlternativeEntryFamily::EmaCrossConfirmation {
                confirm_bars: 1,
                min_spread_pct: 0.0,
            },
        };
        let mut mutated = source.clone();
        for bar in mutated.iter_mut().skip(7) {
            bar.open = 10_000.0;
            bar.high = 10_001.0;
            bar.low = 9_999.0;
            bar.close = 10_000.0;
        }
        let original =
            run_alternative_ema_grid_backtest(&source, &candidate, 10_000.0, 1, 7).unwrap();
        let changed =
            run_alternative_ema_grid_backtest(&mutated, &candidate, 10_000.0, 1, 7).unwrap();
        assert_eq!(
            original.ending_equity.to_bits(),
            changed.ending_equity.to_bits()
        );
        if let Some(trade) = original.trades.first() {
            let entry_index = source
                .iter()
                .position(|bar| bar.ts.to_string() == trade.entry_time)
                .unwrap();
            assert!(entry_index > 0);
        }
    }

    #[test]
    fn pullback_retest_requires_a_causal_retest_and_confirmation() {
        let source = bars(&[
            100.0, 99.0, 98.0, 99.0, 103.0, 102.0, 101.0, 103.0, 105.0, 106.0,
        ]);
        let candidate = AlternativeEmaGridCandidate {
            grid: grid(),
            entry: AlternativeEntryFamily::PullbackRetest {
                max_wait_bars: 4,
                tolerance_pct: 0.02,
                confirmation_bars: 1,
            },
        };
        let result =
            run_alternative_ema_grid_backtest(&source, &candidate, 10_000.0, 1, source.len())
                .unwrap();
        assert!(
            result
                .trades
                .iter()
                .all(|trade| trade.entry_time.parse::<i64>().unwrap() > source[0].ts)
        );
    }

    #[test]
    fn ema_cross_confirmation_supports_multi_bar_confirmations() {
        let source = bars(&[100.0, 99.0, 98.0, 102.0, 104.0, 106.0, 108.0, 110.0]);
        for confirm_bars in [2_usize, 3_usize] {
            let candidate = AlternativeEmaGridCandidate {
                grid: grid(),
                entry: AlternativeEntryFamily::EmaCrossConfirmation {
                    confirm_bars,
                    min_spread_pct: 0.0,
                },
            };
            let result =
                run_alternative_ema_grid_backtest(&source, &candidate, 10_000.0, 1, source.len())
                    .unwrap();
            assert!(
                !result.trades.is_empty(),
                "confirm_bars={confirm_bars} must trigger an entry after sustained cross"
            );
        }
    }

    #[test]
    fn grid_tranche_rounding_handles_small_qty_and_rejects_nonfinite_bars() {
        let mut bad = bars(&[100.0, 101.0, 102.0]);
        bad[1].high = f64::INFINITY;
        let candidate = AlternativeEmaGridCandidate {
            grid: grid(),
            entry: AlternativeEntryFamily::EmaCrossConfirmation {
                confirm_bars: 1,
                min_spread_pct: 0.0,
            },
        };
        assert!(run_alternative_ema_grid_backtest(&bad, &candidate, 10_000.0, 1, 3).is_err());

        // Small qty (< grid_count * EXECUTION_QTY_STEP) must not floor to 0.0
        assert!((grid_tranche_qty(0.005, 0.005, 8, false) - 0.001).abs() < 1e-12);
        // Final grid level assigns full remainder
        assert!((grid_tranche_qty(0.010, 0.004, 3, true) - 0.004).abs() < 1e-12);
    }
}
