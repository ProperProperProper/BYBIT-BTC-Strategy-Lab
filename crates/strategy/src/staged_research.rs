//! Four-stage JEPA research orchestration.
//!
//! This is research-only coordination.  It deliberately does not call the
//! paper promotion or paper-order configuration paths.  The stages are kept
//! separate so entry selection cannot be contaminated by exit selection, and
//! every stage scores the same complete five-day window.

use crate::alternative_grid::{AlternativeEntry, AlternativeGridParams};
use crate::ema_grid_optimizer::{RESEARCH_WINDOW_35M_CANDLE_COUNT, exact_trailing_five_day_35m};
use crate::jepa::{JepaRegime, features_at};
use crate::model::BacktestResult;
use crate::randomized_research::{
    RandomizedResearchBounds, RandomizedResearchConfig, sample_randomized_candidates,
    sample_randomized_exit_candidates,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use tr_core::Bar;

// The full five-day window is the sole scored and promotion window.
pub const STAGED_RESEARCH_WARMUP_START: usize = 256;
pub const DETERMINISTIC_JEPA_VERSION: &str = "jepa-deterministic-v3";

/// Risk-directed refinement is deliberately a single bounded pass.  It is
/// not a second optimizer and may not recursively refine its own offspring.
pub const MAX_RISK_REFINEMENT_PARENTS: usize = 8;
pub const MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT: usize = 11;
pub const MAX_RISK_REFINEMENT_OFFSPRING: usize =
    MAX_RISK_REFINEMENT_PARENTS * MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT;
// Risk refinement and promotion both use the shared hard drawdown ceiling.
/// Fresh, auditable seed for each persisted research cycle. A given cycle is
/// reproducible after restart; the next rolling-24h cycle explores a new population.
pub fn cycle_seed(cycle: u64) -> u64 {
    let mut value = 0x5EED_4C7B_2026_0004_u64 ^ cycle.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 30;
    value = value.wrapping_mul(0xBF58476D1CE4E5B9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94D049BB133111EB);
    value ^ (value >> 31)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchStageKind {
    EntryFinalists,
    ExitRatchetFinalists,
    EntryExitGridCombinations,
    FullWindowSelection,
}

/// Declares which strategy dimensions a candidate is allowed to change.
/// This is provenance for offline comparison, not a live/paper execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateFamily {
    EntryOnly,
    ExitOnly,
    Combined,
    Custom,
}

impl ResearchStageKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::EntryFinalists => "entry_finalists",
            Self::ExitRatchetFinalists => "exit_ratchet_finalists",
            Self::EntryExitGridCombinations => "entry_exit_grid_combinations",
            Self::FullWindowSelection => "full_window_selection",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StagedResearchConfig {
    pub seed: u64,
    pub candidates_per_stage: usize,
    pub finalists_per_stage: usize,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
    pub warmup_start: usize,
}

impl Default for StagedResearchConfig {
    fn default() -> Self {
        Self {
            seed: 0x5EED_4C7B_2026_0004,
            candidates_per_stage: 128,
            finalists_per_stage: 8,
            capital: 10_000.0,
            allocation: 0.95,
            slippage_bps: tr_data::BACKTEST_SLIPPAGE_BPS,
            commission: tr_data::TAKER_FEE_RATE,
            warmup_start: STAGED_RESEARCH_WARMUP_START,
        }
    }
}

impl StagedResearchConfig {
    fn validate(self) -> Result<Self, String> {
        if self.candidates_per_stage == 0 || self.finalists_per_stage == 0 {
            return Err("staged research candidate and finalist counts must be positive".into());
        }
        if self.finalists_per_stage > self.candidates_per_stage {
            return Err("finalists_per_stage cannot exceed candidates_per_stage".into());
        }
        if self.warmup_start < 1 || self.warmup_start >= RESEARCH_WINDOW_35M_CANDLE_COUNT {
            return Err("staged research warmup must leave at least one scored candle".into());
        }
        if !self.capital.is_finite() || self.capital <= 0.0 {
            return Err("staged research capital must be finite and positive".into());
        }
        if !self.allocation.is_finite() || !(0.0..=1.0).contains(&self.allocation) {
            return Err("staged research allocation must be in [0,1]".into());
        }
        if !self.slippage_bps.is_finite()
            || self.slippage_bps < 0.0
            || !self.commission.is_finite()
            || self.commission < 0.0
        {
            return Err("staged research costs must be finite and non-negative".into());
        }
        Ok(self)
    }
}

/// Provenance for causal JEPA risk assessment and optional offline neural
/// advisory blending on risk-refined candidates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct JepaRiskDirective {
    pub risk_score: f64,
    #[serde(default)]
    pub regime: crate::jepa::JepaRegime,
    #[serde(default)]
    pub neural_capability_used: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedCandidateReport {
    pub candidate_id: String,
    #[serde(default)]
    pub generation_seed: u64,
    #[serde(default)]
    pub strategy_spec_hash: String,
    pub parent_candidate_ids: Vec<String>,
    pub params: AlternativeGridParams,
    pub result: BacktestResult,
    #[serde(default)]
    pub robustness_result: Option<BacktestResult>,
    pub selected_as_finalist: bool,
    /// Causal JEPA risk assessment used to direct bounded risk refinement.
    /// `None` is retained for legacy, non-refined candidates.
    #[serde(default)]
    pub jepa_risk_score: Option<f64>,
    #[serde(default)]
    pub jepa_risk_directive: Option<JepaRiskDirective>,
    #[serde(default = "default_candidate_family")]
    pub family: CandidateFamily,
}

fn default_candidate_family() -> CandidateFamily {
    CandidateFamily::Custom
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchStageReport {
    pub stage_id: String,
    pub stage: ResearchStageKind,
    pub stage_seed: u64,
    pub parent_stage_ids: Vec<String>,
    pub score_start: usize,
    pub score_end: usize,
    pub candidates_requested: usize,
    /// Number of candidates supplied to the evaluator after stage-specific
    /// projection/deduplication. This is intentionally separate from the
    /// upstream random draw count.
    #[serde(default)]
    pub candidates_generated: usize,
    pub candidates_evaluated: usize,
    #[serde(skip)]
    pub elapsed_ms: u128,
    /// Number of distinct serialized strategy specifications evaluated.
    #[serde(default)]
    pub unique_candidates: usize,
    /// Number of distinct parent combinations represented by this bounded
    /// stage. This is not the full parameter-space size: the declared bounds
    /// contain continuous f64 dimensions, so that universe is not finite.
    #[serde(default)]
    pub theoretical_combinations: usize,
    #[serde(default)]
    pub covered_combinations: usize,
    /// Explicitly prevents a finite sampled count from being presented as
    /// exhaustive coverage of the continuous search space.
    #[serde(default)]
    pub search_space_cardinality: String,
    #[serde(default)]
    pub search_exhausted: bool,
    #[serde(default)]
    pub attempt_limit: usize,
    pub finalist_ids: Vec<String>,
    pub bounds: RandomizedResearchBounds,
    pub candidates: Vec<StagedCandidateReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedResearchWindow {
    pub symbol: String,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    #[serde(default)]
    pub candle_data_hash: String,
    pub completed_candles_only: bool,
    pub next_candle_execution: bool,
    pub shared_order_engine: bool,
    pub fees_included: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedResearchReport {
    pub kind: String,
    pub run_id: String,
    pub seed: u64,
    pub generator_version: String,
    pub strategy_spec_hash: String,
    pub bounds: RandomizedResearchBounds,
    pub config: StagedResearchConfig,
    pub window: StagedResearchWindow,
    pub stages: Vec<ResearchStageReport>,
}

/// Runs independent entry and exit/ratchet searches, then complete
/// combinations, all scored on the same full five-day window.
pub fn run_staged_research(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
) -> Result<StagedResearchReport, String> {
    run_staged_research_with_seed_winner(symbol, candles, config, bounds, None)
}

/// Runs independent entry and exit/ratchet searches, then complete
/// combinations, optionally seeding Stage 1 and Stage 2 with a validated
/// `previous_winner` and bounded local mutations around it.
pub fn run_staged_research_with_seed_winner(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    previous_winner: Option<&AlternativeGridParams>,
) -> Result<StagedResearchReport, String> {
    let valid_winner = previous_winner.filter(|winner| winner.validate_for_promotion().is_ok());
    let config = config.validate()?;
    let window = exact_trailing_five_day_35m(candles)?;
    if window.len() != RESEARCH_WINDOW_35M_CANDLE_COUNT {
        return Err(format!(
            "staged research requires exactly {RESEARCH_WINDOW_35M_CANDLE_COUNT} candles (256 warm-up + five calendar days scored)"
        ));
    }
    let stage_bounds = bounds;
    let mut affinity = load_regime_affinity(Path::new("config"))?;
    // The generator identity is a pure function of the complete input window,
    // search specification, implementation version, and campaign label.  A
    // wall-clock seed would make promotion evidence irreproducible.
    let strategy_spec_hash = spec_hash(symbol, &window, &config, &stage_bounds);
    let deterministic_seed = deterministic_seed(symbol, &window, &config, &stage_bounds);
    let run_id = format!("staged-jepa-{deterministic_seed:016x}");
    let base = AlternativeGridParams::default();

    let stage1_seed = deterministic_seed ^ 0x454E_5452_595F_0001;
    let stage1_pool = entry_only_pool(config, stage_bounds, base, stage1_seed, valid_winner)?;
    let stage1 = evaluate_stage(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::EntryFinalists,
        stage1_seed,
        vec![],
        stage1_pool,
        config.warmup_start,
        window.len(),
        Some(&affinity),
    )?;
    let entry_finalists = finalist_candidates(&stage1);

    let stage2_seed = deterministic_seed ^ 0x4558_4954_0000_0002;
    let mut stage2_pool = Vec::new();
    if let (Some(winner), Some(parent)) = (valid_winner, entry_finalists.first()) {
        for params in seed_exit_grid_mutations(winner, stage_bounds) {
            stage2_pool.push((params, vec![parent.candidate_id.clone()]));
        }
    }
    for (parent_index, parent) in entry_finalists.iter().enumerate() {
        let exit_config = RandomizedResearchConfig {
            seed: stage2_seed ^ parent_index as u64,
            candidate_count: config.candidates_per_stage,
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        };
        let candidates =
            sample_randomized_exit_candidates(exit_config, stage_bounds, parent.params.clone())?;
        stage2_pool.extend(
            candidates
                .into_iter()
                .map(|params| (params, vec![parent.candidate_id.clone()])),
        );
    }
    let stage2_pool = bounded_stage_pool(stage2_pool, config.candidates_per_stage);
    let stage2 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::ExitRatchetFinalists,
        stage2_seed,
        vec![stage1.stage_id.clone()],
        stage2_pool,
        config.warmup_start,
        window.len(),
        true,
        Some(&affinity),
    )?;
    let exit_finalists = finalist_candidates(&stage2);
    if entry_finalists.is_empty() || exit_finalists.is_empty() {
        return Err(
            "staged research cannot build combinations without entry and exit finalists".into(),
        );
    }

    let stage3_seed = deterministic_seed ^ 0x434F_4D42_0000_0003;
    let sampled = sample_randomized_candidates(
        RandomizedResearchConfig {
            seed: stage3_seed,
            candidate_count: config
                .candidates_per_stage
                .max(entry_finalists.len() * exit_finalists.len()),
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        },
        stage_bounds,
    )?;
    // Cover the retained Cartesian product first. The old cyclic indexing
    // made the displayed count look complete while skipping finalist pairs.
    let pair_count = entry_finalists.len().saturating_mul(exit_finalists.len());
    let mut stage3_pool = Vec::with_capacity(sampled.len().max(pair_count));
    for (entry_parent, exit_parent) in entry_finalists
        .iter()
        .flat_map(|entry| exit_finalists.iter().map(move |exit| (entry, exit)))
    {
        stage3_pool.push((
            AlternativeGridParams {
                // Compose two working finalists.  The entry finalist owns
                // the executable entry context (construction, activation,
                // sizing, safety EMA, and allocation); only the exit family
                // is replaced by the exit finalist.  Using a random full
                // parameter set here silently discarded that context and
                // produced combination candidates with no entries.
                exits: exit_parent.params.exits.clone(),
                ..entry_parent.params.clone()
            },
            vec![
                entry_parent.candidate_id.clone(),
                exit_parent.candidate_id.clone(),
            ],
        ));
    }
    // Remaining budget explores new grid/activation/sizing variants while
    // preserving the complete pair coverage above.
    let mut stage3_keys: HashSet<String> = stage3_pool
        .iter()
        .filter_map(|(params, _)| serde_json::to_string(params).ok())
        .collect();
    for (index, random) in sampled.into_iter().enumerate().skip(stage3_pool.len()) {
        let entry_parent = &entry_finalists[index % entry_finalists.len()];
        let exit_parent = &exit_finalists[index % exit_finalists.len()];
        // Preserve the working entry context and the selected exit stack, but
        // use the sampled grid dimensions for genuine exploration. The old
        // code discarded `random` and appended duplicate finalist pairs.
        let params = AlternativeGridParams {
            exits: exit_parent.params.exits.clone(),
            construction: random.construction,
            activation: random.activation,
            sizing: random.sizing,
            levels: random.levels,
            safety_ema_fast: entry_parent.params.safety_ema_fast,
            safety_ema_slow: entry_parent.params.safety_ema_slow,
            allocation: entry_parent.params.allocation,
            ..entry_parent.params.clone()
        };
        let key = serde_json::to_string(&params).map_err(|error| error.to_string())?;
        if stage3_keys.insert(key) {
            stage3_pool.push((
                params,
                vec![
                    entry_parent.candidate_id.clone(),
                    exit_parent.candidate_id.clone(),
                ],
            ));
        }
    }
    let (window_bar_regimes, window_observed_regimes) =
        compute_window_bar_regimes(&window, stage1.score_start, window.len());
    let current_regime = jepa_risk_profile(&window, None)
        .map(|(_, regime, _)| regime)
        .unwrap_or(JepaRegime::Unknown);
    // Replay the strongest complete configuration exactly, including its grid.
    if let Some(best) = stage1
        .candidates
        .iter()
        .chain(&stage2.candidates)
        .filter(|candidate| qualifies(candidate))
        .min_by(|left, right| {
            rank_with_regimes_and_affinity(
                left,
                right,
                &window_bar_regimes,
                window_observed_regimes,
                current_regime,
                Some(&affinity),
            )
        })
    {
        // Index zero also gives the incumbent precedence on an exact metrics tie.
        stage3_pool.insert(0, (best.params.clone(), vec![best.candidate_id.clone()]));
    }
    let stage3 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::EntryExitGridCombinations,
        stage3_seed,
        vec![stage1.stage_id.clone(), stage2.stage_id.clone()],
        stage3_pool,
        config.warmup_start,
        window.len(),
        true,
        Some(&affinity),
    )?;
    // Exploratory candidates may receive one deterministic risk-directed
    // mutation pass, but the shared drawdown ceiling applies before promotion.
    let refinements = risk_refinements(symbol, &window, config, &stage3)?;
    let mut stage3 = stage3;
    stage3.candidates.extend(refinements);
    stage3
        .candidates
        .iter_mut()
        .for_each(|candidate| candidate.selected_as_finalist = false);
    stage3.candidates_generated = stage3.candidates.len();
    stage3.candidates_evaluated = stage3.candidates.len();
    stage3.unique_candidates = stage3
        .candidates
        .iter()
        .map(|candidate| serde_json::to_string(&candidate.params).expect("params are serializable"))
        .collect::<HashSet<_>>()
        .len();
    stage3.attempt_limit = stage3.candidates.len();
    let (stage3_bar_regimes, stage3_observed_regimes) =
        compute_window_bar_regimes(candles, stage3.score_start, stage3.score_end);
    stage3.finalist_ids = select_stage_finalists_with_regimes_and_affinity(
        ResearchStageKind::EntryExitGridCombinations,
        &mut stage3.candidates,
        config.finalists_per_stage,
        &stage3_bar_regimes,
        stage3_observed_regimes,
        current_regime,
        Some(&affinity),
    );
    let combination_finalists = finalist_candidates(&stage3);

    let stage4_seed = deterministic_seed ^ 0x4655_4C4C_0000_0004;
    let stage4_pool = combination_finalists
        .iter()
        .map(|candidate| {
            (
                candidate.params.clone(),
                vec![candidate.candidate_id.clone()],
            )
        })
        .collect();
    // Stage four replays retained finalists across the complete scored window.
    let stage4 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::FullWindowSelection,
        stage4_seed,
        vec![stage3.stage_id.clone()],
        stage4_pool,
        config.warmup_start,
        window.len(),
        true,
        Some(&affinity),
    )?;
    let mut stage4 = stage4;
    if let Some(winner_id) = stage4.finalist_ids.first().cloned() {
        let mut non_winning_stage4 = stage4.clone();
        non_winning_stage4
            .candidates
            .retain(|candidate| candidate.candidate_id != winner_id);
        if !non_winning_stage4.candidates.is_empty() {
            let stage4_refinements =
                risk_refinements(symbol, &window, config, &non_winning_stage4)?;
            if !stage4_refinements.is_empty() {
                stage4.candidates.extend(stage4_refinements);
                stage4
                    .candidates
                    .iter_mut()
                    .for_each(|candidate| candidate.selected_as_finalist = false);
                stage4.candidates_generated = stage4.candidates.len();
                stage4.candidates_evaluated = stage4.candidates.len();
                stage4.unique_candidates = stage4
                    .candidates
                    .iter()
                    .map(|candidate| {
                        serde_json::to_string(&candidate.params).expect("params are serializable")
                    })
                    .collect::<HashSet<_>>()
                    .len();
                stage4.attempt_limit = stage4.candidates.len();
                let (stage4_bar_regimes, stage4_observed_regimes) =
                    compute_window_bar_regimes(candles, stage4.score_start, stage4.score_end);
                stage4.finalist_ids = select_stage_finalists_with_regimes_and_affinity(
                    ResearchStageKind::FullWindowSelection,
                    &mut stage4.candidates,
                    config.finalists_per_stage,
                    &stage4_bar_regimes,
                    stage4_observed_regimes,
                    current_regime,
                    Some(&affinity),
                );
            }
        }
    }

    for candidate in stage4.candidates.iter().filter(|c| qualifies(c)) {
        let family = entry_scenario_family(&candidate.params);
        affinity.record(current_regime, family, candidate.result.total_return_pct);
    }
    save_regime_affinity(Path::new("config"), &affinity)?;

    let start_ts = window[0].ts;
    let end_ts = window[window.len() - 1].ts;
    Ok(StagedResearchReport {
        kind: "staged_jepa_research".into(),
        run_id,
        seed: deterministic_seed,
        generator_version: DETERMINISTIC_JEPA_VERSION.into(),
        strategy_spec_hash,
        bounds: stage_bounds,
        config,
        window: StagedResearchWindow {
            symbol: symbol.into(),
            interval_minutes: 35,
            candle_count: window.len(),
            start_ts,
            end_ts,
            candle_data_hash: candle_data_hash(&window),
            completed_candles_only: true,
            next_candle_execution: true,
            shared_order_engine: true,
            fees_included: true,
        },
        stages: vec![stage1, stage2, stage3, stage4],
    })
}

pub fn persist_staged_research_report(
    path: &Path,
    report: &StagedResearchReport,
) -> Result<(), String> {
    if report.stages.len() != 4
        || report.stages[0].stage != ResearchStageKind::EntryFinalists
        || report.stages[1].stage != ResearchStageKind::ExitRatchetFinalists
        || report.stages[2].stage != ResearchStageKind::EntryExitGridCombinations
        || report.stages[3].stage != ResearchStageKind::FullWindowSelection
    {
        return Err("refusing to persist incomplete staged research report".into());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("creating report directory failed: {error}"))?;
    }
    let bytes = serde_json::to_vec(report)
        .map_err(|error| format!("serializing report failed: {error}"))?;
    fs::write(path, bytes).map_err(|error| format!("writing report failed: {error}"))
}

fn entry_only_pool(
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    base: AlternativeGridParams,
    seed: u64,
    previous_winner: Option<&AlternativeGridParams>,
) -> Result<Vec<(AlternativeGridParams, Vec<String>)>, String> {
    let sampled = sample_randomized_candidates(
        RandomizedResearchConfig {
            seed,
            candidate_count: config.candidates_per_stage,
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        },
        bounds,
    )?;
    let mut seen = HashSet::new();
    let mut pool = Vec::new();
    if let Some(winner) = previous_winner {
        for entries in seed_entry_mutations(&winner.entries, bounds) {
            let params = AlternativeGridParams {
                entries,
                allocation: winner.allocation,
                ..base.clone()
            };
            let key = serde_json::to_string(&(params.entries.clone(), params.allocation))
                .map_err(|error| error.to_string())?;
            if seen.insert(key) {
                pool.push((params, Vec::new()));
            }
        }
    }
    for candidate in sampled {
        let params = AlternativeGridParams {
            entries: candidate.entries.clone(),
            allocation: candidate.allocation,
            ..base.clone()
        };
        let key = serde_json::to_string(&(params.entries.clone(), params.allocation))
            .map_err(|error| error.to_string())?;
        if seen.insert(key) {
            pool.push((params, Vec::new()));
        }
    }
    if pool.is_empty() {
        return Err("entry stage produced no valid candidates".into());
    }
    Ok(pool)
}

fn seed_entry_mutations(
    entries: &[crate::alternative_grid::AlternativeEntry],
    bounds: RandomizedResearchBounds,
) -> Vec<Vec<crate::alternative_grid::AlternativeEntry>> {
    use crate::alternative_grid::AlternativeEntry;

    let mut variants = vec![entries.to_vec()];
    let Some(entry) = entries.first().copied() else {
        return variants;
    };
    match entry {
        AlternativeEntry::Breakout {
            lookback,
            buffer_pct,
        } => {
            for delta in [-2_isize, 2] {
                let lb = (lookback as isize + delta).clamp(
                    bounds.breakout_lookback.0 as isize,
                    bounds.breakout_lookback.1 as isize,
                ) as usize;
                variants.push(vec![AlternativeEntry::Breakout {
                    lookback: lb,
                    buffer_pct,
                }]);
            }
            for factor in [0.85_f64, 1.15] {
                let buf = (buffer_pct * factor)
                    .clamp(bounds.breakout_buffer_pct.0, bounds.breakout_buffer_pct.1);
                variants.push(vec![AlternativeEntry::Breakout {
                    lookback,
                    buffer_pct: buf,
                }]);
            }
        }
        AlternativeEntry::EmaSlope {
            ema_period,
            slope_bars,
            min_slope_pct,
        } => {
            for delta in [-3_isize, 3] {
                let ep = (ema_period as isize + delta).clamp(
                    bounds.slope_ema_period.0 as isize,
                    bounds.slope_ema_period.1 as isize,
                ) as usize;
                variants.push(vec![AlternativeEntry::EmaSlope {
                    ema_period: ep,
                    slope_bars,
                    min_slope_pct,
                }]);
            }
        }
        AlternativeEntry::VolatilityExpansion {
            atr_period,
            min_range_atr,
            min_close_change_pct,
        } => {
            for delta in [-2_isize, 2] {
                let ap = (atr_period as isize + delta)
                    .clamp(bounds.atr_period.0 as isize, bounds.atr_period.1 as isize)
                    as usize;
                variants.push(vec![AlternativeEntry::VolatilityExpansion {
                    atr_period: ap,
                    min_range_atr,
                    min_close_change_pct,
                }]);
            }
        }
        AlternativeEntry::CustomExpression {
            fast_period,
            slow_period,
            atr_period,
            threshold,
        } => {
            for delta in [-2_isize, 2] {
                let ap = (atr_period as isize + delta)
                    .clamp(bounds.atr_period.0 as isize, bounds.atr_period.1 as isize)
                    as usize;
                variants.push(vec![AlternativeEntry::CustomExpression {
                    fast_period,
                    slow_period,
                    atr_period: ap,
                    threshold,
                }]);
            }
        }
        AlternativeEntry::RsiPullback { period, oversold } => {
            for delta in [-2_isize, 2] {
                let p = (period as isize + delta).clamp(7, 21) as usize;
                variants.push(vec![AlternativeEntry::RsiPullback {
                    period: p,
                    oversold,
                }]);
            }
        }
        AlternativeEntry::BollingerReclaim { period, std_mult } => {
            for delta in [-2_isize, 2] {
                let p = (period as isize + delta).clamp(14, 30) as usize;
                variants.push(vec![AlternativeEntry::BollingerReclaim {
                    period: p,
                    std_mult,
                }]);
            }
        }
        AlternativeEntry::KeltnerReclaim { period, atr_mult } => {
            for delta in [-2_isize, 2] {
                let p = (period as isize + delta).clamp(14, 30) as usize;
                variants.push(vec![AlternativeEntry::KeltnerReclaim {
                    period: p,
                    atr_mult,
                }]);
            }
        }
        AlternativeEntry::SupertrendFlip {
            atr_period,
            multiplier,
        } => {
            for delta in [-2_isize, 2] {
                let ap = (atr_period as isize + delta).clamp(7, 21) as usize;
                variants.push(vec![AlternativeEntry::SupertrendFlip {
                    atr_period: ap,
                    multiplier,
                }]);
            }
        }
        AlternativeEntry::AdxTrend { period, min_adx } => {
            for delta in [-2_isize, 2] {
                let p = (period as isize + delta).clamp(10, 21) as usize;
                variants.push(vec![AlternativeEntry::AdxTrend { period: p, min_adx }]);
            }
        }
        AlternativeEntry::MacdCross { fast, slow, signal } => {
            for delta in [-1_isize, 1] {
                let f = (fast as isize + delta).clamp(8, 14) as usize;
                variants.push(vec![AlternativeEntry::MacdCross {
                    fast: f,
                    slow,
                    signal,
                }]);
            }
        }
        AlternativeEntry::VwapReclaim { min_volume_mult } => {
            for factor in [0.85_f64, 1.15] {
                let m = (min_volume_mult * factor).clamp(0.8, 2.0);
                variants.push(vec![AlternativeEntry::VwapReclaim { min_volume_mult: m }]);
            }
        }
        AlternativeEntry::ObvBreakout { lookback } => {
            for delta in [-4_isize, 4] {
                let lb = (lookback as isize + delta).clamp(12, 48) as usize;
                variants.push(vec![AlternativeEntry::ObvBreakout { lookback: lb }]);
            }
        }
        AlternativeEntry::SfpSweep {
            lookback,
            min_vol_mult,
        } => {
            for delta in [-4_isize, 4] {
                let lb = (lookback as isize + delta).clamp(10, 30) as usize;
                variants.push(vec![AlternativeEntry::SfpSweep {
                    lookback: lb,
                    min_vol_mult,
                }]);
            }
        }
        AlternativeEntry::ChoppinessBreakout {
            period,
            max_chop,
            lookback,
        } => {
            for delta in [-3_isize, 3] {
                let lb = (lookback as isize + delta).clamp(10, 30) as usize;
                variants.push(vec![AlternativeEntry::ChoppinessBreakout {
                    period,
                    max_chop,
                    lookback: lb,
                }]);
            }
        }
        AlternativeEntry::IchimokuBreakout {
            conversion,
            base,
            span_b,
        } => {
            for delta in [-2_isize, 2] {
                let c = (conversion as isize + delta).clamp(7, 12) as usize;
                variants.push(vec![AlternativeEntry::IchimokuBreakout {
                    conversion: c,
                    base,
                    span_b,
                }]);
            }
        }
        AlternativeEntry::PivotReclaim { min_vol_mult } => {
            for factor in [0.85_f64, 1.15] {
                let m = (min_vol_mult * factor).clamp(0.8, 2.0);
                variants.push(vec![AlternativeEntry::PivotReclaim { min_vol_mult: m }]);
            }
        }
        AlternativeEntry::MfiReclaim { period, oversold } => {
            for delta in [-4.0_f64, 4.0] {
                let o = (oversold + delta).clamp(20.0, 35.0);
                variants.push(vec![AlternativeEntry::MfiReclaim {
                    period,
                    oversold: o,
                }]);
            }
        }
        AlternativeEntry::StochRsiPop { period, threshold } => {
            for delta in [-4.0_f64, 4.0] {
                let t = (threshold + delta).clamp(15.0, 30.0);
                variants.push(vec![AlternativeEntry::StochRsiPop {
                    period,
                    threshold: t,
                }]);
            }
        }
        AlternativeEntry::CciReclaim { period, threshold } => {
            for delta in [-10.0_f64, 10.0] {
                let t = (threshold + delta).clamp(-120.0, -80.0);
                variants.push(vec![AlternativeEntry::CciReclaim {
                    period,
                    threshold: t,
                }]);
            }
        }
        AlternativeEntry::EfficiencyBreakout {
            period,
            min_efficiency,
        } => {
            for delta in [-0.08_f64, 0.08] {
                let e = (min_efficiency + delta).clamp(0.35, 0.7);
                variants.push(vec![AlternativeEntry::EfficiencyBreakout {
                    period,
                    min_efficiency: e,
                }]);
            }
        }
        AlternativeEntry::EmaCross { .. } => {}
    }
    variants
}

fn seed_exit_grid_mutations(
    winner: &AlternativeGridParams,
    bounds: RandomizedResearchBounds,
) -> Vec<AlternativeGridParams> {
    let mut variants = vec![winner.clone()];
    for delta in [-1_isize, 1] {
        let mut mutated = winner.clone();
        mutated.levels = (winner.levels as isize + delta)
            .clamp(bounds.grid_levels.0 as isize, bounds.grid_levels.1 as isize)
            as usize;
        if mutated.validate_for_promotion().is_ok() {
            variants.push(mutated);
        }
    }
    for delta in [-2_isize, 2] {
        let mut mutated = winner.clone();
        mutated.safety_ema_fast = (winner.safety_ema_fast as isize + delta)
            .clamp(bounds.ema_fast.0 as isize, bounds.ema_fast.1 as isize)
            as usize;
        mutated.safety_ema_slow = (winner.safety_ema_slow as isize + delta)
            .clamp(bounds.ema_slow.0 as isize, bounds.ema_slow.1 as isize)
            as usize;
        if mutated.validate_for_promotion().is_ok() {
            variants.push(mutated);
        }
    }
    variants
}

#[allow(clippy::too_many_arguments)]
fn evaluate_stage(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    stage: ResearchStageKind,
    stage_seed: u64,
    parent_stage_ids: Vec<String>,
    candidates: Vec<(AlternativeGridParams, Vec<String>)>,
    score_start: usize,
    score_end: usize,
    affinity: Option<&crate::jepa::RegimeStrategyAffinity>,
) -> Result<ResearchStageReport, String> {
    evaluate_stage_with_parents(
        symbol,
        candles,
        config,
        bounds,
        stage,
        stage_seed,
        parent_stage_ids,
        candidates,
        score_start,
        score_end,
        true,
        affinity,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_stage_with_parents(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    stage: ResearchStageKind,
    stage_seed: u64,
    parent_stage_ids: Vec<String>,
    candidates: Vec<(AlternativeGridParams, Vec<String>)>,
    score_start: usize,
    score_end: usize,
    select_finalists: bool,
    affinity: Option<&crate::jepa::RegimeStrategyAffinity>,
) -> Result<ResearchStageReport, String> {
    let stage_started = std::time::Instant::now();
    // Staged research is intentionally background work.  On macOS this QoS
    // class lets the scheduler prefer efficiency cores and prevents a long
    // research test from competing with the interactive/paper-trading paths.
    crate::governor::apply_cooling_qos();
    let stage_id = format!("stage-{}-{:016x}", stage.label(), stage_seed);
    let requested = candidates.len();
    let candidate_pairs: HashSet<String> = candidates
        .iter()
        .map(|(_, parents)| serde_json::to_string(parents).expect("parents are serializable"))
        .collect();
    let theoretical_combinations = candidate_pairs.len();
    let strategy_spec_hash = spec_hash(symbol, candles, &config, &bounds);
    // Candidate replays are independent. Use only the governor-approved
    // background worker count, then restore generation order so evidence and
    // finalist selection remain deterministic across runs.
    let worker_count = crate::governor::preferred_research_workers()
        .min(requested)
        .max(1);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut buckets = (0..worker_count)
            .map(|_| Vec::<(usize, AlternativeGridParams, Vec<String>)>::new())
            .collect::<Vec<_>>();
        for (index, (params, parents)) in candidates.into_iter().enumerate() {
            buckets[index % worker_count].push((index, params, parents));
        }
        for bucket in buckets {
            let tx = tx.clone();
            let stage_id = stage_id.clone();
            let strategy_spec_hash = strategy_spec_hash.clone();
            scope.spawn(move || {
                for (index, params, parent_candidate_ids) in bucket {
                    let report = crate::canonical::replay(
                        symbol,
                        candles,
                        crate::canonical::StrategySpec::AlternativeGrid(params.clone()),
                        config.capital,
                        config.allocation,
                        config.slippage_bps,
                        config.commission,
                        crate::canonical::ReplayRange {
                            score_start,
                            score_end,
                            activation_ts: None,
                        },
                    )
                    .map(|output| StagedCandidateReport {
                        candidate_id: candidate_id(
                            &stage_id,
                            index,
                            params.clone(),
                            &parent_candidate_ids,
                        ),
                        parent_candidate_ids,
                        params,
                        result: output.result,
                        robustness_result: None,
                        selected_as_finalist: false,
                        jepa_risk_score: None,
                        jepa_risk_directive: None,
                        generation_seed: stage_seed,
                        strategy_spec_hash: strategy_spec_hash.clone(),
                        family: match stage {
                            ResearchStageKind::EntryFinalists => CandidateFamily::EntryOnly,
                            ResearchStageKind::ExitRatchetFinalists => CandidateFamily::ExitOnly,
                            ResearchStageKind::EntryExitGridCombinations
                            | ResearchStageKind::FullWindowSelection => CandidateFamily::Combined,
                        },
                    });
                    let _ = tx.send((index, report));
                }
            });
        }
    });
    drop(tx);
    let mut ordered = (0..requested)
        .map(|_| None)
        .collect::<Vec<Option<Result<StagedCandidateReport, String>>>>();
    for (index, report) in rx {
        ordered[index] = Some(report);
    }
    let mut evaluated = Vec::with_capacity(requested);
    for report in ordered {
        evaluated
            .push(report.ok_or_else(|| "staged replay worker returned no result".to_string())??);
    }
    let finalist_ids = if select_finalists {
        let (bar_regimes, observed_regimes_count) =
            compute_window_bar_regimes(candles, score_start, score_end);
        let window_regime = jepa_risk_profile(&candles[..score_end.min(candles.len())], None)
            .map(|(_, regime, _)| regime)
            .unwrap_or(JepaRegime::Unknown);
        select_stage_finalists_with_regimes_and_affinity(
            stage,
            &mut evaluated,
            config.finalists_per_stage,
            &bar_regimes,
            observed_regimes_count,
            window_regime,
            affinity,
        )
    } else {
        Vec::new()
    };
    let elapsed_ms = stage_started.elapsed().as_millis();
    tracing::info!(
        stage = stage.label(),
        candidates = evaluated.len(),
        elapsed_ms,
        "staged research stage complete"
    );
    Ok(ResearchStageReport {
        stage_id,
        stage,
        stage_seed,
        parent_stage_ids,
        score_start,
        score_end,
        candidates_requested: requested,
        candidates_generated: requested,
        candidates_evaluated: evaluated.len(),
        elapsed_ms,
        unique_candidates: evaluated
            .iter()
            .map(|candidate| {
                serde_json::to_string(&candidate.params).expect("params are serializable")
            })
            .collect::<HashSet<_>>()
            .len(),
        theoretical_combinations,
        covered_combinations: candidate_pairs.len(),
        search_space_cardinality: "continuous_f64_bounds".into(),
        search_exhausted: false,
        attempt_limit: requested,
        finalist_ids,
        bounds,
        candidates: evaluated,
    })
}

/// Keep every stage within its declared replay budget. Some stages fan out
/// from finalists (for example, exit candidates per entry finalist); allowing
/// that fan-out to bypass `candidates_per_stage` can make a research cycle
/// unexpectedly unbounded.
fn bounded_stage_pool<T>(mut candidates: Vec<T>, budget: usize) -> Vec<T> {
    candidates.truncate(budget);
    candidates
}

#[cfg_attr(not(test), allow(dead_code))]
fn select_stage_finalists(
    stage: ResearchStageKind,
    evaluated: &mut [StagedCandidateReport],
    limit: usize,
) -> Vec<String> {
    select_stage_finalists_with_regimes(stage, evaluated, limit, &HashMap::new(), 0)
}

fn select_stage_finalists_with_regimes(
    stage: ResearchStageKind,
    evaluated: &mut [StagedCandidateReport],
    limit: usize,
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
) -> Vec<String> {
    select_stage_finalists_with_regimes_and_affinity(
        stage,
        evaluated,
        limit,
        bar_regimes,
        observed_regimes_count,
        JepaRegime::Unknown,
        None,
    )
}

fn select_stage_finalists_with_regimes_and_affinity(
    stage: ResearchStageKind,
    evaluated: &mut [StagedCandidateReport],
    limit: usize,
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
    window_regime: JepaRegime,
    affinity: Option<&crate::jepa::RegimeStrategyAffinity>,
) -> Vec<String> {
    let exploratory = matches!(
        stage,
        ResearchStageKind::EntryFinalists | ResearchStageKind::ExitRatchetFinalists
    );
    evaluated.sort_by(|left, right| {
        if exploratory {
            rank_with_regimes_and_affinity(
                left,
                right,
                bar_regimes,
                observed_regimes_count,
                window_regime,
                affinity,
            )
        } else {
            qualifies(right).cmp(&qualifies(left)).then_with(|| {
                rank_with_regimes_and_affinity(
                    left,
                    right,
                    bar_regimes,
                    observed_regimes_count,
                    window_regime,
                    affinity,
                )
            })
        }
    });
    let mut selected = Vec::with_capacity(limit);
    if stage == ResearchStageKind::EntryFinalists {
        let mut families = HashSet::new();
        for candidate in evaluated.iter_mut() {
            let family = entry_scenario_family(&candidate.params);
            if (exploratory || qualifies(candidate))
                && families.insert(family)
                && selected.len() < limit
            {
                candidate.selected_as_finalist = true;
                selected.push(candidate.candidate_id.clone());
            }
        }
    }
    for candidate in evaluated.iter_mut() {
        if selected.len() >= limit || selected.iter().any(|id| id == &candidate.candidate_id) {
            continue;
        }
        if !exploratory && !qualifies(candidate) {
            continue;
        }
        candidate.selected_as_finalist = true;
        selected.push(candidate.candidate_id.clone());
    }
    selected
}

fn entry_scenario_family(params: &AlternativeGridParams) -> &'static str {
    match params.entries.first() {
        Some(AlternativeEntry::Breakout { .. }) => "breakout",
        Some(AlternativeEntry::EmaSlope { .. }) => "ema_slope",
        Some(AlternativeEntry::VolatilityExpansion { .. }) => "volatility_expansion",
        Some(AlternativeEntry::CustomExpression { .. }) => "custom_expression",
        Some(AlternativeEntry::RsiPullback { .. }) => "rsi_pullback",
        Some(AlternativeEntry::BollingerReclaim { .. }) => "bollinger_reclaim",
        Some(AlternativeEntry::KeltnerReclaim { .. }) => "keltner_reclaim",
        Some(AlternativeEntry::SupertrendFlip { .. }) => "supertrend_flip",
        Some(AlternativeEntry::AdxTrend { .. }) => "adx_trend",
        Some(AlternativeEntry::MacdCross { .. }) => "macd_cross",
        Some(AlternativeEntry::VwapReclaim { .. }) => "vwap_reclaim",
        Some(AlternativeEntry::ObvBreakout { .. }) => "obv_breakout",
        Some(AlternativeEntry::SfpSweep { .. }) => "sfp_sweep",
        Some(AlternativeEntry::ChoppinessBreakout { .. }) => "choppiness_breakout",
        Some(AlternativeEntry::IchimokuBreakout { .. }) => "ichimoku_breakout",
        Some(AlternativeEntry::PivotReclaim { .. }) => "pivot_reclaim",
        Some(AlternativeEntry::MfiReclaim { .. }) => "mfi_reclaim",
        Some(AlternativeEntry::StochRsiPop { .. }) => "stoch_rsi_pop",
        Some(AlternativeEntry::CciReclaim { .. }) => "cci_reclaim",
        Some(AlternativeEntry::EfficiencyBreakout { .. }) => "efficiency_breakout",
        Some(AlternativeEntry::EmaCross { .. }) => "ema_cross",
        None => "empty",
    }
}

fn exit_scenario_family(params: &AlternativeGridParams) -> &'static str {
    match params.exits.first() {
        Some(crate::alternative_grid::GridExitFamily::Ladder) => "ladder",
        Some(crate::alternative_grid::GridExitFamily::AtrTrailing { .. }) => "atr_trailing",
        Some(crate::alternative_grid::GridExitFamily::TimedProfit { .. }) => "timed_profit",
        Some(crate::alternative_grid::GridExitFamily::Ratchet { .. }) => "ratchet",
        Some(_) => "other",
        None => "empty",
    }
}

const JEPA_REGIME_AFFINITY_FILE: &str = "jepa_regime_affinity.json";

pub fn load_regime_affinity(
    config_root: &Path,
) -> Result<crate::jepa::RegimeStrategyAffinity, String> {
    let path = config_root.join(JEPA_REGIME_AFFINITY_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(crate::jepa::RegimeStrategyAffinity::default());
        }
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "malformed regime affinity config {}: {error}",
            path.display()
        )
    })
}

pub fn save_regime_affinity(
    config_root: &Path,
    affinity: &crate::jepa::RegimeStrategyAffinity,
) -> Result<(), String> {
    let path = config_root.join(JEPA_REGIME_AFFINITY_FILE);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(affinity)
        .map_err(|error| format!("failed to encode regime affinity: {error}"))?;
    std::fs::write(&path, json)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

fn qualifies(candidate: &StagedCandidateReport) -> bool {
    !candidate.result.contains_liquidation()
        && candidate.result.total_return_pct.is_finite()
        && candidate.result.total_return_pct > 0.0
        && candidate.result.max_drawdown.is_finite()
        && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT)
            .contains(&candidate.result.max_drawdown)
        && candidate.result.campaign_metrics().2.is_finite()
        && candidate.result.campaign_metrics().2 >= 1.0
}

#[cfg(test)]
fn rank_with_regimes(
    left: &StagedCandidateReport,
    right: &StagedCandidateReport,
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
) -> std::cmp::Ordering {
    rank_with_regimes_and_affinity(
        left,
        right,
        bar_regimes,
        observed_regimes_count,
        JepaRegime::Unknown,
        None,
    )
}

fn rank_with_regimes_and_affinity(
    left: &StagedCandidateReport,
    right: &StagedCandidateReport,
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
    window_regime: JepaRegime,
    affinity: Option<&crate::jepa::RegimeStrategyAffinity>,
) -> std::cmp::Ordering {
    let boost = |candidate: &StagedCandidateReport| -> f64 {
        affinity
            .map(|aff| {
                (aff.score(window_regime, entry_scenario_family(&candidate.params))
                    + aff.score(window_regime, exit_scenario_family(&candidate.params)))
                .clamp(-2.0, 2.0)
            })
            .unwrap_or(0.0)
    };
    qualifies(right)
        .cmp(&qualifies(left))
        .then_with(|| {
            // Profit improvement is the primary research objective once hard
            // safety is satisfied. Evidence breadth remains a soft tie-break
            // so sparse markets are not rejected merely for low opportunity.
            right
                .result
                .total_return_pct
                .total_cmp(&left.result.total_return_pct)
        })
        .then_with(|| {
            let right_score =
                research_score_with_regimes(&right.result, bar_regimes, observed_regimes_count)
                    + boost(right);
            let left_score =
                research_score_with_regimes(&left.result, bar_regimes, observed_regimes_count)
                    + boost(left);
            right_score.total_cmp(&left_score)
        })
        .then_with(|| {
            right
                .result
                .profit_factor
                .total_cmp(&left.result.profit_factor)
        })
        .then_with(|| {
            left.result
                .max_drawdown
                .total_cmp(&right.result.max_drawdown)
        })
        .then_with(|| left.candidate_id.cmp(&right.candidate_id))
}

fn parse_trade_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(ts) = trimmed.parse::<i64>() {
        return Some(ts);
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Precompute causal JEPA regimes for each bar in `candles[score_start..score_end]`.
///
/// Returns `(bar_regimes, observed_regimes_count)` where `Unknown` regimes are
/// excluded from both the map and the observed-regime count.
fn compute_window_bar_regimes(
    candles: &[Bar],
    score_start: usize,
    score_end: usize,
) -> (HashMap<i64, JepaRegime>, usize) {
    let end = score_end.min(candles.len());
    let mut bar_regimes = HashMap::new();
    let mut observed_regimes = HashSet::new();
    for idx in score_start..end {
        if let Some(features) = features_at(candles, idx)
            && features.regime != JepaRegime::Unknown
        {
            bar_regimes.insert(candles[idx].ts, features.regime);
            observed_regimes.insert(features.regime);
        }
    }
    (bar_regimes, observed_regimes.len())
}

/// Score how broadly a candidate's entry campaigns span the observed JEPA
/// regimes in the scored window, in `[0.0, 1.0]`.
///
/// Deduplicates campaign entries by `(entry_time, entry_price.to_bits())`,
/// looks up each entry's `JepaRegime` in `bar_regimes` (ignoring `Unknown`),
/// and returns `traded_regimes.len() as f64 / observed_regimes_count as f64`.
/// Returns `0.0` if `trades` is empty or `observed_regimes_count == 0`.
fn regime_dispersion_score(
    trades: &[crate::model::Trade],
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
) -> f64 {
    if trades.is_empty() || observed_regimes_count == 0 {
        return 0.0;
    }
    let mut seen_campaigns: Vec<(&str, u64)> = Vec::new();
    let mut traded_regimes = HashSet::new();

    for trade in trades {
        let key = (trade.entry_time.as_str(), trade.entry_price.to_bits());
        if seen_campaigns.contains(&key) {
            continue;
        }
        seen_campaigns.push(key);

        let Some(ts) = parse_trade_timestamp(&trade.entry_time) else {
            continue;
        };
        if let Some(&regime) = bar_regimes.get(&ts)
            && regime != JepaRegime::Unknown
        {
            traded_regimes.insert(regime);
        }
    }

    traded_regimes.len() as f64 / observed_regimes_count as f64
}

/// Ranking-only score. Promotion remains governed by the hard gates in the
/// staged backtester; this score only prefers evidence that is less fragile.
/// Campaign breadth is a confidence adjustment only; it is never a hard gate.
#[cfg_attr(not(test), allow(dead_code))]
fn research_score(result: &BacktestResult) -> f64 {
    research_score_with_regimes(result, &HashMap::new(), 0)
}

fn research_score_with_regimes(
    result: &BacktestResult,
    bar_regimes: &HashMap<i64, JepaRegime>,
    observed_regimes_count: usize,
) -> f64 {
    if !result.total_return_pct.is_finite() || !result.max_drawdown.is_finite() {
        return f64::NEG_INFINITY;
    }
    let campaigns = result.entry_campaign_count() as f64;
    let confidence = (campaigns / 20.0).clamp(0.0, 1.0).sqrt();
    let weak_evidence_penalty = ((20.0 - campaigns).max(0.0) / 20.0) * 2.0;
    let drawdown_penalty = result.max_drawdown.max(0.0) * 1.25;
    let profit_factor_quality = if result.profit_factor.is_finite() {
        (result.profit_factor.clamp(0.0, 5.0) - 1.0).max(0.0) * 1.5
    } else {
        0.0
    };
    let calmar_bonus = if result.total_return_pct > 0.0 {
        (result.total_return_pct / result.max_drawdown.max(1.0)).min(10.0) * 0.5
    } else {
        0.0
    };
    let win_rate_frac = if result.win_rate.is_finite() {
        result.win_rate.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let win_rate_bonus = if result.total_return_pct > 0.0 {
        result.total_return_pct * win_rate_frac * 0.25 + win_rate_frac * 5.0 * confidence
    } else {
        win_rate_frac * 2.0 * confidence
    };
    let dispersion_bonus =
        regime_dispersion_score(&result.trades, bar_regimes, observed_regimes_count) * 1.5;
    // Soft goal (not a hard gate): reward crossing >= 50% return while still
    // allowing < 50% candidates to promote when they are the best available.
    let profit_target_bonus = if result.total_return_pct >= 50.0 {
        15.0 * confidence + ((result.total_return_pct - 50.0).min(50.0) * 0.25)
    } else {
        0.0
    };
    result.total_return_pct * confidence
        + win_rate_bonus
        + profit_target_bonus
        + calmar_bonus
        + profit_factor_quality
        - drawdown_penalty
        - weak_evidence_penalty
        + dispersion_bonus
}

fn finalist_candidates(stage: &ResearchStageReport) -> Vec<&StagedCandidateReport> {
    stage
        .candidates
        .iter()
        .filter(|candidate| candidate.selected_as_finalist)
        .collect()
}

#[derive(Clone)]
struct RefinementVariant {
    kind: RefinementVariantKind,
    family: CandidateFamily,
    params: AlternativeGridParams,
}

#[derive(Clone, Copy)]
enum RefinementVariantKind {
    Allocation,
    LadderExit,
    AtrTrailingExit,
    TimedProfitExit,
    RatchetExit,
    MultiExit,
    FewerLevels,
    WidenGridPrimary,
    WidenGridSecondary,
    SafetyEma,
    AtrBandEntry,
}

fn regime_variant_priority(regime: crate::jepa::JepaRegime, kind: RefinementVariantKind) -> usize {
    use crate::jepa::JepaRegime;
    use RefinementVariantKind as K;
    match regime {
        JepaRegime::Expansion => match kind {
            K::WidenGridPrimary => 0,
            K::WidenGridSecondary => 1,
            K::AtrBandEntry => 2,
            K::AtrTrailingExit => 3,
            K::MultiExit => 4,
            K::SafetyEma => 5,
            K::Allocation => 6,
            K::FewerLevels => 7,
            K::RatchetExit => 8,
            K::LadderExit => 9,
            K::TimedProfitExit => 10,
        },
        JepaRegime::Compression => match kind {
            K::RatchetExit => 0,
            K::AtrTrailingExit => 1,
            K::TimedProfitExit => 2,
            K::LadderExit => 3,
            K::Allocation => 4,
            K::FewerLevels => 5,
            K::SafetyEma => 6,
            K::MultiExit => 7,
            K::AtrBandEntry => 8,
            K::WidenGridPrimary => 9,
            K::WidenGridSecondary => 10,
        },
        JepaRegime::Trend => match kind {
            K::AtrTrailingExit => 0,
            K::RatchetExit => 1,
            K::MultiExit => 2,
            K::Allocation => 3,
            K::WidenGridPrimary => 4,
            K::WidenGridSecondary => 5,
            K::AtrBandEntry => 6,
            K::LadderExit => 7,
            K::TimedProfitExit => 8,
            K::FewerLevels => 9,
            K::SafetyEma => 10,
        },
        JepaRegime::Chop | JepaRegime::Unknown => match kind {
            K::Allocation => 0,
            K::LadderExit => 1,
            K::AtrTrailingExit => 2,
            K::TimedProfitExit => 3,
            K::RatchetExit => 4,
            K::MultiExit => 5,
            K::FewerLevels => 6,
            K::WidenGridPrimary => 7,
            K::WidenGridSecondary => 8,
            K::SafetyEma => 9,
            K::AtrBandEntry => 10,
        },
    }
}

fn build_regime_ordered_variants(
    p: &AlternativeGridParams,
    default_allocation: f64,
    risk_intensity: f64,
    regime: crate::jepa::JepaRegime,
) -> Vec<(AlternativeGridParams, CandidateFamily)> {
    let allocation_factor = 0.85 - (0.10 * risk_intensity);
    let spacing_factor = 1.15 + (0.35 * risk_intensity);
    let mut variants = Vec::with_capacity(MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT);
    // 1: smaller allocation reduces peak exposure without changing signals.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::Allocation,
        family: CandidateFamily::Custom,
        params: AlternativeGridParams {
            allocation: Some(p.allocation.unwrap_or(default_allocation) * allocation_factor),
            ..p.clone()
        },
    });
    // 7-10: deterministic exit-only alternatives.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::LadderExit,
        family: CandidateFamily::ExitOnly,
        params: AlternativeGridParams {
            exits: crate::alternative_grid::canonical_exit_stack(&[
                crate::alternative_grid::GridExitFamily::Ladder,
            ]),
            ..p.clone()
        },
    });
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::AtrTrailingExit,
        family: CandidateFamily::ExitOnly,
        params: AlternativeGridParams {
            exits: crate::alternative_grid::canonical_exit_stack(&[
                crate::alternative_grid::GridExitFamily::AtrTrailing {
                    atr_period: 14,
                    multiplier: 2.0,
                },
            ]),
            ..p.clone()
        },
    });
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::TimedProfitExit,
        family: CandidateFamily::ExitOnly,
        params: AlternativeGridParams {
            exits: crate::alternative_grid::canonical_exit_stack(&[
                crate::alternative_grid::GridExitFamily::TimedProfit {
                    max_hold_bars: 24,
                    min_profit_pct: 0.001,
                },
            ]),
            ..p.clone()
        },
    });
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::RatchetExit,
        family: CandidateFamily::ExitOnly,
        params: AlternativeGridParams {
            exits: crate::alternative_grid::canonical_exit_stack(&[
                crate::alternative_grid::GridExitFamily::Ratchet {
                    activation_pct: 0.002,
                    step: 0.001,
                    offset: 0.001,
                    atr_period: 14,
                    mode: crate::alternative_grid::RatchetMode::Percentage,
                    cross_down_override:
                        crate::alternative_grid::CrossDownOverride::FirstStopTranche,
                },
            ]),
            ..p.clone()
        },
    });
    // 11: the maximum five-family stack: four selected exits plus EMA.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::MultiExit,
        family: CandidateFamily::ExitOnly,
        params: AlternativeGridParams {
            exits: crate::alternative_grid::canonical_exit_stack(&[
                crate::alternative_grid::GridExitFamily::Ladder,
                crate::alternative_grid::GridExitFamily::AtrTrailing {
                    atr_period: 14,
                    multiplier: 2.0,
                },
                crate::alternative_grid::GridExitFamily::TimedProfit {
                    max_hold_bars: 24,
                    min_profit_pct: 0.001,
                },
                crate::alternative_grid::GridExitFamily::Ratchet {
                    activation_pct: 0.002,
                    step: 0.001,
                    offset: 0.001,
                    atr_period: 14,
                    mode: crate::alternative_grid::RatchetMode::Percentage,
                    cross_down_override:
                        crate::alternative_grid::CrossDownOverride::FirstStopTranche,
                },
            ]),
            ..p.clone()
        },
    });
    // 2: fewer levels reduce stacked exposure during adverse moves.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::FewerLevels,
        family: CandidateFamily::Custom,
        params: AlternativeGridParams {
            levels: p.levels.saturating_sub(1).max(1),
            ..p.clone()
        },
    });
    // 3/4: wider spacing reduces clustered fills in a drawdown.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::WidenGridPrimary,
        family: CandidateFamily::Custom,
        params: widen_grid(p, spacing_factor),
    });
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::WidenGridSecondary,
        family: CandidateFamily::Custom,
        params: widen_grid(p, spacing_factor + 0.25),
    });
    // 5: responsive safety exit within the user-required bounds.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::SafetyEma,
        family: CandidateFamily::Custom,
        params: AlternativeGridParams {
            safety_ema_fast: 2,
            safety_ema_slow: 14,
            ..p.clone()
        },
    });
    // 6: require a causal ATR band before opening a grid.
    variants.push(RefinementVariant {
        kind: RefinementVariantKind::AtrBandEntry,
        family: CandidateFamily::EntryOnly,
        params: AlternativeGridParams {
            activation: crate::alternative_grid::GridActivation::AtrBand {
                atr_period: 14,
                min_atr_pct: 0.0005,
                max_atr_pct: 0.02,
            },
            ..p.clone()
        },
    });
    variants.sort_by_key(|variant| regime_variant_priority(regime, variant.kind));
    variants
        .into_iter()
        .map(|variant| (variant.params, variant.family))
        .collect()
}

/// Mutate profitable complete combinations. The bounded variants cover entry,
/// exit, exposure/grid, and multi-exit dimensions while retaining canonical
/// validity and the mandatory EMA safety exit.
fn risk_refinements(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    stage: &ResearchStageReport,
) -> Result<Vec<StagedCandidateReport>, String> {
    risk_refinements_with_config_root(symbol, candles, config, stage, None)
}

fn risk_refinements_with_config_root(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    stage: &ResearchStageReport,
    config_root: Option<&Path>,
) -> Result<Vec<StagedCandidateReport>, String> {
    let (jepa_risk_score, regime, neural_capability_used) =
        jepa_risk_profile(candles, config_root)?;
    let mut parents: Vec<&StagedCandidateReport> = stage
        .candidates
        .iter()
        .filter(|candidate| {
            risk_refinement_eligible(
                candidate.result.total_return_pct,
                candidate.result.max_drawdown,
            )
        })
        .collect();
    parents.sort_by(|left, right| {
        right
            .result
            .total_return_pct
            .total_cmp(&left.result.total_return_pct)
            .then_with(|| left.candidate_id.cmp(&right.candidate_id))
    });
    parents.truncate(MAX_RISK_REFINEMENT_PARENTS);

    let mut seen: HashSet<String> = stage
        .candidates
        .iter()
        .filter_map(|candidate| serde_json::to_string(&candidate.params).ok())
        .collect();
    let mut offspring = Vec::new();
    for parent in parents {
        let p = &parent.params;
        // JEPA's causal adverse-move/uncertainty score controls mutation
        // intensity, while regime provides a non-gating advisory preference
        // over variant ordering. This is deterministic and computed only from
        // the completed research window; offspring are still never re-mutated.
        let risk_intensity = jepa_risk_score.clamp(0.0, 1.0);
        let variants = build_regime_ordered_variants(p, config.allocation, risk_intensity, regime);
        for (variant_index, (candidate, family)) in variants.into_iter().enumerate() {
            if offspring.len() >= MAX_RISK_REFINEMENT_OFFSPRING {
                break;
            }
            if candidate.validate_for_promotion().is_err() {
                continue;
            }
            let key = serde_json::to_string(&candidate).expect("candidate is serializable");
            if !seen.insert(key) {
                continue;
            }
            let result = crate::canonical::replay(
                symbol,
                candles,
                crate::canonical::StrategySpec::AlternativeGrid(candidate.clone()),
                config.capital,
                config.allocation,
                config.slippage_bps,
                config.commission,
                crate::canonical::ReplayRange {
                    score_start: stage.score_start,
                    score_end: stage.score_end,
                    activation_ts: None,
                },
            )?
            .result;
            let stressed_config = StagedResearchConfig {
                slippage_bps: config.slippage_bps * 2.0,
                commission: config.commission * 2.0,
                ..config
            };
            let robustness_result = crate::canonical::replay(
                symbol,
                candles,
                crate::canonical::StrategySpec::AlternativeGrid(candidate.clone()),
                stressed_config.capital,
                stressed_config.allocation,
                stressed_config.slippage_bps,
                stressed_config.commission,
                crate::canonical::ReplayRange {
                    score_start: stage.score_start,
                    score_end: stage.score_end,
                    activation_ts: None,
                },
            )?
            .result;
            // A refinement finalist must satisfy the same complete contract
            // as promotion in both replays.  Return/DD alone allowed
            // zero-trade, low-PF, and liquidated offspring to be surfaced as
            // finalists even though the canonical promotion gate rejected
            // them later.
            let selected = crate::optimizer::is_promotion_eligible(&result)
                && result.max_drawdown < parent.result.max_drawdown
                && crate::optimizer::is_promotion_eligible(&robustness_result);
            let parents = vec![parent.candidate_id.clone()];
            let id = format!(
                "{}:risk-refine-{}-{}",
                stage.stage_id, parent.candidate_id, variant_index
            );
            offspring.push(StagedCandidateReport {
                candidate_id: id,
                generation_seed: stage.stage_seed,
                strategy_spec_hash: spec_hash(symbol, candles, &config, &stage.bounds),
                parent_candidate_ids: parents,
                params: candidate,
                result,
                robustness_result: Some(robustness_result),
                selected_as_finalist: selected,
                jepa_risk_score: Some(jepa_risk_score),
                jepa_risk_directive: Some(JepaRiskDirective {
                    risk_score: jepa_risk_score,
                    regime,
                    neural_capability_used,
                }),
                family,
            });
        }
    }
    Ok(offspring)
}

fn risk_refinement_eligible(total_return_pct: f64, max_drawdown_pct: f64) -> bool {
    total_return_pct.is_finite()
        && total_return_pct > 0.0
        && max_drawdown_pct.is_finite()
        && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&max_drawdown_pct)
}

/// Return a bounded causal risk score in [0, 1]. JEPA observes only completed
/// candles and combines predicted adverse movement with forecast uncertainty.
pub fn jepa_risk_assessment(candles: &[Bar]) -> Result<f64, String> {
    jepa_risk_profile(candles, None).map(|(risk, _, _)| risk)
}

/// Return `(risk_score, regime, neural_capability_used)` for a completed candle
/// window, optionally blending in an offline causal neural capability record.
pub fn jepa_risk_profile(
    candles: &[Bar],
    config_root: Option<&Path>,
) -> Result<(f64, crate::jepa::JepaRegime, bool), String> {
    let mut state = crate::jepa::JepaState::default();
    let _ = crate::jepa::observe_completed_batch(&mut state, candles);
    if state.samples == 0 {
        return Err("JEPA could not build a causal completed-window assessment".into());
    }
    let forecast = crate::jepa::forecast(&state)
        .ok_or_else(|| "JEPA produced no causal forecast".to_string())?;
    let adverse = forecast
        .horizons
        .iter()
        .map(|horizon| horizon.expected_adverse_move.max(0.0))
        .sum::<f64>()
        / forecast.horizons.len() as f64;
    let deterministic_risk = (adverse + forecast.uncertainty).clamp(0.0, 1.0);
    let (risk_score, neural_capability_used) = if let Some(root) = config_root
        && let Some(last_ts) = candles.last().map(|bar| bar.ts)
        && let Some(record) = crate::neural_capability::load_latest_neural_capability(root, last_ts)
        && !record.capabilities.uncertainty.is_empty()
    {
        let mean_uncertainty = record.capabilities.uncertainty.iter().copied().sum::<f64>()
            / record.capabilities.uncertainty.len() as f64;
        let neural_risk = (mean_uncertainty
            + record.capabilities.counterfactual.drawdown.clamp(0.0, 1.0))
        .clamp(0.0, 1.0);
        (
            (0.65 * deterministic_risk + 0.35 * neural_risk).clamp(0.0, 1.0),
            true,
        )
    } else {
        (deterministic_risk, false)
    };
    Ok((risk_score, forecast.regime, neural_capability_used))
}

fn widen_grid(params: &AlternativeGridParams, factor: f64) -> AlternativeGridParams {
    use crate::alternative_grid::GridConstruction;
    let construction = match params.construction {
        GridConstruction::Percentage { spacing_pct } => GridConstruction::Percentage {
            spacing_pct: spacing_pct * factor,
        },
        GridConstruction::AtrSpaced {
            atr_period,
            multiplier,
        } => GridConstruction::AtrSpaced {
            atr_period,
            multiplier: multiplier * factor,
        },
        GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct,
            min_factor,
            max_factor,
        } => GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct: base_spacing_pct * factor,
            min_factor,
            max_factor,
        },
    };
    AlternativeGridParams {
        construction,
        ..params.clone()
    }
}

fn candidate_id(
    stage_id: &str,
    index: usize,
    params: AlternativeGridParams,
    parents: &[String],
) -> String {
    let payload =
        serde_json::to_vec(&(params, parents)).expect("research candidate is serializable");
    format!("{stage_id}:candidate-{index}-{:016x}", fnv1a64(&payload))
}

fn spec_hash(
    symbol: &str,
    candles: &[Bar],
    config: &StagedResearchConfig,
    bounds: &RandomizedResearchBounds,
) -> String {
    let payload = serde_json::json!({
        "version": DETERMINISTIC_JEPA_VERSION,
        "symbol": symbol,
        "candles": candle_data_hash(candles),
        "config": config,
        "bounds": bounds,
    });
    format!(
        "fnv1a64:{:016x}",
        fnv1a64(&serde_json::to_vec(&payload).expect("JSON is serializable"))
    )
}

fn deterministic_seed(
    symbol: &str,
    candles: &[Bar],
    config: &StagedResearchConfig,
    bounds: &RandomizedResearchBounds,
) -> u64 {
    // The caller supplies the auditable per-run seed.  The remaining inputs
    // are bound into `strategy_spec_hash`, so replaying the recorded seed
    // against a different window/config cannot masquerade as the same run.
    let _ = (symbol, candles, bounds);
    config.seed
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut bytes = Vec::with_capacity(candles.len() * 48);
    for bar in candles {
        bytes.extend_from_slice(&bar.ts.to_le_bytes());
        for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
            bytes.extend_from_slice(&value.to_bits().to_le_bytes());
        }
    }
    format!("fnv1a64:{:016x}", fnv1a64(&bytes))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::staged_backtester::STAGED_REQUIRED_CANDLE_COUNT;

    fn synthetic_five_days() -> Vec<Bar> {
        (0..RESEARCH_WINDOW_35M_CANDLE_COUNT)
            .map(|i| {
                let phase = i % 80;
                let block = (i / 80) % 8;
                let drift = if block % 2 == 0 { 0.10 } else { -0.08 };
                let close = 100.0 + phase as f64 * drift;
                Bar::new(
                    1_700_000_080 + i as i64 * 2100,
                    close,
                    close + 0.8,
                    close - 0.8,
                    close,
                    1_000.0,
                )
            })
            .collect()
    }

    fn test_config() -> StagedResearchConfig {
        StagedResearchConfig {
            seed: 41,
            candidates_per_stage: 4,
            finalists_per_stage: 2,
            capital: 10_000.0,
            allocation: 0.5,
            slippage_bps: 2.0,
            commission: 0.00055,
            warmup_start: 256,
        }
    }

    #[test]
    fn fanout_is_hard_bounded_to_stage_budget() {
        let pool = bounded_stage_pool((0..1_024).collect::<Vec<_>>(), 128);
        assert_eq!(pool.len(), 128);
        assert_eq!(pool[0], 0);
        assert_eq!(pool[127], 127);
    }

    #[test]
    fn all_stages_score_the_complete_window() {
        let candles = synthetic_five_days();
        let report = run_staged_research(
            "BTCUSDT",
            &candles,
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        assert_eq!(report.stages.len(), 4);
        assert!(report.stages.iter().all(|stage| {
            stage.score_start == STAGED_RESEARCH_WARMUP_START
                && stage.score_end == STAGED_REQUIRED_CANDLE_COUNT
        }));
        assert!(report.stages.iter().all(|stage| {
            stage.finalist_ids.len() <= test_config().finalists_per_stage
                && stage.finalist_ids.len() <= stage.candidates.len()
        }));
        assert!(
            report
                .stages
                .iter()
                .all(|stage| stage.candidates_generated == stage.candidates_evaluated)
        );
        assert!(report.stages.iter().all(|stage| {
            stage.unique_candidates <= stage.candidates_generated
                && stage.candidates_evaluated <= stage.candidates_generated
        }));
        let combinations = &report.stages[2];
        assert!(combinations.covered_combinations >= 4);
        assert!(combinations.unique_candidates >= combinations.covered_combinations);
    }

    #[test]
    fn generation_is_deterministic_for_identical_campaign_inputs() {
        let candles = synthetic_five_days();
        let config = test_config();
        let bounds = RandomizedResearchBounds::default();
        let first = run_staged_research("BTCUSDT", &candles, config, bounds).unwrap();
        let second = run_staged_research("BTCUSDT", &candles, config, bounds).unwrap();
        assert_eq!(first.seed, second.seed);
        assert_eq!(first.run_id, second.run_id);
        assert_eq!(first.strategy_spec_hash, second.strategy_spec_hash);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&second).unwrap()
        );
    }

    #[test]
    fn cycle_seeds_are_fresh_but_reproducible() {
        assert_ne!(cycle_seed(0), cycle_seed(1));
        assert_ne!(cycle_seed(1), cycle_seed(2));
        assert_eq!(cycle_seed(7), cycle_seed(7));
    }

    #[test]
    fn different_recorded_run_seeds_generate_distinct_reproducible_campaigns() {
        let candles = synthetic_five_days();
        let bounds = RandomizedResearchBounds::default();
        let mut first_config = test_config();
        first_config.seed = 0x1111;
        let mut second_config = test_config();
        second_config.seed = 0x2222;

        let first = run_staged_research("BTCUSDT", &candles, first_config, bounds).unwrap();
        let second = run_staged_research("BTCUSDT", &candles, second_config, bounds).unwrap();
        let first_replay = run_staged_research("BTCUSDT", &candles, first_config, bounds).unwrap();

        assert_eq!(first.seed, first_config.seed);
        assert_eq!(second.seed, second_config.seed);
        assert_ne!(first.seed, second.seed);
        assert_ne!(first.run_id, second.run_id);
        assert_ne!(first.strategy_spec_hash, second.strategy_spec_hash);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&first_replay).unwrap()
        );
    }

    #[test]
    fn parent_candidate_provenance_freezes_entry_then_combines_entry_and_exit() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let stage1 = &report.stages[0];
        let stage2 = &report.stages[1];
        let stage3 = &report.stages[2];
        for candidate in &stage2.candidates {
            if let Some(parent_id) = candidate.parent_candidate_ids.first() {
                let parent = stage1
                    .candidates
                    .iter()
                    .find(|item| item.candidate_id == *parent_id)
                    .expect("stage-2 provenance must reference stage 1");
                assert_eq!(candidate.params.entries, parent.params.entries);
            }
        }
        let pairs: HashSet<_> = stage3
            .candidates
            .iter()
            .filter(|c| c.parent_candidate_ids.len() == 2)
            .map(|c| &c.parent_candidate_ids)
            .collect();
        assert_eq!(
            pairs.len(),
            stage1.finalist_ids.len() * stage2.finalist_ids.len()
        );
        let best = stage1
            .candidates
            .iter()
            .chain(&stage2.candidates)
            .filter(|c| qualifies(c))
            .min_by(|a, b| rank_with_regimes(a, b, &HashMap::new(), 0));
        if let Some(best) = best {
            if let Some(carried) = stage3
                .candidates
                .iter()
                .find(|c| c.parent_candidate_ids == [best.candidate_id.clone()])
            {
                assert_eq!(carried.params, best.params);
            }
            for stage in &report.stages[2..] {
                if let Some(winner) = finalist_candidates(stage).first() {
                    assert!(qualifies(winner));
                    assert!(winner.result.total_return_pct >= best.result.total_return_pct);
                }
            }
        }
        for candidate in &report.stages[3].candidates {
            if let Some(parent) = finalist_candidates(stage3)
                .into_iter()
                .find(|p| candidate.parent_candidate_ids == [p.candidate_id.clone()])
            {
                assert_eq!(candidate.params, parent.params);
            } else {
                assert!(
                    report.stages[3]
                        .candidates
                        .iter()
                        .any(|p| candidate.parent_candidate_ids == [p.candidate_id.clone()]),
                    "stage4 candidate {} must descend from a stage3 finalist or stage4 non-winning finalist",
                    candidate.candidate_id
                );
            }
        }
        for candidate in stage3
            .candidates
            .iter()
            .filter(|c| c.parent_candidate_ids.len() != 1)
        {
            assert_eq!(candidate.parent_candidate_ids.len(), 2);
            let entry_parent = stage1
                .candidates
                .iter()
                .find(|item| item.candidate_id == candidate.parent_candidate_ids[0])
                .unwrap();
            let exit_parent = stage2
                .candidates
                .iter()
                .find(|item| item.candidate_id == candidate.parent_candidate_ids[1])
                .unwrap();
            assert_eq!(candidate.params.entries, entry_parent.params.entries);
            assert_eq!(candidate.params.exits, exit_parent.params.exits);
            assert_eq!(
                candidate.params.construction,
                entry_parent.params.construction
            );
            assert_eq!(candidate.params.activation, entry_parent.params.activation);
            assert_eq!(candidate.params.sizing, entry_parent.params.sizing);
            assert_eq!(
                candidate.params.safety_ema_fast,
                entry_parent.params.safety_ema_fast
            );
            assert_eq!(
                candidate.params.safety_ema_slow,
                entry_parent.params.safety_ema_slow
            );
            assert_eq!(candidate.params.allocation, entry_parent.params.allocation);
            if entry_parent.result.total_trades > 0 {
                assert!(
                    candidate.result.total_trades > 0,
                    "composed candidate {} lost the entry finalist's trades",
                    candidate.candidate_id
                );
            }
        }
    }

    #[test]
    fn full_window_finalists_prefer_completed_campaign_evidence() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut qualified = report
            .stages
            .iter()
            .flat_map(|stage| &stage.candidates)
            .find(|candidate| !candidate.result.trades.is_empty())
            .unwrap()
            .clone();
        let fill = qualified.result.trades[0].clone();
        qualified.result.trades = (0..crate::model::MIN_BACKTEST_TRADES)
            .map(|index| crate::model::Trade {
                entry_time: index.to_string(),
                net_pnl: 1.0,
                ..fill.clone()
            })
            .collect();
        // Keep both synthetic candidates inside the live hard safety band so
        // this test exercises adaptive evidence ranking rather than rejecting
        // the weak candidate for an unsafe drawdown.
        qualified.result.max_drawdown = 2.0;
        qualified.result.total_return_pct = 1.0;
        qualified.selected_as_finalist = false;
        let mut weak = qualified.clone();
        weak.candidate_id.push_str("-weak");
        weak.result.total_return_pct = 10.0;
        weak.result.trades.pop();
        for stage in [
            ResearchStageKind::EntryExitGridCombinations,
            ResearchStageKind::FullWindowSelection,
        ] {
            let mut candidates = [weak.clone(), qualified.clone()];
            assert_eq!(
                select_stage_finalists(stage, &mut candidates, 1),
                [weak.candidate_id.clone()]
            );
        }
    }

    #[test]
    fn coverage_counts_distinct_tested_parent_pairs_and_excludes_carryover() {
        let mut report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut telemetry = crate::staged_telemetry::StagedResearchTelemetry::default();
        telemetry.complete(&report);
        assert_eq!(telemetry.finalist_pair_coverage, Some((4, 4)));
        let combinations = &mut report.stages[2].candidates;
        let pair = combinations
            .iter()
            .find(|c| c.parent_candidate_ids.len() == 2)
            .unwrap()
            .clone();
        combinations.retain(|c| c.parent_candidate_ids.len() == 1);
        combinations.extend([pair.clone(), pair]);
        telemetry.complete(&report);
        assert_eq!(telemetry.finalist_pair_coverage, Some((1, 4)));
    }

    #[test]
    fn exploratory_stages_can_advance_with_high_reported_drawdown() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut candidate = report.stages[0].candidates[0].clone();
        candidate.result.max_drawdown = 20.0;
        for stage in &report.stages {
            candidate.selected_as_finalist = false;
            let selected =
                select_stage_finalists(stage.stage, std::slice::from_mut(&mut candidate), 1);
            let exploratory = matches!(
                stage.stage,
                ResearchStageKind::EntryFinalists | ResearchStageKind::ExitRatchetFinalists
            );
            assert_eq!(!selected.is_empty(), exploratory);
            assert_eq!(candidate.selected_as_finalist, exploratory);
        }
    }

    #[test]
    fn ranking_penalizes_drawdown_and_weak_campaign_evidence() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut supported = report.stages[0].candidates[0].clone();
        let fill = supported.result.trades.first().cloned().unwrap();
        supported.result.trades = (0..20)
            .map(|index| crate::model::Trade {
                entry_time: index.to_string(),
                entry_price: fill.entry_price + index as f64,
                net_pnl: 1.0,
                ..fill.clone()
            })
            .collect();
        supported.result.total_return_pct = 12.0;
        supported.result.max_drawdown = 3.0;
        let mut fragile = supported.clone();
        fragile.result.trades.truncate(1);
        fragile.result.total_return_pct = 13.0;
        fragile.result.max_drawdown = 8.0;
        assert!(research_score(&supported.result) > research_score(&fragile.result));
    }

    #[test]
    fn persisted_report_contains_stage_ids_seeds_bounds_and_reports() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let path = std::env::temp_dir().join(format!("staged-research-{}.json", report.run_id));
        persist_staged_research_report(&path, &report).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("stage_id"));
        assert!(raw.contains("parent_candidate_ids"));
        assert!(raw.contains("stage_seed"));
        assert!(raw.contains("bounds"));
        assert!(raw.contains("full_window_selection"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn over_drawdown_candidates_receive_one_bounded_deterministic_refinement_pass() {
        let candles = synthetic_five_days();
        let config = test_config();
        let report = run_staged_research(
            "BTCUSDT",
            &candles,
            config,
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut stage = report.stages[2].clone();
        stage.candidates[0].result.total_return_pct = 54.81;
        stage.candidates[0].result.max_drawdown = 4.0;

        let first = risk_refinements("BTCUSDT", &candles, config, &stage).unwrap();
        let second = risk_refinements("BTCUSDT", &candles, config, &stage).unwrap();
        assert!(!first.is_empty());
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&second).unwrap()
        );
        assert!(first.len() <= MAX_RISK_REFINEMENT_OFFSPRING);
        assert!(first.iter().all(|candidate| {
            candidate.parent_candidate_ids.len() == 1
                && (1..=6).contains(&candidate.params.entries.len())
                && candidate.params.safety_ema_fast >= 2
                && candidate.params.safety_ema_fast <= 7
                && candidate.params.safety_ema_slow >= 8
                && candidate.params.safety_ema_slow <= 14
                && candidate.params.exits
                    == crate::alternative_grid::canonical_exit_stack(&candidate.params.exits)
        }));
        assert!(first.iter().any(|candidate| {
            stage
                .candidates
                .iter()
                .any(|parent| candidate.parent_candidate_ids == vec![parent.candidate_id.clone()])
        }));
    }

    #[test]
    fn risk_refinement_budget_is_hard_bounded_by_parent_and_offspring_limits() {
        let candles = synthetic_five_days();
        let config = test_config();
        let report = run_staged_research(
            "BTCUSDT",
            &candles,
            config,
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut stage = report.stages[2].clone();
        for candidate in &mut stage.candidates {
            candidate.result.total_return_pct = 10.0;
            candidate.result.max_drawdown = 20.0;
        }
        let refinements = risk_refinements("BTCUSDT", &candles, config, &stage).unwrap();
        assert!(refinements.len() <= MAX_RISK_REFINEMENT_OFFSPRING);
        assert!(
            refinements.len()
                <= MAX_RISK_REFINEMENT_PARENTS * MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT
        );
    }

    #[test]
    fn high_drawdown_refinement_is_rejected_by_the_promotion_gate() {
        let report = run_staged_research(
            "BTCUSDT",
            &synthetic_five_days(),
            test_config(),
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut result = report.stages[2].candidates[0].result.clone();
        result.total_return_pct = 54.81;
        result.max_drawdown = 20.0;
        assert!(!crate::staged_backtester::staged_result_is_quantitatively_eligible(&result));
    }

    #[test]
    fn risk_refinement_band_has_explicit_promotion_boundaries() {
        assert!(risk_refinement_eligible(1.0, 0.0));
        assert!(risk_refinement_eligible(
            1.0,
            crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT - 0.001,
        ));
        assert!(!risk_refinement_eligible(
            1.0,
            crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT,
        ));
        assert!(!risk_refinement_eligible(1.0, 200.0));
        assert!(!risk_refinement_eligible(1.0, -0.01));
        assert!(!risk_refinement_eligible(0.0, 17.0));
    }

    #[test]
    fn risk_refinement_records_deterministic_jepa_directive() {
        let candles = synthetic_five_days();
        let config = test_config();
        let report = run_staged_research(
            "BTCUSDT",
            &candles,
            config,
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut stage = report.stages[2].clone();
        stage.candidates[0].result.total_return_pct = 54.81;
        stage.candidates[0].result.max_drawdown = 4.0;
        let first = risk_refinements("BTCUSDT", &candles, config, &stage).unwrap();
        let second = risk_refinements("BTCUSDT", &candles, config, &stage).unwrap();
        assert!(!first.is_empty());
        assert!(first.iter().all(|candidate| {
            candidate
                .jepa_risk_score
                .is_some_and(|score| (0.0..=1.0).contains(&score))
                && candidate.parent_candidate_ids.len() == 1
        }));
        assert!(first.iter().any(|candidate| {
            stage
                .candidates
                .iter()
                .any(|parent| candidate.parent_candidate_ids == vec![parent.candidate_id.clone()])
        }));
        assert_eq!(
            first
                .iter()
                .map(|candidate| candidate.jepa_risk_score)
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|candidate| candidate.jepa_risk_score)
                .collect::<Vec<_>>()
        );
        let stage_param_keys: HashSet<String> = stage
            .candidates
            .iter()
            .map(|candidate| serde_json::to_string(&candidate.params).unwrap())
            .collect();
        assert!(first.iter().all(|candidate| {
            let key = serde_json::to_string(&candidate.params).unwrap();
            !stage_param_keys.contains(&key)
        }));
    }

    #[test]
    fn jepa_risk_directive_records_regime_and_neural_capability_presence() {
        let candles = synthetic_five_days();
        let config = test_config();
        let report = run_staged_research(
            "BTCUSDT",
            &candles,
            config,
            RandomizedResearchBounds::default(),
        )
        .unwrap();
        let mut stage = report.stages[2].clone();
        stage.candidates[0].result.total_return_pct = 54.81;
        stage.candidates[0].result.max_drawdown = 4.0;

        let (det_risk, expected_regime, det_used) = jepa_risk_profile(&candles, None).unwrap();
        assert!(!det_used);

        let absent_dir = std::env::temp_dir().join(format!(
            "staged-research-neural-absent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&absent_dir);
        fs::create_dir_all(&absent_dir).unwrap();
        let without_neural = risk_refinements_with_config_root(
            "BTCUSDT",
            &candles,
            config,
            &stage,
            Some(&absent_dir),
        )
        .unwrap();
        assert!(!without_neural.is_empty());
        assert!(without_neural.iter().all(|candidate| {
            candidate.jepa_risk_directive
                == Some(JepaRiskDirective {
                    risk_score: det_risk,
                    regime: expected_regime,
                    neural_capability_used: false,
                })
        }));

        let present_dir = std::env::temp_dir().join(format!(
            "staged-research-neural-present-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&present_dir);
        fs::create_dir_all(&present_dir).unwrap();
        let last_ts = candles.last().unwrap().ts;
        let cap_json = format!(
            r#"{{"schema_version":"neural-jepa-capability-v1","decision_ts":{last_ts},"available_ts":{last_ts},"latent_vector":[0.1,0.2],"capabilities":{{"uncertainty":[0.2,0.4],"regime_logits":[0.1,0.8,0.1],"counterfactual":{{"entry":0.1,"exit":0.2,"exposure_grid":0.3,"drawdown":0.5}}}},"provenance":{{"source_db_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","encoder":"NeuralJEPA","target_encoder":"EMA(ContextEncoder)"}}}}"#
        );
        fs::write(present_dir.join("neural_jepa_capability.json"), cap_json).unwrap();

        let (blended_risk, blended_regime, neural_used) =
            jepa_risk_profile(&candles, Some(&present_dir)).unwrap();
        assert!(neural_used);
        assert_eq!(blended_regime, expected_regime);
        let expected_neural_risk = (0.3_f64 + 0.5_f64).clamp(0.0, 1.0);
        let expected_blended = (0.65 * det_risk + 0.35 * expected_neural_risk).clamp(0.0, 1.0);
        assert!((blended_risk - expected_blended).abs() < 1e-12);

        let with_neural = risk_refinements_with_config_root(
            "BTCUSDT",
            &candles,
            config,
            &stage,
            Some(&present_dir),
        )
        .unwrap();
        assert!(!with_neural.is_empty());
        assert!(with_neural.iter().all(|candidate| {
            candidate.jepa_risk_directive
                == Some(JepaRiskDirective {
                    risk_score: blended_risk,
                    regime: expected_regime,
                    neural_capability_used: true,
                })
        }));

        // Promotion gate remains unaffected by neural advisory presence.
        let mut gate_result = stage.candidates[0].result.clone();
        gate_result.total_return_pct = 54.81;
        gate_result.max_drawdown = 20.0;
        assert!(!crate::staged_backtester::staged_result_is_quantitatively_eligible(&gate_result));

        let _ = fs::remove_dir_all(&absent_dir);
        let _ = fs::remove_dir_all(&present_dir);
    }

    #[test]
    fn regime_advisory_ordering_preserves_budgets_and_families() {
        use crate::jepa::JepaRegime;

        let base = AlternativeGridParams::default();
        let expansion = build_regime_ordered_variants(&base, 0.95, 0.5, JepaRegime::Expansion);
        let compression = build_regime_ordered_variants(&base, 0.95, 0.5, JepaRegime::Compression);
        assert_eq!(expansion.len(), MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT);
        assert_eq!(compression.len(), MAX_RISK_REFINEMENT_OFFSPRING_PER_PARENT);

        assert_eq!(
            expansion
                .iter()
                .filter(|(_, f)| *f == CandidateFamily::ExitOnly)
                .count(),
            5
        );
        assert_eq!(
            expansion
                .iter()
                .filter(|(_, f)| *f == CandidateFamily::EntryOnly)
                .count(),
            1
        );
        assert_eq!(
            compression
                .iter()
                .filter(|(_, f)| *f == CandidateFamily::ExitOnly)
                .count(),
            5
        );
        assert_eq!(
            compression
                .iter()
                .filter(|(_, f)| *f == CandidateFamily::EntryOnly)
                .count(),
            1
        );

        // Expansion prefers wider grid spacing first; Compression prefers Ratchet/tighter exit first.
        assert_ne!(expansion[0].0.construction, base.construction);
        assert_eq!(compression[0].1, CandidateFamily::ExitOnly);
    }

    #[test]
    fn jepa_risk_directive_serde_defaults_preserve_legacy_reports() {
        let directive: JepaRiskDirective = serde_json::from_str(r#"{"risk_score":0.42}"#).unwrap();
        assert_eq!(directive.risk_score, 0.42);
        assert_eq!(directive.regime, crate::jepa::JepaRegime::Unknown);
        assert!(!directive.neural_capability_used);
    }

    #[test]
    fn regime_dispersion_score_handles_empty_duplicate_campaigns_and_unknown_regimes() {
        let mut bar_regimes = HashMap::new();
        bar_regimes.insert(10, JepaRegime::Trend);
        bar_regimes.insert(20, JepaRegime::Unknown);
        bar_regimes.insert(150, JepaRegime::Expansion);
        bar_regimes.insert(350, JepaRegime::Compression);

        assert_eq!(regime_dispersion_score(&[], &bar_regimes, 3), 0.0);
        let dummy_trade = crate::model::Trade {
            entry_time: "10".to_string(),
            exit_time: "20".to_string(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: 1.0,
            costs: 0.0,
            net_pnl: 1.0,
            return_pct: 1.0,
            reason: "tp".to_string(),
            strategy_snapshot: None,
        };
        assert_eq!(
            regime_dispersion_score(std::slice::from_ref(&dummy_trade), &bar_regimes, 0),
            0.0
        );

        // Two fills in the same campaign (same entry_time and entry_price) count once.
        let mut duplicate_fill = dummy_trade.clone();
        duplicate_fill.exit_time = "30".to_string();
        assert_eq!(
            regime_dispersion_score(&[dummy_trade.clone(), duplicate_fill], &bar_regimes, 3),
            1.0 / 3.0
        );

        // Unknown regime entries are ignored; integer-second and RFC3339 timestamps both resolve.
        let mut t_unknown = dummy_trade.clone();
        t_unknown.entry_time = "20".to_string();
        let mut t_expansion = dummy_trade.clone();
        t_expansion.entry_time = "1970-01-01T00:02:30Z".to_string(); // 150s -> Expansion
        let mut t_compression = dummy_trade.clone();
        t_compression.entry_time = "350".to_string(); // 350s -> Compression
        assert_eq!(
            regime_dispersion_score(
                &[dummy_trade, t_unknown, t_expansion, t_compression],
                &bar_regimes,
                3
            ),
            1.0
        );
    }

    #[test]
    fn ranking_prefers_multi_regime_candidate_over_single_regime_concentration() {
        let mut multi_regime = StagedCandidateReport {
            candidate_id: "multi_regime".to_string(),
            generation_seed: 1,
            strategy_spec_hash: "a".to_string(),
            parent_candidate_ids: Vec::new(),
            params: crate::alternative_grid::AlternativeGridParams::default(),
            result: BacktestResult {
                symbol: "BTCUSDT".to_string(),
                interval: 35,
                params: crate::model::StrategyParams::default(),
                trades: Vec::new(),
                total_return_pct: 5.0,
                win_rate: 0.5,
                profit_factor: 1.8,
                max_drawdown: 2.0,
                total_trades: 4,
                sharpe: 1.0,
                ending_equity: 1050.0,
                funding_pnl: 0.0,
                opportunity_count: 0,
            },
            robustness_result: None,
            selected_as_finalist: false,
            jepa_risk_score: None,
            jepa_risk_directive: None,
            family: CandidateFamily::Custom,
        };
        let mut single_regime = multi_regime.clone();
        single_regime.candidate_id = "single_regime".to_string();

        let make_trade = |ts: i64| crate::model::Trade {
            entry_time: ts.to_string(),
            exit_time: (ts + 10).to_string(),
            entry_price: 50000.0,
            exit_price: 50500.0,
            qty: 1.0,
            gross_pnl: 1.25,
            costs: 0.0,
            net_pnl: 1.25,
            return_pct: 1.0,
            reason: "tp".to_string(),
            strategy_snapshot: None,
        };

        let mut bar_regimes = HashMap::new();
        bar_regimes.insert(10, JepaRegime::Trend);
        bar_regimes.insert(20, JepaRegime::Trend);
        bar_regimes.insert(30, JepaRegime::Trend);
        bar_regimes.insert(40, JepaRegime::Trend);
        bar_regimes.insert(110, JepaRegime::Expansion);
        bar_regimes.insert(210, JepaRegime::Compression);
        bar_regimes.insert(310, JepaRegime::Chop);

        // Multi-regime trades across all 4 observed JEPA regimes.
        multi_regime.result.trades = vec![
            make_trade(10),
            make_trade(110),
            make_trade(210),
            make_trade(310),
        ];
        // Single-regime trades all in Trend.
        single_regime.result.trades = vec![
            make_trade(10),
            make_trade(20),
            make_trade(30),
            make_trade(40),
        ];

        assert_eq!(multi_regime.result.entry_campaign_count(), 4);
        assert_eq!(single_regime.result.entry_campaign_count(), 4);
        assert_eq!(
            regime_dispersion_score(&multi_regime.result.trades, &bar_regimes, 4),
            1.0
        );
        assert_eq!(
            regime_dispersion_score(&single_regime.result.trades, &bar_regimes, 4),
            0.25
        );

        assert!(
            research_score_with_regimes(&multi_regime.result, &bar_regimes, 4)
                > research_score_with_regimes(&single_regime.result, &bar_regimes, 4)
        );
        assert_eq!(
            rank_with_regimes(&multi_regime, &single_regime, &bar_regimes, 4),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn seed_winner_is_included_in_stage1_and_stage2() {
        let candles = synthetic_five_days();
        let config = test_config();
        let bounds = RandomizedResearchBounds::default();
        let winner = sample_randomized_candidates(
            RandomizedResearchConfig {
                seed: 99,
                candidate_count: 1,
                capital: config.capital,
                allocation: config.allocation,
                slippage_bps: config.slippage_bps,
                commission: config.commission,
            },
            bounds,
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
        winner.validate_for_promotion().unwrap();

        let report = run_staged_research_with_seed_winner(
            "BTCUSDT",
            &candles,
            config,
            bounds,
            Some(&winner),
        )
        .unwrap();

        let stage1 = report
            .stages
            .iter()
            .find(|stage| stage.stage == ResearchStageKind::EntryFinalists)
            .expect("stage 1 report");
        assert!(
            stage1
                .candidates
                .iter()
                .any(|candidate| candidate.params.entries == winner.entries),
            "Stage 1 must include previous_winner entries"
        );

        let stage2 = report
            .stages
            .iter()
            .find(|stage| stage.stage == ResearchStageKind::ExitRatchetFinalists)
            .expect("stage 2 report");
        assert!(
            stage2
                .candidates
                .iter()
                .any(|candidate| candidate.params == winner),
            "Stage 2 must include previous_winner"
        );
    }

    #[test]
    fn regime_affinity_updates_from_outcomes_and_persists_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("jepa_regime_affinity_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut affinity = load_regime_affinity(&dir).unwrap();
        assert!(affinity.scores.is_empty());

        affinity.record(JepaRegime::Trend, "breakout", 8.0);
        affinity.record(JepaRegime::Trend, "ratchet", 4.0);
        save_regime_affinity(&dir, &affinity).unwrap();

        let reloaded = load_regime_affinity(&dir).unwrap();
        assert_eq!(reloaded, affinity);
        assert!((reloaded.score(JepaRegime::Trend, "breakout") - 1.2).abs() < 1e-12);
        assert!((reloaded.score(JepaRegime::Trend, "ratchet") - 0.6).abs() < 1e-12);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_regime_affinity_is_reported_instead_of_defaulted() {
        let dir = std::env::temp_dir().join(format!(
            "jepa_regime_affinity_malformed_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(JEPA_REGIME_AFFINITY_FILE), b"not json").unwrap();

        let error = load_regime_affinity(&dir).unwrap_err();
        assert!(error.contains("malformed regime affinity config"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
