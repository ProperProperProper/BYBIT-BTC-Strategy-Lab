//! Tests for the Bybit BTCUSDT perpetual market data provider.
use tr_core::Timeframe;
use tr_data::MarketData;
use tr_data::markets::Markets;

#[tokio::test]
async fn bybit_markets_creation_and_naming() {
    let m = Markets::new().unwrap();
    assert!(
        m.name().contains("Bybit BTCUSDT"),
        "expected Bybit BTCUSDT provider name, got {}",
        m.name()
    );
}

#[tokio::test]
async fn non_btc_symbols_are_strictly_rejected() {
    let m = Markets::new().unwrap();
    let res = m
        .history("NONEXISTENT_TICKER_999 AU Equity", Timeframe::M1, None, 100)
        .await;
    assert!(res.is_err(), "Non-US legacy ticker should be blocked");
    let err_msg = res.unwrap_err().to_string();
    assert!(
        err_msg.contains("only Bybit BTCUSDT perpetual data is enabled"),
        "Error should explain BTC-only restriction: {err_msg}"
    );
}
