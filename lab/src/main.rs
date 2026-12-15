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
    trades: usize,
    return_pct: f64,
    drawdown_pct: f64,
    win_rate_pct: f64,
    profit_factor: f64,
}

fn main() {
    let db = env::var("ROUTER_DB").unwrap_or_else(|_| {
        format!(
            "{}/Library/Application Support/Bybit BTC Unified Grid Trader/bars.sqlite3",
            env::var("HOME").unwrap()
        )
    });
    let out =
        PathBuf::from(env::var("LAB_REPORT").unwrap_or_else(|_| "reports/latest.json".into()));
    let conn = Connection::open(db).expect("open candle database");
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
                            let r = run_backtest_range_with_entry_families(
                                "BTCUSDT", 35, &bars, &p, &selected, 100.0, 0.95, 2.0, 0.00055,
                                &mask, None, None,
                            );
                            rows.push(ResultRow {
                                families: selected.iter().map(|f| format!("{f:?}")).collect(),
                                lookback,
                                ema_fast: fast,
                                ema_slow: slow,
                                stop_loss_pct: stop,
                                take_profit_pct: target,
                                trades: r.total_trades,
                                return_pct: r.total_return_pct,
                                drawdown_pct: r.max_drawdown,
                                win_rate_pct: r.win_rate,
                                profit_factor: r.profit_factor,
                            });
                        }
                    }
                }
            }
        }
    }
    rows.sort_by(|a, b| b.return_pct.total_cmp(&a.return_pct));
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::write(&out, serde_json::to_vec_pretty(&rows).unwrap()).unwrap();
    for row in rows.iter().take(10) {
        println!(
            "return={:+.2}% dd={:.2}% trades={} pf={:.2} families={:?}",
            row.return_pct, row.drawdown_pct, row.trades, row.profit_factor, row.families
        );
    }
    println!("wrote {} results to {}", rows.len(), out.display());
}
