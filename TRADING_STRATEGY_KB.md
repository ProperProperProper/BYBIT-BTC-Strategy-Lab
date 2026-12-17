# BTCUSDT 35-minute strategy knowledge base

Status: research catalogue only. Nothing in this document is a promotion or a
claim of profitability. Every candidate must use the canonical completed-candle
replay, 43.75-day scored window (1,800 × 35m), real warmup, Bybit fee/slippage model, and paper
parity checks before it can affect the paper account.

## Design principle

Entries and exits are independent modules. A strategy candidate is a tuple:

```text
entry family × exit family × regime filter × sizing/risk policy
```

The optimizer must not assume that an entry's original exit is optimal. It
should evaluate all permitted exit families against each entry family using
separate parameter namespaces. For the staged JEPA path, slot 0 is the
JEPA/testing-selected exit and slot 1 is mandatory EMA fast cross-down on EMA
slow, using the optimized entry EMA periods. Both belong to the same candidate
and are replayed together before promotion.

Entry modules answer: “when may a new position be opened?”

Exit modules answer: “when must an existing position be reduced or closed?”

Filters may suppress entries but may never manufacture an entry. Protective
stops may always close a position and cannot be vetoed by JEPA or an external
model.

## Evidence base

- Time-series momentum has been documented across liquid futures markets and is
  conceptually distinct from cross-sectional momentum: [Moskowitz, Ooi and
  Pedersen, *Time Series Momentum*](https://www.sciencedirect.com/science/article/pii/S0304405X11002613).
- Cryptocurrency studies have evaluated moving-average/oscillator and trading
  range breakout rules on high-frequency Bitcoin data, with breakout and
  variable-length moving-average rules among the useful baselines:
  [The effectiveness of technical trading rules in cryptocurrency markets](https://www.sciencedirect.com/science/article/pii/S1544612319300315).
- A broader Bitcoin study tested moving averages, trading-range breakouts,
  MACD, ROC, OBV, RSI, and Bollinger rules; results were regime-dependent and
  transaction costs matter: [The profitability of technical trading rules in
  the Bitcoin market](https://app.cochat.ai/papers/10.1016/j.frl.2019.08.011).
- Cross-crypto evidence reports momentum, filter, and channel-breakout rules
  among recurring families, with BTC-specific effects not automatically
  transferable to other coins: [Technical trading and cryptocurrencies](https://link.springer.com/article/10.1007/s10479-019-03357-1).
- Trade-flow imbalance has predictive content for crypto returns, but it needs
  trade/quote data and conservative execution modelling: [Order flow and
  cryptocurrency returns](https://www.efmaefm.org/0EFMAMEETINGS/EFMA%20ANNUAL%20MEETINGS/2025-Greece/papers/OrderFlowpaper.pdf).
- Limit-order-book imbalance is a separate microstructure family from OHLCV
  technical analysis and must be tested with spread, queue, and adverse-selection
  costs: [Deep order flow imbalance](https://onlinelibrary.wiley.com/doi/full/10.1111/mafi.12413).

These sources motivate testable families; they do not establish an edge for
the current Bybit account, current market, or current 43.75-day scored window.

## Evidence-ranked starting order

The 100-strategy universe is broad, but research should start with families
that have positive evidence from more than one independent study and then test
the weaker/conditional families. “Successful” here means positive or superior
risk-adjusted results in a published sample; it is not a guarantee for 35m
BTCUSDT.

1. **Trading-range/channel breakouts** — strongest starting family. Bitcoin
   studies report significant forecasting power and risk-adjusted outperformance
   for several breakout variants, and a separate high-frequency study finds
   breakout/variable-length MA evidence. Sources:
   [Gerritsen et al.](https://app.cochat.ai/papers/10.1016/j.frl.2019.08.011),
   [Hudson and Urquhart](https://link.springer.com/article/10.1007/s10479-019-03357-1),
   and the [high-frequency Bitcoin rule study](https://www.sciencedirect.com/science/article/pii/S1544612319300315).
   Prioritize E01–E05, E19, and E20 with X02–X04.
2. **Moving-average/filter/time-series momentum** — multiple studies report
   positive Bitcoin or crypto evidence, but the result depends on costs,
   sample, and direction. Sources:
   [Bitcoin predictability and profitability via technical analysis](https://apps.olin.wustl.edu/faculty/liuh/Papers/Bitcoin_DLSZZ11.pdf),
   [simple technical rules in Bitcoin markets](https://www.sciencedirect.com/science/article/pii/S1059056024003010),
   and [momentum trading in cryptocurrencies](https://www.sciencedirect.com/science/article/pii/S0165176519303647).
   Prioritize E06–E09, E14, and E20 with X02–X04.
3. **Volatility expansion / breakout continuation** — plausible extension of
   the successful channel family; it requires explicit volatility-normalized
   costs and must be separated from mean reversion. Source support includes
   the volatility-channel literature and the crypto technical-rule evidence;
   treat it as second-tier until the 35m replay confirms it.
4. **Order-flow imbalance** — promising and more directly relevant to short
   horizons, with out-of-sample predictive evidence, but it requires complete
   trades/BBO/L2 data and conservative adverse-selection modelling. Sources:
   [Order flow and cryptocurrency returns](https://www.sciencedirect.com/science/article/pii/S1386418126000029),
   [crypto order-flow analysis](https://ideas.repec.org/a/spr/digfin/v1y2019i1d10.1007_s42521-019-00007-w.html),
   and [deep order-flow imbalance](https://onlinelibrary.wiley.com/doi/full/10.1111/mafi.12413).
5. **Mean reversion, RSI, Bollinger, and contrarian rules** — testable but
   conditional. They can work in range regimes and fail badly in persistent
   trends; the Bitcoin literature is mixed, so these must be gated by a regime
   classifier and evaluated after costs.
6. **Funding, open-interest, liquidation, basis, and time-phase families** —
   useful additional features or filters, not first-choice standalone entries.
   They need aligned, complete event history and must not be allowed to create
   false confidence from sparse observations.

The agent queue should therefore rank candidates by evidence tier before
return, while still evaluating all 100 IDs. A high-return single candidate
does not outrank a lower-return candidate with more campaigns, stable folds,
and positive net expectancy after fees and slippage.

## Entry catalogue

| ID | Entry logic on completed 35m bars | Useful independent parameters | Required data | Main failure mode |
|---|---|---|---|---|
| `donchian_breakout` | Close breaks the prior N-bar high/low; optionally require breakout distance | lookback, close-confirm bars, breakout ATR multiple | OHLCV | false breakouts and late entries |
| `channel_retest` | Breakout, then reclaim/hold of prior channel boundary | channel length, retest bars, tolerance ATR | OHLCV | missed moves, ambiguous retests |
| `ema_trend_momentum` | Fast EMA above slow EMA plus positive slope/return confirmation | fast/slow EMA, slope horizon, minimum displacement | OHLCV | chop and whipsaw |
| `macd_momentum` | MACD cross or histogram expansion aligned with direction | fast/slow/signal, histogram threshold | OHLCV | lag and repeated crossings |
| `roc_momentum` | N-bar return exceeds volatility-scaled threshold | lookback, return threshold, ATR/z-score gate | OHLCV | buying exhaustion |
| `volatility_expansion` | Range/ATR or Bollinger/Keltner width expands from compression | ATR periods, width percentile, expansion multiple | OHLCV | news spikes and immediate reversals |
| `volume_confirmed_breakout` | Price breakout plus relative-volume or dollar-volume confirmation | volume window, minimum relative volume, breakout lookback | OHLCV | volume spikes without continuation |
| `vwap_displacement` | Close crosses/holds session VWAP with directional displacement | VWAP scope, displacement ATR, hold bars | OHLCV and session convention | 24x7 session boundary sensitivity |
| `rsi_reversal` | Oversold/overbought recovery with trend or volatility filter | RSI length, threshold, recovery bars | OHLCV | persistent trends punish fading |
| `bollinger_reversion` | Close returns inside outer band after excursion; optionally require bandwidth regime | length, deviation, re-entry threshold | OHLCV | band walks and volatility regime shifts |
| `keltner_reversion` | Re-entry from ATR channel extreme toward center | EMA length, ATR length, channel multiple | OHLCV | strong directional breakouts |
| `range_fade` | Reject a statistically stable local range edge | range lookback, edge percentile, rejection wick/body rule | OHLCV | range transition to trend |
| `candle_structure` | Multi-bar body/wick pattern confirmed by location and volatility | body ratio, wick ratio, pattern length, level distance | OHLCV | pattern mining/data snooping |
| `order_flow_imbalance` | Signed trade flow or book imbalance predicts next move | event window, imbalance threshold, decay, spread filter | trades/BBO/L2 | feed gaps, spoofing, adverse selection |
| `funding_positioning` | Funding or open-interest shock confirms/contradicts price direction | funding window, z-score, OI change threshold | funding/OI | sparse funding cadence and crowded exits |
| `liquidation_impulse` | Liquidation burst plus reversal/continuation confirmation | liquidation window, notional threshold, follow-through bars | liquidation feed | missing venue-wide liquidation coverage |
| `basis/carry` | Perpetual-vs-index or cross-venue basis dislocation | basis z-score, persistence, hedge rule | index, mark, spot/venue prices | not a standalone directional BTC entry |
| `time_phase` | Conditional entry by UTC quarter-hour/hour/day phase | phase bucket, minimum sample, interaction with another entry | timestamps + OHLCV | unstable calendar effects |
| `regime_switch` | Select one of the above entries based on trend/chop/volatility state | regime classifier and persistence | OHLCV, optionally L2 | regime misclassification |

The current codebase already covers parts of Donchian, EMA, volatility,
volume, VWAP, efficiency, ATR, and registered entry families. The remaining
families should be added as closed, versioned hypotheses—not generated code.

## Exit catalogue

| ID | Exit logic | Independent parameters | What it controls |
|---|---|---|---|
| `fixed_bracket` | Fixed take-profit and stop-loss from entry | TP, SL, fee/slippage hurdle | deterministic baseline |
| `atr_bracket` | ATR-scaled initial target and stop | ATR period, TP multiple, SL multiple | volatility adaptation |
| `trailing_atr` | Arm after favorable move, trail by ATR/peak | activation, ATR period, trail multiple | trend capture |
| `chandelier` | Exit below highest high minus ATR multiple | lookback, ATR period, multiple | long trend protection |
| `structure_break` | Exit on close below/above recent swing or channel | swing lookback, confirmation bars | structural invalidation |
| `ema_exit` | Exit on close across a chosen EMA | EMA length, confirmation bars | trend decay |
| `vwap_exit` | Exit after loss of VWAP or displacement mean | VWAP scope, tolerance, hold bars | intraday mean reversion |
| `time_stop` | Close after maximum bars or no-progress period | max bars, minimum favorable excursion | capital turnover |
| `scale_out` | Partial profit at target, runner uses another exit | first target, fraction, runner exit | payoff distribution |
| `breakeven` | Move protective stop after favorable movement | trigger distance, offset | loss containment |
| `volatility_stop` | Close when volatility shock invalidates expected path | shock percentile, persistence | gap/news defence |
| `signal_reversal` | Close when an independently computed opposite signal appears | opposite entry family, confirmation | regime transition |
| `funding_exit` | Close before costly funding or positioning event | funding threshold, time-to-event | carry-aware risk |
| `liquidation_exit` | Exit on liquidation/flow exhaustion | impulse threshold, confirmation | event-driven protection |
| `end_of_window` | Research-only close at scored-window end | window boundary | replay accounting only |

An exit must be evaluated on causal completed-candle inputs except explicitly
modelled intrabar protective triggers. Exit parameters must not be silently
copied from entry parameters; every coupling must be represented and tested.

## Filters and regime state

Filters are separate from entries and exits:

1. `trend`: EMA spread, ADX/DMI, directional efficiency, channel slope.
2. `volatility`: ATR percentile, realized volatility, Bollinger/Keltner width.
3. `liquidity`: spread, BBO depth, volume, expected slippage.
4. `market_structure`: VWAP displacement, prior highs/lows, swing distance.
5. `microstructure`: trade imbalance, book imbalance, queue pressure.
6. `positioning`: funding, open interest, liquidation intensity, basis.
7. `time_phase`: UTC hour/quarter-hour effects, only with minimum sample sizes.

JEPA should describe state and salience, not veto a protective exit. An agent
may select a candidate composition for research, but the replay must evaluate
the full composition without looking at future bars.

## 35-minute conversion rules

- Source data is 1-minute BTCUSDT and is locally aggregated to exactly 35m.
- A 35m signal is formed only after the aggregate candle closes.
- Execution occurs on the next available 35m candle, normally at its open or
  the configured conservative marketable fill.
- A 35m lookback is measured in completed 35m candles, not minutes. For example,
  15 bars = 525 minutes (8 hours 45 minutes) and 90 bars = 3,150 minutes
  (52 hours 30 minutes).
- Intrabar exits may use persisted BBO/trade data only when the same information
  is available to paper and backtest paths.
- Indicators must be warm-started from real preceding candles; warmup bars do
  not count toward scored performance.
- The canonical BTCUSDT score is exactly 1,800 completed 35-minute candles
  (43.75 days) after 256 35-minute warm-up candles (2,056 aggregated candles
  total). The source contract is 71,960 completed one-minute candles (`2,056 × 35`).
  The score boundary must be explicit in every result.
- Crypto has no equity-session close. Any “session” feature must declare its UTC
  reset convention and be tested against alternate boundaries.
- Fees, slippage, funding, minimum quantity, leverage, and one-position rules
  are part of every candidate replay.

## Candidate generation plan

For canonical BTCUSDT, research agents should generate a Cartesian but bounded
experiment plan:

```text
entries × exits × filters × risk policies
```

Use staged selection to control multiple testing:

1. Build a fixed, versioned registry of entry and exit modules.
2. Run broad cheap screening on the `1,800`-bar 35m scored window (43.75 days, after `256` warm-up bars = `2,056` total) with realistic costs.
3. Re-run the top families with full replay, BBO, funding, and parity checks.
4. Require stability under parameter perturbations and record the result.
5. Treat campaign count, opportunity count, profit factor, and trade count as
   adaptive evidence telemetry for staged JEPA promotion; there is no fixed
   minimum campaign-count blocker because the market may produce sparse signals. The active
   staged gate is strictly positive net return and drawdown below
   `MAX_FULL_WINDOW_DRAWDOWN_PCT` (`4.99%`), plus structural, data-integrity,
   exact-candidate-provenance, and paper-compatibility checks. Over-cap results
   remain telemetry only.
6. Keep the best entry, best exit, and best composition as separate audit rows.
7. Promote only a complete composition with exact paper parity. For staged
   JEPA, the active gate is positive net return with drawdown below the shared
   `4.99%` cap, plus structural and data-integrity checks. The canonical path
   keeps its stricter full-window quality gate; do not apply that gate to
   staged telemetry.
8. Keep the candidate/code boundary explicit: generated candidates are serialized
   parameters and evidence, never executable code. Only the versioned Rust
   executor may translate validated parameters into paper orders.

## Knowledge-base fields to persist

Every research result should record:

```text
hypothesis_id
entry_id / entry_params
exit_id / exit_params
filter_ids / filter_params
risk_policy_id / risk_params
source_data_start / source_data_end
warmup_start / score_start / score_end
bar_count / completed_bar_count
trade_campaign_count / wins / losses
gross_pnl / fees / slippage / funding / net_pnl
return_pct / drawdown / profit_factor / expectancy / exposure
perturbation_results
code_commit / replay_manifest / promotion_status
```

## Priority queue for this project

1. Keep the existing Donchian/EMA/volume families as baselines.
2. Add independent `trailing_atr`, `chandelier`, `structure_break`, and
   `time_stop` exits.
3. Add Bollinger/Keltner reversion entries with a strict trend filter.
4. Add volatility-compression-to-expansion entries.
5. Add BBO/trade-flow imbalance only after feed completeness and conservative
   fill parity are proven.
6. Add funding/open-interest/liquidation filters as separate features, not as
   hidden entry logic.
7. Compare compositions using campaign count, costs, drawdown, parameter
   sensitivity, and exact paper parity—not the single highest return candidate.

## Non-negotiable anti-overfitting rules

- No future candle, forming aggregate, future funding, or revised BBO may enter
  a prior decision.
- No model-generated code can enter the paper path without compilation, tests,
  replay, parity, and an auditable commit.
- Do not rank candidates only by return; include costs, drawdown, trade count,
  exposure, stability, and sensitivity.
- Do not call one profitable trade a profitable strategy.
- Do not reuse a parameter tuned on the scored window as if it were an
  independent validation result.
- Structural strategy changes and parameter changes must have separate IDs and
  separate evidence.

## Mathematical primitives

Let each completed 35m candle be (t), with open (O_t), high (H_t), low
(L_t), close (C_t), and volume (V_t). All signals below use information
available through (t); execution is on (t+1).

```text
r_t       = ln(C_t / C_{t-1})
TR_t      = max(H_t-L_t, |H_t-C_{t-1}|, |L_t-C_{t-1}|)
ATR_n     = EMA_n(TR)
SMA_n     = (1/n) * sum(C_{t-i}, i=0..n-1)
EMA_n     = alpha*C_t + (1-alpha)*EMA_{t-1}, alpha=2/(n+1)
VWAP_t    = sum(TP_i*V_i) / sum(V_i), TP_i=(H_i+L_i+C_i)/3
ROC_n     = C_t/C_{t-n} - 1
Vol_n     = stdev(r_{t-i}, i=0..n-1) * sqrt(n)
Z_n(x)    = (x_t - SMA_n(x)) / max(stdev_n(x), epsilon)
HH_n      = max(H_{t-i}, i=1..n)       # prior channel, excludes t
LL_n      = min(L_{t-i}, i=1..n)
RVOL_n    = V_t / max(SMA_n(V), epsilon)
ER_n      = |C_t-C_{t-n}| / max(sum(|C_i-C_{i-1}|), epsilon)
BBmid_n   = SMA_n(C); BBupper/lower = BBmid +/- k*stdev_n(C)
Kmid_n    = EMA_n(C); Kupper/lower = Kmid +/- k*ATR_n
DI+/-      = directional movement / ATR; ADX_n = RMA_n(|DI+ - DI-| / (DI+ + DI-))
OFI       = signed bid/ask size or trade-flow imbalance over the event window
FundingZ  = Z_n(funding_rate); OIZ = Z_n(open_interest_change)
``` 

For a long entry, `signal_long = 1` means the predicate is true and the
position is opened on the next candle. The active project is long-only; any
short predicate notation in this catalogue is historical and is not enabled
by the production configuration. A cost hurdle is:

```text
net_return = signed_price_return - entry_fee - exit_fee - slippage - funding
trade_is_viable iff expected(net_return) > 0
```

## 25 entry hypotheses

The following are independently testable entry modules. `confirm` means the
condition must remain true for `d` completed candles; `q_p(x)` is the rolling
p-th percentile.

| ID | Entry predicate |
|---|---|
| E01 | `C_t > HH_n` |
| E02 | `C_t > HH_n + a*ATR_n` |
| E03 | `C_t > HH_n` and `RVOL_v > q_p(RVOL_v)` |
| E04 | `C_t > HH_n`, `EMA_f > EMA_s`, `ER_e > e0` |
| E05 | `C_t` breaks `HH_n`, then retests `HH_n` within `r` bars and closes above it |
| E06 | `EMA_f > EMA_s` and `ROC_m > a*Vol_m` |
| E07 | `EMA_f` crosses above `EMA_s` and `ADX_n > d0` |
| E08 | `MACD(f,s,g) > 0` and histogram slope `> 0` |
| E09 | `ROC_n > q_p(ROC_n)` and `RVOL_v > v0` |
| E10 | `C_t > BBupper_n` after `BBwidth_n < q_p(BBwidth_n)` |
| E11 | `C_t > Kupper_n` and `ATR_n/EMA_n > vol0` |
| E12 | `TR_t/ATR_n > x0`, body direction positive, close in top `z%` of range |
| E13 | `C_t > VWAP_t + a*ATR_n` for `d` bars |
| E14 | `C_t > EMA_n`, EMA slope positive, pullback low touches EMA |
| E15 | bullish RSI recovery: `RSI_n[t-1] < r_low` and `RSI_n[t] > r_low` |
| E16 | Bollinger re-entry: `C_{t-1} < BB_lower`, `C_t > BB_lower`, trend filter true |
| E17 | Keltner mean-reversion recovery from lower band with `ADX_n < d_max` |
| E18 | range-edge rejection: `L_t < LL_n + w` and `C_t > open_t` |
| E19 | close above prior day/UTC-range high with 35m confirmation |
| E20 | higher-high/higher-low sequence over `s` swings plus positive `ER_n` |
| E21 | OFI `> ofi0`, spread `< spread_max`, and signed trade count positive |
| E22 | OFI shock followed by price continuation: `OFI_t > q_p(OFI)` and `r_t > 0` |
| E23 | `FundingZ < f_low` and `OIZ > oi0` with bullish price confirmation |
| E24 | liquidation impulse plus reclaim: liquidation sell notional `> liq0`, then `C_t > VWAP` |
| E25 | regime router: choose E01/E06 in trend and E16/E17 in chop |

## Four independent exit policies

These are deliberately separate from E01–E25. Each entry is paired with each
exit below, yielding 100 concrete strategies before parameter expansion.

```text
X01 fixed bracket:
    stop = entry * (1 - s); target = entry * (1 + p)

X02 ATR bracket:
    stop = entry - s_atr*ATR_n(entry); target = entry + p_atr*ATR_n(entry)

X03 chandelier/trailing:
    arm when MFE >= arm*ATR_n; stop_t = max(stop_{t-1}, HH_since_entry - k*ATR_n)

X04 structure/time exit:
    exit if close < EMA_e or close < swing_low_m, or bars_in_trade >= max_bars;
    choose the first causal trigger.
```

## 100-strategy research universe

Each row is a separate strategy ID. The entry and exit parameters remain
independent in storage and optimization.

| ID | Entry | Exit | ID | Entry | Exit | ID | Entry | Exit | ID | Entry | Exit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| S001 | E01 | X01 | S026 | E07 | X02 | S051 | E13 | X03 | S076 | E19 | X04 |
| S002 | E01 | X02 | S027 | E07 | X03 | S052 | E13 | X04 | S077 | E21 | X01 |
| S003 | E01 | X03 | S028 | E07 | X04 | S053 | E14 | X01 | S078 | E21 | X02 |
| S004 | E01 | X04 | S029 | E08 | X01 | S054 | E14 | X02 | S079 | E21 | X03 |
| S005 | E02 | X01 | S030 | E08 | X02 | S055 | E14 | X03 | S080 | E21 | X04 |
| S006 | E02 | X02 | S031 | E08 | X03 | S056 | E14 | X04 | S081 | E22 | X01 |
| S007 | E02 | X03 | S032 | E08 | X04 | S057 | E15 | X01 | S082 | E22 | X02 |
| S008 | E02 | X04 | S033 | E09 | X01 | S058 | E15 | X02 | S083 | E22 | X03 |
| S009 | E03 | X01 | S034 | E09 | X02 | S059 | E15 | X03 | S084 | E22 | X04 |
| S010 | E03 | X02 | S035 | E09 | X03 | S060 | E15 | X04 | S085 | E23 | X01 |
| S011 | E03 | X03 | S036 | E09 | X04 | S061 | E16 | X01 | S086 | E23 | X02 |
| S012 | E03 | X04 | S037 | E10 | X01 | S062 | E16 | X02 | S087 | E23 | X03 |
| S013 | E04 | X01 | S038 | E10 | X02 | S063 | E16 | X03 | S088 | E23 | X04 |
| S014 | E04 | X02 | S039 | E10 | X03 | S064 | E16 | X04 | S089 | E24 | X01 |
| S015 | E04 | X03 | S040 | E10 | X04 | S065 | E17 | X01 | S090 | E24 | X02 |
| S016 | E04 | X04 | S041 | E11 | X01 | S066 | E17 | X02 | S091 | E24 | X03 |
| S017 | E05 | X01 | S042 | E11 | X02 | S067 | E17 | X03 | S092 | E24 | X04 |
| S018 | E05 | X02 | S043 | E11 | X03 | S068 | E17 | X04 | S093 | E25 | X01 |
| S019 | E05 | X03 | S044 | E11 | X04 | S069 | E18 | X01 | S094 | E25 | X02 |
| S020 | E05 | X04 | S045 | E12 | X01 | S070 | E18 | X02 | S095 | E25 | X03 |
| S021 | E06 | X01 | S046 | E12 | X02 | S071 | E18 | X03 | S096 | E25 | X04 |
| S022 | E06 | X02 | S047 | E12 | X03 | S072 | E18 | X04 | S097 | E20 | X01 |
| S023 | E06 | X03 | S048 | E12 | X04 | S073 | E19 | X01 | S098 | E20 | X02 |
| S024 | E06 | X04 | S049 | E13 | X01 | S074 | E19 | X02 | S099 | E20 | X03 |
| S025 | E07 | X01 | S050 | E13 | X02 | S075 | E19 | X03 | S100 | E20 | X04 |

The registry enforces unique `(entry_id, exit_id, entry_params, exit_params,
filter_params)` fingerprints so the 100 count is a count of materially distinct
hypotheses, not duplicated rows.

## Parameter namespaces

Entry parameters and exit parameters must be optimized independently:

```json
{
  "entry": {
    "id": "E03",
    "lookback": 45,
    "breakout_atr": 0.5,
    "volume_window": 20,
    "min_relative_volume": 1.2
  },
  "exit": {
    "id": "X03",
    "atr_period": 14,
    "activation_atr": 1.0,
    "trail_atr": 2.5,
    "max_bars": 90
  }
}
```

An entry change must not silently mutate `stop_loss_pct`; an exit change must
not silently mutate `donchian_lookback`. This separation is required for
attribution, ablation, and agent self-improvement.

## Expansion to 200 strategies

The first 100 IDs use E01–E25 paired with X01–X04. The next four exits create
100 additional materially different hypotheses:

```text
X05 time-decay/profit-lock:
    if bars_in_trade >= n and MFE < min_mfe: exit;
    if MFE >= lock_trigger: stop = max(stop, entry + lock_offset*ATR_n)

X06 EMA/VWAP loss-of-edge:
    exit if close crosses EMA_e against the position for d confirmations,
    or signed displacement from VWAP falls below -v*ATR_n.

X07 signal-reversal:
    exit if the independently evaluated opposing entry family is true for d
    completed bars; protective stop remains active regardless.

X08 volatility-shock/time cap:
    exit if TR_t/ATR_n > shock_multiple and close moves against the position,
    or if bars_in_trade >= max_bars; no future-bar information is used.
```

The additional exit parameters are independent from entry parameters:

```json
{
  "exit": {
    "id": "X05",
    "max_bars": 72,
    "minimum_favorable_excursion_atr": 0.25,
    "profit_lock_trigger_atr": 1.0,
    "profit_lock_offset_atr": 0.10
  }
}
```

### Additional strategy IDs S101–S200

Each row is a separate entry/exit composition. Together with S001–S100, this
produces exactly 200 combinations: 25 entries × 8 exits.

| ID | Entry | Exit | ID | Entry | Exit | ID | Entry | Exit | ID | Entry | Exit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| S101 | E01 | X05 | S126 | E07 | X06 | S151 | E13 | X07 | S176 | E19 | X08 |
| S102 | E01 | X06 | S127 | E07 | X07 | S152 | E13 | X08 | S177 | E21 | X05 |
| S103 | E01 | X07 | S128 | E07 | X08 | S153 | E14 | X05 | S178 | E21 | X06 |
| S104 | E01 | X08 | S129 | E08 | X05 | S154 | E14 | X06 | S179 | E21 | X07 |
| S105 | E02 | X05 | S130 | E08 | X06 | S155 | E14 | X07 | S180 | E21 | X08 |
| S106 | E02 | X06 | S131 | E08 | X07 | S156 | E14 | X08 | S181 | E22 | X05 |
| S107 | E02 | X07 | S132 | E08 | X08 | S157 | E15 | X05 | S182 | E22 | X06 |
| S108 | E02 | X08 | S133 | E09 | X05 | S158 | E15 | X06 | S183 | E22 | X07 |
| S109 | E03 | X05 | S134 | E09 | X06 | S159 | E15 | X07 | S184 | E22 | X08 |
| S110 | E03 | X06 | S135 | E09 | X07 | S160 | E15 | X08 | S185 | E23 | X05 |
| S111 | E03 | X07 | S136 | E09 | X08 | S161 | E16 | X05 | S186 | E23 | X06 |
| S112 | E03 | X08 | S137 | E10 | X05 | S162 | E16 | X06 | S187 | E23 | X07 |
| S113 | E04 | X05 | S138 | E10 | X06 | S163 | E16 | X07 | S188 | E23 | X08 |
| S114 | E04 | X06 | S139 | E10 | X07 | S164 | E16 | X08 | S189 | E24 | X05 |
| S115 | E04 | X07 | S140 | E10 | X08 | S165 | E17 | X05 | S190 | E24 | X06 |
| S116 | E04 | X08 | S141 | E11 | X05 | S166 | E17 | X06 | S191 | E24 | X07 |
| S117 | E05 | X05 | S142 | E11 | X06 | S167 | E17 | X07 | S192 | E24 | X08 |
| S118 | E05 | X06 | S143 | E11 | X07 | S168 | E17 | X08 | S193 | E25 | X05 |
| S119 | E05 | X07 | S144 | E11 | X08 | S169 | E18 | X05 | S194 | E25 | X06 |
| S120 | E05 | X08 | S145 | E12 | X05 | S170 | E18 | X06 | S195 | E25 | X07 |
| S121 | E06 | X05 | S146 | E12 | X06 | S171 | E18 | X07 | S196 | E25 | X08 |
| S122 | E06 | X06 | S147 | E12 | X07 | S172 | E18 | X08 | S197 | E20 | X05 |
| S123 | E06 | X07 | S148 | E12 | X08 | S173 | E19 | X05 | S198 | E20 | X06 |
| S124 | E06 | X08 | S149 | E13 | X05 | S174 | E19 | X06 | S199 | E20 | X07 |
| S125 | E07 | X05 | S150 | E13 | X06 | S175 | E19 | X07 | S200 | E20 | X08 |

The registry should reject duplicate fingerprints and store each strategy as:

```text
strategy_id + entry_id + entry_params + filter_params
           + exit_id + exit_params + risk_params
```

The agent may rank all 200, but staged promotion still requires positive net
return, finite drawdown telemetry, full-window replay, and replay/paper
parity. A larger catalogue increases
multiple-testing risk, so the registry
must also record the total candidate count and selection procedure for every
research cycle.

## Explanation contract for every strategy ID

Every S001–S200 record is incomplete unless the agent can render a
human-readable explanation from its entry and exit modules. The combination
tables are compositions of the explicit entry and exit equations above, not
opaque labels.

Example:

```text
S003 = E01 + X03

Idea: trade a close above the prior n-bar high and stay with the move using an
ATR chandelier trail.

Entry: C_t > HH_n, where HH_n = max(H_{t-i}, i=1..n).
Exit: after MFE >= arm*ATR_n, stop_t = max(stop_{t-1},
       HH_since_entry - trail_multiple*ATR_n).
Expected regime: persistent directional expansion.
Failure regime: range-bound whipsaw.
Data: completed OHLCV, ATR, prior highs, and causal BBO/trade data for any
      intrabar trigger.
Parameters: entry lookback/confirmation/buffer are independent from exit
            ATR period/activation/trail/hard-stop parameters.
Validation: next-candle fill, fees, slippage, funding, `1,800`-bar 35m scored window (43.75 days, after `256` warm-up bars = `2,056` total),
            exact candidate provenance, and paper/backtest parity. Canonical
            full-window campaign gates remain separate from staged telemetry.
```

The same structure must be produced for every S001–S200. Each explanation must
contain:

1. The market behaviour being tested and the reason it may apply to BTC 35m.
2. The exact entry predicate, direction, confirmation timing, and formula.
3. The exact exit predicate, trigger priority, and protective-stop behaviour.
4. Expected and failure regimes: trend, chop, compression, expansion,
   liquidity, or positioning.
5. The complete data contract and maximum permissible data age.
6. Separate entry, exit, filter, and risk parameter namespaces.
7. Execution assumptions: next-candle fill, costs, funding, leverage, quantity,
   and one-position limits.
8. Falsification criteria: cost sensitivity, instability, low sample size, or
   replay/paper mismatch.
9. Evidence status: source-backed prior, baseline, candidate, validated,
   promoted, rejected, or awaiting data.
10. The next agent action: observe, expand, retest, reject, or request data.

## JEPA metadata contract

JEPA should attach this metadata to every proposal and result:

```json
{
  "strategy_id": "S003",
  "entry_id": "E01",
  "exit_id": "X03",
  "entry_explanation": "Prior-channel breakout tests continuation after a new local high.",
  "exit_explanation": "ATR chandelier trail preserves trend participation while volatility expands.",
  "expected_regime": ["trend", "expansion"],
  "failure_regimes": ["chop", "compression"],
  "data_contract": ["ohlcv_1m", "completed_35m", "bbo_for_intrabar_exit"],
  "entry_params": {},
  "exit_params": {},
  "filter_params": {},
  "risk_params": {},
  "causal_start": 0,
  "warmup_start": 0,
  "score_start": 0,
  "score_end": 0,
  "trade_campaigns": 0,
  "net_pnl_after_costs": 0.0,
  "max_drawdown_pct": 0.0,
  "full_window_stability": null,
  "paper_backtest_parity": null,
  "evidence_status": "candidate",
  "agent_action": "retest"
}
```

JEPA salience explains why a module is relevant now—for example, rising
range/ATR and efficiency can increase breakout-feature salience. The equation
agent may now propose a rewritten entry or exit expression through the bounded
`EquationExpr` AST, but the expression must validate, compile into the replay
adapter, and pass the exact `1,800`-bar 35m causal replay (43.75 days, after `256` warm-up bars = `2,056` total) before it can be considered
for paper use. Parameter changes stay in their own namespace; every claim is
tied to the exact replay manifest.

## Agent workflow for the 200 explanations

```text
registry -> render entry explanation -> render exit explanation
         -> combine strategy explanation -> attach regime/data/math contract
         -> causal `1,800`-bar 35m replay (43.75 days, after `256` warm-up bars = `2,056` total) -> evaluate costs/campaigns/drawdown/parity
         -> update evidence status and next agent action
```

The agent must reject a result when an explanation field is missing, a formula
cannot be evaluated from available data, an entry parameter silently changes an
exit parameter, or performance cannot be reproduced from the replay manifest.
