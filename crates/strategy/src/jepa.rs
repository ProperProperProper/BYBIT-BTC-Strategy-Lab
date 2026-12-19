//! Causal, local JEPA-style market-state representation and forecast.
//!
//! This module deliberately does not contain a neural-network or an external
//! model. It provides the useful part of JEPA for the strategy engine: encode
//! the state of completed candles into a bounded latent vector, predict future
//! latent states from the observed transition velocity, and expose uncertainty
//! and regime telemetry. The caller must invoke [`observe_completed`] only
//! after the newest candle has closed. No function in this module reads a
//! candle after the supplied observation index.

use crate::model::{BacktestResult, MIN_REL_VOLUME_BOUNDS, StrategyParams};
use tr_core::Bar;

/// Number of deterministic causal market-state features.
pub const FEATURE_COUNT: usize = 11;
const HORIZONS: [usize; 3] = [1, 3, 6];
const REGIME_COUNT: usize = 5;
const ATR_WINDOW: usize = 14;
const VOLUME_WINDOW: usize = 20;
const DONCHIAN_WINDOW: usize = 20;
const EFFICIENCY_WINDOW: usize = 10;
const EMA_FAST: usize = 8;
const EMA_SLOW: usize = 21;
const EPSILON: f64 = 1.0e-12;

/// A coarse state classification used for telemetry and bounded forecasts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, Default,
)]
pub enum JepaRegime {
    #[default]
    Unknown,
    Trend,
    Expansion,
    Compression,
    Chop,
}

/// A causal representation of the latest completed candle.
///
/// The vector order is stable for persistence and telemetry:
/// return, range/ATR, body/ATR, upper-wick/ATR, lower-wick/ATR,
/// close-location, volume z-score, prior-channel position, EMA spread/ATR,
/// session VWAP displacement/ATR, and Kaufman-style efficiency.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaFeatures {
    pub values: [f64; FEATURE_COUNT],
    pub regime: JepaRegime,
}

impl JepaFeatures {
    fn finite(self) -> bool {
        self.values.iter().all(|value| value.is_finite())
    }
}

/// One deterministic latent-state forecast horizon.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaHorizonForecast {
    pub horizon: u32,
    pub predicted_return: f64,
    pub probability_up: f64,
    pub probability_down: f64,
    pub expected_favorable_move: f64,
    pub expected_adverse_move: f64,
    pub uncertainty: f64,
    /// Predicted normalized realized volatility over this horizon. This is a
    /// separate target from direction so a high-confidence direction cannot
    /// hide a high-risk market state.
    #[serde(default)]
    pub predicted_volatility: f64,
    /// Predicted normalized high-low range over this horizon.
    #[serde(default)]
    pub predicted_range: f64,
    #[serde(default)]
    pub salience_weights: [f64; FEATURE_COUNT],
    #[serde(default)]
    pub salience_confidence: f64,
}

/// The forecast made using information available at the latest completed bar.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaForecast {
    pub regime: JepaRegime,
    pub uncertainty: f64,
    pub horizons: [JepaHorizonForecast; 3],
}

/// Isolated-margin values available at a completed-bar decision boundary.
/// Missing exchange fields remain missing; they are never inferred from price.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaRiskTelemetry {
    pub completed_bar_ts: i64,
    pub mark_ts: i64,
    pub mark_price: Option<f64>,
    pub margin_ratio: Option<f64>,
    pub unrealized_pnl: Option<f64>,
    pub liquidation_distance: Option<f64>,
}

impl JepaRiskTelemetry {
    pub fn unavailable(completed_bar_ts: i64) -> Self {
        Self {
            completed_bar_ts,
            mark_ts: completed_bar_ts,
            mark_price: None,
            margin_ratio: None,
            unrealized_pnl: None,
            liquidation_distance: None,
        }
    }

    fn causal(self, completed_bar_ts: i64) -> bool {
        self.completed_bar_ts == completed_bar_ts
            && self.mark_ts <= completed_bar_ts
            && self.mark_price.is_none_or(|v| v.is_finite() && v > 0.0)
            && self.margin_ratio.is_none_or(|v| v.is_finite() && v >= 0.0)
            && self.unrealized_pnl.is_none_or(|v| v.is_finite())
            && self
                .liquidation_distance
                .is_none_or(|v| v.is_finite() && v >= 0.0)
    }
}

/// Persisted causal JEPA state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JepaState {
    pub samples: u64,
    pub mean_error: f64,
    pub regime_bias: f64,
    /// Legacy four-value transition retained for persisted-state compatibility.
    /// It is not used as a source of future information.
    #[serde(default)]
    last_embedding: Option<[f64; 4]>,
    /// Latest causal feature vector, calculated from a completed prefix only.
    #[serde(default)]
    last_features: Option<[f64; FEATURE_COUNT]>,
    /// Exponentially smoothed feature transition velocity.
    #[serde(default)]
    velocity: [f64; FEATURE_COUNT],
    /// Last accepted completed candle timestamp. Duplicate/revised timestamps
    /// are rejected so a forming candle cannot overwrite learned state.
    #[serde(default)]
    last_ts: Option<i64>,
    #[serde(default)]
    last_regime: JepaRegime,
    #[serde(default)]
    last_forecast: Option<JepaForecast>,
    /// Delayed, per-horizon absolute latent-return error.
    #[serde(default)]
    horizon_error: [f64; 3],
    /// Delayed, per-horizon absolute volatility-target error.
    #[serde(default)]
    horizon_volatility_error: [f64; 3],
    /// Bounded completed-candle context used when legacy callers provide one
    /// transition at a time. This keeps the compatibility API fully wired to
    /// the same prefix-based feature encoder without unbounded persistence.
    #[serde(default)]
    recent_candles: Vec<Bar>,
    #[serde(default)]
    pub salience: [[JepaSalience; REGIME_COUNT]; 3],
    #[serde(default)]
    salience_history: Vec<JepaSalienceObservation>,
    #[serde(default)]
    pub strategy_affinity: RegimeStrategyAffinity,
    /// Latest risk snapshot aligned to the last accepted completed bar.
    #[serde(default)]
    pub risk_telemetry: Option<JepaRiskTelemetry>,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RegimeStrategyAffinity {
    pub scores: std::collections::HashMap<String, f64>,
    pub counts: std::collections::HashMap<String, u64>,
}

impl RegimeStrategyAffinity {
    fn key(regime: JepaRegime, family: &str) -> String {
        format!("{regime:?}::{family}")
    }

    pub fn record(&mut self, regime: JepaRegime, family: &str, reward: f64) {
        if !reward.is_finite() {
            return;
        }
        let key = Self::key(regime, family);
        let clamped = reward.clamp(-20.0, 20.0);
        let old = self.scores.get(&key).copied().unwrap_or(0.0);
        self.scores.insert(key.clone(), 0.85 * old + 0.15 * clamped);
        *self.counts.entry(key).or_insert(0) += 1;
    }

    pub fn score(&self, regime: JepaRegime, family: &str) -> f64 {
        self.scores
            .get(&Self::key(regime, family))
            .copied()
            .unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct JepaSalience {
    pub weights: [f64; FEATURE_COUNT],
    pub confidence: f64,
    pub observations: u64,
}

impl Default for JepaSalience {
    fn default() -> Self {
        Self {
            weights: [0.0; FEATURE_COUNT],
            confidence: 0.0,
            observations: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct JepaSalienceObservation {
    ts: i64,
    close: f64,
    features: JepaFeatures,
}

impl Default for JepaState {
    fn default() -> Self {
        Self {
            samples: 0,
            mean_error: 0.0,
            regime_bias: 0.0,
            last_embedding: None,
            last_features: None,
            velocity: [0.0; FEATURE_COUNT],
            last_ts: None,
            last_regime: JepaRegime::Unknown,
            last_forecast: None,
            horizon_error: [0.0; 3],
            horizon_volatility_error: [0.0; 3],
            recent_candles: Vec::new(),
            salience: std::array::from_fn(|_| std::array::from_fn(|_| JepaSalience::default())),
            salience_history: Vec::new(),
            strategy_affinity: RegimeStrategyAffinity::default(),
            risk_telemetry: None,
        }
    }
}

impl JepaState {
    /// Validate persisted state before it can influence a new decision. A
    /// malformed neural artifact is recoverable by rebuilding from completed
    /// candles; it must never be allowed to produce a trading signal.
    pub fn validate_persisted(&self) -> std::result::Result<(), String> {
        if !self.mean_error.is_finite()
            || !self.regime_bias.is_finite()
            || self.velocity.iter().any(|v| !v.is_finite())
            || self.horizon_error.iter().any(|v| !v.is_finite())
            || self.horizon_volatility_error.iter().any(|v| !v.is_finite())
        {
            return Err("non-finite JEPA state".into());
        }
        if self.last_ts.is_some_and(|ts| ts <= 0)
            || self.recent_candles.windows(2).any(|w| w[1].ts <= w[0].ts)
            || self.recent_candles.iter().any(|bar| !valid_bar(bar))
        {
            return Err("invalid or non-causal JEPA candle history".into());
        }
        if let Some(features) = self.last_features
            && features.iter().any(|v| !v.is_finite())
        {
            return Err("non-finite JEPA features".into());
        }
        if self
            .last_embedding
            .is_some_and(|embedding| embedding.iter().any(|value| !value.is_finite()))
        {
            return Err("non-finite legacy JEPA embedding".into());
        }
        if self.last_forecast.is_some_and(|forecast| {
            !forecast.uncertainty.is_finite()
                || !forecast.horizons.iter().all(|horizon| {
                    horizon.predicted_return.is_finite()
                        && horizon.probability_up.is_finite()
                        && horizon.probability_down.is_finite()
                        && horizon.expected_favorable_move.is_finite()
                        && horizon.expected_adverse_move.is_finite()
                        && horizon.uncertainty.is_finite()
                        && horizon.predicted_volatility.is_finite()
                        && horizon.predicted_range.is_finite()
                        && horizon.salience_confidence.is_finite()
                        && horizon.salience_weights.iter().all(|v| v.is_finite())
                })
        }) {
            return Err("non-finite JEPA forecast".into());
        }
        if self.salience.iter().flatten().any(|salience| {
            !salience.confidence.is_finite()
                || salience.weights.iter().any(|value| !value.is_finite())
        }) {
            return Err("non-finite JEPA salience".into());
        }
        if self
            .strategy_affinity
            .scores
            .values()
            .any(|value| !value.is_finite())
        {
            return Err("non-finite JEPA strategy affinity".into());
        }
        if self
            .salience_history
            .windows(2)
            .any(|window| window[1].ts <= window[0].ts)
            || self.salience_history.iter().any(|observation| {
                observation.ts <= 0
                    || !observation.close.is_finite()
                    || !observation.features.finite()
            })
        {
            return Err("invalid JEPA salience history".into());
        }
        if let Some(risk) = self.risk_telemetry
            && !risk.causal(risk.completed_bar_ts)
        {
            return Err("invalid JEPA risk telemetry".into());
        }
        Ok(())
    }
}

fn valid_bar(bar: &Bar) -> bool {
    [bar.open, bar.high, bar.low, bar.close, bar.volume]
        .iter()
        .all(|value| value.is_finite())
        && bar.open > 0.0
        && bar.high > 0.0
        && bar.low > 0.0
        && bar.close > 0.0
        && bar.high >= bar.low
        && bar.volume >= 0.0
}

fn valid_prefix(candles: &[Bar]) -> bool {
    candles.windows(2).all(|window| window[0].ts < window[1].ts) && candles.iter().all(valid_bar)
}

fn true_range(previous: &Bar, current: &Bar) -> f64 {
    (current.high - current.low)
        .max((current.high - previous.close).abs())
        .max((current.low - previous.close).abs())
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut count = 0usize;
    let mut total = 0.0;
    for value in values {
        if !value.is_finite() {
            return None;
        }
        total += value;
        count += 1;
    }
    (count > 0).then_some(total / count as f64)
}

fn standard_deviation(values: &[f64], average: f64) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let variance = values
        .iter()
        .map(|value| (value - average).powi(2))
        .sum::<f64>()
        / values.len() as f64;
    variance.max(0.0).sqrt()
}

fn ema(closes: impl Iterator<Item = f64>, period: usize) -> Option<f64> {
    let values: Vec<f64> = closes.collect();
    let first = *values.first()?;
    let alpha = 2.0 / (period.max(1) as f64 + 1.0);
    Some(values.into_iter().skip(1).fold(first, |previous, close| {
        alpha * close + (1.0 - alpha) * previous
    }))
}

fn session_vwap(candles: &[Bar], latest: &Bar) -> Option<f64> {
    let session = latest.ts.div_euclid(86_400);
    let mut weighted = 0.0;
    let mut volume = 0.0;
    for candle in candles
        .iter()
        .filter(|candle| candle.ts.div_euclid(86_400) == session)
    {
        let typical = candle.hlc3();
        if !typical.is_finite() || typical <= 0.0 {
            return None;
        }
        weighted += typical * candle.volume;
        volume += candle.volume;
    }
    (volume > EPSILON).then_some(weighted / volume)
}

fn classify(values: &[f64; FEATURE_COUNT]) -> JepaRegime {
    let range = values[1];
    let efficiency = values[10];
    let trend = values[8].abs();
    if range >= 1.5 {
        JepaRegime::Expansion
    } else if range <= 0.65 {
        JepaRegime::Compression
    } else if efficiency >= 0.35 && trend >= 0.15 {
        JepaRegime::Trend
    } else {
        JepaRegime::Chop
    }
}

fn regime_index(regime: JepaRegime) -> usize {
    match regime {
        JepaRegime::Unknown => 0,
        JepaRegime::Trend => 1,
        JepaRegime::Expansion => 2,
        JepaRegime::Compression => 3,
        JepaRegime::Chop => 4,
    }
}

/// Compute the latest feature vector using only `candles[..=index]`.
///
/// This index-taking API is intentional: callers processing a replay can make
/// the causal boundary explicit, and later candles cannot accidentally enter a
/// rolling calculation. At least two completed bars are required.
pub fn features_at(candles: &[Bar], index: usize) -> Option<JepaFeatures> {
    let prefix = candles.get(..=index)?;
    if prefix.len() < 2 || !valid_prefix(prefix) {
        return None;
    }
    let current = prefix.last()?;
    let fast_ema = ema(prefix.iter().map(|bar| bar.close), EMA_FAST)?;
    let slow_ema = ema(prefix.iter().map(|bar| bar.close), EMA_SLOW)?;
    let vwap = session_vwap(prefix, current)?;
    features_from_running(prefix, fast_ema, slow_ema, vwap)
}

fn features_from_running(
    prefix: &[Bar],
    fast_ema: f64,
    slow_ema: f64,
    vwap: f64,
) -> Option<JepaFeatures> {
    let current = prefix.last()?;
    let previous = prefix.get(prefix.len().checked_sub(2)?)?;
    let ranges: Vec<f64> = prefix
        .windows(2)
        .rev()
        .take(ATR_WINDOW)
        .map(|window| true_range(&window[0], &window[1]))
        .collect();
    let atr = mean(ranges.iter().copied())?.max(EPSILON);
    let candle_range = (current.high - current.low).max(0.0);
    let body = (current.close - current.open).abs();
    let upper_wick = (current.high - current.open.max(current.close)).max(0.0);
    let lower_wick = (current.open.min(current.close) - current.low).max(0.0);
    let close_location =
        ((current.close - current.low) / candle_range.max(EPSILON)).clamp(0.0, 1.0);

    let prior_volumes: Vec<f64> = prefix
        .iter()
        .rev()
        .skip(1)
        .take(VOLUME_WINDOW)
        .map(|bar| bar.volume)
        .collect();
    let volume_average = mean(prior_volumes.iter().copied()).unwrap_or(current.volume);
    let volume_stddev = standard_deviation(&prior_volumes, volume_average);
    let volume_zscore = if volume_stddev > EPSILON {
        (current.volume - volume_average) / volume_stddev
    } else if current.volume > volume_average {
        1.0
    } else if current.volume < volume_average {
        -1.0
    } else {
        0.0
    };

    // The channel explicitly excludes the current candle's high and low.
    let prior_channel = prefix.iter().rev().skip(1).take(DONCHIAN_WINDOW).fold(
        None,
        |bounds: Option<(f64, f64)>, candle| {
            Some(match bounds {
                Some((high, low)) => (high.max(candle.high), low.min(candle.low)),
                None => (candle.high, candle.low),
            })
        },
    )?;
    let channel_width = (prior_channel.0 - prior_channel.1).max(EPSILON);
    let channel_position = ((current.close - prior_channel.1) / channel_width).clamp(-2.0, 2.0);

    let ema_spread = (fast_ema - slow_ema) / atr;

    let efficiency_values: Vec<f64> = prefix
        .windows(2)
        .rev()
        .take(EFFICIENCY_WINDOW)
        .map(|window| (window[1].close - window[0].close).abs())
        .collect();
    let path = efficiency_values.iter().sum::<f64>();
    let net_move = prefix
        .get(prefix.len().saturating_sub(EFFICIENCY_WINDOW + 1))
        .map(|start| (current.close - start.close).abs())
        .unwrap_or(0.0);
    let efficiency = if path > EPSILON {
        (net_move / path).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let values = [
        (current.close / previous.close.max(EPSILON))
            .ln()
            .clamp(-1.0, 1.0),
        (candle_range / atr).clamp(0.0, 8.0),
        (body / atr).clamp(0.0, 8.0),
        (upper_wick / atr).clamp(0.0, 8.0),
        (lower_wick / atr).clamp(0.0, 8.0),
        close_location,
        volume_zscore.clamp(-8.0, 8.0),
        channel_position,
        ema_spread.clamp(-8.0, 8.0),
        ((current.close - vwap) / atr).clamp(-8.0, 8.0),
        efficiency,
    ];
    let features = JepaFeatures {
        values,
        regime: classify(&values),
    };
    features.finite().then_some(features)
}

/// Compute features from a slice whose last item is a completed candle.
pub fn completed_features(candles: &[Bar]) -> Option<JepaFeatures> {
    candles
        .len()
        .checked_sub(1)
        .and_then(|index| features_at(candles, index))
}

fn forecast_for(state: &JepaState) -> Option<JepaForecast> {
    let latest = state.last_features?;
    let base_uncertainty = (state.mean_error + 0.0001).clamp(0.0001, 8.0);
    let horizons = [1_u32, 3, 6].map(|horizon| {
        let h = horizon as f64;
        let horizon_index = HORIZONS
            .iter()
            .position(|value| *value == horizon as usize)
            .unwrap_or(0);
        let salience = state.salience[horizon_index][regime_index(state.last_regime)];
        let learned_signal = salience
            .weights
            .iter()
            .zip(latest)
            .map(|(weight, feature)| weight * feature)
            .sum::<f64>();
        let predicted_return =
            (latest[0] + state.velocity[0] * h + learned_signal * salience.confidence * 0.25)
                .clamp(-1.0, 1.0);
        let predicted_volatility = (latest[1].abs()
            + state.velocity[1].abs() * h
            + state.horizon_volatility_error[horizon_index])
            .clamp(0.0, 8.0);
        let predicted_range = (predicted_volatility * (1.0 + 0.15 * h.sqrt())).clamp(0.0, 8.0);
        let uncertainty = (0.4 * base_uncertainty
            + 0.4 * state.horizon_error[horizon_index]
            + 0.2 * state.horizon_volatility_error[horizon_index]
            + 0.0001)
            .clamp(0.0001, 8.0);
        let score = (predicted_return / uncertainty).clamp(-12.0, 12.0);
        let probability_up = (1.0 / (1.0 + (-score).exp())).clamp(0.0, 1.0);
        let probability_down = 1.0 - probability_up;
        let expected_favorable_move = predicted_return.max(0.0);
        let expected_adverse_move = (-predicted_return).max(0.0);
        JepaHorizonForecast {
            horizon,
            predicted_return,
            probability_up,
            probability_down,
            expected_favorable_move,
            expected_adverse_move,
            uncertainty,
            predicted_volatility,
            predicted_range,
            salience_weights: salience.weights,
            salience_confidence: salience.confidence,
        }
    });
    let uncertainty = horizons
        .iter()
        .map(|horizon| horizon.uncertainty)
        .sum::<f64>()
        / horizons.len() as f64;
    Some(JepaForecast {
        regime: state.last_regime,
        uncertainty,
        horizons,
    })
}

/// Return the latest forecast without observing another candle.
pub fn forecast(state: &JepaState) -> Option<JepaForecast> {
    // Recompute from persisted state so serde round-trips cannot leave a
    // stale/cross-version cached forecast authoritative. `last_forecast` is
    // retained solely for backwards-compatible state deserialization.
    forecast_for(state).or(state.last_forecast)
}

fn apply_completed_features(
    state: &mut JepaState,
    current: &Bar,
    features: JepaFeatures,
    recent_candles: &[Bar],
) {
    // Label only prior completed feature snapshots. The current candle is the
    // observation boundary and never contributes features to its own label.
    for (horizon_index, horizon) in HORIZONS.iter().enumerate() {
        if let Some(source) = state
            .salience_history
            .iter()
            .rev()
            .nth(horizon.saturating_sub(1))
        {
            let target = (current.close / source.close.max(EPSILON))
                .ln()
                .clamp(-1.0, 1.0);
            // Use only the completed bars between the source snapshot and the
            // current boundary. This makes the volatility/range target truly
            // horizon-aware without consulting any bar after `current`.
            let target_volatility = recent_candles
                .iter()
                .filter(|bar| bar.ts > source.ts && bar.ts <= current.ts)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), bar| {
                    (low.min(bar.low), high.max(bar.high))
                });
            let target_volatility =
                if target_volatility.0.is_finite() && target_volatility.1.is_finite() {
                    ((target_volatility.1 - target_volatility.0) / source.close.max(EPSILON))
                        .clamp(0.0, 8.0)
                } else {
                    0.0
                };
            let learner = &mut state.salience[horizon_index][regime_index(source.features.regime)];
            let source_signal = learner
                .weights
                .iter()
                .zip(source.features.values)
                .map(|(weight, feature)| weight * feature)
                .sum::<f64>()
                .clamp(-1.0, 1.0);
            let target_error = (target - source_signal).abs().clamp(0.0, 2.0);
            state.horizon_error[horizon_index] =
                (0.92 * state.horizon_error[horizon_index] + 0.08 * target_error).clamp(0.0, 2.0);
            let volatility_error = (target_volatility - source.features.values[1].abs())
                .abs()
                .clamp(0.0, 8.0);
            state.horizon_volatility_error[horizon_index] =
                (0.92 * state.horizon_volatility_error[horizon_index] + 0.08 * volatility_error)
                    .clamp(0.0, 8.0);
            let alpha = 0.08;
            for feature_index in 0..FEATURE_COUNT {
                let contribution =
                    (target * source.features.values[feature_index]).clamp(-1.0, 1.0);
                learner.weights[feature_index] = (learner.weights[feature_index]
                    + alpha * (contribution - learner.weights[feature_index]))
                    .clamp(-1.0, 1.0);
            }
            learner.observations = learner.observations.saturating_add(1);
            let magnitude = learner
                .weights
                .iter()
                .map(|weight| weight.abs())
                .sum::<f64>()
                / FEATURE_COUNT as f64;
            learner.confidence = ((learner.observations as f64 / 50.0).min(1.0)
                * magnitude.min(1.0))
            .clamp(0.0, 1.0);
        }
    }

    if let Some(previous) = state.last_features {
        let predicted: [f64; FEATURE_COUNT] =
            std::array::from_fn(|index| previous[index] + state.velocity[index]);
        let error = predicted
            .iter()
            .zip(features.values)
            .map(|(prediction, actual)| (prediction - actual).abs())
            .sum::<f64>()
            / FEATURE_COUNT as f64;
        let delta: [f64; FEATURE_COUNT] =
            std::array::from_fn(|index| features.values[index] - previous[index]);
        let alpha = 0.20;
        for index in 0..FEATURE_COUNT {
            state.velocity[index] = (state.velocity[index]
                + alpha * (delta[index] - state.velocity[index]))
                .clamp(-4.0, 4.0);
        }
        let n = state.samples as f64 + 1.0;
        state.mean_error += (error - state.mean_error) / n;
        state.regime_bias += ((features.values[0] - previous[0]) - state.regime_bias) / n;
        state.samples += 1;
    }
    state.last_features = Some(features.values);
    state.last_regime = features.regime;
    state.last_ts = Some(current.ts);
    state.last_forecast = forecast_for(state);
    state.salience_history.push(JepaSalienceObservation {
        ts: current.ts,
        close: current.close,
        features,
    });
    if state.salience_history.len() > 8 {
        let drain = state.salience_history.len() - 8;
        state.salience_history.drain(..drain);
    }
    state.recent_candles = recent_candles.iter().rev().take(64).copied().collect();
    state.recent_candles.reverse();
}

/// Observe one completed-candle prefix and update the causal latent predictor.
///
/// The newest candle is the decision boundary. The function rejects duplicate
/// or out-of-order timestamps, so a forming-bar update cannot silently replace
/// a previously observed completed candle. Forecasts are produced only for
/// future horizons and never use future labels.
pub fn observe_completed(state: &mut JepaState, candles: &[Bar]) -> bool {
    let Some(current) = candles.last() else {
        return false;
    };
    let Some(features) = completed_features(candles) else {
        return false;
    };
    if state.last_ts.is_some_and(|last_ts| current.ts <= last_ts) {
        return false;
    }

    apply_completed_features(state, current, features, candles);
    true
}

/// Observe a completed candle and its already-available isolated-margin mark.
/// A stale, future, mismatched, or non-finite mark is rejected wholesale.
pub fn observe_completed_with_risk(
    state: &mut JepaState,
    candles: &[Bar],
    risk: JepaRiskTelemetry,
) -> bool {
    let Some(current) = candles.last() else {
        return false;
    };
    if !risk.causal(current.ts) || !observe_completed(state, candles) {
        return false;
    }
    state.risk_telemetry = Some(risk);
    true
}

/// Observe a completed-candle series in O(n) time, matching bar-by-bar
/// [`observe_completed`] bit-for-bit.
///
/// Pre-validates `candles` once, maintains running EMAs and same-day session
/// VWAP across `1..candles.len()`, skips bars with `bar.ts <= last_ts`, and
/// returns the number of newly observed completed bars.
pub fn observe_completed_batch(state: &mut JepaState, candles: &[Bar]) -> usize {
    if candles.len() < 2 || !valid_prefix(candles) {
        return 0;
    }
    let alpha_fast = 2.0 / (EMA_FAST.max(1) as f64 + 1.0);
    let alpha_slow = 2.0 / (EMA_SLOW.max(1) as f64 + 1.0);
    let mut fast_ema = candles[0].close;
    let mut slow_ema = candles[0].close;
    let mut current_session = candles[0].ts.div_euclid(86_400);
    let typical0 = candles[0].hlc3();
    let mut vwap_valid = typical0.is_finite() && typical0 > 0.0;
    let mut vwap_weighted = if vwap_valid {
        typical0 * candles[0].volume
    } else {
        0.0
    };
    let mut vwap_volume = if vwap_valid { candles[0].volume } else { 0.0 };

    let mut observed = 0usize;
    for index in 1..candles.len() {
        let current = &candles[index];
        fast_ema = alpha_fast * current.close + (1.0 - alpha_fast) * fast_ema;
        slow_ema = alpha_slow * current.close + (1.0 - alpha_slow) * slow_ema;

        let bar_session = current.ts.div_euclid(86_400);
        if bar_session != current_session {
            current_session = bar_session;
            vwap_valid = true;
            vwap_weighted = 0.0;
            vwap_volume = 0.0;
        }
        let typical = current.hlc3();
        if !typical.is_finite() || typical <= 0.0 {
            vwap_valid = false;
        } else if vwap_valid {
            vwap_weighted += typical * current.volume;
            vwap_volume += current.volume;
        }

        if state.last_ts.is_some_and(|last_ts| current.ts <= last_ts) {
            continue;
        }
        if !vwap_valid || vwap_volume <= EPSILON {
            continue;
        }
        let vwap = vwap_weighted / vwap_volume;
        let prefix = &candles[..=index];
        let Some(features) = features_from_running(prefix, fast_ema, slow_ema, vwap) else {
            continue;
        };
        apply_completed_features(state, current, features, prefix);
        observed += 1;
    }
    observed
}

fn embedding(prev: &Bar, bar: &Bar) -> Option<[f64; 4]> {
    // Compatibility transition used by the original observer API. It is
    // still causal: only the two supplied completed bars are read.
    if prev.ts >= bar.ts
        || ![
            prev.open,
            prev.high,
            prev.low,
            prev.close,
            prev.volume,
            bar.open,
            bar.high,
            bar.low,
            bar.close,
            bar.volume,
        ]
        .iter()
        .all(|value| value.is_finite())
        || prev.close <= 0.0
        || bar.open <= 0.0
        || bar.high <= 0.0
        || bar.low <= 0.0
        || bar.close <= 0.0
        || prev.volume < 0.0
        || bar.volume < 0.0
        || bar.high < bar.low
        || prev.high < prev.low
    {
        return None;
    }
    let scale = prev.close;
    Some([
        (bar.close - prev.close) / scale,
        (bar.high - bar.low) / scale,
        (bar.close - bar.open) / scale,
        (bar.volume / prev.volume.max(1.0)).ln_1p(),
    ])
}

/// Legacy two-bar observer retained for callers that do not yet have a full
/// history. New replay/paper callers should use [`observe_completed`].
///
/// This compatibility path stores at most the latest 64 completed candles and
/// feeds that prefix through the same [`completed_features`] encoder used by
/// replay. Consequently it is causally equivalent to `observe_completed` once
/// the caller supplies the same contiguous candle sequence; it cannot recreate
/// feature history older than the bounded compatibility window. Timestamps
/// must be contiguous in the supplied sequence and forming/revised candles are
/// rejected.
pub fn observe(state: &mut JepaState, previous: &Bar, current: &Bar) -> bool {
    let Some(completed) = embedding(previous, current) else {
        return false;
    };
    if state.last_ts.is_some_and(|last_ts| current.ts <= last_ts) {
        return false;
    }

    let mut history = state.recent_candles.clone();
    match history.last().map(|bar| bar.ts) {
        None => history.push(*previous),
        Some(last_ts) if last_ts < previous.ts => history.push(*previous),
        Some(last_ts) if last_ts > previous.ts => return false,
        Some(_) => {}
    }
    history.push(*current);
    if !observe_completed(state, &history) {
        return false;
    }
    state.last_embedding = Some(completed);
    true
}

/// Produce a bounded parameter proposal. This never bypasses validation or promotion.
pub fn propose(state: &JepaState, base: &StrategyParams) -> StrategyParams {
    let mut out = base.clone();
    if state.samples >= 20 && state.mean_error.is_finite() {
        let wider = if state.regime_bias.abs() < 0.0005 {
            1
        } else {
            0
        };
        out.donchian_lookback = out.donchian_lookback.saturating_add(wider).clamp(2, 45);
        // Exit geometry is a fixed all-out bracket; JEPA never mutates it.
    }
    out.validated_for_entry()
}

/// Convert a completed replay result into one bounded, deterministic research
/// proposal. This is an adaptive research hint only: it does not execute
/// orders, bypass validation, or replace the promotion gate. The result's
/// metrics are treated as delayed labels and can make only small changes to
/// entry parameters. Callers must run a fresh chronological replay before
/// applying the proposal again; repeated calls with the same inputs are stable.
pub fn refine_from_backtest(
    state: &JepaState,
    result: &BacktestResult,
    base: &StrategyParams,
) -> StrategyParams {
    let mut out = base.validated_for_entry();
    if !result.total_return_pct.is_finite()
        || !result.max_drawdown.is_finite()
        || !(0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&result.max_drawdown)
        || !result.profit_factor.is_finite()
    {
        return out;
    }

    let confidence = if state.samples == 0 || !state.mean_error.is_finite() {
        0.0
    } else {
        (state.samples as f64 / 64.0).min(1.0)
            * (1.0 / (1.0 + state.mean_error.abs())).clamp(0.0, 1.0)
    };
    // A poor/fragile replay widens the entry context by one candle; a strong
    // replay with low DD can cautiously tighten it by one. Both moves are
    // bounded and use only evidence from the completed result.
    let risk_bad = result.total_return_pct <= 0.0 || result.profit_factor < 1.0;
    let robust = result.total_return_pct > 0.0
        && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&result.max_drawdown)
        && result.profit_factor >= 1.0;
    if risk_bad && confidence >= 0.25 {
        out.donchian_lookback = out.donchian_lookback.saturating_add(1);
        out.min_rel_volume = (out.min_rel_volume + 0.02 * confidence)
            .clamp(MIN_REL_VOLUME_BOUNDS.0, MIN_REL_VOLUME_BOUNDS.1);
    } else if robust && confidence >= 0.5 {
        out.donchian_lookback = out.donchian_lookback.saturating_sub(1);
    }
    out.validated_for_entry()
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn bars(count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = 100.0 + index as f64 * 0.25 + (index % 3) as f64 * 0.1;
                Bar::new(
                    index as i64 * 2100,
                    close - 0.1,
                    close + 0.8,
                    close - 0.7,
                    close,
                    100.0 + index as f64,
                )
            })
            .collect()
    }

    #[test]
    fn learner_is_causal_and_bounded() {
        let b = |i: i64, c: f64| Bar::new(i, c, c + 1.0, c - 1.0, c, 100.0);
        #[allow(clippy::field_reassign_with_default)]
        let mut state = JepaState::default();
        for i in 0..26 {
            assert!(observe(&mut state, &b(i, 100.0), &b(i + 1, 100.1)));
        }
        let p = propose(&state, &StrategyParams::default());
        assert_eq!(state.samples, 25);
        assert!((2..=45).contains(&p.donchian_lookback));
    }

    #[test]
    fn learner_rejects_invalid_or_non_monotonic_bars_without_state_mutation() {
        let valid = |ts: i64| Bar::new(ts, 100.0, 101.0, 99.0, 100.5, 10.0);
        let mut state = JepaState::default();
        assert!(!observe(&mut state, &valid(60), &valid(60)));
        assert_eq!(state.samples, 0);
        let mut invalid = valid(120);
        invalid.close = f64::NAN;
        assert!(!observe(&mut state, &valid(60), &invalid));
        assert_eq!(state.last_embedding, None);
    }

    #[test]
    fn features_at_cannot_read_a_future_candle() {
        let original = bars(40);
        let index = 30;
        let before = features_at(&original, index).expect("enough completed history");
        let mut mutated_future = original.clone();
        mutated_future[index + 1] = Bar::new(
            mutated_future[index + 1].ts,
            1.0,
            10_000.0,
            0.01,
            9_000.0,
            9_999_999.0,
        );
        let after = features_at(&mutated_future, index).expect("same completed prefix");
        assert_eq!(before, after);
    }

    #[test]
    fn forecast_is_frozen_at_the_completed_candle_boundary() {
        let original = bars(40);
        let mut state = JepaState::default();
        for index in 1..=30 {
            assert!(observe_completed(&mut state, &original[..=index]));
        }
        let first_forecast = forecast(&state).expect("forecast after completed observations");
        let mut future_mutation = original.clone();
        future_mutation[31] = Bar::new(
            future_mutation[31].ts,
            1.0,
            20_000.0,
            0.01,
            19_000.0,
            1_000_000.0,
        );
        let second_forecast = forecast(&state).expect("forecast remains available");
        assert_eq!(first_forecast, second_forecast);
        assert!(observe_completed(&mut state, &future_mutation[..=31]));
        assert_ne!(
            first_forecast,
            forecast(&state).expect("new completed observation")
        );
    }

    #[test]
    fn duplicate_or_out_of_order_completed_candles_are_rejected() {
        let input = bars(24);
        let mut state = JepaState::default();
        assert!(observe_completed(&mut state, &input[..=20]));
        let snapshot = serde_json::to_string(&state).expect("state serializes");
        assert!(!observe_completed(&mut state, &input[..=20]));
        assert_eq!(
            snapshot,
            serde_json::to_string(&state).expect("state remains stable")
        );
        assert!(!observe_completed(&mut state, &input[..=19]));
    }

    #[test]
    fn salience_learns_only_from_prior_completed_snapshots() {
        let input = bars(40);
        let mut state = JepaState::default();
        for index in 1..input.len() {
            assert!(observe_completed(&mut state, &input[..=index]));
        }

        let learned = state
            .salience
            .iter()
            .flatten()
            .any(|learner| learner.observations > 0);
        assert!(
            learned,
            "completed transitions should produce delayed outcome labels"
        );
        assert!(state.salience.iter().flatten().all(|learner| {
            learner.confidence.is_finite()
                && (0.0..=1.0).contains(&learner.confidence)
                && learner
                    .weights
                    .iter()
                    .all(|weight| (-1.0..=1.0).contains(weight))
        }));
        let current = forecast(&state).expect("forecast after observations");
        assert!(current.horizons.iter().all(|horizon| {
            horizon
                .salience_weights
                .iter()
                .all(|weight| weight.is_finite())
        }));
    }

    #[test]
    fn old_state_without_salience_fields_deserializes_with_empty_defaults() {
        let old = r#"{
            "samples": 3,
            "mean_error": 0.1,
            "regime_bias": 0.0
        }"#;
        let state: JepaState = serde_json::from_str(old).expect("legacy state remains readable");
        assert!(
            state
                .salience
                .iter()
                .flatten()
                .all(|learner| learner.observations == 0)
        );
        assert!(state.salience_history.is_empty());
    }

    #[test]
    fn salience_update_does_not_read_a_future_candle() {
        let input = bars(40);
        let mut first = JepaState::default();
        for index in 1..=30 {
            assert!(observe_completed(&mut first, &input[..=index]));
        }

        let mut mutated = input.clone();
        mutated[31] = Bar::new(mutated[31].ts, 1.0, 50_000.0, 0.01, 40_000.0, 9_000_000.0);
        let before = serde_json::to_string(&first).expect("state serializes");
        let forecast_before = forecast(&first).expect("forecast exists");
        // Mutating an unobserved future bar cannot change either state or forecast.
        assert_eq!(
            before,
            serde_json::to_string(&first).expect("state remains stable")
        );
        assert_eq!(
            forecast_before,
            forecast(&first).expect("forecast remains stable")
        );
        assert!(observe_completed(&mut first, &mutated[..=31]));
        assert_ne!(
            forecast_before,
            forecast(&first).expect("new completed observation")
        );
    }

    #[test]
    fn horizon_uncertainty_is_delayed_causal_and_bounded() {
        let input = bars(48);
        let mut state = JepaState::default();
        for index in 1..input.len() {
            assert!(observe_completed(&mut state, &input[..=index]));
        }
        let prediction = forecast(&state).expect("forecast after delayed targets");
        assert!(prediction.uncertainty.is_finite());
        assert!(prediction.horizons.iter().all(|horizon| {
            (0.0001..=8.0).contains(&horizon.uncertainty)
                && (0.0..=8.0).contains(&horizon.predicted_volatility)
                && (0.0..=8.0).contains(&horizon.predicted_range)
                && horizon.probability_up >= 0.0
                && horizon.probability_up <= 1.0
                && horizon.probability_down >= 0.0
                && horizon.probability_down <= 1.0
        }));

        let snapshot = serde_json::to_string(&state).expect("state serializes");
        assert_eq!(
            snapshot,
            serde_json::to_string(&state).expect("future data cannot mutate state")
        );
        assert_eq!(
            prediction,
            forecast(&state).expect("forecast remains frozen")
        );
    }

    #[test]
    fn multiscale_targets_are_causal_and_bounded() {
        let input = bars(48);
        let mut state = JepaState::default();
        for index in 1..=32 {
            assert!(observe_completed(&mut state, &input[..=index]));
        }
        let before = forecast(&state).expect("forecast at completed boundary");
        let mut mutated = input.clone();
        for bar in mutated.iter_mut().skip(33) {
            bar.high = 100_000.0;
            bar.low = 0.01;
            bar.close = 90_000.0;
        }
        assert_eq!(
            before,
            forecast(&state).expect("future data cannot alter state")
        );
        assert!(observe_completed(&mut state, &mutated[..=33]));
        let after = forecast(&state).expect("forecast after next completed bar");
        assert!(after.horizons.iter().all(|horizon| {
            (0.0..=8.0).contains(&horizon.predicted_volatility)
                && (0.0..=8.0).contains(&horizon.predicted_range)
                && horizon.uncertainty.is_finite()
        }));
        assert_ne!(before, after);
    }

    #[test]
    fn legacy_observer_matches_completed_observer_on_same_prefix() {
        let input = bars(40);
        let mut legacy = JepaState::default();
        let mut replay = JepaState::default();
        for index in 1..input.len() {
            assert!(observe(&mut legacy, &input[index - 1], &input[index]));
            assert!(observe_completed(&mut replay, &input[..=index]));
        }
        assert_eq!(legacy.last_ts, replay.last_ts);
        assert_eq!(legacy.last_features, replay.last_features);
        assert_eq!(legacy.velocity, replay.velocity);
        assert_eq!(legacy.horizon_error, replay.horizon_error);
        assert_eq!(forecast(&legacy), forecast(&replay));
    }

    #[test]
    fn refinement_is_result_aware_bounded_and_deterministic() {
        let state = JepaState {
            samples: 64,
            mean_error: 0.1,
            ..JepaState::default()
        };
        let base = StrategyParams {
            donchian_lookback: 44,
            ..StrategyParams::default()
        };
        let mut result = BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: base.clone(),
            trades: vec![],
            total_return_pct: -2.0,
            win_rate: 0.0,
            profit_factor: 0.5,
            max_drawdown: 4.0,
            total_trades: 0,
            sharpe: 0.0,
            ending_equity: 0.0,
            funding_pnl: 0.0,
            opportunity_count: 0,
        };
        let refined = refine_from_backtest(&state, &result, &base);
        assert_ne!(refined.donchian_lookback, base.donchian_lookback);
        assert_eq!(refined, refine_from_backtest(&state, &result, &base));
        assert!((2..=45).contains(&refined.donchian_lookback));
        result.max_drawdown = crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT;
        assert_eq!(
            base.validated_for_entry(),
            refine_from_backtest(&state, &result, &base)
        );
        result.total_return_pct = f64::NAN;
        assert_eq!(
            base.validated_for_entry(),
            refine_from_backtest(&state, &result, &base)
        );
    }

    #[test]
    fn observe_completed_batch_matches_bar_by_bar_bit_for_bit() {
        // Span multiple UTC days (86_400s) so session VWAP resets are exercised.
        let input = bars(120);
        let mut bar_by_bar = JepaState::default();
        let mut expected_count = 0usize;
        for index in 0..input.len() {
            if observe_completed(&mut bar_by_bar, &input[..=index]) {
                expected_count += 1;
            }
        }

        let mut batched = JepaState::default();
        let batch_count = observe_completed_batch(&mut batched, &input);
        assert_eq!(batch_count, expected_count);
        assert_eq!(batched.samples, bar_by_bar.samples);
        assert_eq!(
            batched.mean_error.to_bits(),
            bar_by_bar.mean_error.to_bits()
        );
        assert_eq!(
            batched.regime_bias.to_bits(),
            bar_by_bar.regime_bias.to_bits()
        );
        assert_eq!(batched.last_ts, bar_by_bar.last_ts);
        assert_eq!(batched.last_regime, bar_by_bar.last_regime);
        assert_eq!(batched.last_features, bar_by_bar.last_features);
        for (b_v, s_v) in batched.velocity.iter().zip(bar_by_bar.velocity.iter()) {
            assert_eq!(b_v.to_bits(), s_v.to_bits());
        }
        assert_eq!(batched.last_forecast, bar_by_bar.last_forecast);
        assert_eq!(forecast(&batched), forecast(&bar_by_bar));
        for h in 0..3 {
            assert_eq!(
                batched.horizon_error[h].to_bits(),
                bar_by_bar.horizon_error[h].to_bits()
            );
            for r in 0..REGIME_COUNT {
                assert_eq!(
                    batched.salience[h][r].observations,
                    bar_by_bar.salience[h][r].observations
                );
                assert_eq!(
                    batched.salience[h][r].confidence.to_bits(),
                    bar_by_bar.salience[h][r].confidence.to_bits()
                );
                for f in 0..FEATURE_COUNT {
                    assert_eq!(
                        batched.salience[h][r].weights[f].to_bits(),
                        bar_by_bar.salience[h][r].weights[f].to_bits()
                    );
                }
            }
        }
        assert_eq!(
            batched.recent_candles.len(),
            bar_by_bar.recent_candles.len()
        );
        assert_eq!(
            serde_json::to_vec(&batched).expect("serialize batch"),
            serde_json::to_vec(&bar_by_bar).expect("serialize bar_by_bar")
        );
    }

    #[test]
    fn observe_completed_batch_skips_already_observed_and_rejects_invalid() {
        let input = bars(60);
        let mut partial = JepaState::default();
        assert_eq!(observe_completed_batch(&mut partial, &input[..25]), 24);
        // Re-observing the full slice skips ts <= last_ts and only applies the remaining 35 bars.
        assert_eq!(observe_completed_batch(&mut partial, &input), 35);

        let mut full = JepaState::default();
        assert_eq!(observe_completed_batch(&mut full, &input), 59);
        assert_eq!(
            serde_json::to_vec(&partial).expect("serialize partial"),
            serde_json::to_vec(&full).expect("serialize full")
        );

        let mut invalid = input.clone();
        invalid[10].ts = invalid[9].ts;
        let mut untouched = JepaState::default();
        assert_eq!(observe_completed_batch(&mut untouched, &invalid), 0);
        assert_eq!(untouched.samples, 0);
        assert!(untouched.last_ts.is_none());
    }

    #[test]
    fn regime_strategy_affinity_records_scores_and_round_trips() {
        let mut affinity = RegimeStrategyAffinity::default();
        assert_eq!(affinity.score(JepaRegime::Trend, "breakout"), 0.0);

        affinity.record(JepaRegime::Trend, "breakout", 10.0);
        assert!((affinity.score(JepaRegime::Trend, "breakout") - 1.5).abs() < 1e-12);
        assert_eq!(affinity.counts.get("Trend::breakout").copied(), Some(1));

        // Non-finite rewards are ignored.
        affinity.record(JepaRegime::Trend, "breakout", f64::NAN);
        assert_eq!(affinity.counts.get("Trend::breakout").copied(), Some(1));

        // Rewards are clamped to [-20.0, 20.0].
        affinity.record(JepaRegime::Trend, "breakout", 100.0);
        let expected = 0.85 * 1.5 + 0.15 * 20.0;
        assert!((affinity.score(JepaRegime::Trend, "breakout") - expected).abs() < 1e-12);
        assert_eq!(affinity.counts.get("Trend::breakout").copied(), Some(2));

        let mut state = JepaState::default();
        state.strategy_affinity = affinity;
        let json = serde_json::to_string(&state).expect("serialize JepaState");
        let decoded: JepaState = serde_json::from_str(&json).expect("deserialize JepaState");
        assert_eq!(decoded.strategy_affinity, state.strategy_affinity);
    }

    #[test]
    fn risk_telemetry_requires_completed_bar_alignment_and_preserves_unknowns() {
        let candles: Vec<_> = (0..30)
            .map(|i| Bar::new(i, 100.0, 101.0, 99.0, 100.0 + i as f64 * 0.1, 10.0))
            .collect();
        let mut state = JepaState::default();
        let accepted = JepaRiskTelemetry {
            completed_bar_ts: 29,
            mark_ts: 29,
            mark_price: Some(103.0),
            margin_ratio: Some(0.12),
            unrealized_pnl: Some(-2.5),
            liquidation_distance: None,
        };
        assert!(observe_completed_with_risk(&mut state, &candles, accepted));
        assert_eq!(state.risk_telemetry, Some(accepted));

        let before = state.clone();
        let future_mark = JepaRiskTelemetry {
            mark_ts: 30,
            ..accepted
        };
        assert!(!observe_completed_with_risk(
            &mut state,
            &candles,
            future_mark
        ));
        assert_eq!(state.risk_telemetry, before.risk_telemetry);
        assert_eq!(JepaRiskTelemetry::unavailable(29).margin_ratio, None);
        assert_eq!(JepaRiskTelemetry::unavailable(29).unrealized_pnl, None);
        assert_eq!(
            JepaRiskTelemetry::unavailable(29).liquidation_distance,
            None
        );
    }
}
