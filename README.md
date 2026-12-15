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

Run:

```sh
cargo run --release -p tr-strategy
```

Override the data source or report path:

```sh
ROUTER_DB=/path/to/bars.sqlite3 LAB_REPORT=reports/run.json cargo run --release -p tr-strategy
```

This project never promotes strategies, changes paper state, places orders, or deploys the app. A candidate must pass separate out-of-sample and risk gates before it can be considered for the trading repository.
