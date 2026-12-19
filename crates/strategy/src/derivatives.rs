//! Causal perpetual-futures features and auditable PnL decomposition.

use crate::model::{BacktestResult, TradeDirection};

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DerivativeObservation {
    pub ts: i64,
    pub mark_price: f64,
    pub index_price: f64,
    #[serde(default)]
    pub funding_rate: Option<f64>,
    #[serde(default)]
    pub long_liquidation_price: Option<f64>,
    #[serde(default)]
    pub short_liquidation_price: Option<f64>,
}
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DerivativeFeatures {
    pub ts: i64,
    pub mark_price: f64,
    pub index_price: f64,
    pub basis: f64,
    pub mark_index_divergence_pct: f64,
    pub funding_rate: Option<f64>,
    pub long_liquidation_distance_pct: Option<f64>,
    pub short_liquidation_distance_pct: Option<f64>,
}
impl DerivativeObservation {
    pub fn features(self) -> Result<DerivativeFeatures, &'static str> {
        if self.ts <= 0
            || !self.mark_price.is_finite()
            || !self.index_price.is_finite()
            || self.mark_price <= 0.0
            || self.index_price <= 0.0
        {
            return Err("invalid derivative prices");
        }
        if self
            .funding_rate
            .is_some_and(|r| !r.is_finite() || r.abs() >= 0.1)
        {
            return Err("invalid funding rate");
        }
        for p in [self.long_liquidation_price, self.short_liquidation_price]
            .into_iter()
            .flatten()
        {
            if !p.is_finite() || p <= 0.0 {
                return Err("invalid liquidation price");
            }
        }
        Ok(DerivativeFeatures {
            ts: self.ts,
            mark_price: self.mark_price,
            index_price: self.index_price,
            basis: self.mark_price - self.index_price,
            mark_index_divergence_pct: (self.mark_price - self.index_price) / self.index_price
                * 100.0,
            funding_rate: self.funding_rate,
            long_liquidation_distance_pct: self
                .long_liquidation_price
                .map(|p| (self.mark_price - p).abs() / self.mark_price * 100.0),
            short_liquidation_distance_pct: self
                .short_liquidation_price
                .map(|p| (p - self.mark_price).abs() / self.mark_price * 100.0),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct PnlDecomposition {
    pub gross_trading_pnl: f64,
    pub trading_costs: f64,
    pub funding_pnl: f64,
    pub net_pnl: f64,
    pub residual: f64,
}
impl PnlDecomposition {
    pub fn from_result(result: &BacktestResult) -> Self {
        let gross_trading_pnl = result.trades.iter().map(|t| t.gross_pnl).sum();
        let trading_costs = result.trades.iter().map(|t| t.costs).sum();
        let net_pnl = result.trades.iter().map(|t| t.net_pnl).sum::<f64>() + result.funding_pnl;
        Self {
            gross_trading_pnl,
            trading_costs,
            funding_pnl: result.funding_pnl,
            net_pnl,
            residual: result.ending_equity - 10_000.0 - net_pnl,
        }
    }
    pub fn directional_funding(&self, direction: TradeDirection) -> f64 {
        if matches!(direction, TradeDirection::Long) {
            self.funding_pnl
        } else {
            -self.funding_pnl
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn derives_features() {
        let f = DerivativeObservation {
            ts: 1,
            mark_price: 101.0,
            index_price: 100.0,
            funding_rate: Some(0.001),
            long_liquidation_price: Some(90.0),
            short_liquidation_price: Some(110.0),
        }
        .features()
        .unwrap();
        assert_eq!(f.basis, 1.0);
        assert!((f.mark_index_divergence_pct - 1.0).abs() < 1e-12);
        assert!(f.long_liquidation_distance_pct.unwrap() > 10.0);
    }
    #[test]
    fn rejects_invalid_values() {
        assert!(
            DerivativeObservation {
                ts: 1,
                mark_price: 100.0,
                index_price: 0.0,
                funding_rate: None,
                long_liquidation_price: None,
                short_liquidation_price: None
            }
            .features()
            .is_err()
        );
    }
}
