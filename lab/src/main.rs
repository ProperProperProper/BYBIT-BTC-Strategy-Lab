#![allow(clippy::field_reassign_with_default)]
#![allow(clippy::needless_borrow)]
#![allow(clippy::needless_update)]
#![allow(clippy::useless_vec)]

use rusqlite::Connection;
use serde::Serialize;
use std::{
    env, fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use tr_core::Bar;
use tr_strategy::alternative_grid::canonical_exit_stack;
#[cfg(test)]
use tr_strategy::model::MIN_BACKTEST_TRADES;
use tr_strategy::{
    AlternativeGridParams, GridExitFamily, RandomizedResearchBounds, RandomizedResearchConfig,
    StrategyParams, hypotheses::FIVE_ENTRY_ROUTER_FAMILIES, run_alternative_grid_backtest_range,
    run_backtest_range_with_entry_families, sample_randomized_exit_candidates,
};
use tr_strategy::{CAMPAIGN_THIRTY_FIVE_MINUTE_BARS, WARMUP_THIRTY_FIVE_MINUTE_BARS};

#[derive(Clone, Debug, Serialize)]
struct ResultRow {
    families: Vec<String>,
    lookback: usize,
    ema_fast: usize,
    ema_slow: usize,
    stop_loss_pct: f64,
    take_profit_pct: f64,
    train: WindowResult,
    validation: WindowResult,
    test: WindowResult,
    train_eligible: bool,
    validation_eligible: bool,
    test_eligible: bool,
    selected: bool,
}

#[derive(Debug, Serialize)]
struct LabReport {
    schema_version: &'static str,
    git_commit: &'static str,
    source: String,
    symbol: &'static str,
    interval_minutes: usize,
    candle_count: usize,
    scored_candle_count: usize,
    start_ts: i64,
    end_ts: i64,
    candle_data_hash: String,
    slippage_bps: f64,
    commission_rate: f64,
    router_seed: &'static str,
    multi_exit_seed: u64,
    router: Vec<ResultRow>,
    multi_exit: Vec<ExitResultRow>,
}

#[derive(Clone, Debug, Serialize)]
struct ExitResultRow {
    exits: Vec<String>,
    safety_ema_fast: usize,
    safety_ema_slow: usize,
    train: WindowResult,
    validation: WindowResult,
    test: WindowResult,
    train_eligible: bool,
    validation_eligible: bool,
    test_eligible: bool,
    selected: bool,
}

#[derive(Clone, Debug, Serialize)]
struct WindowResult {
    trades: usize,
    return_pct: f64,
    drawdown_pct: f64,
    win_rate_pct: f64,
    profit_factor: f64,
}

const SAFETY_EMA_FAST_BOUNDS: (usize, usize) = (2, 7);
const SAFETY_EMA_SLOW_BOUNDS: (usize, usize) = (8, 14);

const REQUIRED_CANDLES: usize = WARMUP_THIRTY_FIVE_MINUTE_BARS + CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
const INTERVAL_MINUTES: usize = 35;
const SLIPPAGE_BPS: f64 = 2.0;
const COMMISSION_RATE: f64 = 0.00055;
const MULTI_EXIT_SEED: u64 = 0x5EED_4C7B_2026_0004;

fn exclusive_end_ts(last_ts: i64) -> Result<i64, String> {
    last_ts
        .checked_add((INTERVAL_MINUTES * 60) as i64)
        .ok_or_else(|| "candle timestamp overflows exclusive report boundary".into())
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for bar in candles {
        for byte in bar.ts.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
            for byte in value.to_bits().to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
    }
    format!("fnv1a64:{hash:016x}")
}

fn report_temp_path(out: &std::path::Path) -> PathBuf {
    let mut temp = out.as_os_str().to_os_string();
    temp.push(format!(".tmp.{}", std::process::id()));
    PathBuf::from(temp)
}

fn validate_exact_candle_window(bars: &[Bar], now_ts: i64) -> Result<(), String> {
    let step = (INTERVAL_MINUTES * 60) as i64;
    if bars.len() != REQUIRED_CANDLES {
        return Err(format!(
            "expected exactly {REQUIRED_CANDLES} candles, got {}",
            bars.len()
        ));
    }
    if bars.iter().any(|bar| {
        bar.ts <= 0
            || !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || !bar.volume.is_finite()
            || bar.open <= 0.0
            || bar.high <= 0.0
            || bar.low <= 0.0
            || bar.close <= 0.0
            || bar.high < bar.open.max(bar.close).max(bar.low)
            || bar.low > bar.open.min(bar.close).min(bar.high)
            || bar.volume < 0.0
    }) {
        return Err("candle window contains invalid OHLCV values".into());
    }
    if bars.iter().any(|bar| bar.ts.rem_euclid(step) != 0) {
        return Err("candle window is not aligned to the UTC 35-minute clock".into());
    }
    if !bars.windows(2).all(|pair| pair[1].ts - pair[0].ts == step) {
        return Err("candle window contains a gap or duplicate timestamp".into());
    }
    if bars.last().is_some_and(|bar| bar.ts + step > now_ts) {
        return Err("last candle is still forming".into());
    }
    Ok(())
}

fn validate_safety_ema(fast: usize, slow: usize) -> bool {
    (SAFETY_EMA_FAST_BOUNDS.0..=SAFETY_EMA_FAST_BOUNDS.1).contains(&fast)
        && (SAFETY_EMA_SLOW_BOUNDS.0..=SAFETY_EMA_SLOW_BOUNDS.1).contains(&slow)
        && fast < slow
}

fn window_result(r: tr_strategy::BacktestResult) -> WindowResult {
    WindowResult {
        trades: r.total_trades,
        return_pct: r.total_return_pct,
        drawdown_pct: r.max_drawdown,
        win_rate_pct: r.win_rate,
        profit_factor: r.profit_factor,
    }
}

fn eligible(r: &WindowResult) -> bool {
    r.return_pct.is_finite()
        && r.return_pct > 0.0
        && r.drawdown_pct.is_finite()
        && (0.0..tr_strategy::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&r.drawdown_pct)
}

fn selection_eligible(train: &WindowResult, validation: &WindowResult) -> bool {
    eligible(train) && eligible(validation)
}

fn exit_labels(exits: &[GridExitFamily]) -> Vec<String> {
    exits.iter().map(|exit| format!("{exit:?}")).collect()
}

fn valid_multi_exit_candidate(params: &AlternativeGridParams) -> bool {
    params.validate_for_promotion().is_ok()
        && params.exits == canonical_exit_stack(&params.exits)
        && matches!(
            params.exits.last(),
            Some(GridExitFamily::CrossDownFull { .. })
        )
        && validate_safety_ema(params.safety_ema_fast, params.safety_ema_slow)
}

fn run_exit_window(
    bars: &[Bar],
    params: &AlternativeGridParams,
    start: usize,
    end: usize,
) -> WindowResult {
    window_result(
        run_alternative_grid_backtest_range(
            "BTCUSDT",
            INTERVAL_MINUTES,
            bars,
            params.clone(),
            100.0,
            0.95,
            SLIPPAGE_BPS,
            COMMISSION_RATE,
            start,
            end,
        )
        .expect("validated multi-exit candidate must replay"),
    )
}

fn optimize_multi_exit_candidates(
    bars: &[Bar],
    train_end: usize,
    validation_end: usize,
) -> Vec<ExitResultRow> {
    let config = RandomizedResearchConfig {
        candidate_count: 32,
        seed: MULTI_EXIT_SEED,
        capital: 100.0,
        allocation: 0.95,
        slippage_bps: SLIPPAGE_BPS,
        commission: COMMISSION_RATE,
        ..RandomizedResearchConfig::default()
    };
    let candidates = sample_randomized_exit_candidates(
        config,
        RandomizedResearchBounds::default(),
        AlternativeGridParams::default(),
    )
    .expect("bounded multi-exit sampling must succeed");
    let mut rows = candidates
        .into_iter()
        .filter(valid_multi_exit_candidate)
        .map(|params| {
            let train = run_exit_window(bars, &params, WARMUP_THIRTY_FIVE_MINUTE_BARS, train_end);
            let validation = run_exit_window(bars, &params, train_end, validation_end);
            let test = run_exit_window(bars, &params, validation_end, bars.len());
            ExitResultRow {
                exits: exit_labels(&params.exits),
                safety_ema_fast: params.safety_ema_fast,
                safety_ema_slow: params.safety_ema_slow,
                train_eligible: eligible(&train),
                validation_eligible: eligible(&validation),
                test_eligible: eligible(&test),
                selected: false,
                train,
                validation,
                test,
            }
        })
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        b.validation_eligible
            .cmp(&a.validation_eligible)
            .then_with(|| b.train_eligible.cmp(&a.train_eligible))
            .then_with(|| b.validation.return_pct.total_cmp(&a.validation.return_pct))
            .then_with(|| {
                a.validation
                    .drawdown_pct
                    .total_cmp(&b.validation.drawdown_pct)
            })
    });
    if let Some(best) = rows
        .iter_mut()
        .find(|row| selection_eligible(&row.train, &row.validation))
    {
        best.selected = true;
    }
    rows
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Keep the lab independent from the desktop app runtime directory. Supply
    // a copied SQLite cache explicitly, or place one at the documented local
    // default.
    let db = env::var("ROUTER_DB").unwrap_or_else(|_| "data/bars.sqlite3".into());
    let out =
        PathBuf::from(env::var("LAB_REPORT").unwrap_or_else(|_| "reports/latest.json".into()));
    let conn = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("open candle database {db}: {error}"))?;
    let mut stmt = conn
        .prepare("select ts,o,h,l,c,v from bars where symbol='BTCUSDT' and tf='35m' order by ts")?;
    let bars: Vec<Bar> = stmt
        .query_map([], |r| {
            Ok(Bar::new(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if bars.len() < REQUIRED_CANDLES {
        return Err(format!(
            "need at least {REQUIRED_CANDLES} completed 35m candles, got {}",
            bars.len()
        )
        .into());
    }
    let start = bars.len() - REQUIRED_CANDLES;
    let bars = &bars[start..];
    let now_ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    validate_exact_candle_window(bars, now_ts)
        .map_err(|error| format!("invalid exact 2,056-bar 35m candle window: {error}"))?;
    let scored = &bars[WARMUP_THIRTY_FIVE_MINUTE_BARS..];
    if scored.len() != CAMPAIGN_THIRTY_FIVE_MINUTE_BARS {
        return Err(format!(
            "expected {CAMPAIGN_THIRTY_FIVE_MINUTE_BARS} scored candles, got {}",
            scored.len()
        )
        .into());
    }
    let mask = vec![true; bars.len()];
    let train_end = WARMUP_THIRTY_FIVE_MINUTE_BARS + scored.len() * 60 / 100;
    let validation_end = WARMUP_THIRTY_FIVE_MINUTE_BARS + scored.len() * 80 / 100;
    let train_start_ts = bars[WARMUP_THIRTY_FIVE_MINUTE_BARS].ts;
    let validation_start_ts = bars[train_end].ts;
    let test_start_ts = bars[validation_end].ts;
    let first_bar = bars.first().ok_or("missing first candle")?;
    let last_bar = bars.last().ok_or("missing last candle")?;
    // Replay ranges use an exclusive end boundary. Keep report metadata
    // aligned with the exact range supplied to the test replay.
    let end_ts = exclusive_end_ts(last_bar.ts)
        .map_err(|error| format!("invalid report boundary: {error}"))?;
    let families = FIVE_ENTRY_ROUTER_FAMILIES;
    let mut rows = Vec::new();
    for bits in 1u8..(1u8 << families.len()) {
        let selected: Vec<_> = families
            .iter()
            .enumerate()
            .filter(|(i, _)| bits & (1 << i) != 0)
            .map(|(_, f)| *f)
            .collect();
        for lookback in [20, 30, 45, 60] {
            for fast in [2, 5] {
                for slow in [8, 11, 14] {
                    if !validate_safety_ema(fast, slow) {
                        continue;
                    }
                    for stop in [0.01, 0.02, 0.03] {
                        for target in [0.015, 0.03, 0.05] {
                            let mut p = StrategyParams::default();
                            p.donchian_lookback = lookback;
                            p.entry_ema_fast = fast;
                            p.entry_ema_slow = slow;
                            p.stop_loss_pct = stop;
                            p.take_profit_pct = target;
                            let train = run_backtest_range_with_entry_families(
                                "BTCUSDT",
                                INTERVAL_MINUTES,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                SLIPPAGE_BPS,
                                COMMISSION_RATE,
                                &mask,
                                Some(train_start_ts),
                                Some(validation_start_ts),
                            );
                            let validation = run_backtest_range_with_entry_families(
                                "BTCUSDT",
                                INTERVAL_MINUTES,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                SLIPPAGE_BPS,
                                COMMISSION_RATE,
                                &mask,
                                Some(validation_start_ts),
                                Some(test_start_ts),
                            );
                            let test = run_backtest_range_with_entry_families(
                                "BTCUSDT",
                                INTERVAL_MINUTES,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                SLIPPAGE_BPS,
                                COMMISSION_RATE,
                                &mask,
                                Some(test_start_ts),
                                Some(end_ts),
                            );
                            let train = window_result(train);
                            let validation = window_result(validation);
                            let test = window_result(test);
                            rows.push(ResultRow {
                                families: selected.iter().map(|f| format!("{f:?}")).collect(),
                                lookback,
                                ema_fast: fast,
                                ema_slow: slow,
                                stop_loss_pct: stop,
                                take_profit_pct: target,
                                train_eligible: eligible(&train),
                                validation_eligible: eligible(&validation),
                                test_eligible: eligible(&test),
                                selected: false,
                                train,
                                validation,
                                test,
                            });
                        }
                    }
                }
            }
        }
    }
    rows.sort_by(|a, b| {
        b.validation_eligible
            .cmp(&a.validation_eligible)
            .then_with(|| b.train_eligible.cmp(&a.train_eligible))
            .then_with(|| b.validation.return_pct.total_cmp(&a.validation.return_pct))
            .then_with(|| {
                a.validation
                    .drawdown_pct
                    .total_cmp(&b.validation.drawdown_pct)
            })
            .then_with(|| b.validation.trades.cmp(&a.validation.trades))
    });
    if let Some(best) = rows
        .iter_mut()
        .find(|row| selection_eligible(&row.train, &row.validation))
    {
        best.selected = true;
    }
    let multi_exit = optimize_multi_exit_candidates(&bars, train_end, validation_end);
    let start_ts = first_bar.ts;
    if let Some(parent) = out.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let report_bytes = serde_json::to_vec_pretty(&LabReport {
        schema_version: "bybit-btc-strategy-lab.v1",
        git_commit: option_env!("GIT_COMMIT_HASH").unwrap_or("unknown"),
        source: format!("{db}:BTCUSDT:35m"),
        symbol: "BTCUSDT",
        interval_minutes: INTERVAL_MINUTES,
        candle_count: bars.len(),
        scored_candle_count: scored.len(),
        start_ts,
        end_ts,
        candle_data_hash: candle_data_hash(bars),
        slippage_bps: SLIPPAGE_BPS,
        commission_rate: COMMISSION_RATE,
        router_seed: "deterministic parameter grid",
        multi_exit_seed: MULTI_EXIT_SEED,
        router: rows.clone(),
        multi_exit: multi_exit.clone(),
    })?;
    // Never leave a truncated report if the process is interrupted during
    // serialization or replacement. The report is an audit artifact.
    let temp = report_temp_path(&out);
    fs::write(&temp, report_bytes)?;
    if let Err(error) = fs::rename(&temp, &out) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    for row in rows.iter().take(10) {
        println!(
            "selected={} validation={:+.2}% dd={:.2}% trades={} test={:+.2}% test_dd={:.2}% test_eligible={} families={:?}",
            row.selected,
            row.validation.return_pct,
            row.validation.drawdown_pct,
            row.validation.trades,
            row.test.return_pct,
            row.test.drawdown_pct,
            row.test_eligible,
            row.families
        );
    }
    for row in multi_exit.iter().take(5) {
        println!(
            "multi-exit selected={} validation={:+.2}% dd={:.2}% trades={} test={:+.2}% test_dd={:.2}% test_eligible={} exits={:?} safety_ema={}/{}",
            row.selected,
            row.validation.return_pct,
            row.validation.drawdown_pct,
            row.validation.trades,
            row.test.return_pct,
            row.test.drawdown_pct,
            row.test_eligible,
            row.exits,
            row.safety_ema_fast,
            row.safety_ema_slow
        );
    }
    println!("wrote {} results to {}", rows.len(), out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(trades: usize, return_pct: f64, drawdown_pct: f64) -> WindowResult {
        WindowResult {
            trades,
            return_pct,
            drawdown_pct,
            win_rate_pct: 50.0,
            profit_factor: 1.2,
        }
    }

    #[test]
    fn research_window_contract_is_exactly_five_days_of_35m_data() {
        assert_eq!(WARMUP_THIRTY_FIVE_MINUTE_BARS, 256);
        assert_eq!(CAMPAIGN_THIRTY_FIVE_MINUTE_BARS, 1_800);
        assert_eq!(REQUIRED_CANDLES, 2_056);
        assert_eq!(INTERVAL_MINUTES, 35);
    }

    #[test]
    fn report_temp_path_is_scoped_to_the_process() {
        let pid = std::process::id().to_string();
        let path = report_temp_path(std::path::Path::new("reports/latest.json"));
        assert_eq!(
            path,
            std::path::PathBuf::from(format!("reports/latest.json.tmp.{pid}"))
        );

        let custom = report_temp_path(std::path::Path::new("reports/custom.out"));
        assert_eq!(
            custom,
            std::path::PathBuf::from(format!("reports/custom.out.tmp.{pid}"))
        );

        let no_ext = report_temp_path(std::path::Path::new("reports/latest"));
        assert_eq!(
            no_ext,
            std::path::PathBuf::from(format!("reports/latest.tmp.{pid}"))
        );
    }

    #[test]
    fn eligibility_retains_weak_evidence_but_rejects_hard_safety_failures() {
        assert!(eligible(&metrics(MIN_BACKTEST_TRADES - 1, 20.0, 4.0)));
        assert!(!eligible(&metrics(20, 0.0, 5.0)));
        assert!(eligible(&metrics(
            MIN_BACKTEST_TRADES,
            20.0,
            tr_strategy::MAX_FULL_WINDOW_DRAWDOWN_PCT - 0.001,
        )));
        assert!(!eligible(&metrics(
            MIN_BACKTEST_TRADES,
            20.0,
            tr_strategy::MAX_FULL_WINDOW_DRAWDOWN_PCT,
        )));
        assert!(!eligible(&metrics(MIN_BACKTEST_TRADES, 20.0, -0.01)));
        assert!(!eligible(&metrics(MIN_BACKTEST_TRADES, 1.0, 99.0)));
    }

    #[test]
    fn safety_ema_bounds_are_fast_2_to_7_and_slow_8_to_14() {
        assert!(validate_safety_ema(2, 8));
        assert!(validate_safety_ema(7, 14));
        assert!(!validate_safety_ema(1, 8));
        assert!(!validate_safety_ema(7, 15));
        assert!(!validate_safety_ema(8, 7));
    }

    #[test]
    fn exact_window_rejects_non_positive_prices() {
        let step = (INTERVAL_MINUTES * 60) as i64;
        for (name, value) in [("high", 0.0), ("low", -1.0), ("close", 0.0)] {
            let mut bars: Vec<_> = (0..REQUIRED_CANDLES)
                .map(|i| Bar::new(step * (1_000 + i as i64), 100.0, 105.0, 95.0, 102.0, 10.0))
                .collect();
            match name {
                "high" => bars[0].high = value,
                "low" => bars[0].low = value,
                "close" => bars[0].close = value,
                _ => unreachable!(),
            }
            let error =
                validate_exact_candle_window(&bars, bars.last().unwrap().ts + step).unwrap_err();
            assert!(error.contains("invalid OHLCV"), "{name}: {error}");
        }
    }

    #[test]
    fn exact_window_rejects_forming_invalid_and_gapped_data() {
        let step = (INTERVAL_MINUTES * 60) as i64;
        let mut bars: Vec<_> = (0..REQUIRED_CANDLES)
            .map(|i| {
                Bar::new(
                    (INTERVAL_MINUTES * 60 * 1_000) as i64 + i as i64 * step,
                    100.0,
                    101.0,
                    99.0,
                    100.5,
                    1_000.0,
                )
            })
            .collect();
        let now = bars.last().unwrap().ts + step;
        assert!(validate_exact_candle_window(&bars, now).is_ok());
        assert!(validate_exact_candle_window(&bars, now - 1).is_err());
        bars[10].high = f64::NAN;
        assert!(validate_exact_candle_window(&bars, now).is_err());
        bars[10].high = 101.0;
        bars[10].ts += step;
        assert!(validate_exact_candle_window(&bars, now).is_err());
    }

    #[test]
    fn candle_hash_is_deterministic_and_changes_with_input() {
        let bars = [Bar::new(1_000_000, 100.0, 101.0, 99.0, 100.5, 1_000.0)];
        let first = candle_data_hash(&bars);
        assert_eq!(first, candle_data_hash(&bars));
        let changed = [Bar::new(1_000_000, 100.0, 102.0, 99.0, 100.5, 1_000.0)];
        assert_ne!(first, candle_data_hash(&changed));
    }

    #[test]
    fn candle_hash_preserves_integer_timestamp_identity() {
        let first = [Bar::new(
            9_007_199_254_740_992,
            100.0,
            101.0,
            99.0,
            100.5,
            1.0,
        )];
        let second = [Bar::new(
            9_007_199_254_740_993,
            100.0,
            101.0,
            99.0,
            100.5,
            1.0,
        )];
        assert_ne!(candle_data_hash(&first), candle_data_hash(&second));
    }

    #[test]
    fn report_end_boundary_is_exclusive_for_replay_ranges() {
        let step = (INTERVAL_MINUTES * 60) as i64;
        let last = 1_000 * step;
        assert_eq!(exclusive_end_ts(last).unwrap(), last + step);
        assert!(exclusive_end_ts(i64::MAX).is_err());
    }

    #[test]
    fn recorded_multi_exit_seed_matches_sampler_default() {
        assert_eq!(MULTI_EXIT_SEED, RandomizedResearchConfig::default().seed);
    }

    #[test]
    fn ranking_prefers_validation_eligibility_over_raw_return() {
        let mut rows = vec![
            ResultRow {
                families: vec!["risky".into()],
                lookback: 20,
                ema_fast: 2,
                ema_slow: 11,
                stop_loss_pct: 0.01,
                take_profit_pct: 0.03,
                train: metrics(30, 100.0, 10.0),
                validation: metrics(30, 100.0, 20.0),
                test: metrics(30, 0.0, 0.0),
                train_eligible: true,
                validation_eligible: false,
                test_eligible: false,
                selected: false,
            },
            ResultRow {
                families: vec!["validated".into()],
                lookback: 20,
                ema_fast: 2,
                ema_slow: 11,
                stop_loss_pct: 0.01,
                take_profit_pct: 0.03,
                train: metrics(30, 10.0, 10.0),
                validation: metrics(20, 5.0, 10.0),
                test: metrics(20, 2.0, 8.0),
                train_eligible: true,
                validation_eligible: true,
                test_eligible: true,
                selected: false,
            },
        ];
        rows.sort_by(|a, b| {
            b.validation_eligible
                .cmp(&a.validation_eligible)
                .then_with(|| b.train_eligible.cmp(&a.train_eligible))
                .then_with(|| b.validation.return_pct.total_cmp(&a.validation.return_pct))
                .then_with(|| {
                    a.validation
                        .drawdown_pct
                        .total_cmp(&b.validation.drawdown_pct)
                })
                .then_with(|| b.validation.trades.cmp(&a.validation.trades))
        });
        assert_eq!(rows[0].families, vec!["validated"]);
    }

    #[test]
    fn selection_ignores_test_metrics_and_keeps_boundaries_disjoint() {
        let warmup = WARMUP_THIRTY_FIVE_MINUTE_BARS;
        let scored = CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
        let train_end = warmup + scored * 60 / 100;
        let validation_end = warmup + scored * 80 / 100;
        assert!(warmup < train_end);
        assert!(train_end < validation_end);
        assert!(validation_end < REQUIRED_CANDLES);

        let mut candidate = ResultRow {
            families: vec!["candidate".into()],
            lookback: 20,
            ema_fast: 2,
            ema_slow: 8,
            stop_loss_pct: 0.01,
            take_profit_pct: 0.03,
            train: metrics(4, 1.0, 1.0),
            validation: metrics(4, 1.0, 1.0),
            test: metrics(4, 1_000.0, 1.0),
            train_eligible: false,
            validation_eligible: false,
            test_eligible: false,
            selected: false,
        };
        candidate.train_eligible = eligible(&candidate.train);
        candidate.validation_eligible = eligible(&candidate.validation);
        candidate.test_eligible = eligible(&candidate.test);
        assert!(
            candidate.train_eligible && candidate.validation_eligible && candidate.test_eligible
        );
        assert!(selection_eligible(&candidate.train, &candidate.validation));

        candidate.train = metrics(3, -100.0, 1.0);
        assert!(
            !selection_eligible(&candidate.train, &candidate.validation),
            "test performance must not rescue failed train selection"
        );
    }

    #[test]
    fn sampled_multi_exit_candidates_keep_mandatory_safety_exit_and_bounds() {
        let candidates = sample_randomized_exit_candidates(
            RandomizedResearchConfig {
                candidate_count: 32,
                ..Default::default()
            },
            RandomizedResearchBounds::default(),
            AlternativeGridParams::default(),
        )
        .unwrap();
        assert!(!candidates.is_empty());
        assert!(candidates.iter().all(valid_multi_exit_candidate));
    }

    #[test]
    fn selection_requires_train_and_validation_gates() {
        let train = metrics(MIN_BACKTEST_TRADES, 1.0, 1.0);
        let validation = metrics(MIN_BACKTEST_TRADES, 1.0, 1.0);
        let failed_train = metrics(MIN_BACKTEST_TRADES - 1, 100.0, 1.0);
        assert!(selection_eligible(&train, &validation));
        assert!(selection_eligible(&failed_train, &validation));
    }

    #[test]
    fn multi_exit_candidate_is_single_position_configuration() {
        let candidate = AlternativeGridParams {
            exits: canonical_exit_stack(&[
                GridExitFamily::Ladder,
                GridExitFamily::AtrTrailing {
                    atr_period: 14,
                    multiplier: 1.5,
                },
            ]),
            ..AlternativeGridParams::default()
        };
        assert!((3..=6).contains(&candidate.entries.len()));
        assert!(candidate.validate().is_ok());
        assert!(
            candidate
                .exits
                .iter()
                .any(|exit| matches!(exit, GridExitFamily::Ladder))
        );
        assert!(
            candidate
                .exits
                .iter()
                .any(|exit| matches!(exit, GridExitFamily::AtrTrailing { .. }))
        );
        assert!(
            candidate
                .exits
                .iter()
                .any(|exit| matches!(exit, GridExitFamily::CrossDownFull { .. }))
        );
    }
}
