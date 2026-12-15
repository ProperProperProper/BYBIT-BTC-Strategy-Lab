use rusqlite::Connection;
use serde::Serialize;
use std::{env, fs, path::PathBuf};
use tr_core::Bar;
use tr_strategy::{
    StrategyParams, hypotheses::FIVE_ENTRY_ROUTER_FAMILIES, run_backtest_range_with_entry_families,
};

#[derive(Debug, Serialize)]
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
}

#[derive(Debug, Serialize)]
struct WindowResult {
    trades: usize,
    return_pct: f64,
    drawdown_pct: f64,
    win_rate_pct: f64,
    profit_factor: f64,
}

const MIN_TRADES: usize = 20;
const MAX_DRAWDOWN_PCT: f64 = 15.0;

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
    assert!(bars.len() >= 300, "need at least 300 completed 35m candles");
    let mask = vec![true; bars.len()];
    let train_end = bars.len() * 60 / 100;
    let validation_end = bars.len() * 80 / 100;
    assert!(train_end > 0 && validation_end > train_end && validation_end < bars.len());
    let train_start_ts = bars[0].ts;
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
                for slow in [11, 14, 21] {
                    if fast >= slow {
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
    if let Some(parent) = out.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&out, serde_json::to_vec_pretty(&rows).unwrap()).unwrap();
    for row in rows.iter().take(10) {
        println!(
            "validation={:+.2}% dd={:.2}% trades={} test={:+.2}% test_dd={:.2}% families={:?}",
            row.validation.return_pct,
            row.validation.drawdown_pct,
            row.validation.trades,
            row.test.return_pct,
            row.test.drawdown_pct,
            row.families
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
}
