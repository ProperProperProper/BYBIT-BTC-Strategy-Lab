//! Registered, deterministic strategy hypotheses.  This is intentionally a
//! closed vocabulary: research selects configurations, never generated code.
use crate::model::{BacktestResult, StrategyParams};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EntryFamily {
    Donchian,
    EmaMomentum,
    VolatilityVolume,
    #[default]
    DonchianEma,
    DonchianVolume,
    EmaVolume,
}

/// The production router's five complementary canonical entry families.
/// DonchianEma remains available as an individual hypothesis, but is omitted
/// here because it is the most restrictive overlap of the breakout families.
pub const FIVE_ENTRY_ROUTER_FAMILIES: [EntryFamily; 5] = [
    EntryFamily::Donchian,
    EntryFamily::EmaMomentum,
    EntryFamily::VolatilityVolume,
    EntryFamily::DonchianEma,
    EntryFamily::DonchianVolume,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExitModel {
    FixedBracket,
    #[default]
    AtrBracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredHypothesis {
    pub id: &'static str,
    pub entry: EntryFamily,
    pub exit: ExitModel,
}

pub fn registered_hypotheses() -> &'static [RegisteredHypothesis] {
    &[
        RegisteredHypothesis {
            id: "donchian_fixed",
            entry: EntryFamily::Donchian,
            exit: ExitModel::FixedBracket,
        },
        RegisteredHypothesis {
            id: "ema_momentum_bracket",
            entry: EntryFamily::EmaMomentum,
            exit: ExitModel::AtrBracket,
        },
        RegisteredHypothesis {
            id: "volatility_volume_bracket",
            entry: EntryFamily::VolatilityVolume,
            exit: ExitModel::AtrBracket,
        },
        RegisteredHypothesis {
            id: "donchian_ema_atr",
            entry: EntryFamily::DonchianEma,
            exit: ExitModel::AtrBracket,
        },
        RegisteredHypothesis {
            id: "donchian_volume_bracket",
            entry: EntryFamily::DonchianVolume,
            exit: ExitModel::AtrBracket,
        },
        RegisteredHypothesis {
            id: "ema_volume_fixed",
            entry: EntryFamily::EmaVolume,
            exit: ExitModel::FixedBracket,
        },
    ]
}

/// Deterministic validation gate: compare only complete causal replays, with
/// costs already present in each result. No paper fills participate.
pub fn select_validated_hypothesis(
    results: &[(RegisteredHypothesis, BacktestResult)],
    baseline: &BacktestResult,
) -> Option<RegisteredHypothesis> {
    results
        .iter()
        .filter(|(_, r)| {
            let (campaigns, _, campaign_profit_factor) = r.campaign_metrics();
            !r.trades.is_empty()
                && campaigns >= crate::model::MIN_BACKTEST_TRADES
                && r.max_drawdown.is_finite()
                && r.max_drawdown >= 0.0
                && campaign_profit_factor.is_finite()
                && campaign_profit_factor >= 1.0
                && r.total_return_pct > baseline.total_return_pct
        })
        .max_by(|(_, a), (_, b)| {
            a.total_return_pct
                .total_cmp(&b.total_return_pct)
                .then_with(|| b.max_drawdown.total_cmp(&a.max_drawdown))
        })
        .map(|(h, _)| *h)
}

pub fn apply(h: RegisteredHypothesis, base: &StrategyParams) -> StrategyParams {
    let mut p = base.clone();
    p.entry_family = h.entry;
    p.exit_model = h.exit;
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_contains_materially_distinct_families() {
        assert!(
            registered_hypotheses()
                .iter()
                .map(|h| h.entry)
                .collect::<std::collections::HashSet<_>>()
                .len()
                >= 4
        );
    }

    #[test]
    fn five_entry_router_has_distinct_families() {
        assert_eq!(FIVE_ENTRY_ROUTER_FAMILIES.len(), 5);
        assert_eq!(
            FIVE_ENTRY_ROUTER_FAMILIES
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            5
        );
    }
}
