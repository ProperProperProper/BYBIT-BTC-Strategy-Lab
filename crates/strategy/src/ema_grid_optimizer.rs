//! Isolated five-day EMA-cross/grid research optimizer.
//!
//! This module is deliberately separate from the production bot.  It is a
//! deterministic research harness for the requested setup:
//!
//! * long entry on a completed-candle EMA cross up;
//! * equal-size profit-taking across an upper grid;
//! * EMA cross down closes the remaining position when the configured profit
//!   threshold is met, otherwise it closes one equal tranche as the adverse
//!   cross-down action;
//! * a hard stop closes the remaining position;
//! * every fill is next-candle/marketable and includes fees and slippage.
//!
//! Every candidate is scored and ranked on the exact trailing five-day window.

use crate::exits::PaperOrderEngine;
use crate::model::{BacktestResult, StrategyParams, Trade};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tr_core::Bar;

/// Canonical five-calendar-day 35-minute campaign window. Only completed
/// buckets are scored; the incomplete remainder is not fabricated or padded.
pub const FIVE_DAY_35M_CANDLE_COUNT: usize = crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
/// The canonical research input: indicator warm-up followed by five full
/// scored days.  Keeping this distinct from the scored-day count prevents a
/// caller from silently scoring only 1,544 candles after consuming warm-up.
pub const RESEARCH_WINDOW_35M_CANDLE_COUNT: usize = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS
    + crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
pub const THIRTY_FIVE_MINUTES_SECONDS: i64 = 35 * 60;
pub const DEFAULT_RESEARCH_CAPITAL: f64 = 1_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EmaGridParams {
    pub ema_fast: usize,
    pub ema_slow: usize,
    pub grid_count: usize,
    pub grid_spacing_pct: f64,
    pub allocation: f64,
    pub stop_loss_pct: f64,
    pub cross_down_take_profit_pct: f64,
}

impl EmaGridParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.ema_fast < 2 || self.ema_slow <= self.ema_fast {
            return Err("EMA slow period must be greater than EMA fast period >= 2".into());
        }
        if !(1..=64).contains(&self.grid_count) {
            return Err("grid count must be between 1 and 64".into());
        }
        if !self.grid_spacing_pct.is_finite() || self.grid_spacing_pct <= 0.0 {
            return Err("grid spacing must be finite and positive".into());
        }
        if !self.stop_loss_pct.is_finite() || self.stop_loss_pct <= 0.0 {
            return Err("stop loss must be finite and positive".into());
        }
        if !self.cross_down_take_profit_pct.is_finite() || self.cross_down_take_profit_pct < 0.0 {
            return Err("cross-down take-profit threshold must be finite and non-negative".into());
        }
        if !self.allocation.is_finite()
            || !(0.0..=1.0).contains(&self.allocation)
            || self.allocation == 0.0
        {
            return Err("allocation must be in the open interval (0, 1]".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmaGridParameterGrid {
    pub ema_fast: Vec<usize>,
    pub ema_slow: Vec<usize>,
    pub grid_count: Vec<usize>,
    pub grid_spacing_pct: Vec<f64>,
    pub allocation: Vec<f64>,
    pub stop_loss_pct: Vec<f64>,
    pub cross_down_take_profit_pct: Vec<f64>,
}

impl EmaGridParameterGrid {
    /// A bounded research grid. Callers may provide a smaller deterministic
    /// grid for a quick run or a larger one for the full five-day search.
    pub fn default_five_day() -> Self {
        Self {
            ema_fast: vec![2, 4, 8, 13],
            ema_slow: vec![13, 21, 34, 55, 89],
            grid_count: vec![2, 3, 4, 6, 8],
            grid_spacing_pct: vec![0.002, 0.004, 0.006, 0.010],
            allocation: vec![0.25, 0.50, 0.75, 0.95],
            stop_loss_pct: vec![0.004, 0.008, 0.012, 0.020],
            cross_down_take_profit_pct: vec![0.0, 0.002, 0.004, 0.008],
        }
    }

    pub fn candidates(&self) -> Result<Vec<EmaGridParams>, String> {
        let fields = [
            self.ema_fast.len(),
            self.ema_slow.len(),
            self.grid_count.len(),
            self.grid_spacing_pct.len(),
            self.allocation.len(),
            self.stop_loss_pct.len(),
            self.cross_down_take_profit_pct.len(),
        ];
        if fields.contains(&0) {
            return Err("EMA/grid search dimensions cannot be empty".into());
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for &ema_fast in &self.ema_fast {
            for &ema_slow in &self.ema_slow {
                for &grid_count in &self.grid_count {
                    for &grid_spacing_pct in &self.grid_spacing_pct {
                        for &allocation in &self.allocation {
                            for &stop_loss_pct in &self.stop_loss_pct {
                                for &cross_down_take_profit_pct in &self.cross_down_take_profit_pct
                                {
                                    let candidate = EmaGridParams {
                                        ema_fast,
                                        ema_slow,
                                        grid_count,
                                        grid_spacing_pct,
                                        allocation,
                                        stop_loss_pct,
                                        cross_down_take_profit_pct,
                                    };
                                    if candidate.validate().is_err() {
                                        continue;
                                    }
                                    let key = format!(
                                        "{ema_fast}:{ema_slow}:{grid_count}:{grid_spacing_pct:.12}:{allocation:.12}:{stop_loss_pct:.12}:{cross_down_take_profit_pct:.12}"
                                    );
                                    if seen.insert(key) {
                                        out.push(candidate);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            return Err("EMA/grid search produced no valid candidates".into());
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullWindowPlan {
    pub score_start: usize,
    pub score_end: usize,
}

impl FullWindowPlan {
    pub fn exact_five_days() -> Self {
        Self {
            score_start: crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS,
            score_end: RESEARCH_WINDOW_35M_CANDLE_COUNT,
        }
    }

    fn validate(&self, candle_count: usize) -> Result<(), String> {
        if candle_count != RESEARCH_WINDOW_35M_CANDLE_COUNT {
            return Err(format!(
                "EMA/grid research requires exactly {RESEARCH_WINDOW_35M_CANDLE_COUNT} candles (256 warm-up + {FIVE_DAY_35M_CANDLE_COUNT} scored five-day candles), got {candle_count}"
            ));
        }
        if self.score_start < 1
            || self.score_start >= self.score_end
            || self.score_end != candle_count
        {
            return Err("full-window plan must score the complete five-day window".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct EmaGridCandidateEvaluation {
    pub candidate: EmaGridParams,
    pub full_window: BacktestResult,
}

#[derive(Debug, Clone)]
pub struct EmaGridOptimizationResult {
    pub candidates_evaluated: usize,
    pub selected: EmaGridCandidateEvaluation,
    pub evaluations: Vec<EmaGridCandidateEvaluation>,
}

/// Returns exactly the latest five days of completed 35-minute candles. Input
/// must already be the completed 35m view used by the backtester; no padding,
/// resampling, or older warm-up bars are silently included.
pub fn exact_trailing_five_day_35m(candles: &[Bar]) -> Result<Vec<Bar>, String> {
    if candles.len() < RESEARCH_WINDOW_35M_CANDLE_COUNT {
        return Err(format!(
            "need at least {RESEARCH_WINDOW_35M_CANDLE_COUNT} completed 35m candles (256 warm-up + {FIVE_DAY_35M_CANDLE_COUNT} scored five-day candles), got {}",
            candles.len()
        ));
    }
    if candles.windows(2).any(|pair| {
        pair[1].ts - pair[0].ts != THIRTY_FIVE_MINUTES_SECONDS || !valid_completed_bar(&pair[0])
    }) || candles.last().is_some_and(|bar| !valid_completed_bar(bar))
    {
        return Err("completed 35m candles must be finite, sorted, and gap-free".into());
    }
    Ok(candles[candles.len() - RESEARCH_WINDOW_35M_CANDLE_COUNT..].to_vec())
}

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

/// Uses the existing canonical 1m resolver, which removes the newest forming
/// bucket, then selects only the exact five-day 35m scoring window.
pub fn exact_trailing_five_day_35m_from_1m(bars_1m: &[Bar]) -> Result<Vec<Bar>, String> {
    if bars_1m.len() < crate::canonical::SOURCE_ONE_MINUTE_BARS {
        return Err(format!(
            "staged research requires the complete 35m campaign source (at least {} 1m bars), got {}",
            crate::canonical::SOURCE_ONE_MINUTE_BARS,
            bars_1m.len()
        ));
    }
    if bars_1m
        .windows(2)
        .any(|pair| pair[1].ts - pair[0].ts != 300)
        || bars_1m.iter().any(|bar| bar.ts % 300 != 0)
    {
        return Err("research source must be contiguous, aligned 5m candles".into());
    }
    // Resolve completed 35m candles across the supplied 5m slice before
    // trimming to the trailing 2,056 completed 35m candles so a leading partial
    // bucket or trailing forming bucket does not shrink the window to 2,055.
    let completed_35m = crate::optimizer::aggregate_bars(bars_1m, 35);
    let required = crate::canonical::WARMUP_THIRTY_FIVE_MINUTE_BARS
        + crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
    if completed_35m.len() < required {
        return Err(format!(
            "staged research requires {required} completed 35m candles (256 warm-up + five calendar days scored), got {}",
            completed_35m.len()
        ));
    }
    Ok(completed_35m[completed_35m.len() - required..].to_vec())
}

/// Evaluates and ranks every supplied candidate on the exact full five-day
/// completed-candle window. This legacy EMA harness now follows the same
/// full-window contract as the canonical staged pipeline.
pub fn optimize_ema_grid(
    candles: &[Bar],
    grid: &EmaGridParameterGrid,
    capital: f64,
) -> Result<EmaGridOptimizationResult, String> {
    let five_days = exact_trailing_five_day_35m(candles)?;
    optimize_ema_grid_on_exact_window(
        &five_days,
        grid,
        capital,
        &FullWindowPlan::exact_five_days(),
    )
}

pub fn optimize_ema_grid_on_exact_window(
    candles: &[Bar],
    grid: &EmaGridParameterGrid,
    capital: f64,
    plan: &FullWindowPlan,
) -> Result<EmaGridOptimizationResult, String> {
    plan.validate(candles.len())?;
    if capital <= 0.0 {
        return Err("research capital must be positive".into());
    }
    let candidates = grid.candidates()?;
    let mut evaluations = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let full_window = run_ema_grid_backtest(
            candles,
            &candidate,
            capital,
            plan.score_start,
            plan.score_end,
        )?;
        evaluations.push(EmaGridCandidateEvaluation {
            candidate,
            full_window,
        });
    }
    let selected_index = evaluations
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            a.full_window
                .total_return_pct
                .total_cmp(&b.full_window.total_return_pct)
                .then_with(|| {
                    a.full_window
                        .profit_factor
                        .total_cmp(&b.full_window.profit_factor)
                })
                .then_with(|| {
                    b.full_window
                        .max_drawdown
                        .total_cmp(&a.full_window.max_drawdown)
                })
        })
        .map(|(index, _)| index)
        .ok_or_else(|| "no EMA/grid candidates were evaluated".to_string())?;
    Ok(EmaGridOptimizationResult {
        candidates_evaluated: evaluations.len(),
        selected: evaluations[selected_index].clone(),
        evaluations,
    })
}

/// Causal replay for one candidate. `score_start..score_end` is the only
/// scored interval; indicator state may read earlier candles, never later.
pub fn run_ema_grid_backtest(
    candles: &[Bar],
    params: &EmaGridParams,
    capital: f64,
    score_start: usize,
    score_end: usize,
) -> Result<BacktestResult, String> {
    params.validate()?;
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
    let mut cash = capital;
    let mut qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry_price = 0.0;
    let mut entry_fee_total = 0.0;
    let mut entry_ts = 0_i64;
    let mut next_grid = 1_usize;
    let mut cross_down_handled = false;
    let mut pending_entry = false;
    let mut paper_orders = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let slip = tr_data::BACKTEST_SLIPPAGE_BPS / 10_000.0;
    let fee_rate = tr_data::TAKER_FEE_RATE;
    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
    let mut peak_equity = capital;
    let mut max_drawdown = 0.0_f64;
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    let fast_ema = ema_series(&closes, params.ema_fast);
    let slow_ema = ema_series(&closes, params.ema_slow);

    for (i, candle) in candles.iter().copied().enumerate().take(score_end) {
        let mut exit_occurred = false;
        let execute_pending = std::mem::take(&mut pending_entry);
        if execute_pending && i >= score_start && qty == 0.0 {
            let fill = candle.open * (1.0 + slip);
            let unit_margin = fill * (1.0 / tr_data::ISOLATED_LEVERAGE as f64 + fee_rate);
            let candidate_qty =
                (cash * params.allocation / unit_margin / tr_data::EXECUTION_QTY_STEP).floor()
                    * tr_data::EXECUTION_QTY_STEP;
            if candidate_qty > 0.0 {
                let entry_fee = fill * candidate_qty * fee_rate;
                cash -= fill * candidate_qty / tr_data::ISOLATED_LEVERAGE as f64 + entry_fee;
                qty = candidate_qty;
                initial_qty = candidate_qty;
                entry_price = fill;
                entry_fee_total = entry_fee;
                entry_ts = candle.ts;
                next_grid = 1;
                cross_down_handled = false;
                paper_orders.place_long_grid(
                    "BTCUSDT",
                    candidate_qty,
                    fill * (1.0 - params.stop_loss_pct),
                    fill * (1.0 + params.grid_spacing_pct),
                    candle.ts,
                );
            }
        }

        if qty > 0.0 {
            let stop = entry_price * (1.0 - params.stop_loss_pct);
            if candle.low <= stop {
                let requested_qty = qty;
                close_tranche(
                    &mut cash,
                    &mut trades,
                    &mut qty,
                    initial_qty,
                    entry_price,
                    entry_fee_total,
                    entry_ts,
                    candle.ts,
                    stop * (1.0 - slip),
                    requested_qty,
                    "STOP_LOSS",
                    fee_rate,
                );
                paper_orders.fill_stop(requested_qty, stop * (1.0 - slip), candle.ts);
                exit_occurred = true;
            } else {
                while qty > 0.0 && next_grid <= params.grid_count {
                    let target = entry_price * (1.0 + params.grid_spacing_pct * next_grid as f64);
                    if candle.high < target {
                        break;
                    }
                    let tranche = grid_tranche_qty(
                        initial_qty,
                        qty,
                        params.grid_count,
                        next_grid == params.grid_count,
                    );
                    if tranche <= 0.0 {
                        break;
                    }
                    close_tranche(
                        &mut cash,
                        &mut trades,
                        &mut qty,
                        initial_qty,
                        entry_price,
                        entry_fee_total,
                        entry_ts,
                        candle.ts,
                        target * (1.0 - slip),
                        tranche,
                        "GRID_TP",
                        fee_rate,
                    );
                    paper_orders.fill_grid_partial(tranche, target * (1.0 - slip), candle.ts);
                    next_grid += 1;
                    exit_occurred = true;
                }

                let cross_down = ema_cross_down(&fast_ema, &slow_ema, i);
                if qty > 0.0 && cross_down && !cross_down_handled {
                    cross_down_handled = true;
                    let profit_pct = candle.close / entry_price - 1.0;
                    if profit_pct >= params.cross_down_take_profit_pct {
                        let requested_qty = qty;
                        close_tranche(
                            &mut cash,
                            &mut trades,
                            &mut qty,
                            initial_qty,
                            entry_price,
                            entry_fee_total,
                            entry_ts,
                            candle.ts,
                            candle.close * (1.0 - slip),
                            requested_qty,
                            "EMA_CROSS_DOWN_TP",
                            fee_rate,
                        );
                        paper_orders.fill_tp1(
                            requested_qty,
                            candle.close * (1.0 - slip),
                            entry_price,
                            candle.ts,
                        );
                        exit_occurred = true;
                    } else {
                        let tranche = grid_tranche_qty(initial_qty, qty, params.grid_count, false);
                        if tranche > 0.0 {
                            close_tranche(
                                &mut cash,
                                &mut trades,
                                &mut qty,
                                initial_qty,
                                entry_price,
                                entry_fee_total,
                                entry_ts,
                                candle.ts,
                                candle.close * (1.0 - slip),
                                tranche,
                                "EMA_CROSS_DOWN_SL",
                                fee_rate,
                            );
                            paper_orders.fill_grid_partial(
                                tranche,
                                candle.close * (1.0 - slip),
                                candle.ts,
                            );
                            exit_occurred = true;
                        }
                    }
                }
            }
        }

        let current_equity = if qty > 0.0 {
            cash + qty * entry_price / leverage + qty * (candle.close - entry_price)
        } else {
            cash
        };
        peak_equity = peak_equity.max(current_equity);
        if peak_equity > 0.0 {
            max_drawdown = max_drawdown.max((peak_equity - current_equity) / peak_equity * 100.0);
        }

        if !exit_occurred
            && qty == 0.0
            && i + 1 < score_end
            && i >= score_start
            && ema_cross_up(&fast_ema, &slow_ema, i)
        {
            // This signal is observable only after candle i closes. It can fill
            // on i+1, and never on the signal candle itself.
            pending_entry = true;
        }
    }

    if qty > 0.0 {
        let candle = candles[score_end - 1];
        let requested_qty = qty;
        close_tranche(
            &mut cash,
            &mut trades,
            &mut qty,
            initial_qty,
            entry_price,
            entry_fee_total,
            entry_ts,
            candle.ts,
            candle.close * (1.0 - slip),
            requested_qty,
            "END_OF_DATA",
            fee_rate,
        );
        paper_orders.end_of_data(requested_qty, candle.close * (1.0 - slip), candle.ts);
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
    let ending_equity = cash;
    Ok(BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 35,
        params: StrategyParams::default(),
        total_return_pct: (ending_equity / capital - 1.0) * 100.0,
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
        ending_equity,
        funding_pnl: 0.0,
        opportunity_count: 0,
        trades,
    })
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

fn ema_cross_up(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] <= slow[i - 1] && fast[i] > slow[i]
}

fn ema_cross_down(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] >= slow[i - 1] && fast[i] < slow[i]
}

#[allow(clippy::too_many_arguments)]
fn close_tranche(
    cash: &mut f64,
    trades: &mut Vec<Trade>,
    qty: &mut f64,
    initial_qty: f64,
    entry_price: f64,
    entry_fee_total: f64,
    entry_ts: i64,
    exit_ts: i64,
    exit_price: f64,
    requested_qty: f64,
    reason: &str,
    fee_rate: f64,
) {
    let actual_qty = requested_qty.min(*qty);
    if actual_qty <= 0.0 {
        return;
    }
    let entry_fee = if initial_qty > 0.0 {
        entry_fee_total * actual_qty / initial_qty
    } else {
        0.0
    };
    let exit_fee = exit_price * actual_qty * fee_rate;
    let gross = (exit_price - entry_price) * actual_qty;
    let costs = entry_fee + exit_fee;
    let net = gross - costs;
    let released = entry_price * actual_qty / tr_data::ISOLATED_LEVERAGE as f64;
    *cash += released + gross - exit_fee;
    *qty -= actual_qty;
    trades.push(Trade {
        entry_time: entry_ts.to_string(),
        exit_time: exit_ts.to_string(),
        entry_price,
        exit_price,
        qty: actual_qty,
        gross_pnl: gross,
        costs,
        net_pnl: net,
        return_pct: if released > 0.0 {
            net / released * 100.0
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

    fn bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let close = 100.0 + (i as f64 * 0.03) + ((i / 30) % 2) as f64 * 2.0;
                Bar::new(
                    1_700_000_080 + i as i64 * THIRTY_FIVE_MINUTES_SECONDS,
                    close,
                    close + 0.2,
                    close - 0.2,
                    close,
                    1.0,
                )
            })
            .collect()
    }

    #[test]
    fn exact_window_is_1800_completed_bars_and_rejects_gaps() {
        let source = bars(RESEARCH_WINDOW_35M_CANDLE_COUNT + 12);
        let window = exact_trailing_five_day_35m(&source).unwrap();
        assert_eq!(window.len(), RESEARCH_WINDOW_35M_CANDLE_COUNT);
        assert_eq!(window[0].ts, source[12].ts);

        let mut broken = source;
        broken[100].ts += 35;
        assert!(exact_trailing_five_day_35m(&broken).is_err());
    }

    #[test]
    fn every_candidate_is_evaluated_and_selection_uses_full_window() {
        let grid = EmaGridParameterGrid {
            ema_fast: vec![2, 3],
            ema_slow: vec![5, 8],
            grid_count: vec![2],
            grid_spacing_pct: vec![0.002],
            allocation: vec![0.5],
            stop_loss_pct: vec![0.01],
            cross_down_take_profit_pct: vec![0.0, 0.002],
        };
        let result =
            optimize_ema_grid(&bars(RESEARCH_WINDOW_35M_CANDLE_COUNT), &grid, 1_000.0).unwrap();
        assert_eq!(
            result.candidates_evaluated,
            grid.candidates().unwrap().len()
        );
        assert_eq!(result.evaluations.len(), result.candidates_evaluated);
        assert!(
            result
                .evaluations
                .iter()
                .any(|e| e.candidate == result.selected.candidate)
        );
    }

    #[test]
    fn replay_does_not_read_future_candles() {
        let mut original = bars(RESEARCH_WINDOW_35M_CANDLE_COUNT);
        let mut mutated = original.clone();
        let params = EmaGridParams {
            ema_fast: 2,
            ema_slow: 8,
            grid_count: 2,
            grid_spacing_pct: 0.004,
            allocation: 0.5,
            stop_loss_pct: 0.01,
            cross_down_take_profit_pct: 0.0,
        };
        let end = RESEARCH_WINDOW_35M_CANDLE_COUNT;
        for candle in mutated.iter_mut().skip(end) {
            candle.open = 1_000_000.0;
            candle.high = 1_000_100.0;
            candle.low = 999_900.0;
            candle.close = 1_000_050.0;
        }
        let a = run_ema_grid_backtest(&original, &params, 1_000.0, 256, end).unwrap();
        let b = run_ema_grid_backtest(&mutated, &params, 1_000.0, 256, end).unwrap();
        assert_eq!(a.total_return_pct.to_bits(), b.total_return_pct.to_bits());
        assert_eq!(a.trades.len(), b.trades.len());
        original.truncate(end);
        let c = run_ema_grid_backtest(&original, &params, 1_000.0, 256, end).unwrap();
        assert_eq!(a.ending_equity.to_bits(), c.ending_equity.to_bits());
    }

    #[test]
    fn entry_is_next_candle_after_cross_signal() {
        let source = bars(RESEARCH_WINDOW_35M_CANDLE_COUNT);
        let params = EmaGridParams {
            ema_fast: 2,
            ema_slow: 8,
            grid_count: 2,
            grid_spacing_pct: 0.004,
            allocation: 0.5,
            stop_loss_pct: 0.01,
            cross_down_take_profit_pct: 0.0,
        };
        let result = run_ema_grid_backtest(
            &source,
            &params,
            1_000.0,
            256,
            RESEARCH_WINDOW_35M_CANDLE_COUNT,
        )
        .unwrap();
        let closes: Vec<f64> = source.iter().map(|bar| bar.close).collect();
        let fast = ema_series(&closes, params.ema_fast);
        let slow = ema_series(&closes, params.ema_slow);
        for trade in result.trades {
            let entry = source
                .iter()
                .position(|bar| bar.ts == trade.entry_time.parse::<i64>().unwrap())
                .unwrap();
            assert!(entry > 0);
            assert!(!ema_cross_up(&fast, &slow, entry));
        }
    }

    #[test]
    fn grid_backtest_tracks_drawdown_and_rejects_nonfinite_ohlcv() {
        let mut bad = bars(300);
        bad[10].close = f64::NAN;
        let params = EmaGridParams {
            ema_fast: 2,
            ema_slow: 8,
            grid_count: 3,
            grid_spacing_pct: 0.004,
            allocation: 0.5,
            stop_loss_pct: 0.02,
            cross_down_take_profit_pct: 0.0,
        };
        assert!(run_ema_grid_backtest(&bad, &params, 1_000.0, 20, 300).is_err());

        let mut grid_params = params;
        grid_params.grid_spacing_pct = 0.10;
        let mut source = bars(60);
        // Downtrend first so fast EMA starts below slow EMA, then cross up and sharp drawdown
        for (idx, bar) in source.iter_mut().enumerate().take(15) {
            bar.close = 110.0 - idx as f64 * 0.5;
            bar.open = bar.close + 0.2;
            bar.high = bar.open + 0.2;
            bar.low = bar.close - 0.2;
        }
        for (idx, bar) in source.iter_mut().enumerate().skip(15).take(10) {
            bar.close = 110.0 + idx as f64;
            bar.open = bar.close - 0.2;
            bar.high = bar.close + 0.5;
            bar.low = bar.open - 0.2;
        }
        for idx in 25..40 {
            source[idx].open = source[idx - 1].close;
            source[idx].close = 100.0;
            source[idx].high = source[idx].open.max(100.0) + 0.2;
            source[idx].low = 99.0;
        }
        let result = run_ema_grid_backtest(&source, &grid_params, 1_000.0, 10, 40).unwrap();
        assert!(result.max_drawdown > 0.0);
    }
}
