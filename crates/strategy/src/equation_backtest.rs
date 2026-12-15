//! Causal replay for agent-proposed [`EquationRewrite`]s.
//!
//! An expression is evaluated only with candles at or before the completed
//! signal candle.  A positive entry value means enter and a positive exit
//! value means request an exit.  Entries are queued for the following candle;
//! the shared paper order engine and risk tracker own protective execution.

use crate::agents::{EquationExpr, EquationRewrite};
use crate::equation::EquationContext;
use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision,
    exit_fill_accounting_signed, long_stop_fill_price, long_trigger_fill_price,
    short_stop_fill_price, short_trigger_fill_price,
};
use crate::jepa::{FEATURE_COUNT, JepaFeatures, JepaRegime, features_at};
use crate::model::{BacktestResult, StrategyParams, Trade, TradeDirection};
use tr_core::Bar;

/// Evaluates an equation rewrite on completed candles and replays it through
/// the same single-position paper bracket used by the normal backtester.
///
/// `entry_long`/`entry_short` and `exit` are predicates represented by their
/// numeric value: finite values greater than zero are true.  The expression
/// at candle `i` can only queue an entry for candle `i + 1`, and lag/rolling
/// operators never inspect candles newer than `i`.
#[allow(clippy::too_many_arguments)]
pub fn run_equation_backtest(
    rewrite: &EquationRewrite,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<BacktestResult, String> {
    run_equation_backtest_range(
        rewrite,
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        0,
    )
}

/// Evaluates an equation rewrite on completed candles, trading and scoring
/// only from `score_start` onward while still allowing indicator/AST warmup
/// over earlier candles.
#[allow(clippy::too_many_arguments)]
pub fn run_equation_backtest_range(
    rewrite: &EquationRewrite,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
) -> Result<BacktestResult, String> {
    rewrite.validate()?;
    if candles.len() < 2
        || score_start >= candles.len()
        || !capital.is_finite()
        || capital <= 0.0
        || !allocation.is_finite()
        || !(0.0..=1.0).contains(&allocation)
        || !slippage_bps.is_finite()
        || slippage_bps < 0.0
        || !commission.is_finite()
        || commission < 0.0
    {
        return Err(
            "equation replay requires candles, valid score_start, finite positive capital, bounded allocation, and finite non-negative slippage/commission"
                .into(),
        );
    }
    let mut cash = capital;
    let mut qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry = 0.0;
    let mut entry_fee = 0.0;
    let mut entry_ts = 0_i64;
    let mut tracker: Option<RiskTracker> = None;
    let mut pending = false;
    let mut engine = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let mut peak_equity = capital;
    let mut max_drawdown = 0.0_f64;
    let slip = slippage_bps.max(0.0) / 10_000.0;
    let fee_rate = if commission > 0.0 {
        commission
    } else {
        tr_data::TAKER_FEE_RATE
    };
    let is_short = params.direction == TradeDirection::Short;
    let feature_history = candles
        .iter()
        .enumerate()
        .map(|(index, _)| {
            features_at(candles, index).unwrap_or(JepaFeatures {
                values: [0.0; FEATURE_COUNT],
                regime: JepaRegime::Unknown,
            })
        })
        .collect::<Vec<_>>();
    let context = EquationContext::new(&feature_history, candles)?;
    let equation_warmup = expression_history(&rewrite.entry_long)
        .max(rewrite.entry_short.as_ref().map_or(0, expression_history))
        .max(expression_history(&rewrite.exit));

    for (i, candle) in candles.iter().enumerate() {
        let execute = pending;
        pending = false;
        let mut exit_occurred = false;

        if qty > 0.0 {
            let t = tracker.as_mut().expect("position has risk tracker");
            t.update_extreme(candle.close);
            let probes = if is_short {
                [candle.high, candle.low]
            } else {
                [candle.low, candle.high]
            };
            let risk = probes
                .into_iter()
                .find_map(|p| t.evaluate_intrabar_exit(p).map(|r| (r, p)));
            let (risk_reason, risk_price) = risk.map_or((None, None), |(reason, price)| {
                (Some(reason), Some(t.executable_exit_price(reason, price)))
            });
            let equation_exit = i + 1 >= equation_warmup
                && context
                    .evaluate_at_completed(&rewrite.exit, i)?
                    .is_sign_positive();
            let action = adaptive_exit_decision(AdaptiveExitInput {
                entry_price: entry,
                current_price: risk_price.unwrap_or(candle.close),
                qty,
                initial_qty,
                exit_stage: 0,
                bar_time: candle.ts,
                last_exit_bar_time: None,
                risk_reason,
                strategy_exit: equation_exit,
                reversal: false,
            });
            // The shared policy intentionally ignores strategy exits, so an
            // equation exit is translated into the same reduce-only stop path
            // after risk evaluation. This keeps accounting and OCO events
            // identical while allowing the rewrite to control timing.
            let reason = match action {
                AdaptiveExitAction::Full { reason } => Some(reason),
                AdaptiveExitAction::Hold if equation_exit => Some("INVALIDATION"),
                AdaptiveExitAction::Hold => None,
            };
            if let Some(reason) = reason {
                let base = risk_price.unwrap_or(candle.close);
                if reason == "TAKE_PROFIT" {
                    engine.fill_tp1_signed(params.direction, qty, base, entry, candle.ts);
                } else {
                    engine.fill_stop(qty, base, candle.ts);
                }
                let exit_price = if reason == "STOP_LOSS" {
                    if is_short {
                        short_stop_fill_price(base, candle.high, slippage_bps)
                    } else {
                        long_stop_fill_price(base, candle.low, slippage_bps)
                    }
                } else if reason == "TAKE_PROFIT" {
                    if is_short {
                        short_trigger_fill_price(base, slippage_bps)
                    } else {
                        long_trigger_fill_price(base, slippage_bps)
                    }
                } else if is_short {
                    base * (1.0 + slip)
                } else {
                    base * (1.0 - slip)
                };
                let exit_fee = exit_price * qty * fee_rate;
                let (gross, costs, net, released, _) = exit_fill_accounting_signed(
                    params.direction,
                    entry,
                    exit_price,
                    qty,
                    initial_qty,
                    entry_fee,
                    exit_fee,
                    tr_data::ISOLATED_LEVERAGE as f64,
                );
                cash += released + gross - exit_fee;
                trades.push(Trade {
                    entry_time: entry_ts.to_string(),
                    exit_time: candle.ts.to_string(),
                    entry_price: entry,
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
                    reason: reason.into(),
                    strategy_snapshot: None,
                });
                qty = 0.0;
                initial_qty = 0.0;
                entry = 0.0;
                entry_fee = 0.0;
                tracker = None;
                exit_occurred = true;
            }
        }

        if qty == 0.0 && execute && i > 0 && i >= score_start {
            let fill = if is_short {
                candle.open * (1.0 - slip)
            } else {
                candle.open * (1.0 + slip)
            };
            let unit = fill * (1.0 / tr_data::ISOLATED_LEVERAGE as f64 + fee_rate);
            let next_qty = if unit > 0.0 {
                (cash * allocation / unit / tr_data::EXECUTION_QTY_STEP).floor()
                    * tr_data::EXECUTION_QTY_STEP
            } else {
                0.0
            };
            if next_qty > 0.0 {
                let fee = fill * next_qty * fee_rate;
                cash -= fill * next_qty / tr_data::ISOLATED_LEVERAGE as f64 + fee;
                qty = next_qty;
                initial_qty = next_qty;
                entry = fill;
                entry_fee = fee;
                entry_ts = candle.ts;
                let risk_params = params.clone();
                tracker = Some(RiskTracker::new_signed(
                    params.direction,
                    symbol.to_string(),
                    fill,
                    next_qty,
                    risk_params,
                ));
                engine.place_signed(
                    params.direction,
                    symbol,
                    fill,
                    next_qty,
                    tracker.as_ref().unwrap().entry_atr,
                    Some(params.take_profit_pct),
                    candle.ts,
                );
            }
        }

        if !exit_occurred && qty == 0.0 && i >= score_start && i + 1 < candles.len() {
            let entry_expr = if is_short {
                rewrite.entry_short.as_ref().unwrap_or(&rewrite.entry_long)
            } else {
                &rewrite.entry_long
            };
            if i + 1 >= equation_warmup
                && context
                    .evaluate_at_completed(entry_expr, i)?
                    .is_sign_positive()
            {
                pending = true;
            }
        }

        // Mark the account at every completed candle.  Cash excludes the
        // isolated margin while a position is open, so add that margin back
        // and mark the unrealised PnL before measuring drawdown.
        let equity = marked_equity(cash, qty, entry, candle.close, is_short);
        peak_equity = peak_equity.max(equity);
        if peak_equity > 0.0 {
            max_drawdown = max_drawdown.max((peak_equity - equity) / peak_equity * 100.0);
        }
    }
    if qty > 0.0 {
        let last = candles.last().expect("non-empty candles");
        engine.end_of_data(qty, last.close, last.ts);
        let exit_price = if is_short {
            last.close * (1.0 + slip)
        } else {
            last.close * (1.0 - slip)
        };
        let exit_fee = exit_price * qty * fee_rate;
        let (gross, costs, net, released, _) = exit_fill_accounting_signed(
            params.direction,
            entry,
            exit_price,
            qty,
            initial_qty,
            entry_fee,
            exit_fee,
            tr_data::ISOLATED_LEVERAGE as f64,
        );
        cash += released + gross - exit_fee;
        trades.push(Trade {
            entry_time: entry_ts.to_string(),
            exit_time: last.ts.to_string(),
            entry_price: entry,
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
            reason: "END_OF_DATA".into(),
            strategy_snapshot: None,
        });
        let equity = marked_equity(cash, 0.0, 0.0, last.close, is_short);
        peak_equity = peak_equity.max(equity);
        if peak_equity > 0.0 {
            max_drawdown = max_drawdown.max((peak_equity - equity) / peak_equity * 100.0);
        }
    }
    let wins = trades.iter().filter(|t| t.net_pnl > 0.0).count();
    let result_return = (cash / capital - 1.0) * 100.0;
    let gross_profit: f64 = trades
        .iter()
        .filter(|t| t.net_pnl > 0.0)
        .map(|t| t.net_pnl)
        .sum();
    let gross_loss: f64 = trades
        .iter()
        .filter(|t| t.net_pnl < 0.0)
        .map(|t| -t.net_pnl)
        .sum();
    let sharpe =
        crate::backtest::sharpe_from_returns(&crate::backtest::campaign_returns(&trades));
    Ok(BacktestResult {
        symbol: symbol.into(),
        interval,
        params: params.clone(),
        total_return_pct: result_return,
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
        sharpe,
        ending_equity: cash,
        funding_pnl: 0.0,
        trades,
    })
}

fn marked_equity(cash: f64, qty: f64, entry: f64, mark: f64, is_short: bool) -> f64 {
    if qty <= 0.0 {
        return cash;
    }
    let margin = entry * qty / tr_data::ISOLATED_LEVERAGE as f64;
    let unrealised = if is_short {
        (entry - mark) * qty
    } else {
        (mark - entry) * qty
    };
    cash + margin + unrealised
}

fn expression_history(expression: &EquationExpr) -> usize {
    match expression {
        EquationExpr::Feature(_) | EquationExpr::Constant(_) => 1,
        EquationExpr::Add(left, right)
        | EquationExpr::Sub(left, right)
        | EquationExpr::Mul(left, right)
        | EquationExpr::Div(left, right)
        | EquationExpr::Min(left, right)
        | EquationExpr::Max(left, right) => expression_history(left).max(expression_history(right)),
        EquationExpr::Abs(inner) => expression_history(inner),
        EquationExpr::Lag(inner, window) => expression_history(inner).saturating_add(*window),
        // A rolling operator evaluates its child at every position in the
        // window.  Nested lag/rolling expressions therefore need the child's
        // history plus the outer window, not merely the larger of the two.
        EquationExpr::Sma(inner, window) | EquationExpr::Ema(inner, window) => {
            expression_history(inner).saturating_add(window.saturating_sub(1))
        }
        EquationExpr::Atr(window) => (*window).max(2),
    }
}

/// Bounds attached to every literal/window in a generated equation.
#[derive(Debug, Clone, PartialEq)]
pub struct EquationParameterBound {
    pub path: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EquationSearchSpace {
    pub bounds: Vec<EquationParameterBound>,
    pub candidates: Vec<EquationRewrite>,
}

impl EquationSearchSpace {
    /// Validates the complete search manifest before any result can enter
    /// ranking or promotion.  The evaluator remains the authority for the
    /// actual replay; this method makes the audit contract reusable by the
    /// optimizer lifecycle.
    pub fn validate(&self) -> Result<(), String> {
        if self.candidates.is_empty() {
            return Err("equation search requires at least one JEPA candidate".into());
        }
        for bound in &self.bounds {
            if bound.path.is_empty()
                || !bound.min.is_finite()
                || !bound.max.is_finite()
                || !bound.step.is_finite()
                || bound.step <= 0.0
                || bound.min > bound.max
            {
                return Err(format!("invalid search bound for {}", bound.path));
            }
        }
        let mut required = std::collections::BTreeSet::new();
        for rewrite in &self.candidates {
            rewrite.validate()?;
            required.extend(equation_parameter_paths(rewrite));
        }
        for path in required {
            let bound = self
                .bounds
                .iter()
                .find(|bound| bound.path == path)
                .ok_or_else(|| format!("missing search bound for {path}"))?;
            if bound.min > bound.max || bound.step <= 0.0 {
                return Err(format!("invalid search bound for {path}"));
            }
        }
        Ok(())
    }
}

/// Replays every JEPA-produced candidate independently. No baseline is
/// implicitly inserted and every discovered parameter must have bounds.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_equation_rewrites(
    search: &EquationSearchSpace,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<Vec<(EquationRewrite, BacktestResult)>, String> {
    evaluate_equation_rewrites_range(
        search,
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        0,
    )
}

/// Replays every JEPA-produced candidate independently over `score_start..`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_equation_rewrites_range(
    search: &EquationSearchSpace,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
) -> Result<Vec<(EquationRewrite, BacktestResult)>, String> {
    search.validate()?;
    let mut output = Vec::with_capacity(search.candidates.len());
    for rewrite in &search.candidates {
        for path in equation_parameter_paths(rewrite) {
            let bound = search
                .bounds
                .iter()
                .find(|b| b.path == path)
                .ok_or_else(|| format!("missing search bound for {path}"))?;
            if !bound.min.is_finite()
                || !bound.max.is_finite()
                || !bound.step.is_finite()
                || bound.step <= 0.0
                || bound.min > bound.max
            {
                return Err(format!("invalid search bound for {path}"));
            }
        }
        output.push((
            rewrite.clone(),
            run_equation_backtest_range(
                rewrite,
                symbol,
                interval,
                candles,
                params,
                capital,
                allocation,
                slippage_bps,
                commission,
                score_start,
            )?,
        ));
    }
    Ok(output)
}

/// Returns stable AST paths for every tunable literal/window in a rewrite.
pub fn equation_parameter_paths(rewrite: &EquationRewrite) -> Vec<String> {
    let mut paths = Vec::new();
    fn walk(expr: &EquationExpr, path: &str, out: &mut Vec<String>) {
        match expr {
            EquationExpr::Constant(_) => out.push(format!("{path}.constant")),
            EquationExpr::Lag(inner, _) => {
                out.push(format!("{path}.lag.window"));
                walk(inner, &format!("{path}.lag"), out);
            }
            EquationExpr::Sma(inner, _) => {
                out.push(format!("{path}.sma.window"));
                walk(inner, &format!("{path}.sma"), out);
            }
            EquationExpr::Ema(inner, _) => {
                out.push(format!("{path}.ema.window"));
                walk(inner, &format!("{path}.ema"), out);
            }
            EquationExpr::Atr(_) => out.push(format!("{path}.atr.window")),
            EquationExpr::Add(a, b)
            | EquationExpr::Sub(a, b)
            | EquationExpr::Mul(a, b)
            | EquationExpr::Div(a, b)
            | EquationExpr::Min(a, b)
            | EquationExpr::Max(a, b) => {
                walk(a, &format!("{path}.left"), out);
                walk(b, &format!("{path}.right"), out);
            }
            EquationExpr::Abs(inner) => walk(inner, &format!("{path}.abs"), out),
            EquationExpr::Feature(_) => {}
        }
    }
    walk(&rewrite.entry_long, "entry_long", &mut paths);
    if let Some(expr) = &rewrite.entry_short {
        walk(expr, "entry_short", &mut paths);
    }
    walk(&rewrite.exit, "exit", &mut paths);
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::EquationExpr;
    #[test]
    fn evaluator_is_causal_and_queues_next_candle() {
        let bars = vec![
            Bar::new(1, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(2, 100.0, 102.0, 99.0, 101.0, 1.0),
            Bar::new(3, 101.0, 103.0, 100.0, 102.0, 1.0),
        ];
        let r = EquationRewrite {
            strategy_id: "t".into(),
            entry_long: EquationExpr::Feature("close".into()),
            entry_short: None,
            exit: EquationExpr::Constant(-1.0),
            rationale: "t".into(),
            parent_commit: "t".into(),
            data_manifest: "t".into(),
        };
        let out = run_equation_backtest(
            &r,
            "TEST",
            35,
            &bars,
            &StrategyParams::default(),
            1000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!(out.total_trades, 1);
        assert_eq!(out.trades[0].entry_time, "2");
    }
    #[test]
    fn rolling_and_division_are_safe() {
        let bars = vec![
            Bar::new(1, 1.0, 2.0, 0.5, 1.0, 1.0),
            Bar::new(2, 1.0, 2.0, 0.5, 1.0, 1.0),
        ];
        let features = bars
            .iter()
            .enumerate()
            .map(|(index, _)| {
                features_at(&bars, index).unwrap_or(JepaFeatures {
                    values: [0.0; FEATURE_COUNT],
                    regime: JepaRegime::Unknown,
                })
            })
            .collect::<Vec<_>>();
        let context = EquationContext::new(&features, &bars).unwrap();
        let e = EquationExpr::Sma(Box::new(EquationExpr::Feature("close".into())), 2);
        assert!(context.evaluate_at_completed(&e, 0).is_err());
        assert!(
            context
                .evaluate_at_completed(
                    &EquationExpr::Div(
                        Box::new(EquationExpr::Constant(1.0)),
                        Box::new(EquationExpr::Constant(0.0))
                    ),
                    1,
                )
                .is_err()
        );
    }

    #[test]
    fn nested_rolling_expression_requires_nested_history() {
        let expression = EquationExpr::Sma(
            Box::new(EquationExpr::Lag(
                Box::new(EquationExpr::Feature("close".into())),
                2,
            )),
            2,
        );
        assert_eq!(expression_history(&expression), 4);
    }

    #[test]
    fn equation_replay_reports_mark_to_market_drawdown() {
        let bars = vec![
            Bar::new(1, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(2, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(3, 80.0, 81.0, 69.0, 70.0, 1.0),
        ];
        let rewrite = EquationRewrite {
            strategy_id: "drawdown-test".into(),
            entry_long: EquationExpr::Constant(1.0),
            entry_short: None,
            exit: EquationExpr::Constant(-1.0),
            rationale: "drawdown-test".into(),
            parent_commit: "test".into(),
            data_manifest: "test".into(),
        };
        let out = run_equation_backtest(
            &rewrite,
            "TEST",
            35,
            &bars,
            &StrategyParams::default(),
            1_000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert!(
            out.max_drawdown > 0.0,
            "equation replay must expose open-position drawdown"
        );
    }

    #[test]
    fn short_candle_hitting_both_levels_fills_stop_loss() {
        let bars = vec![
            Bar::new(1, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(2, 100.0, 100.5, 99.5, 100.0, 1.0),
            // Enters short at bar 2 open (100.0); bar 3 hits both stop (high=110) and TP (low=90).
            Bar::new(3, 100.0, 110.0, 90.0, 95.0, 1.0),
        ];
        let rewrite = EquationRewrite {
            strategy_id: "short-collision-test".into(),
            entry_long: EquationExpr::Constant(1.0),
            entry_short: Some(EquationExpr::Constant(1.0)),
            exit: EquationExpr::Constant(-1.0),
            rationale: "short-collision-test".into(),
            parent_commit: "test".into(),
            data_manifest: "test".into(),
        };
        let params = StrategyParams {
            direction: TradeDirection::Short,
            stop_loss_pct: 0.02,
            take_profit_pct: 0.02,
            ..Default::default()
        };
        let out = run_equation_backtest(
            &rewrite,
            "TEST",
            35,
            &bars,
            &params,
            1_000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!(out.trades.len(), 1);
        assert_eq!(out.trades[0].reason, "STOP_LOSS");
        assert!((out.trades[0].exit_price - 110.0).abs() < 1e-9);
    }

    #[test]
    fn run_equation_backtest_range_does_not_trade_before_score_start() {
        let bars: Vec<Bar> = (0..10)
            .map(|i| Bar::new(1_000 + i as i64 * 2100, 100.0, 101.0, 99.0, 100.0, 1.0))
            .collect();
        let rewrite = EquationRewrite {
            strategy_id: "score-start-test".into(),
            entry_long: EquationExpr::Constant(1.0),
            entry_short: None,
            exit: EquationExpr::Constant(1.0),
            rationale: "score-start-test".into(),
            parent_commit: "test".into(),
            data_manifest: "test".into(),
        };
        let params = StrategyParams::default();
        let score_start = 6;
        let out = run_equation_backtest_range(
            &rewrite,
            "TEST",
            35,
            &bars,
            &params,
            1_000.0,
            0.5,
            0.0,
            0.0,
            score_start,
        )
        .unwrap();
        assert!(!out.trades.is_empty());
        let earliest_allowed_entry_ts = bars[score_start + 1].ts;
        for trade in &out.trades {
            let entry_ts: i64 = trade.entry_time.parse().unwrap();
            assert!(
                entry_ts >= earliest_allowed_entry_ts,
                "trade entered at {entry_ts} before score_start+1 timestamp {earliest_allowed_entry_ts}"
            );
        }
    }
}
