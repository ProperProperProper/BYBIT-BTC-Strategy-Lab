//! Small deterministic agent loop for coordinating the paper trader.
//!
//! Agents do not place orders or invent signals. They read the shared state,
//! decide which bounded objective is salient, and return an observation or a
//! task for the existing strategy authority to handle.

use crate::hypotheses::{RegisteredHypothesis, apply, registered_hypotheses};
use crate::model::StrategyParams;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    Orchestrator,
    Execution,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentTask {
    ObserveMarket,
    EvaluatePaperExecution,
    RunResearchCycle,
    VerifyCompletion,
}

/// Safe research-time equation language. Agents can rewrite equations using
/// this AST, but cannot emit or execute arbitrary Rust/code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EquationExpr {
    Feature(String),
    Constant(f64),
    Add(Box<Self>, Box<Self>),
    Sub(Box<Self>, Box<Self>),
    Mul(Box<Self>, Box<Self>),
    Div(Box<Self>, Box<Self>),
    Min(Box<Self>, Box<Self>),
    Max(Box<Self>, Box<Self>),
    Abs(Box<Self>),
    Lag(Box<Self>, usize),
    Sma(Box<Self>, usize),
    Ema(Box<Self>, usize),
    Atr(usize),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquationRewrite {
    pub strategy_id: String,
    pub entry_long: EquationExpr,
    pub entry_short: Option<EquationExpr>,
    pub exit: EquationExpr,
    pub rationale: String,
    pub parent_commit: String,
    pub data_manifest: String,
}

impl EquationExpr {
    pub fn validate(&self, depth: usize) -> Result<(), String> {
        if depth > 32 {
            return Err("equation exceeds maximum depth".into());
        }
        match self {
            Self::Feature(name) if name.is_empty() => Err("equation feature name is empty".into()),
            Self::Constant(value) if !value.is_finite() => {
                Err("equation constant is not finite".into())
            }
            Self::Lag(inner, n) | Self::Sma(inner, n) | Self::Ema(inner, n) if *n == 0 => {
                Err("equation window must be positive".into())
            }
            Self::Atr(n) if *n == 0 => Err("ATR window must be positive".into()),
            Self::Feature(_) | Self::Constant(_) | Self::Atr(_) => Ok(()),
            Self::Lag(inner, _) | Self::Sma(inner, _) | Self::Ema(inner, _) | Self::Abs(inner) => {
                inner.validate(depth + 1)
            }
            Self::Add(a, b)
            | Self::Sub(a, b)
            | Self::Mul(a, b)
            | Self::Div(a, b)
            | Self::Min(a, b)
            | Self::Max(a, b) => a.validate(depth + 1).and_then(|_| b.validate(depth + 1)),
        }
    }
}

impl EquationRewrite {
    pub fn validate(&self) -> Result<(), String> {
        if self.strategy_id.is_empty()
            || self.rationale.is_empty()
            || self.parent_commit.is_empty()
            || self.data_manifest.is_empty()
        {
            return Err(
                "equation rewrite requires identity, rationale, commit, and manifest".into(),
            );
        }
        self.entry_long.validate(0)?;
        if let Some(entry_short) = &self.entry_short {
            entry_short.validate(0)?;
        }
        self.exit.validate(0)
    }

    pub fn baseline(
        strategy_id: impl Into<String>,
        parent_commit: impl Into<String>,
        data_manifest: impl Into<String>,
    ) -> Self {
        Self {
            strategy_id: strategy_id.into(),
            entry_long: EquationExpr::Feature("canonical_entry_signal".into()),
            entry_short: None,
            exit: EquationExpr::Feature("canonical_protective_exit".into()),
            rationale: "bounded equation proposal pending causal replay".into(),
            parent_commit: parent_commit.into(),
            data_manifest: data_manifest.into(),
        }
    }
}

pub fn propose_strategy_hypothesis(
    cycle: u64,
    base: &StrategyParams,
) -> (RegisteredHypothesis, StrategyParams) {
    let candidates = registered_hypotheses();
    let current = (base.entry_family, base.exit_model);
    let start = (cycle as usize) % candidates.len();
    let selected = candidates[start..]
        .iter()
        .chain(candidates[..start].iter())
        .copied()
        .find(|h| (h.entry, h.exit) != current)
        .unwrap_or(candidates[start]);
    (selected, apply(selected, base))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedAgentState {
    pub goals: Vec<String>,
    pub history: Vec<String>,
    pub current_focus: AgentTask,
    pub last_owner: AgentKind,
    pub cycle: u64,
}

impl Default for SharedAgentState {
    fn default() -> Self {
        Self {
            goals: vec![
                "Protect paper account".into(),
                "Improve validated BTCUSDT strategy".into(),
            ],
            history: Vec::new(),
            current_focus: AgentTask::ObserveMarket,
            last_owner: AgentKind::Orchestrator,
            cycle: 0,
        }
    }
}

impl SharedAgentState {
    pub fn record(&mut self, owner: AgentKind, note: impl Into<String>) {
        self.last_owner = owner;
        self.history.push(note.into());
        const MAX_HISTORY: usize = 64;
        if self.history.len() > MAX_HISTORY {
            self.history.drain(..self.history.len() - MAX_HISTORY);
        }
    }
}

/// The salience loop: choose one bounded objective, let an agent report, then
/// update shared state. The returned task is consumed by the existing runner.
#[derive(Debug, Default)]
pub struct AgentOrchestrator {
    pub state: SharedAgentState,
}

impl AgentOrchestrator {
    pub fn step(&mut self, running: bool, has_position: bool, research_pending: bool) -> AgentTask {
        self.state.cycle = self.state.cycle.saturating_add(1);
        let task = if !running {
            AgentTask::VerifyCompletion
        } else if has_position {
            AgentTask::EvaluatePaperExecution
        } else if research_pending {
            AgentTask::RunResearchCycle
        } else {
            AgentTask::ObserveMarket
        };
        self.state.current_focus = task.clone();
        self.state.record(
            AgentKind::Orchestrator,
            format!("cycle {} -> {:?}", self.state.cycle, task),
        );
        task
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_prioritizes_position_safety() {
        let mut loop_ = AgentOrchestrator::default();
        assert_eq!(
            loop_.step(true, true, true),
            AgentTask::EvaluatePaperExecution
        );
        assert_eq!(loop_.step(false, false, false), AgentTask::VerifyCompletion);
        assert!(loop_.state.history.len() == 2);
    }

    #[test]
    fn hypothesis_agent_changes_strategy_family_not_only_thresholds() {
        let base = StrategyParams::default();
        let (hypothesis, proposal) = propose_strategy_hypothesis(1, &base);
        assert_ne!(
            (proposal.entry_family, proposal.exit_model),
            (base.entry_family, base.exit_model)
        );
        assert!(
            registered_hypotheses()
                .iter()
                .any(|candidate| candidate.id == hypothesis.id)
        );
        for cycle in 0..registered_hypotheses().len() as u64 {
            let (_hyp, prop) = propose_strategy_hypothesis(cycle, &base);
            assert_ne!(
                (prop.entry_family, prop.exit_model),
                (base.entry_family, base.exit_model),
                "cycle {cycle} returned same family as base"
            );
        }
    }

    #[test]
    fn equation_rewrite_is_bounded_and_auditable() {
        let rewrite = EquationRewrite {
            strategy_id: "S-EVOLVED-001".into(),
            entry_long: EquationExpr::Add(
                Box::new(EquationExpr::Feature("ema_spread".into())),
                Box::new(EquationExpr::Atr(14)),
            ),
            entry_short: None,
            exit: EquationExpr::Lag(Box::new(EquationExpr::Feature("close".into())), 1),
            rationale: "test rewrite".into(),
            parent_commit: "abc123".into(),
            data_manifest: "manifest.json".into(),
        };
        assert!(rewrite.validate().is_ok());
    }
}
