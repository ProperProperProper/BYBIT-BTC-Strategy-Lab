//! Run the bounded alternative-grid research set on the authoritative local
//! BTCUSDT cache. This is exploratory research only; it does not promote a
//! candidate or change paper-trading configuration.

use std::error::Error;
use std::fs;

use tr_core::Timeframe;
use tr_data::{
    BACKTEST_SLIPPAGE_BPS, BarCache, PRODUCTION_STRATEGY_INTERVAL_MINUTES, TAKER_FEE_RATE,
    runtime_dir,
};
use tr_strategy::{
    bounded_alternative_grid_candidates, evaluate_alternative_grid_candidates,
    exact_trailing_five_day_35m,
};

fn main() -> Result<(), Box<dyn Error>> {
    let cache = BarCache::open(runtime_dir().join("bars.sqlite3"))?;
    let cached = cache.load("BTCUSDT", Timeframe::M35, 2_400)?;
    let candles = exact_trailing_five_day_35m(&cached)?;
    let candidates = bounded_alternative_grid_candidates();
    let mut evaluations = evaluate_alternative_grid_candidates(
        "BTCUSDT",
        PRODUCTION_STRATEGY_INTERVAL_MINUTES,
        &candles,
        &candidates,
        10_000.0,
        0.95,
        BACKTEST_SLIPPAGE_BPS,
        TAKER_FEE_RATE,
    )?;
    let report_dir = tr_data::runtime_dir().join("research");
    fs::create_dir_all(&report_dir)?;
    let report_path = report_dir.join(format!(
        "alternative-grid-{}.json",
        chrono::Utc::now().timestamp_millis()
    ));
    let report = serde_json::json!({
        "kind": "alternative_ema_grid_research",
        "symbol": "BTCUSDT",
        "interval_minutes": 35,
        "candle_count": candles.len(),
        "start_ts": candles.first().map(|bar| bar.ts),
        "end_ts": candles.last().map(|bar| bar.ts),
        "fees_included": true,
        "slippage_bps": BACKTEST_SLIPPAGE_BPS,
        "candidate_count": evaluations.len(),
        "evaluations": evaluations.iter().map(|evaluation| serde_json::json!({
            "params": evaluation.params,
            "result": evaluation.result,
        })).collect::<Vec<_>>(),
    });
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("research_report={}", report_path.display());
    evaluations.sort_by(|left, right| {
        right
            .result
            .total_return_pct
            .total_cmp(&left.result.total_return_pct)
            .then_with(|| {
                left.result
                    .max_drawdown
                    .total_cmp(&right.result.max_drawdown)
            })
    });
    println!("candles={} candidates={}", candles.len(), evaluations.len());
    for (rank, evaluation) in evaluations.iter().take(10).enumerate() {
        println!(
            "rank={} return_pct={:.3} pf={:.3} drawdown_pct={:.3} fills={} campaigns={} params={:?}",
            rank + 1,
            evaluation.result.total_return_pct,
            evaluation.result.profit_factor,
            evaluation.result.max_drawdown,
            evaluation.result.exit_fill_count(),
            evaluation.result.entry_campaign_count(),
            evaluation.params,
        );
    }
    Ok(())
}
