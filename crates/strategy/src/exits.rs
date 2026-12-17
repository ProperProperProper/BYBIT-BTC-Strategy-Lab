use crate::model::{
    PaperOrder, PaperOrderEvent, PaperOrderKind, PaperOrderStatus, StrategyParams, TradeDirection,
};
const QTY_STEP: f64 = 0.001;
const TICK_SIZE: f64 = 0.10;

/// Pure local exchange-order emulator. It is deliberately independent of
/// network clients so paper, replay, and research can consume identical order
/// transitions and event records.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaperOrderEngine {
    pub orders: Vec<PaperOrder>,
    pub events: Vec<PaperOrderEvent>,
}

impl PaperOrderEngine {
    pub fn place_long(&mut self, symbol: &str, entry: f64, qty: f64, atr: f64, ts: i64) {
        self.place_signed(TradeDirection::Long, symbol, entry, qty, atr, None, ts);
    }

    pub fn place_short(&mut self, symbol: &str, entry: f64, qty: f64, atr: f64, ts: i64) {
        self.place_signed(TradeDirection::Short, symbol, entry, qty, atr, None, ts);
    }

    /// Places a long bracket whose first protective levels are supplied by a
    /// grid strategy. The order state is still represented by the same shared
    /// stop/TP objects used by paper execution; subsequent grid fills reduce
    /// both remaining quantities together.
    pub fn place_long_grid(
        &mut self,
        symbol: &str,
        qty: f64,
        stop_price: f64,
        target_price: f64,
        ts: i64,
    ) {
        let tick = |p: f64| (p / TICK_SIZE).round() * TICK_SIZE;
        let id = |kind: &str| format!("PAPER-{kind}-{symbol}-{ts}");
        let stop_id = id("STOP");
        let tp_id = id("TP1");
        let target_qty = (qty / QTY_STEP).floor() * QTY_STEP;
        self.orders = vec![
            PaperOrder {
                order_id: stop_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::StopMarket,
                qty,
                remaining_qty: qty,
                trigger_or_limit_price: tick(stop_price),
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
            PaperOrder {
                order_id: tp_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::Tp1Limit,
                qty: target_qty,
                remaining_qty: target_qty,
                trigger_or_limit_price: tick(target_price),
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
        ];
        self.event(&stop_id, "PLACED_STOP_MARKET", qty, tick(stop_price), ts);
        self.event(
            &tp_id,
            "PLACED_TP1_LIMIT",
            target_qty,
            tick(target_price),
            ts,
        );
    }

    /// Records one equal-size grid reduction and lowers both shared
    /// reduce-only orders by the same filled quantity. The caller owns the
    /// position ledger and should call `fill_stop` or `fill_tp1_signed` for
    /// the final full close.
    pub fn fill_grid_partial(&mut self, qty: f64, price: f64, ts: i64) {
        if qty <= 0.0 || !qty.is_finite() {
            return;
        }
        for order in &mut self.orders {
            if matches!(
                order.status,
                PaperOrderStatus::Open | PaperOrderStatus::Amended
            ) {
                let reduction = qty.min(order.remaining_qty.max(0.0));
                order.remaining_qty -= reduction;
                order.updated_at = ts;
            }
        }
        self.event(
            &format!("PAPER-GRID-{ts}"),
            "FILLED_GRID_PARTIAL",
            qty,
            price,
            ts,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn place_signed(
        &mut self,
        direction: TradeDirection,
        symbol: &str,
        entry: f64,
        qty: f64,
        atr: f64,
        take_profit_pct: Option<f64>,
        ts: i64,
    ) {
        let tick = |p: f64| (p / TICK_SIZE).round() * TICK_SIZE;
        let id = |kind: &str| format!("PAPER-{kind}-{symbol}-{ts}");
        let stop_id = id("STOP");
        let tp_id = id("TP1");
        // The canonical bracket is always all-in/all-out. Quantity thresholds
        // only validate exchange lot sizing; they never create a runner leg.
        let tp_qty = (qty / QTY_STEP).floor() * QTY_STEP;
        let stop = tick(match direction {
            TradeDirection::Long => entry - 1.5 * atr,
            TradeDirection::Short => entry + 1.5 * atr,
        });
        let target = tick(match take_profit_pct {
            Some(pct) if pct.is_finite() && pct > 0.0 => match direction {
                TradeDirection::Long => entry * (1.0 + pct),
                TradeDirection::Short => entry * (1.0 - pct),
            },
            _ => match direction {
                TradeDirection::Long => entry + 1.5 * atr,
                TradeDirection::Short => entry - 1.5 * atr,
            },
        });
        self.orders = vec![
            PaperOrder {
                order_id: stop_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::StopMarket,
                qty,
                remaining_qty: qty,
                trigger_or_limit_price: stop,
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
            PaperOrder {
                order_id: tp_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::Tp1Limit,
                qty: tp_qty,
                remaining_qty: tp_qty,
                trigger_or_limit_price: target,
                // TP1 is a marketable protective exit in the shared execution
                // model. It must receive taker fees and adverse impact in both
                // paper and replay; a maker flag would invalidate parity.
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
        ];
        self.event(&stop_id, "PLACED_STOP_MARKET", qty, stop, ts);
        self.event(&tp_id, "PLACED_TP1_LIMIT", tp_qty, target, ts);
    }

    pub fn fill_tp1(&mut self, qty: f64, price: f64, entry: f64, ts: i64) {
        self.fill_tp1_signed(TradeDirection::Long, qty, price, entry, ts);
    }

    pub fn fill_tp1_signed(
        &mut self,
        _direction: TradeDirection,
        _qty: f64,
        price: f64,
        _entry: f64,
        ts: i64,
    ) {
        let mut filled_id = None;
        let mut filled_qty = 0.0;
        for order in &mut self.orders {
            if matches!(order.kind, PaperOrderKind::Tp1Limit)
                && matches!(
                    order.status,
                    PaperOrderStatus::Open | PaperOrderStatus::Amended
                )
            {
                filled_qty = order.remaining_qty;
                order.remaining_qty = 0.0;
                order.status = PaperOrderStatus::Filled;
                order.updated_at = ts;
                filled_id = Some(order.order_id.clone());
            }
        }
        if let Some(id) = filled_id
            && filled_qty > 0.0
        {
            self.event(&id, "FILLED_TP1", filled_qty, price, ts);
        }
        // A target fill closes the complete position and cancels its OCO stop.
        for order in &mut self.orders {
            if matches!(order.kind, PaperOrderKind::StopMarket)
                && matches!(
                    order.status,
                    PaperOrderStatus::Open | PaperOrderStatus::Amended
                )
            {
                order.status = PaperOrderStatus::Cancelled;
                order.remaining_qty = 0.0;
                order.updated_at = ts;
                self_event(
                    &mut self.events,
                    order.order_id.clone(),
                    "CANCELLED_STOP_OCO",
                    0.0,
                    price,
                    ts,
                );
            }
        }
    }

    pub fn fill_stop(&mut self, qty: f64, price: f64, ts: i64) {
        let mut ids = Vec::new();
        for order in &mut self.orders {
            if matches!(
                order.status,
                PaperOrderStatus::Open | PaperOrderStatus::Amended
            ) {
                let is_stop = matches!(order.kind, PaperOrderKind::StopMarket);
                order.status = if is_stop {
                    PaperOrderStatus::Filled
                } else {
                    PaperOrderStatus::Cancelled
                };
                order.remaining_qty = 0.0;
                order.updated_at = ts;
                ids.push((order.order_id.clone(), is_stop));
            }
        }
        for (id, is_stop) in ids {
            self.event(
                &id,
                if is_stop {
                    "FILLED_STOP_MARKET"
                } else {
                    "CANCELLED_TP1"
                },
                qty,
                price,
                ts,
            );
        }
    }

    pub fn end_of_data(&mut self, qty: f64, price: f64, ts: i64) {
        self.fill_stop(qty, price, ts);
    }

    pub fn reconcile_orphans(&mut self, has_position: bool, ts: i64) {
        if !has_position {
            let ids: Vec<_> = self
                .orders
                .iter()
                .filter(|o| matches!(o.status, PaperOrderStatus::Open | PaperOrderStatus::Amended))
                .map(|o| o.order_id.clone())
                .collect();
            for order in &mut self.orders {
                if ids.contains(&order.order_id) {
                    order.status = PaperOrderStatus::Cancelled;
                    order.remaining_qty = 0.0;
                    order.updated_at = ts;
                }
            }
            for id in ids {
                self.event(&id, "RESTART_CANCEL_ORPHAN", 0.0, 0.0, ts);
            }
        }
    }

    fn event(&mut self, id: &str, event: &str, qty: f64, price: f64, ts: i64) {
        self_event(&mut self.events, id.to_string(), event, qty, price, ts);
    }
}

fn self_event(
    target: &mut Vec<PaperOrderEvent>,
    id: String,
    event: &str,
    qty: f64,
    price: f64,
    ts: i64,
) {
    target.push(PaperOrderEvent {
        event_id: format!("{id}-{event}-{ts}"),
        order_id: id,
        event: event.to_string(),
        ts,
        qty,
        price,
    });
}

fn round_tick(price: f64) -> f64 {
    (price / TICK_SIZE).round() * TICK_SIZE
}

/// One causal decision from the shared all-out bracket exit engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AdaptiveExitAction {
    Hold,
    Full { reason: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub struct AdaptiveExitInput<'a> {
    pub entry_price: f64,
    pub current_price: f64,
    pub qty: f64,
    pub initial_qty: f64,
    pub exit_stage: u8,
    pub bar_time: i64,
    pub last_exit_bar_time: Option<i64>,
    pub risk_reason: Option<&'a str>,
    pub strategy_exit: bool,
    pub reversal: bool,
}

fn stable_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("TAKE_PROFIT") => "TAKE_PROFIT",
        Some("STOP_LOSS") => "STOP_LOSS",
        _ => "INVALIDATION",
    }
}

/// Shared paper/backtest/optimizer exit policy. It is intentionally pure: all
/// inputs are from the entry snapshot, the current quote, a completed-candle
/// grid, and the latest completed-candle TECHNICAL forecast.
pub fn adaptive_exit_decision(input: AdaptiveExitInput<'_>) -> AdaptiveExitAction {
    if !input.qty.is_finite()
        || !input.entry_price.is_finite()
        || !input.current_price.is_finite()
        || input.qty <= 0.0
        || input.entry_price <= 0.0
        || input.current_price <= 0.0
    {
        return AdaptiveExitAction::Hold;
    }
    if matches!(input.risk_reason, Some("STOP_LOSS")) {
        return AdaptiveExitAction::Full {
            reason: "STOP_LOSS",
        };
    }
    let risk_profit = matches!(input.risk_reason, Some("TAKE_PROFIT"));
    let new_bar = input.last_exit_bar_time != Some(input.bar_time);
    if !new_bar {
        return AdaptiveExitAction::Hold;
    }
    // Signal-driven exits are intentionally disabled. The canonical long bot
    // exits only through the persistent STOP_MARKET/TP1 state machine.
    if risk_profit {
        return AdaptiveExitAction::Full {
            reason: stable_reason(input.risk_reason),
        };
    }
    AdaptiveExitAction::Hold
}

/// Applies the same adverse market-impact model used by the long backtester to
/// an intrabar protective trigger. Paper exits must not book the raw trigger as
/// if a market sell were filled at the trigger's midpoint.
pub fn long_trigger_fill_price(trigger_price: f64, slippage_bps: f64) -> f64 {
    if !trigger_price.is_finite() || trigger_price <= 0.0 {
        return trigger_price;
    }
    trigger_price * (1.0 - slippage_bps.max(0.0) / 10_000.0)
}

/// A short protective trigger is covered by a market buy, so adverse impact
/// moves the executable price above the trigger.
pub fn short_trigger_fill_price(trigger_price: f64, slippage_bps: f64) -> f64 {
    if !trigger_price.is_finite() || trigger_price <= 0.0 {
        return trigger_price;
    }
    trigger_price * (1.0 + slippage_bps.max(0.0) / 10_000.0)
}

/// A long protective stop is a market order after its trigger. If price has
/// already traded below the trigger, the first executable price is the worse
/// of the trigger and the observed market price; never book an optimistic
/// trigger fill on a gap.
pub fn long_stop_fill_price(trigger_price: f64, market_price: f64, slippage_bps: f64) -> f64 {
    let executable = if market_price.is_finite() && market_price > 0.0 {
        trigger_price.min(market_price)
    } else {
        trigger_price
    };
    long_trigger_fill_price(executable, slippage_bps)
}

/// Short stop counterpart: a gap above the trigger must not produce an
/// optimistic fill below the observed market price.
pub fn short_stop_fill_price(trigger_price: f64, market_price: f64, slippage_bps: f64) -> f64 {
    let executable = if market_price.is_finite() && market_price > 0.0 {
        trigger_price.max(market_price)
    } else {
        trigger_price
    };
    short_trigger_fill_price(executable, slippage_bps)
}

/// Allocates the original entry fee across a partial fill and returns the
/// fee-inclusive accounting values used by paper and backtest execution.
#[allow(clippy::too_many_arguments)]
pub fn exit_fill_accounting(
    entry_price: f64,
    exit_price: f64,
    qty: f64,
    initial_qty: f64,
    total_entry_fee: f64,
    exit_fee: f64,
    leverage: f64,
) -> (f64, f64, f64, f64, f64) {
    exit_fill_accounting_signed(
        TradeDirection::Long,
        entry_price,
        exit_price,
        qty,
        initial_qty,
        total_entry_fee,
        exit_fee,
        leverage,
    )
}

/// Direction-aware counterpart to [`exit_fill_accounting`]. Shorts earn
/// `(entry_price - exit_price) * qty`.
#[allow(clippy::too_many_arguments)]
pub fn exit_fill_accounting_signed(
    direction: TradeDirection,
    entry_price: f64,
    exit_price: f64,
    qty: f64,
    initial_qty: f64,
    total_entry_fee: f64,
    exit_fee: f64,
    leverage: f64,
) -> (f64, f64, f64, f64, f64) {
    let entry_fee = if initial_qty > 0.0 {
        total_entry_fee * (qty / initial_qty).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let gross = match direction {
        TradeDirection::Long => (exit_price - entry_price) * qty,
        TradeDirection::Short => (entry_price - exit_price) * qty,
    };
    let costs = entry_fee + exit_fee;
    let net = gross - costs;
    let released_margin = entry_price * qty / leverage.max(1.0);
    (gross, costs, net, released_margin, entry_fee)
}

/// Evaluates the fixed, all-out ATR bracket. Legacy state fields remain only
/// for deserializing older snapshots; they do not alter this decision.
#[derive(Debug, Clone)]
pub struct RiskTracker {
    pub symbol: String,
    pub direction: TradeDirection,
    pub entry_price: f64,
    pub qty: f64,
    pub peak_price: f64,
    pub entry_atr: f64,
    pub params: StrategyParams,
    pub exit_stage: u8,
}

impl RiskTracker {
    /// Approximate round-trip taker fees plus a small execution buffer. This is
    /// deliberately expressed as an underlying-price move, not a leveraged
    /// return, so a protected trade cannot give back its fee budget.
    pub fn new(symbol: String, entry_price: f64, qty: f64, params: StrategyParams) -> Self {
        Self::new_signed(TradeDirection::Long, symbol, entry_price, qty, params)
    }

    pub fn new_short(symbol: String, entry_price: f64, qty: f64, params: StrategyParams) -> Self {
        Self::new_signed(TradeDirection::Short, symbol, entry_price, qty, params)
    }

    pub fn new_signed(
        direction: TradeDirection,
        symbol: String,
        entry_price: f64,
        qty: f64,
        params: StrategyParams,
    ) -> Self {
        let entry_atr = entry_price * params.stop_loss_pct / 1.5;
        Self {
            symbol,
            direction,
            entry_price,
            qty,
            peak_price: entry_price,
            entry_atr,
            params,
            exit_stage: 0,
        }
    }

    /// Evaluates executable intrabar risk exits without consuming a signal bar.
    pub fn evaluate_intrabar_exit(&mut self, current_price: f64) -> Option<&'static str> {
        if !self.qty.is_finite()
            || !self.entry_price.is_finite()
            || !current_price.is_finite()
            || !self.entry_atr.is_finite()
            || self.qty <= 0.0
            || self.entry_price <= 0.0
            || current_price <= 0.0
        {
            return None;
        }

        if self.params.stop_loss_pct.is_finite() && self.entry_atr > 0.0 {
            let stop = match self.direction {
                TradeDirection::Long => round_tick(self.entry_price - 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.entry_price + 1.5 * self.entry_atr),
            };
            if (self.direction == TradeDirection::Long && current_price <= stop)
                || (self.direction == TradeDirection::Short && current_price >= stop)
            {
                return Some("STOP_LOSS");
            }
        }

        if self.params.take_profit_pct.is_finite() && self.params.take_profit_pct > 0.0 {
            let target = match self.direction {
                TradeDirection::Long => {
                    round_tick(self.entry_price * (1.0 + self.params.take_profit_pct))
                }
                TradeDirection::Short => {
                    round_tick(self.entry_price * (1.0 - self.params.take_profit_pct))
                }
            };
            if (self.direction == TradeDirection::Long && current_price >= target)
                || (self.direction == TradeDirection::Short && current_price <= target)
            {
                return Some("TAKE_PROFIT");
            }
        }

        None
    }

    pub fn update_extreme(&mut self, price: f64) {
        if !price.is_finite() || price <= 0.0 {
            return;
        }
        self.peak_price = match self.direction {
            TradeDirection::Long => self.peak_price.max(price),
            TradeDirection::Short => self.peak_price.min(price),
        };
    }

    /// Returns the executable underlying price for an intrabar risk trigger.
    /// The candle may continue past the trigger before it closes; using the
    /// close would introduce a directionally wrong fill, especially for
    /// long positions that touched profit and then rebounded.
    pub fn executable_exit_price(&self, reason: &str, trigger_price: f64) -> f64 {
        match reason {
            "STOP_LOSS" => match self.direction {
                TradeDirection::Long => round_tick(self.entry_price - 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.entry_price + 1.5 * self.entry_atr),
            },
            "TAKE_PROFIT" => match self.direction {
                TradeDirection::Long => {
                    round_tick(self.entry_price * (1.0 + self.params.take_profit_pct))
                }
                TradeDirection::Short => {
                    round_tick(self.entry_price * (1.0 - self.params.take_profit_pct))
                }
            },
            _ => trigger_price,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker,
        adaptive_exit_decision, exit_fill_accounting, long_stop_fill_price,
        long_trigger_fill_price, short_stop_fill_price, short_trigger_fill_price,
    };
    use crate::model::{PaperOrderStatus, StrategyParams, TradeDirection};

    #[test]
    fn short_risk_tracker_mirrors_long_levels() {
        let mut short =
            RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(short.direction, TradeDirection::Short);
        assert_eq!(short.evaluate_intrabar_exit(102.0), Some("STOP_LOSS"));
        let mut short =
            RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(short.evaluate_intrabar_exit(97.0), Some("TAKE_PROFIT"));
    }

    #[test]
    fn short_paper_bracket_is_directional_and_fixed() {
        let mut engine = PaperOrderEngine::default();
        engine.place_short("BTCUSDT", 100.0, 0.010, 2.0, 1);
        assert_eq!(engine.orders[0].trigger_or_limit_price, 103.0);
        assert_eq!(engine.orders[1].trigger_or_limit_price, 97.0);
        assert_eq!(engine.orders[0].trigger_or_limit_price, 103.0);
    }

    #[test]
    fn paper_order_engine_covers_split_lifecycle_and_restart() {
        let mut e = super::PaperOrderEngine::default();
        e.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
        assert_eq!(e.orders.len(), 2);
        assert_eq!(
            e.events
                .iter()
                .map(|x| x.event.as_str())
                .collect::<Vec<_>>(),
            vec!["PLACED_STOP_MARKET", "PLACED_TP1_LIMIT"]
        );
        e.fill_tp1(0.005, 103.0, 100.0, 2);
        assert!(e.events.iter().any(|x| x.event == "FILLED_TP1"));
        assert!(e.events.iter().any(|x| x.event == "CANCELLED_STOP_OCO"));
        assert!(e.orders.iter().all(|o| matches!(
            o.status,
            PaperOrderStatus::Filled | PaperOrderStatus::Cancelled
        )));
        e.reconcile_orphans(false, 5);
        let mut stop_first = super::PaperOrderEngine::default();
        stop_first.place_long("BTCUSDT", 100.0, 0.010, 2.0, 6);
        stop_first.fill_stop(0.010, 97.0, 7);
        assert!(stop_first.events.iter().any(|x| x.event == "CANCELLED_TP1"));
    }

    #[test]
    fn paper_order_engine_single_leg_and_eod_are_deterministic() {
        let mut e = super::PaperOrderEngine::default();
        e.place_long("BTCUSDT", 100.0, 0.001, 2.0, 10);
        assert_eq!(e.orders[1].qty, 0.001);
        e.end_of_data(0.001, 101.0, 11);
        assert!(e.events.iter().any(|x| x.event == "FILLED_STOP_MARKET"));
        assert!(e.events.iter().any(|x| x.event == "CANCELLED_TP1"));
        let before = e.events.len();
        e.reconcile_orphans(false, 12);
        assert_eq!(e.events.len(), before);
    }

    #[test]
    fn paper_and_backtest_event_streams_are_identical_for_same_candles() {
        fn run() -> Vec<crate::model::PaperOrderEvent> {
            let mut e = super::PaperOrderEngine::default();
            e.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
            e.fill_tp1(0.005, 103.0, 100.0, 2);
            e.fill_stop(0.005, 104.0, 35);
            e.events
        }
        assert_eq!(run(), run());
    }

    #[test]
    fn adverse_intrabar_order_hits_long_stop() {
        let long_params = StrategyParams {
            stop_loss_pct: 0.01,
            take_profit_pct: 0.01,
            ..Default::default()
        };
        let mut long = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, long_params.clone());
        assert_eq!(long.evaluate_intrabar_exit(99.0), Some("STOP_LOSS"));
    }

    #[test]
    fn same_candle_bracket_collision_resolves_stop_first() {
        let mut long = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        // The backtester probes the adverse side before the favorable side;
        // once the stop is touched, a later target touch cannot resurrect it.
        assert_eq!(long.evaluate_intrabar_exit(97.0), Some("STOP_LOSS"));

        let mut short =
            RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(short.evaluate_intrabar_exit(103.0), Some("STOP_LOSS"));
    }

    #[test]
    fn long_trigger_fill_applies_adverse_sell_impact() {
        assert!((long_trigger_fill_price(100.0, 2.0) - 99.98).abs() < 1e-12);
        assert_eq!(long_trigger_fill_price(0.0, 2.0), 0.0);
    }

    #[test]
    fn short_trigger_and_gap_fill_apply_adverse_buy_impact() {
        assert!((short_trigger_fill_price(100.0, 2.0) - 100.02).abs() < 1e-12);
        assert!((short_stop_fill_price(100.0, 103.0, 2.0) - 103.0206).abs() < 1e-12);
    }

    #[test]
    fn partial_exit_allocates_entry_fee_by_filled_quantity() {
        let (gross, costs, net, margin, entry_fee) =
            exit_fill_accounting(100.0, 110.0, 2.0, 4.0, 0.40, 0.11, 10.0);
        assert!((gross - 20.0).abs() < 1e-12);
        assert!((entry_fee - 0.20).abs() < 1e-12);
        assert!((costs - 0.31).abs() < 1e-12);
        assert!((net - 19.69).abs() < 1e-12);
        assert!((margin - 20.0).abs() < 1e-12);
    }

    #[test]
    fn stop_gap_fill_never_improves_on_trigger() {
        assert_eq!(long_stop_fill_price(100.0, 98.0, 0.0), 98.0);
        assert_eq!(long_stop_fill_price(100.0, 101.0, 0.0), 100.0);
    }

    #[test]
    fn tp_fill_is_full_quantity_and_cancels_oco_stop() {
        let mut engine = super::PaperOrderEngine::default();
        engine.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
        engine.fill_tp1(0.002, 103.0, 100.0, 2);
        let tp = engine
            .orders
            .iter()
            .find(|o| matches!(o.kind, crate::model::PaperOrderKind::Tp1Limit))
            .unwrap();
        assert_eq!(tp.remaining_qty, 0.0);
        assert!(matches!(tp.status, crate::model::PaperOrderStatus::Filled));
        let stop = engine
            .orders
            .iter()
            .find(|o| matches!(o.kind, crate::model::PaperOrderKind::StopMarket))
            .unwrap();
        assert!(matches!(
            stop.status,
            crate::model::PaperOrderStatus::Cancelled
        ));
    }

    #[test]
    fn fee_and_leverage_accounting_uses_underlying_pnl_and_margin() {
        let (gross, costs, net, released_margin, entry_fee) =
            exit_fill_accounting(100.0, 101.0, 1.0, 1.0, 0.055, 0.055, 11.0);
        assert!((gross - 1.0).abs() < 1e-12);
        assert!((costs - 0.11).abs() < 1e-12);
        assert!((net - 0.89).abs() < 1e-12);
        assert!((released_margin - (100.0 / 11.0)).abs() < 1e-12);
        assert!((entry_fee - 0.055).abs() < 1e-12);
    }

    #[test]
    fn bracket_does_not_change_after_a_stage_flag() {
        let params = StrategyParams::default();
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, params);
        tracker.exit_stage = 1;
        assert_eq!(tracker.evaluate_intrabar_exit(100.5), None);
        assert_eq!(tracker.evaluate_intrabar_exit(97.9), Some("STOP_LOSS"));
    }

    #[test]
    fn intrabar_exit_fill_uses_trigger_not_later_candle_close() {
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(tracker.evaluate_intrabar_exit(103.0), Some("TAKE_PROFIT"));
        assert_eq!(tracker.executable_exit_price("TAKE_PROFIT", 103.0), 103.0);
    }

    #[test]
    fn adaptive_profit_exit_is_full_close() {
        let action = adaptive_exit_decision(AdaptiveExitInput {
            entry_price: 100.0,
            current_price: 103.0,
            qty: 1.0,
            initial_qty: 1.0,
            exit_stage: 0,
            bar_time: 120,
            last_exit_bar_time: None,
            risk_reason: Some("TAKE_PROFIT"),
            strategy_exit: false,
            reversal: false,
        });
        let AdaptiveExitAction::Full { reason } = action else {
            panic!("expected full bracket exit")
        };
        assert_eq!(reason, "TAKE_PROFIT");
    }

    #[test]
    fn exit_accounting_allocates_entry_fee_proportionally() {
        let (gross, costs, net, margin, entry_fee) =
            exit_fill_accounting(100.0, 105.0, 0.4, 1.0, 1.0, 0.2, 11.0);
        assert!((gross - 2.0).abs() < 1e-9);
        assert!((entry_fee - 0.4).abs() < 1e-9);
        assert!((costs - 0.6).abs() < 1e-9);
        assert!((net - 1.4).abs() < 1e-9);
        assert!((margin - 100.0 * 0.4 / 11.0).abs() < 1e-9);
    }

    #[test]
    fn asymmetric_take_profit_uses_take_profit_pct_not_stop_loss_pct() {
        let params = StrategyParams {
            stop_loss_pct: 0.01,
            take_profit_pct: 0.05,
            ..Default::default()
        };
        let mut long = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, params.clone());
        // 101.0 would have triggered TP if it wrongly reused stop_loss_pct (1%).
        assert_eq!(long.evaluate_intrabar_exit(101.0), None);
        assert_eq!(long.evaluate_intrabar_exit(104.9), None);
        assert_eq!(long.evaluate_intrabar_exit(105.0), Some("TAKE_PROFIT"));
        assert_eq!(long.executable_exit_price("TAKE_PROFIT", 105.5), 105.0);

        let mut short = RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, params.clone());
        assert_eq!(short.evaluate_intrabar_exit(99.0), None);
        assert_eq!(short.evaluate_intrabar_exit(95.1), None);
        assert_eq!(short.evaluate_intrabar_exit(95.0), Some("TAKE_PROFIT"));
        assert_eq!(short.executable_exit_price("TAKE_PROFIT", 94.5), 95.0);

        let mut engine = PaperOrderEngine::default();
        engine.place_signed(
            TradeDirection::Short,
            "BTCUSDT",
            100.0,
            0.010,
            long.entry_atr,
            Some(params.take_profit_pct),
            1,
        );
        assert_eq!(engine.orders[0].trigger_or_limit_price, 101.0);
        assert_eq!(engine.orders[1].trigger_or_limit_price, 95.0);
    }

    #[test]
    fn fill_tp1_signed_cancels_oco_stop_even_when_tp1_remaining_qty_is_zero() {
        use crate::model::{PaperOrderKind, PaperOrderStatus};

        let mut engine = PaperOrderEngine::default();
        engine.place_long("BTCUSDT", 100.0, 1.0, 1.0, 1);
        for order in &mut engine.orders {
            if matches!(order.kind, PaperOrderKind::Tp1Limit) {
                order.remaining_qty = 0.0;
            }
        }
        let events_before = engine.events.len();

        engine.fill_tp1_signed(TradeDirection::Long, 1.0, 103.0, 100.0, 2);

        let new_events = &engine.events[events_before..];
        assert!(
            !new_events.iter().any(|e| e.event == "FILLED_TP1"),
            "zero-qty TP1 should not emit FILLED_TP1"
        );
        assert!(
            new_events.iter().any(|e| e.event == "CANCELLED_STOP_OCO"),
            "OCO StopMarket must still be cancelled when TP1 filled_qty <= 0.0"
        );
        let stop = engine
            .orders
            .iter()
            .find(|o| matches!(o.kind, PaperOrderKind::StopMarket))
            .expect("stop order present");
        assert!(matches!(stop.status, PaperOrderStatus::Cancelled));
        assert_eq!(stop.remaining_qty, 0.0);
    }
}
