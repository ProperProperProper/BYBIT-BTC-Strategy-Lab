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
5. **`RsiPullback`** *(scenario: `rsi_pullback`)*
   - Pullback / mean-reversion entry when RSI recovers from oversold territory.
   - Parameters: `period` (`7..=21`), `oversold` (`25.0..=40.0`).
6. **`BollingerReclaim`** *(scenario: `bollinger_reclaim`)*
   - Triggers when price reclaims the lower Bollinger Band.
   - Parameters: `period` (`14..=30`), `std_mult` (`1.5..=2.5`).
7. **`KeltnerReclaim`** *(scenario: `keltner_reclaim`)*
   - Triggers when price reclaims the lower Keltner Channel.
   - Parameters: `period` (`14..=30`), `atr_mult` (`1.2..=2.5`).
8. **`SupertrendFlip`** *(scenario: `supertrend_flip`)*
   - Triggers when Supertrend flips bullish.
   - Parameters: `atr_period` (`7..=21`), `multiplier` (`1.5..=3.5`).
9. **`AdxTrend`** *(scenario: `adx_trend`)*
   - Trend-strength entry when ADX exceeds `min_adx` with bullish directional bias.
   - Parameters: `period` (`10..=21`), `min_adx` (`18.0..=30.0`).
10. **`MacdCross`** *(scenario: `macd_cross`)*
    - Triggers on bullish MACD line / signal line crossover.
    - Parameters: `fast` (`8..=14`), `slow` (`20..=30`), `signal` (`7..=12`).
11. **`VwapReclaim`** *(scenario: `vwap_reclaim`)*
    - Triggers when price reclaims VWAP with volume confirmation.
    - Parameters: `min_volume_mult` (`0.8..=2.0`).
12. **`ObvBreakout`** *(scenario: `obv_breakout`)*
    - Triggers when On-Balance Volume breaks out above its prior `lookback` high.
    - Parameters: `lookback` (`12..=48`).
13. **`EmaCross`** *(legacy-readable only; rejected by `validate_for_promotion`)*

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
