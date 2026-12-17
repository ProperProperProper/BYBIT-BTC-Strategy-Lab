# Causal Multi-Regime Strategy Discovery and Execution in Cryptocurrency Perpetual Futures via Joint Embedding Predictive Architectures

**Authors / System:** Bybit BTC Strategy Lab (`BYBIT-BTC-Strategy-Lab` Automated Quantitative Research Engine)  
**Target Market:** `BTCUSDT` Linear Perpetual Futures (35-minute OHLCV bars)  
**Keywords:** Algorithmic Trading, Non-Stationarity, Causal Replay, Joint Embedding Predictive Architecture (JEPA), Regime-Strategy Affinity, Combinatorial Strategy Search

---

## Abstract

Cryptocurrency perpetual futures exhibit severe non-stationarity, heavy-tailed volatility clustering, and abrupt structural regime shifts that routinely invalidate static backtests. Conventional strategy discovery pipelines frequently suffer from two fatal pathologies: (1) *lookahead bias* introduced by non-causal normalization, forming-candle leakage, or in-bar execution assumptions, and (2) *single-regime overfitting*, where a strategy calibrated to a single market phase collapses during regime transitions. We present the architecture and formal methodology of the **Bybit BTC Strategy Lab**, a causal, multi-regime quantitative research and execution engine. Our system enforces strict temporal causality over a `2,056`-bar evaluation window (`256` warm-up bars + `1,800` scored bars, spanning `43.75` days at 35-minute resolution) with next-candle execution, explicit taker fees, slippage modeling, `60,000 ms` Best-Bid-Offer (BBO) freshness gating, and a zero-redraw live execution invariant. To adaptively characterize market state without future leakage, we introduce an $O(N)$ causal Joint Embedding Predictive Architecture (`JepaState`, `observe_completed_batch`) that classifies market conditions into four discrete regimes (`Trend`, `Expansion`, `Compression`, `Chop`), computes deterministic and neural-blended risk profiles (`jepa_risk_profile`), and tracks exponential moving strategy-regime performance (`RegimeStrategyAffinity`). Finally, we formulate a combinatorial strategy search space comprising 20 active `AlternativeEntry` families, 11 `GridExitFamily` variants, and a `CustomExpression` AST evaluator bounded by `ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`, requiring candidate strategies to demonstrate robustness across $\ge 2$ distinct market scenarios.

---

## 1. Introduction & Problem Formulation

### 1.1 Non-Stationarity in Cryptocurrency Perpetuals
Unlike traditional equities or fixed-income instruments, `BTCUSDT` linear perpetual futures trade continuously ($24/7$) across fragmented global liquidity venues, driven by funding-rate dynamics, liquidation cascades, and macroeconomic liquidity shocks. Formally, let $\{P_t\}_{t=1}^T$ denote the mid-price process and $r_t = \ln(P_t / P_{t-1})$ the log-return series. The conditional distribution $p(r_{t+1} \mid \mathcal{F}_t)$ is strongly non-stationary: its first four moments—mean, variance, skewness, and kurtosis—shift abruptly across distinct market regimes. Strategies optimized under an i.i.d. or stationary-ergodic assumption experience severe out-of-sample degradation when the underlying data-generating process transitions from low-volatility compression to high-volatility expansion or directional trend.

### 1.2 Lookahead Bias and Execution Leakage
Backtesting engines commonly introduce subtle lookahead bias through:
1. **Forming-Candle Leakage:** Evaluating indicators or regime classifiers on an incomplete bar $B_t$ whose high, low, close, and volume are not yet realized at decision time.
2. **Non-Causal Normalization:** Computing rolling z-scores, volatility percentiles, or feature embeddings using statistics from $t' > t$.
3. **In-Bar Execution:** Assuming fills at the close of bar $B_t$ using signals derived from $B_t$ itself, ignoring network latency, order-book spread, and BBO staleness.

### 1.3 Single-Regime Overfitting
Even when causality is preserved, optimizing a single entry/exit parameterization over a monolithic historical window biases selection toward the dominant regime of that sample. A mean-reverting grid strategy may achieve high Sharpe ratios during prolonged `Chop` or `Compression` regimes while accumulating catastrophic inventory drawdowns during an unhedged `Trend` or `Expansion` regime.

To address these three failure modes simultaneously, we formulate strategy discovery as a **causal, multi-regime combinatorial optimization problem**:
$$\max_{\theta \in \Theta} \;\; \mathcal{U}(\theta) \quad \text{subject to} \quad \mathcal{C}_{\text{causal}}(\theta) = \text{true}, \quad \sum_{s \in \mathcal{S}} \mathbb{I}\!\left[\text{Pass}(\theta, s)\right] \ge 2,$$
where $\Theta$ is the combinatorial strategy space, $\mathcal{C}_{\text{causal}}$ enforces strict prefix-only information flow, and $\mathcal{S}$ is a set of distinct market scenarios.

---

## 2. Data & Causal Replay Methodology

### 2.1 Market Data & Evaluation Window
The primary research and execution instrument is `BTCUSDT` linear perpetual futures sampled at **35-minute** (`35m`) candle resolution. Each evaluation episode operates on a fixed-length window of $W = 2,056$ completed bars:
$$W = W_{\text{warm-up}} + W_{\text{scored}} = 256 + 1,800 = 2,056 \text{ bars}.$$
At $35$ minutes per bar, the $1,800$-bar scored horizon corresponds to:
$$T_{\text{scored}} = 1,800 \times 35 \text{ min} = 63,000 \text{ min} = 1,050 \text{ hours} = 43.75 \text{ days}.$$
The initial $256$ bars ($5.97$ days) serve strictly as a causal warm-up prefix to stabilize moving averages, volatility estimators, and JEPA latent state before any scored trade is permitted.

### 2.2 Causal Execution & Microstructure Constraints
To eliminate lookahead bias and bridge the sim-to-real gap, the replay engine enforces four structural invariants:
1. **Next-Candle Execution:** Signals generated from completed bar $B_t$ are eligible for execution no earlier than the open of bar $B_{t+1}$.
2. **Taker Fees & Slippage:** Every executed fill incurs explicit taker fee deductions and adverse slippage modeling calibrated to order size and bar range.
3. **BBO Freshness Gating (`60,000 ms`):** In live and replay-verified execution, Best-Bid-Offer (BBO) quotes are rejected if their timestamp age exceeds $60,000\text{ ms}$ ($60\text{ s}$), preventing execution against stale book snapshots during exchange disconnects or feed stalls.
4. **No-Redraw Invariant:** Once a candle $B_t$ is closed and its timestamp `bar.ts` is committed, its OHLCV values and derived causal state are immutable. Forming candles cannot overwrite learned state, and duplicate or revised timestamps are rejected.

---

## 3. Joint Embedding Predictive Architecture (JEPA) & Regime-Strategy Affinity

### 3.1 Causal State & $O(N)$ Batch Observation
The market-state encoder is implemented in `crates/strategy/src/jepa.rs` via `JepaState`, which maintains:
- `last_features: Option<[f64; FEATURE_COUNT]>` (causal feature vector computed strictly from a completed prefix),
- `velocity: [f64; FEATURE_COUNT]` (exponentially smoothed feature transition velocity),
- `last_ts: Option<i64>` (last accepted completed-candle timestamp, enforcing no-redraw),
- `horizon_error: [f64; 3]` (delayed per-horizon absolute latent-return error),
- `salience: [[JepaSalience; REGIME_COUNT]; 3]` and `strategy_affinity: RegimeStrategyAffinity`.

To achieve linear-time causal replay without $O(N^2)$ prefix recomputation, `observe_completed_batch(state: &mut JepaState, candles: &[Bar]) -> usize` (in `crates/strategy/src/jepa.rs`) processes a slice of completed bars in a single $O(N)$ pass, producing bit-for-bit identical state transitions to bar-by-bar `observe_completed` calls while rejecting already-observed or invalid timestamps.

### 3.2 Regime Taxonomy & Risk Profiling
`JepaState` classifies each completed prefix into one of four discrete `JepaRegime` states:
- **`Trend`**: Persistent directional drift with aligned multi-horizon momentum.
- **`Expansion`**: High-volatility breakout and range expansion.
- **`Compression`**: Volatility contraction and tight range-bound consolidation.
- **`Chop`**: Mean-reverting, whipsaw-prone price action lacking directional persistence.

Given a completed candle window, `jepa_risk_profile(candles: &[Bar], config_root: Option<&Path>)` (in `crates/strategy/src/staged_research.rs`) computes a bounded risk score $\rho \in [0, 1]$ and current `JepaRegime`. First, the deterministic JEPA risk is computed from the mean expected adverse move across the three forecast horizons and overall forecast uncertainty:
$$\rho_{\text{det}} = \operatorname{clamp}\!\left(\frac{1}{3}\sum_{h=1}^{3} \max(0, \text{expected\_adverse\_move}_h) + \text{uncertainty},\; 0,\; 1\right).$$
When an offline causal neural capability record is available at `config_root` with timestamp $\le \text{last\_ts}$, `jepa_risk_profile` blends $\rho_{\text{det}}$ with the neural risk $\rho_{\text{neural}} = \operatorname{clamp}(\bar{u}_{\text{neural}} + \text{drawdown}_{\text{cf}}, 0, 1)$:
$$\rho = \operatorname{clamp}\!\left(0.65\,\rho_{\text{det}} + 0.35\,\rho_{\text{neural}},\; 0,\; 1\right).$$

### 3.3 Regime-Strategy Affinity
To couple regime detection with strategy selection, `RegimeStrategyAffinity` (in `crates/strategy/src/jepa.rs`) maintains an exponentially weighted moving average (EWMA) reward score $A(r, f)$ for each `(JepaRegime, family)` pair, keyed as `"{regime:?}::{family}"`:
$$A_{k+1}(r, f) = 0.85\, A_k(r, f) + 0.15\, \operatorname{clamp}(R_k, -20.0, 20.0),$$
where $R_k$ is the realized finite reward for strategy family $f$ under regime $r$. This enables the research engine to dynamically prioritize strategy families with proven empirical affinity for the active market regime.

---

## 4. Combinatorial Strategy Search Space

### 4.1 Entry Families (`AlternativeEntry`)
The strategy search space is defined in `crates/strategy/src/alternative_grid.rs` and `crates/strategy/src/ema_grid_entries.rs`. At its core are **20 active `AlternativeEntry` families** spanning trend-following, mean-reversion, volatility-breakout, microstructure/order-flow, and composite signal paradigms. Rather than relying on a single monolithic entry trigger, candidate strategies compose a stack of entry conditions.

### 4.2 Grid Exit Variants (`GridExitFamily`)
Position management and inventory unwinding are governed by **11 `GridExitFamily` variants** (defined in `crates/strategy/src/alternative_grid.rs`), supporting percentage-spaced and ATR-spaced grid constructions (`GridConstruction::Percentage` and `GridConstruction::AtrSpaced`), adaptive trailing stops, regime-conditioned take-profit targets, and adverse-excursion circuit breakers.

### 4.3 `CustomExpression` & Stack Bounds
To express non-linear interactions between technical features without hardcoding every combination, the engine supports a `CustomExpression` evaluator that parses and evaluates symbolic feature expressions causally on completed-bar prefixes.

Entry composition is constrained by `ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)` (defined in `crates/strategy/src/alternative_grid.rs` and enforced in `crates/strategy/src/randomized_research.rs`):
$$3 \le |\mathcal{E}_{\text{stack}}| \le 6.$$
This lower bound prevents single-indicator fragility, while the upper bound regularizes model complexity and mitigates combinatorial overfitting.

### 4.4 Multi-Scenario Robustness Criterion
Every candidate strategy $\theta \in \Theta$ is evaluated across multiple distinct market scenarios $\mathcal{S}$ (e.g., distinct historical regimes or stress-tested replay slices). A candidate is promoted only if it satisfies the multi-scenario pass criterion:
$$\sum_{s \in \mathcal{S}} \mathbb{I}\!\left[\text{Pass}(\theta, s)\right] \ge 2,$$
ensuring that no strategy is selected solely on the basis of single-regime overfitting.


---

## 5. Four-Stage Evolutionary & Refinement Pipeline

To balance exploration breadth against causal execution fidelity, `staged_research.rs` executes a deterministic **four-stage evolutionary and refinement pipeline** (`candidates_per_stage >= 32`):

1. **Stage 1 — `EntryFinalists`**: Evaluates candidate entry stacks drawn from the 20 active entry families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`) paired with baseline exit configurations, retaining the top-performing entry finalists.
2. **Stage 2 — `ExitRatchetFinalists`**: Pairs the Stage 1 entry finalists with candidate exit/ratchet configurations across the 11 exit families to identify complementary trade-management and profit-locking dynamics.
3. **Stage 3 — `Combination` + `RiskRefinement`**: Crosses the surviving entry and exit finalists and applies targeted risk-parameter refinement (trailing-stop, take-profit, and sizing bounds; no `STOP_LOSS`) to form candidate strategies.
4. **Stage 4 — `FullWindowSelection`**: Evaluates all surviving candidates over the full **2,056-bar** 35m window (`256` warm-up + `1,800` scored bars) using exact causal next-candle replay.

### Scoring & Evidence Thresholds

- **Evidence policy**: Campaign count and opportunity count are adaptive evidence telemetry. A low-frequency candidate is not rejected solely for having few campaigns, while a no-trade candidate cannot promote. Hard safety remains non-negotiable: liquidation, invalid data/structure, non-finite metrics, non-positive return, profit factor below 1, or drawdown at/above 5% reject promotion.
- **Composite Objective**: Candidates are scored using a Calmar-based objective with a **1.25× drawdown penalty** combined with `regime_dispersion_score`, rewarding strategies that achieve strong risk-adjusted returns while maintaining positive participation across multiple JEPA-detected market regimes.

---

## 6. Live Paper-Trading Architecture & Promotion Guards

The live/paper runtime (`bybit-btc-strategy-lab`) couples continuous background research with strict execution and promotion safety:

- **15m Research Cadence (`900s`)**: Every 15 minutes (`900s`), the research loop pulls the latest completed 35m candles from `tr-data`, runs the four-stage JEPA research pipeline, and produces ranked candidate parameter sets.
- **Promotion Guards (`bot.rs`)**: Newly discovered winning parameters are **never** hot-swapped mid-trade or prematurely. `bot.rs` enforces two hard guards before promotion:
  1. **2-Candle Minimum Parameter Run**: The currently active parameter set must have been active for at least 2 completed 35m candles.
  2. **Flat-Position Guard**: The active position must be completely flat (no open position) at the promotion boundary.
- **Candidate/code boundary**: Staged research emits serialized `StrategyParams` and replay evidence only. It does not emit executable trading code. The paper bot applies those parameters through the fixed, versioned Rust execution path; malformed, stale, unvalidated, liquidating, or replay-unproven candidates are blocked.
- **Dual Paper Traders & Web Dashboard (`paper_bot.rs`)**: `paper_bot.rs` runs two independent paper traders side by side—a **15m Adaptive Paper Trader** (which adopts promoted parameters from the 15m research loop) and a **24h Daily Paper Trader** (which holds a daily-cadence parameter baseline)—with separate wallets, PnL, and trade histories. Live BBO quotes are validated against a 60,000 ms freshness threshold with no redraw or backdated fills, and exposed via a lightweight web dashboard at `http://127.0.0.1:8787` (`/api/status`, `/api/snapshot`, `/api/start`, `/api/stop`).

---

## 7. Verification, Reproducibility & Limitations

### Workspace Test Suite

The workspace is verified by an automated test suite spanning all crates:

| Crate / Target | Test Count | Scope |
| :--- | :--- | :--- |
| `lab` (`bybit-btc-strategy-lab`) | 15 | Runtime, promotion guards, and paper-bot integration |
| `tr-core` | 89 | Core execution types, backtester, fees, slippage, and accounting |
| `tr-data` | 74 + 2 | SQLite candle cache, 35m aggregation, and market-data integrity |
| `tr-proto` | 4 | Protocol and serialization contracts |
| `tr-strategy` | 275 + 4 (`jepa_salience_contract`) + 35 (`parity_regressions`) | Strategy families, JEPA salience contracts, and causal parity regressions |

### Reproducibility

- **Deterministic Seeds**: Evolutionary sampling and staged search use deterministic seeds so that identical 2,056-bar SQLite snapshots produce reproducible candidate rankings.
- **Provenance Metadata**: Research reports record the source database hash, bar-range metadata, and build commit.

### Limitations & Future Work

- **Paper-Only Execution**: The system is strictly a research and paper-trading environment; live order routing and exchange-side execution remain out of scope.
- **Single-Position Constraint**: One open position at a time with no pyramiding simplifies risk accounting but leaves multi-leg or scaled-in exposure for future work.
- **Regime Window Sensitivity**: Extending JEPA regime conditioning across multi-timeframe horizons (e.g., 1h/4h context) is a natural next step.

---

## 8. Conclusion & Codebase Traceability Appendix

**BYBIT-BTC-Strategy-Lab** demonstrates a cohesive architecture for autonomous 35-minute BTCUSDT strategy research and paper trading: combining a 20-entry / 11-exit strategy space, JEPA regime-affinity and dispersion scoring, a four-stage evolutionary pipeline, exact causal next-candle replay, and dual live paper traders guarded by strict promotion invariants.

### Appendix: Codebase Traceability

| Concept / Component | Crate | File / Symbol |
| :--- | :--- | :--- |
| Four-stage pipeline (`EntryFinalists`, `ExitRatchetFinalists`, `Combination`, `RiskRefinement`, `FullWindowSelection`) | `tr-strategy` | `staged_research.rs` |
| Regime affinity & dispersion (`RegimeStrategyAffinity`, `regime_dispersion_score`) | `tr-strategy` | `staged_research.rs` |
| Entry/exit family bounds (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`, `MIN_BACKTEST_TRADES = 3`) | `tr-strategy` | `tr-strategy` (`staged_research.rs` / strategy definitions) |
| JEPA salience & parity regression tests (`jepa_salience_contract`, `parity_regressions`) | `tr-strategy` | `tr-strategy/tests/` |
| Shared causal backtester, fees, slippage, accounting | `tr-core` | `tr-core` |
| Local SQLite cache & 35m candle aggregation | `tr-data` | `tr-data` |
| Protocol & serialization types | `tr-proto` | `tr-proto` |
| 15m (`900s`) cadence, 2-candle & flat-position promotion guards | `bybit-btc-strategy-lab` | `bot.rs` |
| Dual **15m Adaptive** & **24h Daily Paper Trader** + web dashboard (`:8787`) | `bybit-btc-strategy-lab` | `paper_bot.rs` |
