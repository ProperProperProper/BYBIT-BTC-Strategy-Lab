# Bybit BTC Strategy Lab

Dedicated offline research project for improving the BTCUSDT strategy. It is deliberately separate from the live/paper application.

The lab:

- reads completed Bybit BTCUSDT 35-minute candles from the local SQLite cache;
- evaluates single-entry causal strategy candidates across complementary non-cross entry families (breakout, EMA-slope trend, and volatility expansion) without combining entry orders in one position;
- uses the shared production backtester, fees, slippage, and next-candle execution;
- enforces one open position at a time and no pyramiding;
- records every tested configuration and ranks by net return, drawdown, trade count, and profit factor; drawdown is reported for risk awareness, not used as a hard selection gate.
- treats three completed trades (`MIN_BACKTEST_TRADES = 3`) as the minimum evidence threshold.

The reproducible campaign requires exactly 2,056 completed 35-minute candles:
256 warm-up candles followed by 1,800 scored candles. The input SQLite database
is local and ignored by Git; the report is JSON and written under the ignored
`reports/` directory by default. The runner records the source database hash,
bar-range metadata, and build commit so a result can be traced to its inputs.

## Workspace Crates & Runtime

- `tr-strategy`: offline strategy lab, staged JEPA research (`staged_research.rs` with `RegimeStrategyAffinity`), 20 active entry families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`), and 11 exit families.
- `tr-data`: local SQLite candle/market-data cache and 35m aggregation.
- `tr-core` / `tr-proto`: shared execution types, backtester, and protocol definitions.
- `bybit-btc-strategy-lab`: live/paper runtime (`bot.rs` and `paper_bot.rs`), running on a 15m (900s) research cadence with a 2-candle minimum parameter run and flat-position promotion guard in `bot.rs`, plus the dual **15m Adaptive Paper Trader** and **24h Daily Paper Trader** with web dashboard in `paper_bot.rs`.

Run:

```sh
cargo run --release -p tr-strategy
```

Override the data source or report path:

```sh
ROUTER_DB=/path/to/bars.sqlite3 LAB_REPORT=reports/run.json cargo run --release -p tr-strategy
```

This project never promotes strategies, changes paper state, places orders, or deploys the app. A candidate must pass separate out-of-sample and risk gates before it can be considered for the trading repository.
