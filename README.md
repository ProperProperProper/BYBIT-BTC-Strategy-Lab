# Bybit BTC Strategy Lab

## What This Project Does

**BYBIT-BTC-Strategy-Lab** is an autonomous **BTCUSDT (35-minute)** quantitative strategy research and paper-trading system for Bybit:

- **Continuous Staged Research + JEPA**: Every 15 minutes (`900s`), a staged research pipeline searches across **20 active entry families** (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`) and **11 exit families** over a strict **2,056-bar 35m window** (`256` warm-up + `1,800` scored bars), using **JEPA regime detection**, **Regime-Strategy Affinity**, and **regime dispersion** to favor strategies that profit across multiple market conditions with controlled drawdown.
- **Exact Causal Replay & Promotion**: Qualified winners (`MIN_BACKTEST_TRADES = 3`) are verified with exact causal next-candle replay before promotion, and only promoted when flat and after the active parameters have run for at least 2 candles.
- **Dual Paper Trading & Live Web Dashboard**: Runs two independent paper traders side by side—a **15m Adaptive Paper Trader** and a **24h Daily Paper Trader**—with live BBO pricing (no redraw or backdated fills), separate wallet/PnL/trade tracking, and a lightweight web dashboard at `http://127.0.0.1:8787`.

See [SETUP.md](SETUP.md) for macOS, Ubuntu, and openSUSE installation instructions, and [PAPER.md](PAPER.md) for the technical paper detailing the architecture, JEPA regime detection, and staged research pipeline.

---

## Architecture & Data Flow

1. **35m Candle Aggregation**: Completed Bybit BTCUSDT candles are aggregated into 35-minute bars and stored in the local SQLite cache (`tr-data`).
2. **2,056-Bar Window**: Research evaluates a strict 2,056-bar 35m window (`256` warm-up bars + `1,800` scored bars).
3. **15m Staged JEPA Research**: Every 15 minutes (`900s`), `staged_research.rs` searches across 20 active entry families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`) and 11 exit families using JEPA regime detection, `RegimeStrategyAffinity`, and `regime_dispersion_score` to favor strategies that perform across multiple market regimes.
4. **Exact Causal Replay Gate**: Qualified candidates (`MIN_BACKTEST_TRADES = 3`) are verified with exact causal next-candle replay before promotion.
5. **2-Candle & Flat-Position Promotion Guard**: `bot.rs` only promotes new parameters when the active position is flat and the current parameters have run for at least 2 candles.
6. **Dual Paper Traders**: `paper_bot.rs` runs two independent paper traders side by side—a **15m Adaptive Paper Trader** and a **24h Daily Paper Trader**—with separate wallets, PnL, and trade histories.

## Web Dashboard & HTTP API

Running `paper_bot` serves a live web dashboard at `http://127.0.0.1:8787` (override with `--port <PORT>`):

- **HTTP Endpoints**:
  - `GET /api/status` — Current bot status, active parameters, and trader snapshots.
  - `GET /api/snapshot` — Alias for `/api/status`.
  - `POST /api/start` — Start the paper trading loop.
  - `POST /api/stop` — Stop the paper trading loop.
- **Dashboard Views**:
  - Side-by-side **15m Adaptive** vs **24h Daily Paper Trader** cards.
  - Separate trade history tables for each paper trader.
  - Top 6 staged research candidates from the latest research cycle.

## Paper Trading Guarantees

- **60s Tick Cadence**: The paper runner ticks every 60 seconds by default (override with `--tick-secs <SECS>`).
- **60,000 ms BBO Freshness**: Live Best Bid/Offer (BBO) quotes are validated against a 60,000 ms freshness threshold.
- **No Redraw / No Backdated Fills**: Orders execute strictly on live BBO pricing at tick time; historical bars and fills are never redrawn or backdated.

---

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
