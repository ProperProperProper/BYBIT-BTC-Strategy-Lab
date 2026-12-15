# JEPA Strategy & Search Space Reference

This document lists all entry families, exit families, grid constructions, and promotion rules referenced and tested by the staged JEPA research pipeline in `BYBIT-BTC-Strategy-Lab`.

---

## 1. Entry Families (`AlternativeEntry`)

Every promotable candidate must be a **multi-entry stack of `3..=6` distinct entries** spanning **at least 2 distinct regime scenarios** (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`):

1. **`Breakout`** *(scenario: `breakout`)*
   - Triggers when `close > max(prior high over lookback) * (1 + buffer_pct)`.
   - Parameters: `lookback`, `buffer_pct`.
2. **`EmaSlope`** *(scenario: `ema_slope`)*
   - Triggers when `EMA(close, ema_period)` rises by at least `min_slope_pct` over `slope_bars`.
   - Parameters: `ema_period`, `slope_bars`, `min_slope_pct`.
3. **`VolatilityExpansion`** *(scenario: `volatility_expansion`)*
   - Triggers when `(high - low) / ATR(atr_period) >= min_range_atr` and `(close - prev_close) / prev_close >= min_close_change_pct`.
   - Parameters: `atr_period`, `min_range_atr`, `min_close_change_pct`.
4. **`CustomExpression`** *(scenario: `custom_expression`)*
   - Causal normalized indicator expression: `(EMA(close, fast_period) - EMA(close, slow_period)) / ATR(atr_period) > threshold`.
   - Parameters: `fast_period`, `slow_period`, `atr_period`, `threshold`.
5. **`EmaCross`** *(legacy-readable only; rejected by `validate_for_promotion`)*

---

## 2. Exit Families (`GridExitFamily`)

Every exit stack includes a mandatory **safety EMA cross-down exit** (`safety_ema_fast` in `2..=7`, `safety_ema_slow` in `8..=14`) plus one or more of:

1. **`Ladder`** — Takes partial profits at each grid TP level (`levels`).
2. **`AtrTrailing`** — Trailing stop at `peak_close - multiplier * ATR(atr_period)`.
3. **`TimedProfit`** — Full exit after `max_hold_bars` if net return >= `min_profit_pct`.
4. **`SmartBreakeven`** — Fee- & slippage-aware breakeven floor (`entry * (1 + 2*fee + 2*slip + 0.0002)`), armed only once `peak_close >= entry + arm_atr_multiple * ATR(atr_period)` and locked at `max(true_be, entry + lock_atr_multiple * ATR)`.
5. **`Ratchet`** — Step/ATR trailing stop with `activation_pct`, `step`, `offset`, and optional `CrossDownOverride` (`None`, `FirstStopTranche`, `ImmediateFull`).
6. **`CrossDownFull`** — Mandatory safety EMA cross-down exit (`min_profit_pct`).

---

## 3. Grid Construction, Sizing & Activation

- **Grid Construction (`GridConstruction`)**:
  - `Percentage { spacing_pct }`
  - `AtrSpaced { atr_period, multiplier }`
  - `VolatilityAdaptive { atr_period, baseline_period, base_spacing_pct, min_factor, max_factor }`
- **Tranche Sizing (`TrancheSizing`)**:
  - `EqualQuantity`
  - `EqualDollar`
- **Grid Activation (`GridActivation`)**:
  - `Always`
  - `RangeCompression { lookback, max_range_pct, max_atr_pct, confirmations }`

---

## 4. Staged JEPA Pipeline & Promotion Gate

- **Window**: `2,056` completed 35m candles (`256` warm-up + `1,800` scored = 43.75 days).
- **Stages**:
  1. `EntryFinalists` (seeded with previous winner + local mutations + fresh random `3..=6` stacks)
  2. `ExitRatchetFinalists` (seeded with previous winner + local mutations + randomized exits)
  3. `Combination` + `RiskRefinement` (regime-ordered mutations for over-drawdown candidates)
  4. `FullWindowSelection`
- **Ranking**: Combines return, campaign confidence, `1.25×` drawdown penalty, Calmar bonus, and **JEPA regime dispersion** (`traded_regimes / observed_regimes` across `Trend`, `Expansion`, `Compression`, `Chop`).
- **Hard Promotion Gate**: `>= 3` campaigns (`MIN_BACKTEST_TRADES = 3`), positive net return, profit factor `>= 1.0`, valid finite drawdown, `3..=6` distinct entries across `>= 2` scenarios.
