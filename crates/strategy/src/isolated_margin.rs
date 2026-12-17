//! Deterministic Bybit-style USDT linear isolated-margin accounting.
//!
//! The caller must supply the Bybit mark price and the applicable risk tier.
//! No market data, risk-tier lookup, funding accrual, or rounding is hidden in
//! this module.  This mirrors Bybit's current isolated USDT/USDC formulas:
//! initial margin uses entry price; maintenance margin uses mark-price
//! notional; liquidation includes the taker close-fee and tier deduction.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PositionSide {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RiskTier {
    /// Inclusive maximum position value for this tier, in USDT.
    pub risk_limit: f64,
    /// Maintenance margin rate, e.g. 0.005 for 0.5%.
    pub maintenance_margin_rate: f64,
    /// Bybit tier deduction in USDT.
    pub maintenance_margin_deduction: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IsolatedPosition {
    pub side: PositionSide,
    pub quantity: f64,
    pub entry_price: f64,
    pub mark_price: f64,
    pub leverage: f64,
    pub extra_margin: f64,
    pub risk_tier: RiskTier,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AccountInputs {
    /// Wallet balance before this position's supplied fees/funding.
    pub wallet_balance: f64,
    pub realized_pnl: f64,
    pub entry_fee: f64,
    pub funding_paid: f64,
    pub funding_received: f64,
    /// Taker fee used for the estimated close fee in liquidation formulas.
    pub taker_fee_rate: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IsolatedMarginSnapshot {
    pub position_value: f64,
    pub unrealized_pnl: f64,
    pub wallet_balance_after_costs: f64,
    pub equity: f64,
    pub initial_margin: f64,
    pub isolated_margin: f64,
    pub maintenance_margin: f64,
    pub estimated_close_fee: f64,
    pub available_balance: f64,
    pub bankruptcy_price: f64,
    pub liquidation_price: f64,
    pub liquidation_triggered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingError {
    NonFiniteInput,
    NonPositiveQuantity,
    NonPositivePrice,
    NonPositiveLeverage,
    NegativeMargin,
    InvalidRiskTier,
    InvalidFeeRate,
    InvalidResult,
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}
fn non_negative(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

impl IsolatedPosition {
    pub fn validate(&self) -> Result<(), AccountingError> {
        if !self.quantity.is_finite() || self.quantity <= 0.0 {
            return Err(AccountingError::NonPositiveQuantity);
        }
        if !positive(self.entry_price) || !positive(self.mark_price) {
            return Err(AccountingError::NonPositivePrice);
        }
        if !positive(self.leverage) {
            return Err(AccountingError::NonPositiveLeverage);
        }
        if !non_negative(self.extra_margin) {
            return Err(AccountingError::NegativeMargin);
        }
        let t = self.risk_tier;
        if !positive(t.risk_limit)
            || !non_negative(t.maintenance_margin_rate)
            || !non_negative(t.maintenance_margin_deduction)
            || t.maintenance_margin_rate >= 1.0
        {
            return Err(AccountingError::InvalidRiskTier);
        }
        if self.mark_price * self.quantity > t.risk_limit * (1.0 + 1e-12) {
            return Err(AccountingError::InvalidRiskTier);
        }
        Ok(())
    }
}

impl AccountInputs {
    fn validate(&self) -> Result<(), AccountingError> {
        if !self.wallet_balance.is_finite()
            || !self.realized_pnl.is_finite()
            || !self.entry_fee.is_finite()
            || !self.funding_paid.is_finite()
            || !self.funding_received.is_finite()
        {
            return Err(AccountingError::NonFiniteInput);
        }
        if !non_negative(self.entry_fee)
            || !non_negative(self.funding_paid)
            || !non_negative(self.funding_received)
        {
            return Err(AccountingError::InvalidFeeRate);
        }
        if !non_negative(self.taker_fee_rate) || self.taker_fee_rate >= 1.0 {
            return Err(AccountingError::InvalidFeeRate);
        }
        Ok(())
    }
}

pub fn calculate(
    position: IsolatedPosition,
    account: AccountInputs,
) -> Result<IsolatedMarginSnapshot, AccountingError> {
    position.validate()?;
    account.validate()?;
    let q = position.quantity;
    let entry = position.entry_price;
    let mark = position.mark_price;
    let notional = q * mark;
    let unrealized = match position.side {
        PositionSide::Long => q * (mark - entry),
        PositionSide::Short => q * (entry - mark),
    };
    // Bybit isolated IM remains entry-price based under the current model.
    let initial_margin = q * entry / position.leverage;
    let maintenance_margin = notional * position.risk_tier.maintenance_margin_rate
        - position.risk_tier.maintenance_margin_deduction;
    if maintenance_margin < 0.0 {
        return Err(AccountingError::InvalidRiskTier);
    }
    let wallet =
        account.wallet_balance + account.realized_pnl - account.entry_fee - account.funding_paid
            + account.funding_received;
    let equity = wallet + unrealized;
    let isolated_margin = initial_margin + position.extra_margin;
    let available = wallet - isolated_margin;
    let bankruptcy = bankruptcy_price(position, account.taker_fee_rate)?;
    let liquidation = liquidation_price(position, account.taker_fee_rate)?;
    // A forced close is executed at the liquidation estimate, not at the
    // bankruptcy price.  Using bankruptcy here understated the close cost for
    // both sides and made the margin snapshot disagree with the liquidation
    // formula used by the replay.
    let close_fee = liquidation * q * account.taker_fee_rate;
    let result = IsolatedMarginSnapshot {
        position_value: notional,
        unrealized_pnl: unrealized,
        wallet_balance_after_costs: wallet,
        equity,
        initial_margin,
        isolated_margin,
        maintenance_margin,
        estimated_close_fee: close_fee,
        available_balance: available,
        bankruptcy_price: bankruptcy,
        liquidation_price: liquidation,
        liquidation_triggered: match position.side {
            PositionSide::Long => mark <= liquidation,
            PositionSide::Short => mark >= liquidation,
        },
    };
    if [
        result.position_value,
        result.equity,
        result.initial_margin,
        result.maintenance_margin,
        result.bankruptcy_price,
        result.liquidation_price,
    ]
    .iter()
    .all(|v| v.is_finite())
    {
        Ok(result)
    } else {
        Err(AccountingError::InvalidResult)
    }
}

pub fn bankruptcy_price(
    position: IsolatedPosition,
    _taker_fee_rate: f64,
) -> Result<f64, AccountingError> {
    position.validate()?;
    let collateral =
        position.quantity * position.entry_price / position.leverage + position.extra_margin;
    let price = match position.side {
        PositionSide::Long => position.entry_price - collateral / position.quantity,
        PositionSide::Short => position.entry_price + collateral / position.quantity,
    };
    if positive(price) {
        Ok(price)
    } else {
        Err(AccountingError::InvalidResult)
    }
}

pub fn liquidation_price(
    position: IsolatedPosition,
    taker_fee_rate: f64,
) -> Result<f64, AccountingError> {
    position.validate()?;
    if !non_negative(taker_fee_rate) || taker_fee_rate >= 1.0 {
        return Err(AccountingError::InvalidFeeRate);
    }
    let q = position.quantity;
    let e = position.entry_price;
    let im = q * e / position.leverage;
    let extra = position.extra_margin;
    let mmr = position.risk_tier.maintenance_margin_rate;
    let ded = position.risk_tier.maintenance_margin_deduction;
    let price = match position.side {
        PositionSide::Long => {
            let denom = q * (1.0 - mmr - taker_fee_rate);
            if !positive(denom) {
                return Err(AccountingError::InvalidResult);
            }
            (e * q - im - extra - ded) / denom
        }
        PositionSide::Short => {
            let denom = q * (1.0 + mmr + taker_fee_rate);
            (e * q + im + extra + ded) / denom
        }
    };
    if positive(price) {
        Ok(price)
    } else {
        Err(AccountingError::InvalidResult)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn position(side: PositionSide, mark: f64) -> IsolatedPosition {
        IsolatedPosition {
            side,
            quantity: 1.0,
            entry_price: 10_000.0,
            mark_price: mark,
            leverage: 10.0,
            extra_margin: 0.0,
            risk_tier: RiskTier {
                risk_limit: 20_000.0,
                maintenance_margin_rate: 0.005,
                maintenance_margin_deduction: 0.0,
            },
        }
    }
    fn account() -> AccountInputs {
        AccountInputs {
            wallet_balance: 1_000.0,
            realized_pnl: 0.0,
            entry_fee: 1.0,
            funding_paid: 2.0,
            funding_received: 0.0,
            taker_fee_rate: 0.00055,
        }
    }
    #[test]
    fn long_and_short_pnl_use_mark_price() {
        assert_eq!(
            calculate(position(PositionSide::Long, 10_100.0), account())
                .unwrap()
                .unrealized_pnl,
            100.0
        );
        assert_eq!(
            calculate(position(PositionSide::Short, 9_900.0), account())
                .unwrap()
                .unrealized_pnl,
            100.0
        );
    }
    #[test]
    fn margin_and_balance_are_deterministic() {
        let s = calculate(position(PositionSide::Long, 10_000.0), account()).unwrap();
        assert_eq!(s.initial_margin, 1_000.0);
        assert_eq!(s.maintenance_margin, 50.0);
        assert_eq!(s.wallet_balance_after_costs, 997.0);
        assert_eq!(s.available_balance, -3.0);
    }
    #[test]
    fn liquidation_and_bankruptcy_formulas_are_explicit() {
        let p = position(PositionSide::Long, 10_000.0);
        let s = calculate(p, account()).unwrap();
        assert!(s.liquidation_price > s.bankruptcy_price);
        assert!((s.bankruptcy_price - 9_000.0).abs() < 1e-9);
        // Bybit Long LP = (10000 - 1000) / (1 - 0.005 - 0.00055)
        let expected_long_lp = 9_000.0 / (1.0 - 0.005 - 0.00055);
        assert!((s.liquidation_price - expected_long_lp).abs() < 1e-9);

        let mut p_short = position(PositionSide::Short, 10_000.0);
        p_short.extra_margin = 100.0;
        let s_short = calculate(p_short, account()).unwrap();
        // Bybit Short LP = (10000 + 1000 + 100) / (1 + 0.005 + 0.00055)
        let expected_short_lp = 11_100.0 / (1.0 + 0.005 + 0.00055);
        assert!((s_short.liquidation_price - expected_short_lp).abs() < 1e-9);
        assert!((s.estimated_close_fee - s.liquidation_price * p.quantity * 0.00055).abs() < 1e-9);
    }
    #[test]
    fn invalid_inputs_fail_closed() {
        let mut p = position(PositionSide::Long, 10_000.0);
        p.mark_price = f64::NAN;
        assert_eq!(
            calculate(p, account()),
            Err(AccountingError::NonPositivePrice)
        );
        let mut p = position(PositionSide::Long, 10_000.0);
        p.risk_tier.risk_limit = 1.0;
        assert_eq!(
            calculate(p, account()),
            Err(AccountingError::InvalidRiskTier)
        );
    }
}
