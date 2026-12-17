//! Reproducible randomized research for entry, grid, and exit parameters.
//!
//! This module is deliberately separate from production optimization and
//! promotion. It samples a bounded `AlternativeGridParams` space with a
//! deterministic seed, deduplicates the candidates, and replays every one on
//! the exact trailing five-day 35-minute window. The underlying replay is the
//! shared alternative-grid implementation, including `PaperOrderEngine`,
//! next-candle execution, fees, and slippage.

use crate::alternative_grid::{
    ALT_GRID_SAFETY_EMA_FAST_BOUNDS, ALT_GRID_SAFETY_EMA_SLOW_BOUNDS, AlternativeEntry,
    AlternativeGridParams, CrossDownOverride, GridActivation, GridConstruction, GridExitFamily,
    RatchetMode, TrancheSizing, canonical_exit_stack, run_alternative_grid_backtest,
};
use crate::ema_grid_optimizer::{RESEARCH_WINDOW_35M_CANDLE_COUNT, exact_trailing_five_day_35m};
use crate::model::BacktestResult;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tr_core::Bar;

/// Randomized research must use the same production strategy cadence as paper
/// execution. Keep this as an alias rather than a second independently
/// maintained literal, so a cadence change cannot silently split the paths.
pub const RANDOMIZED_RESEARCH_INTERVAL_MINUTES: usize =
    tr_data::PRODUCTION_STRATEGY_INTERVAL_MINUTES;
pub const RANDOMIZED_RESEARCH_CANDLES: usize = RESEARCH_WINDOW_35M_CANDLE_COUNT;
pub const RANDOMIZED_RESEARCH_MAX_ATTEMPTS_PER_CANDIDATE: usize = 256;

/// Explicit sampling bounds. Categorical families are sampled independently
/// from these numeric ranges, so every persisted candidate can be audited
/// against the same declared search space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RandomizedResearchBounds {
    /// Search interval expressed as fractions of the configured allocation ceiling.
    #[serde(default = "default_allocation_range")]
    pub allocation_fraction: (f64, f64),
    pub ema_fast: (usize, usize),
    pub ema_slow: (usize, usize),
    pub breakout_lookback: (usize, usize),
    pub breakout_buffer_pct: (f64, f64),
    pub slope_ema_period: (usize, usize),
    pub slope_bars: (usize, usize),
    pub slope_min_pct: (f64, f64),
    pub grid_levels: (usize, usize),
    pub percentage_spacing_pct: (f64, f64),
    pub atr_period: (usize, usize),
    pub atr_multiplier: (f64, f64),
    pub volatility_baseline_period: (usize, usize),
    pub volatility_base_spacing_pct: (f64, f64),
    pub volatility_factor: (f64, f64),
    pub activation_atr_pct: (f64, f64),
    pub activation_range_pct: (f64, f64),
    pub activation_confirmations: (usize, usize),
    pub exit_profit_pct: (f64, f64),
    pub exit_hold_bars: (usize, usize),
}

fn default_allocation_range() -> (f64, f64) {
    (0.1, 1.0)
}

impl Default for RandomizedResearchBounds {
    fn default() -> Self {
        Self {
            allocation_fraction: default_allocation_range(),
            ema_fast: ALT_GRID_SAFETY_EMA_FAST_BOUNDS,
            ema_slow: ALT_GRID_SAFETY_EMA_SLOW_BOUNDS,
            breakout_lookback: (4, 96),
            breakout_buffer_pct: (0.0, 0.01),
            slope_ema_period: (3, 128),
            slope_bars: (4, 32),
            slope_min_pct: (0.0, 0.01),
            grid_levels: (1, 8),
            percentage_spacing_pct: (0.0005, 0.03),
            atr_period: (4, 64),
            atr_multiplier: (0.25, 3.0),
            volatility_baseline_period: (8, 96),
            volatility_base_spacing_pct: (0.0005, 0.03),
            volatility_factor: (0.5, 3.0),
            activation_atr_pct: (0.0001, 0.10),
            activation_range_pct: (0.0001, 0.50),
            activation_confirmations: (1, 6),
            exit_profit_pct: (0.0, 0.05),
            exit_hold_bars: (1, 720),
        }
    }
}

impl RandomizedResearchBounds {
    fn validate(self) -> Result<Self, String> {
        let (low, high) = self.allocation_fraction;
        if !(0.0..=1.0).contains(&low) || !(low..=1.0).contains(&high) {
            return Err("allocation_fraction must be ordered within [0,1]".into());
        }
        for (name, (low, high)) in [
            ("ema_fast", self.ema_fast),
            ("ema_slow", self.ema_slow),
            ("breakout_lookback", self.breakout_lookback),
            ("slope_ema_period", self.slope_ema_period),
            ("slope_bars", self.slope_bars),
            ("grid_levels", self.grid_levels),
            ("atr_period", self.atr_period),
            (
                "volatility_baseline_period",
                self.volatility_baseline_period,
            ),
            ("activation_confirmations", self.activation_confirmations),
            ("exit_hold_bars", self.exit_hold_bars),
        ] {
            if low > high {
                return Err(format!("{name} lower bound exceeds upper bound"));
            }
        }
        for (name, (low, high)) in [
            ("breakout_buffer_pct", self.breakout_buffer_pct),
            ("slope_min_pct", self.slope_min_pct),
            ("percentage_spacing_pct", self.percentage_spacing_pct),
            ("atr_multiplier", self.atr_multiplier),
            (
                "volatility_base_spacing_pct",
                self.volatility_base_spacing_pct,
            ),
            ("volatility_factor", self.volatility_factor),
            ("activation_atr_pct", self.activation_atr_pct),
            ("activation_range_pct", self.activation_range_pct),
            ("exit_profit_pct", self.exit_profit_pct),
        ] {
            if !low.is_finite() || !high.is_finite() || low > high {
                return Err(format!("{name} bounds are invalid"));
            }
        }
        if self.ema_fast.0 < ALT_GRID_SAFETY_EMA_FAST_BOUNDS.0
            || self.ema_fast.1 > ALT_GRID_SAFETY_EMA_FAST_BOUNDS.1
            || self.ema_slow.0 < ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.0
            || self.ema_slow.1 > ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.1
        {
            return Err("safety EMA bounds must stay within fast 2..=7 and slow 8..=14".into());
        }
        if self.ema_fast.1 >= self.ema_slow.1 {
            return Err(
                "safety EMA bounds cannot produce fast < slow for every sampled candidate".into(),
            );
        }
        if self.volatility_factor.0 <= 0.0 || self.volatility_factor.1 <= 0.0 {
            return Err("volatility factors must be positive".into());
        }
        Ok(self)
    }
}

/// Research configuration. `capital`, `allocation`, fees, and slippage are
/// recorded in every report so a result cannot be detached from its execution
/// assumptions.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RandomizedResearchConfig {
    pub seed: u64,
    pub candidate_count: usize,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
}

impl Default for RandomizedResearchConfig {
    fn default() -> Self {
        Self {
            seed: 0x5EED_4C7B_2026_0004,
            candidate_count: 128,
            capital: 10_000.0,
            allocation: 0.95,
            slippage_bps: tr_data::BACKTEST_SLIPPAGE_BPS,
            commission: tr_data::TAKER_FEE_RATE,
        }
    }
}

impl RandomizedResearchConfig {
    fn validate(self) -> Result<Self, String> {
        if self.candidate_count == 0 {
            return Err("candidate_count must be positive".into());
        }
        if !self.capital.is_finite() || self.capital <= 0.0 {
            return Err("capital must be finite and positive".into());
        }
        if !self.allocation.is_finite() || !(0.0..=1.0).contains(&self.allocation) {
            return Err("allocation must be finite and in [0, 1]".into());
        }
        if !self.slippage_bps.is_finite() || self.slippage_bps < 0.0 {
            return Err("slippage_bps must be finite and non-negative".into());
        }
        if !self.commission.is_finite() || self.commission < 0.0 {
            return Err("commission must be finite and non-negative".into());
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RandomizedCandidateEvaluation {
    pub candidate_index: usize,
    pub entry_family: String,
    pub grid_family: String,
    pub exit_family: String,
    pub params: AlternativeGridParams,
    pub result: BacktestResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RandomizedResearchWindow {
    pub symbol: String,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub expected_candle_count: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub seed: u64,
    pub requested_candidates: usize,
    pub unique_candidates: usize,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
    pub fees_included: bool,
    pub next_candle_execution: bool,
    pub shared_order_engine: bool,
    pub completed_candles_only: bool,
    pub candle_data_hash: String,
    pub bounds: RandomizedResearchBounds,
    pub sampling_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RandomizedResearchReport {
    pub kind: String,
    pub metadata: RandomizedResearchWindow,
    pub evaluations: Vec<RandomizedCandidateEvaluation>,
    pub exit_rankings: Vec<ExitFamilyRanking>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExitFamilyRanking {
    pub rank: usize,
    pub exit_family: String,
    pub candidate_count: usize,
    pub best_candidate_index: usize,
    pub best_return_pct: f64,
    pub best_profit_factor: f64,
    pub best_drawdown_pct: f64,
}

/// Samples valid, deduplicated entry/grid/exit candidates deterministically.
pub fn sample_randomized_candidates(
    config: RandomizedResearchConfig,
    bounds: RandomizedResearchBounds,
) -> Result<Vec<AlternativeGridParams>, String> {
    let config = config.validate()?;
    let bounds = bounds.validate()?;
    let mut rng = SplitMix64::new(config.seed);
    let mut candidates = Vec::with_capacity(config.candidate_count);
    let mut seen = HashSet::with_capacity(config.candidate_count);
    let max_attempts = config
        .candidate_count
        .saturating_mul(RANDOMIZED_RESEARCH_MAX_ATTEMPTS_PER_CANDIDATE)
        .max(config.candidate_count);

    for attempt in 0..max_attempts {
        if candidates.len() == config.candidate_count {
            break;
        }
        let candidate = sample_candidate(&mut rng, bounds, attempt, config.allocation);
        if candidate.validate_for_promotion().is_err() {
            continue;
        }
        let key = serde_json::to_string(&candidate)
            .map_err(|error| format!("candidate serialization failed: {error}"))?;
        if seen.insert(key) {
            candidates.push(candidate);
        }
    }
    if candidates.len() != config.candidate_count {
        return Err(format!(
            "could only generate {} unique valid candidates out of {} requested",
            candidates.len(),
            config.candidate_count
        ));
    }
    Ok(candidates)
}

/// Replays every sampled candidate on the exact trailing five-day window.
/// There is no ranking, selection, or promotion in this function.
pub fn run_randomized_research(
    symbol: &str,
    candles: &[Bar],
    config: RandomizedResearchConfig,
    bounds: RandomizedResearchBounds,
) -> Result<RandomizedResearchReport, String> {
    let config = config.validate()?;
    let bounds = bounds.validate()?;
    let window = exact_trailing_five_day_35m(candles)?;
    if window.len() != RANDOMIZED_RESEARCH_CANDLES {
        return Err(format!(
            "randomized research requires exactly {} candles",
            RANDOMIZED_RESEARCH_CANDLES
        ));
    }
    let candidates = sample_randomized_candidates(config, bounds)?;
    let mut evaluations = Vec::with_capacity(candidates.len());
    for (candidate_index, params) in candidates.into_iter().enumerate() {
        let result = run_alternative_grid_backtest(
            symbol,
            RANDOMIZED_RESEARCH_INTERVAL_MINUTES,
            &window,
            params.clone(),
            config.capital,
            config.allocation,
            config.slippage_bps,
            config.commission,
        )?;
        evaluations.push(RandomizedCandidateEvaluation {
            candidate_index,
            entry_family: entry_family(params.entries.as_slice()),
            grid_family: grid_family(params.construction),
            exit_family: exit_family(
                params
                    .exits
                    .first()
                    .copied()
                    .unwrap_or(GridExitFamily::Ladder),
            ),
            params: params.clone(),
            result,
        });
    }
    let start_ts = window.first().expect("validated non-empty window").ts;
    let end_ts = window.last().expect("validated non-empty window").ts;
    Ok(RandomizedResearchReport {
        kind: "randomized_alternative_grid_research".into(),
        metadata: RandomizedResearchWindow {
            symbol: symbol.to_string(),
            interval_minutes: RANDOMIZED_RESEARCH_INTERVAL_MINUTES,
            candle_count: window.len(),
            expected_candle_count: RANDOMIZED_RESEARCH_CANDLES,
            start_ts,
            end_ts,
            seed: config.seed,
            requested_candidates: config.candidate_count,
            unique_candidates: evaluations.len(),
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
            fees_included: true,
            next_candle_execution: true,
            shared_order_engine: true,
            completed_candles_only: true,
            candle_data_hash: candle_data_hash(&window),
            bounds,
            sampling_mode: "factorial_randomized_all_dimensions".into(),
        },
        exit_rankings: rank_exit_families(&evaluations),
        evaluations,
    })
}

/// Exit-only factorial research. Entry, grid construction, activation, and
/// tranche sizing are held constant so the resulting ranking is attributable
/// to the exit dimension rather than a confounded full-strategy change.
pub fn sample_randomized_exit_candidates(
    config: RandomizedResearchConfig,
    bounds: RandomizedResearchBounds,
    base: AlternativeGridParams,
) -> Result<Vec<AlternativeGridParams>, String> {
    let config = config.validate()?;
    let bounds = bounds.validate()?;
    base.validate()?;
    let mut rng = SplitMix64::new(config.seed);
    let mut result = Vec::with_capacity(config.candidate_count);
    let mut seen = HashSet::new();
    let attempts = config
        .candidate_count
        .saturating_mul(RANDOMIZED_RESEARCH_MAX_ATTEMPTS_PER_CANDIDATE);
    for index in 0..attempts {
        if result.len() == config.candidate_count {
            break;
        }
        let candidate = AlternativeGridParams {
            exits: canonical_exit_stack(&[sample_exit(&mut rng, bounds, index)]),
            ..base.clone()
        };
        if candidate.validate().is_ok() {
            let key = serde_json::to_string(&candidate).map_err(|error| error.to_string())?;
            if seen.insert(key) {
                result.push(candidate);
            }
        }
    }
    if result.len() != config.candidate_count {
        return Err(format!(
            "could only generate {} unique exit candidates out of {}",
            result.len(),
            config.candidate_count
        ));
    }
    Ok(result)
}

pub fn run_randomized_exit_research(
    symbol: &str,
    candles: &[Bar],
    base: AlternativeGridParams,
    config: RandomizedResearchConfig,
    bounds: RandomizedResearchBounds,
) -> Result<RandomizedResearchReport, String> {
    let candidates = sample_randomized_exit_candidates(config, bounds, base)?;
    let mut report = run_candidates(
        symbol,
        candles,
        config,
        bounds,
        candidates,
        "independent_exit_factorial",
    )?;
    report.kind = "randomized_exit_family_research".into();
    Ok(report)
}

fn run_candidates(
    symbol: &str,
    candles: &[Bar],
    config: RandomizedResearchConfig,
    bounds: RandomizedResearchBounds,
    candidates: Vec<AlternativeGridParams>,
    sampling_mode: &str,
) -> Result<RandomizedResearchReport, String> {
    let config = config.validate()?;
    let bounds = bounds.validate()?;
    let window = exact_trailing_five_day_35m(candles)?;
    if window.len() != RANDOMIZED_RESEARCH_CANDLES {
        return Err(format!(
            "research requires exactly {RANDOMIZED_RESEARCH_CANDLES} candles"
        ));
    }
    let mut evaluations = Vec::with_capacity(candidates.len());
    for (candidate_index, params) in candidates.into_iter().enumerate() {
        let result = run_alternative_grid_backtest(
            symbol,
            RANDOMIZED_RESEARCH_INTERVAL_MINUTES,
            &window,
            params.clone(),
            config.capital,
            config.allocation,
            config.slippage_bps,
            config.commission,
        )?;
        evaluations.push(RandomizedCandidateEvaluation {
            candidate_index,
            entry_family: entry_family(params.entries.as_slice()),
            grid_family: grid_family(params.construction),
            exit_family: exit_family(
                params
                    .exits
                    .first()
                    .copied()
                    .unwrap_or(GridExitFamily::Ladder),
            ),
            params,
            result,
        });
    }
    Ok(RandomizedResearchReport {
        kind: "randomized_strategy_research".into(),
        metadata: RandomizedResearchWindow {
            symbol: symbol.into(),
            interval_minutes: 35,
            candle_count: window.len(),
            expected_candle_count: RANDOMIZED_RESEARCH_CANDLES,
            start_ts: window[0].ts,
            end_ts: window[window.len() - 1].ts,
            seed: config.seed,
            requested_candidates: config.candidate_count,
            unique_candidates: evaluations.len(),
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
            fees_included: true,
            next_candle_execution: true,
            shared_order_engine: true,
            completed_candles_only: true,
            candle_data_hash: candle_data_hash(&window),
            bounds,
            sampling_mode: sampling_mode.into(),
        },
        exit_rankings: rank_exit_families(&evaluations),
        evaluations,
    })
}

pub fn rank_exit_families(evaluations: &[RandomizedCandidateEvaluation]) -> Vec<ExitFamilyRanking> {
    let mut grouped: std::collections::BTreeMap<String, Vec<&RandomizedCandidateEvaluation>> =
        std::collections::BTreeMap::new();
    for evaluation in evaluations {
        grouped
            .entry(evaluation.exit_family.clone())
            .or_default()
            .push(evaluation);
    }
    let mut rankings: Vec<_> = grouped
        .into_iter()
        .filter_map(|(family, values)| {
            let eligible: Vec<_> = values
                .into_iter()
                .filter(|evaluation| {
                    evaluation.result.total_return_pct.is_finite()
                        && evaluation.result.total_return_pct > 0.0
                        && evaluation.result.max_drawdown.is_finite()
                        && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT)
                            .contains(&evaluation.result.max_drawdown)
                })
                .collect();
            let eligible_count = eligible.len();
            let best = eligible.into_iter().max_by(|left, right| {
                left.result
                    .total_return_pct
                    .total_cmp(&right.result.total_return_pct)
                    .then_with(|| {
                        randomized_research_score(&left.result)
                            .total_cmp(&randomized_research_score(&right.result))
                    })
                    .then_with(|| {
                        left.result
                            .profit_factor
                            .total_cmp(&right.result.profit_factor)
                    })
                    .then_with(|| {
                        right
                            .result
                            .max_drawdown
                            .total_cmp(&left.result.max_drawdown)
                    })
            })?;
            Some(ExitFamilyRanking {
                rank: 0,
                exit_family: family,
                candidate_count: eligible_count,
                best_candidate_index: best.candidate_index,
                best_return_pct: best.result.total_return_pct,
                best_profit_factor: best.result.profit_factor,
                best_drawdown_pct: best.result.max_drawdown,
            })
        })
        .collect();
    rankings.sort_by(|left, right| {
        right
            .best_return_pct
            .total_cmp(&left.best_return_pct)
            .then_with(|| {
                let left_score = evaluations
                    .iter()
                    .find(|evaluation| evaluation.candidate_index == left.best_candidate_index)
                    .map(|evaluation| randomized_research_score(&evaluation.result))
                    .unwrap_or(f64::NEG_INFINITY);
                let right_score = evaluations
                    .iter()
                    .find(|evaluation| evaluation.candidate_index == right.best_candidate_index)
                    .map(|evaluation| randomized_research_score(&evaluation.result))
                    .unwrap_or(f64::NEG_INFINITY);
                right_score.total_cmp(&left_score)
            })
    });
    for (rank, item) in rankings.iter_mut().enumerate() {
        item.rank = rank + 1;
    }
    rankings
}

/// Ranking-only confidence/risk score for already eligible results.
fn randomized_research_score(result: &BacktestResult) -> f64 {
    if !result.total_return_pct.is_finite()
        || result.total_return_pct <= 0.0
        || !result.max_drawdown.is_finite()
        || !(0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&result.max_drawdown)
    {
        return f64::NEG_INFINITY;
    }
    let campaigns = result.entry_campaign_count() as f64;
    let confidence = (campaigns / 20.0).clamp(0.0, 1.0).sqrt();
    let weak_evidence_penalty = ((20.0 - campaigns).max(0.0) / 20.0) * 2.0;
    let drawdown_penalty = result.max_drawdown.max(0.0) * 0.75;
    result.total_return_pct * confidence - drawdown_penalty - weak_evidence_penalty
}

/// Persist the complete report, including every candidate and its full trade
/// ledger. Existing files are overwritten only at the explicit path supplied
/// by the caller; the research example creates unique timestamped paths.
pub fn persist_randomized_research_report(
    path: &Path,
    report: &RandomizedResearchReport,
) -> Result<(), String> {
    if report.metadata.candle_count != RANDOMIZED_RESEARCH_CANDLES
        || report.metadata.unique_candidates != report.evaluations.len()
    {
        return Err("refusing to persist an incomplete randomized research report".into());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("creating report directory failed: {error}"))?;
    }
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|error| format!("serializing report failed: {error}"))?;
    fs::write(path, bytes).map_err(|error| format!("writing report failed: {error}"))
}

fn sample_candidate(
    rng: &mut SplitMix64,
    bounds: RandomizedResearchBounds,
    ordinal: usize,
    allocation: f64,
) -> AlternativeGridParams {
    let (min_entries, max_entries) = crate::alternative_grid::ALT_GRID_ENTRY_STACK_BOUNDS;
    let entry_count = rng.usize(min_entries, max_entries);
    let mut entries = Vec::with_capacity(entry_count);
    let mut seen = HashSet::new();
    let mut scenarios = HashSet::new();
    while entries.len() < entry_count {
        let entry = sample_non_cross_entry(rng, bounds);
        let scenario = match entry {
            crate::alternative_grid::AlternativeEntry::Breakout { .. } => "breakout",
            crate::alternative_grid::AlternativeEntry::EmaSlope { .. } => "ema_slope",
            crate::alternative_grid::AlternativeEntry::VolatilityExpansion { .. } => {
                "volatility_expansion"
            }
            crate::alternative_grid::AlternativeEntry::CustomExpression { .. } => {
                "custom_expression"
            }
            crate::alternative_grid::AlternativeEntry::RsiPullback { .. } => "rsi_pullback",
            crate::alternative_grid::AlternativeEntry::BollingerReclaim { .. } => {
                "bollinger_reclaim"
            }
            crate::alternative_grid::AlternativeEntry::KeltnerReclaim { .. } => "keltner_reclaim",
            crate::alternative_grid::AlternativeEntry::SupertrendFlip { .. } => "supertrend_flip",
            crate::alternative_grid::AlternativeEntry::AdxTrend { .. } => "adx_trend",
            crate::alternative_grid::AlternativeEntry::MacdCross { .. } => "macd_cross",
            crate::alternative_grid::AlternativeEntry::VwapReclaim { .. } => "vwap_reclaim",
            crate::alternative_grid::AlternativeEntry::ObvBreakout { .. } => "obv_breakout",
            crate::alternative_grid::AlternativeEntry::SfpSweep { .. } => "sfp_sweep",
            crate::alternative_grid::AlternativeEntry::ChoppinessBreakout { .. } => {
                "choppiness_breakout"
            }
            crate::alternative_grid::AlternativeEntry::IchimokuBreakout { .. } => {
                "ichimoku_breakout"
            }
            crate::alternative_grid::AlternativeEntry::PivotReclaim { .. } => "pivot_reclaim",
            crate::alternative_grid::AlternativeEntry::MfiReclaim { .. } => "mfi_reclaim",
            crate::alternative_grid::AlternativeEntry::StochRsiPop { .. } => "stoch_rsi_pop",
            crate::alternative_grid::AlternativeEntry::CciReclaim { .. } => "cci_reclaim",
            crate::alternative_grid::AlternativeEntry::EfficiencyBreakout { .. } => {
                "efficiency_breakout"
            }
            crate::alternative_grid::AlternativeEntry::EmaCross { .. } => "legacy_cross",
        };
        if entries.len() + 1 == entry_count && scenarios.len() < 2 && scenarios.contains(scenario) {
            continue;
        }
        let key = serde_json::to_string(&entry).expect("entry serialization cannot fail");
        if seen.insert(key) {
            scenarios.insert(scenario);
            entries.push(entry);
        }
    }
    let construction = match rng.usize(0, 2) {
        0 => GridConstruction::Percentage {
            spacing_pct: rng.f64(
                bounds.percentage_spacing_pct.0,
                bounds.percentage_spacing_pct.1,
            ),
        },
        1 => GridConstruction::AtrSpaced {
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            multiplier: rng.f64(bounds.atr_multiplier.0, bounds.atr_multiplier.1),
        },
        _ => GridConstruction::VolatilityAdaptive {
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            baseline_period: rng.usize(
                bounds.volatility_baseline_period.0,
                bounds.volatility_baseline_period.1,
            ),
            base_spacing_pct: rng.f64(
                bounds.volatility_base_spacing_pct.0,
                bounds.volatility_base_spacing_pct.1,
            ),
            min_factor: rng.f64(bounds.volatility_factor.0, bounds.volatility_factor.1),
            max_factor: rng.f64(bounds.volatility_factor.0, bounds.volatility_factor.1),
        },
    };
    let (min_factor, max_factor) = match construction {
        GridConstruction::VolatilityAdaptive {
            min_factor,
            max_factor,
            ..
        } => (min_factor.min(max_factor), min_factor.max(max_factor)),
        _ => (0.0, 0.0),
    };
    let construction = match construction {
        GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct,
            ..
        } => GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct,
            min_factor,
            max_factor,
        },
        other => other,
    };
    let activation = match rng.usize(0, 2) {
        0 => GridActivation::Always,
        1 => {
            let low = rng.f64(bounds.activation_atr_pct.0, bounds.activation_atr_pct.1);
            let high = rng.f64(low, bounds.activation_atr_pct.1.max(low));
            GridActivation::AtrBand {
                atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
                min_atr_pct: low,
                max_atr_pct: high,
            }
        }
        _ => GridActivation::RangeCompression {
            lookback: rng.usize(
                bounds.volatility_baseline_period.0,
                bounds.volatility_baseline_period.1,
            ),
            max_range_pct: rng.f64(bounds.activation_range_pct.0, bounds.activation_range_pct.1),
            max_atr_pct: rng.f64(bounds.activation_atr_pct.0, bounds.activation_atr_pct.1),
            confirmations: rng.usize(
                bounds.activation_confirmations.0,
                bounds.activation_confirmations.1,
            ),
        },
    };
    let exits = sample_exit(rng, bounds, ordinal);
    let safety_ema_fast = rng.usize(
        bounds.ema_fast.0,
        bounds.ema_fast.1.min(bounds.ema_slow.1.saturating_sub(1)),
    );
    let safety_ema_slow = rng.usize(
        bounds.ema_slow.0.max(safety_ema_fast + 1),
        bounds.ema_slow.1,
    );
    AlternativeGridParams {
        allocation: Some(
            allocation * rng.f64(bounds.allocation_fraction.0, bounds.allocation_fraction.1),
        ),
        entries,
        construction,
        levels: rng.usize(bounds.grid_levels.0, bounds.grid_levels.1),
        sizing: if rng.usize(0, 1) == 0 {
            TrancheSizing::EqualQuantity
        } else {
            TrancheSizing::EqualDollar
        },
        activation,
        safety_ema_fast,
        safety_ema_slow,
        exits: canonical_exit_stack(&[exits]),
    }
}

fn sample_non_cross_entry(
    rng: &mut SplitMix64,
    bounds: RandomizedResearchBounds,
) -> AlternativeEntry {
    match rng.usize(0, 19) {
        0 => AlternativeEntry::Breakout {
            lookback: rng.usize(bounds.breakout_lookback.0, bounds.breakout_lookback.1),
            buffer_pct: rng.f64(bounds.breakout_buffer_pct.0, bounds.breakout_buffer_pct.1),
        },
        1 => AlternativeEntry::EmaSlope {
            ema_period: rng.usize(bounds.slope_ema_period.0, bounds.slope_ema_period.1),
            slope_bars: rng.usize(bounds.slope_bars.0, bounds.slope_bars.1),
            min_slope_pct: rng.f64(bounds.slope_min_pct.0, bounds.slope_min_pct.1),
        },
        2 => AlternativeEntry::VolatilityExpansion {
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            min_range_atr: rng.f64(1.0, 3.0),
            min_close_change_pct: rng.f64(0.0, 0.01),
        },
        3 => {
            let fast_period = rng.usize(3, 12);
            AlternativeEntry::CustomExpression {
                fast_period,
                slow_period: rng.usize(fast_period + 4, 36),
                atr_period: rng.usize(7, 28),
                threshold: rng.f64(0.25, 2.0),
            }
        }
        4 => AlternativeEntry::RsiPullback {
            period: rng.usize(7, 21),
            oversold: rng.f64(25.0, 40.0),
        },
        5 => AlternativeEntry::BollingerReclaim {
            period: rng.usize(14, 30),
            std_mult: rng.f64(1.5, 2.5),
        },
        6 => AlternativeEntry::KeltnerReclaim {
            period: rng.usize(14, 30),
            atr_mult: rng.f64(1.2, 2.5),
        },
        7 => AlternativeEntry::SupertrendFlip {
            atr_period: rng.usize(7, 21),
            multiplier: rng.f64(1.5, 3.5),
        },
        8 => AlternativeEntry::AdxTrend {
            period: rng.usize(10, 21),
            min_adx: rng.f64(18.0, 30.0),
        },
        9 => AlternativeEntry::MacdCross {
            fast: rng.usize(8, 14),
            slow: rng.usize(20, 30),
            signal: rng.usize(7, 12),
        },
        10 => AlternativeEntry::VwapReclaim {
            min_volume_mult: rng.f64(0.8, 2.0),
        },
        11 => AlternativeEntry::ObvBreakout {
            lookback: rng.usize(12, 48),
        },
        12 => AlternativeEntry::SfpSweep {
            lookback: rng.usize(10, 30),
            min_vol_mult: rng.f64(1.0, 2.5),
        },
        13 => AlternativeEntry::ChoppinessBreakout {
            period: rng.usize(10, 20),
            max_chop: rng.f64(38.0, 52.0),
            lookback: rng.usize(10, 30),
        },
        14 => AlternativeEntry::IchimokuBreakout {
            conversion: rng.usize(7, 12),
            base: rng.usize(20, 30),
            span_b: rng.usize(44, 60),
        },
        15 => AlternativeEntry::PivotReclaim {
            min_vol_mult: rng.f64(0.8, 2.0),
        },
        16 => AlternativeEntry::MfiReclaim {
            period: rng.usize(10, 20),
            oversold: rng.f64(20.0, 35.0),
        },
        17 => AlternativeEntry::StochRsiPop {
            period: rng.usize(10, 20),
            threshold: rng.f64(15.0, 30.0),
        },
        18 => AlternativeEntry::CciReclaim {
            period: rng.usize(14, 28),
            threshold: rng.f64(80.0, 120.0),
        },
        _ => AlternativeEntry::EfficiencyBreakout {
            period: rng.usize(10, 24),
            min_efficiency: rng.f64(0.35, 0.7),
        },
    }
}

fn sample_exit(
    rng: &mut SplitMix64,
    bounds: RandomizedResearchBounds,
    ordinal: usize,
) -> GridExitFamily {
    match ordinal % 14 {
        0 => GridExitFamily::Ladder,
        1 => GridExitFamily::CrossDownFull {
            min_profit_pct: rng.f64(bounds.exit_profit_pct.0, bounds.exit_profit_pct.1),
        },
        2 => GridExitFamily::AtrTrailing {
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            multiplier: rng.f64(bounds.atr_multiplier.0, bounds.atr_multiplier.1),
        },
        3 => GridExitFamily::TimedProfit {
            max_hold_bars: rng.usize(bounds.exit_hold_bars.0, bounds.exit_hold_bars.1),
            min_profit_pct: rng.f64(bounds.exit_profit_pct.0, bounds.exit_profit_pct.1),
        },
        4 | 5 => GridExitFamily::Ratchet {
            activation_pct: rng.f64(bounds.exit_profit_pct.0, bounds.exit_profit_pct.1),
            step: rng.f64(0.0001, bounds.percentage_spacing_pct.1.min(0.05)),
            offset: rng.f64(0.0001, bounds.percentage_spacing_pct.1.min(0.05)),
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            mode: if ordinal.is_multiple_of(2) {
                RatchetMode::Percentage
            } else {
                RatchetMode::Atr
            },
            cross_down_override: if ordinal.is_multiple_of(3) {
                CrossDownOverride::FullTakeProfit
            } else {
                CrossDownOverride::FirstStopTranche
            },
        },
        6 | 7 => GridExitFamily::Ratchet {
            activation_pct: rng.f64(bounds.exit_profit_pct.0, bounds.exit_profit_pct.1),
            step: rng.f64(0.0001, bounds.percentage_spacing_pct.1.min(0.05)),
            offset: rng.f64(0.0001, bounds.percentage_spacing_pct.1.min(0.05)),
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            mode: RatchetMode::Atr,
            cross_down_override: CrossDownOverride::None,
        },
        8 => GridExitFamily::SmartBreakeven {
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
            arm_atr_multiple: rng.f64(bounds.atr_multiplier.0, bounds.atr_multiplier.1),
            lock_atr_multiple: rng.f64(0.0, 1.0),
        },
        9 => GridExitFamily::SupertrendTrail {
            atr_period: rng.usize(7, 21),
            multiplier: rng.f64(1.5, 3.5),
        },
        10 => GridExitFamily::DonchianLowTrail {
            lookback: rng.usize(10, 30),
        },
        11 => GridExitFamily::RsiOverboughtExit {
            period: rng.usize(10, 21),
            threshold: rng.f64(68.0, 82.0),
        },
        12 => GridExitFamily::BollingerUpperExit {
            period: rng.usize(14, 30),
            std_mult: rng.f64(1.8, 2.8),
        },
        13 => GridExitFamily::StagnationExit {
            max_hold_bars: rng.usize(bounds.exit_hold_bars.0, bounds.exit_hold_bars.1),
            min_atr_progress: rng.f64(0.3, 1.5),
            atr_period: rng.usize(bounds.atr_period.0, bounds.atr_period.1),
        },
        _ => unreachable!(),
    }
}

fn entry_family(entries: &[AlternativeEntry]) -> String {
    entries
        .iter()
        .map(|entry| match entry {
            AlternativeEntry::EmaCross { .. } => "ema_cross",
            AlternativeEntry::Breakout { .. } => "breakout",
            AlternativeEntry::EmaSlope { .. } => "ema_slope",
            AlternativeEntry::VolatilityExpansion { .. } => "volatility_expansion",
            AlternativeEntry::CustomExpression { .. } => "custom_expression",
            AlternativeEntry::RsiPullback { .. } => "rsi_pullback",
            AlternativeEntry::BollingerReclaim { .. } => "bollinger_reclaim",
            AlternativeEntry::KeltnerReclaim { .. } => "keltner_reclaim",
            AlternativeEntry::SupertrendFlip { .. } => "supertrend_flip",
            AlternativeEntry::AdxTrend { .. } => "adx_trend",
            AlternativeEntry::MacdCross { .. } => "macd_cross",
            AlternativeEntry::VwapReclaim { .. } => "vwap_reclaim",
            AlternativeEntry::ObvBreakout { .. } => "obv_breakout",
            AlternativeEntry::SfpSweep { .. } => "sfp_sweep",
            AlternativeEntry::ChoppinessBreakout { .. } => "choppiness_breakout",
            AlternativeEntry::IchimokuBreakout { .. } => "ichimoku_breakout",
            AlternativeEntry::PivotReclaim { .. } => "pivot_reclaim",
            AlternativeEntry::MfiReclaim { .. } => "mfi_reclaim",
            AlternativeEntry::StochRsiPop { .. } => "stoch_rsi_pop",
            AlternativeEntry::CciReclaim { .. } => "cci_reclaim",
            AlternativeEntry::EfficiencyBreakout { .. } => "efficiency_breakout",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn grid_family(grid: GridConstruction) -> String {
    match grid {
        GridConstruction::Percentage { .. } => "percentage",
        GridConstruction::AtrSpaced { .. } => "atr_spaced",
        GridConstruction::VolatilityAdaptive { .. } => "volatility_adaptive",
    }
    .into()
}

fn exit_family(exit: GridExitFamily) -> String {
    match exit {
        GridExitFamily::Ladder => "ladder",
        GridExitFamily::CrossDownFull { .. } => "cross_down_full",
        GridExitFamily::AtrTrailing { .. } => "atr_trailing",
        GridExitFamily::TimedProfit { .. } => "timed_profit",
        GridExitFamily::Ratchet {
            mode: RatchetMode::Percentage,
            cross_down_override: CrossDownOverride::None,
            ..
        } => "ratchet_percentage",
        GridExitFamily::Ratchet {
            mode: RatchetMode::Percentage,
            ..
        } => "ratchet_percentage_override",
        GridExitFamily::Ratchet {
            mode: RatchetMode::Atr,
            cross_down_override: CrossDownOverride::None,
            ..
        } => "ratchet_atr",
        GridExitFamily::Ratchet {
            mode: RatchetMode::Atr,
            ..
        } => "ratchet_atr_override",
        GridExitFamily::SmartBreakeven { .. } => "smart_breakeven",
        GridExitFamily::SupertrendTrail { .. } => "supertrend_trail",
        GridExitFamily::DonchianLowTrail { .. } => "donchian_low_trail",
        GridExitFamily::RsiOverboughtExit { .. } => "rsi_overbought_exit",
        GridExitFamily::BollingerUpperExit { .. } => "bollinger_upper_exit",
        GridExitFamily::StagnationExit { .. } => "stagnation_exit",
    }
    .into()
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for bar in candles {
        for value in [
            bar.ts as u64,
            bar.open.to_bits(),
            bar.high.to_bits(),
            bar.low.to_bits(),
            bar.close.to_bits(),
            bar.volume.to_bits(),
        ] {
            for byte in value.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
    }
    format!("fnv1a64:{hash:016x}")
}

#[derive(Debug, Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        value ^ (value >> 31)
    }

    fn usize(&mut self, low: usize, high: usize) -> usize {
        debug_assert!(low <= high);
        low + (self.next() as usize % (high - low + 1))
    }

    fn f64(&mut self, low: f64, high: f64) -> f64 {
        debug_assert!(low.is_finite() && high.is_finite() && low <= high);
        let unit = (self.next() >> 11) as f64 / ((1_u64 << 53) as f64);
        low + (high - low) * unit
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn randomized_research_uses_canonical_production_cadence() {
        assert_eq!(
            RANDOMIZED_RESEARCH_INTERVAL_MINUTES,
            tr_data::PRODUCTION_STRATEGY_INTERVAL_MINUTES
        );
        assert_eq!(RANDOMIZED_RESEARCH_INTERVAL_MINUTES, 35);
    }
    use std::collections::HashSet;

    fn synthetic_five_days() -> Vec<Bar> {
        (0..RANDOMIZED_RESEARCH_CANDLES)
            .map(|i| {
                let phase = i % 80;
                let trend = (i / 80) % 6;
                let close = 100.0 + phase as f64 * if trend % 2 == 0 { 0.10 } else { -0.08 };
                Bar::new(
                    1_700_000_000 + i as i64 * 2100,
                    close,
                    close + 0.8,
                    close - 0.8,
                    close,
                    1_000.0 + phase as f64,
                )
            })
            .collect()
    }

    fn test_config(seed: u64, candidate_count: usize) -> RandomizedResearchConfig {
        RandomizedResearchConfig {
            seed,
            candidate_count,
            capital: 10_000.0,
            allocation: 0.5,
            slippage_bps: 2.0,
            commission: 0.00055,
        }
    }

    #[test]
    fn seeded_sampling_is_reproducible_and_deduplicated() {
        let config = test_config(42, 64);
        let first =
            sample_randomized_candidates(config, RandomizedResearchBounds::default()).unwrap();
        let second =
            sample_randomized_candidates(config, RandomizedResearchBounds::default()).unwrap();
        assert_eq!(first, second);
        let keys: HashSet<String> = first
            .iter()
            .map(|candidate| serde_json::to_string(candidate).unwrap())
            .collect();
        assert_eq!(keys.len(), first.len());
    }

    #[test]
    fn randomized_sampling_varies_entry_and_exit_grid_dimensions() {
        let candidates =
            sample_randomized_candidates(test_config(7, 96), RandomizedResearchBounds::default())
                .unwrap();
        let entries: HashSet<String> = candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.entries).unwrap())
            .collect();
        let constructions: HashSet<String> = candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.construction).unwrap())
            .collect();
        let exits: HashSet<String> = candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.exits).unwrap())
            .collect();
        let levels: HashSet<usize> = candidates
            .iter()
            .map(|candidate| candidate.levels)
            .collect();
        let safety_emas: HashSet<(usize, usize)> = candidates
            .iter()
            .map(|candidate| (candidate.safety_ema_fast, candidate.safety_ema_slow))
            .collect();
        assert!(entries.len() >= 3);
        assert!(constructions.len() >= 3);
        assert!(exits.len() >= 4);
        assert!(levels.len() >= 2);
        assert!(safety_emas.len() >= 2);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.safety_ema_fast < candidate.safety_ema_slow)
        );
    }

    #[test]
    fn candidate_allocations_respect_bounds_and_exit_search_preserves_them() {
        let config = test_config(41, 8);
        let bounds = RandomizedResearchBounds {
            allocation_fraction: (0.25, 0.5),
            ..Default::default()
        };
        let candidates = sample_randomized_candidates(config, bounds).unwrap();
        let allocations: Vec<_> = candidates.iter().map(|c| c.allocation.unwrap()).collect();
        assert!(
            allocations
                .iter()
                .all(|a| (0.25 * config.allocation..=0.5 * config.allocation).contains(a))
        );
        assert!(allocations.windows(2).any(|w| w[0] != w[1]));
        assert!(
            sample_randomized_exit_candidates(config, bounds, candidates[0].clone())
                .unwrap()
                .iter()
                .all(|c| c.allocation == candidates[0].allocation)
        );
        assert!(
            sample_randomized_candidates(
                config,
                RandomizedResearchBounds {
                    allocation_fraction: (0.5, 0.25),
                    ..bounds
                }
            )
            .is_err()
        );
    }

    #[test]
    fn randomized_bounds_reject_ema_lower_bound_escapes() {
        let base = RandomizedResearchBounds::default();
        for bounds in [
            RandomizedResearchBounds {
                ema_fast: (1, 7),
                ..base
            },
            RandomizedResearchBounds {
                ema_fast: (2, 8),
                ..base
            },
            RandomizedResearchBounds {
                ema_slow: (7, 14),
                ..base
            },
            RandomizedResearchBounds {
                ema_slow: (8, 15),
                ..base
            },
        ] {
            assert!(sample_randomized_candidates(test_config(99, 1), bounds).is_err());
        }
    }

    #[test]
    fn randomized_candidates_never_escape_global_safety_ema_contract() {
        let candidates = sample_randomized_candidates(
            test_config(123, 256),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        assert!(candidates.iter().all(|candidate| {
            (ALT_GRID_SAFETY_EMA_FAST_BOUNDS.0..=ALT_GRID_SAFETY_EMA_FAST_BOUNDS.1)
                .contains(&candidate.safety_ema_fast)
                && (ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.0..=ALT_GRID_SAFETY_EMA_SLOW_BOUNDS.1)
                    .contains(&candidate.safety_ema_slow)
                && candidate.safety_ema_fast < candidate.safety_ema_slow
        }));
    }

    #[test]
    fn factorial_sampling_includes_no_ratchet_and_multiple_ratchet_variants() {
        let candidates =
            sample_randomized_candidates(test_config(17, 16), RandomizedResearchBounds::default())
                .unwrap();
        let ratchets: Vec<_> = candidates
            .iter()
            .filter_map(|candidate| match candidate.exits.first().copied()? {
                GridExitFamily::Ratchet {
                    mode,
                    cross_down_override,
                    ..
                } => Some((mode, cross_down_override)),
                _ => None,
            })
            .collect();
        assert!(candidates.iter().any(|candidate| !matches!(
            candidate.exits.first(),
            Some(GridExitFamily::Ratchet { .. })
        )));
        assert!(
            ratchets
                .iter()
                .any(|(mode, _)| *mode == RatchetMode::Percentage)
        );
        assert!(ratchets.iter().any(|(mode, _)| *mode == RatchetMode::Atr));
        assert!(ratchets.len() >= 4);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.validate().is_ok())
        );
    }

    #[test]
    fn report_contains_exact_window_and_every_full_evaluation() {
        let report = run_randomized_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(99, 64),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        assert_eq!(
            report.metadata.candle_count,
            RESEARCH_WINDOW_35M_CANDLE_COUNT
        );
        assert_eq!(
            report.metadata.expected_candle_count,
            RESEARCH_WINDOW_35M_CANDLE_COUNT
        );
        assert_eq!(report.metadata.unique_candidates, 64);
        assert!(report.metadata.fees_included);
        assert!(report.metadata.shared_order_engine);
        assert!(
            report
                .evaluations
                .iter()
                .all(|evaluation| evaluation.result.interval == 35)
        );
        assert!(
            report
                .evaluations
                .iter()
                .any(|evaluation| !evaluation.result.trades.is_empty())
        );
        assert!(
            report
                .exit_rankings
                .iter()
                .any(|ranking| ranking.exit_family.starts_with("ratchet"))
        );
    }

    #[test]
    fn independent_exit_research_keeps_entry_and_grid_fixed() {
        let base =
            sample_randomized_candidates(test_config(11, 1), RandomizedResearchBounds::default())
                .unwrap()
                .pop()
                .unwrap();
        let exits = sample_randomized_exit_candidates(
            test_config(23, 8),
            RandomizedResearchBounds::default(),
            base.clone(),
        )
        .unwrap();
        assert!(
            exits
                .iter()
                .all(|candidate| candidate.entries == base.entries)
        );
        assert!(
            exits
                .iter()
                .all(|candidate| candidate.construction == base.construction)
        );
        assert!(
            exits
                .iter()
                .all(|candidate| candidate.activation == base.activation)
        );
        assert!(
            exits
                .iter()
                .all(|candidate| candidate.sizing == base.sizing)
        );
        assert!(exits.iter().any(|candidate| matches!(
            candidate.exits.first(),
            Some(GridExitFamily::Ratchet { .. })
        )));
        assert!(exits.iter().any(|candidate| !matches!(
            candidate.exits.first(),
            Some(GridExitFamily::Ratchet { .. })
        )));
    }

    #[test]
    fn future_candle_mutation_does_not_change_prior_trade_replay() {
        let source = synthetic_five_days();
        let candidate =
            sample_randomized_candidates(test_config(123, 1), RandomizedResearchBounds::default())
                .unwrap()
                .pop()
                .unwrap();
        let mut changed = source.clone();
        let mutation_start = RANDOMIZED_RESEARCH_CANDLES / 2;
        for bar in &mut changed[mutation_start..] {
            bar.open *= 4.0;
            bar.high *= 4.0;
            bar.low *= 4.0;
            bar.close *= 4.0;
        }
        let before = run_alternative_grid_backtest(
            "BTCUSDT",
            35,
            &source,
            candidate.clone(),
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        let after = run_alternative_grid_backtest(
            "BTCUSDT", 35, &changed, candidate, 10_000.0, 0.5, 2.0, 0.00055,
        )
        .unwrap();
        let cutoff = source[mutation_start - 1].ts.to_string();
        let before_prefix: Vec<_> = before
            .trades
            .iter()
            .filter(|trade| trade.exit_time <= cutoff)
            .collect();
        let after_prefix: Vec<_> = after
            .trades
            .iter()
            .filter(|trade| trade.exit_time <= cutoff)
            .collect();
        assert_eq!(before_prefix.len(), after_prefix.len());
        for (left, right) in before_prefix.iter().zip(after_prefix.iter()) {
            assert_eq!(left.entry_time, right.entry_time);
            assert_eq!(left.exit_time, right.exit_time);
            assert_eq!(left.net_pnl.to_bits(), right.net_pnl.to_bits());
        }
    }

    #[test]
    fn exit_research_samples_beyond_ordinal_seven_and_runs_with_35m_interval() {
        #[allow(clippy::field_reassign_with_default)]
        let mut config = RandomizedResearchConfig::default();
        config.candidate_count = 16;
        let bounds = RandomizedResearchBounds::default();
        let source = synthetic_five_days();
        let report = run_randomized_exit_research(
            "BTCUSDT",
            &source,
            AlternativeGridParams::default(),
            config,
            bounds,
        )
        .unwrap();
        assert_eq!(report.evaluations.len(), 16);
        let distinct_exits: std::collections::BTreeSet<&str> = report
            .evaluations
            .iter()
            .map(|eval| eval.exit_family.as_str())
            .collect();
        assert!(distinct_exits.len() >= 3);
    }
}
