use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision,
    exit_fill_accounting_signed, long_stop_fill_price, long_trigger_fill_price,
    short_stop_fill_price, short_trigger_fill_price,
};
use crate::model::{BacktestResult, StrategyMarker, StrategyParams, Trade, TradeDirection};
use crate::signals::{evaluate_signals, hypothesis_router_entry_direction};
use chrono::DateTime;
use serde::Deserialize;
use tr_core::Bar;

fn persisted_funding_events(start_ts: i64, end_ts: i64) -> Vec<tr_data::FundingEvent> {
    tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
        .ok()
        .and_then(|cache| cache.load_funding_events(start_ts, end_ts).ok())
        .unwrap_or_default()
}

/// A persisted Bybit BBO snapshot used only by historical backtests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoricalBboSnapshot {
    pub ts: i64,
    pub bid: f64,
    pub ask: f64,
}

/// Historical quotes older than this cannot represent the execution quote.
/// Replay falls back to the explicit slippage model when the book is stale.
pub const MAX_HISTORICAL_BBO_AGE_SECONDS: i64 = 60;

#[derive(Debug, Deserialize)]
struct RawBboSnapshot {
    bid: f64,
    ask: f64,
    #[serde(default)]
    ts: Option<i64>,
}

/// Parses persisted `BarCache::load_market_events("bbo", ...)` rows.
/// Events are sorted and deduplicated by timestamp; malformed, crossed, or
/// non-positive snapshots are discarded rather than influencing a replay.
pub fn parse_causal_bbo_snapshots(events: &[(i64, String)]) -> Vec<HistoricalBboSnapshot> {
    let mut parsed: Vec<_> = events
        .iter()
        .filter_map(|(event_ts, payload)| {
            let raw = serde_json::from_str::<RawBboSnapshot>(payload).ok()?;
            // Bybit websocket payloads carry milliseconds while BarCache rows
            // are keyed in seconds. Normalize both representations before the
            // causal lookup.
            let ts = raw.ts.unwrap_or(*event_ts);
            let ts = if ts > 100_000_000_000 { ts / 1_000 } else { ts };
            (ts > 0
                && raw.bid.is_finite()
                && raw.ask.is_finite()
                && raw.bid > 0.0
                && raw.ask >= raw.bid)
                .then_some(HistoricalBboSnapshot {
                    ts,
                    bid: raw.bid,
                    ask: raw.ask,
                })
        })
        .collect();
    parsed.sort_by_key(|snapshot| snapshot.ts);
    parsed.dedup_by_key(|snapshot| snapshot.ts);
    parsed
}

fn causal_bbo_fill(
    snapshots: &[HistoricalBboSnapshot],
    ts: i64,
    is_buy: bool,
    fallback: f64,
    fallback_slip: f64,
) -> f64 {
    let bbo = snapshots
        .partition_point(|snapshot| snapshot.ts <= ts)
        .checked_sub(1)
        .and_then(|index| snapshots.get(index));
    match bbo.filter(|snapshot| ts.saturating_sub(snapshot.ts) <= MAX_HISTORICAL_BBO_AGE_SECONDS) {
        // Historical BBOs are the reference quote, not a free fill. Apply the
        // same adverse impact used by the paper executor so replay and paper
        // cannot diverge merely because a quote snapshot is available.
        Some(snapshot) if is_buy => snapshot.ask * (1.0 + fallback_slip),
        Some(snapshot) => snapshot.bid * (1.0 - fallback_slip),
        None if is_buy => fallback * (1.0 + fallback_slip),
        None => fallback * (1.0 - fallback_slip),
    }
}

fn signed_gross_pnl(
    direction: crate::model::TradeDirection,
    entry: f64,
    exit: f64,
    qty: f64,
) -> f64 {
    if matches!(direction, crate::model::TradeDirection::Short) {
        (entry - exit) * qty
    } else {
        (exit - entry) * qty
    }
}

fn execution_fee(notional: f64, commission_rate: f64) -> f64 {
    if commission_rate > 0.0 {
        notional * commission_rate
    } else {
        tr_data::calculate_bybit_execution_fee(notional, false)
    }
}

fn entry_risk_params(
    params: &crate::model::StrategyParams,
    completed: &[Bar],
    entry_price: f64,
    target_cap_pct: Option<f64>,
    stop_cap_pct: Option<f64>,
) -> crate::model::StrategyParams {
    let mut adjusted = params.clone();
    if let Some((stop, target)) =
        crate::signals::hypothesis_exit_distances(entry_price, completed, params)
    {
        adjusted.stop_loss_pct = stop;
        adjusted.take_profit_pct = target.max(crate::signals::minimum_profitable_tp_pct());
        adjusted.trailing_activation_pct = 0.0;
        adjusted.trailing_stop_pct = stop;
    } else {
        adjusted.take_profit_pct = target_cap_pct
            .unwrap_or(adjusted.take_profit_pct)
            .max(crate::signals::minimum_profitable_tp_pct());
        adjusted.stop_loss_pct = stop_cap_pct.unwrap_or(adjusted.stop_loss_pct);
    }
    adjusted
}

fn parse_trade_timestamp(value: &str) -> i64 {
    value
        .parse::<i64>()
        .ok()
        .or_else(|| {
            DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|timestamp| timestamp.timestamp())
        })
        .unwrap_or(0)
}

/// Empty masks remain compatible with low-level callers; supplied masks fail
/// closed when they do not cover the signal candle.
fn mask_allows(mask: &[bool], candle_index: usize) -> bool {
    mask.is_empty() || mask.get(candle_index).copied().unwrap_or(false)
}

/// Converts simulated trades into visual chart markers for entry and exit points.
pub fn trades_to_markers(trades: &[Trade]) -> Vec<StrategyMarker> {
    let mut markers = Vec::new();
    for t in trades {
        let is_short = t
            .strategy_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.params.direction == TradeDirection::Short);
        let entry_ts = parse_trade_timestamp(&t.entry_time);
        let exit_ts = parse_trade_timestamp(&t.exit_time);
        if entry_ts > 0 {
            markers.push(StrategyMarker {
                ts: entry_ts,
                price: t.entry_price,
                is_buy: !is_short,
                label: format!(
                    "{} ENTRY @ ${:.2}",
                    if is_short { "SHORT" } else { "LONG" },
                    t.entry_price
                ),
                pnl_pct: None,
            });
        }
        if exit_ts > 0 {
            markers.push(StrategyMarker {
                ts: exit_ts,
                price: t.exit_price,
                is_buy: is_short,
                label: format!(
                    "{} {} @ ${:.2}",
                    if is_short { "SHORT EXIT" } else { "LONG EXIT" },
                    t.reason,
                    t.exit_price
                ),
                pnl_pct: Some(t.return_pct),
            });
        }
    }
    markers.sort_by_key(|m| m.ts);
    markers
}

/// Replays completed candles through the causal long breakout strategy with
/// causal risk exits, using the shared `PaperOrderEngine`. Every candle is
/// allowed to enter; see [`run_backtest_range`] for masked/windowed replay.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> BacktestResult {
    let entry_mask = vec![true; candles.len()];
    run_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        &entry_mask,
        None,
        None,
    )
}

/// Generic long-only replay with an optional causal entry mask and time range.
///
/// This API remains for non-BTC compatibility and historical regression tests.
/// It is not the BTCUSDT production research or promotion path: BTC uses the
/// canonical full-window replay contract in `canonical.rs`, with no OOS split.
/// An empty mask allows every entry; a supplied mask fails closed when it does
/// not cover the signal candle. Execution and scoring are restricted to the
/// supplied time range.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    entry_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    run_backtest_range_internal(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        entry_mask,
        oos_start_ts,
        oos_end_ts,
        None,
    )
}

/// Replays a five-family canonical entry router while retaining the existing
/// single-position execution ledger. The router is a union of causal signals;
/// once a position exists, all additional signals are ignored by the normal
/// position guard in the replay loop.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest_range_with_entry_families(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    families: &[crate::hypotheses::EntryFamily],
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    entry_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    assert!(
        !families.is_empty(),
        "entry router requires at least one family"
    );
    run_backtest_range_internal(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        entry_mask,
        oos_start_ts,
        oos_end_ts,
        Some(families),
    )
}

fn empty_backtest_result(
    symbol: &str,
    interval: usize,
    params: &StrategyParams,
    capital: f64,
) -> BacktestResult {
    BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: params.clone(),
        trades: Vec::new(),
        total_return_pct: 0.0,
        win_rate: 0.0,
        profit_factor: 0.0,
        max_drawdown: 0.0,
        total_trades: 0,
        sharpe: 0.0,
        ending_equity: if capital.is_finite() && capital > 0.0 {
            capital
        } else {
            0.0
        },
        funding_pnl: 0.0,
        opportunity_count: 0,
    }
}

fn valid_backtest_candles(candles: &[Bar]) -> bool {
    candles.windows(2).all(|w| w[1].ts > w[0].ts)
        && candles.iter().all(|bar| {
            bar.open.is_finite()
                && bar.high.is_finite()
                && bar.low.is_finite()
                && bar.close.is_finite()
                && bar.volume.is_finite()
                && bar.open > 0.0
                && bar.low > 0.0
                && bar.close > 0.0
                && bar.high >= bar.open.max(bar.close).max(bar.low)
                && bar.low <= bar.open.min(bar.close).min(bar.high)
                && bar.volume >= 0.0
        })
}

#[allow(clippy::too_many_arguments)]
fn run_backtest_range_internal(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    entry_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
    router_families: Option<&[crate::hypotheses::EntryFamily]>,
) -> BacktestResult {
    // BTCUSDT production evidence is accepted only at the canonical 35-minute
    // aggregation.  Returning an empty result makes stale 1m/5m/7m callers
    // fail closed instead of silently creating promotable evidence.
    if (symbol.eq_ignore_ascii_case("BTCUSDT") && interval != 35)
        || !capital.is_finite()
        || capital <= 0.0
        || !allocation.is_finite()
        || !(0.0..=1.0).contains(&allocation)
        || !slippage_bps.is_finite()
        || slippage_bps < 0.0
        || !commission.is_finite()
        || commission < 0.0
        || !valid_backtest_candles(candles)
    {
        return empty_backtest_result(symbol, interval, params, capital);
    }
    let signals = evaluate_signals(candles, params);
    let mut cash = capital;
    let mut position_qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry_price = 0.0;
    let mut entry_fee_total = 0.0;
    let mut position_params = params.clone();
    let target_cap_pct = params.take_profit_pct;
    let stop_cap_pct = params.stop_loss_pct;
    let mut exit_stage = 0_u8;
    let mut last_exit_bar_time = None;
    let mut entry_time = String::new();
    let mut entry_signal_time = None;
    let mut risk_tracker: Option<RiskTracker> = None;
    let is_short = matches!(params.direction, crate::model::TradeDirection::Short);
    let mut paper_orders = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let slip = slippage_bps / 10000.0;
    let mut peak_equity = capital;
    let mut max_drawdown: f64 = 0.0;
    let first_ts = oos_start_ts.unwrap_or_else(|| candles.first().map(|bar| bar.ts).unwrap_or(0));
    let last_ts =
        oos_end_ts.unwrap_or_else(|| candles.last().map(|bar| bar.ts).unwrap_or(first_ts));
    let funding_events = persisted_funding_events(first_ts, last_ts);
    let bbo_events = tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
        .ok()
        .and_then(|cache| cache.load_market_events("bbo", first_ts, last_ts).ok())
        .unwrap_or_default();
    let bbo_snapshots = parse_causal_bbo_snapshots(&bbo_events);
    let mut funding_index = 0usize;
    let mut funding_pnl = 0.0;
    // Signals are known only after their candle closes.  Queue them for the
    // next candle so the simulator matches paper execution on the next live
    // quote/open instead of filling on the signal candle's close.
    let mut pending_entry = false;
    let mut pending_signal_time = None;
    let mut opportunity_count = 0usize;
    for (candle_index, candle) in candles.iter().enumerate() {
        let sig = signals.iter().find(|signal| signal.bar_time == candle.ts);
        if let Some(cutoff) = oos_start_ts
            && candle.ts < cutoff
        {
            continue;
        }
        if let Some(end_ts) = oos_end_ts
            && candle.ts >= end_ts
        {
            break;
        }
        let execution_open = candle.open;
        let execute_entry = std::mem::take(&mut pending_entry);
        let execute_signal_time = pending_signal_time.take();
        // Bybit funding is settled at the persisted event timestamp. Apply it
        // once, before this candle's execution, using the same mark proxy and
        // sign convention as paper: positive funding is paid by longs.
        while funding_index < funding_events.len() && funding_events[funding_index].ts <= candle.ts
        {
            if position_qty > 0.0 {
                let event = funding_events[funding_index];
                let signed = if is_short {
                    -crate::model::funding_cashflow(candle.open * position_qty, event.rate)
                } else {
                    crate::model::funding_cashflow(candle.open * position_qty, event.rate)
                };
                cash += signed;
                funding_pnl += signed;
            }
            funding_index += 1;
        }
        // 1. If currently in position, evaluate exits on this candle
        let mut exit_occurred = false;
        if position_qty > 0.0 {
            if let Some(tracker) = risk_tracker.as_mut() {
                tracker.exit_stage = exit_stage;
                tracker.update_extreme(candle.close);
            }
            let mut risk_reason = None;
            let mut hard_exit_price = None;

            // Isolated positions are forcibly closed at the exchange
            // liquidation price. Do this before ordinary strategy exits and
            // use the intrabar adverse extreme; otherwise a candle can mark a
            // still-open position below zero and report impossible DD.
            let liq_position = crate::isolated_margin::IsolatedPosition {
                side: if is_short {
                    crate::isolated_margin::PositionSide::Short
                } else {
                    crate::isolated_margin::PositionSide::Long
                },
                quantity: position_qty,
                entry_price,
                mark_price: if is_short { candle.high } else { candle.low },
                leverage: tr_data::ISOLATED_LEVERAGE as f64,
                extra_margin: 0.0,
                risk_tier: crate::isolated_margin::RiskTier {
                    risk_limit: 2_000_000.0,
                    maintenance_margin_rate: 0.005,
                    maintenance_margin_deduction: 0.0,
                },
            };
            if let Ok(liq_price) =
                crate::isolated_margin::liquidation_price(liq_position, tr_data::TAKER_FEE_RATE)
                && ((!is_short && candle.low <= liq_price)
                    || (is_short && candle.high >= liq_price))
            {
                risk_reason = Some("LIQUIDATION");
                hard_exit_price = Some(liq_price);
            }

            // Check the adverse side first when a candle touches both risk
            // levels: long stops are hit on the low before a high target;
            // short stops are hit on the high before a low target.
            if risk_reason.is_none()
                && let Some(tracker) = risk_tracker.as_mut()
            {
                let probes = if is_short {
                    [candle.high, candle.low]
                } else {
                    [candle.low, candle.high]
                };
                for price in probes {
                    if let Some(r) = tracker.evaluate_intrabar_exit(price) {
                        risk_reason = Some(r);
                        hard_exit_price = Some(tracker.executable_exit_price(r, price));
                        break;
                    }
                }
            }

            // Positions are not closed at a session boundary; only the causal
            // ATR14 risk state can close an open long.
            let action = if risk_reason == Some("LIQUIDATION") {
                AdaptiveExitAction::Full {
                    reason: "LIQUIDATION",
                }
            } else {
                adaptive_exit_decision(AdaptiveExitInput {
                    entry_price,
                    current_price: hard_exit_price.unwrap_or(candle.close),
                    qty: position_qty,
                    initial_qty,
                    exit_stage,
                    bar_time: candle.ts,
                    last_exit_bar_time,
                    risk_reason,
                    strategy_exit: false,
                    reversal: false,
                })
            };
            let (exit_qty, reason, full_exit) = match action {
                AdaptiveExitAction::Hold => (0.0, "", false),
                AdaptiveExitAction::Full { reason } => (position_qty, reason, true),
            };

            if exit_qty > 0.0 {
                if reason == "TAKE_PROFIT" {
                    paper_orders.fill_tp1_signed(
                        params.direction,
                        exit_qty,
                        hard_exit_price.unwrap_or(candle.close),
                        entry_price,
                        candle.ts,
                    );
                } else if full_exit {
                    paper_orders.fill_stop(
                        exit_qty,
                        hard_exit_price.unwrap_or(candle.close),
                        candle.ts,
                    );
                }
                // Replay uses the same marketable execution model as paper for
                // every trigger exit. In particular, TP1 must not be treated
                // as a maker-like limit fill while paper charges taker impact.
                let base_exit = hard_exit_price.unwrap_or(candle.close);
                let exit_p = if is_short && reason == "STOP_LOSS" {
                    short_stop_fill_price(base_exit, candle.high, slippage_bps)
                } else if is_short && reason == "TAKE_PROFIT" {
                    short_trigger_fill_price(base_exit, slippage_bps)
                } else if reason == "STOP_LOSS" {
                    long_stop_fill_price(base_exit, candle.low, slippage_bps)
                } else if reason == "TAKE_PROFIT" {
                    long_trigger_fill_price(base_exit, slippage_bps)
                } else if is_short {
                    base_exit * (1.0 + slip)
                } else {
                    base_exit * (1.0 - slip)
                };
                let fee_rate = if commission > 0.0 {
                    commission
                } else {
                    tr_data::TAKER_FEE_RATE
                };
                let exit_comm = execution_fee(exit_p * exit_qty, fee_rate);
                let (gross, costs, net, released_margin, _) = exit_fill_accounting_signed(
                    params.direction,
                    entry_price,
                    exit_p,
                    exit_qty,
                    initial_qty,
                    entry_fee_total,
                    exit_comm,
                    tr_data::ISOLATED_LEVERAGE as f64,
                );
                cash += released_margin + gross - exit_comm;
                let ret_pct = if released_margin > 0.0 {
                    (net / released_margin) * 100.0
                } else {
                    0.0
                };

                trades.push(Trade {
                    entry_time: entry_time.clone(),
                    exit_time: candle.ts.to_string(),
                    entry_price,
                    exit_price: exit_p,
                    qty: exit_qty,
                    gross_pnl: gross,
                    costs,
                    net_pnl: net,
                    return_pct: ret_pct,
                    reason: reason.to_string(),
                    strategy_snapshot: Some(crate::model::TradeStrategySnapshot {
                        symbol: symbol.to_string(),
                        interval,
                        params: position_params.clone(),
                        target_cap_pct,
                        stop_cap_pct,
                        signal_time: entry_signal_time,
                    }),
                });

                position_qty -= exit_qty;
                exit_stage = exit_stage.saturating_add(1);
                last_exit_bar_time = Some(candle.ts);
                if full_exit || position_qty < tr_data::EXECUTION_QTY_STEP {
                    position_qty = 0.0;
                    initial_qty = 0.0;
                    entry_price = 0.0;
                    entry_fee_total = 0.0;
                    position_params = params.clone();
                    exit_stage = 0;
                    last_exit_bar_time = None;
                    risk_tracker = None;
                }
                exit_occurred = true;
            }
        }

        // 2. Execute only a queued signal from the prior completed candle.
        if position_qty == 0.0 && !exit_occurred && execute_entry {
            // Match paper's marketable execution side: long buys pay the ask
            // and short sells hit the bid. The fixed impact is the fallback
            // when historical BBO snapshots are unavailable.
            let fill_p =
                causal_bbo_fill(&bbo_snapshots, candle.ts, !is_short, execution_open, slip);
            let fee_rate = if commission > 0.0 {
                commission
            } else {
                tr_data::TAKER_FEE_RATE
            };
            let leverage = tr_data::ISOLATED_LEVERAGE as f64;
            // `commission` is a fee rate per fill. The default zero selects
            // the configured Bybit taker rate; custom values are rates too,
            // never absolute cash deductions.
            let unit_cost = fill_p * (1.0 / leverage + fee_rate);
            let spend = cash * allocation;
            // Bybit BTCUSDT perpetual lot size is 0.001 with isolated 11x sizing.
            let qty = if unit_cost > 0.0 {
                (spend / unit_cost / tr_data::EXECUTION_QTY_STEP).floor()
                    * tr_data::EXECUTION_QTY_STEP
            } else {
                0.0
            };
            if qty > 0.0 {
                // The signal was generated by the preceding completed candle.
                // The execution candle is not observable at entry and must not
                // influence the position-specific ATR14 risk snapshot.
                // The entry executes on candle t+1. The exclusive end at
                // candle_index therefore includes the completed signal candle
                // t while excluding the execution candle, matching paper's
                // completed-candle snapshot without look-ahead.
                let effective_params =
                    entry_risk_params(params, &candles[..candle_index], fill_p, None, None);
                position_params = effective_params.clone();
                let notional = qty * fill_p;
                let entry_comm = execution_fee(notional, fee_rate);
                cash -= notional / leverage + entry_comm;
                position_qty = qty;
                initial_qty = qty;
                entry_price = fill_p;
                entry_fee_total = entry_comm;
                exit_stage = 0;
                last_exit_bar_time = None;
                entry_time = candle.ts.to_string();
                entry_signal_time = execute_signal_time;
                risk_tracker = Some(RiskTracker::new_signed(
                    params.direction,
                    symbol.to_string(),
                    fill_p,
                    qty,
                    effective_params,
                ));
                paper_orders.place_signed(
                    params.direction,
                    symbol,
                    fill_p,
                    qty,
                    risk_tracker.as_ref().unwrap().entry_atr,
                    Some(risk_tracker.as_ref().unwrap().params.take_profit_pct),
                    candle.ts,
                );
            }
        }

        // The current signal is only eligible for the next candle.  Do not
        // queue an entry after a same-pass risk/strategy exit.
        // TECHNICAL is predictive/vetting telemetry and a protective-exit input. It
        // is not an unconditional entry veto; paper and backtest must share the
        // same core-signal entry contract.
        let technical_vetting = mask_allows(entry_mask, candle_index);
        let entry_fired = if let Some(families) = router_families {
            let validated_params = params.validated_for_entry();
            hypothesis_router_entry_direction(
                candles,
                candle_index,
                &validated_params,
                families,
                validated_params.direction,
            )
        } else {
            sig.is_some_and(|signal| {
                if is_short {
                    signal.short_signal
                } else {
                    signal.long_signal
                }
            })
        };
        // Count causal, eligible signals before execution filters. This is
        // deliberately independent of whether the account is occupied, the
        // quantity rounds to zero, or a fill is later rejected. The signal is
        // evaluated on the completed current candle and queued for the next
        // candle, so no forming/future bar can contribute.
        if technical_vetting && entry_fired {
            opportunity_count = opportunity_count.saturating_add(1);
        }
        if position_qty == 0.0 && !exit_occurred && technical_vetting && entry_fired {
            pending_entry = true;
            pending_signal_time = sig.map(|signal| signal.bar_time).or(Some(candle.ts));
        }

        // Track running equity and drawdown
        let unrealized =
            signed_gross_pnl(params.direction, entry_price, candle.close, position_qty);
        let current_equity =
            cash + (entry_price * position_qty / tr_data::ISOLATED_LEVERAGE as f64) + unrealized;
        if current_equity > peak_equity {
            peak_equity = current_equity;
        }
        let dd = if peak_equity > 0.0 {
            (peak_equity - current_equity) / peak_equity
        } else {
            0.0
        };
        if dd > max_drawdown {
            max_drawdown = dd;
        }
    }

    // Close any remaining position at the final available candle (never past
    // oos_end_ts), not at the last candle that happened to emit a signal.
    // Otherwise a quiet tail after the last signal is silently omitted from
    // the reported P&L and diverges from the paper account's mark-to-market.
    let final_candle = candles
        .iter()
        .rev()
        .find(|candle| oos_end_ts.is_none_or(|end| candle.ts < end));
    if position_qty > 0.0
        && let Some(last_candle) = final_candle
    {
        paper_orders.end_of_data(position_qty, last_candle.close, last_candle.ts);
        let exit_p = if is_short {
            last_candle.close * (1.0 + slip)
        } else {
            last_candle.close * (1.0 - slip)
        };
        let fee_rate = if commission > 0.0 {
            commission
        } else {
            tr_data::TAKER_FEE_RATE
        };
        let exit_comm = execution_fee(exit_p * position_qty, fee_rate);
        let (gross, costs, net, released_margin, _) = exit_fill_accounting_signed(
            params.direction,
            entry_price,
            exit_p,
            position_qty,
            initial_qty,
            entry_fee_total,
            exit_comm,
            tr_data::ISOLATED_LEVERAGE as f64,
        );
        let ret_pct = if released_margin > 0.0 {
            (net / released_margin) * 100.0
        } else {
            0.0
        };

        trades.push(Trade {
            entry_time,
            exit_time: last_candle.ts.to_string(),
            entry_price,
            exit_price: exit_p,
            qty: position_qty,
            gross_pnl: gross,
            costs,
            net_pnl: net,
            return_pct: ret_pct,
            reason: "END_OF_DATA".to_string(),
            strategy_snapshot: Some(crate::model::TradeStrategySnapshot {
                symbol: symbol.to_string(),
                interval,
                params: position_params.clone(),
                target_cap_pct,
                stop_cap_pct,
                signal_time: entry_signal_time,
            }),
        });
    }

    // Do not de-duplicate by entry timestamp: a grid/ladder may legitimately
    // emit several exit fills for one campaign. Exact fill identity is the
    // responsibility of the order/event cursor, not a lossy trade projection.
    let ending_equity =
        capital + trades.iter().map(|trade| trade.net_pnl).sum::<f64>() + funding_pnl;
    if ending_equity > peak_equity {
        peak_equity = ending_equity;
    }
    if peak_equity > 0.0 {
        let end_dd = (peak_equity - ending_equity) / peak_equity;
        if end_dd > max_drawdown {
            max_drawdown = end_dd;
        }
    }
    let total_return_pct = if capital > 0.0 {
        ((ending_equity - capital) / capital) * 100.0
    } else {
        0.0
    };
    let summary = BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: params.clone(),
        trades: trades.clone(),
        total_return_pct: 0.0,
        win_rate: 0.0,
        profit_factor: 0.0,
        max_drawdown: 0.0,
        total_trades: 0,
        sharpe: 0.0,
        ending_equity: 0.0,
        funding_pnl: 0.0,
        opportunity_count: opportunity_count,
    };
    let (total_trades, win_rate, profit_factor) = summary.campaign_metrics();

    let sharpe = sharpe_from_returns(&campaign_returns(&trades));

    BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: params.clone(),
        trades,
        total_return_pct,
        win_rate,
        profit_factor,
        max_drawdown: max_drawdown * 100.0,
        total_trades,
        sharpe,
        ending_equity,
        funding_pnl,
        opportunity_count,
    }
}

pub(crate) fn campaign_returns(trades: &[Trade]) -> Vec<f64> {
    let mut grouped: Vec<((String, u64), f64)> = Vec::new();
    for trade in trades.iter().filter(|trade| trade.reason != "END_OF_DATA") {
        let key = (trade.entry_time.clone(), trade.entry_price.to_bits());
        if let Some((_, sum)) = grouped.iter_mut().find(|(k, _)| *k == key) {
            *sum += trade.return_pct;
        } else {
            grouped.push((key, trade.return_pct));
        }
    }
    grouped.into_iter().map(|(_, value)| value).collect()
}

pub(crate) fn sharpe_from_returns(returns: &[f64]) -> f64 {
    if returns.is_empty() {
        return 0.0;
    }
    let mean_ret = returns.iter().sum::<f64>() / returns.len() as f64;
    let var = if returns.len() > 1 {
        returns.iter().map(|r| (r - mean_ret).powi(2)).sum::<f64>() / (returns.len() - 1) as f64
    } else {
        0.0
    };
    let std_dev = var.sqrt();
    if std_dev > 0.0 {
        (mean_ret / std_dev) * (252.0_f64).sqrt()
    } else {
        0.0
    }
}

/// Stitches chronological out-of-sample fold results into one end-to-end walk-forward [`BacktestResult`].
pub fn stitch_walk_forward_results(
    symbol: &str,
    interval: usize,
    latest_params: &StrategyParams,
    initial_capital: f64,
    folds: &[BacktestResult],
) -> BacktestResult {
    let mut all_trades = Vec::new();
    let mut seen_trade_ids = std::collections::HashSet::new();
    let mut max_dd_pct = 0.0_f64;
    let mut running_equity = initial_capital;
    let mut peak_equity = initial_capital;

    for fold in folds {
        // Fold boundaries may overlap at the signal/entry candle; deduplicate
        // by full fill identity so partial exits of the same campaign are retained.
        for trade in &fold.trades {
            let identity = (
                trade.entry_time.clone(),
                trade.exit_time.clone(),
                trade.entry_price.to_bits(),
                trade.exit_price.to_bits(),
                trade.qty.to_bits(),
                trade.reason.clone(),
            );
            if seen_trade_ids.insert(identity) {
                all_trades.push(trade.clone());
            }
        }
        max_dd_pct = max_dd_pct.max(fold.max_drawdown);
    }

    let funding_pnl = folds.iter().map(|fold| fold.funding_pnl).sum::<f64>();
    for tr in &all_trades {
        running_equity += tr.net_pnl;
        if running_equity > peak_equity {
            peak_equity = running_equity;
        }
        if peak_equity > 0.0 {
            let dd = ((peak_equity - running_equity) / peak_equity) * 100.0;
            if dd > max_dd_pct {
                max_dd_pct = dd;
            }
        }
    }
    running_equity += funding_pnl;
    if running_equity > peak_equity {
        peak_equity = running_equity;
    }
    if peak_equity > 0.0 {
        let dd = ((peak_equity - running_equity) / peak_equity) * 100.0;
        if dd > max_dd_pct {
            max_dd_pct = dd;
        }
    }

    // Reconcile stitched equity from the stitched execution ledger rather than
    // copying a fold's independently seeded ending balance.
    let ending_equity =
        initial_capital + all_trades.iter().map(|trade| trade.net_pnl).sum::<f64>() + funding_pnl;
    let total_return_pct = if initial_capital > 0.0 {
        ((ending_equity - initial_capital) / initial_capital) * 100.0
    } else {
        0.0
    };
    let summary = BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: latest_params.clone(),
        trades: all_trades.clone(),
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
    let (total_trades, win_rate, profit_factor) = summary.campaign_metrics();
    let sharpe = sharpe_from_returns(&campaign_returns(&all_trades));

    BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: latest_params.clone(),
        trades: all_trades,
        total_return_pct,
        win_rate,
        profit_factor,
        max_drawdown: max_dd_pct,
        total_trades,
        sharpe,
        ending_equity,
        funding_pnl,
        opportunity_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_bars(n: usize) -> Vec<Bar> {
        let mut bars = Vec::with_capacity(n);
        let base_ts = 1_796_000_000_i64;
        for i in 0..n {
            let px = 100.0 + (i as f64) * 0.25 + ((i % 7) as f64) * 0.6;
            bars.push(Bar::new(
                base_ts + (i as i64) * 60,
                px,
                px + 0.9,
                px - 0.5,
                px + 0.4,
                1_000.0,
            ));
        }
        bars
    }

    #[test]
    fn trade_marker_timestamps_accept_numeric_and_rfc3339_values() {
        assert_eq!(parse_trade_timestamp("1796000000"), 1_796_000_000);
        let expected = chrono::DateTime::parse_from_rfc3339("2026-12-05T03:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(parse_trade_timestamp("2026-12-05T03:00:00Z"), expected);
    }

    #[test]
    fn persisted_bbo_parser_is_causal_and_rejects_bad_snapshots() {
        let events = vec![
            (120, r#"{"bid":99.0,"ask":100.0}"#.to_string()),
            (60, r#"{"bid":98.0,"ask":97.0}"#.to_string()),
            (180, r#"not-json"#.to_string()),
            (120, r#"{"bid":100.0,"ask":101.0}"#.to_string()),
        ];
        let parsed = parse_causal_bbo_snapshots(&events);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0],
            HistoricalBboSnapshot {
                ts: 120,
                bid: 99.0,
                ask: 100.0
            }
        );
    }

    #[test]
    fn five_hundred_candle_replay_is_deterministic_for_parity_fixture() {
        let bars = mk_bars(500);
        let params = StrategyParams::default();
        let first = run_backtest("BTCUSDT", 35, &bars, &params, 1000.0, 0.95, 0.0, 0.0);
        let second = run_backtest("BTCUSDT", 35, &bars, &params, 1000.0, 0.95, 0.0, 0.0);
        assert_eq!(first.trades.len(), second.trades.len());
        assert_eq!(first.total_trades, second.total_trades);
        assert_eq!(
            first.ending_equity.to_bits(),
            second.ending_equity.to_bits()
        );
        assert_eq!(
            first.total_return_pct.to_bits(),
            second.total_return_pct.to_bits()
        );
        for (a, b) in first.trades.iter().zip(second.trades.iter()) {
            assert_eq!(a.entry_time, b.entry_time);
            assert_eq!(a.exit_time, b.exit_time);
            assert_eq!(a.entry_price.to_bits(), b.entry_price.to_bits());
            assert_eq!(a.exit_price.to_bits(), b.exit_price.to_bits());
        }
    }

    #[test]
    fn signed_direction_pnl_is_symmetric() {
        use crate::model::TradeDirection;
        assert_eq!(
            signed_gross_pnl(TradeDirection::Long, 100.0, 101.0, 2.0),
            2.0
        );
        assert_eq!(
            signed_gross_pnl(TradeDirection::Short, 100.0, 99.0, 2.0),
            2.0
        );
        assert_eq!(
            signed_gross_pnl(TradeDirection::Short, 100.0, 101.0, 2.0),
            -2.0
        );
    }

    #[test]
    fn custom_commission_is_a_rate_on_each_fill() {
        assert_eq!(execution_fee(10_000.0, 0.00055), 5.5);
        assert_eq!(
            execution_fee(10_000.0, 0.0),
            tr_data::calculate_bybit_execution_fee(10_000.0, false)
        );
    }

    #[test]
    fn bbo_fill_uses_last_snapshot_at_or_before_execution_time() {
        let snapshots = vec![HistoricalBboSnapshot {
            ts: 100,
            bid: 99.0,
            ask: 101.0,
        }];
        assert_eq!(causal_bbo_fill(&snapshots, 100, true, 110.0, 0.01), 102.01);
        assert_eq!(causal_bbo_fill(&snapshots, 100, false, 110.0, 0.01), 98.01);
        assert_eq!(causal_bbo_fill(&snapshots, 99, true, 110.0, 0.01), 111.1);
        assert_eq!(
            causal_bbo_fill(
                &snapshots,
                100 + MAX_HISTORICAL_BBO_AGE_SECONDS + 1,
                true,
                110.0,
                0.01
            ),
            111.1
        );
    }

    #[test]
    fn technical_mask_aligns_by_bar_time_not_signal_offset() {
        let bars = mk_bars(80);
        let params = StrategyParams::default();
        let signals = evaluate_signals(&bars, &params);
        let Some(first_buy) = signals.iter().find(|s| s.long_signal) else {
            return;
        };
        let first_buy_candle_idx = bars
            .iter()
            .position(|b| b.ts == first_buy.bar_time)
            .unwrap();
        assert!(
            first_buy_candle_idx >= 11,
            "Signal must occur after lookback + 1"
        );

        // Blocking index 0 (prior to warmup) must NOT block later aligned buys
        let mut unrelated_mask = vec![true; bars.len()];
        unrelated_mask[0] = false;
        let res_unrelated = run_backtest_range(
            "MRNA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &unrelated_mask,
            None,
            None,
        );
        let res_open = run_backtest_range(
            "MRNA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &vec![true; bars.len()],
            None,
            None,
        );
        assert_eq!(
            res_unrelated.trades.first().map(|t| &t.entry_time),
            res_open.trades.first().map(|t| &t.entry_time)
        );

        // Blocking exact candle index of first_buy must skip that entry
        let mut exact_mask = vec![true; bars.len()];
        exact_mask[first_buy_candle_idx] = false;
        let res_blocked = run_backtest_range(
            "MRNA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &exact_mask,
            None,
            None,
        );
        if let Some(first_trade) = res_blocked.trades.first() {
            assert_ne!(first_trade.entry_time, first_buy.bar_time.to_string());
        }
    }

    #[test]
    fn strategy_signal_is_filled_only_on_a_later_candle() {
        let bars = mk_bars(120);
        let params = StrategyParams::default();
        let signals = evaluate_signals(&bars, &params);
        let Some(first_signal) = signals.iter().find(|signal| signal.long_signal) else {
            return;
        };
        let result = run_backtest_range(
            "BTCUSDT",
            4,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &vec![true; bars.len()],
            None,
            None,
        );
        let Some(first_trade) = result.trades.first() else {
            return;
        };
        let first_entry: i64 = first_trade.entry_time.parse().unwrap();
        assert!(
            first_entry > first_signal.bar_time,
            "entry must occur after the signal candle closes"
        );
    }

    #[test]
    fn five_family_router_is_causal_and_keeps_one_position() {
        let bars = mk_bars(180);
        let params = StrategyParams::default();
        let mask = vec![true; bars.len()];
        let families = crate::hypotheses::FIVE_ENTRY_ROUTER_FAMILIES;
        let result = run_backtest_range_with_entry_families(
            "MRNA-USD", 35, &bars, &params, &families, 100.0, 0.95, 0.0, 0.0, &mask, None, None,
        );
        let mut previous_entry = None;
        for trade in &result.trades {
            assert!(!trade.entry_time.is_empty());
            let entry_ts: i64 = trade.entry_time.parse().unwrap();
            assert!(previous_entry.is_none_or(|previous| entry_ts >= previous));
            previous_entry = Some(entry_ts);
        }
        assert!(result.total_trades <= result.trades.len());
    }

    #[test]
    fn entry_atr_snapshot_uses_signal_bar_not_execution_bar() {
        let mut bars = mk_bars(20);
        let signal_bar = bars.len() - 1;
        let entry_bar = Bar::new(bars[signal_bar].ts + 60, 100.0, 140.0, 60.0, 100.0, 1_000.0);
        bars.push(entry_bar);
        let params = StrategyParams::default();
        let signal_snapshot =
            entry_risk_params(&params, &bars[..signal_bar + 1], 100.0, None, None);
        let leaked_snapshot = entry_risk_params(&params, &bars[..], 100.0, None, None);
        assert_ne!(signal_snapshot.stop_loss_pct, leaked_snapshot.stop_loss_pct);
        assert_ne!(
            signal_snapshot.take_profit_pct,
            leaked_snapshot.take_profit_pct
        );
    }

    #[test]
    fn oos_cutoff_ts_excludes_all_in_sample_trades() {
        let bars = mk_bars(120);
        let params = StrategyParams::default();
        let cutoff = bars[75].ts;
        let mask = vec![true; bars.len()];
        let oos_res = run_backtest_range(
            "NVDA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &mask,
            Some(cutoff),
            None,
        );
        for tr in &oos_res.trades {
            let entry_ts: i64 = tr.entry_time.parse().unwrap();
            assert!(
                entry_ts >= cutoff,
                "OOS trade entered before blind cutoff: {entry_ts} < {cutoff}"
            );
        }
    }

    #[test]
    fn multi_fold_walk_forward_stitches_equity_and_respects_end_ts() {
        let bars = mk_bars(150);
        let params = StrategyParams::default();
        let mask = vec![true; bars.len()];
        let boundaries = [45usize, 80, 115, 150];
        let mut capital = 100.0;
        let mut folds = Vec::new();
        for w in boundaries.windows(2) {
            let start_ts = bars[w[0]].ts;
            let end_ts = (w[1] < bars.len()).then(|| bars[w[1]].ts);
            let res = run_backtest_range(
                "ANT-USD",
                1,
                &bars,
                &params,
                capital,
                0.95,
                0.0,
                0.0,
                &mask,
                Some(start_ts),
                end_ts,
            );
            for tr in &res.trades {
                let entry_ts: i64 = tr.entry_time.parse().unwrap();
                let exit_ts: i64 = tr.exit_time.parse().unwrap();
                assert!(
                    entry_ts >= start_ts,
                    "Entry before fold start: {entry_ts} < {start_ts}"
                );
                if let Some(et) = end_ts {
                    assert!(exit_ts < et, "Exit leaked past fold end: {exit_ts} >= {et}");
                }
            }
            capital = res.ending_equity;
            folds.push(res);
        }
        let stitched = stitch_walk_forward_results("ANT-USD", 1, &params, 100.0, &folds);
        let ledger_equity = 100.0
            + stitched
                .trades
                .iter()
                .map(|trade| trade.net_pnl)
                .sum::<f64>();
        assert!((stitched.ending_equity - ledger_equity).abs() < 1e-9);
        let expected_ret = ((stitched.ending_equity - 100.0) / 100.0) * 100.0;
        assert!((stitched.total_return_pct - expected_ret).abs() < 1e-6);
        // The reported campaign metrics must come from the stitched execution
        // ledger, not from a zeroed summary placeholder. This catches the
        // historical aggregation defect where trade count/win rate/profit
        // factor were silently reported as zero despite executed trades.
        let (campaigns, win_rate, profit_factor) = stitched.campaign_metrics();
        assert_eq!(stitched.total_trades, campaigns);
        assert_eq!(stitched.win_rate.to_bits(), win_rate.to_bits());
        assert_eq!(stitched.profit_factor.to_bits(), profit_factor.to_bits());

        let duplicated = stitch_walk_forward_results(
            "ANT-USD",
            1,
            &params,
            100.0,
            &[folds[0].clone(), folds[0].clone()],
        );
        assert_eq!(duplicated.trades.len(), folds[0].trades.len());
        assert_eq!(duplicated.total_trades, folds[0].total_trades);
    }

    #[test]
    fn short_candle_liquidates_before_stop_loss_on_same_candle() {
        let mut candles: Vec<Bar> = (0..100)
            .map(|i| {
                let price = 120.0 - i as f64 * 0.2;
                Bar::new(
                    i * 60,
                    price + 0.1,
                    price + 0.3,
                    price - 0.3,
                    price,
                    1_000.0,
                )
            })
            .collect();
        // Force a sharp drop so short entry triggers, then a wide candle hitting both stop and TP.
        let params = StrategyParams {
            direction: crate::model::TradeDirection::Short,
            donchian_lookback: 10,
            entry_ema_fast: 2,
            entry_ema_slow: 5,
            stop_loss_pct: 0.01,
            take_profit_pct: 0.01,
            ..Default::default()
        };
        // Trigger short breakdown on bar 50
        candles[50] = Bar::new(50 * 60, 100.0, 100.2, 80.0, 81.0, 5_000.0);
        // Entry at bar 51 open (81.0); bar 51 high=95.0 (hits stop ~81.81) and low=70.0 (hits TP ~80.19)
        candles[51] = Bar::new(51 * 60, 81.0, 95.0, 70.0, 75.0, 5_000.0);
        let res = run_backtest("ANT-USD", 1, &candles, &params, 1_000.0, 0.5, 0.0, 0.0);
        assert!(
            !res.trades.is_empty(),
            "short setup should produce at least one trade"
        );
        let collision_trade = &res.trades[0];
        assert_eq!(collision_trade.reason, "LIQUIDATION");
        assert_eq!(collision_trade.exit_time, "3120");
        assert!(res.max_drawdown <= 100.0);
    }

    #[test]
    fn stitch_walk_forward_retains_partial_exits_and_funding_drawdown() {
        let params = StrategyParams::default();
        let fold = BacktestResult {
            symbol: "ANT-USD".into(),
            interval: 1,
            params: params.clone(),
            trades: vec![
                Trade {
                    entry_time: "100".into(),
                    exit_time: "200".into(),
                    entry_price: 100.0,
                    exit_price: 105.0,
                    qty: 0.5,
                    gross_pnl: 2.5,
                    costs: 0.1,
                    net_pnl: 2.4,
                    return_pct: 2.4,
                    reason: "GRID_TP".into(),
                    strategy_snapshot: None,
                },
                Trade {
                    entry_time: "100".into(),
                    exit_time: "300".into(),
                    entry_price: 100.0,
                    exit_price: 108.0,
                    qty: 0.5,
                    gross_pnl: 4.0,
                    costs: 0.1,
                    net_pnl: 3.9,
                    return_pct: 3.9,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                },
            ],
            total_return_pct: 0.0,
            win_rate: 100.0,
            profit_factor: 0.0,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 0.0,
            ending_equity: 96.3,
            funding_pnl: -10.0,
            opportunity_count: 0,
        };
        let stitched = stitch_walk_forward_results("ANT-USD", 1, &params, 100.0, &[fold]);
        assert_eq!(stitched.trades.len(), 2);
        assert!(stitched.max_drawdown > 0.0);
    }
}
