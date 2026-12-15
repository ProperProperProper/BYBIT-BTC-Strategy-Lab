//! The BTCUSDT-only security catalog.
//!
//! The trading application is intentionally restricted to the Bybit linear
//! BTCUSDT perpetual.  This catalog keeps the shared lookup/search API used by
//! the terminal, but contains no equity, FX, index, commodity, treasury, spot,
//! or third-party market definitions.

use std::sync::LazyLock;

use crate::security::{AssetClass, Security, YellowKey};

/// Sections retained for the terminal's existing market-panel API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    Americas,
    Emea,
    AsiaPac,
    Futures,
    Rates,
    Fx,
    Crypto,
    Commodities,
    Etfs,
    Stocks,
}

impl Group {
    pub const OVERVIEW: [Group; 8] = [
        Group::Americas,
        Group::Emea,
        Group::AsiaPac,
        Group::Futures,
        Group::Rates,
        Group::Fx,
        Group::Crypto,
        Group::Commodities,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Group::Americas => "AMERICAS",
            Group::Emea => "EMEA",
            Group::AsiaPac => "ASIA/PACIFIC",
            Group::Futures => "EQUITY FUTURES",
            Group::Rates => "US TREASURIES",
            Group::Fx => "CURRENCIES",
            Group::Crypto => "CRYPTO",
            Group::Commodities => "COMMODITIES",
            Group::Etfs => "ETFS",
            Group::Stocks => "STOCKS",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub ticker: &'static str,
    pub class: AssetClass,
    pub name: &'static str,
    pub group: Group,
    /// Binance symbol is retained only as a non-trading display fallback.
    pub binance: Option<&'static str>,
    /// Coinbase product is retained only as a non-trading display fallback.
    pub coinbase: Option<&'static str>,
    pub treasury: Option<&'static str>,
    pub fred: Option<&'static str>,
    pub tenor_years: Option<f64>,
    pub sample_level: f64,
}

impl Listing {
    pub fn security(&self) -> Security {
        Security::new(self.ticker, self.class)
    }

    pub fn key(&self) -> String {
        self.security().key()
    }
}

pub static CATALOG: LazyLock<Vec<Listing>> = LazyLock::new(|| {
    vec![Listing {
        ticker: "BTCUSDT",
        class: AssetClass::Crypto,
        name: "Bitcoin / USDT Perpetual",
        group: Group::Crypto,
        binance: Some("BTCUSDT"),
        coinbase: None,
        treasury: None,
        fred: None,
        tenor_years: None,
        sample_level: 65_000.0,
    }]
});

/// Find the canonical BTCUSDT listing.
pub fn lookup(ticker: &str, key: Option<YellowKey>) -> Option<&'static Listing> {
    let t = ticker.trim().to_ascii_uppercase();
    CATALOG
        .iter()
        .find(|l| l.ticker == t && key.is_none_or(|k| l.class.yellow_key() == k))
}

pub fn by_security(s: &Security) -> Option<&'static Listing> {
    CATALOG
        .iter()
        .find(|l| l.ticker == s.ticker && l.class == s.class)
}

pub fn group(g: Group) -> impl Iterator<Item = &'static Listing> {
    CATALOG.iter().filter(move |l| l.group == g)
}

/// No treasury instruments are supported by the BTC-only catalog.
pub fn treasury_curve() -> Vec<&'static Listing> {
    Vec::new()
}

/// Search only the canonical BTCUSDT instrument.
pub fn search(query: &str, limit: usize) -> Vec<&'static Listing> {
    const TERMS: [&str; 3] = ["BTCUSDT", "BITCOIN", "BTC"];
    let query = query.trim().to_ascii_uppercase();
    if query.is_empty() || !TERMS.iter().any(|term| term.contains(&query)) {
        return Vec::new();
    }
    CATALOG.iter().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_exactly_bybit_btcusdt() {
        assert_eq!(CATALOG.len(), 1);
        let btc = lookup("BTCUSDT", None).unwrap();
        assert_eq!(btc.class, AssetClass::Crypto);
        assert_eq!(btc.binance, Some("BTCUSDT"));
        assert_eq!(lookup("AAPL", None), None);
        assert_eq!(lookup("MRNA", None), None);
    }

    #[test]
    fn search_only_returns_btcusdt() {
        assert_eq!(search("btc", 10)[0].ticker, "BTCUSDT");
        assert_eq!(search("usdt", 10)[0].ticker, "BTCUSDT");
        assert_eq!(search("bitcoin", 10)[0].ticker, "BTCUSDT");
        assert!(search("gold", 10).is_empty());
        assert!(search("T B", 10).is_empty());
        assert!(search("N B", 10).is_empty());
    }

    #[test]
    fn crypto_group_contains_the_only_listing() {
        assert_eq!(group(Group::Crypto).count(), 1);
        assert!(treasury_curve().is_empty());
    }
}
