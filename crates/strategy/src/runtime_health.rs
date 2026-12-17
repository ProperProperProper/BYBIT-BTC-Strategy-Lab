//! Runtime watchdog for unattended research and JEPA operation.
//!
//! This is deliberately independent of candidate ranking.  A quiet market is
//! valid; a silent worker, stale data source, corrupt JEPA state, or repeated
//! zero-opportunity cycle is an operational fault.  The watchdog only chooses
//! bounded recovery intents.  It never turns weak evidence into a promotion.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RuntimeFault {
    StaleMarketData,
    StaleResearch,
    WorkerStuck,
    JepaUnavailable,
    ResearchNoOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RuntimeRepair {
    QuarantineAndRebuildData,
    RebuildJepaFromCompletedCandles,
    RestartResearchCycle,
    PauseFailClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeHealthInput {
    pub now_ts: i64,
    pub last_data_ts: Option<i64>,
    pub last_research_attempt_ts: Option<i64>,
    pub last_research_completed_ts: Option<i64>,
    pub worker_inflight: bool,
    pub worker_started_ts: Option<i64>,
    pub jepa_samples: usize,
    pub jepa_forecast_available: bool,
    pub opportunity_count: usize,
    pub trade_count: usize,
}

pub const MAX_DATA_AGE_SECS: i64 = 15 * 60;
pub const MAX_RESEARCH_AGE_SECS: i64 = 2 * 60 * 60;
pub const MAX_WORKER_RUNTIME_SECS: i64 = 90 * 60;

pub fn health_faults(input: RuntimeHealthInput) -> Vec<RuntimeFault> {
    let age = |ts: Option<i64>| ts.map(|v| input.now_ts.saturating_sub(v));
    let mut faults = Vec::new();
    if age(input.last_data_ts).is_none_or(|v| v > MAX_DATA_AGE_SECS) {
        faults.push(RuntimeFault::StaleMarketData);
    }
    if input.worker_inflight
        && age(input.worker_started_ts).is_none_or(|v| v > MAX_WORKER_RUNTIME_SECS)
    {
        faults.push(RuntimeFault::WorkerStuck);
    }
    if !input.worker_inflight
        && age(input.last_research_attempt_ts).is_none_or(|v| v > MAX_RESEARCH_AGE_SECS)
    {
        faults.push(RuntimeFault::StaleResearch);
    }
    if input.jepa_samples == 0 || !input.jepa_forecast_available {
        faults.push(RuntimeFault::JepaUnavailable);
    }
    // No-op means the complete cycle observed no opportunities and no trades.
    // It is only a prompt to broaden/restart research, never a safety failure.
    if !input.worker_inflight
        && input.opportunity_count == 0
        && input.trade_count == 0
        && input.last_research_completed_ts.is_some()
    {
        faults.push(RuntimeFault::ResearchNoOp);
    }
    faults
}

pub const fn repair_for(fault: RuntimeFault) -> RuntimeRepair {
    match fault {
        RuntimeFault::StaleMarketData => RuntimeRepair::QuarantineAndRebuildData,
        RuntimeFault::JepaUnavailable => RuntimeRepair::RebuildJepaFromCompletedCandles,
        RuntimeFault::StaleResearch | RuntimeFault::ResearchNoOp => {
            RuntimeRepair::RestartResearchCycle
        }
        RuntimeFault::WorkerStuck => RuntimeRepair::PauseFailClosed,
    }
}

/// Bridge watchdog decisions into the existing audited remediation executor.
pub const fn remediation_for_repair(
    repair: RuntimeRepair,
) -> crate::evaluation_harness::RemediationAction {
    use crate::evaluation_harness::RemediationAction;
    match repair {
        RuntimeRepair::QuarantineAndRebuildData => RemediationAction::QuarantineAndRebuildData,
        RuntimeRepair::RebuildJepaFromCompletedCandles => {
            RemediationAction::RebuildJepaFromCompletedCandles
        }
        RuntimeRepair::RestartResearchCycle => RemediationAction::RetainTelemetryAndMutateCandidate,
        RuntimeRepair::PauseFailClosed => RemediationAction::PauseFailClosed,
    }
}

pub fn repair_plan(input: RuntimeHealthInput) -> Vec<RuntimeRepair> {
    health_faults(input)
        .into_iter()
        .map(repair_for)
        .fold(Vec::new(), |mut plan, repair| {
            if !plan.contains(&repair) {
                plan.push(repair);
            }
            plan
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> RuntimeHealthInput {
        RuntimeHealthInput {
            now_ts: 10_000,
            last_data_ts: Some(9_950),
            last_research_attempt_ts: Some(9_900),
            last_research_completed_ts: Some(9_900),
            worker_inflight: false,
            worker_started_ts: None,
            jepa_samples: 100,
            jepa_forecast_available: true,
            opportunity_count: 2,
            trade_count: 1,
        }
    }

    #[test]
    fn healthy_low_frequency_market_is_not_a_fault() {
        assert!(health_faults(healthy()).is_empty());
    }

    #[test]
    fn stale_and_corrupt_runtime_produces_repair_plan() {
        let input = RuntimeHealthInput {
            now_ts: 10_000,
            last_data_ts: Some(1),
            last_research_attempt_ts: Some(1),
            last_research_completed_ts: Some(9_000),
            worker_inflight: true,
            worker_started_ts: Some(1),
            jepa_samples: 0,
            jepa_forecast_available: false,
            opportunity_count: 0,
            trade_count: 0,
        };
        let faults = health_faults(input);
        assert!(faults.contains(&RuntimeFault::StaleMarketData));
        assert!(faults.contains(&RuntimeFault::WorkerStuck));
        assert!(faults.contains(&RuntimeFault::JepaUnavailable));
        assert_eq!(
            repair_for(RuntimeFault::WorkerStuck),
            RuntimeRepair::PauseFailClosed
        );
        assert_eq!(
            remediation_for_repair(RuntimeRepair::PauseFailClosed),
            crate::evaluation_harness::RemediationAction::PauseFailClosed
        );
    }

    #[test]
    fn completed_zero_opportunity_cycle_is_researched_not_promoted() {
        let mut input = healthy();
        input.opportunity_count = 0;
        input.trade_count = 0;
        assert!(health_faults(input).contains(&RuntimeFault::ResearchNoOp));
        assert_eq!(
            repair_for(RuntimeFault::ResearchNoOp),
            RuntimeRepair::RestartResearchCycle
        );
    }
}
