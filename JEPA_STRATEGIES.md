# JEPA Strategy & Search Space Reference

This document lists all entry families, exit families, grid constructions, and promotion rules referenced and tested by the staged JEPA research pipeline in `BYBIT-BTC-Strategy-Lab`.

> **How 20 Entry Families + 11 Exit Families Cover 100+ Strategies:**
> Each of the **20 active `AlternativeEntry` families** is a parameterized archetype covering multiple indicator setups (plus `CustomExpression`, which synthesizes dynamic normalized indicator expressions). Because every promotable candidate stacks **`3..=6` distinct entries** (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`) paired with any of the **11 `GridExitFamily` variants** and tuned parameters, the search space spans thousands of distinct multi-regime strategies—for example:
> `Entries: [EmaSlope(ema=21) + Breakout(lb=14) + CustomExpression(fast=8,slow=34)]` + `Exits: [AtrTrailing + CrossDownFull]` + `Safety EMA: 2/14`.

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
13. **`SfpSweep`** *(scenario: `sfp_sweep`)*
    - Swing Failure Pattern liquidity sweep below prior `lookback` low with reclaim and volume confirmation.
    - Parameters: `lookback` (`10..=30`), `min_vol_mult` (`1.0..=2.5`).
14. **`ChoppinessBreakout`** *(scenario: `choppiness_breakout`)*
    - Triggers when Choppiness Index is below `max_chop` (trending) and price breaks out above `lookback` high.
    - Parameters: `period` (`10..=20`), `max_chop` (`38.0..=52.0`), `lookback` (`10..=30`).
15. **`IchimokuBreakout`** *(scenario: `ichimoku_breakout`)*
    - Triggers on bullish Ichimoku Tenkan/Kijun/Kumo breakout.
    - Parameters: `conversion` (`7..=12`), `base` (`20..=30`), `span_b` (`44..=60`).
16. **`PivotReclaim`** *(scenario: `pivot_reclaim`)*
    - Triggers when price reclaims the prior-bar pivot level with volume confirmation.
    - Parameters: `min_vol_mult` (`0.8..=2.0`).
17. **`MfiReclaim`** *(scenario: `mfi_reclaim`)*
    - Volume-weighted mean-reversion entry when Money Flow Index recovers from `oversold`.
    - Parameters: `period` (`10..=20`), `oversold` (`20.0..=35.0`).
18. **`StochRsiPop`** *(scenario: `stoch_rsi_pop`)*
    - Triggers when Stochastic RSI crosses up from below `threshold`.
    - Parameters: `period` (`10..=20`), `threshold` (`15.0..=30.0`).
19. **`CciReclaim`** *(scenario: `cci_reclaim`)*
    - Triggers when Commodity Channel Index reclaims above `threshold` from oversold territory.
    - Parameters: `period` (`14..=28`), `threshold` (`-120.0..=-80.0`).
20. **`EfficiencyBreakout`** *(scenario: `efficiency_breakout`)*
    - Kaufman Efficiency Ratio breakout when directional efficiency exceeds `min_efficiency`.
    - Parameters: `period` (`10..=24`), `min_efficiency` (`0.35..=0.7`).
21. **`EmaCross`** *(legacy-readable only; rejected by `validate_for_promotion`)*

---

## 2. Exit Families (`GridExitFamily`)

Every exit stack includes a mandatory **safety EMA cross-down exit** (`safety_ema_fast` in `2..=7`, `safety_ema_slow` in `8..=14`) plus one or more of:

1. **`Ladder`** — Takes partial profits at each grid TP level (`levels`).
2. **`AtrTrailing`** — Trailing stop at `peak_close - multiplier * ATR(atr_period)`.
3. **`TimedProfit`** — Full exit after `max_hold_bars` if net return >= `min_profit_pct`.
4. **`SmartBreakeven`** — Fee- & slippage-aware breakeven floor (`entry * (1 + 2*fee + 2*slip + 0.0002)`), armed only once `peak_close >= entry + arm_atr_multiple * ATR(atr_period)` and locked at `max(true_be, entry + lock_atr_multiple * ATR)`.
5. **`Ratchet`** — Step/ATR trailing stop with `activation_pct`, `step`, `offset`, and optional `CrossDownOverride` (`None`, `FirstStopTranche`, `ImmediateFull`).
6. **`CrossDownFull`** — Mandatory safety EMA cross-down exit (`min_profit_pct`).
7. **`SupertrendTrail`** — Trailing stop using Supertrend (`atr_period`, `multiplier`).
8. **`DonchianLowTrail`** — Trailing stop at the `lookback`-bar Donchian low.
9. **`RsiOverboughtExit`** — Full exit when RSI(`period`) exceeds `threshold`.
10. **`BollingerUpperExit`** — Full exit when price touches/exceeds the upper Bollinger Band (`period`, `std_mult`).
11. **`StagnationExit`** — Time-based exit after `max_hold_bars` if price progress is below `min_atr_progress * ATR(atr_period)`.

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
- **Ranking**: Combines return, campaign confidence, `1.25×` drawdown penalty, Calmar bonus, **JEPA regime dispersion** (`traded_regimes / observed_regimes` across `Trend`, `Expansion`, `Compression`, `Chop`), and `RegimeStrategyAffinity` (in `staged_research.rs`).
- **Cadence & Promotion Guards**: Research runs on a 15m (900s) cadence. In `bot.rs`, parameter promotions enforce a 2-candle minimum param run and a flat-position promotion guard. Dual **15m Adaptive Paper Trader** + **24h Daily Paper Trader** with web dashboard run in `paper_bot.rs`.
- **Hard Promotion Gate**: positive net return, profit factor `>= 1.0`, finite non-negative drawdown `< MAX_FULL_WINDOW_DRAWDOWN_PCT` (`4.99%`), valid data/structure, causal replay/parity evidence, and `3..=6` distinct entries across `>= 2` scenarios. Campaign and opportunity counts are adaptive evidence telemetry: sparse safe candidates may continue, but no-trade candidates and liquidating candidates cannot promote.
- **No `STOP_LOSS` Rule**: Intrabar `STOP_LOSS` exits are forbidden in both JEPA's backtester (`alternative_grid.rs`) and live/paper execution (`bot.rs`); positions exit via strategy exit families and `Safety EMA` cross-down.

---

## 5. How JEPA Works: Architecture, Goal, Learning & Analysis

### Goal
JEPA's goal is to **maximize net profit across changing 35-minute BTCUSDT market regimes while controlling drawdown**, rather than overfitting to a single isolated burst. It prefers strategies that:
- Generate positive returns across multiple distinct market regimes (`regime_dispersion_score`),
- Maintain strong risk-adjusted returns (`Calmar`-style reward with `1.25×` drawdown penalty), and
- Pass strict causal next-candle replay and the shared safety/promotion contract (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`).

### Structure
- **Online State (`jepa.rs`)**: `JepaState` maintains causal market-state embeddings, uncertainty estimates, sample counts, and `RegimeStrategyAffinity`.
- **Batch & Streaming Updates**: `observe_completed_batch` processes completed 35m candles in $O(N)$ time without lookahead; `jepa_risk_profile` classifies the active regime (`Trend`, `Expansion`, `Compression`, `Chop`).
- **4-Stage Search (`staged_research.rs`)**: Evaluates `EntryFinalists` → `ExitRatchetFinalists` → `Combination` + `RiskRefinement` → `FullWindowSelection` over `2,056` completed 35m bars (`256` warm-up + `1,800` scored).

### Learning Capabilities
- **Regime-Strategy Affinity (`RegimeStrategyAffinity`)**: Persistently records how each strategy family performs under each detected `JepaRegime` across research cycles, biasing finalist selection toward families with proven affinity for the current regime.
- **Seed-Winner Carryover & Local Mutation**: Each cycle loads the best historical winner (`load_best_historical_alternative_winner`) and fine-tunes it alongside fresh `3..=6` entry/exit combinations and `CustomExpression` dynamic indicators.
- **Bounded Risk Refinement**: Over-drawdown candidates receive deterministic, regime-ordered exit/risk mutations rather than blind random restarts.

### Analysis Methods
- **Causal Feature Extraction**: Computes strictly backward-looking return, ATR/volatility, EMA slope, and range-compression features on completed 35m bars only.
- **Regime Dispersion Scoring (`regime_dispersion_score`)**: Measures `traded_regimes / observed_regimes` across the 1,800-bar scored window so concentrated one-burst strategies are penalized.
- **Exact Causal Replay Gate**: Every finalist is replayed bar-by-bar with next-candle execution, taker fees, and slippage before it can be promoted to paper trading.
- **Candidate/code boundary**: JEPA produces parameter candidates and evidence, not executable trading code. Only the fixed, versioned Rust paper executor can turn a validated candidate into an order.
