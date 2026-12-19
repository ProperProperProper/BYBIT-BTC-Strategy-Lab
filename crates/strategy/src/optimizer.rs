use crate::backtest::{run_backtest_range, stitch_walk_forward_results};
use crate::model::{
    ATR_PERIOD_BOUNDS, ATR_REGIME_PERIOD_BOUNDS, BacktestResult, DEFAULT_TESTING_BALANCE,
    EFFICIENCY_PERIOD_BOUNDS, EMA_PERIOD_BOUNDS, ENTRY_DONCHIAN_LOOKBACK_BOUNDS,
    ENTRY_EMA_FAST_BOUNDS, ENTRY_EMA_SLOW_BOUNDS, MIN_REL_VOLUME_BOUNDS, PromotionGate,
    StrategyParams, TradeDirection, VOLATILITY_BAND_PERIOD_BOUNDS, VOLUME_MULTIPLIER_BOUNDS,
    VWAP_WINDOW_BOUNDS,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use tr_core::{Bar, Timeframe};

fn candidate_index(attempt: u64, salt: u64, span: usize) -> usize {
    if span == 0 {
        return 0;
    }
    // Mix the attempt and dimension independently. The previous affine modulo
    // sequence made adjacent candidates highly correlated across dimensions,
    // so a large nominal budget did not explore the space effectively.
    let mut z = attempt.wrapping_add(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(salt.wrapping_add(1)));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11ebu64);
    z = z ^ (z >> 31);
    (z % span as u64) as usize
}

fn candidate_pct(attempt: u64, salt: u64, min: f64, max: f64) -> f64 {
    let steps = ((max - min) * 10_000.0).round() as usize;
    (min + candidate_index(attempt, salt, steps + 1) as f64 / 10_000.0).min(max)
}

fn sampled_entry_family(attempt: u64) -> crate::hypotheses::EntryFamily {
    match attempt % 6 {
        0 => crate::hypotheses::EntryFamily::Donchian,
        1 => crate::hypotheses::EntryFamily::EmaMomentum,
        2 => crate::hypotheses::EntryFamily::VolatilityVolume,
        3 => crate::hypotheses::EntryFamily::DonchianEma,
        4 => crate::hypotheses::EntryFamily::DonchianVolume,
        _ => crate::hypotheses::EntryFamily::EmaVolume,
    }
}

fn sampled_exit_model(attempt: u64) -> crate::hypotheses::ExitModel {
    // Decouple exit_model from entry_family (period 6) so all 12 pairs appear.
    match (attempt / 6) % 2 {
        0 => crate::hypotheses::ExitModel::FixedBracket,
        _ => crate::hypotheses::ExitModel::AtrBracket,
    }
}

/// Aggregates canonical 1-minute bars into a higher minute interval.
pub fn aggregate_bars(bars_1m: &[Bar], interval_minutes: usize) -> Vec<Bar> {
    if bars_1m.is_empty() {
        return Vec::new();
    }
    if interval_minutes <= 1 {
        return bars_1m.to_vec();
    }

    let interval_sec = (interval_minutes as i64) * 60;
    let mut aggregated = Vec::new();

    let mut current_bucket: Option<i64> = None;
    let mut o = 0.0;
    let mut h = f64::NEG_INFINITY;
    let mut l = f64::INFINITY;
    let mut c = 0.0;
    let mut v = 0.0;

    for bar in bars_1m {
        let bucket = bar.ts - (bar.ts % interval_sec);

        match current_bucket {
            Some(b) if b == bucket => {
                h = h.max(bar.high);
                l = l.min(bar.low);
                c = bar.close;
                v += bar.volume;
            }
            Some(b) => {
                aggregated.push(Bar {
                    ts: b,
                    open: o,
                    high: h,
                    low: l,
                    close: c,
                    volume: v,
                });
                current_bucket = Some(bucket);
                o = bar.open;
                h = bar.high;
                l = bar.low;
                c = bar.close;
                v = bar.volume;
            }
            None => {
                current_bucket = Some(bucket);
                o = bar.open;
                h = bar.high;
                l = bar.low;
                c = bar.close;
                v = bar.volume;
            }
        }
    }

    if let Some(b) = current_bucket {
        aggregated.push(Bar {
            ts: b,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: v,
        });
    }

    aggregated
}

/// The single BTCUSDT research/live timeframe, aggregated from canonical
/// 1-minute candles. Backtesting, optimization, and paper execution are all
/// deliberately locked to 35 minutes.
pub const STRATEGY_INTERVALS: [usize; 1] = [35];
// Thirty-five-minute BTCUSDT research bounds. The lower bound is one candle (the
// one-candle warmup); the upper bounds cover
// the full five-day decision window without allowing stale context.

static OPTIMIZER_COMPLETED: AtomicUsize = AtomicUsize::new(0);
static OPTIMIZER_TOTAL: AtomicUsize = AtomicUsize::new(0);

pub fn reset_optimizer_progress(total: usize) {
    OPTIMIZER_COMPLETED.store(0, Ordering::Relaxed);
    OPTIMIZER_TOTAL.store(total, Ordering::Relaxed);
}

pub fn optimizer_progress() -> (usize, usize) {
    (
        OPTIMIZER_COMPLETED.load(Ordering::Relaxed),
        OPTIMIZER_TOTAL.load(Ordering::Relaxed),
    )
}

pub(crate) fn record_optimizer_candidate() {
    OPTIMIZER_COMPLETED.fetch_add(1, Ordering::Relaxed);
}

/// Returns the only allowed optimization/live interval for BTCUSDT.
pub fn active_intervals_for_ts(ts: i64) -> &'static [usize] {
    let _ = ts;
    &STRATEGY_INTERVALS
}

/// Normalizes every legacy or user-provided interval to the single 35-minute strategy interval.
pub fn normalize_strategy_interval(interval: usize) -> usize {
    STRATEGY_INTERVALS
        .iter()
        .copied()
        .min_by_key(|candidate| candidate.abs_diff(interval))
        .unwrap_or(STRATEGY_INTERVALS[0])
}

/// Formats a strategy interval for display (`N` -> `"Nm"`).
pub fn format_interval_label(interval: usize) -> String {
    let iv = normalize_strategy_interval(interval);
    format!("{iv}m")
}

/// Maps a supported strategy interval to its persisted/chart timeframe key.
pub fn strategy_timeframe(interval: usize) -> Timeframe {
    let normalized = normalize_strategy_interval(interval);
    Timeframe::ALL
        .iter()
        .copied()
        .find(|tf| tf.minutes() as usize == normalized)
        .unwrap_or(Timeframe::M5)
}

/// Merges two OHLCV bar series chronologically by timestamp, letting `overlay` overwrite matching bars.
pub fn merge_bar_series(base: &[Bar], overlay: &[Bar]) -> Vec<Bar> {
    let mut merged = base.to_vec();
    for bar in overlay {
        if let Some(existing) = merged.iter_mut().find(|b| b.ts == bar.ts) {
            *existing = *bar;
        } else {
            merged.push(*bar);
        }
    }
    merged.sort_by_key(|b| b.ts);
    merged
}

/// Resolves bars for `interval` strictly by aggregating the canonical 1-minute series.
pub fn resolve_interval_bars(
    bars_1m: &[Bar],
    _legacy_bars_1h: Option<&[Bar]>,
    interval: usize,
) -> Vec<Bar> {
    // A replay with a repaired/implicitly skipped minute is not equivalent to
    // paper execution.  Fail closed before aggregation so a partial window
    // cannot masquerade as continuous evidence.
    if bars_1m.len() < 2
        || bars_1m.windows(2).any(|pair| {
            pair[1].ts - pair[0].ts != 60
                || pair[0].ts.rem_euclid(60) != 0
                || !pair[0].open.is_finite()
                || !pair[0].high.is_finite()
                || !pair[0].low.is_finite()
                || !pair[0].close.is_finite()
                || !pair[0].volume.is_finite()
                || !valid_ohlcv_bar(&pair[0])
        })
        || bars_1m.last().is_some_and(|bar| {
            !bar.open.is_finite()
                || !bar.high.is_finite()
                || !bar.low.is_finite()
                || !bar.close.is_finite()
                || !bar.volume.is_finite()
                || bar.ts.rem_euclid(60) != 0
                || !valid_ohlcv_bar(bar)
        })
    {
        return Vec::new();
    }
    let iv = normalize_strategy_interval(interval);
    let mut bars = aggregate_bars(bars_1m, iv);
    // The newest bucket may still be forming. Paper execution removes it
    // before evaluating signals, so research/chart inputs must use the same
    // closed-candle view. Keeping this boundary here prevents an optimizer
    // from scoring information paper trading could not yet have observed.
    bars.pop();
    bars
}

fn valid_ohlcv_bar(bar: &Bar) -> bool {
    bar.open > 0.0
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

/// Runs a research interval sweep across [`STRATEGY_INTERVALS`].
/// Distributes execution across multiple Apple Silicon E-cores using scoped parallel workers
/// with Darwin background QoS to prevent single-core hotspots, thermal throttling, and fan spin-up.
pub fn run_interval_sweep(
    symbol: &str,
    bars_1m: &[Bar],
    intervals: &[usize],
    params: &StrategyParams,
    capital: f64,
) -> Vec<BacktestResult> {
    run_interval_sweep_with_hourly(symbol, bars_1m, None, intervals, params, capital)
}

/// Runs a research interval sweep, aggregating every candidate from `bars_1m`.
pub fn run_interval_sweep_with_hourly(
    symbol: &str,
    bars_1m: &[Bar],
    _legacy_bars_1h: Option<&[Bar]>,
    intervals: &[usize],
    params: &StrategyParams,
    capital: f64,
) -> Vec<BacktestResult> {
    if intervals.is_empty() {
        return Vec::new();
    }

    let topo = crate::governor::detect_cpu_topology();
    // Distribute across available E-cores
    let num_workers = topo.e_cores.min(intervals.len()).max(1);
    let (thermal, _) = crate::governor::check_thermal_status();

    // Partition intervals across worker threads
    let chunks: Vec<Vec<usize>> = {
        let mut groups = vec![Vec::new(); num_workers];
        for (i, &intv) in intervals.iter().enumerate() {
            groups[i % num_workers].push(intv);
        }
        groups.into_iter().filter(|g| !g.is_empty()).collect()
    };

    let results = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for group in chunks {
            handles.push(s.spawn(move || {
                // Direct each worker thread to Apple Silicon E-cores under Darwin background QoS
                crate::governor::apply_cooling_qos();

                let mut partial = Vec::new();
                for &raw_interval in &group {
                    let interval = normalize_strategy_interval(raw_interval);
                    let eval_bars = resolve_interval_bars(bars_1m, None, interval);
                    if eval_bars.len() < 120 {
                        continue;
                    }
                    // TECHNICAL can bias candidate generation, but it is not an
                    // entry veto. Replay must use the core paper signal.
                    let entry_mask = vec![true; eval_bars.len()];
                    let res = run_backtest_range(
                        symbol,
                        interval,
                        &eval_bars,
                        params,
                        capital,
                        tr_data::EXECUTION_ALLOCATION,
                        tr_data::BACKTEST_SLIPPAGE_BPS,
                        tr_data::EXECUTION_COMMISSION,
                        &entry_mask,
                        None,
                        None,
                    );
                    partial.push(res);
                    crate::governor::pace_for_cooling(thermal);
                }
                partial
            }));
        }

        let mut all = Vec::new();
        for handle in handles {
            if let Ok(batch) = handle.join() {
                all.extend(batch);
            }
        }
        all
    });

    let mut sorted = results;
    // Sort descending by total return %
    sorted.sort_by(|a, b| {
        b.total_return_pct
            .partial_cmp(&a.total_return_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    sorted
}

/// Generates randomized candidate parameter sets spanning full strategy bounds.
pub fn generate_candidates(count: usize, base: &StrategyParams) -> Vec<StrategyParams> {
    let mut candidates = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);

    let mut attempt = 0u64;
    while candidates.len() < count {
        // Exit geometry is fixed by the production ATR14 blueprint and is not
        // an optimizer dimension. The percentages are replaced with the
        // entry-time ATR distances by the execution engine.
        let take_profit = candidate_pct(attempt, 3, 0.002, 0.180) * 0.70;
        let stop_loss = candidate_pct(attempt, 4, 0.002, 0.120);
        // Keep the search unique for large randomized budgets. The old
        // nine-value table could never produce 200,000 distinct candidates
        // and therefore spun forever before evaluation began.
        let min_rel_volume =
            candidate_pct(attempt, 5, MIN_REL_VOLUME_BOUNDS.0, MIN_REL_VOLUME_BOUNDS.1);
        attempt = attempt.wrapping_add(1);
        let candidate = StrategyParams {
            direction: base.direction,
            entry_family: sampled_entry_family(attempt),
            exit_model: sampled_exit_model(attempt),
            // Keep the randomized search balanced so every cycle tests both
            // directions instead of relying on a probabilistic split.
            stop_loss_pct: stop_loss,
            take_profit_pct: take_profit,
            trailing_activation_pct: base.trailing_activation_pct,
            trailing_stop_pct: base.trailing_stop_pct,
            min_rel_volume,
            donchian_lookback: ENTRY_DONCHIAN_LOOKBACK_BOUNDS.0
                + candidate_index(
                    attempt,
                    6,
                    ENTRY_DONCHIAN_LOOKBACK_BOUNDS.1 - ENTRY_DONCHIAN_LOOKBACK_BOUNDS.0 + 1,
                ),
            entry_ema_fast: ENTRY_EMA_FAST_BOUNDS.0
                + candidate_index(
                    attempt,
                    14,
                    ENTRY_EMA_FAST_BOUNDS.1 - ENTRY_EMA_FAST_BOUNDS.0 + 1,
                ),
            entry_ema_slow: ENTRY_EMA_SLOW_BOUNDS.0
                + candidate_index(
                    attempt,
                    15,
                    ENTRY_EMA_SLOW_BOUNDS.1 - ENTRY_EMA_SLOW_BOUNDS.0 + 1,
                ),
            atr_period: ATR_PERIOD_BOUNDS.0
                + candidate_index(attempt, 7, ATR_PERIOD_BOUNDS.1 - ATR_PERIOD_BOUNDS.0 + 1),
            atr_regime_period: ATR_REGIME_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    8,
                    ATR_REGIME_PERIOD_BOUNDS.1 - ATR_REGIME_PERIOD_BOUNDS.0 + 1,
                ),
            efficiency_period: EFFICIENCY_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    9,
                    EFFICIENCY_PERIOD_BOUNDS.1 - EFFICIENCY_PERIOD_BOUNDS.0 + 1,
                ),
            ema_period: EMA_PERIOD_BOUNDS.0
                + candidate_index(attempt, 10, EMA_PERIOD_BOUNDS.1 - EMA_PERIOD_BOUNDS.0 + 1),
            vwap_window: VWAP_WINDOW_BOUNDS.0
                + candidate_index(attempt, 11, VWAP_WINDOW_BOUNDS.1 - VWAP_WINDOW_BOUNDS.0 + 1),
            volatility_band_period: VOLATILITY_BAND_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    12,
                    VOLATILITY_BAND_PERIOD_BOUNDS.1 - VOLATILITY_BAND_PERIOD_BOUNDS.0 + 1,
                ),
            volume_multiplier: candidate_pct(
                attempt,
                13,
                VOLUME_MULTIPLIER_BOUNDS.0,
                VOLUME_MULTIPLIER_BOUNDS.1,
            ),
        };
        let key = serde_json::to_string(&candidate).unwrap_or_default();
        if seen.insert(key) {
            candidates.push(candidate);
        }
    }

    candidates
}

/// Shared winner gate used by optimization, promotion, ranking, and storage.
pub fn is_promotion_eligible(res: &BacktestResult) -> bool {
    // Promotion is a campaign-level decision.  A position may have several
    // fills; checking individual
    // fills can incorrectly promote a campaign whose aggregate result loses.
    // Do not trust a summary-only trade count: an eligible result must carry a
    // real completed ledger with at least one profitable campaign.
    let (_, _, campaign_profit_factor) = res.campaign_metrics();
    !res.contains_liquidation()
        && res.total_return_pct > 0.0
        && !res.trades.is_empty()
        && campaign_profit_factor >= 1.0
        && res.max_drawdown.is_finite()
        && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&res.max_drawdown)
}

/// Ranking objective for safe candidates. Safety is deliberately checked
/// before this score is used: this function cannot make an unsafe result
/// eligible. Among safe results it searches for materially higher net profit
/// while preferring cleaner profit (campaign PF/win rate) and lower DD.
fn improvement_score(res: &BacktestResult) -> f64 {
    if !is_promotion_eligible(res)
        || !res.profit_factor.is_finite()
        || !res.win_rate.is_finite()
        || !res.max_drawdown.is_finite()
    {
        return f64::NEG_INFINITY;
    }
    let (_, _, campaign_pf) = res.campaign_metrics();
    if !campaign_pf.is_finite() {
        return f64::NEG_INFINITY;
    }
    // Net return remains dominant. The other terms break ties in favour of
    // repeatable, low-loss outcomes rather than allowing a single large,
    // fragile winner to dominate the search.
    let quality = campaign_pf.clamp(0.0, 5.0) * 1.5
        + res.profit_factor.clamp(0.0, 5.0) * 0.5
        + res.win_rate.clamp(0.0, 1.0) * 2.0;
    let risk_penalty = res.max_drawdown * 2.0;
    res.total_return_pct * 10.0 + quality - risk_penalty
}

/// Return improvement over the active baseline in percentage points.
/// Ranking by this value keeps research focused on genuinely better profit,
/// rather than merely selecting the largest absolute return from a different
/// market window or regime.
pub fn profit_improvement_pct(candidate: &BacktestResult, baseline: &BacktestResult) -> f64 {
    candidate.total_return_pct - baseline.total_return_pct
}

/// Selects the long-only result that is allowed to qualify active promotion.
pub fn is_active_promotion_eligible(
    _long_result: &BacktestResult,
    _short_result: &BacktestResult,
    _combined_result: &BacktestResult,
) -> bool {
    is_promotion_eligible(_long_result)
}

/// Result of evaluating an instrument against Alpha Strategy quantitative requirements.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QualificationResult {
    pub symbol: String,
    pub qualified: bool,
    pub reason: String,
    pub win_rate: f64,
    pub total_trades: usize,
    pub total_return_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
    /// Observed executable opportunities in the replay window. This is kept
    /// separate from hard safety: a sparse market can legitimately produce
    /// very few campaigns.
    pub opportunity_count: usize,
    pub evidence_class: String,
}

fn promotion_failure_reasons(res: &BacktestResult) -> Vec<String> {
    let (campaigns, _, campaign_profit_factor) = res.campaign_metrics();
    let mut reasons = Vec::new();
    if res.contains_liquidation() {
        reasons.push("HARD_SAFETY: liquidation present".to_string());
    }
    if !res.max_drawdown.is_finite()
        || !(0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&res.max_drawdown)
    {
        reasons.push(format!(
            "HARD_SAFETY: drawdown {:.2}% is outside the strict cap",
            res.max_drawdown
        ));
    }
    if campaigns < crate::model::MIN_BACKTEST_TRADES {
        reasons.push(format!(
            "SOFT_EVIDENCE: campaigns {} < {}",
            campaigns,
            crate::model::MIN_BACKTEST_TRADES
        ));
    }
    if res.total_return_pct <= 0.0 {
        reasons.push(format!(
            "SOFT_EVIDENCE: net return {:+.2}% <= 0.0%",
            res.total_return_pct
        ));
    }
    if res.trades.is_empty() {
        reasons
            .push("HARD_SAFETY: completed trade ledger is empty/structurally invalid".to_string());
    }
    if campaign_profit_factor < 1.0 {
        reasons.push(format!(
            "SOFT_EVIDENCE: campaign profit factor {:.2} < 1.00",
            campaign_profit_factor
        ));
    }
    reasons
}

/// Evaluates whether a backtest result satisfies the shared promotion gates.
pub fn evaluate_alpha_strat_qualification(res: &BacktestResult) -> QualificationResult {
    let opportunity_count = res.opportunity_count;
    let evidence_class = if opportunity_count < crate::model::MIN_BACKTEST_TRADES {
        "WEAK_EVIDENCE/LOW_OPPORTUNITY".to_string()
    } else {
        "SUFFICIENT_OPPORTUNITY".to_string()
    };
    if !is_promotion_eligible(res) {
        let reasons = promotion_failure_reasons(res);
        let reason = format!("Culled: {}", reasons.join("; "));
        return QualificationResult {
            symbol: res.symbol.clone(),
            qualified: false,
            reason,
            win_rate: res.win_rate,
            total_trades: res.total_trades,
            total_return_pct: res.total_return_pct,
            profit_factor: res.profit_factor,
            max_drawdown_pct: res.max_drawdown,
            opportunity_count,
            evidence_class,
        };
    }

    QualificationResult {
        symbol: res.symbol.clone(),
        qualified: true,
        reason: format!(
            "Qualified: {}Return {:+.2}%, Max DD {:.2}%, Campaigns: {}, Fills: {}, Win Rate {:.1}%, PF: {:.2}",
            if res.opportunity_count < crate::model::MIN_BACKTEST_TRADES {
                "SOFT_EVIDENCE: "
            } else {
                ""
            },
            res.total_return_pct,
            res.max_drawdown,
            res.entry_campaign_count(),
            res.total_trades,
            res.win_rate,
            res.profit_factor
        ),
        win_rate: res.win_rate,
        total_trades: res.total_trades,
        total_return_pct: res.total_return_pct,
        profit_factor: res.profit_factor,
        max_drawdown_pct: res.max_drawdown,
        opportunity_count,
        evidence_class,
    }
}

/// Evaluates if a backtest result qualifies for paper strategy promotion according to evidence gates.
pub fn evaluate_promotion_gate(
    candidate: &BacktestResult,
    baseline: &BacktestResult,
    completed_sessions: usize,
) -> PromotionGate {
    if !is_promotion_eligible(candidate) {
        let reasons = promotion_failure_reasons(candidate);
        let reason = reasons.join("; ");
        return PromotionGate {
            allowed: false,
            reason,
            beats_baseline: false,
        };
    }

    let improvement = profit_improvement_pct(candidate, baseline);
    let beats = improvement > 0.0;
    if !beats {
        return PromotionGate {
            allowed: false,
            reason: format!(
                "candidate improvement ({:+.2}pp) does not beat active baseline ({:.2}%)",
                improvement, baseline.total_return_pct
            ),
            beats_baseline: false,
        };
    }

    PromotionGate {
        allowed: true,
        reason: format!(
            "meets safety/economic checks: {} sessions, {} campaigns ({} fills), {:+.2}pp profit improvement (baseline {:.2}%)",
            completed_sessions,
            candidate.entry_campaign_count(),
            candidate.total_trades,
            improvement,
            baseline.total_return_pct
        ),
        beats_baseline: true,
    }
}

/// Generates candidate parameter sets biased by TECHNICAL's latent regime (`direction`, `regime_surprise`,
/// `surprise_p90`, `confidence`) and seeded by persisted profitable local parameters plus local perturbations.
pub fn generate_technical_informed_candidates(
    count: usize,
    base: &StrategyParams,
    _technical: Option<&()>,
    local_seeds: &[StrategyParams],
) -> Vec<StrategyParams> {
    let mut out = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    for seed in local_seeds
        .iter()
        .filter(|seed| seed.direction == TradeDirection::Long)
        .take(count)
    {
        let key = serde_json::to_string(seed).unwrap_or_default();
        if seen.insert(key) {
            out.push(seed.clone());
        }
    }
    let mut attempt = out.len() as u64;
    while out.len() < count {
        // Exit geometry is a hard production contract, not an optimizer
        // dimension. ATR14 determines the actual percentages at entry.
        let stop_loss_pct = candidate_pct(attempt, 21, 0.002, 0.120);
        let take_profit_pct = candidate_pct(attempt, 22, 0.002, 0.180) * 0.70;
        // A continuous deterministic sequence gives every requested
        // candidate a distinct volume threshold without an unbounded retry
        // loop once the pool exceeds the old nine-value table.
        let min_rel_volume = candidate_pct(
            attempt,
            25,
            MIN_REL_VOLUME_BOUNDS.0,
            MIN_REL_VOLUME_BOUNDS.1,
        );
        attempt = attempt.wrapping_add(1);
        let candidate = StrategyParams {
            direction: base.direction,
            entry_family: sampled_entry_family(attempt),
            exit_model: sampled_exit_model(attempt),
            stop_loss_pct,
            take_profit_pct,
            trailing_activation_pct: base.trailing_activation_pct,
            trailing_stop_pct: base.trailing_stop_pct,
            min_rel_volume,
            donchian_lookback: ENTRY_DONCHIAN_LOOKBACK_BOUNDS.0
                + candidate_index(
                    attempt,
                    26,
                    ENTRY_DONCHIAN_LOOKBACK_BOUNDS.1 - ENTRY_DONCHIAN_LOOKBACK_BOUNDS.0 + 1,
                ),
            entry_ema_fast: ENTRY_EMA_FAST_BOUNDS.0
                + candidate_index(
                    attempt,
                    34,
                    ENTRY_EMA_FAST_BOUNDS.1 - ENTRY_EMA_FAST_BOUNDS.0 + 1,
                ),
            entry_ema_slow: ENTRY_EMA_SLOW_BOUNDS.0
                + candidate_index(
                    attempt,
                    35,
                    ENTRY_EMA_SLOW_BOUNDS.1 - ENTRY_EMA_SLOW_BOUNDS.0 + 1,
                ),
            atr_period: ATR_PERIOD_BOUNDS.0
                + candidate_index(attempt, 27, ATR_PERIOD_BOUNDS.1 - ATR_PERIOD_BOUNDS.0 + 1),
            atr_regime_period: ATR_REGIME_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    28,
                    ATR_REGIME_PERIOD_BOUNDS.1 - ATR_REGIME_PERIOD_BOUNDS.0 + 1,
                ),
            efficiency_period: EFFICIENCY_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    29,
                    EFFICIENCY_PERIOD_BOUNDS.1 - EFFICIENCY_PERIOD_BOUNDS.0 + 1,
                ),
            ema_period: EMA_PERIOD_BOUNDS.0
                + candidate_index(attempt, 30, EMA_PERIOD_BOUNDS.1 - EMA_PERIOD_BOUNDS.0 + 1),
            vwap_window: VWAP_WINDOW_BOUNDS.0
                + candidate_index(attempt, 31, VWAP_WINDOW_BOUNDS.1 - VWAP_WINDOW_BOUNDS.0 + 1),
            volatility_band_period: VOLATILITY_BAND_PERIOD_BOUNDS.0
                + candidate_index(
                    attempt,
                    32,
                    VOLATILITY_BAND_PERIOD_BOUNDS.1 - VOLATILITY_BAND_PERIOD_BOUNDS.0 + 1,
                ),
            volume_multiplier: candidate_pct(
                attempt,
                33,
                VOLUME_MULTIPLIER_BOUNDS.0,
                VOLUME_MULTIPLIER_BOUNDS.1,
            ),
        };
        let key = serde_json::to_string(&candidate).unwrap_or_default();
        if seen.insert(key) {
            out.push(candidate);
        }
    }
    out
}

/// Generates and ranks candidate parameter sets by running causal TECHNICAL-filtered backtests
/// over real `bars_1m` history for the target `interval`, using only local TECHNICAL
/// regime information and persisted profitable strategy parameters.
pub fn generate_ranked_proposals(
    symbol: &str,
    bars_1m: &[Bar],
    interval: usize,
    base: &StrategyParams,
    count: usize,
) -> Vec<StrategyParams> {
    generate_ranked_proposals_with_dir(symbol, bars_1m, interval, base, count, None)
}

pub fn generate_ranked_proposals_with_dir(
    symbol: &str,
    bars_1m: &[Bar],
    interval: usize,
    base: &StrategyParams,
    count: usize,
    data_dir: Option<&std::path::Path>,
) -> Vec<StrategyParams> {
    generate_ranked_proposals_with_history(symbol, bars_1m, None, interval, base, count, data_dir)
}

/// Generates and ranks candidate parameter sets for a supported aggregate `interval`,
/// using only the canonical 1m history even when a legacy hourly argument is supplied.
pub fn generate_ranked_proposals_with_history(
    symbol: &str,
    bars_1m: &[Bar],
    bars_1h: Option<&[Bar]>,
    interval: usize,
    base: &StrategyParams,
    count: usize,
    data_dir: Option<&std::path::Path>,
) -> Vec<StrategyParams> {
    let iv = normalize_strategy_interval(interval);
    let eval_bars = resolve_interval_bars(bars_1m, bars_1h, iv);
    let fold_bounds: Vec<(usize, Option<usize>)> = if eval_bars.len() >= 75 {
        let pts = [30usize, 44, 58, 72, 86, 100]
            .into_iter()
            .map(|p| (eval_bars.len() * p) / 100)
            .collect::<Vec<_>>();
        pts.windows(2)
            .map(|w| (w[0], (w[1] < eval_bars.len()).then_some(w[1])))
            .collect()
    } else if eval_bars.len() >= 35 {
        vec![((eval_bars.len() * 65) / 100, None)]
    } else {
        Vec::new()
    };
    let _train_slice = match fold_bounds.first() {
        Some((s, _)) => &eval_bars[..*s],
        None => &eval_bars,
    };
    let technical: Option<()> = None;
    // `count` is the exact randomized evaluation budget requested by the caller.
    let local_seeds = data_dir
        .map(|d| {
            crate::storage::load_profitable_params(d, symbol, 512)
                .into_iter()
                .map(|s| s.params)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let pool = generate_technical_informed_candidates(
        count.max(32),
        base,
        technical.as_ref(),
        &local_seeds,
    );
    if eval_bars.len() < 10 {
        return pool.into_iter().take(count).collect();
    }
    let mut scored: Vec<(bool, f64, StrategyParams)> = pool
        .into_iter()
        .map(|cand| {
            // TECHNICAL remains a research feature for candidate generation only;
            // every candidate is replayed with the same ungated entry path as
            // paper trading.
            let entry_mask = vec![true; eval_bars.len()];
            let res = if !fold_bounds.is_empty() {
                let mut running_cap = DEFAULT_TESTING_BALANCE;
                let mut folds = Vec::with_capacity(fold_bounds.len());
                for &(start_idx, end_idx_opt) in &fold_bounds {
                    let start_ts = eval_bars[start_idx].ts;
                    let end_ts = end_idx_opt.map(|ei| eval_bars[ei].ts);
                    let f = run_backtest_range(
                        symbol,
                        iv,
                        &eval_bars,
                        &cand,
                        running_cap,
                        tr_data::EXECUTION_ALLOCATION,
                        tr_data::BACKTEST_SLIPPAGE_BPS,
                        tr_data::EXECUTION_COMMISSION,
                        &entry_mask,
                        Some(start_ts),
                        end_ts,
                    );
                    running_cap = f.ending_equity.max(0.01);
                    folds.push(f);
                }
                stitch_walk_forward_results(symbol, iv, &cand, DEFAULT_TESTING_BALANCE, &folds)
            } else {
                run_backtest_range(
                    symbol,
                    iv,
                    &eval_bars,
                    &cand,
                    DEFAULT_TESTING_BALANCE,
                    tr_data::EXECUTION_ALLOCATION,
                    tr_data::BACKTEST_SLIPPAGE_BPS,
                    tr_data::EXECUTION_COMMISSION,
                    &entry_mask,
                    None,
                    None,
                )
            };
            let qualifies = is_promotion_eligible(&res);
            let score = if qualifies {
                improvement_score(&res)
            } else {
                f64::NEG_INFINITY
            };
            (qualifies, score, cand)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    scored.into_iter().take(count).map(|(_, _, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Trade;

    fn result(direction: TradeDirection, return_pct: f64) -> BacktestResult {
        BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams {
                direction,
                ..Default::default()
            },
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
            total_return_pct: return_pct,
            win_rate: 50.0,
            profit_factor: 1.0,
            max_drawdown: 4.0,
            total_trades: 20,
            sharpe: 0.0,
            ending_equity: 100.0 + return_pct,
            funding_pnl: 0.0,
            opportunity_count: 0,
        }
    }

    #[test]
    fn liquidation_always_invalidates_promotion_even_with_positive_return() {
        let mut candidate = result(TradeDirection::Long, 10.0);
        candidate.trades[0].reason = "LIQUIDATION".into();
        assert!(!is_promotion_eligible(&candidate));
    }

    #[test]
    fn long_only_active_promotion_ignores_short_and_combined_results() {
        let long = result(TradeDirection::Long, 1.0);
        let short = result(TradeDirection::Short, 100.0);
        let combined = result(TradeDirection::Long, -100.0);
        assert!(is_active_promotion_eligible(&long, &short, &combined));
    }

    #[test]
    fn evaluate_alpha_strat_qualification_preserves_drawdown_percentage() {
        let mut res = BacktestResult {
            symbol: "BTCUSDT".to_string(),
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
            total_return_pct: 4.5,
            win_rate: 85.0,
            profit_factor: 2.2,
            max_drawdown: 1.75,
            total_trades: 4,
            sharpe: 1.8,
            ending_equity: 104.5,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };

        let qualified = evaluate_alpha_strat_qualification(&res);
        assert!(qualified.qualified);
        assert!((qualified.max_drawdown_pct - 1.75).abs() < 1e-9);

        res.win_rate = 50.0;
        let lower_win_rate = evaluate_alpha_strat_qualification(&res);
        assert!(
            lower_win_rate.qualified,
            "win rate is informational, not a winner veto"
        );
        assert!((lower_win_rate.max_drawdown_pct - 1.75).abs() < 1e-9);

        res.win_rate = 85.0;
    }

    #[test]
    fn candidate_generation_covers_full_param_ranges() {
        let base = StrategyParams::default();
        let candidates = generate_technical_informed_candidates(512, &base, None, &[]);
        assert_eq!(candidates.len(), 512);
        assert!(
            candidates
                .iter()
                .all(|c| (0.002..=0.120).contains(&c.stop_loss_pct))
        );
        assert!(
            candidates
                .iter()
                .all(|c| (0.0014..=0.126).contains(&c.take_profit_pct))
        );
        assert!(candidates.iter().all(|c| c.exit_model
            != crate::hypotheses::ExitModel::FixedBracket
            || c.trailing_stop_pct == base.trailing_stop_pct));
        assert!(
            candidates
                .iter()
                .all(|c| (0.1..=2.0).contains(&c.min_rel_volume))
        );
        assert!(
            candidates
                .iter()
                .all(|c| (2..=45).contains(&c.donchian_lookback))
        );
        assert!(candidates.iter().all(|c| (4..=14).contains(&c.atr_period)));
    }

    #[test]
    fn randomized_candidates_are_unique_within_each_run() {
        let base = StrategyParams::default();
        let plain = generate_candidates(2_000, &base);
        let plain_keys: HashSet<String> = plain
            .iter()
            .map(|p| serde_json::to_string(p).unwrap())
            .collect();
        assert_eq!(plain.len(), plain_keys.len());

        let informed = generate_technical_informed_candidates(2_000, &base, None, &[]);
        let informed_keys: HashSet<String> = informed
            .iter()
            .map(|p| serde_json::to_string(p).unwrap())
            .collect();
        assert_eq!(informed.len(), informed_keys.len());
    }

    #[test]
    fn randomized_candidates_vary_across_search_dimensions() {
        let base = StrategyParams::default();
        let candidates = generate_technical_informed_candidates(512, &base, None, &[]);
        let distinct = |values: Vec<String>| values.into_iter().collect::<HashSet<_>>().len();
        assert!(
            distinct(
                candidates
                    .iter()
                    .map(|p| p.stop_loss_pct.to_bits().to_string())
                    .collect()
            ) > 1
        );
        assert!(
            distinct(
                candidates
                    .iter()
                    .map(|p| p.atr_period.to_string())
                    .collect()
            ) > 1
        );
        assert!(
            distinct(
                candidates
                    .iter()
                    .map(|p| p.volume_multiplier.to_bits().to_string())
                    .collect()
            ) > 1
        );
    }

    #[test]
    fn long_only_warm_starts_remain_long_candidates() {
        let base = StrategyParams::default();
        let long_seeds = (0..16)
            .map(|_| StrategyParams {
                direction: TradeDirection::Long,
                ..base.clone()
            })
            .collect::<Vec<_>>();
        let candidates = generate_technical_informed_candidates(16, &base, None, &long_seeds);
        assert_eq!(candidates.len(), 16);
        assert!(
            candidates
                .iter()
                .all(|p| p.direction == TradeDirection::Long)
        );
    }

    #[test]
    fn candidate_generation_samples_all_12_entry_exit_pairs() {
        let base = StrategyParams::default();
        for candidates in [
            generate_candidates(24, &base),
            generate_technical_informed_candidates(24, &base, None, &[]),
        ] {
            let pairs: HashSet<(crate::hypotheses::EntryFamily, crate::hypotheses::ExitModel)> =
                candidates
                    .iter()
                    .map(|c| (c.entry_family, c.exit_model))
                    .collect();
            assert_eq!(
                pairs.len(),
                12,
                "expected all 12 (EntryFamily, ExitModel) pairs"
            );
        }
    }

    #[test]
    fn interval_schedule_is_continuous_for_crypto() {
        assert_eq!(active_intervals_for_ts(0), &STRATEGY_INTERVALS);
        assert_eq!(
            active_intervals_for_ts(chrono::Utc::now().timestamp()),
            &STRATEGY_INTERVALS
        );
    }

    #[test]
    fn research_bars_exclude_the_forming_aggregate_bucket() {
        let bars = (0..36)
            .map(|i| {
                Bar::new(
                    i * 60,
                    100.0 + i as f64,
                    101.0 + i as f64,
                    99.0 + i as f64,
                    100.5 + i as f64,
                    1.0,
                )
            })
            .collect::<Vec<_>>();
        let completed = resolve_interval_bars(&bars, None, STRATEGY_INTERVALS[0]);
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].ts, 0);
        assert_eq!(completed[0].close, 134.5);
    }

    #[test]
    fn promotion_scores_completed_campaigns_not_individual_partial_fills() {
        let mut result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: vec![
                Trade {
                    entry_time: "100".into(),
                    exit_time: "200".into(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 0.5,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TP1".into(),
                    strategy_snapshot: None,
                },
                Trade {
                    entry_time: "100".into(),
                    exit_time: "300".into(),
                    entry_price: 100.0,
                    exit_price: 98.0,
                    qty: 0.5,
                    gross_pnl: -2.0,
                    costs: 0.0,
                    net_pnl: -2.0,
                    return_pct: -2.0,
                    reason: "STOP".into(),
                    strategy_snapshot: None,
                },
            ],
            total_return_pct: 0.1,
            win_rate: 50.0,
            profit_factor: 0.5,
            max_drawdown: 2.0,
            total_trades: 2,
            sharpe: 0.0,
            ending_equity: 100.1,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        assert!(!is_promotion_eligible(&result));

        result.trades[1].net_pnl = 0.5;
        assert!(is_promotion_eligible(&result));

        let mut safer = result.clone();
        safer.total_return_pct = 1.0;
        safer.max_drawdown = 0.5;
        let mut fragile = result.clone();
        fragile.total_return_pct = 1.05;
        fragile.max_drawdown = 4.8;
        assert!(improvement_score(&safer) > improvement_score(&fragile));
    }

    #[test]
    fn summary_only_result_cannot_be_promoted() {
        let result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 1.0,
            win_rate: 100.0,
            profit_factor: 99.9,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 0.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        assert!(!is_promotion_eligible(&result));
    }

    #[test]
    fn profit_improvement_is_measured_against_the_active_baseline() {
        let mut candidate = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 8.0,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: 1.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 108.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let mut baseline = candidate.clone();
        baseline.total_return_pct = 7.5;
        assert!((profit_improvement_pct(&candidate, &baseline) - 0.5).abs() < 1e-9);
        candidate.total_return_pct = 7.0;
        assert!(profit_improvement_pct(&candidate, &baseline) < 0.0);
    }

    #[test]
    fn qualification_and_promotion_gate_report_specific_failing_condition_when_return_positive() {
        let positive_empty = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 4.5,
            win_rate: 100.0,
            profit_factor: 2.0,
            max_drawdown: 1.0,
            total_trades: 0,
            sharpe: 1.0,
            ending_equity: 104.5,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let qual = evaluate_alpha_strat_qualification(&positive_empty);
        assert!(!qual.qualified);
        assert!(!qual.reason.contains("<= 0.0%"));
        assert!(qual.reason.contains("campaigns 0 <"));
        assert!(qual.reason.contains("ledger is empty"));

        let gate = evaluate_promotion_gate(&positive_empty, &positive_empty, 1);
        assert!(!gate.allowed);
        assert!(!gate.reason.contains("non-positive"));
        assert!(gate.reason.contains("campaigns 0 <"));
    }
}
