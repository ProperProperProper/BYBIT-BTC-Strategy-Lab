# BTCUSDT Long Bot — Canonical Entry and Exit Rules

The ATR14 rules below describe the canonical production-compatible executor.
The separate staged JEPA research executor supports an ordered exit stack:
slot 0 is the JEPA/testing-selected exit and slot 1 is mandatory EMA fast
cross-down on EMA slow using candidate-owned optimized safety EMA periods:
fast `2..=7`, slow `8..=14`, with fast strictly less than slow. Both paths are
long-only; the staged stack does not authorize short or live trading.

## Entry: canonical breakout plus complementary single-entry research

The canonical long bot uses the causal breakout conditions below on a completed
35-minute candle. The staged JEPA tester must evaluate complementary non-cross
entry families as complementary scenario strategies: breakout, EMA-slope trend,
and volatility expansion. Each family is scored independently across the
research population. A promotable/executable candidate stacks `3..=6` distinct
`AlternativeEntry` families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`); scenario coverage is measured across the candidate population,
never by combining entry orders in one position. Live/paper execution is
strictly single-entry and single-position under the shared exposure cap.

The canonical breakout conditions are:

1. The close breaks above the prior Donchian high over the configured breakout lookback.
2. Current ATR is above its recent ATR regime average, confirming expansion.
3. Kaufman efficiency ratio is above the configured trend threshold.
4. The EMA direction is rising over the comparison window.
5. The close is above VWAP by the required displacement band.
6. Volume meets the required relative-volume threshold.

The order is filled on the next candle, so the signal cannot use future data or repaint.

Grid crossings, grid levels, SMA crosses, EMA-cross entries, pivots, and
after-the-fact signals do not authorize long entries. EMA slope is permitted as
a trend-family feature; an EMA cross-up is not an entry trigger.

## Exits: Four-Rule ATR Engine

The long bot uses one four-rule ATR14 exit blueprint. It has no pivot, reversal,
SMA, profit-lock, or dynamic exit-grid decision path.

1. A hard stop is set at 1.5 x causal ATR14 below entry.
2. The first target is 1.5 x ATR14 above entry and must clear the round-trip
   fee and slippage hurdle.
3. If the Bybit minimum-notional guard permits it, exactly 50% is exited at the
   first target. Otherwise the position is all-in/all-out.
4. After the partial fill, the remaining stop moves to entry plus round-trip
   fees plus a 0.05% buffer. A trailing stop then activates only for the
remaining quantity and follows the highest completed 35-minute close by 1.5
   x ATR14. An invalidation exit closes 100%.

Grids remain visual target geometry only; they cannot authorize or stage an
exit. End-of-data and restart reconciliation remain enabled.

All exits are evaluated causally and use the same execution model in backtest and paper trading.
## Alternative-grid exit stacks

Alternative grid research parameters serialize `exits` as an ordered, non-empty
array of `GridExitFamily` values. Slot 0 is the JEPA/testing-selected exit and
slot 1 is always the fixed EMA fast cross-down on EMA slow, using candidate-owned
optimized safety EMA periods: fast `2..=7` and slow `8..=14`, with fast
strictly less than slow. Older persisted candidates containing one exit object are
migrated to `[legacy_exit, fixed_ema_cross_down]`; if the legacy exit is already
the EMA cross-down, it is deduplicated so that fixed rule appears exactly once.

Campaign count, opportunity count, profit factor, trade count, and weak-evidence
status are adaptive evidence telemetry, not a fixed campaign-count gate. Sparse
safe candidates remain eligible for further evidence, while no-trade candidates
cannot promote. Net return must be strictly positive, drawdown must be finite and
below the shared `4.99%` cap, and structural, data-integrity,
candidate-provenance, replay-parity, and paper-compatibility checks must pass.
Over-cap or liquidating results are retained only for audit and are never
promotion candidates. Research emits parameter data; the fixed Rust executor is
the only code path that can create paper orders. Production remains long-only
and paper-only. Every promoted result records the exact source revision in
`build_hash`; builds without `GIT_COMMIT_HASH` are marked `unknown`, and the
release bundler injects the current Git HEAD before compiling.

The selected candidate stacks `3..=6` distinct `AlternativeEntry` families (`ALT_GRID_ENTRY_STACK_BOUNDS = (3, 6)`). Within a candle,
the replay schedules at most one action with deterministic precedence: ladder
stop protection, ATR trailing, ratchet stop, cross-down overrides, timed profit,
then ladder targets. A full exit wins over partial work on that candle, and a position
cannot be filled twice. Production remains long-only; exit stacks are
research/replay composition and do not enable short trading. No exit may open,
add to, or pyramid a position; every exit only reduces or closes the single
position.
