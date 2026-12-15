//! JEPA/agent research runner.
//!
//! This is an isolated research command. It accepts the authoritative local
//! completed 35-minute cache, generates a seeded factorial/randomized candidate
//! pool, causally replays every candidate through the shared order engine, and
//! persists the complete proposal/result ledger. It never calls promotion or
//! paper-trading configuration code.

use std::error::Error;
use std::fs;
use tr_core::Timeframe;
use tr_data::{BACKTEST_SLIPPAGE_BPS, BarCache, runtime_dir};
use tr_strategy::{
    RandomizedResearchBounds, RandomizedResearchConfig, exact_trailing_five_day_35m,
    persist_randomized_research_report, run_randomized_research,
};

fn main() -> Result<(), Box<dyn Error>> {
    let seed = std::env::var("JEPA_RESEARCH_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0x5EED_4C7B_2026_0004_u64);
    let candidate_count = std::env::var("JEPA_RESEARCH_CANDIDATES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(128_usize);
    let config = RandomizedResearchConfig {
        seed,
        candidate_count,
        slippage_bps: BACKTEST_SLIPPAGE_BPS,
        ..Default::default()
    };
    let cache = BarCache::open(runtime_dir().join("bars.sqlite3"))?;
    let cached = cache.load("BTCUSDT", Timeframe::M35, 2_400)?;
    let candles = exact_trailing_five_day_35m(&cached)?;
    let report = run_randomized_research(
        "BTCUSDT",
        &candles,
        config,
        RandomizedResearchBounds::default(),
    )?;
    let dir = runtime_dir().join("research");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "jepa-randomized-{}-{}.json",
        seed,
        chrono::Utc::now().timestamp_millis()
    ));
    persist_randomized_research_report(&path, &report)?;
    println!("report={}", path.display());
    println!(
        "seed={} candles={} candidates={}",
        report.metadata.seed,
        report.metadata.candle_count,
        report.evaluations.len()
    );
    for ranking in &report.exit_rankings {
        println!(
            "exit_rank={} family={} candidates={} best_return_pct={:.3} pf={:.3} drawdown_pct={:.3}",
            ranking.rank,
            ranking.exit_family,
            ranking.candidate_count,
            ranking.best_return_pct,
            ranking.best_profit_factor,
            ranking.best_drawdown_pct
        );
    }
    Ok(())
}
