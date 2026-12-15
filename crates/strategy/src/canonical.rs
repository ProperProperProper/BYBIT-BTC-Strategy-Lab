//! Single deterministic replay contract for JEPA, staged backtests and paper.

use crate::alternative_grid::{
    AlternativeGridEvent, AlternativeGridOpenPosition, AlternativeGridParams,
    run_alternative_grid_event_stream_range,
};
use crate::model::BacktestResult;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tr_core::Bar;

pub const SOURCE_ONE_MINUTE_BARS: usize =
    (WARMUP_THIRTY_FIVE_MINUTE_BARS + CAMPAIGN_THIRTY_FIVE_MINUTE_BARS) * 35;
/// Extra source bars retained by live ingestion so the newest source bucket
/// may still be forming while the replay window contains 2,056 completed 35m
/// candles. Without this margin, an exact-length cache produces only 2,055
/// completed candles at most wall-clock positions.
// Two complete buckets are required here.  One bucket is not sufficient after
// the live path trims the REST result to this exact length: the retained range
// can straddle both the current forming bucket and the oldest partial bucket.
pub const SOURCE_ONE_MINUTE_BARS_WITH_COMPLETION_MARGIN: usize = SOURCE_ONE_MINUTE_BARS + 70;
pub const WARMUP_THIRTY_FIVE_MINUTE_BARS: usize = 256;
pub const CAMPAIGN_THIRTY_FIVE_MINUTE_BARS: usize = 1_800;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StrategySpec {
    AlternativeGrid(AlternativeGridParams),
}

impl StrategySpec {
    pub fn params(self) -> AlternativeGridParams {
        match self {
            Self::AlternativeGrid(p) => p,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRange {
    pub score_start: usize,
    pub score_end: usize,
    pub activation_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPositionState {
    pub entry_timestamp: i64,
    pub entry_price: f64,
    pub initial_quantity: f64,
    pub remaining_quantity: f64,
    pub entry_fee: f64,
}

impl From<&AlternativeGridOpenPosition> for OpenPositionState {
    fn from(p: &AlternativeGridOpenPosition) -> Self {
        Self {
            entry_timestamp: p.entry_timestamp,
            entry_price: p.entry_price,
            initial_quantity: p.initial_quantity,
            remaining_quantity: p.remaining_quantity,
            entry_fee: p.entry_fee,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalState {
    pub open_position: Option<OpenPositionState>,
    pub ending_equity: f64,
    pub realized_pnl: f64,
    pub total_fees: f64,
    pub event_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayResult {
    pub spec: StrategySpec,
    pub range: ReplayRange,
    pub result: BacktestResult,
    pub events: Vec<AlternativeGridEvent>,
    pub final_state: FinalState,
    pub event_hash: String,
    pub final_state_hash: String,
}

fn hash<T: Serialize + ?Sized>(value: &T) -> String {
    let digest = Sha256::digest(serde_json::to_vec(value).expect("canonical values serialize"));
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn replay(
    symbol: &str,
    candles: &[Bar],
    spec: StrategySpec,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    range: ReplayRange,
) -> Result<ReplayResult, String> {
    if !capital.is_finite() || capital <= 0.0 {
        return Err("canonical replay requires positive finite capital".into());
    }
    if !allocation.is_finite() || !(0.0..=1.0).contains(&allocation) {
        return Err("canonical replay requires allocation in [0, 1]".into());
    }
    if !slippage_bps.is_finite() || slippage_bps < 0.0 {
        return Err("canonical replay requires finite non-negative slippage".into());
    }
    if !commission.is_finite() || commission < 0.0 {
        return Err("canonical replay requires finite non-negative commission".into());
    }
    if candles.windows(2).any(|window| {
        window[1].ts <= window[0].ts
            || window[1].ts - window[0].ts != 35 * 60
            || !window.iter().all(|bar| {
                bar.open.is_finite()
                    && bar.high.is_finite()
                    && bar.low.is_finite()
                    && bar.close.is_finite()
                    && bar.volume.is_finite()
                    && bar.open > 0.0
                    && bar.high >= bar.open.max(bar.close).max(bar.low)
                    && bar.low <= bar.open.min(bar.close).min(bar.high)
                    && bar.volume >= 0.0
            })
    }) || candles.last().is_some_and(|bar| {
        !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || !bar.volume.is_finite()
            || bar.open <= 0.0
            || bar.high < bar.open.max(bar.close).max(bar.low)
            || bar.low > bar.open.min(bar.close).min(bar.high)
            || bar.volume < 0.0
    }) {
        return Err(
            "canonical replay requires valid chronological completed 35-minute candles".into(),
        );
    }
    if range.score_start < 1
        || range.score_start >= range.score_end
        || range.score_end > candles.len()
    {
        return Err("canonical replay received an invalid score range".into());
    }
    if candles.len() > SOURCE_ONE_MINUTE_BARS * 2 {
        return Err("canonical replay received unbounded history".into());
    }
    let score_start = range
        .activation_ts
        .map_or(range.score_start, |activation_ts| {
            range
                .score_start
                .max(candles.partition_point(|bar| bar.ts < activation_ts))
        });
    if score_start >= range.score_end {
        return Err("canonical replay activation is outside the scored range".into());
    }
    let raw = run_alternative_grid_event_stream_range(
        symbol,
        35,
        candles,
        spec.clone().params(),
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        range.score_end,
    )?;
    // Activation is applied to the replay range itself, not merely to the
    // returned event vector. This keeps result metrics, cash/equity, open
    // state, and hashes free of historical pre-activation fills.
    let events = raw.events;
    let total_fees = events.iter().map(|event| event.fee).sum::<f64>();
    let realized_pnl = raw.result.ending_equity - capital;
    let final_state = FinalState {
        open_position: raw.open_position.as_ref().map(Into::into),
        ending_equity: raw.result.ending_equity,
        realized_pnl,
        total_fees,
        event_count: events.len(),
    };
    Ok(ReplayResult {
        spec,
        // Persist the effective activation-adjusted range so provenance and
        // downstream parity consumers describe the candles actually replayed.
        range: ReplayRange {
            score_start,
            ..range
        },
        result: raw.result,
        event_hash: hash(&events),
        final_state_hash: hash(&final_state),
        events,
        final_state,
    })
}

pub fn event_hash(events: &[AlternativeGridEvent]) -> String {
    hash(events)
}
pub fn final_state_hash(state: &FinalState) -> String {
    hash(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bars() -> Vec<Bar> {
        (0..80)
            .map(|i| {
                let c = 100.0 + (i as f64 * 0.07).sin() * 2.0 + i as f64 * 0.03;
                Bar {
                    ts: i * 2100,
                    open: c,
                    high: c + 0.4,
                    low: c - 0.4,
                    close: c,
                    volume: 10.0,
                }
            })
            .collect()
    }
    #[test]
    fn hashes_are_deterministic_and_self_consistent() {
        let b = bars();
        let r = ReplayRange {
            score_start: 1,
            score_end: b.len(),
            activation_ts: None,
        };
        let a = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            r,
        )
        .unwrap();
        let z = replay("BTCUSDT", &b, a.spec, 1000.0, 0.95, 2.0, 0.0006, r).unwrap();
        assert_eq!(a.event_hash, z.event_hash);
        assert_eq!(a.final_state_hash, z.final_state_hash);
        assert_eq!(a.event_hash, event_hash(&a.events));
        assert_eq!(a.final_state_hash, final_state_hash(&a.final_state));
    }

    #[test]
    fn replay_rejects_non_thirty_five_minute_cadence() {
        let mut b = bars();
        b[1].ts = b[0].ts + 60;
        let err = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            ReplayRange {
                score_start: 1,
                score_end: b.len(),
                activation_ts: None,
            },
        )
        .expect_err("canonical replay must reject non-35m candles");
        assert!(err.contains("35-minute"));
    }
    #[test]
    fn activation_removes_historical_events() {
        let b = bars();
        let r = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            ReplayRange {
                score_start: 1,
                score_end: b.len(),
                activation_ts: Some(b[40].ts),
            },
        )
        .unwrap();
        assert!(r.events.iter().all(|e| e.timestamp >= b[40].ts));
        let baseline = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            ReplayRange {
                score_start: 40,
                score_end: b.len(),
                activation_ts: None,
            },
        )
        .unwrap();
        assert_eq!(r.event_hash, baseline.event_hash);
        assert_eq!(r.final_state_hash, baseline.final_state_hash);
    }

    #[test]
    fn replay_rejects_invalid_execution_inputs_and_candles() {
        let mut b = bars();
        assert!(
            replay(
                "BTCUSDT",
                &b,
                StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
                0.0,
                0.95,
                2.0,
                0.0006,
                ReplayRange {
                    score_start: 1,
                    score_end: b.len(),
                    activation_ts: None
                }
            )
            .is_err()
        );
        assert!(
            replay(
                "BTCUSDT",
                &b,
                StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
                1000.0,
                0.95,
                f64::NAN,
                0.0006,
                ReplayRange {
                    score_start: 1,
                    score_end: b.len(),
                    activation_ts: None
                }
            )
            .is_err()
        );
        b[3].close = f64::NAN;
        assert!(
            replay(
                "BTCUSDT",
                &b,
                StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
                1000.0,
                0.95,
                2.0,
                0.0006,
                ReplayRange {
                    score_start: 1,
                    score_end: b.len(),
                    activation_ts: None
                }
            )
            .is_err()
        );
    }

    #[test]
    fn paper_adapter_matches_canonical_event_and_final_state_hashes() {
        let b = bars();
        let params = AlternativeGridParams::default();
        let range = ReplayRange {
            score_start: 1,
            score_end: b.len(),
            activation_ts: None,
        };
        let research =
            crate::alternative_grid::run_alternative_grid_event_stream_range_incremental(
                "BTCUSDT",
                35,
                &b,
                params.clone(),
                1_000.0,
                0.95,
                2.0,
                0.0006,
                range.score_start,
                range.score_end,
            )
            .unwrap();
        let mut paper = crate::alternative_paper::AlternativePaperAdapter::new(
            params, 1_000.0, 0.95, 2.0, 0.0006,
        )
        .unwrap();
        let (paper_events, paper_position) =
            paper.on_completed_event_stream("BTCUSDT", &b).unwrap();
        assert_eq!(event_hash(&research.events), event_hash(&paper_events));
        let paper_state = FinalState {
            open_position: paper_position.as_ref().map(Into::into),
            ending_equity: research.result.ending_equity,
            realized_pnl: research.result.ending_equity - 1_000.0,
            total_fees: research.events.iter().map(|event| event.fee).sum(),
            event_count: paper_events.len(),
        };
        let research_state = FinalState {
            open_position: research.open_position.as_ref().map(Into::into),
            ending_equity: research.result.ending_equity,
            realized_pnl: research.result.ending_equity - 1_000.0,
            total_fees: research.events.iter().map(|event| event.fee).sum(),
            event_count: research.events.len(),
        };
        assert_eq!(
            final_state_hash(&research_state),
            final_state_hash(&paper_state)
        );
    }
}
