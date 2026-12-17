# Bybit BTC Strategy Lab

## What This Project Does

**BYBIT-BTC-Strategy-Lab** is an autonomous **BTCUSDT (35-minute)** quantitative strategy research and paper-trading system for Bybit:

- **Autonomous Staged Research + JEPA**: A staged research pipeline refreshes at most once per rolling 24 hours (with bounded retries and an explicit manual trigger), searching across the active entry and exit families over a strict **461-bar 35m window** (`256` warm-up + `205` scored bars, the complete five-calendar-day 35m interval), using **JEPA regime detection**, **Regime-Strategy Affinity**, and **regime dispersion** to favor strategies that profit across multiple market conditions with controlled drawdown.
- **Exact Causal Replay & Promotion**: Research candidates are verified with exact causal next-candle replay before promotion. Campaign count is adaptive evidence, not a fixed hard gate; liquidation, invalid data/structure, non-finite metrics, non-positive return, profit factor below 1, or drawdown at/above 5% always reject promotion. Promotion also requires the bot to be flat and the active parameters to have run for at least 2 candles.
- **Dual Paper Trading & Live Web Dashboard**: Runs two independent paper traders side by side—a **15m Adaptive Paper Trader** and a **24h Daily Paper Trader**—with live BBO pricing (no redraw or backdated fills), separate wallet/PnL/trade tracking, and a lightweight web dashboard at `http://127.0.0.1:8787`.

See [SETUP.md](SETUP.md) for macOS, Ubuntu, and openSUSE installation instructions, and [PAPER.md](PAPER.md) for the technical paper detailing the architecture, JEPA regime detection, and staged research pipeline.

---

## Architecture & Data Flow

1. **35m Candle Aggregation**: Completed Bybit BTCUSDT candles are aggregated into 35-minute bars and stored in the local SQLite cache (`tr-data`).
2. **461-Bar Window**: Research evaluates a strict 461-bar 35m window (`256` warm-up bars + `205` scored bars).
3. **24h Staged JEPA Research**: On a rolling 24-hour refresh (or an explicit manual trigger), `staged_research.rs` searches across the active entry and exit families using JEPA regime detection, `RegimeStrategyAffinity`, and `regime_dispersion_score` to favor strategies that perform across multiple market regimes.
4. **Exact Causal Replay Gate**: Generated candidates are parameter records, not executable code. They become eligible for paper activation only after exact causal replay, candidate validation, and persisted evidence checks.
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
- **Restart-safe autonomous recovery**: Research retries are persisted, bounded, and surfaced through the status API before the next scheduled retry; a failed cycle cannot remain falsely marked as running.
- **Candidate diagnostics**: The evaluation harness classifies failures as `HARD_SAFETY` (liquidation, nonfinite metrics, DD-cap breach, structural corruption) or `SOFT_EVIDENCE` (weak/low-trade evidence, low PF, parity, or insufficient campaigns). Soft candidates remain visible for diagnosis but cannot become active until the existing promotion contract passes.
- **Paper-only activation**: Only a persisted, evidence-bound qualified promotion can authorize a strategy; malformed or stale paper configuration cannot activate entries.
- **Code-driven execution boundary**: JEPA/research may generate or mutate parameter candidates, but the paper bot executes only the versioned Rust signal, sizing, fill, fee, and liquidation logic. Candidate JSON cannot introduce executable code or bypass validation.

---

Dedicated offline research project for improving the BTCUSDT strategy. It is deliberately separate from the live/paper application.

The lab:

- reads completed Bybit BTCUSDT 35-minute candles from the local SQLite cache;
- evaluates single-entry causal strategy candidates across complementary non-cross entry families (breakout, EMA-slope trend, and volatility expansion) without combining entry orders in one position;
- uses the shared production backtester, fees, slippage, and next-candle execution;
- enforces one open position at a time and no pyramiding;
- records every tested configuration and ranks candidates by net return, drawdown, trade count, and profit factor; promotion requires finite non-negative drawdown below `MAX_FULL_WINDOW_DRAWDOWN_PCT` (`4.99%`). Over-cap results remain available for audit telemetry only.
- treats campaign count and opportunity count as adaptive evidence telemetry. Sparse safe markets remain researchable; no-trade candidates, unsafe candidates, or candidates without causal replay evidence cannot promote.

The reproducible campaign requires exactly 461 completed 35-minute candles:
256 warm-up candles followed by 205 scored candles covering five calendar days.
The input SQLite database
is local and ignored by Git; the report is JSON and written under the ignored
`reports/` directory by default. The runner records the source database hash,
bar-range metadata, and build commit so a result can be traced to its inputs.

## Workspace Crates & Runtime

- `tr-strategy`: offline strategy lab, staged JEPA research (`staged_research.rs` with `RegimeStrategyAffinity`), 20 active entry families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`), and 11 exit families.
- `tr-data`: local SQLite candle/market-data cache and 35m aggregation.
- `tr-core` / `tr-proto`: shared execution types, backtester, and protocol definitions.
- `bybit-btc-strategy-lab`: live/paper runtime (`bot.rs` and `paper_bot.rs`), using a frozen five-day scored research window with warmup candles and a rolling 24h refresh, while live paper execution remains tick-driven; promotion stays guarded by the existing safety gates.

Run:

```sh
cargo run --release -p tr-strategy
```

Override the data source or report path:

```sh
ROUTER_DB=/path/to/bars.sqlite3 LAB_REPORT=reports/run.json cargo run --release -p tr-strategy
```

Research candidates are data, not code. The paper runtime executes only reviewed, versioned Rust code after a candidate passes the shared validation, causal replay, risk, parity, and persisted-promotion gates. This repository is paper-only and does not authorize exchange trading.
