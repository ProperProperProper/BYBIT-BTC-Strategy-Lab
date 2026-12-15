use rusqlite::Connection;
use serde::Serialize;
use std::{env, fs, path::PathBuf};
use tr_core::Bar;
use tr_strategy::alternative_grid::canonical_exit_stack;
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

const MIN_TRADES: usize = 20;
const MAX_DRAWDOWN_PCT: f64 = 15.0;
const SAFETY_EMA_FAST_BOUNDS: (usize, usize) = (2, 7);
const SAFETY_EMA_SLOW_BOUNDS: (usize, usize) = (8, 14);

const REQUIRED_CANDLES: usize = WARMUP_THIRTY_FIVE_MINUTE_BARS + CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;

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
    r.trades >= MIN_TRADES
        && r.return_pct.is_finite()
        && r.return_pct > 0.0
        && r.drawdown_pct.is_finite()
        && r.drawdown_pct < MAX_DRAWDOWN_PCT
}

fn selection_eligible(train: &WindowResult, validation: &WindowResult) -> bool {
    eligible(train) && eligible(validation)
}

fn exit_labels(exits: &[GridExitFamily]) -> Vec<String> {
    exits.iter().map(|exit| format!("{exit:?}")).collect()
}

fn valid_multi_exit_candidate(params: &AlternativeGridParams) -> bool {
    params.validate().is_ok()
        && params.entries.len() == 1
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
            35,
            bars,
            params.clone(),
            100.0,
            0.95,
            2.0,
            0.00055,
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
        capital: 100.0,
        allocation: 0.95,
        slippage_bps: 2.0,
        commission: 0.00055,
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

fn main() {
    // Keep the lab independent from the desktop app's machine-specific
    // Application Support path. Supply a copied SQLite cache explicitly, or
    // place one at the documented local default.
    let db = env::var("ROUTER_DB").unwrap_or_else(|_| "data/bars.sqlite3".into());
    let out =
        PathBuf::from(env::var("LAB_REPORT").unwrap_or_else(|_| "reports/latest.json".into()));
    let conn =
        Connection::open(&db).unwrap_or_else(|error| panic!("open candle database {db}: {error}"));
    let mut stmt = conn
        .prepare("select ts,o,h,l,c,v from bars where symbol='BTCUSDT' and tf='35m' order by ts")
        .unwrap();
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
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        bars.len() >= REQUIRED_CANDLES,
        "need at least {REQUIRED_CANDLES} completed 35m candles"
    );
    let start = bars.len() - REQUIRED_CANDLES;
    let bars = &bars[start..];
    assert!(
        bars.windows(2)
            .all(|pair| pair[1].ts - pair[0].ts == 35 * 60),
        "35m candle window contains a gap"
    );
    assert!(
        bars.iter().all(|bar| bar.ts.rem_euclid(35 * 60) == 0),
        "35m candle window is not aligned to the UTC 35-minute clock"
    );
    let scored = &bars[WARMUP_THIRTY_FIVE_MINUTE_BARS..];
    assert_eq!(scored.len(), CAMPAIGN_THIRTY_FIVE_MINUTE_BARS);
    let mask = vec![true; bars.len()];
    let train_end = WARMUP_THIRTY_FIVE_MINUTE_BARS + scored.len() * 60 / 100;
    let validation_end = WARMUP_THIRTY_FIVE_MINUTE_BARS + scored.len() * 80 / 100;
    let train_start_ts = bars[WARMUP_THIRTY_FIVE_MINUTE_BARS].ts;
    let validation_start_ts = bars[train_end].ts;
    let test_start_ts = bars[validation_end].ts;
    let end_ts = bars.last().unwrap().ts + 1;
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
            for fast in [2, 5, 8] {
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
                                35,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                2.0,
                                0.00055,
                                &mask,
                                Some(train_start_ts),
                                Some(validation_start_ts),
                            );
                            let validation = run_backtest_range_with_entry_families(
                                "BTCUSDT",
                                35,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                2.0,
                                0.00055,
                                &mask,
                                Some(validation_start_ts),
                                Some(test_start_ts),
                            );
                            let test = run_backtest_range_with_entry_families(
                                "BTCUSDT",
                                35,
                                &bars,
                                &p,
                                &selected,
                                100.0,
                                0.95,
                                2.0,
                                0.00055,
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
    if let Some(parent) = out.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(
        &out,
        serde_json::to_vec_pretty(&LabReport {
            router: rows.clone(),
            multi_exit: multi_exit.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    for row in rows.iter().take(10) {
        println!(
            "selected={} validation={:+.2}% dd={:.2}% trades={} test={:+.2}% test_dd={:.2}% test_gate={} families={:?}",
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
            "multi-exit selected={} validation={:+.2}% dd={:.2}% trades={} test={:+.2}% exits={:?} safety_ema={}/{}",
            row.selected,
            row.validation.return_pct,
            row.validation.drawdown_pct,
            row.validation.trades,
            row.test.return_pct,
            row.exits,
            row.safety_ema_fast,
            row.safety_ema_slow
        );
    }
    println!("wrote {} results to {}", rows.len(), out.display());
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
    fn eligibility_rejects_weak_or_risky_windows() {
        assert!(!eligible(&metrics(19, 20.0, 5.0)));
        assert!(!eligible(&metrics(20, 0.0, 5.0)));
        assert!(!eligible(&metrics(20, 20.0, 15.0)));
        assert!(eligible(&metrics(20, 1.0, 14.99)));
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
        let train = metrics(20, 1.0, 10.0);
        let validation = metrics(20, 1.0, 10.0);
        let failed_train = metrics(19, 100.0, 1.0);
        assert!(selection_eligible(&train, &validation));
        assert!(!selection_eligible(&failed_train, &validation));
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
        assert_eq!(candidate.entries.len(), 1);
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
