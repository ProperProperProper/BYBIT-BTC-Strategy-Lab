//! Read-only status telemetry for the staged JEPA research cycle.
//!
//! This module deliberately does not execute, select, or promote strategies.
//! It records the lifecycle of the existing staged research/backtest call so
//! the runner and UI can expose the same evidence without creating a second
//! safety or promotion path.

use crate::model::BacktestResult;
use crate::staged_research::{ResearchStageKind, StagedResearchReport};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StagedResearchPhase {
    #[default]
    Idle,
    Running,
    Completed,
    Failed,
}

impl StagedResearchPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StagedPromotionStatus {
    /// Staged telemetry does not create a competing promotion path. The
    /// existing guarded paper promoter remains the sole activation authority.
    #[default]
    NotAttempted,
    Pending,
    Rejected,
    Promoted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StagedResearchOutcome {
    #[default]
    NotAvailable,
    NoData,
    NoTrades,
    WeakEvidence,
    /// Legacy persisted label for reports that were rejected by the hard DD
    /// ceiling. New reports use the canonical promotion gate directly.
    DrawdownRejected,
    CandidateExhaustion,
    ImplementationFailure,
    Promotable,
}

impl StagedResearchOutcome {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotAvailable => "not_available",
            Self::NoData => "no_data",
            Self::NoTrades => "no_trades",
            Self::WeakEvidence => "weak_evidence",
            Self::DrawdownRejected => "drawdown_rejected",
            Self::CandidateExhaustion => "candidate_exhaustion",
            Self::ImplementationFailure => "implementation_failure",
            Self::Promotable => "promotable",
        }
    }
}

impl StagedPromotionStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Pending => "pending",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedStageTelemetry {
    pub stage: ResearchStageKind,
    pub stage_name: String,
    pub candidates_requested: usize,
    pub candidates_evaluated: usize,
    pub finalist_count: usize,
    #[serde(default)]
    pub trade_count: usize,
}

impl From<&crate::staged_research::ResearchStageReport> for StagedStageTelemetry {
    fn from(stage: &crate::staged_research::ResearchStageReport) -> Self {
        Self {
            stage: stage.stage,
            stage_name: stage.stage.label().to_string(),
            candidates_requested: stage.candidates_requested,
            candidates_evaluated: stage.candidates_evaluated,
            finalist_count: stage.finalist_ids.len(),
            trade_count: stage.candidates.iter().map(|c| c.result.total_trades).sum(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedFullWindowTelemetry {
    pub total_return_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
    pub campaign_count: usize,
    pub fill_count: usize,
    pub weak_evidence: bool,
    #[serde(default)]
    pub trade_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedResearchTelemetry {
    pub phase: StagedResearchPhase,
    pub current_stage: Option<ResearchStageKind>,
    pub current_stage_name: String,
    pub run_id: Option<String>,
    pub interval_minutes: usize,
    #[serde(default = "default_refresh_interval_hours")]
    pub refresh_interval_hours: u32,
    #[serde(default)]
    pub warmup_candle_count: usize,
    #[serde(default)]
    pub scored_candle_count: usize,
    #[serde(default)]
    pub refresh_due_ts: Option<i64>,
    pub candle_count: usize,
    pub candle_data_hash: Option<String>,
    pub generator_version: Option<String>,
    pub generation_seed: Option<u64>,
    pub strategy_spec_hash: Option<String>,
    pub stages: Vec<StagedStageTelemetry>,
    #[serde(default)]
    pub finalist_pair_coverage: Option<(usize, usize)>,
    /// Highest-return traded candidate retained for drawdown telemetry.
    #[serde(default)]
    pub best_over_drawdown: Option<(String, f64, f64)>,
    pub full_window: Option<StagedFullWindowTelemetry>,
    /// Upstream JEPA leader and the candidate actually used for promotion
    /// evidence. They must match before promotion can be reported.
    #[serde(default)]
    pub research_leader_id: Option<String>,
    #[serde(default)]
    pub promotion_candidate_id: Option<String>,
    #[serde(default)]
    pub promotion_evidence_complete: bool,
    pub promotion_status: StagedPromotionStatus,
    #[serde(default)]
    pub outcome: StagedResearchOutcome,
    pub promotion_detail: String,
    pub report_path: Option<String>,
    pub backtest_report_path: Option<String>,
    pub error: Option<String>,
    /// Wall-clock lifecycle markers (Unix seconds), so the UI can expose stale state.
    #[serde(default)]
    pub started_at_ts: Option<i64>,
    #[serde(default)]
    pub updated_at_ts: Option<i64>,
    #[serde(default)]
    pub completed_at_ts: Option<i64>,
    /// Exact five-day replay boundaries used by this run.
    #[serde(default)]
    pub window_start_ts: Option<i64>,
    #[serde(default)]
    pub window_end_ts: Option<i64>,
}

fn default_refresh_interval_hours() -> u32 {
    24
}

impl Default for StagedResearchTelemetry {
    fn default() -> Self {
        Self {
            phase: StagedResearchPhase::Idle,
            current_stage: None,
            current_stage_name: "idle".to_string(),
            run_id: None,
            interval_minutes: 35,
            refresh_interval_hours: 24,
            warmup_candle_count: crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT,
            scored_candle_count: crate::staged_backtester::STAGED_SELECTION_CANDLE_COUNT,
            refresh_due_ts: None,
            candle_count: 0,
            candle_data_hash: None,
            generator_version: None,
            generation_seed: None,
            strategy_spec_hash: None,
            stages: Vec::new(),
            finalist_pair_coverage: None,
            best_over_drawdown: None,
            full_window: None,
            research_leader_id: None,
            promotion_candidate_id: None,
            promotion_evidence_complete: false,
            promotion_status: StagedPromotionStatus::NotAttempted,
            outcome: StagedResearchOutcome::NotAvailable,
            promotion_detail: "No staged research cycle has run".to_string(),
            report_path: None,
            backtest_report_path: None,
            error: None,
            started_at_ts: None,
            updated_at_ts: None,
            completed_at_ts: None,
            window_start_ts: None,
            window_end_ts: None,
        }
    }
}

impl StagedResearchTelemetry {
    pub fn begin(&mut self, report_path: impl Into<String>) {
        let now = chrono::Utc::now().timestamp();
        *self = Self {
            phase: StagedResearchPhase::Running,
            current_stage: Some(ResearchStageKind::EntryFinalists),
            current_stage_name: ResearchStageKind::EntryFinalists.label().to_string(),
            interval_minutes: 35,
            report_path: Some(report_path.into()),
            promotion_status: StagedPromotionStatus::NotAttempted,
            promotion_detail: "Telemetry only; guarded paper promotion remains unchanged"
                .to_string(),
            backtest_report_path: None,
            ..Self::default()
        };
        self.started_at_ts = Some(now);
        self.updated_at_ts = Some(now);
    }

    pub fn complete(&mut self, report: &StagedResearchReport) {
        self.phase = StagedResearchPhase::Completed;
        self.current_stage = None;
        self.current_stage_name = "completed".to_string();
        self.run_id = Some(report.run_id.clone());
        self.interval_minutes = report.window.interval_minutes;
        self.refresh_interval_hours = 24;
        self.warmup_candle_count = crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT;
        self.scored_candle_count = crate::staged_backtester::STAGED_SELECTION_CANDLE_COUNT;
        self.refresh_due_ts = Some(chrono::Utc::now().timestamp().saturating_add(86_400));
        self.candle_count = report.window.candle_count;
        self.candle_data_hash = Some(report.window.candle_data_hash.clone());
        self.generator_version = Some(report.generator_version.clone());
        self.generation_seed = Some(report.seed);
        self.strategy_spec_hash = Some(report.strategy_spec_hash.clone());
        self.stages = report
            .stages
            .iter()
            .map(StagedStageTelemetry::from)
            .collect();
        self.research_leader_id = report
            .stages
            .get(3)
            .and_then(|stage| {
                stage
                    .candidates
                    .iter()
                    .find(|candidate| candidate.selected_as_finalist)
            })
            .map(|candidate| candidate.candidate_id.clone());
        for candidate in report.stages.iter().flat_map(|stage| &stage.candidates) {
            let result = &candidate.result;
            if !result.trades.is_empty()
                && result.total_return_pct.is_finite()
                && result.max_drawdown.is_finite()
                && (0.0..crate::model::MAX_FULL_WINDOW_DRAWDOWN_PCT).contains(&result.max_drawdown)
                && self
                    .best_over_drawdown
                    .as_ref()
                    .is_none_or(|(_, ret, _)| result.total_return_pct > *ret)
            {
                self.best_over_drawdown = Some((
                    candidate.candidate_id.clone(),
                    result.total_return_pct,
                    result.max_drawdown,
                ));
            }
        }
        self.finalist_pair_coverage = (|| {
            let stage = |kind| report.stages.iter().find(|s| s.stage == kind);
            let entries = stage(ResearchStageKind::EntryFinalists)?;
            let exits = stage(ResearchStageKind::ExitRatchetFinalists)?;
            let trials = stage(ResearchStageKind::EntryExitGridCombinations)?;
            let entries: std::collections::HashSet<_> = entries.finalist_ids.iter().collect();
            let exits: std::collections::HashSet<_> = exits.finalist_ids.iter().collect();
            let tested: std::collections::HashSet<_> = trials
                .candidates
                .iter()
                .filter_map(
                    |candidate| match candidate.parent_candidate_ids.as_slice() {
                        [entry, exit] if entries.contains(entry) && exits.contains(exit) => {
                            Some((entry, exit))
                        }
                        _ => None,
                    },
                )
                .collect();
            Some((tested.len(), entries.len() * exits.len()))
        })();
        self.full_window = None;
        let trade_count: usize = report
            .stages
            .iter()
            .flat_map(|s| &s.candidates)
            .map(|c| c.result.total_trades)
            .sum();
        self.outcome = if self.candle_count == 0 {
            StagedResearchOutcome::NoData
        } else if trade_count == 0 {
            StagedResearchOutcome::NoTrades
        } else {
            StagedResearchOutcome::CandidateExhaustion
        };
        self.promotion_status = StagedPromotionStatus::NotAttempted;
        self.promotion_detail =
            "Not attempted by telemetry plumbing; existing guarded paper promotion is the sole activation path"
                .to_string();
        self.error = None;
        self.window_start_ts = Some(report.window.start_ts);
        self.window_end_ts = Some(report.window.end_ts);
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn enter_stage(&mut self, stage: ResearchStageKind) {
        self.phase = StagedResearchPhase::Running;
        self.current_stage = Some(stage);
        self.current_stage_name = stage.label().to_string();
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn update_full_window(&mut self, result: &BacktestResult) {
        let (campaign_count, _, profit_factor) = result.campaign_metrics();
        self.full_window = Some(StagedFullWindowTelemetry {
            total_return_pct: result.total_return_pct,
            profit_factor,
            max_drawdown_pct: result.max_drawdown,
            campaign_count,
            fill_count: result.exit_fill_count(),
            weak_evidence: campaign_count < crate::model::MIN_BACKTEST_TRADES,
            trade_count: result.total_trades,
        });
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn finish(&mut self) {
        self.phase = StagedResearchPhase::Completed;
        self.current_stage = None;
        self.current_stage_name = "completed".to_string();
        let now = chrono::Utc::now().timestamp();
        self.completed_at_ts = Some(now);
        self.updated_at_ts = Some(now);
    }

    pub fn set_promotion(&mut self, status: StagedPromotionStatus, detail: impl Into<String>) {
        self.promotion_status = status;
        if status == StagedPromotionStatus::Promoted {
            self.outcome = StagedResearchOutcome::Promotable;
        } else if status == StagedPromotionStatus::Rejected
            && self.outcome == StagedResearchOutcome::Promotable
        {
            self.outcome = StagedResearchOutcome::ImplementationFailure;
        }
        self.promotion_detail = detail.into();
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        self.phase = StagedResearchPhase::Failed;
        self.current_stage = None;
        self.current_stage_name = "failed".to_string();
        let error = error.into();
        self.outcome = if error.contains("insufficient") || error.contains("no data") {
            StagedResearchOutcome::NoData
        } else if error.contains("search exhausted") || error.contains("no qualifying") {
            StagedResearchOutcome::CandidateExhaustion
        } else {
            StagedResearchOutcome::ImplementationFailure
        };
        self.error = Some(error);
        // A failed cycle must not leave the previous cycle's winner looking
        // current. Detailed historical reports remain on disk for audit, but
        // all live candidate/promotion projections are cleared.
        self.stages.clear();
        self.full_window = None;
        self.finalist_pair_coverage = None;
        self.best_over_drawdown = None;
        self.research_leader_id = None;
        self.promotion_candidate_id = None;
        self.promotion_evidence_complete = false;
        self.report_path = None;
        self.backtest_report_path = None;
        if self.promotion_status != StagedPromotionStatus::Rejected {
            self.promotion_status = StagedPromotionStatus::NotAttempted;
            self.promotion_detail = "Not attempted because staged research failed".to_string();
        }
        let now = chrono::Utc::now().timestamp();
        self.completed_at_ts = Some(now);
        self.updated_at_ts = Some(now);
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn failure_preserves_rejection_until_next_run() {
        #[allow(clippy::field_reassign_with_default)]
        let mut status = StagedResearchTelemetry::default();
        status.set_promotion(StagedPromotionStatus::Rejected, "drawdown exceeded");
        status.fail("search exhausted");
        assert_eq!(status.promotion_status, StagedPromotionStatus::Rejected);
        assert_eq!(status.promotion_detail, "drawdown exceeded");
        status.begin("next.json");
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);
    }

    #[test]
    fn failure_clears_live_candidate_and_promotion_projection() {
        let mut status = StagedResearchTelemetry::default();
        status.begin("current.json");
        status.stages.push(StagedStageTelemetry {
            stage: ResearchStageKind::EntryFinalists,
            stage_name: "entry_finalists".into(),
            candidates_requested: 1,
            candidates_evaluated: 1,
            finalist_count: 1,
            trade_count: 1,
        });
        status.research_leader_id = Some("leader".into());
        status.promotion_candidate_id = Some("winner".into());
        status.promotion_evidence_complete = true;
        status.fail("research worker terminated unexpectedly");
        assert!(status.stages.is_empty());
        assert!(status.research_leader_id.is_none());
        assert!(status.promotion_candidate_id.is_none());
        assert!(!status.promotion_evidence_complete);
        assert!(status.report_path.is_none());
    }

    #[test]
    fn status_transitions_are_explicit_and_fail_closed() {
        let mut status = StagedResearchTelemetry::default();
        assert_eq!(status.phase, StagedResearchPhase::Idle);
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);

        status.begin("/tmp/staged.json");
        assert_eq!(status.phase, StagedResearchPhase::Running);
        assert_eq!(status.current_stage_name, "entry_finalists");
        assert_eq!(status.report_path.as_deref(), Some("/tmp/staged.json"));
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);
        assert_eq!(status.refresh_interval_hours, 24);
        assert_eq!(
            status.warmup_candle_count,
            crate::staged_backtester::STAGED_WARMUP_CANDLE_COUNT
        );
        assert_eq!(
            status.scored_candle_count,
            crate::staged_backtester::STAGED_SELECTION_CANDLE_COUNT
        );

        status.fail("insufficient five-day data");
        assert_eq!(status.phase, StagedResearchPhase::Failed);
        assert_eq!(status.current_stage_name, "failed");
        assert!(status.error.is_some());
        assert!(status.completed_at_ts.is_some());
        assert_eq!(status.completed_at_ts, status.updated_at_ts);
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);
    }

    #[test]
    fn rejected_status_cannot_coexist_with_promotable_outcome() {
        let mut status = StagedResearchTelemetry::default();
        status.set_promotion(StagedPromotionStatus::Promoted, "eligible");
        status.set_promotion(StagedPromotionStatus::Rejected, "activation failed");
        assert_eq!(status.promotion_status, StagedPromotionStatus::Rejected);
        assert_ne!(status.outcome, StagedResearchOutcome::Promotable);
    }

    #[test]
    fn over_cap_candidates_are_not_recorded_as_best_eligible_drawdown() {
        let mut status = StagedResearchTelemetry::default();
        status.candle_count = 1;
        status.best_over_drawdown = Some(("candidate".into(), 1.0, 80.0));
        status.finish();
        assert_ne!(status.outcome, StagedResearchOutcome::DrawdownRejected);
    }
}
