# Bybit BTC Strategy Lab

Dedicated offline research project for improving the BTCUSDT strategy. It is deliberately separate from the live/paper application.

The lab:

- reads completed Bybit BTCUSDT 35-minute candles from the local SQLite cache;
- tests combinations of five causal entry families;
- uses the shared production backtester, fees, slippage, and next-candle execution;
- enforces one open position at a time and no pyramiding;
- records every tested configuration and ranks by net return, drawdown, trade count, and profit factor; drawdown is reported for risk awareness, not used as a hard selection gate.
- treats four completed trades as the minimum evidence threshold.

Run:

```sh
cargo run --release
```

Override the data source or report path:

```sh
ROUTER_DB=/path/to/bars.sqlite3 LAB_REPORT=reports/run.json cargo run --release
```

This project never promotes strategies, changes paper state, places orders, or deploys the app. A candidate must pass separate out-of-sample and risk gates before it can be considered for the trading repository.
