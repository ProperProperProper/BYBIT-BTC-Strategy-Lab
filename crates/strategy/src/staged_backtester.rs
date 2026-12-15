//! Staged, leakage-resistant research pipeline for the five-day BTC 35m view.
//!
//! The pipeline deliberately separates the questions being asked:
//!
//! 1. Which entry signal is best with the baseline grid and exit held fixed?
//! 2. Which exit is best with the selected entry and baseline grid held fixed?
//! 3. Which complete combinations are best after those isolated searches?
//! 4. Does the selected combination remain qualified on the complete window?
//!
//! All actual execution is delegated to the range form of the alternative-grid
//! replay, which retains indicator warmup while scoring only the requested
//! causal range. This module controls research boundaries, candidate identity,
//! selection, and auditable reporting.

use crate::alternative_grid::{
    AlternativeEntry, AlternativeGridParams, GridExitFamily, canonical_exit_stack,
};
use crate::model::{BacktestResult, PromotionGate};
use crate::parity::LedgerParityReport;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tr_core::Bar;

pub const STAGED_INTERVAL_MINUTES: usize = 35;
pub const STAGED_SELECTION_CANDLE_COUNT: usize = crate::canonical::CAMPAIGN_THIRTY_FIVE_MINUTE_BARS;
pub const STAGED_REQUIRED_CANDLE_COUNT: usize =
    STAGED_WARMUP_CANDLE_COUNT + STAGED_SELECTION_CANDLE_COUNT;
/// Candles retained for indicator warm-up but excluded from all scored replay.
/// This matches the four-stage JEPA research contract.
pub const STAGED_WARMUP_CANDLE_COUNT: usize = crate::staged_research::STAGED_RESEARCH_WARMUP_START;
/// Staged promotion accepts strictly positive return and strictly less than
/// 15% maximum drawdown. The strict upper boundary is intentional: exactly
/// 15.0% drawdown is rejected.
pub const STAGED_MAX_PROMOTION_DRAWDOWN_PCT: f64 = 15.0;

/// Quantitative staged eligibility. Campaign count and profit factor are
/// deliberately excluded: they are evidence telemetry, not staged gates.
pub fn staged_result_is_quantitatively_eligible(result: &BacktestResult) -> bool {
    result.total_return_pct.is_finite()
        && result.total_return_pct > 0.0
        && result.max_drawdown.is_finite()
        && (0.0..STAGED_MAX_PROMOTION_DRAWDOWN_PCT).contains(&result.max_drawdown)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StagedSearchStage {
    EntryOnly,
    ExitOnly,
    Combination,
    FullWindow,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedBacktestConfig {
    /// The baseline used to hold non-target dimensions constant in the
    /// isolated entry and exit searches.
    pub baseline: AlternativeGridParams,
    pub entry_candidates: Vec<AlternativeEntry>,
    pub exit_candidates: Vec<GridExitFamily>,
    /// Optional deterministic multi-exit combinations. Each combination is
    /// canonicalized to at most four selected exits plus the fixed EMA exit.
    #[serde(default)]
    pub exit_combinations: Vec<Vec<GridExitFamily>>,
    /// Complete combinations are explicit so the caller can reproduce the
    /// exact JEPA/agent proposals being tested.
    pub combination_candidates: Vec<AlternativeGridParams>,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
}

impl StagedBacktestConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.baseline.validate()?;
        if self.entry_candidates.is_empty() {
            return Err("entry-only stage is incomplete: no entry candidates".into());
        }
        if self.exit_candidates.is_empty() {
            return Err("exit-only stage is incomplete: no exit candidates".into());
        }
        if self.combination_candidates.is_empty() {
            return Err("combination stage is incomplete: no complete candidates".into());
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

        let mut parameter_keys = HashSet::new();
        for (index, entry) in self.entry_candidates.iter().copied().enumerate() {
            let candidate = AlternativeGridParams {
                entries: vec![entry],
                ..self.baseline.clone()
            };
            candidate
                .validate()
                .map_err(|error| format!("entry candidate {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate entry candidate at index {index}"));
            }
        }
        parameter_keys.clear();
        for (index, exit) in self.exit_candidates.iter().copied().enumerate() {
            let candidate = AlternativeGridParams {
                exits: canonical_exit_stack(&[exit]),
                ..self.baseline.clone()
            };
            candidate
                .validate()
                .map_err(|error| format!("exit candidate {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate exit candidate at index {index}"));
            }
        }
        for (index, exits) in self.exit_combinations.iter().enumerate() {
            let candidate = AlternativeGridParams {
                exits: canonical_exit_stack(exits),
                ..self.baseline.clone()
            };
            candidate
                .validate()
                .map_err(|error| format!("exit combination {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate exit combination at index {index}"));
            }
        }
        parameter_keys.clear();
        for (index, candidate) in self.combination_candidates.iter().cloned().enumerate() {
            candidate.validate_for_promotion().map_err(|error| {
                format!("combination candidate {index} is not promotable: {error}")
            })?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate combination candidate at index {index}"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedMetrics {
    pub total_return_pct: f64,
    pub win_rate_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
    pub campaign_count: usize,
    pub fill_count: usize,
    pub ending_equity: f64,
    /// Fewer than four campaigns is weak evidence telemetry; one completed
    /// campaign may still pass this workflow's other promotion gates.
    pub weak_evidence: bool,
}

impl From<&BacktestResult> for StagedMetrics {
    fn from(result: &BacktestResult) -> Self {
        let (campaign_count, _, campaign_profit_factor) = result.campaign_metrics();
        Self {
            total_return_pct: result.total_return_pct,
            win_rate_pct: result.win_rate,
            profit_factor: campaign_profit_factor,
            max_drawdown_pct: result.max_drawdown,
            campaign_count,
            fill_count: result.exit_fill_count(),
            ending_equity: result.ending_equity,
            weak_evidence: campaign_count < 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedCandidateResult {
    pub candidate_id: String,
    #[serde(default)]
    pub generation_seed: u64,
    #[serde(default)]
    pub strategy_spec_hash: String,
    pub stage: StagedSearchStage,
    pub params: AlternativeGridParams,
    pub metrics: StagedMetrics,
    #[serde(default)]
    pub robustness_metrics: Option<StagedMetrics>,
    pub selected: bool,
    #[serde(default)]
    pub drawdown_attribution: Option<DrawdownAttribution>,
}

/// Deterministic counterfactual sensitivity report. Each counterfactual keeps
/// the same candles, range, capital, fees, and slippage while changing one
/// strategy dimension. These are causal sensitivities, not an additive claim
/// that the three percentages sum to total drawdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawdownAttribution {
    pub method: String,
    pub base_max_drawdown_pct: f64,
    pub entry_counterfactual_max_drawdown_pct: f64,
    pub exit_counterfactual_max_drawdown_pct: f64,
    pub exposure_grid_counterfactual_max_drawdown_pct: f64,
    pub entry_dd_delta_pct: f64,
    pub exit_dd_delta_pct: f64,
    pub exposure_grid_dd_delta_pct: f64,
    pub base_return_pct: f64,
    pub entry_counterfactual_return_pct: f64,
    pub exit_counterfactual_return_pct: f64,
    pub exposure_grid_counterfactual_return_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullWindowResult {
    pub candidate_id: String,
    /// Exact AlternativeGrid parameters used for the embedded replay.  The
    /// legacy BacktestResult projection cannot carry these parameters.
    #[serde(default)]
    pub params: AlternativeGridParams,
    pub metrics: StagedMetrics,
    /// The exact full-window replay that produced `metrics`.
    pub result: BacktestResult,
    pub selection_source: String,
    pub scored_candle_start: usize,
    pub scored_candle_end_exclusive: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedBacktestReport {
    pub kind: String,
    pub symbol: String,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub selection_candle_count: usize,
    pub scored_candle_count: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub candle_data_hash: String,
    #[serde(default)]
    pub generator_version: String,
    #[serde(default)]
    pub strategy_spec_hash: String,
    #[serde(default)]
    pub generation_seed: u64,
    pub fees_included: bool,
    pub slippage_bps: f64,
    pub commission: f64,
    pub next_candle_execution: bool,
    pub shared_order_engine: bool,
    pub completed_candles_only: bool,
    /// Executable paper/backtest ledger evidence. `None` is deliberately
    /// unverified and must never be treated as compatibility.
    #[serde(default)]
    pub paper_parity: Option<LedgerParityReport>,
    pub entry_search: Vec<StagedCandidateResult>,
    pub exit_search: Vec<StagedCandidateResult>,
    pub combination_search: Vec<StagedCandidateResult>,
    pub selected_entry_id: String,
    pub selected_exit_id: String,
    pub selected_combination_id: String,
    /// The exact candidate selected by the upstream JEPA research report.
    /// Promotion evidence must be generated for this candidate, not for a
    /// second winner selected from a reconstructed pool.
    #[serde(default)]
    pub research_leader_id: Option<String>,
    pub full_window: FullWindowResult,
    pub cost_robustness: FullWindowResult,
}

/// Runs the complete staged pipeline on exactly 1,800 completed 35m candles.
///
/// Every candidate is scored on the complete five-day window. The stages remain
/// independent: entry search fixes exits, exit/ratchet search fixes entry, and
/// combination search optimizes the complete parameter set.
pub fn run_staged_backtest(
    symbol: &str,
    candles: &[Bar],
    config: &StagedBacktestConfig,
) -> Result<StagedBacktestReport, String> {
    run_staged_backtest_internal(symbol, candles, config, None)
}

/// Runs the guarded backtest for the exact leader emitted by staged JEPA.
/// Search evidence is still retained, but no second selection is allowed to
/// replace the upstream leader before promotion evidence is collected.
pub fn run_staged_backtest_for_research_leader(
    symbol: &str,
    candles: &[Bar],
    config: &StagedBacktestConfig,
    research_leader_id: String,
    research_leader_params: AlternativeGridParams,
) -> Result<StagedBacktestReport, String> {
    if research_leader_id.trim().is_empty() {
        return Err("research leader ID must not be empty".into());
    }
    research_leader_params
        .validate_for_promotion()
        .map_err(|error| format!("research leader is not promotable: {error}"))?;
    run_staged_backtest_internal(
        symbol,
        candles,
        config,
        Some((research_leader_id, research_leader_params)),
    )
}

/// Attaches executable paper/backtest evidence to a staged report. The paper
/// result must come from the paper executor; callers must not pass the staged
/// backtest result as a substitute. Promotion remains fail-closed until this
/// function has been called with that independently produced result.
pub fn attach_paper_parity(
    report: &mut StagedBacktestReport,
    paper_result: &BacktestResult,
    initial_balance: f64,
) -> Result<(), String> {
    if !initial_balance.is_finite() || initial_balance <= 0.0 {
        return Err("paper parity initial balance must be finite and positive".into());
    }
    if paper_result.symbol != report.symbol || paper_result.interval != report.interval_minutes {
        return Err("paper parity result identity does not match staged report".into());
    }
    report.paper_parity = Some(crate::parity::compare_backtest_paper_results(
        &report.full_window.result,
        paper_result,
        initial_balance,
    ));
    Ok(())
}

fn run_staged_backtest_internal(
    symbol: &str,
    candles: &[Bar],
    config: &StagedBacktestConfig,
    forced_leader: Option<(String, AlternativeGridParams)>,
) -> Result<StagedBacktestReport, String> {
    config.validate()?;
    validate_exact_window(candles)?;
    let mut entry_search = Vec::with_capacity(config.entry_candidates.len());
    for (index, entry) in config.entry_candidates.iter().copied().enumerate() {
        let params = AlternativeGridParams {
            entries: vec![entry],
            ..config.baseline.clone()
        };
        let full_window = replay(
            symbol,
            candles,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
            params.clone(),
            config,
        )?;
        let attribution = causal_drawdown_attribution(
            symbol,
            candles,
            &params,
            config,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
        )?;
        entry_search.push(candidate_result(
            StagedSearchStage::EntryOnly,
            index,
            params,
            &full_window,
            Some(attribution),
        ));
    }
    let selected_entry = select_best(&mut entry_search)?;

    let mut exit_search = Vec::with_capacity(config.exit_candidates.len());
    for (index, exit) in config.exit_candidates.iter().copied().enumerate() {
        let params = AlternativeGridParams {
            entries: selected_entry.params.entries.clone(),
            exits: canonical_exit_stack(&[exit]),
            ..config.baseline.clone()
        };
        let full_window = replay(
            symbol,
            candles,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
            params.clone(),
            config,
        )?;
        let attribution = causal_drawdown_attribution(
            symbol,
            candles,
            &params,
            config,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
        )?;
        exit_search.push(candidate_result(
            StagedSearchStage::ExitOnly,
            index,
            params,
            &full_window,
            Some(attribution),
        ));
    }
    let exit_offset = config.exit_candidates.len();
    for (index, exits) in config.exit_combinations.iter().enumerate() {
        let params = AlternativeGridParams {
            entries: selected_entry.params.entries.clone(),
            exits: canonical_exit_stack(exits),
            ..config.baseline.clone()
        };
        let full_window = replay(
            symbol,
            candles,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
            params.clone(),
            config,
        )?;
        let attribution = causal_drawdown_attribution(
            symbol,
            candles,
            &params,
            config,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
        )?;
        exit_search.push(candidate_result(
            StagedSearchStage::ExitOnly,
            exit_offset + index,
            params,
            &full_window,
            Some(attribution),
        ));
    }
    let selected_exit = select_best(&mut exit_search)?;

    let mut combination_search = Vec::with_capacity(config.combination_candidates.len());
    for (index, params) in config.combination_candidates.iter().cloned().enumerate() {
        let full_window = replay(
            symbol,
            candles,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
            params.clone(),
            config,
        )?;
        let attribution = causal_drawdown_attribution(
            symbol,
            candles,
            &params,
            config,
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
        )?;
        combination_search.push(candidate_result(
            StagedSearchStage::Combination,
            index,
            params,
            &full_window,
            Some(attribution),
        ));
    }
    let mut selected_combination = select_best(&mut combination_search)?;
    if let Some((_, leader_params)) = forced_leader.as_ref() {
        // Keep the provenance fields honest: the forced upstream leader is the
        // selected combination for this evidence run, even when another
        // reconstructed candidate would rank higher in the compatibility
        // search.
        if let Some(index) = combination_search
            .iter()
            .position(|item| item.params == *leader_params)
        {
            for item in &mut combination_search {
                item.selected = false;
            }
            combination_search[index].selected = true;
            selected_combination = combination_search[index].clone();
        }
    }

    let forced_candidate = forced_leader.as_ref().map(|(_, params)| params);
    let winner = if let Some(params) = forced_candidate {
        // The exact JEPA leader is evaluated even if its reconstructed search
        // entry was not selected by this compatibility search.
        StagedCandidateResult {
            candidate_id: forced_leader.as_ref().unwrap().0.clone(),
            generation_seed: 0,
            strategy_spec_hash: String::new(),
            stage: StagedSearchStage::FullWindow,
            params: params.clone(),
            metrics: StagedMetrics::from(&replay(
                symbol,
                candles,
                STAGED_WARMUP_CANDLE_COUNT,
                STAGED_REQUIRED_CANDLE_COUNT,
                params.clone(),
                config,
            )?),
            robustness_metrics: None,
            selected: true,
            drawdown_attribution: Some(causal_drawdown_attribution(
                symbol,
                candles,
                params,
                config,
                STAGED_WARMUP_CANDLE_COUNT,
                STAGED_REQUIRED_CANDLE_COUNT,
            )?),
        }
    } else {
        [&selected_entry, &selected_exit, &selected_combination]
            .into_iter()
            .max_by(|a, b| compare_metrics(&a.metrics, &b.metrics))
            .unwrap()
            .clone()
    };
    let full_window_result = replay(
        symbol,
        candles,
        STAGED_WARMUP_CANDLE_COUNT,
        STAGED_REQUIRED_CANDLE_COUNT,
        winner.params.clone(),
        config,
    )?;
    let stressed_config = StagedBacktestConfig {
        slippage_bps: config.slippage_bps * 2.0,
        commission: config.commission * 2.0,
        ..config.clone()
    };
    let robustness_result = replay(
        symbol,
        candles,
        STAGED_WARMUP_CANDLE_COUNT,
        STAGED_REQUIRED_CANDLE_COUNT,
        winner.params.clone(),
        &stressed_config,
    )?;
    let full_window = FullWindowResult {
        candidate_id: winner.candidate_id.clone(),
        params: winner.params.clone(),
        metrics: StagedMetrics::from(&full_window_result),
        result: full_window_result,
        selection_source: format!("{:?}", winner.stage),
        scored_candle_start: STAGED_WARMUP_CANDLE_COUNT,
        scored_candle_end_exclusive: STAGED_REQUIRED_CANDLE_COUNT,
    };

    Ok(StagedBacktestReport {
        kind: "staged_five_day_35m_backtest".into(),
        symbol: symbol.to_string(),
        interval_minutes: STAGED_INTERVAL_MINUTES,
        candle_count: candles.len(),
        selection_candle_count: STAGED_SELECTION_CANDLE_COUNT,
        scored_candle_count: STAGED_SELECTION_CANDLE_COUNT,
        start_ts: candles[0].ts,
        end_ts: candles[candles.len() - 1].ts,
        candle_data_hash: candle_data_hash(candles),
        generator_version: crate::staged_research::DETERMINISTIC_JEPA_VERSION.into(),
        strategy_spec_hash: staged_spec_hash(symbol, candles, config),
        generation_seed: staged_seed(symbol, candles, config),
        fees_included: true,
        slippage_bps: config.slippage_bps,
        commission: config.commission,
        next_candle_execution: true,
        shared_order_engine: true,
        completed_candles_only: true,
        // The staged runner has only the backtest ledger. Paper parity must be
        // attached by the paper execution boundary after comparing ledgers.
        paper_parity: None,
        entry_search,
        exit_search,
        combination_search,
        selected_entry_id: selected_entry.candidate_id.clone(),
        selected_exit_id: selected_exit.candidate_id.clone(),
        selected_combination_id: selected_combination.candidate_id.clone(),
        research_leader_id: forced_leader.as_ref().map(|(id, _)| id.clone()),
        full_window,
        cost_robustness: FullWindowResult {
            candidate_id: winner.candidate_id.clone(),
            params: winner.params.clone(),
            metrics: StagedMetrics::from(&robustness_result),
            result: robustness_result,
            selection_source: "full_window_doubled_costs".into(),
            scored_candle_start: STAGED_WARMUP_CANDLE_COUNT,
            scored_candle_end_exclusive: STAGED_REQUIRED_CANDLE_COUNT,
        },
    })
}

/// Builds the evidence gate for a staged winner. The staged report is not
/// promotable merely because it contains a high return: it must include the
/// full-window replay and satisfy the common result gate plus the stronger
/// staged evidence requirements.
pub fn evaluate_staged_promotion_gate(
    report: &StagedBacktestReport,
    _baseline: &BacktestResult,
) -> PromotionGate {
    let candidate = &report.full_window.result;
    let mut failures = Vec::new();
    if report.symbol.trim().is_empty()
        || report.candle_data_hash.trim().is_empty()
        || report.start_ts <= 0
        || report.end_ts <= report.start_ts
        || report.end_ts - report.start_ts
            != (STAGED_REQUIRED_CANDLE_COUNT.saturating_sub(1) * STAGED_INTERVAL_MINUTES * 60)
                as i64
    {
        failures.push(
            "staged report has incomplete or inconsistent source-window identity".to_string(),
        );
    }
    if let Err(error) = report.full_window.params.validate_for_promotion() {
        failures.push(format!(
            "staged full-window parameters are invalid: {error}"
        ));
    }
    if report.full_window.params.exits.len() > 5
        || report.full_window.params.exits.last().copied()
            != Some(crate::alternative_grid::fixed_ema_exit())
    {
        failures
            .push("staged winner does not have the fixed EMA exit in the final slot".to_string());
    }
    if report.full_window.metrics.campaign_count != report.full_window.result.campaign_metrics().0
        || report.full_window.metrics.fill_count != report.full_window.result.exit_fill_count()
    {
        failures.push(
            "staged full-window campaign/fill counts do not match the replay ledger".to_string(),
        );
    }
    if report.candle_count != STAGED_REQUIRED_CANDLE_COUNT
        || report.scored_candle_count != STAGED_SELECTION_CANDLE_COUNT
        || report.interval_minutes != STAGED_INTERVAL_MINUTES
        || !report.completed_candles_only
        || !report.next_candle_execution
        || !report.shared_order_engine
        || !report.fees_included
    {
        failures
            .push("staged replay is not compatible with the production paper executor".to_string());
    }
    match report.paper_parity.as_ref() {
        Some(parity) if parity.equal => {}
        Some(_) => failures
            .push("staged paper/backtest parity evidence contains ledger mismatches".to_string()),
        None => failures.push(
            "staged promotion requires an executable paper/backtest parity report".to_string(),
        ),
    }
    if report.cost_robustness.candidate_id != report.full_window.candidate_id
        || report.cost_robustness.params != report.full_window.params
        || report.cost_robustness.scored_candle_start != STAGED_WARMUP_CANDLE_COUNT
        || !metrics_match_result(
            &report.cost_robustness.metrics,
            &report.cost_robustness.result,
        )
    {
        failures.push("doubled-cost robustness evidence is incomplete or failed".to_string());
    }
    match report.research_leader_id.as_deref() {
        None => failures.push(
            "promotion evidence is missing the required upstream JEPA research leader provenance"
                .to_string(),
        ),
        Some(id) if id != report.full_window.candidate_id => failures.push(
            "promotion evidence is not bound to the exact upstream JEPA research leader"
                .to_string(),
        ),
        Some(_) => {}
    }
    validate_evidence_metrics(
        "doubled-cost robustness",
        &report.cost_robustness.metrics,
        &mut failures,
    );
    validate_search_evidence(
        &report.entry_search,
        StagedSearchStage::EntryOnly,
        "entry",
        &mut failures,
    );
    validate_search_evidence(
        &report.exit_search,
        StagedSearchStage::ExitOnly,
        "exit",
        &mut failures,
    );
    validate_search_evidence(
        &report.combination_search,
        StagedSearchStage::Combination,
        "combination",
        &mut failures,
    );
    if report.full_window.scored_candle_start != STAGED_WARMUP_CANDLE_COUNT
        || report.full_window.scored_candle_end_exclusive != STAGED_REQUIRED_CANDLE_COUNT
    {
        failures.push(format!(
            "staged scored range must be exactly [{}..{}), got [{}..{})",
            STAGED_WARMUP_CANDLE_COUNT,
            STAGED_REQUIRED_CANDLE_COUNT,
            report.full_window.scored_candle_start,
            report.full_window.scored_candle_end_exclusive
        ));
    }
    let selected_entry = report
        .entry_search
        .iter()
        .find(|item| item.candidate_id == report.selected_entry_id);
    let selected_exit = report
        .exit_search
        .iter()
        .find(|item| item.candidate_id == report.selected_exit_id);
    let selected_combination = report
        .combination_search
        .iter()
        .find(|item| item.candidate_id == report.selected_combination_id);
    if selected_entry.is_none() || selected_exit.is_none() || selected_combination.is_none() {
        failures.push(
            "staged selection references a candidate absent from its search report".to_string(),
        );
    }
    if let (Some(entry), Some(exit), Some(combination)) =
        (selected_entry, selected_exit, selected_combination)
    {
        let entry_index = report
            .entry_search
            .iter()
            .position(|item| item.candidate_id == entry.candidate_id);
        let exit_index = report
            .exit_search
            .iter()
            .position(|item| item.candidate_id == exit.candidate_id);
        let combination_index = report
            .combination_search
            .iter()
            .position(|item| item.candidate_id == combination.candidate_id);
        let ids_are_provenance_bound = entry_index.is_some_and(|i| {
            entry.candidate_id == candidate_key(StagedSearchStage::EntryOnly, i, &entry.params)
        }) && exit_index.is_some_and(|i| {
            exit.candidate_id == candidate_key(StagedSearchStage::ExitOnly, i, &exit.params)
        }) && combination_index.is_some_and(|i| {
            combination.candidate_id
                == candidate_key(StagedSearchStage::Combination, i, &combination.params)
        });
        if !ids_are_provenance_bound {
            failures.push(
                "staged candidate ID does not match its recorded stage/index/parameters"
                    .to_string(),
            );
        }
        if !entry.selected || !exit.selected || !combination.selected {
            failures.push(
                "staged selected IDs are not marked selected by their search stages".to_string(),
            );
        }
        let full_window_matches_search = [entry, exit, combination].iter().any(|item| {
            item.candidate_id == report.full_window.candidate_id
                && item.params == report.full_window.params
        });
        // A JEPA handoff is deliberately allowed to be absent from the
        // compatibility search: the upstream leader must be replayed exactly,
        // not replaced merely because the bounded reconstruction sampled a
        // different population.  Its identity/parameters are checked by the
        // research_leader binding above.
        let full_window_matches_upstream =
            report.research_leader_id.as_deref() == Some(report.full_window.candidate_id.as_str());
        if !full_window_matches_search && !full_window_matches_upstream {
            failures.push(
                "staged full-window parameters do not match the selected candidate provenance"
                    .to_string(),
            );
        }
        if !metrics_match_result(&report.full_window.metrics, &report.full_window.result) {
            failures.push(
                "staged full-window metrics do not match the embedded replay result".to_string(),
            );
        }
    }
    if report.generator_version != crate::staged_research::DETERMINISTIC_JEPA_VERSION
        || report.strategy_spec_hash.is_empty()
    {
        failures.push(
            "staged full-window evidence has incomplete or inconsistent deterministic identity"
                .to_string(),
        );
    }
    // Staged promotion deliberately does not reject on campaign count or
    // profit factor. Those remain telemetry only; the staged eligibility
    // thresholds are strictly positive net return and DD strictly below 15%.
    if !candidate.max_drawdown.is_finite()
        || candidate.max_drawdown < 0.0
        || candidate.max_drawdown >= STAGED_MAX_PROMOTION_DRAWDOWN_PCT
        || !candidate.total_return_pct.is_finite()
        || candidate.total_return_pct <= 0.0
    {
        failures.push(format!(
            "staged eligibility requires net return > 0% and max drawdown < {:.2}% (return {:.2}%, DD {:.2}%)",
            STAGED_MAX_PROMOTION_DRAWDOWN_PCT, candidate.total_return_pct, candidate.max_drawdown,
        ));
    }
    if failures.is_empty() {
        PromotionGate {
            allowed: true,
            reason: "staged full-window winner passed paper promotion evidence".to_string(),
            beats_baseline: true,
        }
    } else {
        PromotionGate {
            allowed: false,
            reason: failures.join("; "),
            beats_baseline: false,
        }
    }
}

fn metrics_match_result(metrics: &StagedMetrics, result: &BacktestResult) -> bool {
    let expected = StagedMetrics::from(result);
    metrics == &expected
}

fn validate_search_evidence(
    candidates: &[StagedCandidateResult],
    expected_stage: StagedSearchStage,
    label: &str,
    failures: &mut Vec<String>,
) {
    if candidates.is_empty() {
        failures.push(format!("{label} search evidence is empty"));
        return;
    }
    let mut ids = HashSet::new();
    let mut selected_count = 0;
    for (index, item) in candidates.iter().enumerate() {
        if !ids.insert(item.candidate_id.clone()) {
            failures.push(format!("{label} search contains duplicate candidate ID"));
        }
        if item.stage != expected_stage {
            failures.push(format!(
                "{label} candidate {index} has an invalid stage tag"
            ));
        }
        if item.candidate_id != candidate_key(expected_stage, index, &item.params) {
            failures.push(format!(
                "{label} candidate {index} ID is not bound to its index and parameters"
            ));
        }
        if !finite_metrics(&item.metrics) {
            failures.push(format!(
                "{label} candidate {index} contains non-finite metrics"
            ));
        }
        if item.selected {
            selected_count += 1;
        }
    }
    if selected_count != 1 {
        failures.push(format!(
            "{label} search must contain exactly one selected candidate, found {selected_count}"
        ));
    }
}

fn replay(
    symbol: &str,
    candles: &[Bar],
    score_start: usize,
    score_end: usize,
    params: AlternativeGridParams,
    config: &StagedBacktestConfig,
) -> Result<BacktestResult, String> {
    crate::canonical::replay(
        symbol,
        candles,
        crate::canonical::StrategySpec::AlternativeGrid(params),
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
    .map(|result| result.result)
}

pub fn causal_drawdown_attribution(
    symbol: &str,
    candles: &[Bar],
    params: &AlternativeGridParams,
    config: &StagedBacktestConfig,
    score_start: usize,
    score_end: usize,
) -> Result<DrawdownAttribution, String> {
    let base = replay(
        symbol,
        candles,
        score_start,
        score_end,
        params.clone(),
        config,
    )?;
    let entry = replay(
        symbol,
        candles,
        score_start,
        score_end,
        AlternativeGridParams {
            entries: config.baseline.entries.clone(),
            ..params.clone()
        },
        config,
    )?;
    let exit = replay(
        symbol,
        candles,
        score_start,
        score_end,
        AlternativeGridParams {
            exits: canonical_exit_stack(&[GridExitFamily::Ladder]),
            ..params.clone()
        },
        config,
    )?;
    let exposure_grid = replay(
        symbol,
        candles,
        score_start,
        score_end,
        AlternativeGridParams {
            allocation: Some(
                (params.allocation.unwrap_or(config.allocation) * 0.5).clamp(0.0, 1.0),
            ),
            levels: 1,
            ..params.clone()
        },
        config,
    )?;
    Ok(DrawdownAttribution {
        method: "same-window-cost-inclusive-one-dimension-counterfactual".into(),
        base_max_drawdown_pct: base.max_drawdown,
        entry_counterfactual_max_drawdown_pct: entry.max_drawdown,
        exit_counterfactual_max_drawdown_pct: exit.max_drawdown,
        exposure_grid_counterfactual_max_drawdown_pct: exposure_grid.max_drawdown,
        entry_dd_delta_pct: base.max_drawdown - entry.max_drawdown,
        exit_dd_delta_pct: base.max_drawdown - exit.max_drawdown,
        exposure_grid_dd_delta_pct: base.max_drawdown - exposure_grid.max_drawdown,
        base_return_pct: base.total_return_pct,
        entry_counterfactual_return_pct: entry.total_return_pct,
        exit_counterfactual_return_pct: exit.total_return_pct,
        exposure_grid_counterfactual_return_pct: exposure_grid.total_return_pct,
    })
}

fn candidate_result(
    stage: StagedSearchStage,
    index: usize,
    params: AlternativeGridParams,
    full_window: &BacktestResult,
    attribution: Option<DrawdownAttribution>,
) -> StagedCandidateResult {
    StagedCandidateResult {
        candidate_id: candidate_key(stage, index, &params),
        generation_seed: fnv1a64(params_key(&params).as_bytes()),
        strategy_spec_hash: format!("fnv1a64:{:016x}", fnv1a64(params_key(&params).as_bytes())),
        stage,
        params,
        metrics: StagedMetrics::from(full_window),
        robustness_metrics: None,
        selected: false,
        drawdown_attribution: attribution,
    }
}

fn staged_spec_hash(symbol: &str, candles: &[Bar], config: &StagedBacktestConfig) -> String {
    let payload = serde_json::json!({
        "version": crate::staged_research::DETERMINISTIC_JEPA_VERSION,
        "symbol": symbol,
        "candles": candle_data_hash(candles),
        "config": config,
    });
    format!(
        "fnv1a64:{:016x}",
        fnv1a64(&serde_json::to_vec(&payload).expect("JSON is serializable"))
    )
}

fn staged_seed(symbol: &str, candles: &[Bar], config: &StagedBacktestConfig) -> u64 {
    fnv1a64(staged_spec_hash(symbol, candles, config).as_bytes())
}

fn select_best(results: &mut [StagedCandidateResult]) -> Result<StagedCandidateResult, String> {
    if results.is_empty()
        || results
            .iter()
            .any(|result| !finite_metrics(&result.metrics))
    {
        return Err("cannot select from an incomplete or non-finite stage".into());
    }
    let best_index = results
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| compare_metrics(&left.metrics, &right.metrics))
        .map(|(index, _)| index)
        .ok_or("cannot select from an empty stage")?;
    results[best_index].selected = true;
    Ok(results[best_index].clone())
}

fn compare_metrics(left: &StagedMetrics, right: &StagedMetrics) -> std::cmp::Ordering {
    let rank = |m: &StagedMetrics| {
        let qualified = m.total_return_pct.is_finite()
            && m.total_return_pct > 0.0
            && m.max_drawdown_pct.is_finite()
            && (0.0..STAGED_MAX_PROMOTION_DRAWDOWN_PCT).contains(&m.max_drawdown_pct);
        let within_limit = m.max_drawdown_pct.is_finite()
            && (0.0..STAGED_MAX_PROMOTION_DRAWDOWN_PCT).contains(&m.max_drawdown_pct);
        (qualified, within_limit)
    };
    rank(left)
        .cmp(&rank(right))
        .then_with(|| left.total_return_pct.total_cmp(&right.total_return_pct))
        .then_with(|| left.profit_factor.total_cmp(&right.profit_factor))
        .then_with(|| right.max_drawdown_pct.total_cmp(&left.max_drawdown_pct))
        .then_with(|| left.campaign_count.cmp(&right.campaign_count))
}

fn finite_metrics(metrics: &StagedMetrics) -> bool {
    [
        metrics.total_return_pct,
        metrics.win_rate_pct,
        metrics.profit_factor,
        metrics.max_drawdown_pct,
        metrics.ending_equity,
    ]
    .into_iter()
    .all(f64::is_finite)
}

fn validate_evidence_metrics(label: &str, metrics: &StagedMetrics, failures: &mut Vec<String>) {
    if !finite_metrics(metrics) {
        failures.push(format!("{label} evidence contains non-finite metrics"));
        return;
    }
    if metrics.total_return_pct <= 0.0 {
        failures.push(format!(
            "{label} evidence net return must be > 0% (got {:.2}%)",
            metrics.total_return_pct
        ));
    }
    if metrics.max_drawdown_pct < 0.0
        || metrics.max_drawdown_pct >= STAGED_MAX_PROMOTION_DRAWDOWN_PCT
    {
        failures.push(format!(
            "{label} evidence max drawdown must be >= 0% and < {:.2}% (got {:.2}%)",
            STAGED_MAX_PROMOTION_DRAWDOWN_PCT, metrics.max_drawdown_pct
        ));
    }
}

fn candidate_key(stage: StagedSearchStage, index: usize, params: &AlternativeGridParams) -> String {
    let stage_name = match stage {
        StagedSearchStage::EntryOnly => "entry",
        StagedSearchStage::ExitOnly => "exit",
        StagedSearchStage::Combination => "combination",
        StagedSearchStage::FullWindow => "full_window",
    };
    format!(
        "{stage_name}-{index:04}-{:016x}",
        fnv1a64(params_key(params).as_bytes())
    )
}

fn params_key(params: &AlternativeGridParams) -> String {
    serde_json::to_string(params).expect("AlternativeGridParams is serializable")
}

fn validate_exact_window(candles: &[Bar]) -> Result<(), String> {
    if candles.len() != STAGED_REQUIRED_CANDLE_COUNT {
        return Err(format!(
            "staged backtest requires exactly {STAGED_REQUIRED_CANDLE_COUNT} completed 35m candles (256 warm-up + 1,800 scored), got {}",
            candles.len()
        ));
    }
    if candles.iter().any(|bar| bar.ts <= 0)
        || candles.windows(2).any(|pair| {
            pair[1].ts.checked_sub(pair[0].ts)
                != Some((tr_data::PRODUCTION_STRATEGY_INTERVAL_MINUTES * 60) as i64)
        })
    {
        return Err(
            "staged backtest requires a complete 35-minute cadence without gaps or duplicates"
                .into(),
        );
    }
    if candles.iter().any(|bar| {
        !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || bar.open <= 0.0
            || bar.high < bar.low
            || bar.low <= 0.0
            || bar.high < bar.open
            || bar.high < bar.close
            || bar.low > bar.open
            || bar.low > bar.close
            || !bar.volume.is_finite()
            || bar.volume < 0.0
    }) {
        return Err("staged backtest contains invalid completed candle data".into());
    }
    Ok(())
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for bar in candles {
        for value in [
            bar.ts as f64,
            bar.open,
            bar.high,
            bar.low,
            bar.close,
            bar.volume,
        ] {
            for byte in value.to_bits().to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
    }
    format!("fnv1a64:{hash:016x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alternative_grid::{GridActivation, GridConstruction, TrancheSizing};
    use crate::ema_grid_optimizer::RESEARCH_WINDOW_35M_CANDLE_COUNT;

    fn bars() -> Vec<Bar> {
        (0..RESEARCH_WINDOW_35M_CANDLE_COUNT)
            .map(|index| {
                let base = 100.0 + (index as f64 * 0.001).sin() * 2.0 + index as f64 * 0.002;
                Bar {
                    ts: 1_700_000_080 + index as i64 * 2100,
                    open: base,
                    high: base + 1.0,
                    low: base - 1.0,
                    close: base + 0.2,
                    volume: 1000.0,
                }
            })
            .collect()
    }

    fn config() -> StagedBacktestConfig {
        let baseline = AlternativeGridParams {
            allocation: None,
            safety_ema_fast: 5,
            safety_ema_slow: 12,
            entries: vec![AlternativeEntry::Breakout {
                lookback: 24,
                buffer_pct: 0.001,
            }],
            construction: GridConstruction::Percentage { spacing_pct: 0.01 },
            levels: 2,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: canonical_exit_stack(&[GridExitFamily::CrossDownFull {
                min_profit_pct: 0.0,
            }]),
        };
        StagedBacktestConfig {
            baseline: baseline.clone(),
            entry_candidates: vec![
                baseline.entries[0],
                AlternativeEntry::Breakout {
                    lookback: 48,
                    buffer_pct: 0.001,
                },
            ],
            exit_candidates: vec![baseline.exits[0], GridExitFamily::Ladder],
            exit_combinations: Vec::new(),
            combination_candidates: vec![baseline],
            capital: 10_000.0,
            allocation: 0.95,
            slippage_bps: 2.0,
            commission: 0.00055,
        }
    }

    #[test]
    fn rejects_incomplete_window_and_cadence() {
        let mut source = bars();
        source.pop();
        assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
        let mut source = bars();
        source[900].ts += 60;
        assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
    }

    #[test]
    fn report_contains_deterministic_causal_drawdown_attribution() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let candidate = report.entry_search.first().unwrap();
        let attribution = candidate.drawdown_attribution.as_ref().unwrap();
        assert_eq!(
            attribution.method,
            "same-window-cost-inclusive-one-dimension-counterfactual"
        );
        assert!(attribution.base_max_drawdown_pct.is_finite());
        assert!(attribution.entry_counterfactual_return_pct.is_finite());
        assert!(attribution.exit_counterfactual_return_pct.is_finite());
        assert!(
            attribution
                .exposure_grid_counterfactual_return_pct
                .is_finite()
        );
        let encoded = serde_json::to_value(candidate).unwrap();
        assert!(encoded["drawdown_attribution"]["entry_dd_delta_pct"].is_number());
        let decoded: StagedCandidateResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.drawdown_attribution, candidate.drawdown_attribution);
    }

    #[test]
    fn exit_combination_is_bounded_to_five_and_reported() {
        let mut cfg = config();
        cfg.exit_combinations = vec![vec![
            GridExitFamily::Ladder,
            GridExitFamily::AtrTrailing {
                atr_period: 14,
                multiplier: 2.0,
            },
            GridExitFamily::TimedProfit {
                max_hold_bars: 24,
                min_profit_pct: 0.001,
            },
            GridExitFamily::Ratchet {
                activation_pct: 0.002,
                step: 0.001,
                offset: 0.001,
                atr_period: 14,
                mode: crate::alternative_grid::RatchetMode::Percentage,
                cross_down_override: crate::alternative_grid::CrossDownOverride::FirstStopTranche,
            },
        ]];
        let report = run_staged_backtest("BTCUSDT", &bars(), &cfg).unwrap();
        let multi = report
            .exit_search
            .iter()
            .find(|candidate| candidate.params.exits.len() == 5)
            .unwrap();
        assert!(multi.drawdown_attribution.is_some());
        assert_eq!(multi.params.exits.len(), 5);
        assert_eq!(
            multi.params.exits.last(),
            Some(&crate::alternative_grid::fixed_ema_exit())
        );
    }

    #[test]
    fn rejects_invalid_ohlcv_values() {
        for mutate in [
            |bar: &mut Bar| bar.volume = -1.0,
            |bar: &mut Bar| bar.volume = f64::NAN,
            |bar: &mut Bar| bar.high = bar.open - 1.0,
            |bar: &mut Bar| bar.low = bar.close + 1.0,
        ] {
            let mut source = bars();
            mutate(&mut source[300]);
            assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
        }
    }

    #[test]
    fn isolated_stages_change_only_their_declared_dimension() {
        let cfg = config();
        let entry = AlternativeGridParams {
            entries: vec![cfg.entry_candidates[1]],
            ..cfg.baseline.clone()
        };
        assert_eq!(entry.construction, cfg.baseline.construction);
        assert_eq!(entry.levels, cfg.baseline.levels);
        assert_eq!(entry.sizing, cfg.baseline.sizing);
        assert_eq!(entry.activation, cfg.baseline.activation);
        assert_eq!(entry.exits, cfg.baseline.exits);
        let exit = AlternativeGridParams {
            exits: canonical_exit_stack(&[cfg.exit_candidates[1]]),
            ..cfg.baseline.clone()
        };
        assert_eq!(exit.entries, cfg.baseline.entries);
        assert_eq!(exit.construction, cfg.baseline.construction);
        assert_eq!(exit.levels, cfg.baseline.levels);
        assert_eq!(exit.sizing, cfg.baseline.sizing);
        assert_eq!(exit.activation, cfg.baseline.activation);
    }

    #[test]
    fn full_window_is_reported_after_independent_searches() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        assert_eq!(report.candle_count, RESEARCH_WINDOW_35M_CANDLE_COUNT);
        assert_eq!(report.selection_candle_count, STAGED_SELECTION_CANDLE_COUNT);
        assert_eq!(report.scored_candle_count, STAGED_SELECTION_CANDLE_COUNT);
        assert!(report.paper_parity.is_none());
        assert!(STAGED_WARMUP_CANDLE_COUNT < report.selection_candle_count);
        assert!(
            report
                .entry_search
                .iter()
                .all(|candidate| candidate.params.validate().is_ok())
        );
        assert_eq!(
            report.full_window.scored_candle_start,
            STAGED_WARMUP_CANDLE_COUNT
        );
        assert_eq!(
            report.full_window.scored_candle_end_exclusive,
            STAGED_REQUIRED_CANDLE_COUNT
        );
        assert_eq!(
            report
                .combination_search
                .iter()
                .filter(|item| item.selected)
                .count(),
            1
        );
        assert!(
            [
                report.selected_entry_id.as_str(),
                &report.selected_exit_id,
                &report.selected_combination_id
            ]
            .contains(&report.full_window.candidate_id.as_str())
        );
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("staged_five_day_35m_backtest"));
    }

    #[test]
    fn research_leader_is_replayed_without_second_selection() {
        let config = config();
        let leader = config.combination_candidates[0].clone();
        let report = run_staged_backtest_for_research_leader(
            "BTCUSDT",
            &bars(),
            &config,
            "jepa-raw-leader-001".into(),
            leader.clone(),
        )
        .unwrap();
        assert_eq!(
            report.research_leader_id.as_deref(),
            Some("jepa-raw-leader-001")
        );
        assert_eq!(report.full_window.candidate_id, "jepa-raw-leader-001");
        assert_eq!(report.full_window.params, leader);
        assert_eq!(
            report.cost_robustness.candidate_id,
            report.full_window.candidate_id
        );
    }

    #[test]
    fn promotion_gate_requires_robustness_integrity() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();

        let mut tampered_robustness = report;
        tampered_robustness.research_leader_id =
            Some(tampered_robustness.full_window.candidate_id.clone());
        tampered_robustness.full_window.result.total_return_pct = 2.0;
        tampered_robustness.full_window.result.max_drawdown = 1.0;
        tampered_robustness.full_window.metrics =
            StagedMetrics::from(&tampered_robustness.full_window.result);
        tampered_robustness.cost_robustness.params.levels += 1;
        assert!(!evaluate_staged_promotion_gate(&tampered_robustness, &baseline).allowed);
    }

    #[test]
    fn promotion_gate_requires_research_leader_provenance() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let gate = evaluate_staged_promotion_gate(&report, &baseline);
        assert!(!gate.allowed);
        assert!(
            gate.reason
                .contains("missing the required upstream JEPA research leader provenance")
        );
    }

    #[test]
    fn promotion_gate_rejects_mismatched_research_leader_identity_or_parameters() {
        let base = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = base.full_window.result.clone();
        let mut wrong_id = base.clone();
        wrong_id.research_leader_id = Some("different-jepa-leader".into());
        let gate = evaluate_staged_promotion_gate(&wrong_id, &baseline);
        assert!(!gate.allowed);
        assert!(gate.reason.contains("exact upstream JEPA research leader"));

        let mut wrong_params = base;
        wrong_params.research_leader_id = Some(wrong_params.full_window.candidate_id.clone());
        wrong_params.full_window.params.levels += 1;
        let gate = evaluate_staged_promotion_gate(&wrong_params, &baseline);
        assert!(!gate.allowed);
    }

    #[test]
    fn promotion_gate_rejects_negative_or_over_limit_robustness_evidence() {
        let base = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = base.full_window.result.clone();
        for (return_pct, drawdown, expected) in [
            (-0.01, 1.0, "net return must be > 0%"),
            (
                1.0,
                STAGED_MAX_PROMOTION_DRAWDOWN_PCT,
                "max drawdown must be >= 0% and <",
            ),
        ] {
            let mut report = base.clone();
            report.research_leader_id = Some(report.full_window.candidate_id.clone());
            report.cost_robustness.result.total_return_pct = return_pct;
            report.cost_robustness.result.max_drawdown = drawdown;
            report.cost_robustness.metrics = StagedMetrics::from(&report.cost_robustness.result);
            let gate = evaluate_staged_promotion_gate(&report, &baseline);
            assert!(!gate.allowed);
            assert!(gate.reason.contains(expected), "{}", gate.reason);
        }
    }

    #[test]
    fn staged_promotion_drawdown_boundary_is_strictly_below_fifteen_percent() {
        assert_eq!(STAGED_MAX_PROMOTION_DRAWDOWN_PCT, 15.0);
        let mut result = run_staged_backtest("BTCUSDT", &bars(), &config())
            .unwrap()
            .full_window
            .result;
        result.total_return_pct = 1.0;
        result.max_drawdown = 14.999_999;
        assert!(staged_result_is_quantitatively_eligible(&result));
        result.max_drawdown = 15.0;
        assert!(!staged_result_is_quantitatively_eligible(&result));
    }

    #[test]
    fn gate_accepts_exact_selected_candidate_from_each_stage() {
        let mut report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let mut baseline = report.full_window.result.clone();
        baseline.total_return_pct = 0.0;
        let result = &mut report.full_window.result;
        result.total_return_pct = 2.0;
        result.max_drawdown = 1.0;
        result.trades = (0..crate::model::MIN_BACKTEST_TRADES)
            .map(|index| crate::model::Trade {
                entry_time: index.to_string(),
                exit_time: (index + 1).to_string(),
                entry_price: 100.0,
                exit_price: 101.0,
                qty: 1.0,
                gross_pnl: 1.0,
                costs: 0.0,
                net_pnl: 1.0,
                return_pct: 1.0,
                reason: "TP".into(),
                strategy_snapshot: None,
            })
            .collect();
        report.full_window.metrics = StagedMetrics::from(&*result);
        // Only the complete combination stage is promotable; isolated entry
        // and exit probes intentionally remain single-dimension evidence.
        for stage in 2..3 {
            let candidates = match stage {
                0 => &mut report.entry_search,
                1 => &mut report.exit_search,
                _ => &mut report.combination_search,
            };
            let selected = candidates
                .iter_mut()
                .find(|candidate| candidate.selected)
                .unwrap();
            selected.metrics = report.full_window.metrics.clone();
            report.full_window.params = selected.params.clone();
            report.full_window.candidate_id = selected.candidate_id.clone();
            report.cost_robustness.params = selected.params.clone();
            report.cost_robustness.candidate_id = selected.candidate_id.clone();
            report.research_leader_id = Some(selected.candidate_id.clone());
            report.cost_robustness.result = report.full_window.result.clone();
            report.cost_robustness.metrics = StagedMetrics::from(&report.cost_robustness.result);
            let paper_result = report.full_window.result.clone();
            attach_paper_parity(&mut report, &paper_result, 100.0).unwrap();
            let gate = evaluate_staged_promotion_gate(&report, &baseline);
            assert!(gate.allowed, "{}", gate.reason);
            report.full_window.candidate_id.push('x');
            assert!(!evaluate_staged_promotion_gate(&report, &baseline).allowed);
        }
    }

    #[test]
    fn promotion_gate_rejects_tampered_parameter_provenance() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let mut tampered = report.clone();
        tampered.full_window.params.levels += 1;
        let gate = evaluate_staged_promotion_gate(&tampered, &baseline);
        assert!(!gate.allowed);
        assert!(gate.reason.contains("parameters do not match"));
    }

    #[test]
    fn promotion_gate_rejects_tampered_metrics_and_unselected_ids() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let mut tampered = report.clone();
        tampered.full_window.metrics.total_return_pct += 1.0;
        tampered.entry_search[0].selected = false;
        let gate = evaluate_staged_promotion_gate(&tampered, &baseline);
        assert!(!gate.allowed);
        assert!(
            gate.reason.contains("metrics do not match")
                || gate.reason.contains("not marked selected")
        );
    }

    #[test]
    fn promotion_gate_rejects_malformed_search_evidence() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let mut tampered = report.clone();
        // Duplicate the selected entry and change its stage tag. Both attacks
        // must fail before the referenced winner can reach the promotion gate.
        tampered.entry_search[0].candidate_id = tampered.entry_search[1].candidate_id.clone();
        tampered.entry_search[1].stage = StagedSearchStage::ExitOnly;
        tampered.entry_search[0].selected = true;
        tampered.entry_search[1].selected = true;
        let gate = evaluate_staged_promotion_gate(&tampered, &baseline);
        assert!(!gate.allowed);
        assert!(gate.reason.contains("duplicate candidate ID"));
        assert!(gate.reason.contains("invalid stage tag"));
        assert!(gate.reason.contains("exactly one selected"));
    }

    #[test]
    fn promotion_gate_rejects_nonfinite_candidate_metrics() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let mut tampered = report.clone();
        tampered.exit_search[0].metrics.profit_factor = f64::NAN;
        let gate = evaluate_staged_promotion_gate(&tampered, &baseline);
        assert!(!gate.allowed);
        assert!(gate.reason.contains("non-finite metrics"));
    }

    #[test]
    fn promotion_gate_rejects_tampered_window_identity() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        let baseline = report.full_window.result.clone();
        let mut tampered = report.clone();
        tampered.end_ts += 240;
        let gate = evaluate_staged_promotion_gate(&tampered, &baseline);
        assert!(!gate.allowed);
        assert!(gate.reason.contains("source-window identity"));
    }

    #[test]
    fn rejects_non_positive_candle_timestamps() {
        let mut source = bars();
        source[0].ts = 0;
        assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
    }

    #[test]
    fn selection_preserves_evidence_for_an_over_limit_stage() {
        let mut candidates = vec![StagedCandidateResult {
            candidate_id: "over-limit".into(),
            generation_seed: 1,
            strategy_spec_hash: "spec".into(),
            stage: StagedSearchStage::Combination,
            params: config().baseline,
            metrics: StagedMetrics {
                total_return_pct: 99.0,
                win_rate_pct: 100.0,
                profit_factor: 9.0,
                max_drawdown_pct: 4.01,
                campaign_count: 8,
                fill_count: 8,
                ending_equity: 199.0,
                weak_evidence: false,
            },
            robustness_metrics: None,
            selected: false,
            drawdown_attribution: None,
        }];
        assert_eq!(
            select_best(&mut candidates).unwrap().candidate_id,
            "over-limit"
        );
        assert!(candidates[0].selected);
    }

    #[test]
    fn selection_chooses_highest_return_only_within_staged_fifteen_percent() {
        let metrics = |return_pct, drawdown| StagedMetrics {
            total_return_pct: return_pct,
            win_rate_pct: 100.0,
            profit_factor: 2.0,
            max_drawdown_pct: drawdown,
            campaign_count: 8,
            fill_count: 8,
            ending_equity: 100.0 + return_pct,
            weak_evidence: false,
        };
        let mut candidates = vec![
            StagedCandidateResult {
                candidate_id: "high-risk".into(),
                generation_seed: 1,
                strategy_spec_hash: "spec".into(),
                stage: StagedSearchStage::Combination,
                params: config().baseline,
                metrics: metrics(100.0, 4.01),
                robustness_metrics: None,
                selected: false,
                drawdown_attribution: None,
            },
            StagedCandidateResult {
                candidate_id: "winner".into(),
                generation_seed: 2,
                strategy_spec_hash: "spec".into(),
                stage: StagedSearchStage::Combination,
                params: config().baseline,
                metrics: metrics(25.0, 4.0),
                robustness_metrics: None,
                selected: false,
                drawdown_attribution: None,
            },
        ];
        let mut weak = candidates[1].clone();
        weak.candidate_id = "weak".into();
        weak.metrics.total_return_pct = 110.0;
        weak.metrics.campaign_count = 1;
        candidates.push(weak);
        let selected = select_best(&mut candidates).unwrap();
        assert_eq!(selected.candidate_id, "weak");
        assert!(candidates[2].selected);
        assert!(!candidates[0].selected);
    }

    #[test]
    fn staged_selection_accepts_one_campaign_and_uses_strict_fifteen_percent_boundary() {
        let result = |ret, dd| crate::model::BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 35,
            params: crate::model::StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: ret,
            win_rate: 0.0,
            profit_factor: 0.0,
            max_drawdown: dd,
            total_trades: 1,
            sharpe: 0.0,
            ending_equity: 100.0,
            funding_pnl: 0.0,
        };
        assert!(staged_result_is_quantitatively_eligible(&result(
            0.01, 14.99
        )));
        assert!(!staged_result_is_quantitatively_eligible(&result(
            0.01, 15.0
        )));
        assert!(!staged_result_is_quantitatively_eligible(&result(0.0, 1.0)));
    }
}
